use ethrex_common::{
    Address, Bloom, Bytes, H256, U256,
    constants::GAS_PER_BLOB,
    evm::calculate_create_address,
    serde_utils,
    types::{
        BlockHash, BlockHeader, BlockNumber, FrameReceipt, Log, Receipt, Transaction, TxKind,
        TxType, bloom_from_logs,
    },
};
use ethrex_crypto::NativeCrypto;

use serde::{Deserialize, Serialize, Serializer, ser::SerializeMap};

use crate::{
    eth::block::no_blob_base_fee,
    types::flat::{FlatFields, HexBytes, HexU64},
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
    /// EIP-8141 frame status code: 0 = failure, 1 = success, 3 = skipped
    /// (atomic-batch failure). Serialized as a hex-encoded byte.
    #[serde(with = "serde_utils::u8::hex_str")]
    pub status: u8,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub gas_used: u64,
    pub logs: Vec<RpcLogInfo>,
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

impl From<FrameReceipt> for RpcFrameReceipt {
    fn from(fr: FrameReceipt) -> Self {
        Self {
            status: fr.status,
            gas_used: fr.gas_used,
            logs: fr.logs.into_iter().map(RpcLogInfo::from).collect(),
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
            post_state_root,
            cumulative_gas_used,
            logs,
            payer,
            frame_receipts,
        } = receipt;
        // As `RpcReceiptInfo::from`, which would need the logs the receipt hands over below.
        let receipt = RpcReceiptInfo {
            tx_type,
            status: succeeded,
            root: post_state_root,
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
        let frame_receipts =
            frame_receipts.map(|frs| frs.into_iter().map(RpcFrameReceipt::from).collect());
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

/// Serialized with `status` from Byzantium on and with `root` in its place before,
/// as the receipt itself carries one or the other (EIP-658).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcReceiptInfo {
    #[serde(rename = "type")]
    pub tx_type: TxType,
    /// Reads `false` from a receipt that has `root` instead.
    #[serde(with = "serde_utils::bool", default)]
    pub status: bool,
    /// The state root after the transaction, carried by receipts before Byzantium.
    #[serde(default)]
    pub root: Option<H256>,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub cumulative_gas_used: u64,
    pub logs_bloom: Bloom,
}

impl Serialize for RpcReceiptInfo {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("RpcReceiptInfo", 4)?;
        state.serialize_field("type", &self.tx_type)?;
        match &self.root {
            Some(root) => state.serialize_field("root", root)?,
            None => state.serialize_field("status", &format!("{:#x}", u8::from(self.status)))?,
        }
        state.serialize_field(
            "cumulativeGasUsed",
            &format!("{:#x}", self.cumulative_gas_used),
        )?;
        state.serialize_field("logsBloom", &self.logs_bloom)?;
        state.end()
    }
}

impl From<Receipt> for RpcReceiptInfo {
    fn from(receipt: Receipt) -> Self {
        Self {
            tx_type: receipt.tx_type,
            status: receipt.succeeded,
            root: receipt.post_state_root,
            cumulative_gas_used: receipt.cumulative_gas_used,
            logs_bloom: bloom_from_logs(&receipt.logs, &ethrex_crypto::NativeCrypto),
        }
    }
}

/// Serialized by hand, with the fields of its [`RpcLogInfo`] written inline as it names and
/// formats them (see [`RpcLogRef`]); deserialized with them flattened.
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
        RpcLogRef {
            address: self.log.address,
            topics: &self.log.topics,
            data: &self.log.data,
            log_index: self.log_index,
            removed: self.removed,
            transaction_hash: self.transaction_hash,
            transaction_index: self.transaction_index,
            block_hash: self.block_hash,
            block_number: self.block_number,
            block_timestamp: self.block_timestamp,
        }
        .serialize(serializer)
    }
}

/// What an [`RpcLog`] serializes as, borrowing the log.
pub(crate) struct RpcLogRef<'a> {
    pub(crate) address: Address,
    pub(crate) topics: &'a [H256],
    pub(crate) data: &'a [u8],
    pub(crate) log_index: u64,
    pub(crate) removed: bool,
    pub(crate) transaction_hash: H256,
    pub(crate) transaction_index: u64,
    pub(crate) block_hash: BlockHash,
    pub(crate) block_number: BlockNumber,
    pub(crate) block_timestamp: u64,
}

