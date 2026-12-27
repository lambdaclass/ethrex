use crate::{
    types::flat::{FlatFields, HexU64Opt},
    utils::RpcErr,
};
use ethrex_common::{
    Address, H256, U256, serde_utils,
    types::{
        BlockHash, BlockNumber, EIP1559Transaction, EIP2930Transaction, EIP7702Transaction,
        EnvelopeTxType, FeeTokenTransaction, FrameTransaction, LegacyTransaction,
        PrivilegedL2Transaction, Transaction, WrappedEIP4844Transaction,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::{decode::RLPDecode, error::RLPDecodeError};
use serde::{Deserialize, Serialize, Serializer, ser::SerializeMap};

/// Serialized by hand, with the fields of its [`Transaction`] written inline as the
/// transaction writes them (see [`FlatFields`]); deserialized with them flattened.
#[allow(unused)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcTransaction {
    #[serde(flatten)]
    pub tx: Transaction,
    #[serde(with = "serde_utils::u64::hex_str_opt")]
    block_number: Option<BlockNumber>,
    block_hash: Option<BlockHash>,
    from: Address,
    pub hash: H256,
    #[serde(with = "serde_utils::u64::hex_str_opt")]
    transaction_index: Option<u64>,
    // Transaction also reads gasPrice for legacy and EIP-2930 transactions.
    #[serde(flatten)]
    price: RpcGasPrice,
}

#[derive(Debug, Default, Deserialize)]
struct RpcGasPrice {
    #[serde(rename = "gasPrice")]
    gas_price: Option<U256>,
}

impl Serialize for RpcTransaction {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        RpcTransactionRef {
            gas_price: self.price.gas_price,
            tx: &self.tx,
            block_number: self.block_number,
            block_hash: self.block_hash,
            from: self.from,
            hash: self.hash,
            transaction_index: self.transaction_index,
        }
        .serialize(serializer)
    }
}

/// What an [`RpcTransaction`] serializes as, borrowing the transaction.
pub(crate) struct RpcTransactionRef<'a> {
    pub(crate) gas_price: Option<U256>,
    pub(crate) tx: &'a Transaction,
    pub(crate) block_number: Option<BlockNumber>,
    pub(crate) block_hash: Option<BlockHash>,
    pub(crate) from: Address,
    pub(crate) hash: H256,
    pub(crate) transaction_index: Option<u64>,
}

impl Serialize for RpcTransactionRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use Transaction::{EIP1559Transaction, EIP4844Transaction, EIP7702Transaction};

        let RpcTransactionRef {
            gas_price,
            tx,
            block_number,
            block_hash,
            from,
            hash,
            transaction_index,
        } = self;
        // The transaction's own fields vary with its type, so the length is not given.
        let mut map = serializer.serialize_map(None)?;
        let fields = FlatFields(&mut map);
        match (*tx, *gas_price) {
            (EIP1559Transaction(tx), Some(price)) => tx.serialize_rpc(fields, price)?,
            (EIP4844Transaction(tx), Some(price)) => tx.serialize_rpc(fields, price)?,
            (EIP7702Transaction(tx), Some(price)) => tx.serialize_rpc(fields, price)?,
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
    /// Only these transaction types use the block's base fee to serialize gasPrice.
    pub fn needs_base_fee(&self) -> bool {
        matches!(
            self.tx,
            Transaction::EIP1559Transaction(_)
                | Transaction::EIP4844Transaction(_)
                | Transaction::EIP7702Transaction(_)
        )
    }

    /// Pending transactions keep the fee cap written by Transaction.
    pub fn set_base_fee(&mut self, base_fee_per_gas: Option<u64>) {
        self.price.gas_price = self.tx.effective_gas_price(base_fee_per_gas);
    }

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
            price: RpcGasPrice::default(),
            tx,
            block_number,
            block_hash,
            from,
            hash,
            transaction_index,
        })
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
            price: RpcGasPrice::default(),
            tx,
            block_number,
            block_hash,
            from,
            hash,
            transaction_index: transaction_index.map(|n| n as u64),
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
        types::{AuthorizationTuple, EIP4844Transaction, Frame, FrameSignature, TxKind},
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
                max_priority_fee_per_gas: U256::from(2u64),
                max_fee_per_gas: U256::from(100u64),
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
                max_priority_fee_per_gas: U256::from(1u64),
                max_fee_per_gas: U256::from(50u64),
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
                max_priority_fee_per_gas: U256::from(1u64),
                max_fee_per_gas: U256::from(50u64),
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
                chain_id: 1,
                nonce: 9,
                sender: Address::repeat_byte(0x12),
                frames: vec![
                    Frame {
                        mode: 1,
                        flags: 0,
                        target: None,
                        gas_limit: 50_000,
                        value: U256::zero(),
                        data: Bytes::from_static(b"verify"),
                    },
                    Frame {
                        mode: 2,
                        flags: 1,
                        target: Some(Address::repeat_byte(0x13)),
                        gas_limit: 80_000,
                        value: U256::from(100),
                        data: Bytes::new(),
                    },
                ],
                signatures: vec![FrameSignature {
                    scheme: 0,
                    signer: Some(Address::repeat_byte(0x14)),
                    msg: Bytes::from_static(b"msg"),
                    signature: Bytes::from_static(&[0xab; 65]),
                }],
                max_priority_fee_per_gas: 4,
                max_fee_per_gas: 40,
                max_fee_per_blob_gas: U256::from(2),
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
    /// once read back.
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
            )
        }) {
            let mut rpc_tx = RpcTransaction::build_with_sender_and_hash(
                tx,
                Some(1),
                Some(BlockHash::repeat_byte(0x77)),
                Some(0),
                Address::repeat_byte(0x99),
                H256::repeat_byte(0x88),
            );
            rpc_tx.set_base_fee(Some(3));
            let written = serde_json::to_vec(&rpc_tx).unwrap();
            let read: RpcTransaction = serde_json::from_slice(&written).unwrap();
            assert_eq!(read.price.gas_price, rpc_tx.tx.effective_gas_price(Some(3)));
            assert_eq!(serde_json::to_vec(&read).unwrap(), written);
        }
    }
}
