//! An L1 node that serves what the native rollup actors ask it for, from a state that a test
//! sets: the finalized block, the `NativeRollup.sol` contract and the messages it recorded.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::{Json, Router, extract::State, routing::post};
use bytes::Bytes;
use ethrex_common::types::{BlockBody, BlockHeader, Log, Receipt, Transaction, TxType};
use ethrex_common::utils::keccak;
use ethrex_common::{Address, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_l2_common::calldata::Value as Argument;
use ethrex_l2_sdk::calldata::encode_calldata;
use ethrex_rpc::clients::eth::EthClient;
use ethrex_rpc::types::block::RpcBlock;
use ethrex_rpc::types::receipt::{RpcLog, RpcReceipt, RpcReceiptBlockInfo, RpcReceiptTxInfo};
use reqwest::Url;
use serde_json::{Value, json};

use super::l1_watcher::L1_MESSAGE_RECORDED_TOPIC;
use super::types::L1Message;

/// The address of `NativeRollup.sol`.
pub const CONTRACT: Address = Address::repeat_byte(0xc0);
/// The chain id of `fixtures/genesis/l1_native.json`.
pub const L1_CHAIN_ID: u64 = 9;

#[derive(Default)]
pub struct L1State {
    pub latest_block: u64,
    /// `None` until a block is finalized.
    pub finalized_block: Option<u64>,
    /// The block that has the contract, by the latest block.
    pub deploy_block: u64,
    /// The block that has the contract, by the last finalized block. `None` if none that is
    /// finalized does. A reorg before that can make it another one than `deploy_block` was.
    pub finalized_deploy_block: Option<u64>,
    /// The `l1MessageIndex` of the contract.
    pub l1_message_index: u64,
    /// The `blockNumber` of the contract. An `advance()` transaction raises it.
    pub settled_block: u64,
    /// The `blockNumber` of the contract in the last finalized block.
    pub finalized_settled_block: u64,
    /// The recorded messages, with the block that has each.
    pub messages: Vec<(u64, L1Message)>,
    /// The transactions the node got.
    pub transactions: Vec<Transaction>,
    /// What a call of a getter returns, in the place of the value of the contract.
    pub returned: BTreeMap<&'static str, String>,
}

#[derive(Clone)]
pub struct MockL1 {
    state: Arc<Mutex<L1State>>,
    pub client: EthClient,
}

impl MockL1 {
    pub async fn start(state: L1State) -> Self {
        let state = Arc::new(Mutex::new(state));
        let router = Router::new()
            .route("/", post(handle))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = EthClient::new(Url::parse(&url).unwrap()).unwrap();
        Self { state, client }
    }

    pub fn state(&self) -> MutexGuard<'_, L1State> {
        self.state.lock().unwrap()
    }
}

async fn handle(
    State(state): State<Arc<Mutex<L1State>>>,
    Json(request): Json<Value>,
) -> Json<Value> {
    let result = state.lock().unwrap().answer(
        request["method"].as_str().unwrap(),
        request["params"].as_array().map_or(&[], Vec::as_slice),
    );
    Json(json!({ "jsonrpc": "2.0", "id": request["id"], "result": result }))
}

