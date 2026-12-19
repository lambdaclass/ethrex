use super::{
    BASE_FEE_MAX_CHANGE_DENOMINATOR, ChainConfig, Fork, ForkBlobSchedule,
    GAS_LIMIT_ADJUSTMENT_FACTOR, GAS_LIMIT_MINIMUM, INITIAL_BASE_FEE, MAX_GAS_LIMIT,
};
use crate::{
    Address, H256, U256,
    constants::{
        BLOB_BASE_COST, DEFAULT_OMMERS_HASH, EMPTY_WITHDRAWALS_HASH, GAS_PER_BLOB,
        MIN_BASE_FEE_PER_BLOB_GAS,
    },
    types::{Receipt, Transaction},
};
use bytes::Bytes;
use ethereum_types::{Bloom, U512};
use ethrex_crypto::{Crypto, CryptoError, NativeCrypto};
use ethrex_rlp::{
    decode::RLPDecode,
    encode::RLPEncode,
    error::RLPDecodeError,
    structs::{Decoder, Encoder},
};
use ethrex_trie::Trie;
#[cfg(feature = "rayon")]
use rayon::{
    iter::{IndexedParallelIterator, IntoParallelRefIterator, ParallelIterator},
    slice::{ParallelSlice, ParallelSliceMut},
};
use rkyv::{Archive, Deserialize as RDeserialize, Serialize as RSerialize};
use serde::{Deserialize, Serialize};

use std::cmp::{Ordering, max};
use std::ops::RangeInclusive;

pub type BlockNumber = u64;
pub type BlockHash = H256;

#[cfg(all(feature = "zisk", target_os = "zkvm", target_vendor = "zisk"))]
use super::unsync_cell::OnceCell;
#[cfg(not(all(feature = "zisk", target_os = "zkvm", target_vendor = "zisk")))]
use once_cell::sync::OnceCell;

#[derive(
    PartialEq, Eq, Debug, Clone, Deserialize, Serialize, Default, RSerialize, RDeserialize, Archive,
)]
pub struct Block {
    pub header: BlockHeader,
    pub body: BlockBody,
}

impl Block {
    pub fn new(header: BlockHeader, body: BlockBody) -> Block {
        Block { header, body }
    }

    pub fn hash(&self) -> BlockHash {
        self.header.hash()
    }
}

impl RLPEncode for Block {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.header)
            .encode_field(&self.body.transactions)
            .encode_field(&self.body.ommers)
            .encode_optional_field(&self.body.withdrawals)
            .finish();
    }

    fn length(&self) -> usize {
        let mut payload_len =
            self.header.length() + self.body.transactions.length() + self.body.ommers.length();
        if let Some(withdrawals) = &self.body.withdrawals {
            payload_len += withdrawals.length();
        }
        ethrex_rlp::encode::list_length(payload_len)
    }
}

impl RLPDecode for Block {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (header, decoder) = decoder.decode_field("header")?;
        let (transactions, decoder) = decoder.decode_field("transactions")?;
        let (ommers, decoder) = decoder.decode_field("ommers")?;
        let (withdrawals, decoder) = decoder.decode_optional_field();
        let remaining = decoder.finish()?;
        let body = BlockBody {
            transactions,
            ommers,
            withdrawals,
        };
        let block = Block::new(header, body);
        Ok((block, remaining))
    }
}

/// Header part of a block on the chain.
#[derive(Clone, Debug, Serialize, Default, Deserialize, RSerialize, RDeserialize, Archive, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BlockHeader {
    #[serde(skip)]
    #[rkyv(with=rkyv::with::Skip)]
    pub hash: OnceCell<BlockHash>,
    #[rkyv(with=crate::rkyv_utils::H256Wrapper)]
    pub parent_hash: H256,
    #[serde(rename = "sha3Uncles")]
    #[rkyv(with=crate::rkyv_utils::H256Wrapper)]
    pub ommers_hash: H256, // ommer = uncle
    #[rkyv(with=crate::rkyv_utils::H160Wrapper)]
    #[serde(rename = "miner")]
    pub coinbase: Address,
    #[rkyv(with=crate::rkyv_utils::H256Wrapper)]
    pub state_root: H256,
    #[rkyv(with=crate::rkyv_utils::H256Wrapper)]
    pub transactions_root: H256,
    #[rkyv(with=crate::rkyv_utils::H256Wrapper)]
    pub receipts_root: H256,
    #[rkyv(with=crate::rkyv_utils::BloomWrapper)]
    pub logs_bloom: Bloom,
    #[serde(default)]
    #[rkyv(with=crate::rkyv_utils::U256Wrapper)]
    pub difficulty: U256,
    #[serde(with = "crate::serde_utils::u64::hex_str")]
    pub number: BlockNumber,
    #[serde(with = "crate::serde_utils::u64::hex_str")]
    pub gas_limit: u64,
    #[serde(with = "crate::serde_utils::u64::hex_str")]
    pub gas_used: u64,
    #[serde(with = "crate::serde_utils::u64::hex_str")]
    pub timestamp: u64,
    #[serde(with = "crate::serde_utils::bytes")]
    #[rkyv(with= crate::rkyv_utils::BytesWrapper)]
    pub extra_data: Bytes,
    #[serde(rename = "mixHash")]
    #[rkyv(with=crate::rkyv_utils::H256Wrapper)]
    pub prev_randao: H256,
    #[serde(with = "crate::serde_utils::u64::hex_str_padding")]
    pub nonce: u64,
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_utils::u64::hex_str_opt",
        default = "Option::default"
    )]
    pub base_fee_per_gas: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none", default = "Option::default")]
    #[rkyv(with=crate::rkyv_utils::OptionH256Wrapper)]
    pub withdrawals_root: Option<H256>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_utils::u64::hex_str_opt",
        default = "Option::default"
    )]
    pub blob_gas_used: Option<u64>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_utils::u64::hex_str_opt",
        default = "Option::default"
    )]
    pub excess_blob_gas: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none", default = "Option::default")]
    #[rkyv(with=crate::rkyv_utils::OptionH256Wrapper)]
    pub parent_beacon_block_root: Option<H256>,
    #[serde(skip_serializing_if = "Option::is_none", default = "Option::default")]
    #[rkyv(with=crate::rkyv_utils::OptionH256Wrapper)]
    pub requests_hash: Option<H256>,
    // Amsterdam fork fields (EIP-7928)
    #[serde(skip_serializing_if = "Option::is_none", default = "Option::default")]
    #[rkyv(with=crate::rkyv_utils::OptionH256Wrapper)]
    pub block_access_list_hash: Option<H256>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_utils::u64::hex_str_opt",
        default = "Option::default"
    )]
    pub slot_number: Option<u64>,
    // LStar fork fields (EIP-8079)
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "crate::serde_utils::u64::hex_str_opt",
        default = "Option::default"
    )]
    pub burned_fees: Option<u64>,
}

// Needs a explicit impl due to the hash OnceLock.
impl PartialEq for BlockHeader {
    fn eq(&self, other: &Self) -> bool {
        let BlockHeader {
            hash: _,
            parent_hash,
            ommers_hash,
            coinbase,
            state_root,
            transactions_root,
            receipts_root,
            logs_bloom,
            difficulty,
            number,
            gas_limit,
            gas_used,
            timestamp,
            extra_data,
            prev_randao,
            nonce,
            base_fee_per_gas,
            withdrawals_root,
            blob_gas_used,
            excess_blob_gas,
            parent_beacon_block_root,
            requests_hash,
            block_access_list_hash,
            slot_number,
            burned_fees,
        } = self;

        parent_hash == &other.parent_hash
            && number == &other.number
            && timestamp == &other.timestamp
            && nonce == &other.nonce
            && gas_used == &other.gas_used
            && gas_limit == &other.gas_limit
            && base_fee_per_gas == &other.base_fee_per_gas
            && blob_gas_used == &other.blob_gas_used
            && excess_blob_gas == &other.excess_blob_gas
            && parent_beacon_block_root == &other.parent_beacon_block_root
            && prev_randao == &other.prev_randao
            && coinbase == &other.coinbase
            && state_root == &other.state_root
            && transactions_root == &other.transactions_root
            && receipts_root == &other.receipts_root
            && withdrawals_root == &other.withdrawals_root
            && difficulty == &other.difficulty
            && ommers_hash == &other.ommers_hash
            && requests_hash == &other.requests_hash
            && block_access_list_hash == &other.block_access_list_hash
            && slot_number == &other.slot_number
            && burned_fees == &other.burned_fees
            && logs_bloom == &other.logs_bloom
            && extra_data == &other.extra_data
    }
}

impl RLPEncode for BlockHeader {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.parent_hash)
            .encode_field(&self.ommers_hash)
            .encode_field(&self.coinbase)
            .encode_field(&self.state_root)
            .encode_field(&self.transactions_root)
            .encode_field(&self.receipts_root)
            .encode_field(&self.logs_bloom)
            .encode_field(&self.difficulty)
            .encode_field(&self.number)
            .encode_field(&self.gas_limit)
            .encode_field(&self.gas_used)
            .encode_field(&self.timestamp)
            .encode_field(&self.extra_data)
            .encode_field(&self.prev_randao)
            .encode_field(&self.nonce.to_be_bytes())
            .encode_optional_field(&self.base_fee_per_gas)
            .encode_optional_field(&self.withdrawals_root)
            .encode_optional_field(&self.blob_gas_used)
            .encode_optional_field(&self.excess_blob_gas)
            .encode_optional_field(&self.parent_beacon_block_root)
            .encode_optional_field(&self.requests_hash)
            .encode_optional_field(&self.block_access_list_hash)
            .encode_optional_field(&self.slot_number)
            .encode_optional_field(&self.burned_fees)
            .finish();
    }
}

impl RLPDecode for BlockHeader {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (parent_hash, decoder) = decoder.decode_field("parent_hash")?;
        let (ommers_hash, decoder) = decoder.decode_field("ommers_hash")?;
        let (coinbase, decoder) = decoder.decode_field("coinbase")?;
        let (state_root, decoder) = decoder.decode_field("state_root")?;
        let (transactions_root, decoder) = decoder.decode_field("transactions_root")?;
        let (receipts_root, decoder) = decoder.decode_field("receipts_root")?;
        let (logs_bloom, decoder) = decoder.decode_field("logs_bloom")?;
        let (difficulty, decoder) = decoder.decode_field("difficulty")?;
        let (number, decoder) = decoder.decode_field("number")?;
        let (gas_limit, decoder) = decoder.decode_field("gas_limit")?;
        let (gas_used, decoder) = decoder.decode_field("gas_used")?;
        let (timestamp, decoder) = decoder.decode_field("timestamp")?;
        let (extra_data, decoder) = decoder.decode_field("extra_data")?;
        let (prev_randao, decoder) = decoder.decode_field("prev_randao")?;
        let (nonce, decoder) = decoder.decode_field("nonce")?;
        let nonce = u64::from_be_bytes(nonce);
        let (base_fee_per_gas, decoder) = decoder.decode_optional_field();
        let (withdrawals_root, decoder) = decoder.decode_optional_field();
        let (blob_gas_used, decoder) = decoder.decode_optional_field();
        let (excess_blob_gas, decoder) = decoder.decode_optional_field();
        let (parent_beacon_block_root, decoder) = decoder.decode_optional_field();
        let (requests_hash, decoder) = decoder.decode_optional_field();
        let (block_access_list_hash, decoder) = decoder.decode_optional_field();
        let (slot_number, decoder) = decoder.decode_optional_field();
        let (burned_fees, decoder) = decoder.decode_optional_field();

        Ok((
            BlockHeader {
                hash: OnceCell::new(),
                parent_hash,
                ommers_hash,
                coinbase,
                state_root,
                transactions_root,
                receipts_root,
                logs_bloom,
                difficulty,
                number,
                gas_limit,
                gas_used,
                timestamp,
                extra_data,
                prev_randao,
                nonce,
                base_fee_per_gas,
                withdrawals_root,
                blob_gas_used,
                excess_blob_gas,
                parent_beacon_block_root,
                requests_hash,
                block_access_list_hash,
                slot_number,
                burned_fees,
            },
            decoder.finish()?,
        ))
    }
}

// The body of a block on the chain
#[derive(
    Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default, RSerialize, RDeserialize, Archive,
)]
pub struct BlockBody {
    pub transactions: Vec<Transaction>,
    /// Always empty since the Merge.
    #[serde(rename = "uncles")]
    pub ommers: Vec<BlockHeader>,
    pub withdrawals: Option<Vec<Withdrawal>>,
}

impl BlockBody {
    pub const fn empty() -> Self {
        Self {
            transactions: Vec::new(),
            ommers: Vec::new(),
            withdrawals: Some(Vec::new()),
        }
    }

    pub fn get_transactions_with_sender(
        &self,
        crypto: &dyn Crypto,
    ) -> Result<Vec<(&Transaction, Address)>, CryptoError> {
        // Recovering addresses is computationally expensive.
        // Computing them in parallel greatly reduces execution time, unless they are already
        // known or the block is small.
        // Without rayon, use sequential iteration
        #[cfg(feature = "rayon")]
        if let Some(senders) = senders_without_pool(&self.transactions, crypto)? {
            return Ok(senders);
        }
        #[cfg(feature = "rayon")]
        return self
            .transactions
            .par_iter()
            .map(|tx| Ok((tx, tx.sender(crypto)?)))
            .collect::<Result<Vec<(&Transaction, Address)>, CryptoError>>();

        #[cfg(not(feature = "rayon"))]
        self.transactions
            .iter()
            .map(|tx| Ok((tx, tx.sender(crypto)?)))
            .collect::<Result<Vec<(&Transaction, Address)>, CryptoError>>()
    }
}

/// Fewest transactions whose senders are worth recovering on the thread pool: fewer are
/// recovered one by one, which costs less than waking the pool.
#[cfg(feature = "rayon")]
const PARALLEL_SENDER_RECOVERY_MIN_TXS: usize = 16;

/// The senders of `transactions`, paired with them, without the thread pool when that costs
/// less: every sender already known (recovered ahead, or a frame transaction's own), or
/// fewer than [`PARALLEL_SENDER_RECOVERY_MIN_TXS`] transactions. `None` otherwise.
#[cfg(feature = "rayon")]
fn senders_without_pool<'a>(
    transactions: &'a [Transaction],
    crypto: &dyn Crypto,
) -> Result<Option<Vec<(&'a Transaction, Address)>>, CryptoError> {
    let mut senders = Vec::with_capacity(transactions.len());
    for tx in transactions {
        let Some(sender) = tx.cached_sender() else {
            break;
        };
        senders.push((tx, sender));
    }
    if senders.len() == transactions.len() {
        return Ok(Some(senders));
    }
    if transactions.len() >= PARALLEL_SENDER_RECOVERY_MIN_TXS {
        return Ok(None);
    }
    for tx in transactions.iter().skip(senders.len()) {
        senders.push((tx, tx.sender(crypto)?));
    }
    Ok(Some(senders))
}

impl BlockBody {
    /// [`Self::get_transactions_with_sender`] under Frontier's signature rules, which
    /// accept a high `s` (see [`Transaction::sender_allowing_high_s`]).
    pub fn get_transactions_with_sender_allowing_high_s(
        &self,
        crypto: &dyn Crypto,
    ) -> Result<Vec<(&Transaction, Address)>, CryptoError> {
        #[cfg(feature = "rayon")]
        return self
            .transactions
            .par_iter()
            .map(|tx| Ok((tx, tx.sender_allowing_high_s(crypto)?)))
            .collect::<Result<Vec<(&Transaction, Address)>, CryptoError>>();

        #[cfg(not(feature = "rayon"))]
        self.transactions
            .iter()
            .map(|tx| Ok((tx, tx.sender_allowing_high_s(crypto)?)))
            .collect()
    }
}

pub fn compute_transactions_root(transactions: &[Transaction], crypto: &dyn Crypto) -> H256 {
    if transactions.is_empty() {
        return *crate::constants::EMPTY_TRIE_HASH;
    }
    const LEAF_CHUNK: usize = 16;
    let trie = ethrex_trie::OrderedTrie::new(transactions.len());
    #[cfg(feature = "rayon")]
    if transactions.len() >= 512 {
        let mut leaf_hashes = vec![ethrex_trie::NodeHash::default(); transactions.len()];
        transactions
            .par_chunks(LEAF_CHUNK)
            .zip(leaf_hashes.par_chunks_mut(LEAF_CHUNK))
            .enumerate()
            .for_each_init(
                || (Vec::with_capacity(512), Vec::with_capacity(8192)),
                |(rlp_buf, leaf_buf), (chunk_idx, (tx_chunk, hash_chunk))| {
                    let base = chunk_idx * LEAF_CHUNK;
                    let mut ranges = [(0usize, 0usize); LEAF_CHUNK];
                    leaf_buf.clear();
                    for (j, tx) in tx_chunk.iter().enumerate() {
                        rlp_buf.clear();
                        tx.encode_canonical(rlp_buf);
                        let start = leaf_buf.len();
                        trie.append_leaf_into(base + j, rlp_buf.as_slice(), leaf_buf);
                        ranges[j] = (start, leaf_buf.len());
                    }
                    ethrex_trie::OrderedTrie::hash_encoded_leaves(
                        leaf_buf,
                        &ranges[..tx_chunk.len()],
                        hash_chunk,
                        crypto,
                    );
                },
            );
        return trie.root(&leaf_hashes, crypto);
    }
    let mut rlp_buf = Vec::with_capacity(512);
    let mut leaf_buf = Vec::with_capacity(4096);
    let mut leaf_hashes = vec![ethrex_trie::NodeHash::default(); transactions.len()];
    let mut ranges = [(0usize, 0usize); LEAF_CHUNK];
    for (chunk_idx, (tx_chunk, hash_chunk)) in transactions
        .chunks(LEAF_CHUNK)
        .zip(leaf_hashes.chunks_mut(LEAF_CHUNK))
        .enumerate()
    {
        let base = chunk_idx * LEAF_CHUNK;
        leaf_buf.clear();
        for (j, tx) in tx_chunk.iter().enumerate() {
            rlp_buf.clear();
            tx.encode_canonical(&mut rlp_buf);
            let start = leaf_buf.len();
            trie.append_leaf_into(base + j, rlp_buf.as_slice(), &mut leaf_buf);
            ranges[j] = (start, leaf_buf.len());
        }
        ethrex_trie::OrderedTrie::hash_encoded_leaves(
            &leaf_buf,
            &ranges[..tx_chunk.len()],
            hash_chunk,
            crypto,
        );
    }
    trie.root(&leaf_hashes, crypto)
}

pub fn compute_receipts_root(receipts: &[Receipt], crypto: &dyn Crypto) -> H256 {
    if receipts.is_empty() {
        return *crate::constants::EMPTY_TRIE_HASH;
    }
    let trie = ethrex_trie::OrderedTrie::new(receipts.len());
    #[cfg(feature = "rayon")]
    {
        let total_logs: usize = receipts.iter().map(|r| r.logs.len()).sum();
        if receipts.len() >= 256 || total_logs >= 512 {
            let par = receipts.par_iter().enumerate();
            let leaf_hashes: Vec<ethrex_trie::NodeHash> = if total_logs >= 256 {
                par.with_max_len(1)
                    .map_init(
                        || (Vec::with_capacity(512), Vec::with_capacity(512)),
                        |(rlp_buf, leaf_buf), (idx, receipt)| {
                            let bloom = crate::types::bloom_from_logs(&receipt.logs, crypto);
                            rlp_buf.clear();
                            receipt.encode_inner_with_precomputed_bloom_into(bloom, rlp_buf);
                            trie.leaf_hash_into(idx, rlp_buf, leaf_buf, crypto)
                        },
                    )
                    .collect()
            } else {
                par.map_init(
                    || (Vec::with_capacity(512), Vec::with_capacity(512)),
                    |(rlp_buf, leaf_buf), (idx, receipt)| {
                        let bloom = crate::types::bloom_from_logs(&receipt.logs, crypto);
                        rlp_buf.clear();
                        receipt.encode_inner_with_precomputed_bloom_into(bloom, rlp_buf);
                        trie.leaf_hash_into(idx, rlp_buf, leaf_buf, crypto)
                    },
                )
                .collect()
            };
            return trie.root(&leaf_hashes, crypto);
        }
    }
    let mut rlp_buf = Vec::with_capacity(512);
    let mut leaf_buf = Vec::with_capacity(512);
    let leaf_hashes: Vec<ethrex_trie::NodeHash> = receipts
        .iter()
        .enumerate()
        .map(|(idx, receipt)| {
            let bloom = crate::types::bloom_from_logs(&receipt.logs, crypto);
            rlp_buf.clear();
            receipt.encode_inner_with_precomputed_bloom_into(bloom, &mut rlp_buf);
            trie.leaf_hash_into(idx, &rlp_buf, &mut leaf_buf, crypto)
        })
        .collect();
    trie.root(&leaf_hashes, crypto)
}

