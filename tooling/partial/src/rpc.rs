//! The JSON-RPC a wallet talks to: a subset of `eth`, `net` and `web3` served from the
//! partial node, plus `partial_status`. Requests, responses and error codes reuse the
//! ethrex RPC crate's types, so clients see the same shapes as from a full node.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use bytes::Bytes;
use ethrex_common::types::{BlockBody, GenericTransaction};
use ethrex_common::{Address, H256, U256};
use ethrex_rpc::types::block::RpcBlock;
use ethrex_rpc::types::block_identifier::{BlockIdentifier, BlockIdentifierOrHash, BlockTag};
use ethrex_rpc::types::receipt::{RpcReceipt, RpcReceiptBlockInfo, RpcReceiptTxInfo};
use ethrex_rpc::types::transaction::RpcTransaction;
use ethrex_rpc::utils::{RpcErr, RpcRequest};
use ethrex_rpc::{RpcRequestWrapper, rpc_response, validate_batch};
use ethrex_vm::ExecutionResult;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tower_http::cors::CorsLayer;
use tracing::info;

use crate::node::{BlockSel, Node, NodeError};
use crate::txbook::SubmittedTx;

/// Serves `node` at `addr` until `shutdown`.
pub async fn serve(
    node: Node,
    addr: SocketAddr,
    shutdown: CancellationToken,
) -> Result<(), std::io::Error> {
    let router = Router::new()
        .route("/", post(handle_http))
        .layer(CorsLayer::permissive())
        .with_state(Arc::new(node));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!(%addr, "partial node JSON-RPC listening");
    axum::serve(listener, router)
        .with_graceful_shutdown(async move { shutdown.cancelled().await })
        .await
}

