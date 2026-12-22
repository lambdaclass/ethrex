use ethrex_common::{
    Address, Bloom, Bytes, H256, U256,
    constants::GAS_PER_BLOB,
    evm::calculate_create_address,
    serde_utils,
    types::{
        BlockHash, BlockHeader, BlockNumber, FrameReceipt, FrameTransaction, Log, Receipt,
        Transaction, TxKind, TxType, bloom_from_logs,
    },
};
use ethrex_crypto::NativeCrypto;

use serde::{Deserialize, Serialize, Serializer, ser::SerializeMap};

use crate::{
    types::flat::{FlatFields, HexU64},
    utils::RpcErr,
};

/// Serialized by hand, with the fields of its parts written inline as the parts write them
/// (see [`FlatFields`]); deserialized with them flattened.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcReceipt {
    #[serde(flatten)]
    pub receipt: RpcReceiptInfo,
    pub logs: Vec<RpcLog>,
    #[serde(flatten)]
    pub tx_info: RpcReceiptTxInfo,
    #[serde(flatten)]
    pub block_info: RpcReceiptBlockInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payer: Option<Address>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_receipts: Option<Vec<RpcFrameReceipt>>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcFrameReceipt {
    /// EIP-8141 frame status code: 0 = failure, 1 = success, 2 = skipped
    /// (atomic-batch failure). Serialized as a hex-encoded byte.
    #[serde(with = "serde_utils::u8::hex_str")]
    pub status: u8,
    /// `executionGasUsed + stateGasUsed`, as the execution-apis frame receipt
    /// schema defines it.
    #[serde(with = "serde_utils::u64::hex_str")]
    pub gas_used: u64,
    /// `gas_used.execution` of the consensus frame receipt.
    #[serde(with = "serde_utils::u64::hex_str")]
    pub execution_gas_used: u64,
    /// `gas_used.state` of the consensus frame receipt: the frame's final
    /// state-gas attribution. Omitting it made the receipt look as if state gas
    /// were charged at transaction level, when the consensus encoding attributes
    /// it per frame.
    #[serde(with = "serde_utils::u64::hex_str")]
    pub state_gas_used: u64,
    /// Full log objects, each with its block-global `logIndex`, as in the
    /// receipt's own `logs`.
    pub logs: Vec<RpcLog>,
}

impl Serialize for RpcReceipt {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let RpcReceipt {
            receipt,
            logs,
            tx_info,
            block_info,
            payer,
            frame_receipts,
        } = self;
        // type, status, cumulativeGasUsed, logsBloom, logs, the seven transaction fields,
        // blockHash and blockNumber, then those written only when present.
        let fields = 14
            + usize::from(tx_info.blob_gas_price.is_some())
            + usize::from(tx_info.blob_gas_used.is_some())
            + usize::from(payer.is_some())
            + usize::from(frame_receipts.is_some());
        let mut map = serializer.serialize_map(Some(fields))?;
        receipt.serialize(FlatFields(&mut map))?;
        map.serialize_entry("logs", logs)?;
        tx_info.serialize(FlatFields(&mut map))?;
        block_info.serialize(FlatFields(&mut map))?;
        if let Some(payer) = payer {
            map.serialize_entry("payer", payer)?;
        }
        if let Some(frame_receipts) = frame_receipts {
            map.serialize_entry("frameReceipts", frame_receipts)?;
        }
        map.end()
    }
}

impl RpcFrameReceipt {
    /// `first_log_index` is the block-global index of this frame's first log.
    fn new(
        frame_receipt: FrameReceipt,
        first_log_index: u64,
        tx_info: &RpcReceiptTxInfo,
        block_info: &RpcReceiptBlockInfo,
        block_timestamp: u64,
    ) -> Self {
        Self {
            status: frame_receipt.status,
            gas_used: frame_receipt
                .gas_used
                .saturating_add(frame_receipt.state_gas_used),
            execution_gas_used: frame_receipt.gas_used,
            state_gas_used: frame_receipt.state_gas_used,
            logs: frame_receipt
                .logs
                .into_iter()
                .zip(first_log_index..)
                .map(|(log, log_index)| {
                    RpcLog::new(log, log_index, tx_info, block_info, block_timestamp)
                })
                .collect(),
        }
    }
}

