use super::transaction::RpcTransaction;
use ethrex_common::{
    H256, U256, serde_utils,
    types::{
        Block, BlockBody, BlockHash, BlockHeader, ChainConfig, Withdrawal,
        calculate_base_fee_per_blob_gas,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::encode::RLPEncode;

use crate::{
    cache::map_in_order,
    types::flat::{HexU64, serialize_block_header_fields},
    utils::RpcErr,
};
use serde::{Deserialize, Serialize, Serializer, ser::SerializeMap};
use serde_json::value::RawValue;

/// Serialized by hand, with the header's fields written inline as the header writes them
/// (see [`serialize_block_header_fields`]); deserialized with them flattened.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcBlock {
    pub hash: H256,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub size: u64,
    #[serde(flatten)]
    pub header: BlockHeader,
    #[serde(flatten)]
    pub body: BlockBodyWrapper,
}

impl Serialize for RpcBlock {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // The header's fields vary with its fork, so the length is not given.
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("hash", &self.hash)?;
        map.serialize_entry("size", &HexU64(self.size))?;
        serialize_block_header_fields(&self.header, &mut map)?;
        match &self.body {
            BlockBodyWrapper::Full(body) => {
                map.serialize_entry("transactions", &body.transactions)?;
                map.serialize_entry("uncles", &body.uncles)?;
                map.serialize_entry("withdrawals", &body.withdrawals)?;
            }
            BlockBodyWrapper::OnlyHashes(body) => {
                map.serialize_entry("transactions", &body.transactions)?;
                map.serialize_entry("uncles", &body.uncles)?;
                map.serialize_entry("withdrawals", &body.withdrawals)?;
            }
        }
        map.end()
    }
}

/// An [`RpcBlock`] with full transactions, each already serialized, written as `RpcBlock`
/// writes one so that it serializes to the same bytes.
struct HydratedBlockJson<'a> {
    hash: H256,
    size: u64,
    header: &'a BlockHeader,
    transactions: &'a [Box<RawValue>],
    uncles: &'a [H256],
    withdrawals: &'a [Withdrawal],
}

impl Serialize for HydratedBlockJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("hash", &self.hash)?;
        map.serialize_entry("size", &HexU64(self.size))?;
        serialize_block_header_fields(self.header, &mut map)?;
        map.serialize_entry("transactions", self.transactions)?;
        map.serialize_entry("uncles", self.uncles)?;
        map.serialize_entry("withdrawals", self.withdrawals)?;
        map.end()
    }
}

/// Most bytes a block's hash, its size and its header's fields of fixed length take written
/// with their keys, and the keys and brackets of its transactions, uncles and withdrawals:
/// about 1.9 KB for a header with every field of the latest fork, with room for more.
const BLOCK_FIXED_JSON_LEN_BOUND: usize = 4 * 1024;

/// Most bytes an uncle's hash takes written in a block, with the comma before it.
const UNCLE_JSON_LEN_BOUND: usize = 69;

/// Most bytes a withdrawal takes written in a block, with the comma before it: its keys,
/// two hex quantities and an address come to some 150.
const WITHDRAWAL_JSON_LEN_BOUND: usize = 192;

impl HydratedBlockJson<'_> {
    /// At least the length of the block serialized, so a buffer this large holds it
    /// without growing: the fixed fields' bound, the header's extra data in hex, and each
    /// transaction, uncle and withdrawal with the comma before it.
    fn json_len_bound(&self) -> usize {
        let transactions: usize = self
            .transactions
            .iter()
            .map(|transaction| transaction.get().len() + 1)
            .sum();
        BLOCK_FIXED_JSON_LEN_BOUND
            .saturating_add(self.header.extra_data.len().saturating_mul(2))
            .saturating_add(transactions)
            .saturating_add(self.uncles.len().saturating_mul(UNCLE_JSON_LEN_BOUND))
            .saturating_add(
                self.withdrawals
                    .len()
                    .saturating_mul(WITHDRAWAL_JSON_LEN_BOUND),
            )
    }
}

/// A header with its hash, the header's fields written inline as the header writes them
/// (see [`serialize_block_header_fields`]).
#[derive(Debug)]
pub struct RpcHeader {
    pub hash: H256,
    pub header: BlockHeader,
}

