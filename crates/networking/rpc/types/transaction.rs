use crate::{
    types::flat::{FlatFields, HexU64Opt},
    utils::RpcErr,
};
use ethrex_common::{
    Address, H256, U256, serde_utils,
    types::{
        BlockHash, BlockNumber, EIP1559Transaction, EIP2930Transaction, EIP7702Transaction,
        EnvelopeTxType, FeeTokenTransaction, FrameTransaction, LegacyTransaction,
        PrivilegedL2Transaction, Transaction, WrappedEIP4844Transaction, WrappedFrameTransaction,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::{decode::RLPDecode, error::RLPDecodeError};
use serde::{Deserialize, Serialize, Serializer, ser::SerializeMap};
use serde_json::{Map, Value};

/// Serialized by hand, with the fields of its [`Transaction`] written inline as the
/// transaction writes them (see [`FlatFields`]); deserialized through
/// [`RpcTransactionFields`].
#[allow(unused)]
#[derive(Debug, Deserialize)]
#[serde(try_from = "RpcTransactionFields")]
pub struct RpcTransaction {
    pub tx: Transaction,
    block_number: Option<BlockNumber>,
    block_hash: Option<BlockHash>,
    from: Address,
    pub hash: H256,
    transaction_index: Option<u64>,
    /// The `gasPrice` the transaction has in its block (see [`Self::with_block_fees`]).
    /// `None` leaves the one the transaction writes itself.
    gas_price: Option<U256>,
}

/// An [`RpcTransaction`] as it is read, with its transaction's own fields still JSON.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RpcTransactionFields {
    #[serde(flatten)]
    tx: Map<String, Value>,
    #[serde(with = "serde_utils::u64::hex_str_opt")]
    block_number: Option<BlockNumber>,
    block_hash: Option<BlockHash>,
    from: Address,
    hash: H256,
    #[serde(with = "serde_utils::u64::hex_str_opt")]
    transaction_index: Option<u64>,
}

impl TryFrom<RpcTransactionFields> for RpcTransaction {
    type Error = serde_json::Error;

    fn try_from(fields: RpcTransactionFields) -> Result<Self, Self::Error> {
        let RpcTransactionFields {
            mut tx,
            block_number,
            block_hash,
            from,
            hash,
            transaction_index,
        } = fields;
        let gas_price = tx.get("gasPrice").cloned();
        // A frame transaction is read with its sender, which is `from` here.
        tx.insert("from".to_owned(), serde_json::to_value(from)?);
        let tx = serde_json::from_value(Value::Object(tx))?;
        // The types whose `gasPrice` depends on the block: the transaction does not hold it.
        let gas_price = match (&tx, gas_price) {
            (
                Transaction::EIP1559Transaction(_)
                | Transaction::EIP4844Transaction(_)
                | Transaction::EIP7702Transaction(_)
                | Transaction::FeeTokenTransaction(_)
                | Transaction::FrameTransaction(_),
                Some(gas_price),
            ) => serde_json::from_value(gas_price)?,
            _ => None,
        };
        Ok(RpcTransaction {
            tx,
            block_number,
            block_hash,
            from,
            hash,
            transaction_index,
            gas_price,
        })
    }
}

impl Serialize for RpcTransaction {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let RpcTransaction {
            tx,
            block_number,
            block_hash,
            from,
            hash,
            transaction_index,
            gas_price,
        } = self;
        // The transaction's own fields vary with its type, so the length is not given.
        let mut map = serializer.serialize_map(None)?;
        let fields = FlatFields(&mut map);
        match (tx, *gas_price) {
            (Transaction::EIP1559Transaction(tx), Some(gas_price)) => {
                tx.serialize_with_gas_price(gas_price, fields)?
            }
            (Transaction::EIP4844Transaction(tx), Some(gas_price)) => {
                tx.serialize_with_gas_price(gas_price, fields)?
            }
            (Transaction::EIP7702Transaction(tx), Some(gas_price)) => {
                tx.serialize_with_gas_price(gas_price, fields)?
            }
            (Transaction::FeeTokenTransaction(tx), Some(gas_price)) => {
                tx.serialize_with_gas_price(gas_price, fields)?
            }
            (Transaction::FrameTransaction(tx), Some(gas_price)) => {
                tx.serialize_with_gas_price(gas_price, fields)?
            }
            _ => tx.serialize(fields)?,
        }
        map.serialize_entry("blockNumber", &HexU64Opt(*block_number))?;
        map.serialize_entry("blockHash", block_hash)?;
        map.serialize_entry("from", from)?;
        map.serialize_entry("hash", hash)?;
        map.serialize_entry("transactionIndex", &HexU64Opt(*transaction_index))?;
        map.end()
    }
}