impl RpcReceipt {
    pub fn new(
        receipt: Receipt,
        tx_info: RpcReceiptTxInfo,
        block_info: RpcReceiptBlockInfo,
        init_log_index: u64,
        block_timestamp: u64,
    ) -> Self {
        let Receipt {
            tx_type,
            succeeded,
            cumulative_gas_used,
            logs,
            payer,
            frame_receipts,
        } = receipt;
        // As `RpcReceiptInfo::from`, which would need the logs the receipt hands over below.
        let receipt = RpcReceiptInfo {
            tx_type,
            status: succeeded,
            cumulative_gas_used,
            logs_bloom: bloom_from_logs(&logs, &ethrex_crypto::NativeCrypto),
        };
        let mut log_index = init_log_index;
        let logs = logs
            .into_iter()
            .map(|log| {
                let log = RpcLog::new(log, log_index, &tx_info, &block_info, block_timestamp);
                log_index += 1;
                log
            })
            .collect();
        // A frame transaction's logs are its frames' logs in frame order, so each
        // frame's logs continue the index from where the previous frame's ended.
        let frame_receipts = frame_receipts.map(|frame_receipts| {
            let mut first_log_index = init_log_index;
            frame_receipts
                .into_iter()
                .map(|frame_receipt| {
                    let frame_log_count = frame_receipt.logs.len() as u64;
                    let frame_receipt = RpcFrameReceipt::new(
                        frame_receipt,
                        first_log_index,
                        &tx_info,
                        &block_info,
                        block_timestamp,
                    );
                    first_log_index += frame_log_count;
                    frame_receipt
                })
                .collect()
        });
        Self {
            receipt,
            logs,
            tx_info,
            block_info,
            payer,
            frame_receipts,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcReceiptInfo {
    #[serde(rename = "type")]
    pub tx_type: TxType,
    #[serde(with = "serde_utils::bool")]
    pub status: bool,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub cumulative_gas_used: u64,
    pub logs_bloom: Bloom,
}

impl From<Receipt> for RpcReceiptInfo {
    fn from(receipt: Receipt) -> Self {
        Self {
            tx_type: receipt.tx_type,
            status: receipt.succeeded,
            cumulative_gas_used: receipt.cumulative_gas_used,
            logs_bloom: bloom_from_logs(&receipt.logs, &ethrex_crypto::NativeCrypto),
        }
    }
}

/// Serialized by hand, with the fields of its [`RpcLogInfo`] written inline as it writes
/// them (see [`FlatFields`]); deserialized with them flattened.
#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct RpcLog {
    #[serde(flatten)]
    pub log: RpcLogInfo,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub log_index: u64,
    pub removed: bool,
    pub transaction_hash: H256,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub transaction_index: u64,
    pub block_hash: BlockHash,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub block_number: BlockNumber,
    /// Timestamp of the block this log was emitted in. Optional in the
    /// execution-apis `Log` schema, but every other client populates it, and
    /// indexers that read it off the log would otherwise need a separate block
    /// lookup per receipt. Passed in rather than taken from
    /// `RpcReceiptBlockInfo`, which is flattened into `RpcReceipt` and so must
    /// not gain a serialized field: `blockTimestamp` belongs on the log object
    /// only, not alongside the receipt's own keys.
    ///
    /// Defaulted on the way in: the schema marks it optional, so a peer that
    /// omits it must still decode rather than fail the whole response.
    #[serde(with = "serde_utils::u64::hex_str", default)]
    pub block_timestamp: u64,
}

impl Serialize for RpcLog {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let RpcLog {
            log,
            log_index,
            removed,
            transaction_hash,
            transaction_index,
            block_hash,
            block_number,
            block_timestamp,
        } = self;
        // address, topics, data, then the seven fields of the log's place in the chain.
        let mut map = serializer.serialize_map(Some(10))?;
        log.serialize(FlatFields(&mut map))?;
        map.serialize_entry("logIndex", &HexU64(*log_index))?;
        map.serialize_entry("removed", removed)?;
        map.serialize_entry("transactionHash", transaction_hash)?;
        map.serialize_entry("transactionIndex", &HexU64(*transaction_index))?;
        map.serialize_entry("blockHash", block_hash)?;
        map.serialize_entry("blockNumber", &HexU64(*block_number))?;
        map.serialize_entry("blockTimestamp", &HexU64(*block_timestamp))?;
        map.end()
    }
}

impl RpcLog {
    pub fn new(
        log: Log,
        log_index: u64,
        tx_info: &RpcReceiptTxInfo,
        block_info: &RpcReceiptBlockInfo,
        block_timestamp: u64,
    ) -> RpcLog {
        Self {
            log: log.into(),
            log_index,
            removed: false,
            transaction_hash: tx_info.transaction_hash,
            transaction_index: tx_info.transaction_index,
            block_hash: block_info.block_hash,
            block_number: block_info.block_number,
            block_timestamp,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct RpcLogInfo {
    pub address: Address,
    pub topics: Vec<H256>,
    #[serde(with = "serde_utils::bytes")]
    pub data: Bytes,
}

impl From<Log> for RpcLogInfo {
    fn from(log: Log) -> Self {
        Self {
            address: log.address,
            topics: log.topics,
            data: log.data,
        }
    }
}

#[derive(Debug, Serialize, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcReceiptBlockInfo {
    pub block_hash: BlockHash,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub block_number: BlockNumber,
}

impl RpcReceiptBlockInfo {
    pub fn from_block_header(block_header: BlockHeader) -> Self {
        RpcReceiptBlockInfo {
            block_hash: block_header.hash(),
            block_number: block_header.number,
        }
    }
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcReceiptTxInfo {
    pub transaction_hash: H256,
    #[serde(with = "ethrex_common::serde_utils::u64::hex_str")]
    pub transaction_index: u64,
    pub from: Address,
    pub to: Option<Address>,
    pub contract_address: Option<Address>,
    #[serde(with = "ethrex_common::serde_utils::u64::hex_str")]
    pub gas_used: u64,
    /// A quantity like the others, kept at 256 bits: an EIP-8141 frame transaction's
    /// fee fields reach 2**128, so its price per gas can exceed `u64`.
    pub effective_gas_price: U256,
    /// The block's blob base fee, kept at 256 bits: it has no upper bound.
    #[serde(skip_serializing_if = "Option::is_none", default = "Option::default")]
    pub blob_gas_price: Option<U256>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "serde_utils::u64::hex_str_opt",
        default = "Option::default"
    )]
    pub blob_gas_used: Option<u64>,
}

impl RpcReceiptTxInfo {
    pub fn from_transaction(
        transaction: Transaction,
        index: u64,
        gas_used: u64,
        block_blob_gas_price: U256,
        base_fee_per_gas: Option<u64>,
    ) -> Result<Self, RpcErr> {
        let transaction_hash = transaction.hash(&NativeCrypto);
        Self::from_transaction_with_hash(
            transaction,
            transaction_hash,
            index,
            gas_used,
            block_blob_gas_price,
            base_fee_per_gas,
        )
    }