impl Serialize for RpcHeader {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("hash", &self.hash)?;
        serialize_block_header_fields(&self.header, &mut map)?;
        map.end()
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BlockBodyWrapper {
    Full(FullBlockBody),
    OnlyHashes(OnlyHashesBlockBody),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FullBlockBody {
    pub transactions: Vec<RpcTransaction>,
    pub uncles: Vec<H256>,
    pub withdrawals: Vec<Withdrawal>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OnlyHashesBlockBody {
    // Only tx hashes
    pub transactions: Vec<H256>,
    pub uncles: Vec<H256>,
    pub withdrawals: Vec<Withdrawal>,
}

impl TryInto<Block> for RpcBlock {
    type Error = String;

    fn try_into(self) -> Result<Block, Self::Error> {
        let block_body = if let BlockBodyWrapper::Full(body) = self.body {
            body
        } else {
            return Err("Expected full block body from RPC".to_owned());
        };

        let transactions = block_body.transactions.into_iter().map(|t| t.tx).collect();

        Ok(Block {
            header: self.header,
            body: BlockBody {
                transactions,
                ommers: Vec::new(),
                withdrawals: Some(block_body.withdrawals),
            },
        })
    }
}

/// The blob base fee of `header`'s block, which prices the blob gas its receipts report
/// and the frame transactions in it: at 256 bits, as it has no upper bound.
pub(crate) fn block_blob_base_fee(header: &BlockHeader, chain_config: &ChainConfig) -> U256 {
    calculate_base_fee_per_blob_gas(
        header.excess_blob_gas.unwrap_or_default(),
        chain_config
            .get_fork_blob_schedule(header.timestamp)
            .map(|schedule| schedule.base_fee_update_fraction)
            .unwrap_or_default(),
    )
}

impl RpcBlock {
    /// `chain_config` prices the full transactions' blob gas (see [`block_blob_base_fee`]).
    pub fn build(
        header: BlockHeader,
        body: BlockBody,
        hash: H256,
        full_transactions: bool,
        chain_config: &ChainConfig,
    ) -> Result<RpcBlock, RpcErr> {
        // The block's RLP length, measured without copying it.
        let block = Block::new(header, body);
        let size = block.length();
        let Block { header, body } = block;
        let body_wrapper = if full_transactions {
            BlockBodyWrapper::Full(FullBlockBody::from_body(body, &header, hash, chain_config)?)
        } else {
            BlockBodyWrapper::OnlyHashes(OnlyHashesBlockBody {
                transactions: body
                    .transactions
                    .iter()
                    .map(|t| t.hash(&NativeCrypto))
                    .collect(),
                uncles: body.ommers.iter().map(|ommer| ommer.hash()).collect(),
                withdrawals: body.withdrawals.unwrap_or_default(),
            })
        };

        Ok(RpcBlock {
            hash,
            size: size as u64,
            header,
            body: body_wrapper,
        })
    }

    /// The block with full transactions serialized, byte for byte as serializing
    /// [`Self::build`] gives, with each transaction built and serialized in parallel for a
    /// large block, written once into a buffer sized for it up front and holding no spare
    /// capacity. Call from a blocking context.
    pub(crate) fn serialize_hydrated_in_parallel(
        header: BlockHeader,
        body: BlockBody,
        hash: H256,
        chain_config: &ChainConfig,
    ) -> Result<Vec<u8>, RpcErr> {
        // The block's RLP length, measured without copying it.
        let block = Block::new(header, body);
        let size = block.length();
        let Block { header, body } = block;
        let number = header.number;
        let base_fee_per_gas = header.base_fee_per_gas;
        let blob_base_fee = block_blob_base_fee(&header, chain_config);
        let uncles: Vec<H256> = body.ommers.iter().map(|ommer| ommer.hash()).collect();
        let withdrawals = body.withdrawals.unwrap_or_default();
        let transactions = map_in_order(body.transactions, |index, tx| {
            let tx = RpcTransaction::build(tx, Some(number), Some(hash), Some(index))?
                .with_block_fees(base_fee_per_gas, blob_base_fee);
            serde_json::value::to_raw_value(&tx)
                .map_err(|error| RpcErr::Internal(error.to_string()))
        })?;
        let block = HydratedBlockJson {
            hash,
            size: size as u64,
            header: &header,
            transactions: &transactions,
            uncles: &uncles,
            withdrawals: &withdrawals,
        };
        let mut json = Vec::with_capacity(block.json_len_bound());
        serde_json::to_writer(&mut json, &block)
            .map_err(|error| RpcErr::Internal(error.to_string()))?;
        // A result is kept charged by its length, so it must not hold spare capacity.
        json.shrink_to_fit();
        Ok(json)
    }
}

impl FullBlockBody {
    pub fn from_body(
        body: BlockBody,
        header: &BlockHeader,
        block_hash: BlockHash,
        chain_config: &ChainConfig,
    ) -> Result<FullBlockBody, RpcErr> {
        let blob_base_fee = block_blob_base_fee(header, chain_config);
        let uncles = body.ommers.iter().map(|ommer| ommer.hash()).collect();
        let mut transactions = Vec::with_capacity(body.transactions.len());
        for (index, tx) in body.transactions.into_iter().enumerate() {
            let tx = RpcTransaction::build(tx, Some(header.number), Some(block_hash), Some(index))?;
            transactions.push(tx.with_block_fees(header.base_fee_per_gas, blob_base_fee));
        }
        Ok(FullBlockBody {
            transactions,
            uncles,
            withdrawals: body.withdrawals.unwrap_or_default(),
        })
    }
}
#[cfg(test)]
mod test {

    use bytes::Bytes;
    use ethrex_common::{
        Address, Bloom, H256, U256,
        constants::EMPTY_KECCAK_HASH,
        types::{EIP1559Transaction, Transaction, TxKind},
    };
    use std::str::FromStr;

    use super::*;

    #[test]
    fn serialize_block() {
        let block_header = BlockHeader {
            parent_hash: H256::from_str(
                "0x48e29e7357408113a4166e04e9f1aeff0680daa2b97ba93df6512a73ddf7a154",
            )
            .unwrap(),
            ommers_hash: H256::from_str(
                "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
            )
            .unwrap(),
            coinbase: Address::from_str("0x2adc25665018aa1fe0e6bc666dac8fc2697ff9ba").unwrap(),
            state_root: H256::from_str(
                "0x9de6f95cb4ff4ef22a73705d6ba38c4b927c7bca9887ef5d24a734bb863218d9",
            )
            .unwrap(),
            transactions_root: H256::from_str(
                "0x578602b2b7e3a3291c3eefca3a08bc13c0d194f9845a39b6f3bcf843d9fed79d",
            )
            .unwrap(),
            receipts_root: H256::from_str(
                "0x035d56bac3f47246c5eed0e6642ca40dc262f9144b582f058bc23ded72aa72fa",
            )
            .unwrap(),
            logs_bloom: Bloom::from([0; 256]),
            difficulty: U256::zero(),
            number: 1,
            gas_limit: 0x016345785d8a0000,
            gas_used: 0xa8de,
            timestamp: 0x03e8,
            extra_data: Bytes::new(),
            prev_randao: H256::zero(),
            nonce: 0x0000000000000000,
            base_fee_per_gas: Some(0x07),
            withdrawals_root: Some(
                H256::from_str(
                    "0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421",
                )
                .unwrap(),
            ),
            blob_gas_used: Some(0x00),
            excess_blob_gas: Some(0x00),
            parent_beacon_block_root: Some(H256::zero()),
            requests_hash: Some(*EMPTY_KECCAK_HASH),
            ..Default::default()
        };

        let tx = EIP1559Transaction {
            nonce: 0,
            max_fee_per_gas: 78,
            max_priority_fee_per_gas: 17,
            to: TxKind::Call(Address::from_slice(
                &hex::decode("6177843db3138ae69679A54b95cf345ED759450d").unwrap(),
            )),
            value: 3000000000000000_u64.into(),
            data: Bytes::from_static(b"0x1568"),
            signature_r: U256::from_str_radix(
                "151ccc02146b9b11adf516e6787b59acae3e76544fdcd75e77e67c6b598ce65d",
                16,
            )
            .unwrap(),
            signature_s: U256::from_str_radix(
                "64c5dd5aae2fbb535830ebbdad0234975cd7ece3562013b63ea18cc0df6c97d4",
                16,
            )
            .unwrap(),
            signature_y_parity: 0u8.into(),
            chain_id: 3151908,
            gas_limit: 63000,
            access_list: vec![(
                Address::from_slice(
                    &hex::decode("6177843db3138ae69679A54b95cf345ED759450d").unwrap(),
                ),
                vec![],
            )],
            ..Default::default()
        };

        let block_body = BlockBody {
            transactions: vec![Transaction::EIP1559Transaction(tx)],
            ommers: vec![],
            withdrawals: Some(vec![]),
        };
        let hash = block_header.hash();

        let block = RpcBlock::build(
            block_header,
            block_body,
            hash,
            true,
            &ChainConfig::default(),
        )
        .unwrap();
        let expected_block = r#"{"hash":"0x94fb81ef7259ad4cef032745a2a5254babe26037f2850d320b872692f7c60178","size":"0x2f7","parentHash":"0x48e29e7357408113a4166e04e9f1aeff0680daa2b97ba93df6512a73ddf7a154","sha3Uncles":"0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347","miner":"0x2adc25665018aa1fe0e6bc666dac8fc2697ff9ba","stateRoot":"0x9de6f95cb4ff4ef22a73705d6ba38c4b927c7bca9887ef5d24a734bb863218d9","transactionsRoot":"0x578602b2b7e3a3291c3eefca3a08bc13c0d194f9845a39b6f3bcf843d9fed79d","receiptsRoot":"0x035d56bac3f47246c5eed0e6642ca40dc262f9144b582f058bc23ded72aa72fa","logsBloom":"0x00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000","difficulty":"0x0","number":"0x1","gasLimit":"0x16345785d8a0000","gasUsed":"0xa8de","timestamp":"0x3e8","extraData":"0x","mixHash":"0x0000000000000000000000000000000000000000000000000000000000000000","nonce":"0x0000000000000000","baseFeePerGas":"0x7","withdrawalsRoot":"0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421","blobGasUsed":"0x0","excessBlobGas":"0x0","parentBeaconBlockRoot":"0x0000000000000000000000000000000000000000000000000000000000000000","requestsHash":"0xc5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470","transactions":[{"type":"0x2","nonce":"0x0","to":"0x6177843db3138ae69679a54b95cf345ed759450d","gas":"0xf618","value":"0xaa87bee538000","input":"0x307831353638","maxPriorityFeePerGas":"0x11","maxFeePerGas":"0x4e","gasPrice":"0x18","accessList":[{"address":"0x6177843db3138ae69679a54b95cf345ed759450d","storageKeys":[]}],"chainId":"0x301824","yParity":"0x0","v":"0x0","r":"0x151ccc02146b9b11adf516e6787b59acae3e76544fdcd75e77e67c6b598ce65d","s":"0x64c5dd5aae2fbb535830ebbdad0234975cd7ece3562013b63ea18cc0df6c97d4","blockNumber":"0x1","blockHash":"0x94fb81ef7259ad4cef032745a2a5254babe26037f2850d320b872692f7c60178","from":"0x35af8ea983a3ba94c655e19b82b932a30d6b9558","hash":"0x0b8c8f37731d9493916b06d666c3fd5dee2c3bbda06dfe866160d717e00dda91","transactionIndex":"0x0"}],"uncles":[],"withdrawals":[]}"#;
        assert_eq!(serde_json::to_string(&block).unwrap(), expected_block)
    }

    /// eth_getHeaderBy* results from the execution-apis fixtures for a header
    /// before London (genesis), before Shanghai (the merge) and before Cancun:
    /// each must hash to the fixture's hash and serialize back to the fixture,
    /// so the fields of later forks are omitted rather than null.
    #[test]
    fn serialize_header_omits_fields_before_their_fork() {
        for fixture in [
            r#"{"difficulty":"0x20000","extraData":"0x68697665636861696e","gasLimit":"0x5f5e100","gasUsed":"0x0","hash":"0x202f4eff9f2f9447e497280d37eca304ec075091bc3c694f887cfe067f9cd43f","logsBloom":"0x00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000","miner":"0x0000000000000000000000000000000000000000","mixHash":"0x0000000000000000000000000000000000000000000000000000000000000000","nonce":"0x0000000000000000","number":"0x0","parentHash":"0x0000000000000000000000000000000000000000000000000000000000000000","receiptsRoot":"0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421","sha3Uncles":"0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347","stateRoot":"0x633b0d275a5fbc4a1fd106d1f90a0bfec5c97481689be3dcb742c23ce45ca1da","timestamp":"0x0","transactionsRoot":"0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421"}"#,
            r#"{"baseFeePerGas":"0x11f8ad13","difficulty":"0x0","extraData":"0x","gasLimit":"0xbebc200","gasUsed":"0x52f67","hash":"0x7e1aabc66b44ff069567f0e989331773e43080a7178b6c54b2df8156cbadcfe9","logsBloom":"0x000000000000000000800040000000000000000000000400000000008000000000000000000010000000000040100000000000000200000000000000000000010000000400000000000040000000000003000000000000000000000000000020000000010a0000000000008000000000000200000000000000200000000004000000000000000000000004000000000000800000000010000000000000000000000000000000009c00800000000100048000000000000000008000000002800000400040000000000000000000000000000000000000000000000000001001000000200000000000000000000000000000000000000020000000000000000001","miner":"0x0000000000000000000000000000000000000000","mixHash":"0x0000000000000000000000000000000000000000000000000000000000000000","nonce":"0x0000000000000000","number":"0x24","parentHash":"0x51eae114c4d4bceabc24e65005c05d2e9ad5ac54c1bbc5aadb71da8ed20a7eee","receiptsRoot":"0xb6a7d7803aadb8ef1ecd55c6abe8b31c492c1700c54c573e0e6e2c1573fc9a72","sha3Uncles":"0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347","stateRoot":"0xfa0387c4ffb63a30449f5a285f1fe956df38c9cc8b67bb65afbac476667c0b1d","timestamp":"0x168","transactionsRoot":"0x90cf0cbc3cf2081deeebe3bdb3520b4f99b72a790dbddbffc35347f08f084ccd"}"#,
            r#"{"baseFeePerGas":"0xc0d8ef9","difficulty":"0x0","extraData":"0x","gasLimit":"0xbebc200","gasUsed":"0x16eac","hash":"0x96bd017a6b8670f5f11f709cb878722f6645d03c710a3cce03c3d48aec87acfc","logsBloom":"0x00000000000000000000000000000000000000000000004000000000800000000000000000000000000000000000000000000000000000000000000000000000000000000000000000004000000000000200000000000000000000000000002000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000009000000000000000000000000000000000000000000000000000000000000000000000000000000400000000000000000000000000000000000000000000800000000000000000000000000000000000000000000000000000","miner":"0x0000000000000000000000000000000000000000","mixHash":"0x0000000000000000000000000000000000000000000000000000000000000000","nonce":"0x0000000000000000","number":"0x27","parentHash":"0xacec2ab89369106be1f6ffae88b1e9ecef7a7f903f05688cd51cac05066cb59f","receiptsRoot":"0x682673c321431d2d4429bccb9b178f61c4a06e101a85a6e9c8fc7cf5e8c1276b","sha3Uncles":"0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347","stateRoot":"0x95e4413aab05ed5110340dc2f91a1740f7bbd11837b8453658aa6b34da97e0bf","timestamp":"0x186","transactionsRoot":"0xe111ae90cbae117bd8fb16e0bde612fb475f92790aec83bc7235401f86fa7ad2","withdrawalsRoot":"0x0cbd4206b2131f21f541589e2bb2ad8cfceb1875f04acde910ea91933245f92b"}"#,
        ] {
            let expected: serde_json::Value = serde_json::from_str(fixture).unwrap();
            let header: BlockHeader = serde_json::from_value(expected.clone()).unwrap();
            let hash = header.hash();
            assert_eq!(serde_json::json!(format!("{hash:#x}")), expected["hash"]);
            let header = RpcHeader { hash, header };
            assert_eq!(serde_json::to_value(&header).unwrap(), expected);
        }
    }

    /// A transaction of each type, by `index`, with its sender already known: the fixture
    /// carries no signature to recover it from.
    fn transaction_of_each_type(index: u64) -> Transaction {
        use ethrex_common::types::{
            AuthorizationTuple, EIP2930Transaction, EIP4844Transaction, EIP7702Transaction, Frame,
            FrameTransaction, LegacyTransaction,
        };
        let sender = Address::from_low_u64_be(0x5e00 + index);
        let to = Address::from_low_u64_be(index + 1);
        let access_list = vec![(to, vec![H256::from_low_u64_be(index)])];
        let data = Bytes::from(vec![index as u8; (index % 4) as usize]);
        let transaction = match index % 6 {
            0 => Transaction::LegacyTransaction(LegacyTransaction {
                nonce: index,
                gas_price: U256::from(7),
                gas: 21_000,
                to: TxKind::Call(to),
                value: U256::from(index),
                data,
                v: U256::from(0x25),
                r: U256::from(index + 1),
                s: U256::from(index + 2),
                ..Default::default()
            }),
            1 => Transaction::EIP2930Transaction(EIP2930Transaction {
                chain_id: 1,
                nonce: index,
                gas_price: U256::from(7),
                gas_limit: 30_000,
                to: TxKind::Create,
                data,
                access_list,
                signature_y_parity: U256::one(),
                ..Default::default()
            }),
            2 => Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: index,
                max_priority_fee_per_gas: 2,
                max_fee_per_gas: 9,
                gas_limit: 40_000,
                to: TxKind::Call(to),
                value: U256::MAX,
                data,
                access_list,
                ..Default::default()
            }),
            3 => Transaction::EIP4844Transaction(EIP4844Transaction {
                chain_id: 1,
                nonce: index,
                max_priority_fee_per_gas: 2,
                max_fee_per_gas: 9,
                gas: 50_000,
                to,
                data,
                access_list,
                max_fee_per_blob_gas: U256::from(3),
                blob_versioned_hashes: vec![H256::repeat_byte(1), H256::repeat_byte(2)],
                ..Default::default()
            }),
            4 => Transaction::EIP7702Transaction(EIP7702Transaction {
                chain_id: 1,
                nonce: index,
                max_priority_fee_per_gas: 2,
                max_fee_per_gas: 9,
                gas_limit: 60_000,
                to,
                data,
                access_list,
                authorization_list: vec![AuthorizationTuple {
                    chain_id: U256::one(),
                    address: to,
                    nonce: index,
                    y_parity: U256::one(),
                    r_signature: U256::from(3),
                    s_signature: U256::from(4),
                }],
                ..Default::default()
            }),
            // With a budget the blob base fee takes most of the priority fee from.
            _ => Transaction::FrameTransaction(FrameTransaction {
                chain_id: U256::one(),
                nonce: index,
                sender,
                frames: vec![Frame {
                    mode: 1,
                    flags: 3,
                    target: sender,
                    gas_limit: 50_000,
                    data,
                    ..Default::default()
                }],
                max_fee: U256::from(1_300_000),
                max_priority_fee_per_gas: U256::from(9),
                blob_versioned_hashes: vec![H256::repeat_byte(1)],
                ..Default::default()
            }),
        };
        let known = match &transaction {
            Transaction::LegacyTransaction(tx) => tx.sender_cache.set(sender),
            Transaction::EIP2930Transaction(tx) => tx.sender_cache.set(sender),
            Transaction::EIP1559Transaction(tx) => tx.sender_cache.set(sender),
            Transaction::EIP4844Transaction(tx) => tx.sender_cache.set(sender),
            Transaction::EIP7702Transaction(tx) => tx.sender_cache.set(sender),
            Transaction::FrameTransaction(_) => Ok(()),
            _ => unreachable!("the fixture builds no other type"),
        };
        known.unwrap();
        transaction
    }

    /// A chain with a blob fee market.
    fn chain_config() -> ChainConfig {
        ChainConfig {
            cancun_time: Some(0),
            ..Default::default()
        }
    }

    /// A block with full transactions serialized in parallel SHALL be byte for byte what
    /// serializing the built block gives, in a buffer with no spare capacity, for no
    /// transaction, one, and enough of every type to be built in parallel, with and
    /// without uncles and withdrawals.
    #[test]
    fn hydrated_blocks_serialize_in_parallel_as_built() {
        use crate::cache::PARALLEL_BUILD_MIN_TXS;
        let chain_config = chain_config();
        let header = BlockHeader {
            number: 42,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(7),
            excess_blob_gas: Some(5_600_000),
            timestamp: 1_700_000_000,
            ..Default::default()
        };
        let uncle = BlockHeader {
            number: 41,
            ..Default::default()
        };
        let withdrawal = Withdrawal {
            index: 1,
            validator_index: 2,
            address: Address::repeat_byte(3),
            amount: 4,
        };
        let threshold = PARALLEL_BUILD_MIN_TXS as u64;
        for count in [0, 1, threshold - 1, threshold, threshold + 5] {
            for (ommers, withdrawals) in [
                (vec![], None),
                (vec![uncle.clone()], Some(vec![withdrawal.clone()])),
            ] {
                let body = BlockBody {
                    transactions: (0..count).map(transaction_of_each_type).collect(),
                    ommers,
                    withdrawals,
                };
                let hash = header.hash();
                let built =
                    RpcBlock::build(header.clone(), body.clone(), hash, true, &chain_config)
                        .unwrap();
                let expected = serde_json::to_vec(&built).unwrap();
                let json = RpcBlock::serialize_hydrated_in_parallel(
                    header.clone(),
                    body,
                    hash,
                    &chain_config,
                )
                .unwrap();
                assert_eq!(
                    String::from_utf8_lossy(&json),
                    String::from_utf8_lossy(&expected),
                    "{count} transactions"
                );
                assert_eq!(json.len(), json.capacity(), "{count} transactions");
            }
        }
    }

    /// The length a hydrated block is written into SHALL be at least its serialized length,
    /// so the buffer never grows while it is written, for a header of every fork, the
    /// largest extra data, and many transactions, uncles and withdrawals at their longest.
    #[test]
    fn hydrated_block_bound_holds_its_serialization() {
        let withdrawal = Withdrawal {
            index: u64::MAX,
            validator_index: u64::MAX,
            address: Address::repeat_byte(0xff),
            amount: u64::MAX,
        };
        let uncles = vec![H256::repeat_byte(0xff); 7];
        let withdrawals = vec![withdrawal; 16];
        let transactions: Vec<Box<RawValue>> = (0..40)
            .map(|index| {
                let tx = RpcTransaction::build(
                    transaction_of_each_type(index),
                    Some(1),
                    Some(H256::zero()),
                    Some(index as usize),
                )
                .unwrap();
                serde_json::value::to_raw_value(&tx).unwrap()
            })
            .collect();
        for mut header in headers_of_each_fork() {
            for extra_data in [vec![], vec![0xff; 32], vec![0xff; 1024]] {
                header.extra_data = extra_data.into();
                header.difficulty = U256::MAX;
                header.number = u64::MAX;
                header.gas_limit = u64::MAX;
                header.gas_used = u64::MAX;
                header.timestamp = u64::MAX;
                for (transactions, uncles, withdrawals) in [
                    (&transactions[..0], &uncles[..0], &withdrawals[..0]),
                    (&transactions[..], &uncles[..], &withdrawals[..]),
                ] {
                    let block = HydratedBlockJson {
                        hash: H256::repeat_byte(0xff),
                        size: u64::MAX,
                        header: &header,
                        transactions,
                        uncles,
                        withdrawals,
                    };
                    let written = serde_json::to_vec(&block).unwrap();
                    assert!(
                        written.len() <= block.json_len_bound(),
                        "{} > {}",
                        written.len(),
                        block.json_len_bound()
                    );
                }
            }
        }
    }

    /// A null fork field still deserializes, as before fields were skipped.
    #[test]
    fn deserialize_header_accepts_null_fork_fields() {
        let mut fixture: serde_json::Value = serde_json::from_str(r#"{"baseFeePerGas":"0xc0d8ef9","difficulty":"0x0","extraData":"0x","gasLimit":"0xbebc200","gasUsed":"0x16eac","hash":"0x96bd017a6b8670f5f11f709cb878722f6645d03c710a3cce03c3d48aec87acfc","logsBloom":"0x00000000000000000000000000000000000000000000004000000000800000000000000000000000000000000000000000000000000000000000000000000000000000000000000000004000000000000200000000000000000000000000002000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000009000000000000000000000000000000000000000000000000000000000000000000000000000000400000000000000000000000000000000000000000000800000000000000000000000000000000000000000000000000000","miner":"0x0000000000000000000000000000000000000000","mixHash":"0x0000000000000000000000000000000000000000000000000000000000000000","nonce":"0x0000000000000000","number":"0x27","parentHash":"0xacec2ab89369106be1f6ffae88b1e9ecef7a7f903f05688cd51cac05066cb59f","receiptsRoot":"0x682673c321431d2d4429bccb9b178f61c4a06e101a85a6e9c8fc7cf5e8c1276b","sha3Uncles":"0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347","stateRoot":"0x95e4413aab05ed5110340dc2f91a1740f7bbd11837b8453658aa6b34da97e0bf","timestamp":"0x186","transactionsRoot":"0xe111ae90cbae117bd8fb16e0bde612fb475f92790aec83bc7235401f86fa7ad2","withdrawalsRoot":"0x0cbd4206b2131f21f541589e2bb2ad8cfceb1875f04acde910ea91933245f92b"}"#).unwrap();
        fixture["parentBeaconBlockRoot"] = serde_json::Value::Null;
        fixture["blobGasUsed"] = serde_json::Value::Null;
        let header: BlockHeader = serde_json::from_value(fixture).unwrap();
        assert!(header.parent_beacon_block_root.is_none());
        assert!(header.blob_gas_used.is_none());
    }

    /// The block as it serialized when derived with its header and body flattened: the
    /// oracle its hand-written serialization must match byte for byte.
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct FlattenedBlock<'a> {
        hash: H256,
        #[serde(with = "serde_utils::u64::hex_str")]
        size: u64,
        #[serde(flatten)]
        header: &'a BlockHeader,
        #[serde(flatten)]
        body: &'a BlockBodyWrapper,
    }

    /// The header with its hash as it serialized when derived with the header flattened.
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct FlattenedHeader<'a> {
        hash: H256,
        #[serde(flatten)]
        header: &'a BlockHeader,
    }