fn number(value: &Value) -> u64 {
    u64::from_str_radix(value.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
}

/// The `L1MessageRecorded` event of `message`, as the contract emits it.
pub fn recorded_event(message: &L1Message) -> Log {
    let arguments = encode_calldata(
        "event(address,uint256,uint256,bytes)",
        &[
            Argument::Address(message.refund_to),
            Argument::Uint(message.value),
            Argument::Uint(U256::from(message.gas_limit)),
            Argument::Bytes(message.data.clone()),
        ],
    )
    .unwrap();
    Log {
        address: CONTRACT,
        topics: vec![
            *L1_MESSAGE_RECORDED_TOPIC,
            H256::from(message.sender),
            H256::from(message.to),
            H256(message.nonce.to_big_endian()),
        ],
        data: Bytes::from(arguments).slice(4..),
    }
}

impl L1State {
    fn answer(&mut self, method: &str, params: &[Value]) -> Value {
        match method {
            "eth_chainId" => json!(format!("{L1_CHAIN_ID:#x}")),
            "eth_blockNumber" => json!(format!("{:#x}", self.latest_block)),
            "eth_gasPrice" | "eth_maxPriorityFeePerGas" => json!("0x3b9aca00"),
            "eth_getTransactionCount" => json!(format!("{:#x}", self.transactions.len())),
            "eth_getBlockByNumber" => {
                let number = match params[0].as_str().unwrap() {
                    "finalized" => self.finalized_block,
                    "latest" => Some(self.latest_block),
                    tag => panic!("unexpected block {tag}"),
                };
                let block = number.map(|number| {
                    let header = BlockHeader {
                        number,
                        base_fee_per_gas: Some(7),
                        ..Default::default()
                    };
                    RpcBlock::build(header, BlockBody::empty(), H256::zero(), false).unwrap()
                });
                json!(block)
            }
            "eth_call" => {
                let data = params[0]["input"].as_str().unwrap();
                let finalized = params[1] == json!("finalized");
                let calls = |getter: &str| {
                    let selector = &keccak(getter)[..4];
                    data.trim_start_matches("0x") == hex::encode(selector)
                };
                if let Some((_, data)) = self.returned.iter().find(|(getter, _)| calls(getter)) {
                    return json!(data);
                }
                let value = if calls("lastFetchedL1Block()") && finalized {
                    match self.finalized_deploy_block {
                        Some(deploy_block) => deploy_block,
                        // What a call to an address without code returns.
                        None => return json!("0x"),
                    }
                } else if calls("lastFetchedL1Block()") {
                    self.deploy_block
                } else if calls("l1MessageIndex()") {
                    self.l1_message_index
                } else if calls("blockNumber()") && finalized {
                    self.finalized_settled_block
                } else if calls("blockNumber()") {
                    self.settled_block
                } else {
                    panic!("unexpected call {data}");
                };
                json!(format!("{value:#066x}"))
            }
            "eth_getLogs" => {
                let (from, to) = (
                    number(&params[0]["fromBlock"]),
                    number(&params[0]["toBlock"]),
                );
                let recorded = self.messages.iter().enumerate();
                let logs = recorded.filter(|(_, (block, _))| (from..=to).contains(block));
                let logs = logs.map(|(index, (block, message))| RpcLog {
                    log: recorded_event(message).into(),
                    log_index: index.try_into().unwrap(),
                    removed: false,
                    transaction_hash: message.compute_hash(),
                    transaction_index: 0,
                    block_hash: H256::from_low_u64_be(*block),
                    block_number: *block,
                    block_timestamp: *block,
                });
                json!(logs.collect::<Vec<_>>())
            }
            "eth_sendRawTransaction" => {
                let raw = params[0].as_str().unwrap().trim_start_matches("0x");
                let tx = Transaction::decode_canonical(&hex::decode(raw).unwrap()).unwrap();
                let hash = tx.hash(&NativeCrypto);
                self.transactions.push(tx);
                self.settled_block += 1;
                json!(hash)
            }
            "eth_getTransactionReceipt" => {
                let hash = params[0].clone();
                let mut sent = self.transactions.iter();
                let tx = sent.find(|tx| json!(tx.hash(&NativeCrypto)) == hash);
                let receipt = tx.map(|tx| {
                    let info = RpcReceiptTxInfo {
                        transaction_hash: tx.hash(&NativeCrypto),
                        transaction_index: 0,
                        from: tx.sender(&NativeCrypto).unwrap(),
                        to: Some(CONTRACT),
                        contract_address: None,
                        gas_used: 0,
                        effective_gas_price: U256::zero(),
                        blob_gas_price: None,
                        blob_gas_used: None,
                    };
                    let block = RpcReceiptBlockInfo {
                        block_hash: H256::zero(),
                        block_number: self.latest_block,
                    };
                    let receipt = Receipt::new(TxType::EIP1559, true, 0, vec![]);
                    RpcReceipt::new(receipt, info, block, 0, 0)
                });
                json!(receipt)
            }
            method => panic!("unexpected method {method}"),
        }
    }
}