    /// [`Self::from_transaction`] for a caller that already knows the transaction's hash,
    /// which must be `transaction`'s.
    pub fn from_transaction_with_hash(
        transaction: Transaction,
        transaction_hash: H256,
        index: u64,
        gas_used: u64,
        block_blob_gas_price: U256,
        base_fee_per_gas: Option<u64>,
    ) -> Result<Self, RpcErr> {
        let nonce = transaction.nonce();
        let from = transaction.sender(&NativeCrypto)?;
        let effective_gas_price = match &transaction {
            // EIP-8141: a frame transaction's price per gas is what its settlement
            // charged for the gas it used, the base fee and the priority fee paid per
            // gas. Its blob gas is reported apart, as `blobGasPrice` and `blobGasUsed`.
            Transaction::FrameTransaction(tx) => {
                let base_fee_per_gas = U256::from(base_fee_per_gas.unwrap_or_default());
                frame_tx_priority_fee_paid(tx, gas_used, base_fee_per_gas, block_blob_gas_price)
                    .map(|priority_fee| base_fee_per_gas.saturating_add(priority_fee))
            }
            _ => transaction.effective_gas_price(base_fee_per_gas),
        };
        let effective_gas_price = effective_gas_price.ok_or(RpcErr::Internal(
            "Could not get effective gas price from tx".into(),
        ))?;
        let transaction_index = index;
        // EIP-4844 transactions and EIP-8141 frame transactions that carry blobs.
        let (blob_gas_price, blob_gas_used) = if transaction.is_blob_carrying() {
            (
                Some(block_blob_gas_price),
                Some(transaction.blob_versioned_hashes().len() as u64 * GAS_PER_BLOB as u64),
            )
        } else {
            (None, None)
        };
        let (contract_address, to) = match &transaction {
            // EIP-8141: a frame transaction carries no `to` field and creates nothing at the top
            // level. Each frame names its own target, and a creation happens inside a deploy frame.
            // `Transaction::to()` reports the sender for one so the generic call paths have an
            // address to work with; that is not a recipient and must not be presented as one.
            Transaction::FrameTransaction(_) => (None, None),
            _ => match transaction.to() {
                TxKind::Create => (Some(calculate_create_address(from, nonce)), None),
                TxKind::Call(addr) => (None, Some(addr)),
            },
        };
        Ok(Self {
            transaction_hash,
            transaction_index,
            from,
            to,
            contract_address,
            gas_used,
            effective_gas_price,
            blob_gas_price,
            blob_gas_used,
        })
    }
}

/// EIP-8141: the priority fee per gas a frame transaction paid in a block with base
/// fee `base_fee_per_gas` and blob base fee `blob_base_fee`, the priority fee its
/// settlement credited the coinbase over the `gas_used` it settled, rounded down, and
/// zero when it used no gas. Unused gas leaves escrow the priority fee can draw on, so
/// this is at least the tip `GASPRICE` reported to its frames, and can be more. `None`
/// when the block's base fees leave the transaction invalid, so it is in no block.
pub(crate) fn frame_tx_priority_fee_paid(
    tx: &FrameTransaction,
    gas_used: u64,
    base_fee_per_gas: U256,
    blob_base_fee: U256,
) -> Option<U256> {
    let settlement = tx.fee_budget(base_fee_per_gas, blob_base_fee)?.settle(
        tx,
        gas_used,
        base_fee_per_gas,
        blob_base_fee,
    );
    Some(
        settlement
            .priority_fee_paid
            .checked_div(U256::from(gas_used))
            .unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::{
        Bytes,
        types::{Log, TxType},
    };
    use hex_literal::hex;

    #[test]
    fn serialize_receipt() {
        let receipt = RpcReceipt::new(
            Receipt {
                tx_type: TxType::EIP4844,
                succeeded: true,
                cumulative_gas_used: 147,
                logs: vec![Log {
                    address: Address::zero(),
                    topics: vec![],
                    data: Bytes::from_static(b"strawberry"),
                }],
                payer: None,
                frame_receipts: None,
            },
            RpcReceiptTxInfo {
                transaction_hash: H256::zero(),
                transaction_index: 1,
                from: Address::zero(),
                to: Some(Address::from(hex!(
                    "7435ed30a8b4aeb0877cef0c6e8cffe834eb865f"
                ))),
                contract_address: None,
                gas_used: 147,
                effective_gas_price: U256::from(157),
                blob_gas_price: None,
                blob_gas_used: None,
            },
            RpcReceiptBlockInfo {
                block_hash: BlockHash::zero(),
                block_number: 3,
            },
            0,
            1786901200,
        );
        let expected = r#"{"type":"0x3","status":"0x1","cumulativeGasUsed":"0x93","logsBloom":"0x00000000000000000080000000000000000000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000","logs":[{"address":"0x0000000000000000000000000000000000000000","topics":[],"data":"0x73747261776265727279","logIndex":"0x0","removed":false,"transactionHash":"0x0000000000000000000000000000000000000000000000000000000000000000","transactionIndex":"0x1","blockHash":"0x0000000000000000000000000000000000000000000000000000000000000000","blockNumber":"0x3","blockTimestamp":"0x6a81f2d0"}],"transactionHash":"0x0000000000000000000000000000000000000000000000000000000000000000","transactionIndex":"0x1","from":"0x0000000000000000000000000000000000000000","to":"0x7435ed30a8b4aeb0877cef0c6e8cffe834eb865f","contractAddress":null,"gasUsed":"0x93","effectiveGasPrice":"0x9d","blockHash":"0x0000000000000000000000000000000000000000000000000000000000000000","blockNumber":"0x3"}"#;
        assert_eq!(serde_json::to_string(&receipt).unwrap(), expected);
    }

    /// `blockTimestamp` belongs on the log object and nowhere else. Every other
    /// client populates it there, and indexers reading it off a receipt's logs
    /// otherwise need a separate block lookup per receipt. The placement half
    /// matters just as much: `RpcReceiptBlockInfo` is `#[serde(flatten)]`-ed into
    /// `RpcReceipt`, so sourcing the timestamp from it would also emit a
    /// receipt-level `blockTimestamp` that no other client sends.
    #[test]
    fn block_timestamp_is_on_the_log_and_not_on_the_receipt() {
        let receipt = RpcReceipt::new(
            Receipt {
                tx_type: TxType::EIP1559,
                succeeded: true,
                cumulative_gas_used: 21_000,
                logs: vec![Log {
                    address: Address::zero(),
                    topics: vec![],
                    data: Bytes::new(),
                }],
                payer: None,
                frame_receipts: None,
            },
            RpcReceiptTxInfo {
                transaction_hash: H256::zero(),
                transaction_index: 0,
                from: Address::zero(),
                to: None,
                contract_address: None,
                gas_used: 21_000,
                effective_gas_price: U256::one(),
                blob_gas_price: None,
                blob_gas_used: None,
            },
            RpcReceiptBlockInfo {
                block_hash: BlockHash::zero(),
                block_number: 3,
            },
            0,
            1786901200,
        );

        let json = serde_json::to_value(&receipt).expect("serialize");
        let obj = json.as_object().expect("receipt is an object");
        assert!(
            !obj.contains_key("blockTimestamp"),
            "receipt-level keys must stay byte-for-byte what they were"
        );
        let log = json["logs"][0].as_object().expect("log is an object");
        assert_eq!(
            log.get("blockTimestamp").and_then(|v| v.as_str()),
            Some("0x6a81f2d0"),
            "each log must carry the block's timestamp"
        );
    }

    /// The receipt as it serialized when derived with its parts flattened: the oracle its
    /// hand-written serialization must match byte for byte.
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct FlattenedReceipt<'a> {
        #[serde(flatten)]
        receipt: &'a RpcReceiptInfo,
        logs: Vec<FlattenedLog<'a>>,
        #[serde(flatten)]
        tx_info: &'a RpcReceiptTxInfo,
        #[serde(flatten)]
        block_info: &'a RpcReceiptBlockInfo,
        #[serde(skip_serializing_if = "Option::is_none")]
        payer: Option<Address>,
        #[serde(skip_serializing_if = "Option::is_none")]
        frame_receipts: Option<&'a Vec<RpcFrameReceipt>>,
    }

    /// The log as it serialized when derived with its address, topics and data flattened.
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct FlattenedLog<'a> {
        #[serde(flatten)]
        log: &'a RpcLogInfo,
        #[serde(with = "serde_utils::u64::hex_str")]
        log_index: u64,
        removed: bool,
        transaction_hash: H256,
        #[serde(with = "serde_utils::u64::hex_str")]
        transaction_index: u64,
        block_hash: BlockHash,
        #[serde(with = "serde_utils::u64::hex_str")]
        block_number: BlockNumber,
        #[serde(with = "serde_utils::u64::hex_str")]
        block_timestamp: u64,
    }