impl Serialize for RpcLogRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let RpcLogRef {
            address,
            topics,
            data,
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
        map.serialize_entry("address", address)?;
        map.serialize_entry("topics", topics)?;
        map.serialize_entry("data", &HexBytes(data))?;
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
    pub effective_gas_price: U256,
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "serde_utils::u256::deser_hex_str_opt",
        default = "Option::default"
    )]
    pub blob_gas_price: Option<U256>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "serde_utils::u64::hex_str_opt",
        default = "Option::default"
    )]
    pub blob_gas_used: Option<u64>,
}

impl RpcReceiptTxInfo {
    /// `block_blob_gas_price` is the blob base fee of the transaction's block, `None` if it is
    /// past 256 bits. Only a transaction with blobs reports it, and no such block has one.
    pub fn from_transaction(
        transaction: Transaction,
        index: u64,
        gas_used: u64,
        block_blob_gas_price: Option<U256>,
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
        block_blob_gas_price: Option<U256>,
        base_fee_per_gas: Option<u64>,
    ) -> Result<Self, RpcErr> {
        let nonce = transaction.nonce();
        // The transaction is in a block, so it passed that block's signature rules; one
        // from Frontier may carry a high `s` that later rules reject.
        let from = transaction
            .sender(&NativeCrypto)
            .or_else(|_| transaction.sender_allowing_high_s(&NativeCrypto))?;
        let effective_gas_price =
            transaction
                .effective_gas_price(base_fee_per_gas)
                .ok_or(RpcErr::Internal(
                    "Could not get effective gas price from tx".into(),
                ))?;
        let transaction_index = index;
        // An EIP-4844 transaction always has blobs. An EIP-8141 one can have them.
        let blobs = match &transaction {
            Transaction::EIP4844Transaction(tx) => Some(tx.blob_versioned_hashes.len()),
            Transaction::FrameTransaction(tx) if !tx.blob_versioned_hashes.is_empty() => {
                Some(tx.blob_versioned_hashes.len())
            }
            _ => None,
        };
        let (blob_gas_price, blob_gas_used) = match blobs {
            Some(blobs) => (
                Some(block_blob_gas_price.ok_or_else(no_blob_base_fee)?),
                Some(blobs as u64 * GAS_PER_BLOB as u64),
            ),
            None => (None, None),
        };
        let (contract_address, to) = match transaction.to() {
            TxKind::Create => (Some(calculate_create_address(from, nonce)), None),
            TxKind::Call(addr) => (None, Some(addr)),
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
                post_state_root: None,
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
                effective_gas_price: U256::from(157u64),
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
                post_state_root: None,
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
                            post_state_root: None,
                            cumulative_gas_used: 21_000 * (index as u64 + 1),
                            logs: logs.clone(),
                            payer: is_frame.then(|| Address::repeat_byte(0x9a)),
                            frame_receipts: is_frame.then(|| {
                                vec![
                                    FrameReceipt {
                                        status: 1,
                                        gas_used: 7,
                                        logs: vec![log(4, 2, b"frame")],
                                    },
                                    FrameReceipt {
                                        status: 3,
                                        gas_used: 0,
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

    #[test]
    fn receipt_effective_gas_price_of_2_pow_64_is_exact() {
        // Fixture state: a type-2 tx with tip = cap = 2^64, signed with eth-account, at base fee 1.
        let encoded = hex::decode(
            "02f874018089010000000000000000890100000000000000008252089411111111111111111111111111111111111111118080c001a006ccf7febd7372e3ad70bad765ee94af39a86b05bf4a412db1e7f51308d6b2b8a0672ff95d0feda38697cbfe2869b390bfbdfd8ebc1b7f7f60af608286f6bcadd6",
        )
        .unwrap();
        let tx = Transaction::decode_canonical(&encoded).unwrap();
        let info = RpcReceiptTxInfo::from_transaction(tx, 0, 21_000, None, Some(1)).unwrap();
        // Expected outcome: the price is min(2^64, 1 + 2^64) = 2^64, in full.
        assert_eq!(info.effective_gas_price, U256::from(u64::MAX) + 1);
        assert_eq!(
            serde_json::to_value(&info).unwrap()["effectiveGasPrice"],
            "0x10000000000000000"
        );
    }
}
