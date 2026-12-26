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
use ethrex_p2p::sync_manager::SyncManager;
use ethrex_quote_engine::{QuoteEngine, WETH};
use ethrex_rlp::encode::RLPEncode as _;
use ethrex_rpc::{
    RpcApiContext, RpcRequestWrapper,
    test_utils::{
        call_authrpc_body, call_http, context_without_p2p, dummy_peer_handler,
        dummy_sync_manager_with, setup_store, with_fresh_caches,
    },
    types::transaction::SendRawTransactionRequest,
};
use secp256k1::SecretKey;
use serde_json::Value;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use tokio_util::sync::CancellationToken;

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
/// transaction, receipt, log, state and trace lookups find real data.
///
/// Every input starts from that same state. Methods that change it (`newPayload`,
/// `forkchoiceUpdated`, `debug_setHead`, filters, the mempool, ...) mark the state dirty,
/// and the next input then runs on a fresh store and context rebuilt from the same blocks
/// (see [`RpcHarness::fresh`] and [`READ_ONLY_METHODS`]). A crash therefore reproduces
/// from its input alone, and state such as installed filters cannot pile up over a run.
pub struct RpcHarness {
    runtime: tokio::runtime::Runtime,
    /// The harness chain after genesis, replayed into every fresh store.
    chain: Vec<Block>,
    /// The state the current input runs on.
    context: Mutex<RpcApiContext>,
    /// `context`'s sync manager's: what stops its tasks, and what keeps it from starting
    /// sync cycles.
    sync: Mutex<SyncHold>,
    /// Holds of earlier contexts' sync managers that a clone of such a context (returned
    /// by [`RpcHarness::context`]) may still use: each is released, and its manager's
    /// tasks cancelled, only once the harness has the last reference to the manager.
    retired: Mutex<Vec<SyncHold>>,
    /// Whether an earlier input may have changed `context`.
    dirty: AtomicBool,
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

/// What a harness context's sync manager is held by: its tasks' cancellation token, and the
/// guard that keeps it from starting sync cycles.
struct SyncHold {
    syncer: Arc<SyncManager>,
    cancel: CancellationToken,
    _no_cycles: Box<dyn std::any::Any + Send + Sync>,
}

/// What the harness's quote engine pairs with WETH. The chain has no pools, so this covers what
/// requests go through before a route is found.
const USDC: Address = ethrex_common::H160([
    0xa0, 0xb8, 0x69, 0x91, 0xc6, 0x21, 0x8b, 0x36, 0xc1, 0xd1, 0x9d, 0x4a, 0x2e, 0x9e, 0xb0, 0xce,
    0x36, 0x06, 0xeb, 0x48,
]);

/// Blocks in the harness chain, after genesis.
pub const HARNESS_CHAIN_LEN: u64 = 3;

/// Methods that only read the node's state: an input that calls nothing else leaves the
/// harness as it found it, so the next input reuses it. Any other method (and any body
/// the Auth-RPC port may dispatch without the harness seeing which method) makes the next
/// input start from a fresh state. Erring towards a method missing here only costs speed.
pub const READ_ONLY_METHODS: &[&str] = &[
    "admin_nodeInfo",
    "admin_peerScores",
    "admin_peers",
    "admin_syncStatus",
    "debug_chainConfig",
    "debug_executionWitness",
    "debug_executionWitnessByBlockHash",
    "debug_getBadBlocks",
    "debug_getRawBlock",
    "debug_getRawBlockAccessList",
    "debug_getRawHeader",
    "debug_getRawReceipts",
    "debug_getRawTransaction",
    "debug_traceBlockByHash",
    "debug_traceBlockByNumber",
    "debug_traceCall",
    "debug_traceTransaction",
    "engine_exchangeCapabilities",
    "engine_exchangeTransitionConfigurationV1",
    "engine_getBlobsV1",
    "engine_getBlobsV2",
    "engine_getBlobsV3",
    "engine_getBlobsV4",
    "engine_getClientVersionV1",
    "engine_getPayloadBodiesByHashV1",
    "engine_getPayloadBodiesByHashV2",
    "engine_getPayloadBodiesByRangeV1",
    "engine_getPayloadBodiesByRangeV2",
    "eth_blobBaseFee",
    "eth_blockNumber",
    "eth_call",
    "eth_callBundle",
    "eth_capabilities",
    "eth_chainId",
    "eth_config",
    "eth_createAccessList",
    "eth_estimateGas",
    "eth_feeHistory",
    "eth_gasPrice",
    "eth_getBalance",
    "eth_getBlockAccessList",
    "eth_getBlockByHash",
    "eth_getBlockByNumber",
    "eth_getBlockReceipts",
    "eth_getBlockTransactionCountByHash",
    "eth_getBlockTransactionCountByNumber",
    "eth_getCode",
    "eth_getHeaderByHash",
    "eth_getHeaderByNumber",
    "eth_getLogs",
    "eth_getProof",
    "eth_getRawTransactionByBlockHashAndIndex",
    "eth_getRawTransactionByBlockNumberAndIndex",
    "eth_getRawTransactionByHash",
    "eth_getStorageAt",
    "eth_getStorageValues",
    "eth_getTransactionByBlockHashAndIndex",
    "eth_getTransactionByBlockNumberAndIndex",
    "eth_getTransactionByHash",
    "eth_getTransactionCount",
    "eth_getTransactionReceipt",
    "eth_getUncleCountByBlockHash",
    "eth_getUncleCountByBlockNumber",
    "eth_simulateV1",
    "eth_syncing",
    "net_listening",
    "net_peerCount",
    "net_version",
    "quote_exactInput",
    "quote_pools",
    "quote_route",
    "quote_swap",
    "txpool_content",
    "txpool_contentFrom",
    "txpool_inspect",
    "txpool_status",
    "web3_clientVersion",
    "web3_sha3",
];

/// What identifies the harness state, for the test that [`READ_ONLY_METHODS`] leave it
/// as they found it: the head, the canonical hashes, the mempool and the installed filters.
#[derive(Debug, PartialEq, Eq)]
pub struct StateFingerprint {
    head: (u64, H256),
    canonical: Vec<Option<H256>>,
    mempool: Vec<H256>,
    filters: Vec<u64>,
}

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
        let (chain, (context, sync), chain_id, next_block) =
            runtime.block_on(Self::build_chain(&funded_key));
        Self {
            runtime,
            chain,
            context: Mutex::new(context),
            sync: Mutex::new(sync),
            retired: Mutex::new(Vec::new()),
            dirty: AtomicBool::new(false),
            funded,
            funded_key,
            chain_id,
            next_block,
        }
    }

    /// Builds and executes the harness chain on a fresh store, and the block on top of it
    /// that the store does not have.
    async fn build_chain(
        funded_key: &SecretKey,
    ) -> (Vec<Block>, (RpcApiContext, SyncHold), u64, Block) {
        let store = setup_store().await;
        let chain_id = store.get_chain_config().chain_id;
        let blockchain = Blockchain::for_test_harness(store.clone());
        let mut parent = store
            .get_block_header(0)
            .ok()
            .flatten()
            .expect("genesis header");
        let mut nonce = 0;
        let mut chain = Vec::new();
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
                    max_priority_fee_per_gas: U256::from(1_000_000_000u64),
                    max_fee_per_gas: U256::from(10_000_000_000u64),
                    gas_limit: 21_000,
                    to,
                    value: U256::from(number),
                    ..Default::default()
                }),
                Transaction::EIP1559Transaction(EIP1559Transaction {
                    chain_id,
                    max_priority_fee_per_gas: U256::from(1_000_000_000u64),
                    max_fee_per_gas: U256::from(10_000_000_000u64),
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
                sign(tx, funded_key, chain_id);
                blockchain
                    .add_transaction_to_pool(tx.clone())
                    .await
                    .expect("harness transaction is admitted");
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
            assert_eq!(
                block.body.transactions.len(),
                txs.len(),
                "harness block {number} carries its transactions"
            );
            if number > HARNESS_CHAIN_LEN {
                let context = Self::context_over(&chain, None).await;
                return (chain, context, chain_id, block);
            }
            blockchain
                .add_block(block.clone())
                .expect("harness block is valid");
            store
                .forkchoice_update(vec![], block.header.number, block.hash(), None, None)
                .await
                .expect("harness block becomes the head");
            // As the node does on a new head: otherwise the next block's builder meets these
            // already-included nonces first and skips the sender.
            blockchain
                .remove_block_transactions_from_pool(&block)
                .expect("mempool");
            parent = block.header.clone();
            chain.push(block);
        }
        unreachable!("the loop returns after building the next block")
    }

    /// A fresh store with the genesis and `chain` executed and canonical, and an RPC context
    /// over it. The context is detached: its block executor thread ends once the last clone
    /// of the context (in a task still running, say) is gone.
    ///
    /// The Engine API refuses to work without a sync manager and a peer handler, so the
    /// context has both, with no peers. The peer handler is `previous`'s when given: it
    /// is actors that run as long as the runtime does, so a new one on every reset would
    /// pile up until the fuzzer runs out of memory. The sync manager is new, so nothing of
    /// an earlier input's carries over, and never starts a sync cycle: with no peers one
    /// would only run through its retries, outliving the input. The returned [`SyncHold`]
    /// keeps it so; dropping it and cancelling its token ends the manager's tasks.
    async fn context_over(
        chain: &[Block],
        previous: Option<&RpcApiContext>,
    ) -> (RpcApiContext, SyncHold) {
        let store = setup_store().await;
        let blockchain = Blockchain::for_test_harness(store.clone());
        for block in chain {
            blockchain
                .add_block(block.clone())
                .expect("harness block is valid");
            store
                .forkchoice_update(vec![], block.header.number, block.hash(), None, None)
                .await
                .expect("harness block becomes the head");
        }
        let peer_handler = match previous.and_then(|previous| previous.peer_handler.clone()) {
            // The same peer actors, but a forkchoice head of its own, which the new sync
            // manager starts from: an earlier context's (or a clone of it) stays its own.
            Some(mut peer_handler) => {
                peer_handler.latest_fcu_head = Arc::new(tokio::sync::Mutex::new(H256::zero()));
                peer_handler
            }
            None => dummy_peer_handler(store.clone()).await,
        };
        let quotes = QuoteEngine::new(store.clone(), &[(WETH, USDC)]);
        quotes.update().expect("quotes follow the harness chain");
        let mut context = context_without_p2p(store).into_detached();
        context.quotes = Some(Arc::new(quotes));
        let cancel = CancellationToken::new();
        let syncer = dummy_sync_manager_with(peer_handler.clone(), cancel.clone()).await;
        let no_cycles = syncer
            .hold_sync_cycles()
            .expect("a new sync manager runs no sync cycle");
        let syncer = Arc::new(syncer);
        context.syncer = Some(syncer.clone());
        context.peer_handler = Some(peer_handler);
        context.rpc_gas_cap = FUZZ_RPC_GAS_CAP;
        (
            context,
            SyncHold {
                syncer,
                cancel,
                _no_cycles: no_cycles,
            },
        )
    }

    fn lock_sync(&self) -> std::sync::MutexGuard<'_, SyncHold> {
        self.sync
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RpcApiContext> {
        self.context
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The state the next input runs on: rebuilt from the harness chain if an earlier
    /// input may have changed it, and in any case with empty RPC result and gas-tip
    /// caches, so a read-only method cannot answer from what an earlier input cached.
    pub fn context(&self) -> RpcApiContext {
        if self.dirty.swap(false, Ordering::SeqCst) {
            let previous = with_fresh_caches(&self.lock());
            let (fresh, sync) = self
                .runtime
                .block_on(Self::context_over(&self.chain, Some(&previous)));
            *self.lock() = fresh;
            drop(previous);
            let old = std::mem::replace(&mut *self.lock_sync(), sync);
            let mut retired = self
                .retired
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            retired.push(old);
            retired.retain(|hold| {
                let in_use = Arc::strong_count(&hold.syncer) > 1;
                if !in_use {
                    hold.cancel.cancel();
                }
                in_use
            });
        }
        with_fresh_caches(&self.lock())
    }

    /// Makes the next input start from a fresh state.
    pub fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// A fresh harness state now, whatever ran before.
    pub fn fresh(&self) {
        self.mark_dirty();
        let _ = self.context();
    }

    /// One request body on the public HTTP port, every namespace enabled. The handler
    /// always answers with JSON; anything else panics.
    pub fn http(&self, body: String) -> Value {
        let context = self.context();
        self.runtime.block_on(call_http(&context, body))
    }

    /// One authenticated request body on the Auth-RPC port, and whether the request took
    /// its body-budget permit, which only the raw-JSON `engine_newPayloadV3`/`V4`/`V5`
    /// path does. The handler always answers with JSON; anything else panics.
    pub fn authrpc(&self, body: String, with_permit: bool) -> (Value, bool) {
        let context = self.context();
        let (response, took_permit) =
            self.runtime
                .block_on(call_authrpc_body(&context, body, with_permit));
        let response = serde_json::from_slice::<Value>(&response).unwrap_or_else(|err| {
            panic!(
                "Auth-RPC answered with something that is not JSON ({err}): {:?}",
                String::from_utf8_lossy(&response)
            )
        });
        (response, took_permit)
    }

    pub fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }

    /// The current state's [`StateFingerprint`].
    pub fn fingerprint(&self) -> StateFingerprint {
        let context = self.context();
        let storage = &context.storage;
        let number = storage.get_latest_block_number().expect("head number");
        let head = (
            number,
            storage
                .get_canonical_block_hash_sync(number)
                .ok()
                .flatten()
                .expect("head hash"),
        );
        let canonical = (0..=number + 2)
            .map(|n| storage.get_canonical_block_hash_sync(n).ok().flatten())
            .collect();
        let mut mempool: Vec<H256> = context
            .blockchain
            .mempool
            .get_all_txs_by_sender()
            .expect("mempool")
            .into_values()
            .flatten()
            .map(|tx| tx.hash(&ethrex_crypto::NativeCrypto))
            .collect();
        mempool.sort();
        let mut filters: Vec<u64> = context
            .active_filters
            .lock()
            .map(|filters| filters.keys().copied().collect())
            .unwrap_or_default();
        filters.sort();
        StateFingerprint {
            head,
            canonical,
            mempool,
            filters,
        }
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

/// What the `rpc_request` target made of one input, for the coverage test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcOutcome {
    pub port: RpcPort,
    /// The method a handler answered for: empty when the request named none, was a
    /// batch, or the response shows the router did not reach a handler (parse error,
    /// invalid request, method not found).
    pub method: String,
    /// The request took the Auth-RPC raw-JSON `newPayload` path.
    pub raw_json: bool,
    /// The response.
    pub response: Value,
}