/// Computes the receipts root and the aggregate header `logs_bloom` in a single pass,
/// hashing each receipt's bloom only once (it feeds both the receipts trie and the
/// OR-ed header bloom). Validation paths need both, so this avoids the duplicate
/// `bloom_from_logs` keccak work — relevant in the zkVM guest where it is cycle-counted.
pub fn compute_receipts_root_and_logs_bloom(
    receipts: &[Receipt],
    crypto: &dyn Crypto,
) -> (H256, Bloom) {
    if receipts.is_empty() {
        return (*crate::constants::EMPTY_TRIE_HASH, Bloom::zero());
    }
    let trie = ethrex_trie::OrderedTrie::new(receipts.len());
    #[cfg(feature = "rayon")]
    {
        let total_logs: usize = receipts.iter().map(|r| r.logs.len()).sum();
        if receipts.len() >= 256 || total_logs >= 512 {
            let par = receipts.par_iter().enumerate();
            let items: Vec<(ethrex_trie::NodeHash, Bloom)> = if total_logs >= 256 {
                par.with_max_len(1)
                    .map_init(
                        || (Vec::with_capacity(512), Vec::with_capacity(512)),
                        |(rlp_buf, leaf_buf), (idx, receipt)| {
                            let bloom = crate::types::bloom_from_logs(&receipt.logs, crypto);
                            rlp_buf.clear();
                            receipt.encode_inner_with_precomputed_bloom_into(bloom, rlp_buf);
                            let leaf_hash = trie.leaf_hash_into(idx, rlp_buf, leaf_buf, crypto);
                            (leaf_hash, bloom)
                        },
                    )
                    .collect()
            } else {
                par.map_init(
                    || (Vec::with_capacity(512), Vec::with_capacity(512)),
                    |(rlp_buf, leaf_buf), (idx, receipt)| {
                        let bloom = crate::types::bloom_from_logs(&receipt.logs, crypto);
                        rlp_buf.clear();
                        receipt.encode_inner_with_precomputed_bloom_into(bloom, rlp_buf);
                        let leaf_hash = trie.leaf_hash_into(idx, rlp_buf, leaf_buf, crypto);
                        (leaf_hash, bloom)
                    },
                )
                .collect()
            };
            let mut logs_bloom = Bloom::zero();
            let mut leaf_hashes = Vec::with_capacity(items.len());
            for (leaf_hash, bloom) in items {
                logs_bloom |= bloom;
                leaf_hashes.push(leaf_hash);
            }
            return (trie.root(&leaf_hashes, crypto), logs_bloom);
        }
    }
    let mut logs_bloom = Bloom::zero();
    let mut rlp_buf = Vec::with_capacity(512);
    let mut leaf_buf = Vec::with_capacity(512);
    let leaf_hashes: Vec<ethrex_trie::NodeHash> = receipts
        .iter()
        .enumerate()
        .map(|(idx, receipt)| {
            let bloom = crate::types::bloom_from_logs(&receipt.logs, crypto);
            logs_bloom |= bloom;
            rlp_buf.clear();
            receipt.encode_inner_with_precomputed_bloom_into(bloom, &mut rlp_buf);
            trie.leaf_hash_into(idx, &rlp_buf, &mut leaf_buf, crypto)
        })
        .collect();
    (trie.root(&leaf_hashes, crypto), logs_bloom)
}

enum ReceiptsTrieState {
    /// Dynamic trie fallback when the total receipt count is not known up front.
    Dynamic { trie: Trie, unhashed_count: usize },
    /// Fixed-length `OrderedTrie` fast path: zero dynamic node allocations, single-pass
    /// reusable encoding/leaf buffers, and independent per-leaf hashing.
    Ordered {
        trie: ethrex_trie::OrderedTrie,
        leaf_hashes: Vec<ethrex_trie::NodeHash>,
        pushed: Vec<bool>,
        pushed_count: usize,
        rlp_buf: Vec<u8>,
        leaf_buf: Vec<u8>,
    },
}

/// Incremental receipts trie & logs bloom builder for streaming receipt root computation
/// during block execution. Produces the exact same `(receipts_root, logs_bloom)` as
/// [`compute_receipts_root_and_logs_bloom`].
pub struct ReceiptsTrieBuilder {
    state: ReceiptsTrieState,
    logs_bloom: Bloom,
}

impl Default for ReceiptsTrieBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl ReceiptsTrieBuilder {
    pub fn new() -> Self {
        Self {
            state: ReceiptsTrieState::Dynamic {
                trie: Trie::new_temp(),
                unhashed_count: 0,
            },
            logs_bloom: Bloom::zero(),
        }
    }

    /// Creates a builder backed by [`ethrex_trie::OrderedTrie`] for a block with an exact
    /// known receipt count `len`. Every index in `0..len` must be pushed exactly once before
    /// calling [`Self::finish`].
    pub fn with_len(len: usize) -> Self {
        Self {
            state: ReceiptsTrieState::Ordered {
                trie: ethrex_trie::OrderedTrie::new(len),
                leaf_hashes: vec![ethrex_trie::NodeHash::default(); len],
                pushed: vec![false; len],
                pushed_count: 0,
                rlp_buf: Vec::with_capacity(512),
                leaf_buf: Vec::with_capacity(512),
            },
            logs_bloom: Bloom::zero(),
        }
    }

    /// Inserts `receipt` at `idx` using `precomputed_bloom` if already computed (e.g. by a
    /// parallel warmer thread), otherwise computing `bloom_from_logs(&receipt.logs, crypto)`.
    pub fn push(
        &mut self,
        idx: usize,
        receipt: &Receipt,
        precomputed_bloom: Option<Bloom>,
        crypto: &dyn Crypto,
    ) {
        match &mut self.state {
            ReceiptsTrieState::Ordered {
                trie,
                leaf_hashes,
                pushed,
                pushed_count,
                rlp_buf,
                leaf_buf,
            } => {
                assert!(
                    idx < leaf_hashes.len(),
                    "receipt index {idx} out of bounds for OrderedTrie of len {}",
                    leaf_hashes.len()
                );
                assert!(
                    !pushed[idx],
                    "duplicate receipt index {idx} pushed to ReceiptsTrieBuilder::with_len"
                );
                let bloom = precomputed_bloom
                    .unwrap_or_else(|| crate::types::bloom_from_logs(&receipt.logs, crypto));
                rlp_buf.clear();
                receipt.encode_inner_with_precomputed_bloom_into(bloom, rlp_buf);
                leaf_hashes[idx] = trie.leaf_hash_into(idx, rlp_buf, leaf_buf, crypto);
                pushed[idx] = true;
                *pushed_count += 1;
                self.logs_bloom |= bloom;
            }
            ReceiptsTrieState::Dynamic {
                trie,
                unhashed_count,
            } => {
                let bloom = precomputed_bloom
                    .unwrap_or_else(|| crate::types::bloom_from_logs(&receipt.logs, crypto));
                self.logs_bloom |= bloom;
                let _ = trie.insert(
                    idx.encode_to_vec(),
                    receipt.encode_inner_with_precomputed_bloom(bloom),
                );
                *unhashed_count += 1;
                if *unhashed_count >= 32 {
                    let _ = trie.hash_no_commit_sequential(crypto);
                    *unhashed_count = 0;
                }
            }
        }
    }

    /// Pre-validates bounds and uniqueness (against both already-pushed entries and intra-batch
    /// duplicates) in linear O(batch.len()) time before mutating any builder state.
    fn validate_ordered_batch(
        batch: &[(usize, Receipt, Option<Bloom>)],
        len: usize,
        pushed: &[bool],
    ) {
        if batch.len() <= 8 {
            let mut seen = [usize::MAX; 8];
            for (pos, &(idx, _, _)) in batch.iter().enumerate() {
                assert!(
                    idx < len,
                    "receipt index {idx} out of bounds for OrderedTrie of len {len}"
                );
                assert!(
                    !pushed[idx],
                    "duplicate receipt index {idx} pushed to ReceiptsTrieBuilder::with_len"
                );
                assert!(
                    !seen[..pos].contains(&idx),
                    "duplicate receipt index {idx} in batch pushed to ReceiptsTrieBuilder::with_len"
                );
                seen[pos] = idx;
            }
            return;
        }
        // Random-seeded hash set sized strictly to `O(batch.len())` (independent of `len`) so
        // repeated small batches against large tries never pay `O(len)` initialization and
        // strided or adversarial indices cannot trigger quadratic probe collisions.
        let mut seen = crate::seeded_hash::SeededHashSet::with_capacity_and_hasher(
            batch.len(),
            Default::default(),
        );
        for &(idx, _, _) in batch {
            assert!(
                idx < len,
                "receipt index {idx} out of bounds for OrderedTrie of len {len}"
            );
            assert!(
                !pushed[idx],
                "duplicate receipt index {idx} pushed to ReceiptsTrieBuilder::with_len"
            );
            assert!(
                seen.insert(idx),
                "duplicate receipt index {idx} in batch pushed to ReceiptsTrieBuilder::with_len"
            );
        }
    }

    /// Pushes a batch of `(idx, receipt, precomputed_bloom)` entries sequentially without
    /// dispatching onto Rayon. When backed by `OrderedTrie`, validates the entire batch before
    /// mutating builder state so any invalid index panic leaves `self` unchanged.
    pub fn push_batch_sequential(
        &mut self,
        batch: &[(usize, Receipt, Option<Bloom>)],
        crypto: &dyn Crypto,
    ) {
        if let ReceiptsTrieState::Ordered {
            leaf_hashes,
            pushed,
            ..
        } = &self.state
        {
            Self::validate_ordered_batch(batch, leaf_hashes.len(), pushed);
        }
        for (idx, receipt, precomputed_bloom) in batch {
            self.push(*idx, receipt, *precomputed_bloom, crypto);
        }
    }

    /// Pushes a batch of `(idx, receipt, precomputed_bloom)` entries. When backed by
    /// `OrderedTrie`, validates the entire batch before mutating builder state (in both parallel
    /// and sequential paths) so any invalid index panic leaves `self` unchanged; when the batch
    /// carries a heavy log burst (`>= 2` items and `>= 256` total logs under `rayon`), hashes the
    /// leaves and missing blooms in parallel on the current Rayon thread pool.
    pub fn push_batch(&mut self, batch: &[(usize, Receipt, Option<Bloom>)], crypto: &dyn Crypto) {
        #[cfg(feature = "rayon")]
        if batch.len() >= 2
            && let ReceiptsTrieState::Ordered {
                trie,
                leaf_hashes,
                pushed,
                pushed_count,
                ..
            } = &mut self.state
        {
            let total_logs: usize = batch.iter().map(|(_, r, _)| r.logs.len()).sum();
            if total_logs >= 256 {
                Self::validate_ordered_batch(batch, leaf_hashes.len(), pushed);
                let hashed: Vec<(usize, ethrex_trie::NodeHash, Bloom)> = batch
                    .par_iter()
                    .with_max_len(1)
                    .map_init(
                        || {
                            (
                                crate::utils::WorkerCore0YieldGuard::enter_warmer(),
                                Vec::with_capacity(512),
                                Vec::with_capacity(512),
                            )
                        },
                        |(_core0_guard, rlp_buf, leaf_buf), (idx, receipt, precomputed_bloom)| {
                            let bloom = precomputed_bloom.unwrap_or_else(|| {
                                crate::types::bloom_from_logs(&receipt.logs, crypto)
                            });
                            rlp_buf.clear();
                            receipt.encode_inner_with_precomputed_bloom_into(bloom, rlp_buf);
                            let leaf_hash = trie.leaf_hash_into(*idx, rlp_buf, leaf_buf, crypto);
                            (*idx, leaf_hash, bloom)
                        },
                    )
                    .collect();
                for (idx, leaf_hash, bloom) in hashed {
                    leaf_hashes[idx] = leaf_hash;
                    pushed[idx] = true;
                    *pushed_count += 1;
                    self.logs_bloom |= bloom;
                }
                return;
            }
        }
        self.push_batch_sequential(batch, crypto);
    }

    pub fn finish(self, crypto: &dyn Crypto) -> (H256, Bloom) {
        match self.state {
            ReceiptsTrieState::Ordered {
                trie,
                leaf_hashes,
                pushed_count,
                ..
            } => {
                assert_eq!(
                    pushed_count,
                    leaf_hashes.len(),
                    "ReceiptsTrieBuilder::with_len finished with {pushed_count}/{} receipts",
                    leaf_hashes.len()
                );
                (trie.root(&leaf_hashes, crypto), self.logs_bloom)
            }
            ReceiptsTrieState::Dynamic { trie, .. } => {
                (trie.hash_no_commit_sequential(crypto), self.logs_bloom)
            }
        }
    }
}

/// Pre-hashed receipt leaf hashes and combined logs bloom for one chunk of an ordered receipts
/// trie, produced by [`ReceiptsOrderedLayout::hash_batch_sequential`] or
/// [`ReceiptsOrderedLayout::hash_batch_parallel`].
pub struct HashedReceiptChunk {
    layout_len: usize,
    entries: Vec<(usize, ethrex_trie::NodeHash)>,
    bloom: Bloom,
}

impl HashedReceiptChunk {
    /// Combines two disjointly-hashed halves of the same [`ReceiptsOrderedLayout`] chunk.
    pub fn merge(mut self, other: Self) -> Self {
        assert_eq!(
            self.layout_len, other.layout_len,
            "HashedReceiptChunk layout mismatch: {} vs {}",
            self.layout_len, other.layout_len
        );
        self.entries.extend(other.entries);
        self.bloom |= other.bloom;
        self
    }
}

/// Shared, immutable precomputed trie layout for hashing ordered receipts concurrently across a
/// background streaming worker and a non-blocking work-stealing Core-0 finisher.
pub struct ReceiptsOrderedLayout {
    len: usize,
    trie: ethrex_trie::OrderedTrie,
}

impl ReceiptsOrderedLayout {
    pub fn new(len: usize) -> Self {
        Self {
            len,
            trie: ethrex_trie::OrderedTrie::new(len),
        }
    }

    pub fn hash_batch_sequential(
        &self,
        batch: &[(usize, Receipt, Option<Bloom>)],
        crypto: &dyn Crypto,
        aborted: Option<&std::sync::atomic::AtomicBool>,
        rlp_buf: &mut Vec<u8>,
        leaf_buf: &mut Vec<u8>,
    ) -> Option<HashedReceiptChunk> {
        let mut entries = Vec::with_capacity(batch.len());
        let mut chunk_bloom = Bloom::zero();
        for (idx, receipt, precomputed_bloom) in batch {
            if aborted.is_some_and(|a| a.load(std::sync::atomic::Ordering::Acquire)) {
                return None;
            }
            assert!(
                *idx < self.len,
                "receipt index {idx} out of bounds for OrderedTrie of len {}",
                self.len
            );
            let bloom = precomputed_bloom
                .unwrap_or_else(|| crate::types::bloom_from_logs(&receipt.logs, crypto));
            rlp_buf.clear();
            receipt.encode_inner_with_precomputed_bloom_into(bloom, rlp_buf);
            let leaf_hash = self.trie.leaf_hash_into(*idx, rlp_buf, leaf_buf, crypto);
            chunk_bloom |= bloom;
            entries.push((*idx, leaf_hash));
        }
        Some(HashedReceiptChunk {
            layout_len: self.len,
            entries,
            bloom: chunk_bloom,
        })
    }

    #[cfg(feature = "rayon")]
    pub fn hash_batch_parallel(
        &self,
        batch: &[(usize, Receipt, Option<Bloom>)],
        crypto: &dyn Crypto,
        aborted: Option<&std::sync::atomic::AtomicBool>,
    ) -> Option<HashedReceiptChunk> {
        for &(idx, _, _) in batch {
            assert!(
                idx < self.len,
                "receipt index {idx} out of bounds for OrderedTrie of len {}",
                self.len
            );
        }
        let hashed: Vec<Option<(usize, ethrex_trie::NodeHash, Bloom)>> = batch
            .par_iter()
            .with_max_len(1)
            .map_init(
                || {
                    (
                        crate::utils::WorkerCore0YieldGuard::enter_warmer(),
                        Vec::with_capacity(512),
                        Vec::with_capacity(512),
                    )
                },
                |(_core0_guard, rlp_buf, leaf_buf), (idx, receipt, precomputed_bloom)| {
                    if aborted.is_some_and(|a| a.load(std::sync::atomic::Ordering::Acquire)) {
                        return None;
                    }
                    let bloom = precomputed_bloom
                        .unwrap_or_else(|| crate::types::bloom_from_logs(&receipt.logs, crypto));
                    rlp_buf.clear();
                    receipt.encode_inner_with_precomputed_bloom_into(bloom, rlp_buf);
                    let leaf_hash = self.trie.leaf_hash_into(*idx, rlp_buf, leaf_buf, crypto);
                    Some((*idx, leaf_hash, bloom))
                },
            )
            .collect();
        let mut entries = Vec::with_capacity(hashed.len());
        let mut chunk_bloom = Bloom::zero();
        for item in hashed {
            let (idx, leaf_hash, bloom) = item?;
            chunk_bloom |= bloom;
            entries.push((idx, leaf_hash));
        }
        Some(HashedReceiptChunk {
            layout_len: self.len,
            entries,
            bloom: chunk_bloom,
        })
    }

    #[cfg(feature = "rayon")]
    pub fn hash_batch_slices_parallel(
        &self,
        batches: &[&[(usize, Receipt, Option<Bloom>)]],
        crypto: &dyn Crypto,
        aborted: Option<&std::sync::atomic::AtomicBool>,
    ) -> Option<Vec<HashedReceiptChunk>> {
        let total: usize = batches.iter().map(|b| b.len()).sum();
        let mut flat = Vec::with_capacity(total);
        for (batch_idx, batch) in batches.iter().enumerate() {
            for item in *batch {
                assert!(
                    item.0 < self.len,
                    "receipt index {} out of bounds for OrderedTrie of len {}",
                    item.0,
                    self.len
                );
                flat.push((batch_idx, item));
            }
        }
        let hashed: Vec<Option<(usize, usize, ethrex_trie::NodeHash, Bloom)>> = flat
            .par_iter()
            .with_max_len(1)
            .map_init(
                || {
                    (
                        crate::utils::WorkerCore0YieldGuard::enter_warmer(),
                        Vec::with_capacity(512),
                        Vec::with_capacity(512),
                    )
                },
                |(_core0_guard, rlp_buf, leaf_buf), &(batch_idx, (idx, receipt, precomputed))| {
                    if aborted.is_some_and(|a| a.load(std::sync::atomic::Ordering::Acquire)) {
                        return None;
                    }
                    let bloom = precomputed
                        .unwrap_or_else(|| crate::types::bloom_from_logs(&receipt.logs, crypto));
                    rlp_buf.clear();
                    receipt.encode_inner_with_precomputed_bloom_into(bloom, rlp_buf);
                    let leaf_hash = self.trie.leaf_hash_into(*idx, rlp_buf, leaf_buf, crypto);
                    Some((batch_idx, *idx, leaf_hash, bloom))
                },
            )
            .collect();
        let mut chunks: Vec<HashedReceiptChunk> = batches
            .iter()
            .map(|b| HashedReceiptChunk {
                layout_len: self.len,
                entries: Vec::with_capacity(b.len()),
                bloom: Bloom::zero(),
            })
            .collect();
        for item in hashed {
            let (batch_idx, idx, leaf_hash, bloom) = item?;
            let chunk = &mut chunks[batch_idx];
            chunk.bloom |= bloom;
            chunk.entries.push((idx, leaf_hash));
        }
        Some(chunks)
    }

    pub fn finish_chunks<'a>(
        &self,
        chunks: impl IntoIterator<Item = &'a HashedReceiptChunk>,
        crypto: &dyn Crypto,
    ) -> (H256, Bloom) {
        let mut leaf_hashes = vec![ethrex_trie::NodeHash::default(); self.len];
        let mut pushed = vec![false; self.len];
        let mut pushed_count = 0usize;
        let mut logs_bloom = Bloom::zero();
        for chunk in chunks {
            assert_eq!(
                chunk.layout_len, self.len,
                "HashedReceiptChunk layout length {} does not match ReceiptsOrderedLayout length {}",
                chunk.layout_len, self.len
            );
            logs_bloom |= chunk.bloom;
            for &(idx, leaf_hash) in &chunk.entries {
                assert!(
                    idx < self.len,
                    "receipt index {idx} out of bounds for OrderedTrie of len {}",
                    self.len
                );
                assert!(
                    !pushed[idx],
                    "duplicate receipt index {idx} pushed to ReceiptsOrderedLayout"
                );
                leaf_hashes[idx] = leaf_hash;
                pushed[idx] = true;
                pushed_count += 1;
            }
        }
        assert_eq!(
            pushed_count, self.len,
            "ReceiptsOrderedLayout finished with {pushed_count}/{} receipts",
            self.len
        );
        (self.trie.root(&leaf_hashes, crypto), logs_bloom)
    }
}

