//! The getters that name a block by hash read the block the hash names, also when another
//! block is canonical at its height, on both the `Value` and the serialized paths.

use crate::response::RpcOutput;
use crate::rpc::{RpcApiContext, dispatch_public_request, map_http_requests};
use crate::test_utils::{TestContext, default_context_with_storage, setup_store};
use crate::utils::{RpcErr, RpcErrorMetadata, RpcRequest};
use ethrex_common::types::{Block, BlockBody, BlockHeader, LegacyTransaction, Transaction, TxKind};
use ethrex_common::{H256, U256};
use ethrex_crypto::NativeCrypto;
use hex_literal::hex;
use serde_json::{Value, json};

fn transaction(nonce: u64) -> Transaction {
    Transaction::LegacyTransaction(LegacyTransaction {
        nonce,
        gas_price: U256::from(1_000_000_000u64),
        gas: 21_000,
        to: TxKind::Create,
        value: U256::from(100),
        v: U256::from(0x1b),
        r: U256::from_big_endian(&hex!(
            "7e09e26678ed4fac08a249ebe8ed680bf9051a5e14ad223e4b2b9d26e0208f37"
        )),
        s: U256::from_big_endian(&hex!(
            "5f6e3f188e3e6eab7d7d3b6568f5eac7d687b08d307d3154ccd8c87b4630509b"
        )),
        ..Default::default()
    })
}

/// Block 1 twice: the canonical one with two transactions and no uncles, and a fork block
/// with one other transaction and one uncle.
struct Chain {
    context: TestContext,
    canonical: H256,
    canonical_transactions: Vec<Transaction>,
    fork: H256,
    fork_transaction: Transaction,
}