impl RpcTransaction {
    pub fn build(
        tx: Transaction,
        block_number: Option<BlockNumber>,
        block_hash: Option<BlockHash>,
        transaction_index: Option<usize>,
    ) -> Result<Self, RpcErr> {
        let from = tx.sender(&NativeCrypto)?;
        let hash = tx.hash(&NativeCrypto);
        let transaction_index = transaction_index.map(|n| n as u64);
        Ok(RpcTransaction {
            tx,
            block_number,
            block_hash,
            from,
            hash,
            transaction_index,
            gas_price: None,
        })
    }

    /// Prices the transaction in a block with these base fees: its `gasPrice` is then what
    /// it pays per gas there, the base fee and the tip its fee cap leaves room for, or, for
    /// a frame transaction, what `GASPRICE` returned to its frames, as EIP-8141 defines it.
    /// If the fees leave it invalid in that block, it is still the fee cap, or the most the
    /// frame transaction's budget pays per gas. Every transaction in a block needs this; the
    /// types with a gas price of their own keep it. The blob base fee prices only frame
    /// transactions.
    pub fn with_block_fees(mut self, base_fee_per_gas: Option<u64>, blob_base_fee: U256) -> Self {
        self.gas_price = match &self.tx {
            Transaction::FrameTransaction(tx) => tx
                .fee_budget(
                    U256::from(base_fee_per_gas.unwrap_or_default()),
                    blob_base_fee,
                )
                .map(|budget| budget.gas_price),
            Transaction::EIP1559Transaction(_)
            | Transaction::EIP4844Transaction(_)
            | Transaction::EIP7702Transaction(_)
            | Transaction::FeeTokenTransaction(_) => self.tx.effective_gas_price(base_fee_per_gas),
            Transaction::LegacyTransaction(_)
            | Transaction::EIP2930Transaction(_)
            | Transaction::PrivilegedL2Transaction(_) => None,
        };
        self
    }

    /// Like [`RpcTransaction::build`] but with the sender provided by the
    /// caller. `eth_simulateV1` transactions carry zeroed signatures, so the
    /// sender cannot be recovered from them.
    pub fn build_with_sender(
        tx: Transaction,
        block_number: Option<BlockNumber>,
        block_hash: Option<BlockHash>,
        transaction_index: Option<usize>,
        from: Address,
    ) -> Self {
        let hash = tx.hash(&NativeCrypto);
        Self::build_with_sender_and_hash(
            tx,
            block_number,
            block_hash,
            transaction_index,
            from,
            hash,
        )
    }

    /// Like [`RpcTransaction::build_with_sender`], for a caller that already knows the
    /// transaction's hash, such as the mempool.
    pub fn build_with_sender_and_hash(
        tx: Transaction,
        block_number: Option<BlockNumber>,
        block_hash: Option<BlockHash>,
        transaction_index: Option<usize>,
        from: Address,
        hash: H256,
    ) -> Self {
        RpcTransaction {
            tx,
            block_number,
            block_hash,
            from,
            hash,
            transaction_index: transaction_index.map(|n| n as u64),
            gas_price: None,
        }
    }
}

#[derive(Debug)]
pub enum SendRawTransactionRequest {
    Legacy(LegacyTransaction),
    EIP2930(EIP2930Transaction),
    EIP1559(EIP1559Transaction),
    EIP4844(WrappedEIP4844Transaction),
    EIP7702(EIP7702Transaction),
    PrivilegedL2(PrivilegedL2Transaction),
    FeeToken(FeeTokenTransaction),
    Frame(FrameTransaction),
    /// A blob-carrying frame transaction in its EIP-7594 network wrapper.
    FrameWithBlobs(WrappedFrameTransaction),
}