// See [EIP-4895](https://eips.ethereum.org/EIPS/eip-4895)
pub fn compute_withdrawals_root(withdrawals: &[Withdrawal], crypto: &dyn Crypto) -> H256 {
    if withdrawals.is_empty() {
        return *crate::constants::EMPTY_TRIE_HASH;
    }
    let trie = ethrex_trie::OrderedTrie::new(withdrawals.len());
    let mut rlp_buf = Vec::with_capacity(64);
    let mut leaf_buf = Vec::with_capacity(128);
    let leaf_hashes: Vec<ethrex_trie::NodeHash> = withdrawals
        .iter()
        .enumerate()
        .map(|(idx, withdrawal)| {
            rlp_buf.clear();
            withdrawal.encode(&mut rlp_buf);
            trie.leaf_hash_into(idx, &rlp_buf, &mut leaf_buf, crypto)
        })
        .collect();
    trie.root(&leaf_hashes, crypto)
}

impl RLPEncode for BlockBody {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.transactions)
            .encode_field(&self.ommers)
            .encode_optional_field(&self.withdrawals)
            .finish();
    }
}

impl RLPDecode for BlockBody {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (transactions, decoder) = decoder.decode_field("transactions")?;
        let (ommers, decoder) = decoder.decode_field("ommers")?;
        let (withdrawals, decoder) = decoder.decode_optional_field();
        Ok((
            BlockBody {
                transactions,
                ommers,
                withdrawals,
            },
            decoder.finish()?,
        ))
    }
}

impl BlockHeader {
    pub fn compute_block_hash(&self, crypto: &dyn Crypto) -> H256 {
        let mut buf = Vec::with_capacity(640);
        self.encode(&mut buf);
        H256(crypto.keccak256(&buf))
    }

    pub fn hash(&self) -> H256 {
        *self
            .hash
            .get_or_init(|| self.compute_block_hash(&NativeCrypto))
    }

    /// Returns `self` with `burned_fees` set and the hash cache cleared.
    ///
    /// After `execute_blocks`, the header's `OnceCell` may already hold a stale
    /// hash that was computed before `burned_fees` was known (e.g. during
    /// `initialize_block_header_hashes`).  Taking ownership and clearing the
    /// cache guarantees that the next call to `hash()` reflects the injected
    /// value — without any extra `once_cell` dependency at the call site.
    pub fn into_with_burned_fees(mut self, burned_fees: Option<u64>) -> Self {
        self.burned_fees = burned_fees;
        let _ = self.hash.take(); // clear stale cached hash
        self
    }
}

#[derive(
    Clone, Debug, PartialEq, Eq, Deserialize, Serialize, RSerialize, RDeserialize, Archive,
)]
#[serde(rename_all = "camelCase")]
pub struct Withdrawal {
    #[serde(with = "crate::serde_utils::u64::hex_str")]
    pub index: u64,
    #[serde(with = "crate::serde_utils::u64::hex_str")]
    pub validator_index: u64,
    #[rkyv(with=crate::rkyv_utils::H160Wrapper)]
    pub address: Address,
    #[serde(with = "crate::serde_utils::u64::hex_str")]
    pub amount: u64,
}

impl RLPEncode for Withdrawal {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.index)
            .encode_field(&self.validator_index)
            .encode_field(&self.address)
            .encode_field(&self.amount)
            .finish();
    }
}

impl RLPDecode for Withdrawal {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (index, decoder) = decoder.decode_field("index")?;
        let (validator_index, decoder) = decoder.decode_field("validator_index")?;
        let (address, decoder) = decoder.decode_field("address")?;
        let (amount, decoder) = decoder.decode_field("amount")?;
        Ok((
            Withdrawal {
                index,
                validator_index,
                address,
                amount,
            },
            decoder.finish()?,
        ))
    }
}

/// The gas limits a child of a block with `parent_gas_limit` can have: those from
/// `GAS_LIMIT_MINIMUM` to `MAX_GAS_LIMIT` that differ from `parent_gas_limit * multiplier` by
/// less than its `GAS_LIMIT_ADJUSTMENT_FACTOR`th part. `None` if there are none, as for a
/// `multiplier` of 0.
///
/// `multiplier` is 1, but for the block that activates London: EIP-1559 bounds its gas limit by
/// the parent's times the elasticity multiplier, so that the gas target is not halved.
pub fn child_gas_limits(parent_gas_limit: u64, multiplier: u64) -> Option<RangeInclusive<u64>> {
    // An elasticity multiplier of 0 is never valid.
    if multiplier == 0 {
        return None;
    }
    // In `u128`, since the product can be past `u64::MAX`. The sum below then saturates only
    // for limits far past `MAX_GAS_LIMIT`.
    let center = u128::from(parent_gas_limit) * u128::from(multiplier);
    // The bound is strict, so a center under the factor leaves no gas limit, not even itself.
    let max_change = (center / u128::from(GAS_LIMIT_ADJUSTMENT_FACTOR)).checked_sub(1)?;
    let lowest = (center - max_change).max(GAS_LIMIT_MINIMUM.into());
    let highest = center.saturating_add(max_change).min(MAX_GAS_LIMIT.into());
    let (lowest, highest) = (lowest.try_into().ok()?, highest.try_into().ok()?);
    (lowest <= highest).then_some(lowest..=highest)
}

/// Whether a block with `parent_gas_limit` can have a child with `gas_limit`, the block that
/// activates London aside; see [`child_gas_limits`].
pub fn check_gas_limit(gas_limit: u64, parent_gas_limit: u64) -> bool {
    child_gas_limits(parent_gas_limit, 1).is_some_and(|limits| limits.contains(&gas_limit))
}

/// The blob base fee of the block of `header`: zero before Cancun, which has no blob gas.
/// `None` if there is none; see [`calculate_base_fee_per_blob_gas`].
pub fn blob_base_fee(header: &BlockHeader, chain_config: &ChainConfig) -> Option<U256> {
    match chain_config.get_fork_blob_schedule(header.timestamp) {
        Some(schedule) => calculate_base_fee_per_blob_gas(
            header.excess_blob_gas.unwrap_or_default(),
            schedule.base_fee_update_fraction,
        ),
        None => Some(U256::zero()),
    }
}

/// Calculates the base fee per blob gas for the current block based on
/// it's parent excess blob gas and the update fraction, which depends on the fork.
/// `None` if the fee is past `U256::MAX`, so no transaction can pay it, or if the update
/// fraction is 0, which gives no fee.
pub fn calculate_base_fee_per_blob_gas(
    parent_excess_blob_gas: u64,
    update_fraction: u64,
) -> Option<U256> {
    fake_exponential(
        U256::from(MIN_BASE_FEE_PER_BLOB_GAS),
        U256::from(parent_excess_blob_gas),
        update_fraction,
    )
    .ok()
}

/// Approximates `factor * e ** (numerator / denominator)` using Taylor expansion
/// (`https://eips.ethereum.org/EIPS/eip-4844#helpers`).
///
/// Uses a native `u128` fast path for normal values and falls back to exact `U512`
/// intermediates so every mathematically representable `U256` result succeeds without
/// premature intermediate overflow (matching EELS and `ethrex-guest-v2`), returning `Err`
/// if and only if `denominator == 0` or the true result exceeds `U256::MAX`.
pub fn fake_exponential(
    factor: U256,
    numerator: U256,
    denominator: u64,
) -> Result<U256, FakeExponentialError> {
    if denominator == 0 {
        return Err(FakeExponentialError::DenominatorIsZero);
    }

    if numerator.is_zero() {
        return Ok(factor);
    }

    // Fast path using native u128 arithmetic (avoids multi-word div_mod on every
    // Taylor iteration). Falls back to exact U512 math on any intermediate u128 overflow.
    if factor <= U256::from(u128::MAX) && numerator <= U256::from(u128::MAX) {
        let factor_u128 = factor.as_u128();
        let numerator_u128 = numerator.as_u128();
        let denom_u128 = u128::from(denominator);
        if let Some(mut numerator_accum) = factor_u128.checked_mul(denom_u128) {
            let mut output: u128 = 0;
            let mut denominator_by_i: u128 = denom_u128;
            let mut overflowed = false;
            #[expect(
                clippy::arithmetic_side_effects,
                reason = "denominator is non-zero and denominator_by_i strictly grows via checked_add"
            )]
            {
                while numerator_accum != 0 {
                    let Some(next_out) = output.checked_add(numerator_accum) else {
                        overflowed = true;
                        break;
                    };
                    output = next_out;
                    let Some(prod) = numerator_accum.checked_mul(numerator_u128) else {
                        overflowed = true;
                        break;
                    };
                    numerator_accum = prod / denominator_by_i;
                    let Some(next_denom) = denominator_by_i.checked_add(denom_u128) else {
                        overflowed = true;
                        break;
                    };
                    denominator_by_i = next_denom;
                }
                if !overflowed {
                    return Ok(U256::from(output / denom_u128));
                }
            }
        }
    }

    // Exact U512 fallback: since `denominator <= u64::MAX`,
    // `max_output = (U256::MAX + 1) * denominator < 2^320` fits comfortably in `U512`, and
    // any `U512` overflow of `numerator_accum * numerator` proves the next term exceeds
    // `(U256::MAX + 1) * denominator` (so the exact result strictly exceeds `U256::MAX`).
    let denominator_u512 = U512::from(denominator);
    let numerator_u512 = U512::from(numerator);
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "denominator <= u64::MAX and factor <= U256::MAX, so both products are < 2^320 < 2^512"
    )]
    let max_output = (U512::from(U256::MAX) + U512::one()) * denominator_u512;
    let mut output = U512::zero();
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "factor <= U256::MAX and denominator <= u64::MAX, so product < 2^320 < 2^512"
    )]
    let mut numerator_accum = U512::from(factor) * denominator_u512;
    let mut denominator_by_i = denominator_u512;

    #[expect(
        clippy::arithmetic_side_effects,
        reason = "denominator_by_i is strictly positive and non-zero"
    )]
    {
        while !numerator_accum.is_zero() {
            output = output
                .checked_add(numerator_accum)
                .ok_or(FakeExponentialError::CheckedAdd)?;
            if output >= max_output {
                return Err(FakeExponentialError::CheckedAdd);
            }
            numerator_accum = numerator_accum
                .checked_mul(numerator_u512)
                .ok_or(FakeExponentialError::CheckedMul)?
                / denominator_by_i;
            denominator_by_i = denominator_by_i
                .checked_add(denominator_u512)
                .ok_or(FakeExponentialError::CheckedAdd)?;
        }

        let quotient = output / denominator_u512;
        if quotient.0[4] != 0 || quotient.0[5] != 0 || quotient.0[6] != 0 || quotient.0[7] != 0 {
            return Err(FakeExponentialError::CheckedAdd);
        }
        Ok(U256([
            quotient.0[0],
            quotient.0[1],
            quotient.0[2],
            quotient.0[3],
        ]))
    }
}

#[derive(Debug, thiserror::Error, Serialize, Clone, PartialEq, Deserialize, Eq)]
pub enum FakeExponentialError {
    #[error("FakeExponentialError: Denominator cannot be zero.")]
    DenominatorIsZero,
    #[error("FakeExponentialError: Checked div failed is None.")]
    CheckedDiv,
    #[error("FakeExponentialError: Checked mul failed is None.")]
    CheckedMul,
    #[error("FakeExponentialError: Checked add failed is None.")]
    CheckedAdd,
}