/// The `rpc_request` target: `flags || body`, the body a client POSTs, sent to the port
/// `flags` picks. Every response must be JSON: a panic, a hang or a response that is not
/// JSON is a bug. Each input runs on the harness's initial state (see [`RpcHarness`]).
pub fn rpc_request(harness: &RpcHarness, data: &[u8]) -> Option<RpcOutcome> {
    let (flags, body) = data.split_first()?;
    // axum's `String` extractor rejects a body that is not UTF-8 before the handler runs.
    let body = std::str::from_utf8(body).ok()?.to_string();
    // The exclusion and the method name come from the router's own parse of the body
    // (`RpcRequestWrapper`, which skips unknown fields), so they see exactly the requests
    // it dispatches; a body it rejects reaches no method.
    let parsed = serde_json::from_str::<RpcRequestWrapper>(&body);
    // The id of a single request, which its response must echo.
    let mut single_id = None;
    let (single, methods): (bool, Vec<String>) = match &parsed {
        Ok(RpcRequestWrapper::Single(request)) => {
            single_id = serde_json::to_value(&request.id).ok();
            (true, vec![request.method.clone()])
        }
        Ok(RpcRequestWrapper::Multiple(batch)) => (
            false,
            batch.iter().map(|request| request.method.clone()).collect(),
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
    let port = match flags % 3 {
        0 => RpcPort::Http,
        1 => RpcPort::AuthRpc,
        _ => RpcPort::AuthRpcGeneric,
    };
    // The Auth-RPC port parses the body with its own (streaming) parser, so a body the
    // envelope parse above rejects may still reach a method there.
    let may_write = methods
        .iter()
        .any(|method| !READ_ONLY_METHODS.contains(&method.as_str()))
        || (parsed.is_err() && port != RpcPort::Http);
    let (response, raw_json) = match port {
        RpcPort::Http => (harness.http(body), false),
        RpcPort::AuthRpc | RpcPort::AuthRpcGeneric => {
            harness.authrpc(body, port == RpcPort::AuthRpc)
        }
    };
    if may_write {
        harness.mark_dirty();
    }
    let method = match methods.into_iter().next() {
        Some(method)
            if single
                && single_id.as_ref() == Some(&response["id"])
                && reached_a_handler(&response) =>
        {
            method
        }
        _ => String::new(),
    };
    Some(RpcOutcome {
        port,
        method,
        raw_json,
        response,
    })
}

/// Whether a JSON-RPC response came from a method's handler: a `2.0` response object with
/// either a `result` or an `error` with an integer code, other than the router's own
/// rejections: a parse error (-32700), an invalid request (-32600), a method not found or
/// not served on this port (-32601), or the public port's "Invalid request body" (-32000)
/// for a body that is not a request envelope.
pub fn reached_a_handler(response: &Value) -> bool {
    if response["jsonrpc"] != "2.0" {
        return false;
    }
    let error = &response["error"];
    match (response.get("result"), error["code"].as_i64()) {
        (Some(_), None) if error.is_null() => true,
        (None, Some(code)) => {
            let rejected_body = code == -32000 && error["message"] == "Invalid request body";
            !rejected_body && !matches!(code, -32700 | -32600 | -32601)
        }
        _ => false,
    }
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
    /// `Ok` when the transaction passed admission: `eth_sendRawTransaction` answered with
    /// its hash (even mode), or the blob sidecar check and `Blockchain::validate_transaction`
    /// accepted it (odd mode). Otherwise the reason it was rejected.
    pub admission: Result<(), String>,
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
///   accept only the canonical encoding of what it returns (for a blob transaction without
///   its sidecar, which it lets through on purpose and admission rejects, the canonical
///   encoding of the bare transaction).
/// - With an even `mode`, the bytes go to `eth_sendRawTransaction` through the node's
///   router, signature recovery and mempool admission included.
/// - With an odd `mode`, the decoded transaction goes straight to the mempool's admission
///   checks (`Blockchain::validate_transaction`, and the blob sidecar's validation) as if
///   sent by a funded genesis account, so the checks behind signature recovery and the
///   sender's balance see fuzzer-chosen transactions.
pub fn raw_transaction(harness: &RpcHarness, data: &[u8]) -> Option<RawTxOutcome> {
    let (mode, bytes) = data.split_first()?;
    let mut rpc_response = None;
    if mode.is_multiple_of(2) {
        let params = format!(r#"["0x{}"]"#, hex::encode(bytes));
        let response = harness.http(request_body("eth_sendRawTransaction", &params));
        // The transaction may now be in the mempool: the next input starts afresh.
        harness.mark_dirty();
        rpc_response = Some(response);
    }
    let request = SendRawTransactionRequest::decode_canonical(bytes).ok()?;
    // The canonical encodings of what was decoded, built from its type, not the input's
    // type byte: its network form, and for a blob transaction without a sidecar also the
    // bare transaction, which the decoder takes too (both decode to an unversioned
    // wrapper with no blobs). A privileged L2 transaction has no network form: its
    // envelope is the type byte and the transaction.
    let mut canonical = Vec::new();
    match &request {
        SendRawTransactionRequest::PrivilegedL2(tx) => {
            let mut envelope = vec![TxType::Privileged as u8];
            tx.encode(&mut envelope);
            canonical.push(envelope);
        }
        _ => canonical.extend(p2p_form(&request).map(|p2p| p2p.encode_canonical_to_vec())),
    }
    if let SendRawTransactionRequest::EIP4844(wrapped) = &request
        && wrapped.wrapper_version.is_none()
        && wrapped.blobs_bundle.blobs.is_empty()
    {
        let mut bare = vec![TxType::EIP4844 as u8];
        wrapped.tx.encode(&mut bare);
        canonical.push(bare);
    }
    assert!(
        canonical.iter().any(|encoding| encoding == bytes),
        "eth_sendRawTransaction accepted a non-canonical encoding of {request:?}"
    );
    let transaction = request.to_transaction();
    let mut admission = match &rpc_response {
        Some(response) => match response.get("result") {
            Some(Value::String(hash)) => {
                assert_eq!(
                    hash.as_str(),
                    format!("{:#x}", transaction.hash(&ethrex_crypto::NativeCrypto)),
                    "eth_sendRawTransaction answered with another transaction's hash"
                );
                Ok(())
            }
            _ => Err(response["error"]["message"]
                .as_str()
                .unwrap_or("no error message")
                .to_string()),
        },
        None => Ok(()),
    };
    if !mode.is_multiple_of(2) {
        let blockchain = harness.context().blockchain;
        if let SendRawTransactionRequest::EIP4844(wrapped) = &request
            && let Ok(fork) = blockchain.current_fork()
            && let Err(err) = wrapped.blobs_bundle.validate(&wrapped.tx, fork)
        {
            admission = Err(format!("blobs bundle: {err}"));
        }
        if let Err(err) =
            harness.block_on(blockchain.validate_transaction(&transaction, harness.funded))
            && admission.is_ok()
        {
            admission = Err(err.to_string());
        }
    }
    let _ = transaction.encode_to_vec();
    Some(RawTxOutcome {
        tx_type: tx_type_name(transaction.tx_type()),
        with_blobs: matches!(&request, SendRawTransactionRequest::EIP4844(w) if !w.blobs_bundle.blobs.is_empty()),
        admission,
    })
}