async fn handle_http(
    State(node): State<Arc<Node>>,
    body: String,
) -> Result<Json<Value>, StatusCode> {
    let wrapper: RpcRequestWrapper =
        serde_json::from_str(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    if let Some(error) = validate_batch(&wrapper) {
        return Ok(Json(error));
    }
    let response = match wrapper {
        RpcRequestWrapper::Single(request) => {
            let result = dispatch(&request, &node).await;
            rpc_response(request.id, result).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        }
        RpcRequestWrapper::Multiple(requests) => {
            let mut responses = Vec::with_capacity(requests.len());
            for request in requests {
                let result = dispatch(&request, &node).await;
                responses.push(
                    rpc_response(request.id, result)
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
                );
            }
            Value::Array(responses)
        }
    };
    Ok(Json(response))
}

/// Routes one request.
pub async fn dispatch(request: &RpcRequest, node: &Node) -> Result<Value, RpcErr> {
    let params = request.params.as_deref().unwrap_or(&[]);
    match request.method.as_str() {
        "web3_clientVersion" => Ok(json!(node.client_version())),
        "net_version" => Ok(json!(node.chain_id().to_string())),
        "net_listening" => Ok(json!(true)),
        "eth_chainId" => Ok(json!(hex_u64(node.chain_id()))),
        "eth_blockNumber" => Ok(json!(hex_u64(node.head().number()))),
        "eth_syncing" => Ok(json!(false)),
        "eth_accounts" => Ok(json!([])),
        "eth_getBlockByNumber" => {
            let sel = block_sel(param(params, 0)?, 0)?;
            let full = param(params, 1).ok().and_then(parse_bool).unwrap_or(false);
            block(node, sel, full)
        }
        "eth_getBlockByHash" => {
            let hash: H256 = parse(param(params, 0)?, "block hash")?;
            let full = param(params, 1).ok().and_then(parse_bool).unwrap_or(false);
            block(node, BlockSel::Hash(hash), full)
        }
        "eth_getBalance" => {
            let address: Address = parse(param(params, 0)?, "address")?;
            let sel = block_sel_or_latest(params, 1)?;
            let account = node.account(address, sel).await.map_err(to_rpc)?;
            Ok(json!(hex_u256(account.map_or(U256::zero(), |a| a.balance))))
        }
        "eth_getTransactionCount" => {
            let address: Address = parse(param(params, 0)?, "address")?;
            let sel = block_sel_or_latest(params, 1)?;
            let nonce = node.transaction_count(address, sel).await.map_err(to_rpc)?;
            Ok(json!(hex_u64(nonce)))
        }
        "eth_getCode" => {
            let address: Address = parse(param(params, 0)?, "address")?;
            let sel = block_sel_or_latest(params, 1)?;
            let code = node.code(address, sel).await.map_err(to_rpc)?;
            Ok(json!(hex_bytes(&code)))
        }
        "eth_getStorageAt" => {
            let address: Address = parse(param(params, 0)?, "address")?;
            let slot: U256 = parse(param(params, 1)?, "storage slot")?;
            let sel = block_sel_or_latest(params, 2)?;
            let value = node.storage(address, slot, sel).await.map_err(to_rpc)?;
            Ok(json!(format!("{:#066x}", value)))
        }
        "eth_call" => {
            let tx = call_request(param(params, 0)?)?;
            let sel = block_sel_or_latest(params, 1)?;
            match node.call(tx, sel).await.map_err(to_rpc)? {
                ExecutionResult::Success { output, .. } => Ok(json!(hex_bytes(&output))),
                ExecutionResult::Revert { output, .. } => Err(RpcErr::Revert {
                    data: hex_bytes(&output),
                }),
                ExecutionResult::Halt { reason, gas_used } => {
                    Err(RpcErr::Halt { reason, gas_used })
                }
            }
        }
        "eth_estimateGas" => {
            let tx = call_request(param(params, 0)?)?;
            let sel = block_sel_or_latest(params, 1)?;
            let gas = node.estimate_gas(tx, sel).await.map_err(to_rpc)?;
            Ok(json!(hex_u64(gas)))
        }
        "eth_gasPrice" => Ok(json!(hex_u64(node.gas_price().await.map_err(to_rpc)?))),
        "eth_maxPriorityFeePerGas" => Ok(json!(hex_u64(
            node.max_priority_fee().await.map_err(to_rpc)?
        ))),
        "eth_feeHistory" => {
            let count: u64 = parse_quantity(param(params, 0)?, "block count")?;
            let newest = block_sel(param(params, 1)?, 1)?;
            let percentiles: Vec<f64> = match params.get(2) {
                Some(raw) if raw.get() != "null" => {
                    serde_json::from_str(raw.get()).map_err(|e| RpcErr::BadParams(e.to_string()))?
                }
                _ => Vec::new(),
            };
            let history = node
                .fee_history(count, newest, &percentiles)
                .await
                .map_err(to_rpc)?;
            let mut value = json!({
                "oldestBlock": hex_u64(history.oldest_block),
                "baseFeePerGas": history.base_fee_per_gas.iter().map(|f| hex_u64(*f)).collect::<Vec<_>>(),
                "baseFeePerBlobGas": history.base_fee_per_blob_gas.iter().map(|f| hex_u256(*f)).collect::<Vec<_>>(),
                "gasUsedRatio": history.gas_used_ratio,
                "blobGasUsedRatio": history.blob_gas_used_ratio,
            });
            if !percentiles.is_empty()
                && let Value::Object(map) = &mut value
            {
                map.insert(
                    "reward".into(),
                    json!(
                        history
                            .reward
                            .iter()
                            .map(|block| block.iter().map(|r| hex_u256(*r)).collect::<Vec<_>>())
                            .collect::<Vec<_>>()
                    ),
                );
            }
            Ok(value)
        }
        "eth_sendRawTransaction" => {
            let raw: Bytes = parse(param(params, 0)?, "raw transaction")?;
            if raw.is_empty() {
                return Err(RpcErr::BadParams("empty transaction".into()));
            }
            let hash = node.submit(&raw).await.map_err(to_rpc)?;
            Ok(json!(format!("{hash:#x}")))
        }
        "eth_getTransactionReceipt" => {
            let hash: H256 = parse(param(params, 0)?, "transaction hash")?;
            receipt(node, hash)
        }
        "eth_getTransactionByHash" => {
            let hash: H256 = parse(param(params, 0)?, "transaction hash")?;
            transaction(node, hash)
        }
        "partial_status" => status(node).await,
        "eth_getLogs"
        | "eth_newFilter"
        | "eth_newBlockFilter"
        | "eth_newPendingTransactionFilter"
        | "eth_getFilterChanges"
        | "eth_getFilterLogs"
        | "eth_uninstallFilter"
        | "eth_getProof"
        | "eth_getBlockReceipts"
        | "eth_getTransactionByBlockHashAndIndex"
        | "eth_getTransactionByBlockNumberAndIndex"
        | "eth_getBlockTransactionCountByHash"
        | "eth_getBlockTransactionCountByNumber"
        | "eth_createAccessList"
        | "eth_blobBaseFee" => Err(unsupported(&request.method)),
        other => Err(RpcErr::MethodNotFound(other.to_string())),
    }
}

fn unsupported(method: &str) -> RpcErr {
    RpcErr::MethodNotServedHere {
        method: method.to_string(),
        reason: "a partial stateful node serves only the state it holds".to_string(),
    }
}

fn to_rpc(err: NodeError) -> RpcErr {
    match err {
        NodeError::Reverted { data } => RpcErr::Revert {
            data: hex_bytes(&data),
        },
        NodeError::Halted { reason } => RpcErr::Halt {
            reason,
            gas_used: 0,
        },
        NodeError::Estimate(crate::exec::EstimateError::Reverted { data }) => RpcErr::Revert {
            data: hex_bytes(&data),
        },
        NodeError::Estimate(crate::exec::EstimateError::Halted { reason }) => RpcErr::Halt {
            reason,
            gas_used: 0,
        },
        NodeError::Estimate(crate::exec::EstimateError::Refused(reason)) => RpcErr::Vm(reason),
        NodeError::Exec(reason) => RpcErr::Vm(reason),
        NodeError::InvalidTransaction(reason) => RpcErr::BadParams(reason),
        NodeError::InvalidRewardPercentiles => RpcErr::BadParams(err.to_string()),
        NodeError::Unsupported { what } => RpcErr::MethodNotServedHere {
            method: String::new(),
            reason: what,
        },
        other => RpcErr::Internal(other.to_string()),
    }
}

fn param(
    params: &[Box<serde_json::value::RawValue>],
    index: usize,
) -> Result<&serde_json::value::RawValue, RpcErr> {
    params
        .get(index)
        .map(AsRef::as_ref)
        .ok_or_else(|| RpcErr::MissingParam(format!("parameter {index}")))
}

fn parse<T: serde::de::DeserializeOwned>(
    raw: &serde_json::value::RawValue,
    what: &str,
) -> Result<T, RpcErr> {
    serde_json::from_str(raw.get()).map_err(|e| RpcErr::WrongParam(format!("{what}: {e}")))
}

fn parse_bool(raw: &serde_json::value::RawValue) -> Option<bool> {
    serde_json::from_str(raw.get()).ok()
}

fn parse_quantity(raw: &serde_json::value::RawValue, what: &str) -> Result<u64, RpcErr> {
    let value: Value =
        serde_json::from_str(raw.get()).map_err(|e| RpcErr::WrongParam(format!("{what}: {e}")))?;
    match value {
        Value::Number(n) => n
            .as_u64()
            .ok_or_else(|| RpcErr::WrongParam(format!("{what}: not a quantity"))),
        Value::String(s) => {
            let digits = s.trim_start_matches("0x");
            u64::from_str_radix(digits, 16).map_err(|e| RpcErr::WrongParam(format!("{what}: {e}")))
        }
        _ => Err(RpcErr::WrongParam(format!("{what}: not a quantity"))),
    }
}

fn block_sel_or_latest(
    params: &[Box<serde_json::value::RawValue>],
    index: usize,
) -> Result<BlockSel, RpcErr> {
    match params.get(index) {
        None => Ok(BlockSel::Latest),
        Some(raw) if raw.get() == "null" => Ok(BlockSel::Latest),
        Some(raw) => block_sel(raw, index),
    }
}

fn block_sel(raw: &serde_json::value::RawValue, index: usize) -> Result<BlockSel, RpcErr> {
    let arg_index = u64::try_from(index).unwrap_or(0);
    let id = BlockIdentifierOrHash::parse_param(raw, arg_index)?;
    Ok(match id {
        BlockIdentifierOrHash::Hash(hash) => BlockSel::Hash(hash),
        BlockIdentifierOrHash::Identifier(BlockIdentifier::Number(number)) => {
            BlockSel::Number(number)
        }
        BlockIdentifierOrHash::Identifier(BlockIdentifier::Tag(tag)) => match tag {
            BlockTag::Latest => BlockSel::Latest,
            BlockTag::Pending => BlockSel::Pending,
            BlockTag::Safe => BlockSel::Safe,
            BlockTag::Finalized => BlockSel::Finalized,
            BlockTag::Earliest => {
                return Err(RpcErr::MethodNotServedHere {
                    method: String::new(),
                    reason: "the earliest block is not held".into(),
                });
            }
        },
    })
}

fn call_request(raw: &serde_json::value::RawValue) -> Result<GenericTransaction, RpcErr> {
    let tx: GenericTransaction = parse(raw, "call request")?;
    if !tx.blob_versioned_hashes.is_empty()
        || !tx.blobs.is_empty()
        || tx.max_fee_per_blob_gas.is_some()
    {
        return Err(RpcErr::BadParams(
            "blob fields are not supported in calls".into(),
        ));
    }
    if tx
        .authorization_list
        .as_ref()
        .is_some_and(|l| !l.is_empty())
    {
        return Err(RpcErr::BadParams(
            "authorization lists are not supported in calls".into(),
        ));
    }
    Ok(tx)
}

fn block(node: &Node, sel: BlockSel, full_transactions: bool) -> Result<Value, RpcErr> {
    let header = match node.header(sel) {
        Ok(header) => header,
        Err(NodeError::Unsupported { .. }) | Err(NodeError::NotReady) => return Ok(Value::Null),
        Err(err) => return Err(to_rpc(err)),
    };
    // Bodies are not held: the block is served with its header and no transactions.
    let body = BlockBody {
        transactions: Vec::new(),
        ommers: Vec::new(),
        withdrawals: header.header().withdrawals_root.map(|_| Vec::new()),
    };
    let block = RpcBlock::build(
        header.header().clone(),
        body,
        header.hash(),
        full_transactions,
        &node.chain_config(),
    )?;
    serde_json::to_value(block).map_err(|e| RpcErr::Internal(e.to_string()))
}

fn transaction(node: &Node, hash: H256) -> Result<Value, RpcErr> {
    let Some(submitted) = node.transaction(hash) else {
        return Ok(Value::Null);
    };
    let (block_number, block_hash, index) = match &submitted {
        SubmittedTx::Pending(_) => (None, None, None),
        SubmittedTx::Located(located) => (
            Some(located.block.number),
            Some(located.block.hash),
            usize::try_from(located.index).ok(),
        ),
    };
    let mut rpc = RpcTransaction::build(submitted.tx().clone(), block_number, block_hash, index)?;
    if let SubmittedTx::Located(located) = &submitted {
        rpc = rpc.with_block_fees(located.base_fee_per_gas, located.blob_base_fee);
    }
    serde_json::to_value(rpc).map_err(|e| RpcErr::Internal(e.to_string()))
}

/// The receipt of a submitted transaction, from the transaction book alone: it holds what the
/// receipt takes from the block, whose header can leave the held window first.
fn receipt(node: &Node, hash: H256) -> Result<Value, RpcErr> {
    let Some(SubmittedTx::Located(located)) = node.transaction(hash) else {
        return Ok(Value::Null);
    };
    let Some(receipt) = &located.receipt else {
        return Ok(Value::Null);
    };
    let tx_info = RpcReceiptTxInfo::from_transaction(
        located.tx.clone(),
        receipt.index(),
        receipt.gas_used(),
        located.blob_base_fee,
        located.base_fee_per_gas,
    )?;
    let block_info = RpcReceiptBlockInfo {
        block_hash: receipt.block().hash,
        block_number: receipt.block().number,
    };
    let rpc = RpcReceipt::new(
        receipt.receipt().clone(),
        tx_info,
        block_info,
        receipt.first_log_index(),
        receipt.block_timestamp(),
    );
    serde_json::to_value(rpc).map_err(|e| RpcErr::Internal(e.to_string()))
}

async fn status(node: &Node) -> Result<Value, RpcErr> {
    let status = node.status().await;
    Ok(json!({
        "anchor": { "number": status.anchor.number, "hash": format!("{:#x}", status.anchor.hash), "timestamp": status.anchor_timestamp },
        "finalized": status.finalized.map(|f| json!({ "number": f.number, "hash": format!("{:#x}", f.hash) })),
        "lightClient": status.heads.map(|h| json!({
            "optimisticSlot": h.optimistic.slot,
            "optimisticBeaconRoot": format!("{:#x}", h.optimistic.beacon_root),
            "optimisticExecutionBlockHash": format!("{:#x}", h.optimistic.execution_block_hash),
            "finalizedSlot": h.finalized.slot,
            "finalizedExecutionBlockHash": format!("{:#x}", h.finalized.execution_block_hash),
        })),
        "chainProofs": {
            "mode": format!("{:?}", status.proof_mode).to_lowercase(),
            "verified": status.proofs_verified,
            "provenPayloads": status.proven_payloads,
            "anchorProven": status.anchor_proven,
        },
        "held": { "accounts": status.held_accounts, "slots": status.held_slots, "pins": status.pins, "learned": status.learned },
        "pendingTransactions": status.pending_txs,
        "peers": { "state": status.peers.state_peers, "eth": status.peers.eth_peers },
    }))
}

fn hex_u64(value: u64) -> String {
    format!("{value:#x}")
}

fn hex_u256(value: U256) -> String {
    format!("{value:#x}")
}

fn hex_bytes(bytes: &[u8]) -> String {
    format!("0x{}", hex::encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chain_proofs::ProofMode;
    use crate::follow::{Follower, Stepped};
    use crate::light_client::Heads;
    use crate::node::Shared;
    use crate::testing::{World, WorldPeers, lc_head_for};
    use crate::working::WorkingSet;
    use ethrex_common::constants::GAS_PER_BLOB;
    use ethrex_common::types::{
        Block, BlockHeader, Frame, FrameReceipt, FrameTransaction, Genesis, Log, Receipt,
        Transaction, TxType, bloom_from_logs, compute_receipts_root, compute_transactions_root,
    };
    use ethrex_crypto::NativeCrypto;
    use tokio::sync::{Mutex, watch};

    /// The blob base fee projected for the next block is an error, not some fee, after a block
    /// whose excess blob gas and blob gas used pass 64 bits: no block can follow it.
    #[test]
    fn a_block_without_a_next_excess_blob_gas_has_no_next_blob_base_fee() {
        let genesis: Genesis =
            serde_json::from_str(include_str!("../../../fixtures/genesis/l1-bal.json")).unwrap();
        let next = |excess_blob_gas: u64| {
            let header = BlockHeader {
                number: 1,
                timestamp: 12,
                base_fee_per_gas: Some(7),
                excess_blob_gas: Some(excess_blob_gas),
                blob_gas_used: Some(1),
                ..Default::default()
            };
            crate::node::next_blob_base_fee(&header, &genesis.config)
        };
        assert_eq!(next(0).unwrap(), U256::one());
        // The last excess that has a next one, at a fee past 256 bits.
        assert_eq!(next(u64::MAX - 1).unwrap(), U256::MAX);
        assert!(matches!(
            next(u64::MAX),
            Err(NodeError::NoNextExcessBlobGas { number: 1 })
        ));
    }

    /// A receipt prices its blob gas at the blob base fee of the block that includes it, not
    /// at the next block's execution base fee, and a blob-carrying frame transaction's
    /// price per gas is the base fee plus the priority fee its settlement paid at that blob
    /// base fee.
    #[test]
    fn a_receipt_prices_blob_gas_at_the_blob_base_fee_of_its_block() {
        let genesis: Genesis =
            serde_json::from_str(include_str!("../../../fixtures/genesis/l1-bal.json")).unwrap();
        let config = genesis.config;
        let base_fee = 7u64;
        let header = BlockHeader {
            number: 1,
            timestamp: 12,
            base_fee_per_gas: Some(base_fee),
            gas_limit: 30_000_000,
            gas_used: 30_000_000,
            excess_blob_gas: Some(50_000_000),
            blob_gas_used: Some(0),
            ..Default::default()
        };
        let blob_base_fee = crate::node::blob_base_fee(&header, &config);
        assert!(
            blob_base_fee > U256::one(),
            "the excess raises the blob base fee"
        );
        assert_ne!(
            blob_base_fee,
            U256::from(crate::node::next_base_fee(&header, &config))
        );

        let tip = U256::from(3);
        let mut tx = FrameTransaction {
            max_priority_fee_per_gas: tip,
            blob_versioned_hashes: vec![H256::repeat_byte(1)],
            ..Default::default()
        };
        let max_gas = tx.max_gas();
        tx.max_fee = U256::from(max_gas) * (U256::from(base_fee) + tip)
            + U256::from(GAS_PER_BLOB) * blob_base_fee;
        let info = RpcReceiptTxInfo::from_transaction(
            Transaction::FrameTransaction(tx),
            0,
            max_gas,
            blob_base_fee,
            header.base_fee_per_gas,
        )
        .unwrap();
        assert_eq!(info.blob_gas_price, Some(blob_base_fee));
        assert_eq!(info.blob_gas_used, Some(u64::from(GAS_PER_BLOB)));
        assert_eq!(info.effective_gas_price, U256::from(base_fee) + tip);
    }

    /// A transaction found in a block and its verified receipt SHALL be answered the same once
    /// the block's header leaves the held window, since the transaction book holds more blocks
    /// than the window: with the price per gas and the blob base fee they have there, for a
    /// frame transaction too.
    #[tokio::test]
    async fn located_transactions_and_their_receipts_outlive_their_header() {
        const BASE_FEE: u64 = 7;
        const EXCESS_BLOB_GAS: u64 = 50_000_000;
        // EIP-4844's `fake_exponential(1, 50_000_000, 5_007_716)`.
        const BLOB_BASE_FEE: u64 = 21_689;
        // 12_000 + 475 of fixed costs and the frame's 87_525.
        const MAX_GAS: u64 = 100_000;

        let world = World::new().await;
        let genesis = world.header(world.head());
        let genesis_head = lc_head_for(&world, 0);
        // The budget covers both base fees and leaves 3 of the 5 per gas offered as priority
        // fee, so the price depends on both.
        let tx = FrameTransaction {
            chain_id: U256::from(world.chain_id()),
            sender: Address::repeat_byte(0x11),
            frames: vec![Frame {
                mode: 2,
                flags: 0,
                target: Address::repeat_byte(0x11),
                gas_limit: 87_525,
                state_gas_limit: 0,
                value: U256::zero(),
                data: Bytes::new(),
            }],
            max_fee: U256::from(MAX_GAS * (BASE_FEE + 3) + u64::from(GAS_PER_BLOB) * BLOB_BASE_FEE),
            max_priority_fee_per_gas: U256::from(5),
            blob_versioned_hashes: vec![H256::repeat_byte(1)],
            ..Default::default()
        };
        let sender = tx.sender;
        let tx = Transaction::FrameTransaction(tx);
        // It tips 1 gwei per gas.
        let transfer = world.transfer(0, 0, Address::repeat_byte(0x22), U256::one());
        let transfer_sender = world.signer(0).address;
        let log = |address: u8| Log {
            address: Address::repeat_byte(address),
            topics: Vec::new(),
            data: Bytes::new(),
        };
        let transfer_receipt = Receipt::new(TxType::EIP1559, true, 21_000, vec![log(1)]);
        // It uses all its gas.
        let receipt = Receipt {
            payer: Some(sender),
            frame_receipts: Some(vec![FrameReceipt {
                status: 1,
                gas_used: 87_525,
                state_gas_used: 0,
                logs: vec![log(2)],
            }]),
            ..Receipt::new(TxType::Frame, true, 21_000 + MAX_GAS, vec![log(2)])
        };
        let receipts = vec![transfer_receipt, receipt];

        // The block of the transaction, and a later one that does not descend from it.
        let body = |transactions| BlockBody {
            transactions,
            ommers: Vec::new(),
            withdrawals: Some(Vec::new()),
        };
        let including = BlockHeader {
            hash: Default::default(),
            parent_hash: genesis.hash(),
            number: 1,
            timestamp: genesis.timestamp + 12,
            transactions_root: compute_transactions_root(
                &[transfer.clone(), tx.clone()],
                &NativeCrypto,
            )
            .unwrap(),
            receipts_root: compute_receipts_root(&receipts, &NativeCrypto).unwrap(),
            logs_bloom: bloom_from_logs(&[log(1), log(2)], &NativeCrypto),
            base_fee_per_gas: Some(BASE_FEE),
            excess_blob_gas: Some(EXCESS_BLOB_GAS),
            ..genesis.clone()
        };
        let unrelated = BlockHeader {
            hash: Default::default(),
            parent_hash: H256::repeat_byte(2),
            number: 3,
            timestamp: genesis.timestamp + 36,
            ..genesis.clone()
        };
        let (including_hash, unrelated_hash) = (including.hash(), unrelated.hash());
        world
            .store()
            .add_blocks(vec![
                Block::new(including, body(vec![transfer.clone(), tx.clone()])),
                Block::new(unrelated, body(Vec::new())),
            ])
            .await
            .unwrap();
        world
            .store()
            .add_receipts(including_hash, receipts)
            .await
            .unwrap();

        let heads_at = |execution_block_hash| {
            let mut optimistic = genesis_head;
            optimistic.execution_block_hash = execution_block_hash;
            Heads {
                optimistic,
                finalized: genesis_head,
            }
        };
        let shared = Shared::new(
            world.verified(genesis.hash()),
            WorkingSet::new(1, [], Vec::new()),
            WorldPeers::new(Arc::new(Mutex::new(world))),
            serde_json::from_str::<Genesis>(include_str!("../../../fixtures/genesis/l1-bal.json"))
                .unwrap()
                .config,
            30_000_000,
            ProofMode::Off,
        );
        let node = Node::new(Arc::clone(&shared), "test".into());
        let (heads, heads_rx) = watch::channel(heads_at(including_hash));
        let mut follower = Follower::new(
            Arc::clone(&shared),
            heads_rx,
            None,
            None,
            CancellationToken::new(),
        );
        let (tx_hash, transfer_hash) = (tx.hash(&NativeCrypto), transfer.hash(&NativeCrypto));
        let answer = async |method: &str, hash: H256| {
            let request = RpcRequest::new(method, Some(vec![json!(hash)]));
            dispatch(&request, &node).await.unwrap()
        };
        let assert_fields = |answer: &Value, fields: &[(&str, Value)]| {
            for (field, value) in fields {
                assert_eq!(answer.get(field), Some(value), "{field}: {answer}");
            }
        };

        let since = (&node.head()).into();
        shared.update(|state| state.txs_mut().submit(tx, sender, since));
        shared.update(|state| state.txs_mut().submit(transfer, transfer_sender, since));
        let pending = answer("eth_getTransactionByHash", tx_hash).await;
        assert_eq!(pending["blockHash"], Value::Null);
        // `max_fee / max_gas`.
        assert_eq!(pending["gasPrice"], hex_u64(28_438));
        let pending = answer("eth_getTransactionByHash", transfer_hash).await;
        assert_eq!(pending["gasPrice"], pending["maxFeePerGas"]);
        for hash in [tx_hash, transfer_hash] {
            assert_eq!(answer("eth_getTransactionReceipt", hash).await, Value::Null);
        }

        assert_eq!(follower.step().await.unwrap(), Stepped::Reanchored);
        assert!(node.header(BlockSel::Hash(including_hash)).is_ok());
        let block = [
            ("blockHash", json!(including_hash)),
            ("blockNumber", json!("0x1")),
        ];
        let transfer_price = BASE_FEE + 1_000_000_000;
        // It would be 12 at a blob base fee of zero, and 5 at a base fee of zero.
        let frame_price = BASE_FEE + 3;

        let held = answer("eth_getTransactionByHash", tx_hash).await;
        assert_fields(&held, &block);
        assert_fields(
            &held,
            &[
                ("transactionIndex", json!("0x1")),
                ("from", json!(sender)),
                ("gas", json!(hex_u64(MAX_GAS))),
                ("to", Value::Null),
                ("value", json!("0x0")),
                ("input", json!("0x")),
                ("gasPrice", json!(hex_u64(frame_price))),
            ],
        );
        let held_receipt = answer("eth_getTransactionReceipt", tx_hash).await;
        assert_fields(&held_receipt, &block);
        assert_fields(
            &held_receipt,
            &[
                ("transactionHash", json!(tx_hash)),
                ("transactionIndex", json!("0x1")),
                ("gasUsed", json!(hex_u64(MAX_GAS))),
                ("effectiveGasPrice", json!(hex_u64(frame_price))),
                ("blobGasPrice", json!(hex_u64(BLOB_BASE_FEE))),
                ("blobGasUsed", json!(hex_u64(GAS_PER_BLOB.into()))),
                ("payer", json!(sender)),
            ],
        );
        assert_eq!(held_receipt["logs"][0]["logIndex"], "0x1");
        let held_transfer = answer("eth_getTransactionByHash", transfer_hash).await;
        assert_fields(&held_transfer, &block);
        assert_fields(
            &held_transfer,
            &[
                ("transactionIndex", json!("0x0")),
                ("gasPrice", json!(hex_u64(transfer_price))),
            ],
        );
        let held_transfer_receipt = answer("eth_getTransactionReceipt", transfer_hash).await;
        assert_fields(&held_transfer_receipt, &block);
        assert_fields(
            &held_transfer_receipt,
            &[
                ("transactionHash", json!(transfer_hash)),
                ("transactionIndex", json!("0x0")),
                ("gasUsed", json!(hex_u64(21_000))),
                ("effectiveGasPrice", json!(hex_u64(transfer_price))),
            ],
        );
        for (hash, price) in [(tx_hash, frame_price), (transfer_hash, transfer_price)] {
            let receipt = node.receipt(hash).unwrap();
            assert_eq!(receipt.effective_gas_price(), U256::from(price));
        }

        heads.send(heads_at(unrelated_hash)).unwrap();
        assert_eq!(follower.step().await.unwrap(), Stepped::Reanchored);
        assert!(matches!(
            node.header(BlockSel::Hash(including_hash)),
            Err(NodeError::Unsupported { .. })
        ));
        for (method, hash, held) in [
            ("eth_getTransactionByHash", tx_hash, held),
            ("eth_getTransactionReceipt", tx_hash, held_receipt),
            ("eth_getTransactionByHash", transfer_hash, held_transfer),
            (
                "eth_getTransactionReceipt",
                transfer_hash,
                held_transfer_receipt,
            ),
        ] {
            assert_eq!(answer(method, hash).await, held, "{method}");
        }
    }
}