async fn chain() -> Chain {
    let storage = setup_store().await;
    let genesis = storage.get_latest_block_header();
    let header = |timestamp| BlockHeader {
        number: 1,
        parent_hash: genesis.hash(),
        timestamp,
        ..Default::default()
    };
    let canonical_transactions = vec![transaction(1), transaction(2)];
    let canonical = Block::new(
        header(genesis.timestamp + 12),
        BlockBody {
            transactions: canonical_transactions.clone(),
            ..Default::default()
        },
    );
    let fork_transaction = transaction(3);
    let fork = Block::new(
        header(genesis.timestamp + 24),
        BlockBody {
            transactions: vec![fork_transaction.clone()],
            ommers: vec![BlockHeader {
                timestamp: 7,
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    let (canonical_hash, fork_hash) = (canonical.hash(), fork.hash());
    storage.add_block(canonical).await.unwrap();
    storage.add_block(fork).await.unwrap();
    storage
        .forkchoice_update(vec![], 1, canonical_hash, None, None)
        .await
        .unwrap();
    assert_eq!(
        storage.get_canonical_block_hash_sync(1).unwrap(),
        Some(canonical_hash)
    );
    Chain {
        context: default_context_with_storage(storage).await,
        canonical: canonical_hash,
        canonical_transactions,
        fork: fork_hash,
        fork_transaction,
    }
}

impl Chain {
    /// `method`'s result on the `Value` path, checked to be the serialized path's too.
    async fn call(&self, method: &str, params: Value) -> Value {
        let (value, served) = both_paths(self.context.clone(), method, params.clone()).await;
        let value = value.unwrap();
        let served = match served.unwrap() {
            RpcOutput::Raw(raw) => serde_json::from_slice::<Value>(&raw).unwrap(),
            RpcOutput::Value(value) => value,
        };
        assert_eq!(served, value, "{method} {params}");
        value
    }
}

/// `method`'s answers on the `Value` path and on the serialized path.
async fn both_paths(
    context: RpcApiContext,
    method: &str,
    params: Value,
) -> (Result<Value, RpcErr>, Result<RpcOutput, RpcErr>) {
    let request: RpcRequest = serde_json::from_value(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    }))
    .unwrap();
    (
        map_http_requests(&request, context.clone()).await,
        dispatch_public_request(&request, context).await,
    )
}

/// An index too large for `usize`, valid as a quantity.
const INDEX_PAST_USIZE: &str = "0x10000000000000000";

fn hash_hex(hash: H256) -> String {
    format!("{hash:#x}")
}

fn raw(transaction: &Transaction) -> Value {
    json!(format!(
        "0x{}",
        hex::encode(transaction.encode_canonical_to_vec())
    ))
}

#[tokio::test]
async fn transaction_by_block_hash_and_index_reads_the_named_block() {
    let chain = chain().await;
    let method = "eth_getTransactionByBlockHashAndIndex";

    let fork_tx = chain
        .call(method, json!([hash_hex(chain.fork), "0x0"]))
        .await;
    assert_eq!(
        fork_tx["hash"],
        json!(hash_hex(chain.fork_transaction.hash(&NativeCrypto)))
    );
    assert_eq!(fork_tx["blockHash"], json!(hash_hex(chain.fork)));
    assert_eq!(fork_tx["blockNumber"], json!("0x1"));
    assert_eq!(fork_tx["transactionIndex"], json!("0x0"));
    assert_eq!(
        chain
            .call(method, json!([hash_hex(chain.fork), "0x1"]))
            .await,
        Value::Null
    );

    let canonical_tx = chain
        .call(method, json!([hash_hex(chain.canonical), "0x1"]))
        .await;
    assert_eq!(
        canonical_tx["hash"],
        json!(hash_hex(
            chain.canonical_transactions[1].hash(&NativeCrypto)
        ))
    );
    assert_eq!(canonical_tx["blockHash"], json!(hash_hex(chain.canonical)));
}

#[tokio::test]
async fn raw_transaction_by_block_hash_and_index_reads_the_named_block() {
    let chain = chain().await;
    let method = "eth_getRawTransactionByBlockHashAndIndex";
    assert_eq!(
        chain
            .call(method, json!([hash_hex(chain.fork), "0x0"]))
            .await,
        raw(&chain.fork_transaction)
    );
    assert_eq!(
        chain
            .call(method, json!([hash_hex(chain.fork), "0x1"]))
            .await,
        Value::Null
    );
    assert_eq!(
        chain
            .call(method, json!([hash_hex(chain.canonical), "0x1"]))
            .await,
        raw(&chain.canonical_transactions[1])
    );
    assert_eq!(
        chain
            .call(
                "eth_getRawTransactionByBlockNumberAndIndex",
                json!(["0x1", "0x0"])
            )
            .await,
        raw(&chain.canonical_transactions[0])
    );
}

#[tokio::test]
async fn transaction_and_uncle_counts_by_hash_read_the_named_block() {
    let chain = chain().await;
    for (method, by_number, canonical, fork) in [
        (
            "eth_getBlockTransactionCountByHash",
            "eth_getBlockTransactionCountByNumber",
            "0x2",
            "0x1",
        ),
        (
            "eth_getUncleCountByBlockHash",
            "eth_getUncleCountByBlockNumber",
            "0x0",
            "0x1",
        ),
    ] {
        assert_eq!(
            chain.call(method, json!([hash_hex(chain.fork)])).await,
            json!(fork),
            "{method}"
        );
        assert_eq!(
            chain.call(method, json!([hash_hex(chain.canonical)])).await,
            json!(canonical),
            "{method}"
        );
        assert_eq!(
            chain.call(by_number, json!(["0x1"])).await,
            json!(canonical),
            "{by_number}"
        );
    }
}

#[tokio::test]
async fn getters_by_an_unknown_block_hash_answer_null() {
    let chain = chain().await;
    let unknown = hash_hex(H256::repeat_byte(0xde));
    for (method, params) in [
        (
            "eth_getTransactionByBlockHashAndIndex",
            json!([unknown, "0x0"]),
        ),
        (
            "eth_getRawTransactionByBlockHashAndIndex",
            json!([unknown, "0x0"]),
        ),
        ("eth_getBlockTransactionCountByHash", json!([unknown])),
        ("eth_getUncleCountByBlockHash", json!([unknown])),
    ] {
        assert_eq!(chain.call(method, params).await, Value::Null, "{method}");
    }
}

#[tokio::test]
async fn an_index_too_large_for_usize_is_past_the_last_transaction() {
    let chain = chain().await;
    for block in [chain.fork, chain.canonical] {
        for method in [
            "eth_getTransactionByBlockHashAndIndex",
            "eth_getRawTransactionByBlockHashAndIndex",
        ] {
            assert_eq!(
                chain
                    .call(method, json!([hash_hex(block), INDEX_PAST_USIZE]))
                    .await,
                Value::Null,
                "{method}"
            );
        }
    }
    assert_eq!(
        chain
            .call(
                "eth_getRawTransactionByBlockNumberAndIndex",
                json!(["0x1", INDEX_PAST_USIZE])
            )
            .await,
        Value::Null
    );
}

/// An index with a digit that is not hex is an invalid param, also when the digits before
/// it are already too many for `usize`.
#[tokio::test]
async fn an_index_that_is_not_a_hex_quantity_is_an_invalid_param() {
    let chain = chain().await;
    for index in ["0xzz", "0x10000000000000000zz"] {
        for method in [
            "eth_getTransactionByBlockHashAndIndex",
            "eth_getRawTransactionByBlockHashAndIndex",
        ] {
            let (value, served) = both_paths(
                chain.context.clone(),
                method,
                json!([hash_hex(chain.fork), index]),
            )
            .await;
            assert!(
                matches!(value, Err(RpcErr::BadParams(_))),
                "{method} {index} gave {value:?}"
            );
            assert!(
                matches!(served, Err(RpcErr::BadParams(_))),
                "{method} {index}"
            );
        }
    }
}

/// An index is `0x` followed by hex digits: digits without the prefix, or after it twice, are
/// an invalid param (-32602), also when they are more than a `usize` holds.
#[tokio::test]
async fn an_index_without_exactly_one_0x_prefix_is_an_invalid_param() {
    let chain = chain().await;
    for index in ["10000000000000000", "0x0x10000000000000000"] {
        for method in [
            "eth_getTransactionByBlockHashAndIndex",
            "eth_getRawTransactionByBlockHashAndIndex",
        ] {
            let (value, served) = both_paths(
                chain.context.clone(),
                method,
                json!([hash_hex(chain.fork), index]),
            )
            .await;
            for (path, answer) in [("value", value.map(|_| ())), ("served", served.map(|_| ()))] {
                let Err(error) = answer else {
                    panic!("{method} {index} {path} answered");
                };
                assert!(
                    matches!(error, RpcErr::BadParams(_)),
                    "{method} {index} {path} gave {error:?}"
                );
                assert_eq!(
                    RpcErrorMetadata::from(error).code,
                    -32602,
                    "{method} {index} {path}"
                );
            }
        }
    }
}

/// Block 1's body is not kept and history starts at block 2: an index too large for `usize`
/// reports pruned history there, as an index in range does.
#[tokio::test]
async fn an_index_too_large_for_usize_keeps_the_pruned_history_error() {
    let storage = setup_store().await;
    let genesis = storage.get_latest_block_header();
    let header_only = BlockHeader {
        number: 1,
        parent_hash: genesis.hash(),
        timestamp: genesis.timestamp + 12,
        ..Default::default()
    };
    let header_only_hash = header_only.hash();
    storage.add_block_headers(vec![header_only]).await.unwrap();
    let head = Block::new(
        BlockHeader {
            number: 2,
            parent_hash: header_only_hash,
            timestamp: genesis.timestamp + 24,
            ..Default::default()
        },
        BlockBody::default(),
    );
    let head_hash = head.hash();
    storage.add_block(head).await.unwrap();
    storage
        .forkchoice_update(vec![(1, header_only_hash)], 2, head_hash, None, None)
        .await
        .unwrap();
    storage.update_earliest_block_number(2).await.unwrap();
    let context = default_context_with_storage(storage).await;

    for (method, block) in [
        (
            "eth_getTransactionByBlockHashAndIndex",
            hash_hex(header_only_hash),
        ),
        (
            "eth_getRawTransactionByBlockHashAndIndex",
            hash_hex(header_only_hash),
        ),
        ("eth_getRawTransactionByBlockNumberAndIndex", "0x1".into()),
    ] {
        for index in ["0x0", INDEX_PAST_USIZE] {
            let (value, served) = both_paths(context.clone(), method, json!([block, index])).await;
            assert!(
                matches!(value, Err(RpcErr::PrunedHistoryUnavailable(_))),
                "{method} {index} gave {value:?}"
            );
            assert!(
                matches!(served, Err(RpcErr::PrunedHistoryUnavailable(_))),
                "{method} {index}"
            );
        }
    }
}