impl SendRawTransactionRequest {
    pub fn to_transaction(&self) -> Transaction {
        match self {
            SendRawTransactionRequest::Legacy(t) => Transaction::LegacyTransaction(t.clone()),
            SendRawTransactionRequest::EIP1559(t) => Transaction::EIP1559Transaction(t.clone()),
            SendRawTransactionRequest::EIP2930(t) => Transaction::EIP2930Transaction(t.clone()),
            SendRawTransactionRequest::EIP4844(t) => Transaction::EIP4844Transaction(t.tx.clone()),
            SendRawTransactionRequest::EIP7702(t) => Transaction::EIP7702Transaction(t.clone()),
            SendRawTransactionRequest::PrivilegedL2(t) => {
                Transaction::PrivilegedL2Transaction(t.clone())
            }
            SendRawTransactionRequest::FeeToken(t) => Transaction::FeeTokenTransaction(t.clone()),
            SendRawTransactionRequest::Frame(t) => Transaction::FrameTransaction(t.clone()),
            SendRawTransactionRequest::FrameWithBlobs(t) => {
                Transaction::FrameTransaction(t.tx.clone())
            }
        }
    }

    pub fn decode_canonical(bytes: &[u8]) -> Result<Self, RLPDecodeError> {
        // Look at the first byte to check if it corresponds to a TransactionType
        match bytes.first() {
            // First byte is a valid TransactionType https://eips.ethereum.org/EIPS/eip-2718#transactiontype-only-goes-up-to-0x7f
            Some(tx_type) if *tx_type <= 0x7f => {
                // Decode tx based on type
                let tx_bytes = &bytes[1..];

                // `from_type_byte` is the single gate for valid envelope types: it rejects 0x00
                // (legacy is the bare-list branch below) and any unassigned type byte.
                match EnvelopeTxType::from_type_byte(*tx_type)? {
                    EnvelopeTxType::EIP2930 => {
                        EIP2930Transaction::decode(tx_bytes).map(SendRawTransactionRequest::EIP2930)
                    }
                    EnvelopeTxType::EIP1559 => {
                        EIP1559Transaction::decode(tx_bytes).map(SendRawTransactionRequest::EIP1559)
                    }
                    EnvelopeTxType::EIP4844 => WrappedEIP4844Transaction::decode(tx_bytes)
                        .map(SendRawTransactionRequest::EIP4844),
                    EnvelopeTxType::EIP7702 => {
                        EIP7702Transaction::decode(tx_bytes).map(SendRawTransactionRequest::EIP7702)
                    }
                    EnvelopeTxType::Frame if WrappedFrameTransaction::is_wrapped(tx_bytes)? => {
                        WrappedFrameTransaction::decode(tx_bytes)
                            .map(SendRawTransactionRequest::FrameWithBlobs)
                    }
                    EnvelopeTxType::Frame => {
                        FrameTransaction::decode(tx_bytes).map(SendRawTransactionRequest::Frame)
                    }
                    EnvelopeTxType::FeeToken => FeeTokenTransaction::decode(tx_bytes)
                        .map(SendRawTransactionRequest::FeeToken),
                    EnvelopeTxType::Privileged => PrivilegedL2Transaction::decode(tx_bytes)
                        .map(SendRawTransactionRequest::PrivilegedL2),
                }
            }
            // LegacyTransaction
            _ => LegacyTransaction::decode(bytes).map(SendRawTransactionRequest::Legacy),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::{
        Bytes, U256,
        types::{AuthorizationTuple, EIP4844Transaction, Frame, TxKind},
    };

    /// The transaction as it serialized when derived with its `Transaction` flattened: the
    /// oracle its hand-written serialization must match byte for byte.
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct FlattenedTransaction<'a> {
        #[serde(flatten)]
        tx: &'a Transaction,
        #[serde(with = "serde_utils::u64::hex_str_opt")]
        block_number: Option<BlockNumber>,
        block_hash: Option<BlockHash>,
        from: Address,
        hash: H256,
        #[serde(with = "serde_utils::u64::hex_str_opt")]
        transaction_index: Option<u64>,
    }

    impl<'a> From<&'a RpcTransaction> for FlattenedTransaction<'a> {
        fn from(tx: &'a RpcTransaction) -> Self {
            Self {
                tx: &tx.tx,
                block_number: tx.block_number,
                block_hash: tx.block_hash,
                from: tx.from,
                hash: tx.hash,
                transaction_index: tx.transaction_index,
            }
        }
    }