    /// A header of each shape the forks give it: before London, London, Shanghai, Cancun,
    /// Prague, Amsterdam, and with the burned fees field.
    fn headers_of_each_fork() -> Vec<BlockHeader> {
        let before_london = BlockHeader {
            parent_hash: H256::repeat_byte(1),
            ommers_hash: H256::repeat_byte(2),
            coinbase: Address::repeat_byte(3),
            state_root: H256::repeat_byte(4),
            transactions_root: H256::repeat_byte(5),
            receipts_root: H256::repeat_byte(6),
            logs_bloom: Bloom::repeat_byte(7),
            difficulty: U256::from(0x20000),
            number: 0x1b4,
            gas_limit: 30_000_000,
            gas_used: 21_000,
            timestamp: 1_700_000_000,
            extra_data: Bytes::from_static(b"extra"),
            prev_randao: H256::repeat_byte(8),
            nonce: 0x42,
            ..Default::default()
        };
        let london = BlockHeader {
            base_fee_per_gas: Some(7),
            ..before_london.clone()
        };
        let shanghai = BlockHeader {
            withdrawals_root: Some(H256::repeat_byte(9)),
            ..london.clone()
        };
        let cancun = BlockHeader {
            blob_gas_used: Some(0x20000),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(H256::repeat_byte(10)),
            ..shanghai.clone()
        };
        let prague = BlockHeader {
            requests_hash: Some(H256::repeat_byte(11)),
            ..cancun.clone()
        };
        let amsterdam = BlockHeader {
            block_access_list_hash: Some(H256::repeat_byte(12)),
            slot_number: Some(99),
            ..prague.clone()
        };
        let with_burned_fees = BlockHeader {
            burned_fees: Some(123_456),
            ..amsterdam.clone()
        };
        vec![
            before_london,
            london,
            shanghai,
            cancun,
            prague,
            amsterdam,
            with_burned_fees,
        ]
    }