// Calculates the base fee for the current block based on its gas_limit and parent's gas and fee
// Returns None if the block gas limit is not valid in relation to its parent's gas limit, or if
// the elasticity multiplier is 0 or larger than the parent's gas limit, which leaves the parent
// without a gas target. The block that activates London does not use it: EIP-1559 gives that
// one the initial base fee, and takes the parent's gas limit as the parent's gas target.
pub fn calculate_base_fee_per_gas(
    block_gas_limit: u64,
    parent_gas_limit: u64,
    parent_gas_used: u64,
    parent_base_fee_per_gas: u64,
    elasticity_multiplier: u64,
) -> Option<u64> {
    if !check_gas_limit(block_gas_limit, parent_gas_limit) {
        return None;
    }

    // The divisions below are by the target, so it cannot be 0
    let parent_gas_target = parent_gas_limit
        .checked_div(elasticity_multiplier)
        .filter(|target| *target != 0)?;

    match parent_gas_used.cmp(&parent_gas_target) {
        Ordering::Equal => Some(parent_base_fee_per_gas),
        Ordering::Greater => {
            let gas_used_delta = parent_gas_used - parent_gas_target;

            let parent_fee_gas_delta =
                u128::from(parent_base_fee_per_gas) * u128::from(gas_used_delta);
            let target_fee_gas_delta = parent_fee_gas_delta / u128::from(parent_gas_target);

            let base_fee_per_gas_delta =
                max(target_fee_gas_delta / BASE_FEE_MAX_CHANGE_DENOMINATOR, 1);

            (u128::from(parent_base_fee_per_gas) + base_fee_per_gas_delta)
                .try_into()
                .ok()
        }
        Ordering::Less => {
            let gas_used_delta = parent_gas_target - parent_gas_used;

            let parent_fee_gas_delta =
                u128::from(parent_base_fee_per_gas) * u128::from(gas_used_delta);
            let target_fee_gas_delta = parent_fee_gas_delta / u128::from(parent_gas_target);

            let base_fee_per_gas_delta = target_fee_gas_delta / BASE_FEE_MAX_CHANGE_DENOMINATOR;

            (u128::from(parent_base_fee_per_gas) - base_fee_per_gas_delta)
                .try_into()
                .ok()
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum InvalidBlockHeaderError {
    #[error("Gas used is greater than gas limit")]
    GasUsedGreaterThanGasLimit,
    #[error("Gas limit changed more than allowed from the parent")]
    GasLimitTooFarFromParent,
    #[error("Base fee per gas is incorrect")]
    BaseFeePerGasIncorrect,
    #[error("Base fee per gas is not present in a block from London on")]
    BaseFeePerGasNotPresent,
    #[error("Base fee per gas is present in a block before London")]
    BaseFeePerGasPresent,
    #[error("Timestamp is not greater than parent timestamp")]
    TimestampNotGreaterThanParent,
    #[error("Block number is not one greater than parent number")]
    BlockNumberNotOneGreater,
    #[error("Extra data is too long")]
    ExtraDataTooLong,
    #[error("Difficulty is not zero")]
    DifficultyNotZero,
    #[error("Nonce is not zero")]
    NonceNotZero,
    #[error("Ommers hash is not the default")]
    OmmersHashNotDefault,
    #[error("Parent hash is incorrect")]
    ParentHashIncorrect,
    // Cancun fork errors
    #[error("Excess blob gas is not present")]
    ExcessBlobGasNotPresent,
    #[error("Blob gas used is not present")]
    BlobGasUsedNotPresent,
    #[error("Excess blob gas is incorrect")]
    ExcessBlobGasIncorrect,
    #[error("Parent beacon block root is not present")]
    ParentBeaconBlockRootNotPresent,
    #[error("Requests hash is not present")]
    RequestsHashNotPresent,
    // Other fork errors
    #[error("Excess blob gas is present")]
    ExcessBlobGasPresent,
    #[error("Blob gas used is present")]
    BlobGasUsedPresent,
    #[error("Parent beacon block root is present")]
    ParentBeaconBlockRootPresent,
    #[error("Requests hash is present")]
    RequestsHashPresent,
    #[error("Block access list hash is not present")]
    BlockAccessListHashNotPresent,
    #[error("Block access list hash is present")]
    BlockAccessListHashPresent,
    #[error("Slot number is not present")]
    SlotNumberNotPresent,
    #[error("Slot number is present")]
    SlotNumberPresent,
    #[error("Withdrawals root not present")]
    WithdrawalsRootNotPresent,
    #[error("Withdrawals root is present")]
    WithdrawalsRootPresent,
    #[error("Burned fees is present")]
    BurnedFeesPresent,
    // Proof-of-work errors
    #[error("Difficulty is incorrect")]
    DifficultyIncorrect,
    #[error("Extra data does not mark the DAO fork")]
    DaoExtraDataIncorrect,
    #[error("A proof-of-work block cannot follow a proof-of-stake block")]
    ProofOfWorkAfterMerge,
    #[error("The chain configures no transition to proof of stake")]
    ProofOfStakeNotConfigured,
}

#[derive(Debug, thiserror::Error)]
pub enum InvalidBlockBodyError {
    #[error("Withdrawals root does not match")]
    WithdrawalsRootNotMatch,
    #[error("Transactions root does not match")]
    TransactionsRootNotMatch,
    #[error("Ommers is not empty")]
    OmmersIsNotEmpty,
    #[error("Ommers hash does not match")]
    OmmersHashNotMatch,
    #[error("A block may include at most two ommers")]
    TooManyOmmers,
    #[error("Ommer included twice")]
    DuplicateOmmer,
}

/// Validates that the header fields are correct in reference to the parent_header
///
/// The chain config tells, by block number, whether the header is before London, the block
/// that activates it, or a later one.
pub fn validate_block_header(
    header: &BlockHeader,
    parent_header: &BlockHeader,
    chain_config: &ChainConfig,
    elasticity_multiplier: u64,
) -> Result<(), InvalidBlockHeaderError> {
    if header.gas_used > header.gas_limit {
        return Err(InvalidBlockHeaderError::GasUsedGreaterThanGasLimit);
    }

    let fork = chain_config.fork_for_header(header);
    let is_proof_of_work = fork < Fork::Paris;
    let follows_proof_of_work = chain_config.fork_for_header(parent_header) < Fork::Paris;
    if is_proof_of_work {
        if !follows_proof_of_work {
            return Err(InvalidBlockHeaderError::ProofOfWorkAfterMerge);
        }
        // Withdrawals start at Shanghai, after the Merge.
        if header.withdrawals_root.is_some() {
            return Err(InvalidBlockHeaderError::WithdrawalsRootPresent);
        }
    } else if follows_proof_of_work && !chain_config.is_merge_configured() {
        // The first proof-of-stake block follows a proof-of-work one only on a chain
        // that schedules the Merge.
        return Err(InvalidBlockHeaderError::ProofOfStakeNotConfigured);
    }

    // EIP-1559: a header has a base fee from the block that activates London on, and an earlier
    // one does not.
    let is_london = chain_config.is_london_activated(header.number);
    match (is_london, header.base_fee_per_gas) {
        (true, None) => return Err(InvalidBlockHeaderError::BaseFeePerGasNotPresent),
        (false, Some(_)) => return Err(InvalidBlockHeaderError::BaseFeePerGasPresent),
        _ => {}
    }

    // `None` if the gas limit is not valid.
    let expected_base_fee_per_gas = if chain_config.london_block == Some(header.number) {
        // EIP-1559: the block that activates London has the initial base fee, whatever its
        // parent has, and its gas limit is bounded by the parent's times the elasticity
        // multiplier, as the parent's gas target is its gas limit.
        child_gas_limits(parent_header.gas_limit, elasticity_multiplier)
            .is_some_and(|limits| limits.contains(&header.gas_limit))
            .then_some(Some(INITIAL_BASE_FEE))
    } else if is_london {
        // The parent is from London on too, so it has a base fee. Without it, there is no
        // base fee the header could have.
        let Some(parent_base_fee_per_gas) = parent_header.base_fee_per_gas else {
            return Err(InvalidBlockHeaderError::BaseFeePerGasIncorrect);
        };
        calculate_base_fee_per_gas(
            header.gas_limit,
            parent_header.gas_limit,
            parent_header.gas_used,
            parent_base_fee_per_gas,
            elasticity_multiplier,
        )
        .map(Some)
    } else {
        // Before London only the gas limit is checked, whatever base fee the parent has.
        check_gas_limit(header.gas_limit, parent_header.gas_limit).then_some(None)
    }
    .ok_or(InvalidBlockHeaderError::GasLimitTooFarFromParent)?;

    if expected_base_fee_per_gas != header.base_fee_per_gas {
        return Err(InvalidBlockHeaderError::BaseFeePerGasIncorrect);
    }

    if header.timestamp <= parent_header.timestamp {
        return Err(InvalidBlockHeaderError::TimestampNotGreaterThanParent);
    }

    if parent_header.number.checked_add(1) != Some(header.number) {
        return Err(InvalidBlockHeaderError::BlockNumberNotOneGreater);
    }

    if header.extra_data.len() > 32 {
        return Err(InvalidBlockHeaderError::ExtraDataTooLong);
    }

    if is_proof_of_work {
        validate_proof_of_work_fields(header, parent_header, chain_config, fork)?;
    } else {
        if !header.difficulty.is_zero() {
            return Err(InvalidBlockHeaderError::DifficultyNotZero);
        }

        if header.nonce != 0 {
            return Err(InvalidBlockHeaderError::NonceNotZero);
        }

        if header.ommers_hash != *DEFAULT_OMMERS_HASH {
            return Err(InvalidBlockHeaderError::OmmersHashNotDefault);
        }
    }

    if header.parent_hash != parent_header.hash() {
        return Err(InvalidBlockHeaderError::ParentHashIncorrect);
    }

    Ok(())
}

/// The extra data the blocks of the DAO fork range carry on the chain that took it.
pub const DAO_FORK_EXTRA_DATA: &[u8] = b"dao-hard-fork";
/// How many blocks, from the DAO fork block on, must carry [`DAO_FORK_EXTRA_DATA`].
pub const DAO_FORK_EXTRA_RANGE: u64 = 10;

/// The fields whose rules only a proof-of-work block has: its difficulty and the DAO fork's
/// extra data. The seal itself (the proof-of-work nonce and mix hash) is not checked.
fn validate_proof_of_work_fields(
    header: &BlockHeader,
    parent_header: &BlockHeader,
    chain_config: &ChainConfig,
    fork: Fork,
) -> Result<(), InvalidBlockHeaderError> {
    let expected_difficulty = calculate_block_difficulty(
        fork,
        header.number,
        header.timestamp,
        parent_header.timestamp,
        parent_header.difficulty,
        parent_header.ommers_hash != *DEFAULT_OMMERS_HASH,
    );
    if expected_difficulty != Some(header.difficulty) {
        return Err(InvalidBlockHeaderError::DifficultyIncorrect);
    }

    // The DAO fork range carries the marker on the chain that took the fork, and must
    // not carry it on the chain that refused it.
    if let Some(dao_block) = chain_config.dao_fork_block
        && header.number >= dao_block
        && header.number - dao_block < DAO_FORK_EXTRA_RANGE
        && chain_config.dao_fork_support != (header.extra_data.as_ref() == DAO_FORK_EXTRA_DATA)
    {
        return Err(InvalidBlockHeaderError::DaoExtraDataIncorrect);
    }

    Ok(())
}

/// The lowest difficulty a proof-of-work block may have.
pub const MINIMUM_DIFFICULTY: u64 = 131_072;

/// How many blocks the difficulty bomb is held back by, per fork: EIP-649
/// (Byzantium), EIP-1234 (Constantinople), EIP-2384 (Muir Glacier), EIP-3554
/// (London), EIP-4345 (Arrow Glacier) and EIP-5133 (Gray Glacier).
fn bomb_delay_blocks(fork: Fork) -> u64 {
    match fork {
        Fork::GrayGlacier => 11_400_000,
        Fork::ArrowGlacier => 10_700_000,
        Fork::London => 9_700_000,
        Fork::MuirGlacier | Fork::Berlin => 9_000_000,
        Fork::Constantinople | Fork::Petersburg | Fork::Istanbul => 5_000_000,
        Fork::Byzantium => 3_000_000,
        _ => 0,
    }
}

/// The difficulty a proof-of-work block must have, given its parent. `None` when
/// the result does not fit 256 bits, which no header can carry.
///
/// Frontier moves the parent difficulty by 1/2048 up or down around a 13-second
/// block time. Homestead (EIP-2) scales the step with the time taken; Byzantium
/// (EIP-100) adds the parent's ommers to the target and delays the bomb, and later
/// forks only delay the bomb further.
pub fn calculate_block_difficulty(
    fork: Fork,
    block_number: u64,
    block_timestamp: u64,
    parent_timestamp: u64,
    parent_difficulty: U256,
    parent_has_ommers: bool,
) -> Option<U256> {
    let step = parent_difficulty / U256::from(2048u64);
    let elapsed = block_timestamp.saturating_sub(parent_timestamp);
    let difficulty = if fork < Fork::Homestead {
        if elapsed < 13 {
            parent_difficulty.checked_add(step)?
        } else {
            parent_difficulty.saturating_sub(step)
        }
    } else {
        let (target, period) = if fork < Fork::Byzantium {
            (1i64, 10u64)
        } else {
            (if parent_has_ommers { 2 } else { 1 }, 9)
        };
        let factor = i64::try_from(elapsed / period)
            .map(|periods| target.saturating_sub(periods))
            .unwrap_or(i64::MIN)
            .max(-99);
        let adjustment = step.checked_mul(U256::from(factor.unsigned_abs()))?;
        if factor >= 0 {
            parent_difficulty.checked_add(adjustment)?
        } else {
            parent_difficulty.saturating_sub(adjustment)
        }
    };

    // The floor applies before the bomb. The execution specs apply it after; the two
    // orders only differ for a difficulty near the floor once the bomb has started,
    // which mainnet never had, and the EF difficulty vectors pass with either.
    let difficulty = difficulty.max(U256::from(MINIMUM_DIFFICULTY));

    // The bomb adds 2^(n - 2) after n full periods of 100,000 blocks past the delay.
    let periods = block_number.saturating_sub(bomb_delay_blocks(fork)) / 100_000;
    if block_number >= bomb_delay_blocks(fork) && periods >= 2 {
        let exponent = usize::try_from(periods - 2).ok().filter(|e| *e < 256)?;
        difficulty.checked_add(U256::one() << exponent)
    } else {
        Some(difficulty)
    }
}

/// Validates that the body matches with the header
pub fn validate_block_body(
    block_header: &BlockHeader,
    block_body: &BlockBody,
    crypto: &dyn Crypto,
) -> Result<(), InvalidBlockBodyError> {
    // Validates that:
    //  - Transactions root and withdrawals root matches with the header
    //  - Since the Merge, ommers is empty -> https://eips.ethereum.org/EIPS/eip-3675
    //  - Before it, ommers is a valid list that the header commits to
    validate_body_transactions(block_header, block_body, crypto)?;

    if block_header.difficulty.is_zero() {
        if !block_body.ommers.is_empty() {
            return Err(InvalidBlockBodyError::OmmersIsNotEmpty);
        }
    } else {
        validate_ommers_list(block_header, &block_body.ommers, crypto)?;
    }

    validate_body_withdrawals(block_header, block_body, crypto)
}

/// Validates that the body matches with the header of a block of any fork
///
/// A block from before the Merge has the ommers that its header commits to, and only that is
/// checked here: [`validate_block_body`] also applies the rules for the list that a block to
/// execute must follow. A header since the Merge commits to an empty list, so for it both accept
/// the same bodies.
pub fn validate_historical_block_body(
    block_header: &BlockHeader,
    block_body: &BlockBody,
    crypto: &dyn Crypto,
) -> Result<(), InvalidBlockBodyError> {
    validate_body_transactions(block_header, block_body, crypto)?;

    let computed_ommers_hash = H256(crypto.keccak256(&block_body.ommers.encode_to_vec()));
    if block_header.ommers_hash != computed_ommers_hash {
        return Err(InvalidBlockBodyError::OmmersHashNotMatch);
    }

    validate_body_withdrawals(block_header, block_body, crypto)
}

fn validate_body_transactions(
    block_header: &BlockHeader,
    block_body: &BlockBody,
    crypto: &dyn Crypto,
) -> Result<(), InvalidBlockBodyError> {
    let computed_tx_root = compute_transactions_root(&block_body.transactions, crypto);

    if block_header.transactions_root != computed_tx_root {
        return Err(InvalidBlockBodyError::TransactionsRootNotMatch);
    }

    Ok(())
}

fn validate_body_withdrawals(
    block_header: &BlockHeader,
    block_body: &BlockBody,
    crypto: &dyn Crypto,
) -> Result<(), InvalidBlockBodyError> {
    match (block_header.withdrawals_root, &block_body.withdrawals) {
        (Some(withdrawals_root), Some(withdrawals)) => {
            let computed_withdrawals_root = compute_withdrawals_root(withdrawals, crypto);
            if withdrawals_root != computed_withdrawals_root {
                return Err(InvalidBlockBodyError::WithdrawalsRootNotMatch);
            }
        }
        // Post-Shanghai, the withdrawals field must be present in the body even when
        // empty. A body that omits it is malformed, regardless of the header's
        // withdrawals_root — geth ("missing withdrawals in block body"), reth,
        // nethermind, erigon and besu all reject this shape.
        (None, None) => {}
        _ => return Err(InvalidBlockBodyError::WithdrawalsRootNotMatch),
    }

    Ok(())
}

/// The most ommers a proof-of-work block may include.
pub const MAX_OMMERS: usize = 2;

/// Body rules for the ommers of a proof-of-work block: the list hashes to the
/// header's ommers hash, holds at most two headers, and holds each one once. Their
/// relation to the chain is checked where the chain is known.
fn validate_ommers_list(
    block_header: &BlockHeader,
    ommers: &[BlockHeader],
    crypto: &dyn Crypto,
) -> Result<(), InvalidBlockBodyError> {
    let mut encoded = Vec::new();
    ethrex_rlp::encode::encode_length(ommers.iter().map(RLPEncode::length).sum(), &mut encoded);
    for ommer in ommers {
        ommer.encode(&mut encoded);
    }
    if crypto.keccak256(&encoded) != block_header.ommers_hash.0 {
        return Err(InvalidBlockBodyError::OmmersHashNotMatch);
    }
    if ommers.len() > MAX_OMMERS {
        return Err(InvalidBlockBodyError::TooManyOmmers);
    }
    if let [first, second] = ommers
        && first.hash() == second.hash()
    {
        return Err(InvalidBlockBodyError::DuplicateOmmer);
    }
    Ok(())
}

/// Normalizes a legacy post-Shanghai body shape produced by older ethrex versions,
/// which omitted the `withdrawals` field while the header committed to the
/// empty-withdrawals root. `validate_block_body` rejects that shape (reference
/// clients treat it as malformed on the wire), but blocks already sitting in a
/// node's store or in batch blobs published to L1 are immutable history. When the
/// header's withdrawals_root is exactly the empty-list root, `Some(vec![])` is the
/// provably-equivalent canonical body; any other root leaves the body untouched, and
/// validation rejects it exactly as before.
///
/// Only call this on bodies read from trusted local history (store re-execution,
/// blob reconstruction) — never on bodies received from the network.
pub fn normalize_legacy_withdrawals(header: &BlockHeader, body: &mut BlockBody) {
    if body.withdrawals.is_none() && header.withdrawals_root == Some(*EMPTY_WITHDRAWALS_HASH) {
        tracing::debug!(
            block = header.number,
            "Normalizing legacy omitted-withdrawals block body from trusted history"
        );
        body.withdrawals = Some(Vec::new());
    }
}

/// Validates that only the required field are present for a Prague block
/// Also validates excess_blob_gas value against parent's header
pub fn validate_prague_header_fields(
    header: &BlockHeader,
    parent_header: &BlockHeader,
    chain_config: &ChainConfig,
) -> Result<(), InvalidBlockHeaderError> {
    if header.excess_blob_gas.is_none() {
        return Err(InvalidBlockHeaderError::ExcessBlobGasNotPresent);
    }
    if header.blob_gas_used.is_none() {
        return Err(InvalidBlockHeaderError::BlobGasUsedNotPresent);
    }
    validate_excess_blob_gas(header, parent_header, chain_config)?;

    if header.parent_beacon_block_root.is_none() {
        return Err(InvalidBlockHeaderError::ParentBeaconBlockRootNotPresent);
    }
    if header.requests_hash.is_none() {
        return Err(InvalidBlockHeaderError::RequestsHashNotPresent);
    }
    if chain_config.is_amsterdam_activated(header.timestamp) {
        // EIP-7928: BAL hash and EIP-7843: slot_number are both mandatory
        // trailing header fields on Amsterdam. A header omitting either is
        // schema-invalid and must be rejected to match conformant clients.
        if header.block_access_list_hash.is_none() {
            return Err(InvalidBlockHeaderError::BlockAccessListHashNotPresent);
        }
        if header.slot_number.is_none() {
            return Err(InvalidBlockHeaderError::SlotNumberNotPresent);
        }
        // EIP-8079: burned_fees is an LStar header field. The RLP decoder takes any
        // trailing item as it, so a header before LStar may not carry one. From LStar
        // on, its value is checked against execution (`validate_burned_fees`), which
        // also rejects a header without it; the stateless path only fills it in after
        // executing, so its presence is not required here.
        if !chain_config.is_lstar_activated(header.timestamp) && header.burned_fees.is_some() {
            return Err(InvalidBlockHeaderError::BurnedFeesPresent);
        }
    } else {
        if header.block_access_list_hash.is_some() {
            return Err(InvalidBlockHeaderError::BlockAccessListHashPresent);
        }
        if header.slot_number.is_some() {
            return Err(InvalidBlockHeaderError::SlotNumberPresent);
        }
        if header.burned_fees.is_some() {
            return Err(InvalidBlockHeaderError::BurnedFeesPresent);
        }
    }
    Ok(())
}

/// Validates that only the required field are present for a Cancun block
/// Also validates excess_blob_gas value against parent's header
pub fn validate_cancun_header_fields(
    header: &BlockHeader,
    parent_header: &BlockHeader,
    chain_config: &ChainConfig,
) -> Result<(), InvalidBlockHeaderError> {
    if header.excess_blob_gas.is_none() {
        return Err(InvalidBlockHeaderError::ExcessBlobGasNotPresent);
    }
    if header.blob_gas_used.is_none() {
        return Err(InvalidBlockHeaderError::BlobGasUsedNotPresent);
    }
    validate_excess_blob_gas(header, parent_header, chain_config)?;
    if header.parent_beacon_block_root.is_none() {
        return Err(InvalidBlockHeaderError::ParentBeaconBlockRootNotPresent);
    }
    if header.requests_hash.is_some() {
        return Err(InvalidBlockHeaderError::RequestsHashPresent);
    }
    if header.block_access_list_hash.is_some() {
        return Err(InvalidBlockHeaderError::BlockAccessListHashPresent);
    }
    if header.slot_number.is_some() {
        return Err(InvalidBlockHeaderError::SlotNumberPresent);
    }
    if header.burned_fees.is_some() {
        return Err(InvalidBlockHeaderError::BurnedFeesPresent);
    }
    Ok(())
}

/// Validates that only the required field are present for a pre Cancun block
/// Also validates excess_blob_gas value against parent's header
pub fn validate_pre_cancun_header_fields(
    header: &BlockHeader,
) -> Result<(), InvalidBlockHeaderError> {
    if header.excess_blob_gas.is_some() {
        return Err(InvalidBlockHeaderError::ExcessBlobGasPresent);
    }
    if header.blob_gas_used.is_some() {
        return Err(InvalidBlockHeaderError::BlobGasUsedPresent);
    }
    if header.parent_beacon_block_root.is_some() {
        return Err(InvalidBlockHeaderError::ParentBeaconBlockRootPresent);
    }
    if header.requests_hash.is_some() {
        return Err(InvalidBlockHeaderError::RequestsHashPresent);
    }
    if header.block_access_list_hash.is_some() {
        return Err(InvalidBlockHeaderError::BlockAccessListHashPresent);
    }
    if header.slot_number.is_some() {
        return Err(InvalidBlockHeaderError::SlotNumberPresent);
    }
    if header.burned_fees.is_some() {
        return Err(InvalidBlockHeaderError::BurnedFeesPresent);
    }
    Ok(())
}

fn validate_excess_blob_gas(
    header: &BlockHeader,
    parent_header: &BlockHeader,
    chain_config: &ChainConfig,
) -> Result<(), InvalidBlockHeaderError> {
    let expected_excess_blob_gas = match chain_config.get_fork_blob_schedule(header.timestamp) {
        Some(schedule) => {
            calc_excess_blob_gas(parent_header, schedule, chain_config.fork(header.timestamp))
                .ok_or(InvalidBlockHeaderError::ExcessBlobGasIncorrect)?
        }
        None => 0,
    };
    if header
        .excess_blob_gas
        .is_none_or(|header_excess_blob_gas| header_excess_blob_gas != expected_excess_blob_gas)
    {
        return Err(InvalidBlockHeaderError::ExcessBlobGasIncorrect);
    }
    Ok(())
}

/// The excess blob gas of a child of `parent` (EIP-4844, and EIP-7918 from Osaka on), or `None`
/// if `parent` has no valid child: `schedule` is not valid, or a step of the formula is past
/// `u64::MAX`, where the spec's `U64` arithmetic raises.
pub fn calc_excess_blob_gas(
    parent: &BlockHeader,
    schedule: ForkBlobSchedule,
    fork: Fork,
) -> Option<u64> {
    if !schedule.is_valid() {
        return None;
    }
    let parent_blob_gas_used = parent.blob_gas_used.unwrap_or_default();
    let parent_base_fee_per_gas = parent.base_fee_per_gas.unwrap_or_default();
    let parent_excess_blob_gas = parent.excess_blob_gas.unwrap_or_default();

    let parent_blob_gas = parent_excess_blob_gas.checked_add(parent_blob_gas_used)?;
    let target_blob_gas_per_block = u64::from(schedule.target) * u64::from(GAS_PER_BLOB);
    if parent_blob_gas < target_blob_gas_per_block {
        return Some(0);
    }

    if fork >= Fork::Osaka {
        let execution_price = U256::from(BLOB_BASE_COST) * U256::from(parent_base_fee_per_gas);
        // The reserve price applies while the execution price is over the blob price. The
        // execution price is under 2^77, so a blob price past `U256::MAX` is over it.
        let reserve_price_applies = fake_exponential(
            U256::from(MIN_BASE_FEE_PER_BLOB_GAS),
            U256::from(parent_excess_blob_gas),
            schedule.base_fee_update_fraction,
        )
        .ok()
        .and_then(|blob_base_fee| blob_base_fee.checked_mul(U256::from(GAS_PER_BLOB)))
        .is_some_and(|blob_price| execution_price > blob_price);
        if reserve_price_applies {
            let above_target = u64::from(schedule.max - schedule.target);
            let scaled = parent_blob_gas_used.checked_mul(above_target)? / u64::from(schedule.max);
            return parent_excess_blob_gas.checked_add(scaled);
        }
    }

    Some(parent_blob_gas - target_blob_gas_per_block)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::constants::EMPTY_KECCAK_HASH;
    use crate::types::{
        BLOB_BASE_FEE_UPDATE_FRACTION, ELASTICITY_MULTIPLIER, INITIAL_BASE_FEE, MAX_GAS_LIMIT,
    };
    use ethereum_types::H160;
    use hex_literal::hex;
    use std::str::FromStr;

    #[test]
    fn test_compute_withdrawals_root() {
        // Source: https://github.com/ethereum/tests/blob/9760400e667eba241265016b02644ef62ab55de2/BlockchainTests/EIPTests/bc4895-withdrawals/amountIs0.json
        // "withdrawals" : [
        //             {
        //                 "address" : "0xc94f5374fce5edbc8e2a8697c15331677e6ebf0b",
        //                 "amount" : "0x00",
        //                 "index" : "0x00",
        //                 "validatorIndex" : "0x00"
        //             }
        //         ]
        // "withdrawalsRoot" : "0x48a703da164234812273ea083e4ec3d09d028300cd325b46a6a75402e5a7ab95"
        let withdrawals = vec![Withdrawal {
            index: 0x00,
            validator_index: 0x00,
            address: H160::from_slice(&hex!("c94f5374fce5edbc8e2a8697c15331677e6ebf0b")),
            amount: 0x00_u64,
        }];
        let expected_root = H256::from_slice(&hex!(
            "48a703da164234812273ea083e4ec3d09d028300cd325b46a6a75402e5a7ab95"
        ));
        let root = compute_withdrawals_root(&withdrawals, &ethrex_crypto::NativeCrypto);
        assert_eq!(root, expected_root);
    }

    /// A proof-of-work child of `parent` valid under `config`, which the tests then break.
    fn pow_child(config: &ChainConfig, parent: &BlockHeader) -> BlockHeader {
        let number = parent.number + 1;
        let timestamp = parent.timestamp + 13;
        let fork = config.get_fork_at(number, timestamp, false);
        let gas_limit = if config.london_block == Some(number) {
            parent.gas_limit * ELASTICITY_MULTIPLIER
        } else {
            parent.gas_limit
        };
        let base_fee_per_gas = if config.london_block == Some(number) {
            Some(INITIAL_BASE_FEE)
        } else if fork >= Fork::London {
            calculate_base_fee_per_gas(
                gas_limit,
                parent.gas_limit,
                parent.gas_used,
                parent.base_fee_per_gas.unwrap(),
                ELASTICITY_MULTIPLIER,
            )
        } else {
            None
        };
        let in_dao_range = config
            .dao_fork_block
            .is_some_and(|block| number >= block && number - block < DAO_FORK_EXTRA_RANGE);
        BlockHeader {
            parent_hash: parent.hash(),
            number,
            timestamp,
            gas_limit,
            base_fee_per_gas,
            difficulty: calculate_block_difficulty(
                fork,
                number,
                timestamp,
                parent.timestamp,
                parent.difficulty,
                parent.ommers_hash != *DEFAULT_OMMERS_HASH,
            )
            .unwrap(),
            extra_data: if in_dao_range && config.dao_fork_support {
                Bytes::from_static(DAO_FORK_EXTRA_DATA)
            } else {
                Bytes::new()
            },
            nonce: 7,
            ommers_hash: *DEFAULT_OMMERS_HASH,
            ..Default::default()
        }
    }

    fn pow_genesis() -> BlockHeader {
        BlockHeader {
            difficulty: U256::from(MINIMUM_DIFFICULTY),
            gas_limit: 10_000_000,
            ommers_hash: *DEFAULT_OMMERS_HASH,
            ..Default::default()
        }
    }

    fn validate(config: &ChainConfig, header: &BlockHeader, parent: &BlockHeader) -> bool {
        validate_block_header(header, parent, config, ELASTICITY_MULTIPLIER).is_ok()
    }

    #[test]
    fn base_fee_follows_london() {
        let config = ChainConfig {
            homestead_block: Some(0),
            london_block: Some(2),
            ..Default::default()
        };
        let genesis = pow_genesis();
        let block_1 = pow_child(&config, &genesis);
        assert!(validate(&config, &block_1, &genesis));
        // No base fee before London.
        let with_fee = BlockHeader {
            base_fee_per_gas: Some(INITIAL_BASE_FEE),
            ..block_1.clone()
        };
        assert!(!validate(&config, &with_fee, &genesis));

        // The fork block doubles the gas limit and starts the base fee at its initial value.
        let block_2 = pow_child(&config, &block_1);
        assert_eq!(block_2.gas_limit, 2 * block_1.gas_limit);
        assert!(validate(&config, &block_2, &block_1));
        let wrong_fee = BlockHeader {
            base_fee_per_gas: Some(INITIAL_BASE_FEE + 1),
            ..block_2.clone()
        };
        assert!(!validate(&config, &wrong_fee, &block_1));
        let no_fee = BlockHeader {
            base_fee_per_gas: None,
            ..block_2.clone()
        };
        assert!(!validate(&config, &no_fee, &block_1));
        let undoubled = BlockHeader {
            gas_limit: block_1.gas_limit,
            ..block_2.clone()
        };
        assert!(!validate(&config, &undoubled, &block_1));

        // After the fork block, the EIP-1559 formula.
        let block_3 = pow_child(&config, &block_2);
        assert!(validate(&config, &block_3, &block_2));
        let wrong_difficulty = BlockHeader {
            difficulty: block_3.difficulty + 1,
            ..block_3
        };
        assert!(!validate(&config, &wrong_difficulty, &block_2));
    }

    #[test]
    fn dao_marker_on_both_sides_of_the_fork() {
        let supporting = ChainConfig {
            homestead_block: Some(0),
            dao_fork_block: Some(1),
            dao_fork_support: true,
            ..Default::default()
        };
        let genesis = pow_genesis();
        let marked = pow_child(&supporting, &genesis);
        assert_eq!(marked.extra_data.as_ref(), DAO_FORK_EXTRA_DATA);
        assert!(validate(&supporting, &marked, &genesis));
        let unmarked = BlockHeader {
            extra_data: Bytes::new(),
            ..marked.clone()
        };
        assert!(!validate(&supporting, &unmarked, &genesis));

        let refusing = ChainConfig {
            dao_fork_support: false,
            ..supporting
        };
        assert!(validate(&refusing, &unmarked, &genesis));
        assert!(!validate(&refusing, &marked, &genesis));
    }

    #[test]
    fn proof_of_work_never_follows_proof_of_stake() {
        // A terminal total difficulty the chain never reaches: only the difficulty field
        // tells the two kinds of block apart.
        let config = ChainConfig {
            homestead_block: Some(0),
            london_block: Some(0),
            terminal_total_difficulty: Some(U256::MAX),
            ..Default::default()
        };
        let genesis = BlockHeader {
            base_fee_per_gas: Some(INITIAL_BASE_FEE),
            ..pow_genesis()
        };
        let block_1 = pow_child(&config, &genesis);
        assert!(validate(&config, &block_1, &genesis));
        // A proof-of-stake parent.
        let pos_parent = BlockHeader {
            difficulty: U256::zero(),
            nonce: 0,
            ..block_1.clone()
        };
        let pow_after = BlockHeader {
            parent_hash: pos_parent.hash(),
            ..pow_child(&ChainConfig::default(), &block_1)
        };
        assert!(matches!(
            validate_block_header(&pow_after, &pos_parent, &config, ELASTICITY_MULTIPLIER),
            Err(InvalidBlockHeaderError::ProofOfWorkAfterMerge)
        ));
    }

    #[test]
    fn proof_of_work_header_has_no_withdrawals_root() {
        let config = ChainConfig {
            homestead_block: Some(0),
            ..Default::default()
        };
        let genesis = pow_genesis();
        let block_1 = pow_child(&config, &genesis);
        assert!(validate(&config, &block_1, &genesis));
        for withdrawals_root in [*EMPTY_WITHDRAWALS_HASH, H256::repeat_byte(0xAB)] {
            let with_withdrawals = BlockHeader {
                withdrawals_root: Some(withdrawals_root),
                ..block_1.clone()
            };
            assert!(matches!(
                validate_block_header(&with_withdrawals, &genesis, &config, ELASTICITY_MULTIPLIER),
                Err(InvalidBlockHeaderError::WithdrawalsRootPresent)
            ));
        }
    }

    #[test]
    fn proof_of_stake_needs_a_configured_merge() {
        let no_merge = ChainConfig {
            homestead_block: Some(0),
            london_block: Some(0),
            ..Default::default()
        };
        let genesis = BlockHeader {
            base_fee_per_gas: Some(INITIAL_BASE_FEE),
            ..pow_genesis()
        };
        let pos_child = BlockHeader {
            parent_hash: genesis.hash(),
            number: 1,
            timestamp: 12,
            gas_limit: genesis.gas_limit,
            base_fee_per_gas: calculate_base_fee_per_gas(
                genesis.gas_limit,
                genesis.gas_limit,
                0,
                INITIAL_BASE_FEE,
                ELASTICITY_MULTIPLIER,
            ),
            ommers_hash: *DEFAULT_OMMERS_HASH,
            ..Default::default()
        };
        assert!(matches!(
            validate_block_header(&pos_child, &genesis, &no_merge, ELASTICITY_MULTIPLIER),
            Err(InvalidBlockHeaderError::ProofOfStakeNotConfigured)
        ));
        let merging = ChainConfig {
            terminal_total_difficulty: Some(U256::from(0x20000)),
            ..no_merge
        };
        assert!(validate(&merging, &pos_child, &genesis));
    }

    /// Cases sampled from the difficulty vectors of the EF legacy tests
    /// (`BasicTests/difficulty*.json`): every formula, bombs and parents with ommers.
    #[test]
    fn block_difficulty_matches_reference_vectors() {
        let cases: [(Fork, u64, u64, u64, &str, bool, &str); 40] = [
            (
                Fork::Frontier,
                1000000,
                30448302265,
                30448302265,
                "0x4186b5cec65016d6",
                false,
                "0x418ee6a58028e1d8",
            ),
            (
                Fork::Frontier,
                1100000,
                28734095759,
                28734095759,
                "0x5035ce41b60d75f2",
                false,
                "0x503fd4fb7e4439a0",
            ),
            (
                Fork::Frontier,
                1200000,
                13371616232,
                13371616232,
                "0x7f920654365494ff",
                false,
                "0x7fa1f89500db6391",
            ),
            (
                Fork::Frontier,
                100000,
                33874620833,
                33874620833,
                "0x311e39717f101259",
                true,
                "0x31245d38ad3ff45b",
            ),
            (
                Fork::Frontier,
                200000,
                16305663709,
                16305663709,
                "0x7bff9faf45ea0f1f",
                true,
                "0x7c0f1fa33bd2cc61",
            ),
            (
                Fork::Frontier,
                100000,
                31458435210,
                31458435210,
                "0x6a8007579a9bec39",
                false,
                "0x6a8d5758858f3fb6",
            ),
            (
                Fork::Frontier,
                1000000,
                5592809032,
                5592809024,
                "0x3145c540e4282305",
                true,
                "0x314bedf98c44a909",
            ),
            (
                Fork::Frontier,
                1900000,
                22201277409,
                22201277391,
                "0x18b030229729af62",
                false,
                "0x18ad1a1c92d8ca2d",
            ),
            (
                Fork::Homestead,
                1000000,
                31320690524,
                31320690524,
                "0x2a31cebfaa59b620",
                false,
                "0x2a3714f9824f0256",
            ),
            (
                Fork::Homestead,
                1100000,
                21513998791,
                21513998791,
                "0x54d93f8be43343c5",
                false,
                "0x54e3dab3d5afcc2d",
            ),
            (
                Fork::Homestead,
                1200000,
                24373303213,
                24373303213,
                "0x4312da398800b2d8",
                false,
                "0x431b3c94cf31b6ee",
            ),
            (
                Fork::Homestead,
                100000,
                764637311,
                764637311,
                "0x1c31c40a353190b8",
                true,
                "0x1c354a42b67836ea",
            ),
            (
                Fork::Homestead,
                200000,
                6308055711,
                6308055711,
                "0x1975731ee7515b45",
                true,
                "0x1978a1cd4b2e4571",
            ),
            (
                Fork::Homestead,
                100000,
                27989683724,
                27989683724,
                "0x6aa9fe0e7a00ac12",
                false,
                "0x6ab7534e3bcfec27",
            ),
            (
                Fork::Homestead,
                1000000,
                845732252,
                845732244,
                "0x390e3eda549bc01d",
                true,
                "0x391560a22fe65495",
            ),
            (
                Fork::Homestead,
                1900000,
                6763072090,
                6763072072,
                "0x24c297fea844ed15",
                false,
                "0x24c297fea846ed15",
            ),
            (
                Fork::Byzantium,
                1000000,
                17727837036,
                17727837036,
                "0x6d0e8c64f05abcfa",
                false,
                "0x6d1c2e367cf8c851",
            ),
            (
                Fork::Byzantium,
                1100000,
                16952696188,
                16952696188,
                "0x0ee74ab36df45d97",
                false,
                "0x0ee9279cc4621c22",
            ),
            (
                Fork::Byzantium,
                1200000,
                8399096479,
                8399096479,
                "0x043e9d08653ad043",
                false,
                "0x043f24dc0647779d",
            ),
            (
                Fork::Byzantium,
                100000,
                17653377826,
                17653377826,
                "0x1809537a2ca8a643",
                true,
                "0x180f55cf0b33d06b",
            ),
            (
                Fork::Byzantium,
                200000,
                18849552958,
                18849552958,
                "0x3041e213c4910c9d",
                true,
                "0x304df28c498230df",
            ),
            (
                Fork::Byzantium,
                100000,
                10957703192,
                10957703192,
                "0x6963001f28ba95c2",
                false,
                "0x69702c7f2c9fad14",
            ),
            (
                Fork::Byzantium,
                1000000,
                21570469232,
                21570469224,
                "0x7613cde963e56f2a",
                true,
                "0x763152dcde3e6884",
            ),
            (
                Fork::Byzantium,
                1900000,
                12403162823,
                12403162805,
                "0x4a4e035726609e29",
                false,
                "0x4a44b996bb7bd216",
            ),
            (
                Fork::Constantinople,
                1000000,
                14865972680,
                14865972680,
                "0x61f014c863b8b083",
                false,
                "0x61fc52cafcc52799",
            ),
            (
                Fork::Constantinople,
                1100000,
                5537251663,
                5537251663,
                "0x2fb9182be22ee5e3",
                false,
                "0x2fbf0f4ee7ab2bbf",
            ),
            (
                Fork::Constantinople,
                1200000,
                9330943862,
                9330943862,
                "0x68ccd071e708751d",
                false,
                "0x68d9ea0bf545562b",
            ),
            (
                Fork::Constantinople,
                100000,
                25556262596,
                25556262596,
                "0x0ee0544ce26d799c",
                true,
                "0x0ee40c61f5a614fa",
            ),
            (
                Fork::Constantinople,
                200000,
                22882111502,
                22882111502,
                "0x0bed21b42ec7c25a",
                true,
                "0x0bf01cfc9bd3744a",
            ),
            (
                Fork::Constantinople,
                100000,
                26824051176,
                26824051176,
                "0x56bba5a95b3dff04",
                false,
                "0x56c67d1e106966c3",
            ),
            (
                Fork::Constantinople,
                1000000,
                17283500052,
                17283500044,
                "0x18afb0df7ead9a59",
                true,
                "0x18b5dccbb68d45bf",
            ),
            (
                Fork::Constantinople,
                1900000,
                13898756201,
                13898756183,
                "0x470d29d79f9f7f82",
                false,
                "0x4704483264ab8b93",
            ),
            (
                Fork::MuirGlacier,
                1000000,
                14865972680,
                14865972680,
                "0x61f014c863b8b083",
                false,
                "0x61fc52cafcc52799",
            ),
            (
                Fork::MuirGlacier,
                2000000,
                29006023531,
                29006023511,
                "0x5540f93a4f1693ea",
                false,
                "0x5536511b27ccb118",
            ),
            (
                Fork::MuirGlacier,
                2100000,
                24114350325,
                24114350305,
                "0x12ddd0998db7411c",
                false,
                "0x12db74df7a858a34",
            ),
            (
                Fork::MuirGlacier,
                100000,
                30998259653,
                30998259633,
                "0x38698bd3384bdef3",
                true,
                "0x38698bd3384bdef3",
            ),
            (
                Fork::MuirGlacier,
                200000,
                16732635665,
                16732635645,
                "0x48deff67ba1d1916",
                true,
                "0x48deff67ba1d1916",
            ),
            (
                Fork::MuirGlacier,
                100000,
                26824051176,
                26824051176,
                "0x56bba5a95b3dff04",
                false,
                "0x56c67d1e106966c3",
            ),
            (
                Fork::MuirGlacier,
                3100000,
                8868630369,
                8868630341,
                "0x33f29308e7fc0c52",
                false,
                "0x33e5966425c20d50",
            ),
            (
                Fork::MuirGlacier,
                4500000,
                11456991209,
                11456991173,
                "0x12d4e62ac04e45ad",
                false,
                "0x12cdd65470462855",
            ),
        ];
        for (fork, number, timestamp, parent_timestamp, parent, has_ommers, expected) in cases {
            let parent = U256::from_str_radix(parent.trim_start_matches("0x"), 16).unwrap();
            let expected = U256::from_str_radix(expected.trim_start_matches("0x"), 16).unwrap();
            assert_eq!(
                calculate_block_difficulty(
                    fork,
                    number,
                    timestamp,
                    parent_timestamp,
                    parent,
                    has_ommers
                ),
                Some(expected),
                "{fork:?} block {number}"
            );
        }
    }

    #[test]
    fn block_difficulty_floor_applies_before_the_bomb() {
        // A slow block brings the difficulty under the floor; the bomb (2^1 at block
        // 300,000) is added on top of the floor.
        assert_eq!(
            calculate_block_difficulty(
                Fork::Homestead,
                300_000,
                2_000,
                1_000,
                U256::from(MINIMUM_DIFFICULTY),
                false
            ),
            Some(U256::from(MINIMUM_DIFFICULTY + 2))
        );
        // No difficulty fits once the bomb exceeds 256 bits.
        assert_eq!(
            calculate_block_difficulty(Fork::Frontier, 30_000_000, 2, 1, U256::MAX, false),
            None
        );
    }

    #[test]
    fn test_validate_block_header() {
        let parent_block = BlockHeader {
            parent_hash: H256::from_str(
                "0x0000000000000000000000000000000000000000000000000000000000000000",
            )
            .unwrap(),
            ommers_hash: H256::from_str(
                "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
            )
            .unwrap(),
            coinbase: Address::zero(),
            state_root: H256::from_str(
                "0x590245a249decc317041b8dc7141cec0559c533efb82221e4e0a30a6456acf8b",
            )
            .unwrap(),
            transactions_root: H256::from_str(
                "0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421",
            )
            .unwrap(),
            receipts_root: H256::from_str(
                "0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421",
            )
            .unwrap(),
            logs_bloom: Bloom::from([0; 256]),
            difficulty: U256::zero(),
            number: 0,
            gas_limit: 0x016345785d8a0000,
            gas_used: 0,
            timestamp: 0,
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
        let block = BlockHeader {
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
        let config = london_from(0);
        assert!(
            validate_block_header(&block, &parent_block, &config, ELASTICITY_MULTIPLIER).is_ok()
        );
        assert_eq!(parent_block.encode_to_vec().len(), parent_block.length());
        assert_eq!(block.encode_to_vec().len(), block.length());
    }

    /// A chain config that activates London at `block`.
    fn london_from(block: u64) -> ChainConfig {
        ChainConfig {
            london_block: Some(block),
            ..Default::default()
        }
    }

    /// EIP-1559: the block that activates London, block 1 here, has the initial base fee
    /// whatever its parent used, and a gas limit bounded by twice its parent's, also on a
    /// parent with a base fee, as a custom genesis can have.
    #[test]
    fn first_london_block_has_the_initial_base_fee_and_twice_the_gas_limit_bound() {
        let cases = [0, 15_000_000, 30_000_000]
            .into_iter()
            .flat_map(|used| [None, Some(7), Some(INITIAL_BASE_FEE)].map(|fee| (used, fee)));
        for (parent_gas_used, parent_base_fee) in cases {
            let parent = BlockHeader {
                ommers_hash: *DEFAULT_OMMERS_HASH,
                gas_limit: 30_000_000,
                gas_used: parent_gas_used,
                base_fee_per_gas: parent_base_fee,
                ..Default::default()
            };
            let validate = |gas_limit, base_fee_per_gas| {
                let header = BlockHeader {
                    parent_hash: parent.hash(),
                    ommers_hash: *DEFAULT_OMMERS_HASH,
                    number: 1,
                    timestamp: 1,
                    gas_limit,
                    base_fee_per_gas: Some(base_fee_per_gas),
                    ..Default::default()
                };
                validate_block_header(&header, &parent, &london_from(1), ELASTICITY_MULTIPLIER)
            };
            let case = format!("used {parent_gas_used}, parent base fee {parent_base_fee:?}");
            // Within 60_000_000 / 1024 = 58_593 of 60_000_000, not of 30_000_000.
            for gas_limit in [60_000_000, 59_941_408, 60_058_592] {
                assert!(
                    validate(gas_limit, INITIAL_BASE_FEE).is_ok(),
                    "{case}, limit {gas_limit}"
                );
            }
            for gas_limit in [30_000_000, 59_941_407, 60_058_593] {
                assert!(
                    matches!(
                        validate(gas_limit, INITIAL_BASE_FEE),
                        Err(InvalidBlockHeaderError::GasLimitTooFarFromParent)
                    ),
                    "{case}, limit {gas_limit}"
                );
            }
            // Among them the base fees that the parent's use would give a later block.
            let from_parent = parent_base_fee.map(|parent_base_fee| {
                calculate_base_fee_per_gas(
                    30_000_000,
                    30_000_000,
                    parent_gas_used,
                    parent_base_fee,
                    ELASTICITY_MULTIPLIER,
                )
                .expect("a base fee")
            });
            let wrong = [875_000_000, 1_125_000_000, INITIAL_BASE_FEE + 1]
                .into_iter()
                .chain(from_parent)
                .filter(|fee| *fee != INITIAL_BASE_FEE);
            for base_fee_per_gas in wrong {
                assert!(
                    matches!(
                        validate(60_000_000, base_fee_per_gas),
                        Err(InvalidBlockHeaderError::BaseFeePerGasIncorrect)
                    ),
                    "{case}, base fee {base_fee_per_gas}"
                );
            }
        }
    }

    /// The bounds of a child's gas limit hold for every pair of values, also where the
    /// parent's gas limit plus or minus its delta is out of range.
    #[test]
    fn check_gas_limit_is_defined_for_every_pair() {
        let max = MAX_GAS_LIMIT;
        let max_delta = max / GAS_LIMIT_ADJUSTMENT_FACTOR;
        // The highest parent with a valid child: `highest - (highest / 1024 - 1)` is `max`.
        let highest = 9_232_388_040_800_870_406;
        for (gas_limit, parent_gas_limit, valid) in [
            (max, max, true),
            (max - max_delta + 1, max, true),
            (max - max_delta, max, false),
            (max, max - 1, true),
            // Never over the maximum gas limit, 2^63 - 1.
            (max + 1, max, false),
            (u64::MAX, max, false),
            (u64::MAX, u64::MAX, false),
            // A parent over it has children only if it can come down to it.
            (max, highest, true),
            (max - 1, highest, false),
            (max, highest + 1, false),
            (max, u64::MAX, false),
            (0, max, false),
            (max, 0, false),
            (0, 0, false),
            // A parent under the adjustment factor has no valid child.
            (1_023, 1_023, false),
            (5_000, 1_023, false),
            // Nor one too far under the minimum to reach it.
            (5_000, 4_996, false),
            (5_000, 4_997, true),
            (4_999, 5_000, false),
            (5_000, 5_000, true),
        ] {
            assert_eq!(
                check_gas_limit(gas_limit, parent_gas_limit),
                valid,
                "limit {gas_limit}, parent {parent_gas_limit}"
            );
        }
    }

    /// The first London block takes twice its parent's gas limit, which the maximum gas limit
    /// caps too: past half of it, a parent has no valid first London block.
    #[test]
    fn first_london_block_gas_limit_is_at_most_the_maximum() {
        let max = MAX_GAS_LIMIT;
        // The parent's gas limit, and the gas limits of the first London block on it, valid or
        // not.
        let cases = [
            (
                max / 2,
                vec![max - 1, max],
                vec![max + 1, 1 << 63, u64::MAX],
            ),
            (max, vec![], vec![max, max - 1, 1 << 63, u64::MAX]),
            (u64::MAX, vec![], vec![max, 1 << 63, u64::MAX]),
        ];
        for (parent_gas_limit, valid, invalid) in cases {
            let parent = BlockHeader {
                ommers_hash: *DEFAULT_OMMERS_HASH,
                gas_limit: parent_gas_limit,
                ..Default::default()
            };
            let validate = |gas_limit| {
                let header = BlockHeader {
                    parent_hash: parent.hash(),
                    ommers_hash: *DEFAULT_OMMERS_HASH,
                    number: 1,
                    timestamp: 1,
                    gas_limit,
                    base_fee_per_gas: Some(INITIAL_BASE_FEE),
                    ..Default::default()
                };
                validate_block_header(&header, &parent, &london_from(1), ELASTICITY_MULTIPLIER)
            };
            for gas_limit in valid {
                assert!(
                    validate(gas_limit).is_ok(),
                    "parent {parent_gas_limit}, limit {gas_limit}"
                );
            }
            for gas_limit in invalid {
                assert!(
                    matches!(
                        validate(gas_limit),
                        Err(InvalidBlockHeaderError::GasLimitTooFarFromParent)
                    ),
                    "parent {parent_gas_limit}, limit {gas_limit}"
                );
            }
        }
        assert_eq!(
            child_gas_limits(max / 2, 2),
            Some(max - 1 - 9_007_199_254_740_990..=max)
        );
        assert_eq!(child_gas_limits(max, 2), None);
        assert_eq!(child_gas_limits(u64::MAX, u64::MAX), None);
    }

    /// An elasticity multiplier of 0, or one past the parent's gas limit, leaves the parent
    /// without a gas target, and there is no base fee for its child after London.
    #[test]
    fn no_base_fee_without_a_gas_target() {
        for parent_gas_used in [0, 1, 15_000_000, 30_000_000] {
            for elasticity_multiplier in [0, 30_000_001, u64::MAX] {
                let base_fee = calculate_base_fee_per_gas(
                    30_000_000,
                    30_000_000,
                    parent_gas_used,
                    INITIAL_BASE_FEE,
                    elasticity_multiplier,
                );
                assert_eq!(
                    base_fee, None,
                    "used {parent_gas_used}, multiplier {elasticity_multiplier}"
                );
            }
        }
        for parent_gas_limit in [0, 5_000, 30_000_000, MAX_GAS_LIMIT, u64::MAX] {
            assert_eq!(child_gas_limits(parent_gas_limit, 0), None);
        }
        let header = |gas_limit, base_fee_per_gas| BlockHeader {
            ommers_hash: *DEFAULT_OMMERS_HASH,
            gas_limit,
            base_fee_per_gas,
            ..Default::default()
        };
        let validate = |parent_base_fee, london_block, gas_limit, elasticity_multiplier| {
            let parent = header(5_000, parent_base_fee);
            let child = BlockHeader {
                parent_hash: parent.hash(),
                number: 1,
                timestamp: 1,
                ..header(gas_limit, Some(INITIAL_BASE_FEE))
            };
            validate_block_header(
                &child,
                &parent,
                &london_from(london_block),
                elasticity_multiplier,
            )
        };
        let too_far = |result| {
            matches!(
                result,
                Err(InvalidBlockHeaderError::GasLimitTooFarFromParent)
            )
        };
        // A multiplier of 0 leaves no gas limit for the block that activates London, block 1
        // when London is from 1, and no gas target after it.
        for (parent_base_fee, london_block) in [(None, 1), (Some(INITIAL_BASE_FEE), 1)] {
            for gas_limit in [0, 5_000, 10_000] {
                assert!(too_far(validate(
                    parent_base_fee,
                    london_block,
                    gas_limit,
                    0
                )));
            }
        }
        assert!(too_far(validate(Some(INITIAL_BASE_FEE), 0, 5_000, 0)));
        // EIP-1559 takes the parent's gas limit as its gas target on the block that activates
        // London, so a multiplier past it is valid there: a parent with 5_000 gas and a
        // multiplier of 5_001 have the gas limits around 25_005_000 as children. After London
        // the same parent has a gas target of 5_000 / 5_001 = 0, and no child.
        let first_london_limits = child_gas_limits(5_000, 5_001).expect("gas limits");
        assert_eq!(first_london_limits, 24_980_583..=25_029_417);
        for gas_limit in [24_980_583, 25_005_000, 25_029_417] {
            validate(None, 1, gas_limit, 5_001).expect("valid block activating London");
        }
        for gas_limit in [5_000, 24_980_582, 25_029_418] {
            assert!(too_far(validate(None, 1, gas_limit, 5_001)));
        }
        for gas_limit in [5_000, 25_005_000] {
            assert!(too_far(validate(
                Some(INITIAL_BASE_FEE),
                0,
                gas_limit,
                5_001
            )));
        }
    }

    /// A header before London has no base fee, whatever its parent has, and only its gas limit
    /// is checked. One from London on has a base fee, and so does its parent but for the
    /// block that activates London.
    #[test]
    fn base_fee_presence_follows_the_london_block() {
        let parent = |gas_used, base_fee_per_gas| BlockHeader {
            ommers_hash: *DEFAULT_OMMERS_HASH,
            gas_limit: 30_000_000,
            gas_used,
            base_fee_per_gas,
            ..Default::default()
        };
        let child = |parent: &BlockHeader, gas_limit, base_fee_per_gas| BlockHeader {
            parent_hash: parent.hash(),
            ommers_hash: *DEFAULT_OMMERS_HASH,
            number: 1,
            timestamp: 1,
            gas_limit,
            base_fee_per_gas,
            ..Default::default()
        };
        let before_london = [
            ChainConfig::default(),
            london_from(2),
            london_from(u64::MAX),
        ];
        for gas_used in [0, 15_000_000, 30_000_000] {
            for parent_base_fee in [None, Some(7), Some(INITIAL_BASE_FEE)] {
                let parent = parent(gas_used, parent_base_fee);
                for config in &before_london {
                    let validate = |gas_limit, base_fee_per_gas| {
                        let child = child(&parent, gas_limit, base_fee_per_gas);
                        validate_block_header(&child, &parent, config, ELASTICITY_MULTIPLIER)
                    };
                    for gas_limit in [30_000_000, 30_029_295, 29_970_705] {
                        validate(gas_limit, None).expect("valid header before London");
                    }
                    for gas_limit in [30_029_296, 29_970_704, 60_000_000] {
                        assert!(matches!(
                            validate(gas_limit, None),
                            Err(InvalidBlockHeaderError::GasLimitTooFarFromParent)
                        ));
                    }
                    assert!(matches!(
                        validate(30_000_000, Some(INITIAL_BASE_FEE)),
                        Err(InvalidBlockHeaderError::BaseFeePerGasPresent)
                    ));
                }
                for london_block in [0, 1] {
                    let config = london_from(london_block);
                    assert!(matches!(
                        validate_block_header(
                            &child(&parent, 30_000_000, None),
                            &parent,
                            &config,
                            ELASTICITY_MULTIPLIER
                        ),
                        Err(InvalidBlockHeaderError::BaseFeePerGasNotPresent)
                    ));
                }
            }
            // After the block that activates London, a parent without a base fee leaves none for
            // its child.
            let parent = parent(gas_used, None);
            for base_fee_per_gas in [INITIAL_BASE_FEE, 875_000_000, 1_125_000_000] {
                assert!(matches!(
                    validate_block_header(
                        &child(&parent, 30_000_000, Some(base_fee_per_gas)),
                        &parent,
                        &london_from(0),
                        ELASTICITY_MULTIPLIER
                    ),
                    Err(InvalidBlockHeaderError::BaseFeePerGasIncorrect)
                ));
            }
        }
    }

    #[test]
    fn test_compute_transactions_root() {
        let encoded_transactions = [
            "0x01f8d68330182404842daf517a830186a08080b880c1597f3c842558e64df52c3e0f0973067577c030c0c6578dbb2eef63155a21106fd4426057527f296b2ecdfabc81e34ffc82e89dec20f6b7c41fa1969d3c3bc44262c86f08b5b76077527fb7ece918787c50c878052c30a8b1d4abc07331e6d14b8ded52bbc58a6e9992b76097527f0110937c38cc13b914f201fc09dc6f7a80c001a09930cb92b4a27dce971c697a8c47fa34c98d076abc7b36e1239d6abcfc7c8403a041b35118447fe77c38c0b3a92a2dd3ecba4a9e4b35cc6534cd787f56c0cf2e21",
            "0xf86e81fa843127403882f61894db8d964741c53e55df9c2d4e9414c6c96482874e870aa87bee538000808360306ca03aa421df67a101c45ff9cb06ce28f518a5d8d8dbb76a79361280071909650a27a05a447ff053c4ae601cfe81859b58d5603f2d0a73481c50f348089032feb0b073",
            "0x02f8ef83301824048413f157f8842daf517a830186a094000000000000000000000000000000000000000080b8807a0a600060a0553db8600060c855c77fb29ecd7661d8aefe101a0db652a728af0fded622ff55d019b545d03a7532932a60ad52604260cd5360bf60ce53609460cf53603e60d05360f560d153bc596000609e55600060c6556000601f556000609155535660556057536055605853606e60595360e7605a5360d0605b5360eb60c080a03acb03b1fc20507bc66210f7e18ff5af65038fb22c626ae488ad9513d9b6debca05d38459e9d2a221eb345b0c2761b719b313d062ff1ea3d10cf5b8762c44385a6",
            "0x01f8ea8330182402842daf517a830186a094000000000000000000000000000000000000000080b880bdb30d976000604e557145600060a155d67fe7e473caf6e33cba341136268fc1189ba07837ef8a266570289ff53afc43436260c7527f333dfe837f4838f6053e5e46e4151aeec28f356ec39a2db9769f36ec92e3e3f660e7527f0b261608674300d4621eff679096a6ed786591aca69f2b22a3ea6949621daade610107527f3cc080a01f3f906540fb56b0576c51b3ffa86df213fd1f407378c9441cfdd9d5f3c1df3da035691b16c053b68ec74683ae020293cbc6a47ac773dc8defb96cb680c576e5a3",
        ];
        let transactions: Vec<Transaction> = encoded_transactions
            .iter()
            .map(|hex| {
                Transaction::decode_canonical(&hex::decode(hex.trim_start_matches("0x")).unwrap())
                    .unwrap()
            })
            .collect();
        let transactions_root =
            compute_transactions_root(&transactions, &ethrex_crypto::NativeCrypto);
        let expected_root = H256::from_slice(
            &hex::decode("adf0387d2303fe80aeca23bf6828c979b44d8a8fe4a1ba1d3511bc1567ca80de")
                .unwrap(),
        );
        assert_eq!(transactions_root, expected_root);
    }

    #[test]
    fn test_compute_transactions_root_matches_reference_trie_and_scratch_path() {
        let encoded_transactions = [
            "0x01f8d68330182404842daf517a830186a08080b880c1597f3c842558e64df52c3e0f0973067577c030c0c6578dbb2eef63155a21106fd4426057527f296b2ecdfabc81e34ffc82e89dec20f6b7c41fa1969d3c3bc44262c86f08b5b76077527fb7ece918787c50c878052c30a8b1d4abc07331e6d14b8ded52bbc58a6e9992b76097527f0110937c38cc13b914f201fc09dc6f7a80c001a09930cb92b4a27dce971c697a8c47fa34c98d076abc7b36e1239d6abcfc7c8403a041b35118447fe77c38c0b3a92a2dd3ecba4a9e4b35cc6534cd787f56c0cf2e21",
            "0xf86e81fa843127403882f61894db8d964741c53e55df9c2d4e9414c6c96482874e870aa87bee538000808360306ca03aa421df67a101c45ff9cb06ce28f518a5d8d8dbb76a79361280071909650a27a05a447ff053c4ae601cfe81859b58d5603f2d0a73481c50f348089032feb0b073",
            "0x02f8ef83301824048413f157f8842daf517a830186a094000000000000000000000000000000000000000080b8807a0a600060a0553db8600060c855c77fb29ecd7661d8aefe101a0db652a728af0fded622ff55d019b545d03a7532932a60ad52604260cd5360bf60ce53609460cf53603e60d05360f560d153bc596000609e55600060c6556000601f556000609155535660556057536055605853606e60595360e7605a5360d0605b5360eb60c080a03acb03b1fc20507bc66210f7e18ff5af65038fb22c626ae488ad9513d9b6debca05d38459e9d2a221eb345b0c2761b719b313d062ff1ea3d10cf5b8762c44385a6",
            "0x01f8ea8330182402842daf517a830186a094000000000000000000000000000000000000000080b880bdb30d976000604e557145600060a155d67fe7e473caf6e33cba341136268fc1189ba07837ef8a266570289ff53afc43436260c7527f333dfe837f4838f6053e5e46e4151aeec28f356ec39a2db9769f36ec92e3e3f660e7527f0b261608674300d4621eff679096a6ed786591aca69f2b22a3ea6949621daade610107527f3cc080a01f3f906540fb56b0576c51b3ffa86df213fd1f407378c9441cfdd9d5f3c1df3da035691b16c053b68ec74683ae020293cbc6a47ac773dc8defb96cb680c576e5a3",
        ];
        let base_txs: Vec<Transaction> = encoded_transactions
            .iter()
            .map(|hex| {
                Transaction::decode_canonical(&hex::decode(hex.trim_start_matches("0x")).unwrap())
                    .unwrap()
            })
            .collect();
        let crypto = ethrex_crypto::NativeCrypto;

        // Verify `compute_transactions_root` encodes directly from live transaction fields rather
        // than trusting potentially stale `cached_canonical` bytes after field mutation.
        let mut stale_eip1559 = crate::types::EIP1559Transaction {
            chain_id: 1,
            nonce: 7,
            gas_limit: 21_000,
            ..Default::default()
        };
        let _ = Transaction::EIP1559Transaction(stale_eip1559.clone()).encode_canonical_to_vec();
        let _ = stale_eip1559.cached_canonical.set(vec![0xff; 99]);
        stale_eip1559.nonce = 42;
        let fresh_eip1559 = crate::types::EIP1559Transaction {
            chain_id: 1,
            nonce: 42,
            gas_limit: 21_000,
            ..Default::default()
        };
        assert_eq!(
            compute_transactions_root(&[Transaction::EIP1559Transaction(stale_eip1559)], &crypto),
            compute_transactions_root(&[Transaction::EIP1559Transaction(fresh_eip1559)], &crypto),
            "compute_transactions_root must ignore stale cached_canonical bytes"
        );

        // Compare `compute_transactions_root` against `Trie::compute_hash_from_unsorted_iter`
        // across empty, sequential (<16), threshold (16), and large multi-byte-index (130) blocks.
        for count in [0usize, 1, 4, 15, 16, 65, 130] {
            let txs: Vec<Transaction> = (0..count)
                .map(|i| {
                    if i % 5 == 0 {
                        Transaction::EIP1559Transaction(crate::types::EIP1559Transaction {
                            chain_id: 1,
                            nonce: i as u64,
                            gas_limit: 21_000,
                            ..Default::default()
                        })
                    } else {
                        base_txs[i % base_txs.len()].clone()
                    }
                })
                .collect();
            let got = compute_transactions_root(&txs, &crypto);
            let expected = Trie::compute_hash_from_unsorted_iter(
                txs.iter()
                    .enumerate()
                    .map(|(idx, tx)| (idx.encode_to_vec(), tx.encode_canonical_to_vec())),
                &crypto,
            );
            assert_eq!(
                got, expected,
                "transactions_root mismatch for block with {count} transactions"
            );
        }
    }

    #[test]
    // The values for this test were taken from sepolia testnet block number 6029872
    // Where a silent overflow within base fee calculations led to the wrong expected base fee
    fn test_calculate_base_fee_per_gas_big_numbers() {
        let expected_base_fee = Some(1317727380375);
        let block_gas_limit = 30000000;
        let parent_gas_limit = 30000000;
        let parent_gas_used = 1981764;
        let parent_base_fee_per_gas = 1478077008012;
        let calc_base_fee = calculate_base_fee_per_gas(
            block_gas_limit,
            parent_gas_limit,
            parent_gas_used,
            parent_base_fee_per_gas,
            ELASTICITY_MULTIPLIER,
        );
        assert_eq!(calc_base_fee, expected_base_fee)
    }

    #[test]
    fn test_calc_blob_fee_post_osaka_bpo1() {
        let parent = BlockHeader {
            excess_blob_gas: Some(5149252),
            blob_gas_used: Some(1310720),
            base_fee_per_gas: Some(30),
            ..Default::default()
        };
        let schedule = ForkBlobSchedule {
            target: 9,
            max: 14,
            base_fee_update_fraction: 8832827,
        };
        let fork = Fork::Osaka;

        let res = calc_excess_blob_gas(&parent, schedule, fork);
        assert_eq!(res, Some(5617366))
    }

    #[test]
    fn test_calc_blob_fee_post_osaka_bpo3() {
        let parent = BlockHeader {
            excess_blob_gas: Some(19251039),
            blob_gas_used: Some(2490368),
            base_fee_per_gas: Some(50),
            ..Default::default()
        };
        let schedule = ForkBlobSchedule {
            target: 21,
            max: 32,
            base_fee_update_fraction: 20609697,
        };
        let fork = Fork::Osaka;
        let res = calc_excess_blob_gas(&parent, schedule, fork);
        assert_eq!(res, Some(20107103))
    }

    #[test]
    fn test_calc_blob_fee_post_osaka_bpo1_ef() {
        let parent = BlockHeader {
            excess_blob_gas: Some(0x360000),
            blob_gas_used: Some(0),
            base_fee_per_gas: Some(0x11),
            ..Default::default()
        };
        let schedule = ForkBlobSchedule {
            target: 9,
            max: 14,
            base_fee_update_fraction: 0x86c73b,
        };
        let fork = Fork::Osaka;

        let res = calc_excess_blob_gas(&parent, schedule, fork);
        assert_eq!(res, Some(3538944))
    }

    const OSAKA_SCHEDULE: ForkBlobSchedule = ForkBlobSchedule {
        base_fee_update_fraction: 5_007_716,
        max: 9,
        target: 6,
    };

    /// A child of a parent with `number` that is valid but for the fields under test.
    fn child_of(parent: &BlockHeader, number: u64, excess_blob_gas: Option<u64>) -> BlockHeader {
        BlockHeader {
            parent_hash: parent.hash(),
            ommers_hash: *DEFAULT_OMMERS_HASH,
            number,
            timestamp: 1,
            gas_limit: parent.gas_limit,
            base_fee_per_gas: parent.base_fee_per_gas,
            blob_gas_used: Some(0),
            excess_blob_gas,
            ..Default::default()
        }
    }

    /// The parent's blob gas is added, and the target in gas multiplied, in checked 64-bit
    /// arithmetic, as in the spec: a parent past it has no valid child.
    #[test]
    fn excess_blob_gas_past_64_bits_is_none() {
        let excess = |excess_blob_gas, blob_gas_used, schedule| {
            let parent = BlockHeader {
                excess_blob_gas: Some(excess_blob_gas),
                blob_gas_used: Some(blob_gas_used),
                base_fee_per_gas: Some(7),
                ..Default::default()
            };
            calc_excess_blob_gas(&parent, schedule, Fork::Osaka)
        };
        let target = 6 * u64::from(GAS_PER_BLOB);
        assert_eq!(excess(u64::MAX, 0, OSAKA_SCHEDULE), Some(u64::MAX - target));
        // The sum is what overflows, although the excess less the target would fit.
        assert_eq!(excess(u64::MAX, 1, OSAKA_SCHEDULE), None);
        assert_eq!(excess(u64::MAX - 10, 20, OSAKA_SCHEDULE), None);
        // A target of 2^15 blobs is 2^32 gas.
        let high_target = ForkBlobSchedule {
            max: 1 << 15,
            target: 1 << 15,
            ..OSAKA_SCHEDULE
        };
        assert_eq!(excess((1 << 32) - 1, 0, high_target), Some(0));
        assert_eq!(excess((1 << 32) + 5, 0, high_target), Some(5));
        // The reserve price scales the blob gas used by `max - target`.
        let parent = BlockHeader {
            excess_blob_gas: Some(0),
            blob_gas_used: Some(u64::MAX / 2),
            base_fee_per_gas: Some(100),
            ..Default::default()
        };
        assert_eq!(
            calc_excess_blob_gas(&parent, OSAKA_SCHEDULE, Fork::Osaka),
            None
        );
    }

    /// A schedule the formulas are not defined for gives no excess blob gas, on every fork and
    /// also below the target, where the formula does not reach the division.
    #[test]
    fn excess_blob_gas_needs_a_valid_schedule() {
        let schedule = |base_fee_update_fraction, max, target| ForkBlobSchedule {
            base_fee_update_fraction,
            max,
            target,
        };
        for (schedule, valid) in [
            (OSAKA_SCHEDULE, true),
            (schedule(1, 1, 0), true),
            (schedule(1, 6, 6), true),
            (schedule(0, 9, 6), false),
            (schedule(5_007_716, 6, 7), false),
            (schedule(5_007_716, 0, 0), false),
            (ForkBlobSchedule::default(), false),
        ] {
            assert_eq!(schedule.is_valid(), valid, "{schedule:?}");
            for fork in [Fork::Cancun, Fork::Prague, Fork::Osaka, Fork::Amsterdam] {
                for excess_blob_gas in [0, 100_000_000] {
                    let parent = BlockHeader {
                        excess_blob_gas: Some(excess_blob_gas),
                        blob_gas_used: Some(0),
                        base_fee_per_gas: Some(1_000_000_000),
                        ..Default::default()
                    };
                    let excess = calc_excess_blob_gas(&parent, schedule, fork);
                    assert_eq!(excess.is_some(), valid, "{schedule:?} at {fork:?}");
                }
            }
        }
    }

    /// Block validation refuses a child whose excess blob gas the formula does not give, rather
    /// than comparing it with a stand-in value.
    #[test]
    fn no_header_is_valid_on_a_parent_without_a_valid_excess_blob_gas() {
        let mut config = ChainConfig {
            cancun_time: Some(0),
            ..london_from(0)
        };
        let parent = |excess_blob_gas| BlockHeader {
            ommers_hash: *DEFAULT_OMMERS_HASH,
            gas_limit: 30_000_000,
            gas_used: 15_000_000,
            base_fee_per_gas: Some(7),
            blob_gas_used: Some(1),
            excess_blob_gas: Some(excess_blob_gas),
            ..Default::default()
        };
        let is_valid = |parent: &BlockHeader, excess_blob_gas, config: &ChainConfig| {
            let child = child_of(parent, 1, Some(excess_blob_gas));
            match validate_excess_blob_gas(&child, parent, config) {
                Ok(()) => true,
                Err(InvalidBlockHeaderError::ExcessBlobGasIncorrect) => false,
                Err(error) => panic!("{error}"),
            }
        };
        assert!(is_valid(&parent(0), 0, &config));
        for excess_blob_gas in [0, u64::MAX] {
            assert!(!is_valid(&parent(u64::MAX), excess_blob_gas, &config));
        }
        config.blob_schedule.cancun.base_fee_update_fraction = 0;
        for excess_blob_gas in [0, u64::MAX] {
            assert!(!is_valid(&parent(0), excess_blob_gas, &config));
        }
    }

    /// The last block number has no child: its successor does not wrap to 0.
    #[test]
    fn last_block_number_has_no_child() {
        let validate = |parent_number, number| {
            let parent = BlockHeader {
                ommers_hash: *DEFAULT_OMMERS_HASH,
                number: parent_number,
                gas_limit: 30_000_000,
                gas_used: 15_000_000,
                ..Default::default()
            };
            let child = child_of(&parent, number, None);
            // Before London, so that block 0 is not the one that activates it.
            validate_block_header(
                &child,
                &parent,
                &ChainConfig::default(),
                ELASTICITY_MULTIPLIER,
            )
        };
        validate(u64::MAX - 1, u64::MAX).expect("the last block");
        for number in [0, 1, u64::MAX] {
            assert!(matches!(
                validate(u64::MAX, number),
                Err(InvalidBlockHeaderError::BlockNumberNotOneGreater)
            ));
        }
    }

    /// A blob base fee past 256 bits is not a fee of 0, which every transaction can pay.
    #[test]
    fn blob_base_fee_past_256_bits_is_none() {
        let fraction = OSAKA_SCHEDULE.base_fee_update_fraction;
        assert_eq!(
            calculate_base_fee_per_blob_gas(0, fraction),
            Some(U256::one())
        );
        let wide = calculate_base_fee_per_blob_gas(300_000_000, fraction).expect("a fee");
        assert!(wide > U256::from(u64::MAX));
        assert_eq!(calculate_base_fee_per_blob_gas(u64::MAX, fraction), None);
        assert_eq!(calculate_base_fee_per_blob_gas(0, 0), None);

        let header = |excess_blob_gas| BlockHeader {
            excess_blob_gas: Some(excess_blob_gas),
            ..Default::default()
        };
        let cancun = ChainConfig {
            cancun_time: Some(0),
            ..Default::default()
        };
        assert_eq!(blob_base_fee(&header(0), &cancun), Some(U256::one()));
        assert_eq!(blob_base_fee(&header(u64::MAX), &cancun), None);
        let before_cancun = ChainConfig::default();
        assert_eq!(
            blob_base_fee(&header(0), &before_cancun),
            Some(U256::zero())
        );
    }

    #[test]
    fn test_calc_excess_blob_gas_at_amsterdam_inherits_bpo1_target() {
        // Amsterdam carries no blob params of its own, so a chain that scheduled BPO1
        // and never scheduled BPO2 keeps BPO1's target of 10 and max of 15 across the
        // Amsterdam boundary. A parent that spent 12 blobs is above that target, so the
        // EIP-7918 reserve-price branch raises the excess by `used * (max - target) / max`.
        // Resolving the schedule from an unscheduled BPO2 (target 14) instead would put
        // the parent below target and wrongly return 0.
        let parent = BlockHeader {
            excess_blob_gas: Some(0),
            blob_gas_used: Some(12 * GAS_PER_BLOB as u64),
            base_fee_per_gas: Some(INITIAL_BASE_FEE),
            ..Default::default()
        };
        let config = ChainConfig {
            osaka_time: Some(0),
            bpo1_time: Some(0),
            amsterdam_time: Some(100),
            ..Default::default()
        };

        let schedule = config
            .get_fork_blob_schedule(100)
            .expect("Amsterdam must resolve a blob schedule");
        assert_eq!(schedule.target, 10);
        assert_eq!(schedule.max, 15);

        let res = calc_excess_blob_gas(&parent, schedule, config.fork(100));
        assert_eq!(res, Some(4 * GAS_PER_BLOB as u64));
    }

    #[test]
    fn test_fake_exponential_overflow() {
        // With u64 this overflows
        assert!(fake_exponential(57532635.into(), 3145728.into(), 3338477).is_ok());
    }

    #[test]
    fn test_fake_exponential_bounds_overflow() {
        // Making sure the limit we state in the documentation of 400_000_000 works
        let thing = fake_exponential(
            MIN_BASE_FEE_PER_BLOB_GAS.into(),
            400_000_000.into(),
            BLOB_BASE_FEE_UPDATE_FRACTION,
        );
        // With u64 this overflows
        assert!(thing.is_ok());
    }

    #[test]
    fn test_fake_exponential_u128_fast_path_matches_u256_reference() {
        fn ref_u256(
            factor: U256,
            numerator: U256,
            denominator: u64,
        ) -> Result<U256, FakeExponentialError> {
            if denominator == 0 {
                return Err(FakeExponentialError::DenominatorIsZero);
            }
            if numerator.is_zero() {
                return Ok(factor);
            }
            let mut output = U256::zero();
            let d = U256::from(denominator);
            let mut acc = factor
                .checked_mul(d)
                .ok_or(FakeExponentialError::CheckedMul)?;
            let mut d_i = d;
            while !acc.is_zero() {
                output = output
                    .checked_add(acc)
                    .ok_or(FakeExponentialError::CheckedAdd)?;
                acc = acc
                    .checked_mul(numerator)
                    .ok_or(FakeExponentialError::CheckedMul)?
                    / d_i;
                d_i += d;
            }
            output
                .checked_div(d)
                .ok_or(FakeExponentialError::CheckedDiv)
        }

        let cases = [
            (U256::from(1u64), U256::from(0u64), 3_338_477u64),
            (U256::from(1u64), U256::from(131_072u64), 3_338_477u64),
            (U256::from(1u64), U256::from(15_000_000u64), 5_007_716u64),
            (U256::from(1u64), U256::from(100_000_000u64), 11_684_671u64),
            (U256::from(1u64), U256::from(400_000_000u64), 3_338_477u64),
            (
                U256::from(57_532_635u64),
                U256::from(3_145_728u64),
                3_338_477u64,
            ),
            (U256::from(u128::MAX), U256::from(1u64), 3_338_477u64),
            (U256::from(1u64), U256::from(1u64), 0u64),
        ];
        for (factor, numerator, denom) in cases {
            assert_eq!(
                fake_exponential(factor, numerator, denom),
                ref_u256(factor, numerator, denom),
                "mismatch for factor={factor} numerator={numerator} denom={denom}"
            );
        }
    }

    #[test]
    fn burned_fees_header_roundtrip_and_hash() {
        // For a correct round-trip, all preceding optional fields must be Some so the
        // positional/trailing RLP decoder can attribute burned_fees correctly.
        // This mirrors a real LStar-era block header.
        let h = BlockHeader {
            base_fee_per_gas: Some(7),
            withdrawals_root: Some(H256::zero()),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(H256::zero()),
            requests_hash: Some(H256::zero()),
            block_access_list_hash: Some(H256::zero()),
            slot_number: Some(1),
            burned_fees: Some(12345),
            ..Default::default()
        };
        let encoded = h.encode_to_vec();
        let decoded = BlockHeader::decode(&encoded).expect("decode");
        assert_eq!(decoded.burned_fees, Some(12345));
        // None round-trips as None (pre-LStar).
        let h_none = BlockHeader {
            burned_fees: None,
            ..Default::default()
        };
        assert_eq!(
            BlockHeader::decode(&h_none.encode_to_vec())
                .unwrap()
                .burned_fees,
            None
        );
        // burned_fees participates in the block hash: same base state, only burned_fees differs.
        let h_with = BlockHeader {
            base_fee_per_gas: Some(7),
            withdrawals_root: Some(H256::zero()),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(H256::zero()),
            requests_hash: Some(H256::zero()),
            block_access_list_hash: Some(H256::zero()),
            slot_number: Some(1),
            burned_fees: Some(12345),
            ..Default::default()
        };
        let h_without = BlockHeader {
            base_fee_per_gas: Some(7),
            withdrawals_root: Some(H256::zero()),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(H256::zero()),
            requests_hash: Some(H256::zero()),
            block_access_list_hash: Some(H256::zero()),
            slot_number: Some(1),
            burned_fees: None,
            ..Default::default()
        };
        assert_ne!(h_with.hash(), h_without.hash());
    }

    /// Verify that `into_with_burned_fees` clears the OnceCell so the resulting
    /// hash reflects the injected value and not any previously cached hash.
    ///
    /// This is the TDD anchor for the Task-4 verify-flow reorder: after
    /// `execute_blocks` caches the block hash (burned_fees=None), we must be
    /// able to inject the recomputed `burned_fees` and still get the correct hash.
    #[test]
    fn into_with_burned_fees_clears_stale_cache() {
        use crate::NativeCrypto;

        // Build a default header (burned_fees = None).
        let header_none = BlockHeader::default();

        // Force the hash cache to populate with burned_fees=None value.
        let hash_stale = header_none.hash();

        // Build a reference header with burned_fees=Some(42) from scratch (fresh OnceCell).
        let header_some_fresh = BlockHeader {
            burned_fees: Some(42),
            ..BlockHeader::default()
        };
        let hash_expected = header_some_fresh.compute_block_hash(&NativeCrypto);

        // The two hashes must differ — burned_fees is RLP-encoded in the header.
        assert_ne!(
            hash_stale, hash_expected,
            "burned_fees=None and burned_fees=Some(42) must produce different block hashes"
        );

        // Now inject Some(42) via into_with_burned_fees, starting from the stale-cached header.
        let fresh_header = header_none.into_with_burned_fees(Some(42));
        let hash_fresh = fresh_header.hash();

        // Must match the reference hash, NOT the stale one.
        assert_eq!(
            hash_fresh, hash_expected,
            "into_with_burned_fees must yield a hash identical to building a fresh header with the same burned_fees"
        );
        assert_ne!(
            hash_fresh, hash_stale,
            "OnceCell must have been cleared: fresh hash must differ from the stale cached hash"
        );
    }

    /// Verify the Amsterdam (pre-LStar) no-op: injecting None into a header
    /// whose hash was cached with burned_fees=None yields the same hash.
    ///
    /// This is the primary correctness requirement for Task 4: the reordered
    /// verify-flow must not regress the current Amsterdam path.
    #[test]
    fn into_with_burned_fees_none_is_idempotent() {
        let header = BlockHeader::default();
        let hash_before = header.hash(); // populate cache with burned_fees=None

        // Inject None (Amsterdam: burned_fees is None both before and after execution).
        let header_after = header.into_with_burned_fees(None);
        let hash_after = header_after.hash();

        assert_eq!(
            hash_before, hash_after,
            "injecting None must not change the block hash (Amsterdam no-op)"
        );
    }

    #[test]
    fn test_validate_block_body_rejects_missing_withdrawals_field() {
        use crate::constants::EMPTY_WITHDRAWALS_HASH;

        let crypto = NativeCrypto;
        let header = BlockHeader {
            transactions_root: compute_transactions_root(&[], &crypto),
            withdrawals_root: Some(*EMPTY_WITHDRAWALS_HASH),
            ..Default::default()
        };

        // A post-Shanghai body that OMITS the withdrawals field is malformed and
        // must be rejected even when the header commits to the empty-withdrawals
        // root (geth: "missing withdrawals in block body"; reth, nethermind,
        // erigon and besu reject this shape as well).
        let body_missing = BlockBody {
            withdrawals: None,
            ..BlockBody::empty()
        };
        assert!(matches!(
            validate_block_body(&header, &body_missing, &crypto),
            Err(InvalidBlockBodyError::WithdrawalsRootNotMatch)
        ));

        // An explicit empty withdrawals list is valid for the same header.
        assert!(validate_block_body(&header, &BlockBody::empty(), &crypto).is_ok());

        // A withdrawals field without a header root (pre-Shanghai shape) is rejected.
        let pre_shanghai_header = BlockHeader {
            transactions_root: compute_transactions_root(&[], &crypto),
            ..Default::default()
        };
        assert!(matches!(
            validate_block_body(&pre_shanghai_header, &BlockBody::empty(), &crypto),
            Err(InvalidBlockBodyError::WithdrawalsRootNotMatch)
        ));
        // Neither field present is valid.
        let body_no_withdrawals = BlockBody {
            withdrawals: None,
            ..BlockBody::empty()
        };
        assert!(validate_block_body(&pre_shanghai_header, &body_no_withdrawals, &crypto).is_ok());
    }

    /// The header of a block with no transactions, `difficulty`, and the ommers hash of `ommers`.
    fn header_with_ommers(difficulty: u64, ommers: &[BlockHeader]) -> BlockHeader {
        BlockHeader {
            number: 1,
            difficulty: difficulty.into(),
            transactions_root: compute_transactions_root(&[], &NativeCrypto),
            ommers_hash: crate::utils::keccak(ommers.to_vec().encode_to_vec()),
            ..Default::default()
        }
    }

    fn body_with_ommers(ommers: &[BlockHeader]) -> BlockBody {
        BlockBody {
            ommers: ommers.to_vec(),
            ..Default::default()
        }
    }

    /// The body of a block from before the Merge has exactly the ommers that its header commits
    /// to: not fewer, others, more, or the same in another order.
    #[test]
    fn historical_block_body_has_the_ommers_of_its_header() {
        let ommer = |number: u64| BlockHeader {
            number,
            difficulty: 131_072.into(),
            nonce: number,
            extra_data: Bytes::from_static(b"ommer"),
            ..Default::default()
        };
        let ommers = [ommer(5), ommer(6)];
        let header = header_with_ommers(131_072, &ommers);
        let validate = |ommers: &[BlockHeader]| {
            validate_historical_block_body(&header, &body_with_ommers(ommers), &NativeCrypto)
        };
        assert!(validate(&ommers).is_ok());
        for others in [
            &[][..],
            &ommers[..1],
            &[ommer(6), ommer(5)],
            &[ommer(5), ommer(7)],
            &[ommer(5), ommer(6), ommer(7)],
        ] {
            assert!(matches!(
                validate(others),
                Err(InvalidBlockBodyError::OmmersHashNotMatch)
            ));
        }
        // A block to execute has them only from before the Merge, whatever its header commits to.
        assert!(validate_block_body(&header, &body_with_ommers(&ommers), &NativeCrypto).is_ok());
        let since_the_merge = header_with_ommers(0, &ommers);
        assert!(matches!(
            validate_block_body(&since_the_merge, &body_with_ommers(&ommers), &NativeCrypto),
            Err(InvalidBlockBodyError::OmmersIsNotEmpty)
        ));
    }

    /// A header that commits to no ommers, as every one since the Merge does, takes no others,
    /// and the transactions and the withdrawals are checked as for any block.
    #[test]
    fn historical_block_body_without_ommers_is_checked_like_any_other() {
        let header = header_with_ommers(0, &[]);
        assert_eq!(header.ommers_hash, *DEFAULT_OMMERS_HASH);
        let validate = |header: &BlockHeader, body: &BlockBody| {
            validate_historical_block_body(header, body, &NativeCrypto)
        };
        assert!(validate(&header, &body_with_ommers(&[])).is_ok());
        assert!(matches!(
            validate(&header, &body_with_ommers(&[BlockHeader::default()])),
            Err(InvalidBlockBodyError::OmmersHashNotMatch)
        ));

        // A withdrawals list that the header has no root for.
        assert!(matches!(
            validate(&header, &BlockBody::empty()),
            Err(InvalidBlockBodyError::WithdrawalsRootNotMatch)
        ));
        let other_transactions = BlockHeader {
            transactions_root: H256::repeat_byte(1),
            ..header
        };
        assert!(matches!(
            validate(&other_transactions, &body_with_ommers(&[])),
            Err(InvalidBlockBodyError::TransactionsRootNotMatch)
        ));
    }

    #[test]
    fn test_normalize_legacy_withdrawals() {
        use crate::constants::EMPTY_WITHDRAWALS_HASH;

        let crypto = NativeCrypto;

        // Legacy shape from trusted history: omitted field + empty-withdrawals
        // header root normalizes to the canonical Some(vec![]), and the
        // normalized body passes validation.
        let header = BlockHeader {
            transactions_root: compute_transactions_root(&[], &crypto),
            withdrawals_root: Some(*EMPTY_WITHDRAWALS_HASH),
            ..Default::default()
        };
        let mut body = BlockBody {
            withdrawals: None,
            ..BlockBody::empty()
        };
        normalize_legacy_withdrawals(&header, &mut body);
        assert_eq!(body.withdrawals, Some(Vec::new()));
        assert!(validate_block_body(&header, &body, &crypto).is_ok());

        // An omitted field under a NON-empty withdrawals root is not the legacy
        // shape: the body stays untouched and validation still rejects it.
        let bad_header = BlockHeader {
            transactions_root: compute_transactions_root(&[], &crypto),
            withdrawals_root: Some(H256::repeat_byte(0xAB)),
            ..Default::default()
        };
        let mut bad_body = BlockBody {
            withdrawals: None,
            ..BlockBody::empty()
        };
        normalize_legacy_withdrawals(&bad_header, &mut bad_body);
        assert_eq!(bad_body.withdrawals, None);
        assert!(validate_block_body(&bad_header, &bad_body, &crypto).is_err());

        // Pre-Shanghai shape (no header root, no field) stays untouched.
        let pre_shanghai_header = BlockHeader {
            transactions_root: compute_transactions_root(&[], &crypto),
            ..Default::default()
        };
        let mut pre_shanghai_body = BlockBody {
            withdrawals: None,
            ..BlockBody::empty()
        };
        normalize_legacy_withdrawals(&pre_shanghai_header, &mut pre_shanghai_body);
        assert_eq!(pre_shanghai_body.withdrawals, None);

        // An already-canonical body is left as-is.
        let mut canonical = BlockBody::empty();
        let before = canonical.withdrawals.clone();
        normalize_legacy_withdrawals(&header, &mut canonical);
        assert_eq!(canonical.withdrawals, before);
    }

    #[test]
    fn receipts_trie_builder_matches_compute_receipts_root_and_logs_bloom() {
        use crate::types::{FrameReceipt, Log, TxType, bloom_from_logs};
        let crypto = ethrex_crypto::NativeCrypto;

        // Empty receipts
        let empty_builder = ReceiptsTrieBuilder::new();
        assert_eq!(
            empty_builder.finish(&crypto),
            compute_receipts_root_and_logs_bloom(&[], &crypto)
        );

        // 75 mixed receipts spanning >2 periodic hash checkpoints (32, 64) and multiple tx types.
        let mut receipts = Vec::with_capacity(75);
        for i in 0..75usize {
            let tx_type = match i % 5 {
                0 => TxType::Legacy,
                1 => TxType::EIP1559,
                2 => TxType::EIP4844,
                3 => TxType::EIP7702,
                _ => TxType::Frame,
            };
            let logs = if i % 3 == 0 {
                Vec::new()
            } else {
                vec![
                    Log {
                        address: Address::from_low_u64_be(i as u64 + 1),
                        topics: vec![H256::from_low_u64_be(i as u64 * 17 + 3)],
                        data: Bytes::from(vec![(i & 0xff) as u8; (i % 64) + 1]),
                    },
                    Log {
                        address: Address::from_low_u64_be(i as u64 + 1000),
                        topics: vec![
                            H256::from_low_u64_be(i as u64 + 9),
                            H256::from_low_u64_be(i as u64 + 99),
                        ],
                        data: Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]),
                    },
                ]
            };
            let mut receipt = Receipt::new(tx_type, i % 7 != 0, (i as u64 + 1) * 21_000, logs);
            if tx_type == TxType::Frame {
                receipt.payer = Some(Address::from_low_u64_be(0xface));
                receipt.frame_receipts = Some(vec![FrameReceipt {
                    status: 1,
                    gas_used: 21_000,
                    logs: receipt.logs.clone(),
                }]);
            }
            receipts.push(receipt);
        }

        let expected = compute_receipts_root_and_logs_bloom(&receipts, &crypto);
        let mut builder = ReceiptsTrieBuilder::new();
        for (idx, receipt) in receipts.iter().enumerate() {
            let precomputed = (idx % 2 == 0).then(|| bloom_from_logs(&receipt.logs, &crypto));
            builder.push(idx, receipt, precomputed, &crypto);
        }
        assert_eq!(builder.finish(&crypto), expected);
    }

    #[test]
    fn receipts_trie_builder_with_len_and_parallel_push_batch_match_canonical() {
        use crate::types::{Log, TxType, bloom_from_logs};
        let crypto = ethrex_crypto::NativeCrypto;

        // Empty with_len(0)
        assert_eq!(
            ReceiptsTrieBuilder::with_len(0).finish(&crypto),
            compute_receipts_root_and_logs_bloom(&[], &crypto)
        );

        // Mix of light receipts + 4 heavy 120-log tail receipts (total >= 256 logs so
        // `push_batch` exercises its parallel Rayon path and `compute_receipts_root*` exercises
        // `.with_max_len(1)`).
        let emitter = Address::from_low_u64_be(0x7777);
        let sig = H256::from_low_u64_be(0xdeadbeef);
        let mut receipts = Vec::with_capacity(40);
        for i in 0..40usize {
            let log_count = if i >= 36 { 120 } else { i % 3 };
            let logs: Vec<Log> = (0..log_count)
                .map(|j| Log {
                    address: emitter,
                    topics: vec![sig, H256::from_low_u64_be((i * 1000 + j) as u64)],
                    data: Bytes::from(vec![(j & 0xff) as u8; 32]),
                })
                .collect();
            let tx_type = if i % 4 == 0 {
                TxType::Legacy
            } else {
                TxType::EIP1559
            };
            receipts.push(Receipt::new(tx_type, true, (i as u64 + 1) * 50_000, logs));
        }

        let expected = compute_receipts_root_and_logs_bloom(&receipts, &crypto);
        assert_eq!(compute_receipts_root(&receipts, &crypto), expected.0);

        // 1. Streaming `with_len` with mixed `push` and `push_batch` (both small and heavy >=256 log batches)
        let mut builder = ReceiptsTrieBuilder::with_len(receipts.len());
        // Single push for tx 0
        builder.push(0, &receipts[0], None, &crypto);
        // Small batch (<256 logs) for txs 1..32
        let small_batch: Vec<_> = (1..32)
            .map(|i| {
                let pre = (i % 3 == 0).then(|| bloom_from_logs(&receipts[i].logs, &crypto));
                (i, receipts[i].clone(), pre)
            })
            .collect();
        builder.push_batch(&small_batch, &crypto);
        // Heavy batch (>=256 logs, 480+ logs) for txs 32..40 with mixed Some/None blooms
        let heavy_batch: Vec<_> = (32..40)
            .map(|i| {
                let pre = (i % 2 == 0).then(|| bloom_from_logs(&receipts[i].logs, &crypto));
                (i, receipts[i].clone(), pre)
            })
            .collect();
        builder.push_batch(&heavy_batch, &crypto);
        assert_eq!(builder.finish(&crypto), expected);

        // 2. Dynamic `ReceiptsTrieBuilder::new()` matches identical output with `push_batch`
        let mut dynamic_builder = ReceiptsTrieBuilder::new();
        let all_batch: Vec<_> = receipts
            .iter()
            .enumerate()
            .map(|(i, r)| (i, r.clone(), None))
            .collect();
        dynamic_builder.push_batch(&all_batch, &crypto);
        assert_eq!(dynamic_builder.finish(&crypto), expected);
    }

    #[test]
    fn receipts_trie_builder_with_len_rejects_invalid_indices() {
        use crate::types::{Log, TxType};
        let crypto = ethrex_crypto::NativeCrypto;
        let r_light = Receipt::new(TxType::EIP1559, true, 21_000, Vec::new());
        let heavy_logs: Vec<Log> = (0..150u64)
            .map(|i| Log {
                address: Address::from_low_u64_be(0x10 + i),
                topics: vec![H256::from_low_u64_be(0x20 + i)],
                data: Bytes::from_static(b"abcd"),
            })
            .collect();
        let r_heavy = Receipt::new(TxType::EIP1559, true, 500_000, heavy_logs);

        // Out-of-bounds single push panics
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut b = ReceiptsTrieBuilder::with_len(2);
            b.push(2, &r_light, None, &crypto);
        }));
        assert!(res.is_err());

        // Duplicate single push panics
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut b = ReceiptsTrieBuilder::with_len(2);
            b.push(0, &r_light, None, &crypto);
            b.push(0, &r_light, None, &crypto);
        }));
        assert!(res.is_err());

        // Verify pre-mutation panic atomicity on BOTH sides of the 256-log threshold (sequential
        // small batch AND parallel heavy >=256-log batch, plus large >8-element bitset path):
        // retaining `b` outside `catch_unwind`, retrying with valid entries, and asserting the
        // exact final root and bloom proves zero partial mutation occurred on panic.
        for (receipt_sample, label) in [
            (&r_light, "sequential <256 logs"),
            (&r_heavy, "parallel >=256 logs"),
        ] {
            let valid: Vec<Receipt> = (0..12)
                .map(|i| {
                    let mut r = receipt_sample.clone();
                    r.cumulative_gas_used = (i as u64 + 1) * 21_000;
                    r
                })
                .collect();
            let expected = compute_receipts_root_and_logs_bloom(&valid, &crypto);

            let mut b = ReceiptsTrieBuilder::with_len(valid.len());
            // Build a 12-item (>8 bitset path) batch whose LAST entry duplicates index 1.
            let mut bad_batch: Vec<_> = (0..11).map(|i| (i, valid[i].clone(), None)).collect();
            bad_batch.push((1, valid[11].clone(), None));
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                b.push_batch(&bad_batch, &crypto);
            }));
            assert!(
                res.is_err(),
                "{label}: expected intra-batch duplicate panic"
            );

            // Also reject an out-of-bounds entry late in a small (<=8) batch without mutating.
            let oob_batch = vec![
                (0, valid[0].clone(), None),
                (valid.len(), valid[1].clone(), None),
            ];
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                b.push_batch(&oob_batch, &crypto);
            }));
            assert!(res.is_err(), "{label}: expected OOB batch panic");

            // If zero partial mutations occurred, pushing all valid entries now succeeds and
            // produces the exact canonical root and bloom!
            let good_batch: Vec<_> = valid
                .iter()
                .enumerate()
                .map(|(i, r)| (i, r.clone(), None))
                .collect();
            b.push_batch(&good_batch, &crypto);
            assert_eq!(
                b.finish(&crypto),
                expected,
                "{label}: builder corrupted after panic"
            );
        }

        // Incomplete finish panics
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut b = ReceiptsTrieBuilder::with_len(2);
            b.push(0, &r_light, None, &crypto);
            let _ = b.finish(&crypto);
        }));
        assert!(res.is_err());
    }

    #[test]
    fn ordered_trie_transactions_root_matches_reference_mpt_at_exact_boundaries() {
        let crypto = NativeCrypto;
        let build_txs = |count: usize| -> Vec<Transaction> {
            (0..count)
                .map(|i| {
                    let payload_len = match i % 6 {
                        0 => 0,
                        1 => 1,
                        2 => 31,
                        3 => 64,
                        4 => 257,
                        _ => 600, // exceeds 512-byte rlp_buf / leaf_buf scratch capacity
                    };
                    let data = Bytes::from(
                        (0usize..payload_len)
                            .map(|j| ((i.wrapping_mul(31) ^ j.wrapping_mul(17)) & 0xFF) as u8)
                            .collect::<Vec<u8>>(),
                    );
                    match i % 3 {
                        0 => Transaction::LegacyTransaction(crate::types::LegacyTransaction {
                            nonce: i as u64,
                            gas_price: U256::from(1_000_000_000u64 + i as u64),
                            gas: 21_000 + (i as u64) * 100,
                            to: crate::types::TxKind::Call(Address::from_low_u64_be(
                                (i as u64) + 1,
                            )),
                            value: U256::from(i as u64),
                            data,
                            ..Default::default()
                        }),
                        1 => Transaction::EIP2930Transaction(crate::types::EIP2930Transaction {
                            chain_id: 1,
                            nonce: i as u64,
                            gas_price: U256::from(2_000_000_000u64 + i as u64),
                            gas_limit: 50_000,
                            to: crate::types::TxKind::Call(Address::from_low_u64_be(
                                (i as u64) + 0x100,
                            )),
                            value: U256::from((i as u64) * 7),
                            data,
                            ..Default::default()
                        }),
                        _ => Transaction::EIP1559Transaction(crate::types::EIP1559Transaction {
                            chain_id: 1,
                            nonce: i as u64,
                            max_priority_fee_per_gas: U256::from(1_000u64),
                            max_fee_per_gas: U256::from(3_000_000_000 + i as u64),
                            gas_limit: 100_000,
                            to: crate::types::TxKind::Call(Address::from_low_u64_be(
                                (i as u64) + 0x200,
                            )),
                            value: U256::from((i as u64) * 13),
                            data,
                            ..Default::default()
                        }),
                    }
                })
                .collect()
        };

        // Exact RLP index length boundaries: 0, 1, 2, parallel cutoff (15/16/17),
        // 1-byte->2-byte RLP key transition (127/128/129), 2-byte->3-byte (255/256/257), and 500.
        // Under Miri keep the upper bound compact (up to 129) so the test stays fast while still
        // covering sequential, parallel Rayon (>=16), and 127/128/129 multi-byte RLP index edges.
        let counts: &[usize] = if cfg!(miri) {
            &[0, 1, 2, 15, 16, 17, 127, 128, 129]
        } else {
            &[0, 1, 2, 15, 16, 17, 127, 128, 129, 255, 256, 257, 500]
        };
        for &count in counts {
            let txs = build_txs(count);
            let got = compute_transactions_root(&txs, &crypto);
            let expected = Trie::compute_hash_from_unsorted_iter(
                txs.iter()
                    .enumerate()
                    .map(|(idx, tx)| (idx.encode_to_vec(), tx.encode_canonical_to_vec())),
                &crypto,
            );
            assert_eq!(
                got, expected,
                "OrderedTrie compute_transactions_root diverged from reference MPT at count={count}"
            );
        }
    }

    #[test]
    fn test_eip7918_excess_blob_gas_high_fee_never_flips_or_panics() {
        let schedule = ForkBlobSchedule {
            base_fee_update_fraction: 5_007_716,
            target: 6,
            max: 9,
        };
        let g = u64::from(GAS_PER_BLOB);
        let target_gas = u64::from(schedule.target) * g;
        // Use non-max blob count (7 blobs != max=9) so normal branch (E + 7G - 6G = E + G)
        // and reserve branch (E + floor(7G * 3 / 9) = E + floor(7G / 3)) are STRICTLY DISTINCT!
        let used_7 = 7 * g;
        let normal_delta = used_7 - target_gas; // +1 * G = 131_072
        let reserve_delta = (used_7 * 3) / 9; // 305_834 != 131_072
        assert_ne!(normal_delta, reserve_delta);

        // 1. Exact EIP-7918 crossover at excess = 0 (blob_fee = 1 -> GAS_PER_BLOB * 1 = 131_072 = 8192 * 16):
        //    base_fee == 16 -> normal branch; base_fee == 17 -> reserve branch!
        let parent_bf16 = BlockHeader {
            excess_blob_gas: Some(0),
            blob_gas_used: Some(used_7),
            base_fee_per_gas: Some(16),
            ..Default::default()
        };
        let parent_bf17 = BlockHeader {
            excess_blob_gas: Some(0),
            blob_gas_used: Some(used_7),
            base_fee_per_gas: Some(17),
            ..Default::default()
        };
        assert_eq!(
            calc_excess_blob_gas(&parent_bf16, schedule, Fork::Osaka),
            Some(normal_delta)
        );
        assert_eq!(
            calc_excess_blob_gas(&parent_bf17, schedule, Fork::Osaka),
            Some(reserve_delta)
        );

        // 2. Genuine `GAS_PER_BLOB.checked_mul(blob_base_fee) == None` branch on the REAL Osaka
        //    schedule (`excess = 850_000_000`): `fake_exponential` SUCCEEDS (`Ok(fee)`) in `U256`
        //    with `fee > U256::MAX / GAS_PER_BLOB`, so `GAS_PER_BLOB * fee` overflows `U256`!
        let exp_osaka_high = fake_exponential(
            U256::from(MIN_BASE_FEE_PER_BLOB_GAS),
            U256::from(850_000_000u64),
            schedule.base_fee_update_fraction,
        )
        .expect("fake_exponential(1, 850_000_000, 5_007_716) must succeed in U256");
        assert!(
            U256::from(GAS_PER_BLOB)
                .checked_mul(exp_osaka_high)
                .is_none(),
            "prerequisite: GAS_PER_BLOB * exp_osaka_high must overflow U256"
        );
        let parent_mul_ovf = BlockHeader {
            excess_blob_gas: Some(850_000_000),
            blob_gas_used: Some(used_7),
            base_fee_per_gas: Some(u64::MAX),
            ..Default::default()
        };
        assert_eq!(
            calc_excess_blob_gas(&parent_mul_ovf, schedule, Fork::Osaka),
            Some(850_000_000 + normal_delta)
        );

        // 3. Genuine `fake_exponential` U256 overflow (`Err`) on Osaka schedule:
        //    previously `.unwrap_or_default()` returned 0 and inverted EIP-7918 into reserve branch!
        assert!(
            fake_exponential(
                U256::from(MIN_BASE_FEE_PER_BLOB_GAS),
                U256::from(1_000_000_000u64),
                schedule.base_fee_update_fraction,
            )
            .is_err()
        );
        let parent_huge = BlockHeader {
            excess_blob_gas: Some(1_000_000_000),
            blob_gas_used: Some(used_7),
            base_fee_per_gas: Some(1_000_000_000),
            ..Default::default()
        };
        assert_eq!(
            calc_excess_blob_gas(&parent_huge, schedule, Fork::Osaka),
            Some(1_000_000_000 + normal_delta)
        );

        // 4. Intermediate `u64` overflow in `parent_excess + parent_blob_gas_used` MUST return None
        //    even though subtracting `target_gas` (786_432) from `(u64::MAX - 10) + 20` would fit
        //    back in `u64` in infinite precision (matching Osaka EELS `U64` & guest-v2!).
        let parent_interm_ovf = BlockHeader {
            excess_blob_gas: Some(u64::MAX - 10),
            blob_gas_used: Some(20),
            base_fee_per_gas: Some(1),
            ..Default::default()
        };
        assert_eq!(
            calc_excess_blob_gas(&parent_interm_ovf, schedule, Fork::Osaka),
            None
        );

        // 5. Intermediate `u64` overflow in `parent_blob_gas_used * (max - target)` on reserve branch
        //    MUST return None (matching EELS & guest-v2!).
        let parent_mul_delta_ovf = BlockHeader {
            excess_blob_gas: Some(0),
            blob_gas_used: Some(u64::MAX / 2),
            base_fee_per_gas: Some(100),
            ..Default::default()
        };
        assert_eq!(
            calc_excess_blob_gas(&parent_mul_delta_ovf, schedule, Fork::Osaka),
            None
        );
    }

    #[test]
    fn test_check_gas_limit_and_base_fee_boundaries_never_overflow_or_panic() {
        // At `MAX_GAS_LIMIT` (2^63 - 1), the highest gas limit a block can have, the parent's
        // gas limit plus its delta is past it.
        let max = MAX_GAS_LIMIT;
        assert!(check_gas_limit(max, max - 10));
        assert_eq!(
            calculate_base_fee_per_gas(max, max - 10, (max - 10) / 2, 100, 2),
            Some(100)
        );
        // Near u64::MAX, where that sum is past 64 bits, there is no valid child.
        assert!(!check_gas_limit(u64::MAX, u64::MAX - 10));
        assert_eq!(
            calculate_base_fee_per_gas(u64::MAX, u64::MAX - 10, (u64::MAX - 10) / 2, 100, 2),
            None
        );
        // Hostile zero elasticity must return None.
        assert_eq!(
            calculate_base_fee_per_gas(30_000_000, 30_000_000, 0, 100, 0),
            None
        );
        // Valid parent/child gas_limit pair (`check_gas_limit(5000, 5000) == true`) with
        // `elasticity_multiplier > parent_gas_limit` genuinely exercises `parent_gas_target == 0` guard!
        assert!(check_gas_limit(5_000, 5_000));
        assert_eq!(
            calculate_base_fee_per_gas(5_000, 5_000, 0, 100, 5_001),
            None
        );
    }

    #[test]
    fn fake_exponential_high_excess_matches_eels_and_guest_v2() {
        // Amsterdam update fraction (`11_684_671`) reference vectors from EELS / guest-program-v2
        // that previously failed prematurely on `U256` intermediate overflow even though the true
        // EIP-4844 blob base fee fits in `U256`!
        const AMS_FRAC: u64 = 11_684_671;
        assert_eq!(
            fake_exponential(U256::one(), U256::from(2_000_000_000u64), AMS_FRAC),
            Ok(U256::from_str_radix(
                "7a9f19b74dbc094c6231e23741ccee6aef097c08e70dba49dded7f703d1dc9",
                16
            )
            .expect("hex"))
        );
        assert_eq!(
            fake_exponential(U256::one(), U256::from(2_040_997_583u64), AMS_FRAC),
            Ok(U256::from_str_radix(
                "ffffff7684092a7f6bcd745ba5121492190a763bdb8f404769d70926ee50327",
                16
            )
            .expect("hex"))
        );
        assert_eq!(
            fake_exponential(U256::one(), U256::from(2_040_997_584u64), AMS_FRAC),
            Ok(U256::from_str_radix(
                "1000000e618c1d68663bd3d04834805a0bac366b2cace7628dbd3fc583e60f15",
                16
            )
            .expect("hex"))
        );
        // True result exceeds `U256::MAX` -> cleanly returns Err without hanging.
        assert!(fake_exponential(U256::one(), U256::from(3_000_000_000u64), AMS_FRAC).is_err());
    }
}