    impl<'a> From<&'a RpcLog> for FlattenedLog<'a> {
        fn from(log: &'a RpcLog) -> Self {
            Self {
                log: &log.log,
                log_index: log.log_index,
                removed: log.removed,
                transaction_hash: log.transaction_hash,
                transaction_index: log.transaction_index,
                block_hash: log.block_hash,
                block_number: log.block_number,
                block_timestamp: log.block_timestamp,
            }
        }
    }

    impl<'a> From<&'a RpcReceipt> for FlattenedReceipt<'a> {
        fn from(receipt: &'a RpcReceipt) -> Self {
            Self {
                receipt: &receipt.receipt,
                logs: receipt.logs.iter().map(FlattenedLog::from).collect(),
                tx_info: &receipt.tx_info,
                block_info: &receipt.block_info,
                payer: receipt.payer,
                frame_receipts: receipt.frame_receipts.as_ref(),
            }
        }
    }

    fn log(seed: u8, topics: usize, data: &'static [u8]) -> Log {
        Log {
            address: Address::repeat_byte(seed),
            topics: (0..topics)
                .map(|topic| H256::repeat_byte(seed.wrapping_add(topic as u8)))
                .collect(),
            data: Bytes::from_static(data),
        }
    }

    /// Receipts of every transaction type, failed and succeeded, with no, one and several
    /// logs, with and without each field written only when present.
    fn receipts() -> Vec<RpcReceipt> {
        let tx_types = [
            TxType::Legacy,
            TxType::EIP2930,
            TxType::EIP1559,
            TxType::EIP4844,
            TxType::EIP7702,
            TxType::Privileged,
            TxType::FeeToken,
            TxType::Frame,
        ];
        let mut receipts = Vec::new();
        for (index, tx_type) in tx_types.into_iter().enumerate() {
            for logs in [
                vec![],
                vec![log(1, 0, b"")],
                vec![log(2, 4, b"\x00\xff"), log(3, 1, b"a")],
            ] {
                for succeeded in [false, true] {
                    let is_blob = tx_type == TxType::EIP4844;
                    let is_frame = tx_type == TxType::Frame;
                    let creates = index % 2 == 0;
                    receipts.push(RpcReceipt::new(
                        Receipt {
                            tx_type,
                            succeeded,
                            cumulative_gas_used: 21_000 * (index as u64 + 1),
                            logs: logs.clone(),
                            payer: is_frame.then(|| Address::repeat_byte(0x9a)),
                            frame_receipts: is_frame.then(|| {
                                vec![
                                    FrameReceipt {
                                        status: 1,
                                        gas_used: 7,
                                        state_gas_used: 3,
                                        logs: vec![log(4, 2, b"frame")],
                                    },
                                    FrameReceipt {
                                        status: 2,
                                        gas_used: 0,
                                        state_gas_used: 0,
                                        logs: vec![],
                                    },
                                ]
                            }),
                        },
                        RpcReceiptTxInfo {
                            transaction_hash: H256::repeat_byte(0x11),
                            transaction_index: index as u64,
                            from: Address::repeat_byte(0x22),
                            to: (!creates).then(|| Address::repeat_byte(0x33)),
                            contract_address: creates.then(|| Address::repeat_byte(0x44)),
                            gas_used: 21_000,
                            effective_gas_price: U256::from(1_000_000_007u64),
                            blob_gas_price: is_blob.then_some(U256::from(3)),
                            blob_gas_used: is_blob.then_some(131_072),
                        },
                        RpcReceiptBlockInfo {
                            block_hash: BlockHash::repeat_byte(0x55),
                            block_number: 0x1234_5678,
                        },
                        index as u64 * 3,
                        1_786_901_200,
                    ));
                }
            }
        }
        receipts
    }

    /// Every receipt SHALL serialize byte for byte as it did with its parts flattened, and
    /// SHALL deserialize back to a receipt that serializes to the same bytes.
    #[test]
    fn receipts_serialize_as_with_their_parts_flattened() {
        for receipt in receipts() {
            let written = serde_json::to_vec(&receipt).unwrap();
            let expected = serde_json::to_vec(&FlattenedReceipt::from(&receipt)).unwrap();
            assert_eq!(
                String::from_utf8(written.clone()).unwrap(),
                String::from_utf8(expected).unwrap()
            );
            let read: RpcReceipt = serde_json::from_slice(&written).unwrap();
            assert_eq!(serde_json::to_vec(&read).unwrap(), written);
        }
    }

    /// Every log SHALL serialize byte for byte as it did with its address, topics and data
    /// flattened, also inside a JSON tree.
    #[test]
    fn logs_serialize_as_with_their_info_flattened() {
        for receipt in receipts() {
            for log in &receipt.logs {
                let written = serde_json::to_vec(log).unwrap();
                assert_eq!(
                    written,
                    serde_json::to_vec(&FlattenedLog::from(log)).unwrap()
                );
                assert_eq!(
                    serde_json::to_value(log).unwrap(),
                    serde_json::to_value(FlattenedLog::from(log)).unwrap()
                );
                let read: RpcLog = serde_json::from_slice(&written).unwrap();
                assert_eq!(serde_json::to_vec(&read).unwrap(), written);
            }
        }
    }

    // EIP-8141: a frame transaction has no top-level recipient and creates nothing at the top level,
    // so a receipt must name neither. `Transaction::to()` reports the sender for one, which would
    // otherwise be presented as `to` and read by wallets as the account the transaction called.
    #[test]
    fn frame_transaction_receipt_names_neither_to_nor_contract_address() {
        let sender = Address::from(hex!("7435ed30a8b4aeb0877cef0c6e8cffe834eb865f"));
        let tx = Transaction::FrameTransaction(FrameTransaction {
            sender,
            max_fee: ethrex_common::U256::one(),
            max_priority_fee_per_gas: ethrex_common::U256::one(),
            ..Default::default()
        });

        let info =
            RpcReceiptTxInfo::from_transaction(tx, 0, 21_000, U256::zero(), Some(0)).unwrap();

        assert_eq!(info.from, sender);
        assert_eq!(info.to, None);
        assert_eq!(info.contract_address, None);
    }

    // EIP-8141 bounds a frame transaction's fee fields below 2**128, not 2**64: with a tip cap of
    // 2**64 and a max_fee covering it at a base fee of 1, its price per gas is 2**64 + 1, which
    // the receipt reports as a quantity like any other.
    #[test]
    fn frame_transaction_receipt_reports_a_price_per_gas_beyond_u64() {
        let mut tx = FrameTransaction {
            max_priority_fee_per_gas: U256::one() << 64,
            ..Default::default()
        };
        tx.max_fee = U256::from(tx.max_gas()) * ((U256::one() << 64) + 1);
        let gas_used = tx.max_gas();

        let info = RpcReceiptTxInfo::from_transaction(
            Transaction::FrameTransaction(tx),
            0,
            gas_used,
            U256::zero(),
            Some(1),
        )
        .expect("a price per gas past u64 is reported");

        assert_eq!(info.effective_gas_price, (U256::one() << 64) + 1);
        let json = serde_json::to_value(&info).expect("serialize");
        assert_eq!(json["effectiveGasPrice"], "0x10000000000000001");
    }

    // EIP-8141: gas a frame transaction leaves unused releases escrow its priority fee draws on,
    // so it pays more per gas used than the price `GASPRICE` reports. Its receipt reports what
    // its settlement charged: the base fee plus the priority fee paid per gas used.
    #[test]
    fn frame_transaction_receipt_reports_the_price_its_settlement_charged() {
        let base_fee = 7u64;
        let mut tx = FrameTransaction {
            max_priority_fee_per_gas: U256::from(10),
            ..Default::default()
        };
        let max_gas = tx.max_gas();
        // One wei per gas over the base fee: `GASPRICE` reports a price of eight.
        tx.max_fee = U256::from(max_gas) * U256::from(base_fee + 1);
        let gas_used = max_gas / 2;
        let budget = tx
            .fee_budget(U256::from(base_fee), U256::zero())
            .expect("the base fee is covered");
        assert_eq!(budget.gas_price, U256::from(base_fee + 1));
        let settlement = budget.settle(&tx, gas_used, U256::from(base_fee), U256::zero());
        let expected = U256::from(base_fee) + settlement.priority_fee_paid / U256::from(gas_used);
        assert!(expected > budget.gas_price);

        let info = RpcReceiptTxInfo::from_transaction(
            Transaction::FrameTransaction(tx),
            0,
            gas_used,
            U256::zero(),
            Some(base_fee),
        )
        .expect("a receipt");
        assert_eq!(info.effective_gas_price, expected);
    }

    // EIP-8141: a blob-carrying frame transaction's settlement burns its blob gas at the blob
    // base fee too, which its receipt reports apart, as `blobGasPrice` times `blobGasUsed`: its
    // price per gas is the base fee plus the priority fee paid per gas used, the blob gas left
    // out, so that a wallet adding the two parts counts the blob burn once.
    #[test]
    fn a_blob_carrying_frame_transaction_receipt_prices_its_gas_without_the_blob_burn() {
        let (base_fee, blob_base_fee) = (7u64, U256::from(1_000u64));
        let mut tx = FrameTransaction {
            max_priority_fee_per_gas: U256::from(10),
            blob_versioned_hashes: vec![H256::repeat_byte(1)],
            ..Default::default()
        };
        let max_gas = tx.max_gas();
        tx.max_fee = U256::from(max_gas) * U256::from(base_fee + 10)
            + U256::from(tx.blob_gas()) * blob_base_fee;
        let gas_used = max_gas / 2;
        let settlement = tx
            .fee_budget(U256::from(base_fee), blob_base_fee)
            .expect("both base fees are covered")
            .settle(&tx, gas_used, U256::from(base_fee), blob_base_fee);
        let expected = U256::from(base_fee) + settlement.priority_fee_paid / U256::from(gas_used);
        let with_the_blob_burn =
            (settlement.base_fee_paid + settlement.priority_fee_paid) / U256::from(gas_used);
        assert!(with_the_blob_burn > expected);

        let info = RpcReceiptTxInfo::from_transaction(
            Transaction::FrameTransaction(tx),
            0,
            gas_used,
            blob_base_fee,
            Some(base_fee),
        )
        .expect("a receipt");
        assert_eq!(info.effective_gas_price, expected);
        assert_eq!(info.blob_gas_price, Some(blob_base_fee));
    }

    // A block's blob base fee has no upper bound: a blob-carrying transaction's receipt reports
    // one past `u64` as a quantity like any other.
    #[test]
    fn a_receipt_reports_a_blob_gas_price_beyond_u64() {
        let tx = Transaction::FrameTransaction(FrameTransaction {
            max_fee: U256::MAX,
            blob_versioned_hashes: vec![H256::repeat_byte(1)],
            ..Default::default()
        });
        let blob_base_fee = U256::one() << 64;

        let info = RpcReceiptTxInfo::from_transaction(tx, 0, 21_000, blob_base_fee, Some(0))
            .expect("a blob gas price past u64 is reported");

        assert_eq!(info.blob_gas_price, Some(blob_base_fee));
        let json = serde_json::to_value(&info).expect("serialize");
        assert_eq!(json["blobGasPrice"], "0x10000000000000000");
    }

    // The execution-apis frame receipt: `gasUsed` is execution plus state gas, both parts are
    // reported, and each frame's logs are full log objects whose indexes continue the block-global
    // sequence across frames, as in the receipt's own `logs`.
    #[test]
    fn frame_receipts_follow_the_execution_apis_schema() {
        let log = |byte: u8| Log {
            address: Address::repeat_byte(byte),
            topics: vec![],
            data: Bytes::new(),
        };
        let receipt = RpcReceipt::new(
            Receipt {
                tx_type: TxType::Frame,
                succeeded: true,
                cumulative_gas_used: 100_000,
                logs: vec![log(1), log(2), log(3)],
                payer: Some(Address::repeat_byte(9)),
                frame_receipts: Some(vec![
                    FrameReceipt {
                        status: 1,
                        gas_used: 0x100,
                        state_gas_used: 0,
                        logs: vec![log(1)],
                    },
                    FrameReceipt {
                        status: 1,
                        gas_used: 0x100,
                        state_gas_used: 0x200,
                        logs: vec![],
                    },
                    FrameReceipt {
                        status: 1,
                        gas_used: 0x100,
                        state_gas_used: 0,
                        logs: vec![log(2), log(3)],
                    },
                ]),
            },
            RpcReceiptTxInfo {
                transaction_hash: H256::repeat_byte(7),
                transaction_index: 1,
                from: Address::zero(),
                to: None,
                contract_address: None,
                gas_used: 100_000,
                effective_gas_price: U256::one(),
                blob_gas_price: None,
                blob_gas_used: None,
            },
            RpcReceiptBlockInfo {
                block_hash: BlockHash::repeat_byte(8),
                block_number: 3,
            },
            4,
            1786901200,
        );

        let json = serde_json::to_value(&receipt).expect("serialize");
        let frames = json["frameReceipts"].as_array().expect("frame receipts");
        let second = frames[1].as_object().expect("frame receipt is an object");
        let mut keys: Vec<_> = second.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "executionGasUsed",
                "gasUsed",
                "logs",
                "stateGasUsed",
                "status"
            ]
        );
        assert_eq!(second["gasUsed"], "0x300");
        assert_eq!(second["executionGasUsed"], "0x100");
        assert_eq!(second["stateGasUsed"], "0x200");

        let frame_log_indexes: Vec<_> = frames
            .iter()
            .flat_map(|frame| frame["logs"].as_array().expect("frame logs").clone())
            .map(|log| log["logIndex"].clone())
            .collect();
        let receipt_log_indexes: Vec<_> = json["logs"]
            .as_array()
            .expect("receipt logs")
            .iter()
            .map(|log| log["logIndex"].clone())
            .collect();
        assert_eq!(frame_log_indexes, ["0x4", "0x5", "0x6"]);
        assert_eq!(frame_log_indexes, receipt_log_indexes);
        assert_eq!(frames[2]["logs"][1], json["logs"][2]);
    }

    // A frame transaction that carries blobs pays for blob gas like an EIP-4844 one, so its receipt
    // reports `blobGasUsed` and `blobGasPrice`. One without blobs reports neither.
    #[test]
    fn blob_carrying_frame_transaction_receipt_reports_blob_gas() {
        let frame_tx = |blob_versioned_hashes: Vec<H256>| {
            Transaction::FrameTransaction(FrameTransaction {
                // Enough to cover two blobs at a blob base fee of 3.
                max_fee: ethrex_common::U256::from(1_000_000_000u64),
                max_priority_fee_per_gas: ethrex_common::U256::one(),
                blob_versioned_hashes,
                ..Default::default()
            })
        };

        let with_blobs = RpcReceiptTxInfo::from_transaction(
            frame_tx(vec![H256::repeat_byte(1), H256::repeat_byte(2)]),
            0,
            21_000,
            U256::from(3),
            Some(0),
        )
        .unwrap();
        assert_eq!(with_blobs.blob_gas_used, Some(2 * GAS_PER_BLOB as u64));
        assert_eq!(with_blobs.blob_gas_price, Some(U256::from(3)));

        let without_blobs =
            RpcReceiptTxInfo::from_transaction(frame_tx(vec![]), 0, 21_000, U256::from(3), Some(0))
                .unwrap();
        assert_eq!(without_blobs.blob_gas_used, None);
        assert_eq!(without_blobs.blob_gas_price, None);
    }
}