    /// Every header shape, alone and in a block with and without transactions, hydrated
    /// or not, SHALL serialize byte for byte as it did with the header and body flattened;
    /// a block SHALL read back to one that serializes to the same bytes, and a hydrated
    /// block serialized in parallel SHALL match the built one.
    #[test]
    fn blocks_and_headers_serialize_as_with_their_parts_flattened() {
        let chain_config = chain_config();
        for header in headers_of_each_fork() {
            let hash = header.hash();
            let rpc_header = RpcHeader {
                hash,
                header: header.clone(),
            };
            assert_eq!(
                serde_json::to_vec(&rpc_header).unwrap(),
                serde_json::to_vec(&FlattenedHeader {
                    hash,
                    header: &header
                })
                .unwrap()
            );
            for count in [0, 3, 7] {
                for withdrawals in [None, Some(vec![])] {
                    let body = BlockBody {
                        transactions: (0..count).map(transaction_of_each_type).collect(),
                        ommers: if count == 3 {
                            vec![headers_of_each_fork().remove(0)]
                        } else {
                            vec![]
                        },
                        withdrawals,
                    };
                    for hydrated in [false, true] {
                        let block = RpcBlock::build(
                            header.clone(),
                            body.clone(),
                            hash,
                            hydrated,
                            &chain_config,
                        )
                        .unwrap();
                        let written = serde_json::to_vec(&block).unwrap();
                        let expected = serde_json::to_vec(&FlattenedBlock {
                            hash: block.hash,
                            size: block.size,
                            header: &block.header,
                            body: &block.body,
                        })
                        .unwrap();
                        assert_eq!(
                            String::from_utf8(written.clone()).unwrap(),
                            String::from_utf8(expected).unwrap(),
                            "{count} transactions, hydrated: {hydrated}"
                        );
                        let read: RpcBlock = serde_json::from_slice(&written).unwrap();
                        assert_eq!(serde_json::to_vec(&read).unwrap(), written);
                        if hydrated {
                            let parallel = RpcBlock::serialize_hydrated_in_parallel(
                                header.clone(),
                                body.clone(),
                                hash,
                                &chain_config,
                            )
                            .unwrap();
                            assert_eq!(parallel, written);
                        }
                    }
                }
            }
        }
    }
}