    /// One transaction of every type, with the fields that vary within a type set both ways
    /// across them: a call and a creation, empty and non-empty lists and data.
    fn transactions() -> Vec<Transaction> {
        let access_list = vec![
            (
                Address::repeat_byte(0xaa),
                vec![H256::repeat_byte(1), H256::repeat_byte(2)],
            ),
            (Address::repeat_byte(0xbb), vec![]),
        ];
        let call = TxKind::Call(Address::repeat_byte(0x0c));
        vec![
            Transaction::LegacyTransaction(LegacyTransaction {
                nonce: 1,
                gas_price: U256::from(7),
                gas: 21_000,
                to: call.clone(),
                value: U256::from(5),
                data: Bytes::from_static(b"\x01\x02"),
                v: U256::from(37),
                r: U256::from(9),
                s: U256::from(10),
                ..Default::default()
            }),
            Transaction::LegacyTransaction(LegacyTransaction {
                nonce: 0,
                gas_price: U256::zero(),
                gas: 53_000,
                to: TxKind::Create,
                v: U256::from(27),
                ..Default::default()
            }),
            Transaction::EIP2930Transaction(EIP2930Transaction {
                chain_id: 1,
                nonce: 2,
                gas_price: U256::from(1_000_000_000u64),
                gas_limit: 30_000,
                to: call.clone(),
                value: U256::MAX,
                data: Bytes::new(),
                access_list: access_list.clone(),
                signature_y_parity: U256::one(),
                signature_r: U256::from(3),
                signature_s: U256::from(4),
                ..Default::default()
            }),
            Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 17_000,
                nonce: 3,
                max_priority_fee_per_gas: 2,
                max_fee_per_gas: 100,
                gas_limit: 40_000,
                to: TxKind::Create,
                value: U256::zero(),
                data: Bytes::from_static(&[0x60; 40]),
                access_list: vec![],
                ..Default::default()
            }),
            Transaction::EIP4844Transaction(EIP4844Transaction {
                chain_id: 1,
                nonce: 4,
                max_priority_fee_per_gas: 1,
                max_fee_per_gas: 50,
                gas: 21_000,
                to: Address::repeat_byte(0x0d),
                max_fee_per_blob_gas: U256::from(9),
                blob_versioned_hashes: vec![H256::repeat_byte(0x01), H256::repeat_byte(0x02)],
                access_list: access_list.clone(),
                ..Default::default()
            }),
            Transaction::EIP7702Transaction(EIP7702Transaction {
                chain_id: 1,
                nonce: 5,
                max_priority_fee_per_gas: 1,
                max_fee_per_gas: 50,
                gas_limit: 60_000,
                to: Address::repeat_byte(0x0e),
                authorization_list: vec![AuthorizationTuple {
                    chain_id: U256::one(),
                    address: Address::repeat_byte(0x0f),
                    nonce: 6,
                    y_parity: U256::zero(),
                    r_signature: U256::from(11),
                    s_signature: U256::from(12),
                }],
                ..Default::default()
            }),
            Transaction::PrivilegedL2Transaction(PrivilegedL2Transaction {
                chain_id: 65_536_999,
                nonce: 7,
                max_priority_fee_per_gas: 0,
                max_fee_per_gas: 0,
                gas_limit: 100_000,
                to: call.clone(),
                value: U256::from(1),
                data: Bytes::from_static(b"deposit"),
                from: Address::repeat_byte(0x10),
                ..Default::default()
            }),
            Transaction::FeeTokenTransaction(FeeTokenTransaction {
                chain_id: 1,
                nonce: 8,
                max_priority_fee_per_gas: 3,
                max_fee_per_gas: 30,
                gas_limit: 70_000,
                to: call,
                fee_token: Address::repeat_byte(0x11),
                access_list,
                ..Default::default()
            }),
            Transaction::FrameTransaction(FrameTransaction {
                chain_id: U256::one(),
                nonce: 9,
                sender: Address::repeat_byte(0x12),
                frames: vec![
                    Frame {
                        mode: 1,
                        flags: 0,
                        target: Address::repeat_byte(0x12),
                        gas_limit: 50_000,
                        state_gas_limit: 0,
                        value: U256::zero(),
                        data: Bytes::from_static(b"verify"),
                    },
                    Frame {
                        mode: 2,
                        flags: 1,
                        target: Address::repeat_byte(0x13),
                        gas_limit: 80_000,
                        state_gas_limit: 25_000,
                        value: U256::from(100),
                        data: Bytes::new(),
                    },
                ],
                max_fee: U256::from(40_000_000),
                max_priority_fee_per_gas: U256::from(4),
                blob_versioned_hashes: vec![H256::repeat_byte(0x03)],
                ..Default::default()
            }),
        ]
    }

    /// Every transaction type, in a block and pending, SHALL serialize byte for byte as it
    /// did with its `Transaction` flattened.
    #[test]
    fn transactions_serialize_as_with_the_transaction_flattened() {
        for tx in transactions() {
            for (block_number, block_hash, index) in [
                (Some(0x10_0000), Some(BlockHash::repeat_byte(0x77)), Some(3)),
                (None, None, None),
            ] {
                let rpc_tx = RpcTransaction::build_with_sender_and_hash(
                    tx.clone(),
                    block_number,
                    block_hash,
                    index,
                    Address::repeat_byte(0x99),
                    H256::repeat_byte(0x88),
                );
                let written = serde_json::to_vec(&rpc_tx).unwrap();
                let expected = serde_json::to_vec(&FlattenedTransaction::from(&rpc_tx)).unwrap();
                assert_eq!(
                    String::from_utf8(written).unwrap(),
                    String::from_utf8(expected).unwrap()
                );
                assert_eq!(
                    serde_json::to_value(&rpc_tx).unwrap(),
                    serde_json::to_value(FlattenedTransaction::from(&rpc_tx)).unwrap()
                );
            }
        }
    }

    /// A transaction of a type that reads back from JSON SHALL serialize to the same bytes
    /// once read back, also priced in a block.
    #[test]
    fn transactions_read_back_serialize_to_the_same_bytes() {
        for tx in transactions().into_iter().filter(|tx| {
            matches!(
                tx,
                Transaction::LegacyTransaction(_)
                    | Transaction::EIP2930Transaction(_)
                    | Transaction::EIP1559Transaction(_)
                    | Transaction::EIP4844Transaction(_)
                    | Transaction::EIP7702Transaction(_)
                    | Transaction::FeeTokenTransaction(_)
                    | Transaction::FrameTransaction(_)
            )
        }) {
            let build = || {
                RpcTransaction::build_with_sender_and_hash(
                    tx.clone(),
                    Some(1),
                    Some(BlockHash::repeat_byte(0x77)),
                    Some(0),
                    Address::repeat_byte(0x99),
                    H256::repeat_byte(0x88),
                )
            };
            for rpc_tx in [build(), build().with_block_fees(Some(7), U256::from(3))] {
                let written = serde_json::to_vec(&rpc_tx).unwrap();
                let read: RpcTransaction = serde_json::from_slice(&written).unwrap();
                assert_eq!(serde_json::to_vec(&read).unwrap(), written);
            }
        }
    }

    /// Every EIP-8141 transaction hash vector, served as `eth_getTransactionByHash`
    /// serializes it, reads back as the transaction it was, its sender taken from
    /// `from`: the same fields, transaction hash and payload hash, and the same JSON.
    /// A frame `mode` or `flags` that does not fit in a byte is refused, not truncated.
    #[test]
    fn a_served_frame_transaction_reads_back_as_itself() {
        let vectors: Vec<serde_json::Value> = serde_json::from_str(include_str!(
            "../../../common/types/testdata/eip8141_transaction_hash_vectors.json"
        ))
        .unwrap();
        assert!(!vectors.is_empty());
        for vector in &vectors {
            let name = vector["name"].as_str().unwrap();
            let raw = hex::decode(
                vector["rawTransaction"]
                    .as_str()
                    .unwrap()
                    .trim_start_matches("0x"),
            )
            .unwrap();
            let tx = Transaction::decode_canonical(&raw).unwrap();
            let served =
                RpcTransaction::build(tx.clone(), Some(7), Some(H256::repeat_byte(3)), Some(1))
                    .unwrap();
            let json = serde_json::to_value(&served).unwrap();
            let read: RpcTransaction = serde_json::from_value(json.clone()).unwrap();
            assert_eq!(read.tx, tx, "{name}");
            assert_eq!(read.hash, served.hash, "{name}");
            assert_eq!(
                read.tx.hash(&NativeCrypto),
                tx.hash(&NativeCrypto),
                "{name}"
            );
            assert_eq!(
                read.tx.try_payload_hash(&NativeCrypto),
                tx.try_payload_hash(&NativeCrypto),
                "{name}"
            );
            assert_eq!(read.tx.encode_canonical_to_vec(), raw, "{name}");
            assert_eq!(serde_json::to_value(&read).unwrap(), json, "{name}");

            for field in ["mode", "flags"] {
                let mut wide = json.clone();
                wide["frames"][0][field] = serde_json::json!("0x103");
                assert!(
                    serde_json::from_value::<RpcTransaction>(wide).is_err(),
                    "{name}: a {field} of 0x103 was read"
                );
            }
        }
    }

    /// A frame transaction whose standard gas limit is above its calldata floor:
    /// `12_000 + 2 * 475` of fixed costs, 36 of data and 155_000 of budgets, 167_986 in
    /// all. Its budget pays 10 per gas.
    fn frame_transaction() -> FrameTransaction {
        FrameTransaction {
            chain_id: U256::one(),
            nonce: 9,
            sender: Address::repeat_byte(0x11),
            frames: vec![
                Frame {
                    mode: 1,
                    flags: 3,
                    target: Address::repeat_byte(0x11),
                    gas_limit: 50_000,
                    state_gas_limit: 0,
                    value: U256::zero(),
                    data: Bytes::new(),
                },
                Frame {
                    mode: 2,
                    flags: 0,
                    target: Address::repeat_byte(0x22),
                    gas_limit: 80_000,
                    state_gas_limit: 25_000,
                    value: U256::zero(),
                    data: Bytes::from_static(&[0, 1, 2]),
                },
            ],
            max_fee: U256::from(1_738_104),
            max_priority_fee_per_gas: U256::from(2),
            ..Default::default()
        }
    }

    fn pending_json(tx: &FrameTransaction) -> String {
        let tx = RpcTransaction::build_with_sender_and_hash(
            Transaction::FrameTransaction(tx.clone()),
            None,
            None,
            None,
            tx.sender,
            H256::repeat_byte(0x88),
        );
        serde_json::to_string(&tx).unwrap()
    }

    /// A pending frame transaction SHALL serialize to these keys and values and no others,
    /// each key once: the text is compared, since a JSON tree would drop a repeated key.
    #[test]
    fn a_pending_frame_transaction_has_the_fields_other_clients_give_it() {
        let mut tx = frame_transaction();
        let tail = r#","blockNumber":null,"blockHash":null,"from":"0x1111111111111111111111111111111111111111","hash":"0x8888888888888888888888888888888888888888888888888888888888888888","transactionIndex":null}"#;
        let head = r#"{"type":"0x6","chainId":"0x1","nonce":"0x9","gas":"0x29032","to":null,"value":"0x0","input":"0x","gasPrice":"0xa","#;
        let frames = r#""frames":[{"mode":"0x1","flags":"0x3","target":"0x1111111111111111111111111111111111111111","executionGas":"0xc350","stateGas":"0x0","value":"0x0","data":"0x"},{"mode":"0x2","flags":"0x0","target":"0x2222222222222222222222222222222222222222","executionGas":"0x13880","stateGas":"0x61a8","value":"0x0","data":"0x000102"}],"maxFee":"0x1a8578","maxPriorityFeePerGas":"0x2","#;
        assert_eq!(
            pending_json(&tx),
            format!(r#"{head}{frames}"blobVersionedHashes":[]{tail}"#)
        );

        // Nonce keys, which a later fork may allow, are given when there are some.
        tx.nonce_keys = vec![U256::zero(), U256::from(0x1f)];
        tx.blob_versioned_hashes = vec![H256::repeat_byte(0x01)];
        assert_eq!(
            pending_json(&tx),
            format!(
                r#"{head}"nonceKeys":["0x0","0x1f"],{frames}"blobVersionedHashes":["0x0101010101010101010101010101010101010101010101010101010101010101"]{tail}"#
            )
        );
    }

    /// `gas` SHALL be EIP-8141's `max_gas` also when the calldata floor sets it, and the
    /// pending `gasPrice` the budget spread over it. The floor of a frame with 1,000 bytes
    /// of data and 70 of other fields is `12_000 + 64 * 1_070`, plus 7 of state gas: 80_487,
    /// where its standard gas limit is 16_483.
    #[test]
    fn the_gas_of_a_frame_transaction_includes_its_calldata_floor() {
        let tx = FrameTransaction {
            frames: vec![Frame {
                mode: 1,
                flags: 3,
                target: Address::repeat_byte(0x11),
                gas_limit: 1,
                state_gas_limit: 7,
                value: U256::zero(),
                data: Bytes::from(vec![0; 1000]),
            }],
            max_fee: U256::from(80_487 * 4 - 1),
            ..frame_transaction()
        };
        assert_eq!(tx.standard_gas_limit(), 16_483);
        let json: Value = serde_json::from_str(&pending_json(&tx)).unwrap();
        assert_eq!(json["gas"], "0x13a67");
        assert_eq!(json["gasPrice"], "0x3");
    }

    /// A frame transaction read back from JSON SHALL be the one written, sender included,
    /// and keep the `gasPrice` it was given in its block, which it does not hold itself.
    #[test]
    fn a_frame_transaction_in_a_block_reads_back_as_written() {
        let with_blob = FrameTransaction {
            blob_versioned_hashes: vec![H256::repeat_byte(0x01)],
            nonce_keys: vec![U256::one()],
            ..frame_transaction()
        };
        for (tx, gas_price) in [(frame_transaction(), "0x9"), (with_blob, "0x8")] {
            let tx = Transaction::FrameTransaction(tx);
            let mined = RpcTransaction::build(tx.clone(), Some(1), Some(H256::zero()), Some(0))
                .unwrap()
                .with_block_fees(Some(7), U256::from(3));
            let written = serde_json::to_string(&mined).unwrap();
            assert_eq!(written.matches(r#""gasPrice":"#).count(), 1, "{written}");
            assert!(
                written.contains(&format!(r#""gasPrice":"{gas_price}""#)),
                "{written}"
            );
            let read: RpcTransaction = serde_json::from_str(&written).unwrap();
            assert_eq!(read.tx, tx);
            assert_eq!(read.hash, tx.hash(&NativeCrypto));
            assert_eq!(serde_json::to_string(&read).unwrap(), written);

            // A second name for the sender must agree with the first.
            let mut json: Value = serde_json::from_str(&written).unwrap();
            json["sender"] = serde_json::json!(format!("{:#x}", Address::repeat_byte(0x5e)));
            assert!(serde_json::from_value::<RpcTransaction>(json).is_err());
        }
    }

    /// The `gasPrice` a transaction in a block with these base fees is written with, which
    /// SHALL be its only one.
    fn gas_price_in_block(tx: Transaction, base_fee: Option<u64>, blob_base_fee: u64) -> String {
        let tx = RpcTransaction::build_with_sender_and_hash(
            tx,
            Some(1),
            Some(H256::zero()),
            Some(0),
            Address::zero(),
            H256::zero(),
        )
        .with_block_fees(base_fee, U256::from(blob_base_fee));
        let written = serde_json::to_string(&tx).unwrap();
        assert_eq!(written.matches(r#""gasPrice":"#).count(), 1, "{written}");
        let json: Value = serde_json::from_str(&written).unwrap();
        json["gasPrice"].as_str().unwrap().to_owned()
    }

    /// Block fees SHALL price every type that has a fee cap or a budget at what it pays per
    /// gas in the block, and leave the gas price of the others.
    #[test]
    fn block_fees_price_the_types_without_a_gas_price_of_their_own() {
        // In the order of `transactions`, in a block of base fee 7 and blob base fee 3. The
        // budget of the frame transaction leaves its whole tip of 4.
        let expected = [
            ("Legacy", "0x7"),
            ("Legacy", "0x0"),
            ("EIP2930", "0x3b9aca00"),
            ("EIP1559", "0x9"),
            ("EIP4844", "0x8"),
            ("EIP7702", "0x8"),
            ("Privileged", "0x0"),
            ("FeeToken", "0xa"),
            ("Frame", "0xb"),
        ];
        let transactions = transactions();
        assert_eq!(transactions.len(), expected.len());
        for (tx, (tx_type, gas_price)) in transactions.into_iter().zip(expected) {
            assert_eq!(tx.tx_type().to_string(), tx_type);
            assert_eq!(gas_price_in_block(tx, Some(7), 3), gas_price, "{tx_type}");
        }
    }

    /// The price SHALL stop at the fee cap, and be the cap where there is no price to give: in
    /// a block whose base fee is above it, as in no valid block, or one without a base fee.
    #[test]
    fn the_gas_price_in_a_block_is_at_most_the_fee_cap() {
        let tx = |max_fee_per_gas, max_priority_fee_per_gas| {
            Transaction::EIP1559Transaction(EIP1559Transaction {
                max_fee_per_gas,
                max_priority_fee_per_gas,
                ..Default::default()
            })
        };
        for (cap, tip, base_fee, gas_price) in [
            (100, 2, Some(98), "0x64"),
            (100, 2, Some(99), "0x64"),
            (100, 2, Some(100), "0x64"),
            (100, 2, Some(101), "0x64"),
            (100, 2, Some(u64::MAX), "0x64"),
            (100, 2, None, "0x64"),
            (100, 2, Some(0), "0x2"),
            (u64::MAX, u64::MAX, Some(u64::MAX), "0xffffffffffffffff"),
            (u64::MAX, u64::MAX, Some(1), "0xffffffffffffffff"),
        ] {
            assert_eq!(
                gas_price_in_block(tx(cap, tip), base_fee, 3),
                gas_price,
                "cap {cap}, tip {tip}, base fee {base_fee:?}"
            );
        }
    }

    /// A transaction read without a `gasPrice`, or with a null one, SHALL be written with its
    /// fee cap, and one with a malformed `gasPrice` SHALL be refused.
    #[test]
    fn a_missing_gas_price_reads_as_the_fee_cap() {
        let tx = transactions().swap_remove(3);
        let tx = RpcTransaction::build_with_sender_and_hash(
            tx,
            Some(1),
            Some(H256::zero()),
            Some(0),
            Address::zero(),
            H256::zero(),
        );
        let json = serde_json::to_value(tx.with_block_fees(Some(7), U256::zero())).unwrap();
        assert_eq!(json["gasPrice"], "0x9");
        let read = |gas_price: Option<Value>| {
            let mut json = json.clone();
            match gas_price {
                Some(gas_price) => json["gasPrice"] = gas_price,
                None => drop(json.as_object_mut().unwrap().remove("gasPrice")),
            }
            serde_json::from_value::<RpcTransaction>(json)
                .map(|tx| serde_json::to_value(tx).unwrap()["gasPrice"].clone())
        };
        assert_eq!(read(None).unwrap(), "0x64");
        assert_eq!(read(Some(Value::Null)).unwrap(), "0x64");
        assert!(read(Some("nine".into())).is_err());
    }

    // The execution-apis frame transaction schema names the frame fields `target`, `executionGas`
    // and `stateGas`, and carries the sender as `from`, like every other transaction type. A
    // `sender` key would repeat `from` under a name the schema does not define.
    #[test]
    fn frame_transaction_json_follows_the_execution_apis_schema() {
        let sender = Address::repeat_byte(0x11);
        let target = Address::repeat_byte(0x22);
        let tx = Transaction::FrameTransaction(FrameTransaction {
            sender,
            frames: vec![Frame {
                mode: 2,
                flags: 0,
                target,
                gas_limit: 0x5208,
                state_gas_limit: 0x100,
                value: U256::one(),
                data: Bytes::from_static(&[0xab]),
            }],
            ..Default::default()
        });

        let json = serde_json::to_value(RpcTransaction::build(tx, None, None, None).unwrap())
            .expect("serialize");

        assert_eq!(json["from"], format!("{sender:#x}"));
        assert!(json.get("sender").is_none(), "the sender is `from` only");
        assert_eq!(
            json["frames"][0],
            serde_json::json!({
                "mode": "0x2",
                "flags": "0x0",
                "target": format!("{target:#x}"),
                "executionGas": "0x5208",
                "stateGas": "0x100",
                "value": "0x1",
                "data": "0xab",
            })
        );
    }
}
