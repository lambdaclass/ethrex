use super::{
    BASE_FEE_MAX_CHANGE_DENOMINATOR, ChainConfig, Fork, ForkBlobSchedule,
    GAS_LIMIT_ADJUSTMENT_FACTOR, GAS_LIMIT_MINIMUM, INITIAL_BASE_FEE,
};
use crate::{
    Address, H256, U256, U512,
    constants::{
        BLOB_BASE_COST, DEFAULT_OMMERS_HASH, EMPTY_WITHDRAWALS_HASH, GAS_PER_BLOB,
        MIN_BASE_FEE_PER_BLOB_GAS,
    },
    types::{FRAME_TX_TRIE_VALUE_LENGTH, FrameHashError, Receipt, Transaction, TxType},
};
use bytes::Bytes;
use ethereum_types::Bloom;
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
    // TODO: ommers list is always empty, so we can remove it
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
        // Computing them in parallel greatly reduces execution time.
        // Without rayon, use sequential iteration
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

/// The EIP-2718 transactions root: each transaction's trie value (see
/// [`Transaction::encode_trie_value_into`]) keyed by its RLP-encoded index. Fails for a
/// list holding a frame transaction without EIP-8141 hashes, which has no trie
/// value: such a list has no transactions root.
pub fn compute_transactions_root(
    transactions: &[Transaction],
    crypto: &dyn Crypto,
) -> Result<H256, FrameHashError> {
    if transactions.is_empty() {
        return Ok(*crate::constants::EMPTY_TRIE_HASH);
    }
    const LEAF_CHUNK: usize = 16;
    let trie = ethrex_trie::OrderedTrie::new(transactions.len());
    #[cfg(feature = "rayon")]
    if transactions.len() >= 16 {
        let mut leaf_hashes = vec![ethrex_trie::NodeHash::default(); transactions.len()];
        transactions
            .par_chunks(LEAF_CHUNK)
            .zip(leaf_hashes.par_chunks_mut(LEAF_CHUNK))
            .enumerate()
            .try_for_each_init(
                || (Vec::with_capacity(512), Vec::with_capacity(8192)),
                |(value_buf, leaf_buf), (chunk_idx, (tx_chunk, hash_chunk))| {
                    let base = chunk_idx * LEAF_CHUNK;
                    let mut ranges = [(0usize, 0usize); LEAF_CHUNK];
                    leaf_buf.clear();
                    for (j, tx) in tx_chunk.iter().enumerate() {
                        value_buf.clear();
                        tx.encode_trie_value_into(value_buf)?;
                        let start = leaf_buf.len();
                        trie.append_leaf_into(base + j, value_buf.as_slice(), leaf_buf);
                        ranges[j] = (start, leaf_buf.len());
                    }
                    ethrex_trie::OrderedTrie::hash_encoded_leaves(
                        leaf_buf,
                        &ranges[..tx_chunk.len()],
                        hash_chunk,
                        crypto,
                    );
                    Ok::<(), FrameHashError>(())
                },
            )?;
        return Ok(trie.root(&leaf_hashes, crypto));
    }
    let mut value_buf = Vec::with_capacity(512);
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
            value_buf.clear();
            tx.encode_trie_value_into(&mut value_buf)?;
            let start = leaf_buf.len();
            trie.append_leaf_into(base + j, value_buf.as_slice(), &mut leaf_buf);
            ranges[j] = (start, leaf_buf.len());
        }
        ethrex_trie::OrderedTrie::hash_encoded_leaves(
            &leaf_buf,
            &ranges[..tx_chunk.len()],
            hash_chunk,
            crypto,
        );
    }
    Ok(trie.root(&leaf_hashes, crypto))
}

/// The transactions root of a list of transactions given in their EIP-2718 encoding, the RLP
/// list of a legacy transaction or `type || payload`. Equals [`compute_transactions_root`]
/// for transactions that decode, and is defined for ones that do not, which a header can
/// commit to as well: the trie holds one of those as it is encoded.
///
/// `None` if one that does not decode has the form of the trie value of an EIP-8141 frame
/// transaction, `FRAME_TX_TYPE || tx_ssz_root` (see [`Transaction::encode_trie_value_into`]).
/// The root would be the same with the frame transaction in its place, so a header with it
/// may be that of a valid block.
pub fn compute_encoded_transactions_root(
    transactions: &[&[u8]],
    crypto: &dyn Crypto,
) -> Option<H256> {
    if transactions.is_empty() {
        return Some(*crate::constants::EMPTY_TRIE_HASH);
    }
    let trie = ethrex_trie::OrderedTrie::new(transactions.len());
    let mut value_buf = Vec::with_capacity(FRAME_TX_TRIE_VALUE_LENGTH);
    let mut leaf_buf = Vec::with_capacity(512);
    let mut leaf_hashes = Vec::with_capacity(transactions.len());
    for (idx, encoded) in transactions.iter().enumerate() {
        // Of every other type the trie holds the encoding, whether it decodes or not.
        let is_frame = encoded.first() == Some(&(TxType::Frame as u8));
        let value = match is_frame.then(|| Transaction::decode_canonical(encoded)) {
            Some(Ok(tx)) => {
                value_buf.clear();
                tx.encode_trie_value_into(&mut value_buf).ok()?;
                value_buf.as_slice()
            }
            Some(Err(_)) if encoded.len() == FRAME_TX_TRIE_VALUE_LENGTH => return None,
            _ => encoded,
        };
        leaf_hashes.push(trie.leaf_hash_into(idx, value, &mut leaf_buf, crypto));
    }
    Some(trie.root(&leaf_hashes, crypto))
}

/// The leaf hash of the receipt at `idx`, its trie value (see
/// [`Receipt::encode_trie_value_into`]) encoded into `value_buf`, with its bloom.
fn receipt_leaf(
    trie: &ethrex_trie::OrderedTrie,
    idx: usize,
    receipt: &Receipt,
    precomputed_bloom: Option<Bloom>,
    value_buf: &mut Vec<u8>,
    leaf_buf: &mut Vec<u8>,
    crypto: &dyn Crypto,
) -> Result<(ethrex_trie::NodeHash, Bloom), FrameHashError> {
    let bloom =
        precomputed_bloom.unwrap_or_else(|| crate::types::bloom_from_logs(&receipt.logs, crypto));
    value_buf.clear();
    receipt.encode_trie_value_into(bloom, value_buf)?;
    Ok((trie.leaf_hash_into(idx, value_buf, leaf_buf, crypto), bloom))
}

/// The receipts root: each receipt's trie value (see
/// [`Receipt::encode_trie_value_into`]) keyed by its RLP-encoded index. Fails for a
/// list holding a frame transaction's receipt without an SSZ root.
pub fn compute_receipts_root(
    receipts: &[Receipt],
    crypto: &dyn Crypto,
) -> Result<H256, FrameHashError> {
    compute_receipts_root_and_logs_bloom(receipts, crypto).map(|(root, _)| root)
}

/// Computes the receipts root and the aggregate header `logs_bloom` in a single pass,
/// hashing each receipt's bloom only once (it feeds both the receipts trie and the
/// OR-ed header bloom). Validation paths need both, so this avoids the duplicate
/// `bloom_from_logs` keccak work — relevant in the zkVM guest where it is cycle-counted.
/// Fails, like [`compute_receipts_root`], for a list holding a frame transaction's
/// receipt without an SSZ root.
pub fn compute_receipts_root_and_logs_bloom(
    receipts: &[Receipt],
    crypto: &dyn Crypto,
) -> Result<(H256, Bloom), FrameHashError> {
    if receipts.is_empty() {
        return Ok((*crate::constants::EMPTY_TRIE_HASH, Bloom::zero()));
    }
    let trie = ethrex_trie::OrderedTrie::new(receipts.len());
    #[cfg(feature = "rayon")]
    {
        let total_logs: usize = receipts.iter().map(|r| r.logs.len()).sum();
        if receipts.len() >= 16 || total_logs >= 256 {
            let par = receipts.par_iter().enumerate();
            let leaf = |(value_buf, leaf_buf): &mut (Vec<u8>, Vec<u8>),
                        (idx, receipt): (usize, &Receipt)| {
                receipt_leaf(&trie, idx, receipt, None, value_buf, leaf_buf, crypto)
            };
            let buffers = || (Vec::with_capacity(512), Vec::with_capacity(512));
            let items: Vec<(ethrex_trie::NodeHash, Bloom)> = if total_logs >= 256 {
                par.with_max_len(1)
                    .map_init(buffers, leaf)
                    .collect::<Result<_, _>>()?
            } else {
                par.map_init(buffers, leaf).collect::<Result<_, _>>()?
            };
            let mut logs_bloom = Bloom::zero();
            let mut leaf_hashes = Vec::with_capacity(items.len());
            for (leaf_hash, bloom) in items {
                logs_bloom |= bloom;
                leaf_hashes.push(leaf_hash);
            }
            return Ok((trie.root(&leaf_hashes, crypto), logs_bloom));
        }
    }
    let mut logs_bloom = Bloom::zero();
    let mut value_buf = Vec::with_capacity(512);
    let mut leaf_buf = Vec::with_capacity(512);
    let mut leaf_hashes = Vec::with_capacity(receipts.len());
    for (idx, receipt) in receipts.iter().enumerate() {
        let (leaf_hash, bloom) = receipt_leaf(
            &trie,
            idx,
            receipt,
            None,
            &mut value_buf,
            &mut leaf_buf,
            crypto,
        )?;
        logs_bloom |= bloom;
        leaf_hashes.push(leaf_hash);
    }
    Ok((trie.root(&leaf_hashes, crypto), logs_bloom))
}

/// Inserts the trie `value` of the receipt at `idx` into the dynamic receipts trie,
/// hashing its pending nodes every 32 insertions.
fn insert_dynamic_receipt(
    trie: &mut Trie,
    unhashed_count: &mut usize,
    idx: usize,
    value: Vec<u8>,
    crypto: &dyn Crypto,
) {
    let _ = trie.insert(idx.encode_to_vec(), value);
    *unhashed_count += 1;
    if *unhashed_count >= 32 {
        let _ = trie.hash_no_commit_sequential(crypto);
        *unhashed_count = 0;
    }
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
    /// Fails, inserting nothing, for a frame transaction's receipt without an SSZ root (see
    /// [`Receipt::encode_trie_value_into`]): the receipts have no root.
    pub fn push(
        &mut self,
        idx: usize,
        receipt: &Receipt,
        precomputed_bloom: Option<Bloom>,
        crypto: &dyn Crypto,
    ) -> Result<(), FrameHashError> {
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
                let (leaf_hash, bloom) = receipt_leaf(
                    trie,
                    idx,
                    receipt,
                    precomputed_bloom,
                    rlp_buf,
                    leaf_buf,
                    crypto,
                )?;
                leaf_hashes[idx] = leaf_hash;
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
                let mut value = Vec::new();
                receipt.encode_trie_value_into(bloom, &mut value)?;
                self.logs_bloom |= bloom;
                insert_dynamic_receipt(trie, unhashed_count, idx, value, crypto);
            }
        }
        Ok(())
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
    /// mutating builder state so any invalid index panic leaves `self` unchanged. Every
    /// receipt's trie value and bloom are computed before any is inserted, so a batch holding
    /// a receipt without a trie value (see [`Self::push`]) fails leaving `self` unchanged, as
    /// the parallel path of [`Self::push_batch`] does, and the corrected batch can be pushed.
    pub fn push_batch_sequential(
        &mut self,
        batch: &[(usize, Receipt, Option<Bloom>)],
        crypto: &dyn Crypto,
    ) -> Result<(), FrameHashError> {
        match &mut self.state {
            ReceiptsTrieState::Ordered {
                trie,
                leaf_hashes,
                pushed,
                pushed_count,
                rlp_buf,
                leaf_buf,
            } => {
                Self::validate_ordered_batch(batch, leaf_hashes.len(), pushed);
                let mut staged = Vec::with_capacity(batch.len());
                let mut batch_bloom = Bloom::zero();
                for (idx, receipt, precomputed_bloom) in batch {
                    let (leaf_hash, bloom) = receipt_leaf(
                        trie,
                        *idx,
                        receipt,
                        *precomputed_bloom,
                        rlp_buf,
                        leaf_buf,
                        crypto,
                    )?;
                    staged.push((*idx, leaf_hash));
                    batch_bloom |= bloom;
                }
                for (idx, leaf_hash) in staged {
                    leaf_hashes[idx] = leaf_hash;
                    pushed[idx] = true;
                    *pushed_count += 1;
                }
                self.logs_bloom |= batch_bloom;
            }
            ReceiptsTrieState::Dynamic {
                trie,
                unhashed_count,
            } => {
                let mut staged = Vec::with_capacity(batch.len());
                let mut batch_bloom = Bloom::zero();
                for (idx, receipt, precomputed_bloom) in batch {
                    let bloom = precomputed_bloom
                        .unwrap_or_else(|| crate::types::bloom_from_logs(&receipt.logs, crypto));
                    let mut value = Vec::new();
                    receipt.encode_trie_value_into(bloom, &mut value)?;
                    staged.push((*idx, value));
                    batch_bloom |= bloom;
                }
                for (idx, value) in staged {
                    insert_dynamic_receipt(trie, unhashed_count, idx, value, crypto);
                }
                self.logs_bloom |= batch_bloom;
            }
        }
        Ok(())
    }

    /// Pushes a batch of `(idx, receipt, precomputed_bloom)` entries. When backed by
    /// `OrderedTrie`, validates the entire batch before mutating builder state (in both parallel
    /// and sequential paths) so any invalid index panic leaves `self` unchanged; when the batch
    /// carries a heavy log burst (`>= 2` items and `>= 256` total logs under `rayon`), hashes the
    /// leaves and missing blooms in parallel on the current Rayon thread pool. Fails, inserting
    /// nothing from the parallel path, for a batch holding a receipt without a trie value.
    pub fn push_batch(
        &mut self,
        batch: &[(usize, Receipt, Option<Bloom>)],
        crypto: &dyn Crypto,
    ) -> Result<(), FrameHashError> {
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
                        |(_core0_guard, value_buf, leaf_buf), (idx, receipt, precomputed_bloom)| {
                            let (leaf_hash, bloom) = receipt_leaf(
                                trie,
                                *idx,
                                receipt,
                                *precomputed_bloom,
                                value_buf,
                                leaf_buf,
                                crypto,
                            )?;
                            Ok((*idx, leaf_hash, bloom))
                        },
                    )
                    .collect::<Result<_, FrameHashError>>()?;
                for (idx, leaf_hash, bloom) in hashed {
                    leaf_hashes[idx] = leaf_hash;
                    pushed[idx] = true;
                    *pushed_count += 1;
                    self.logs_bloom |= bloom;
                }
                return Ok(());
            }
        }
        self.push_batch_sequential(batch, crypto)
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
    /// Why a receipt of the chunk has no trie value (see
    /// [`Receipt::encode_trie_value_into`]): the receipts then have no root, which
    /// [`ReceiptsOrderedLayout::finish_chunks`] reports.
    error: Option<FrameHashError>,
}

/// A receipt's index, leaf hash and bloom, or why it has no trie value.
#[cfg(feature = "rayon")]
type HashedReceiptLeaf = Result<(usize, ethrex_trie::NodeHash, Bloom), FrameHashError>;

impl HashedReceiptChunk {
    /// Adds a hashed receipt, or keeps the first reason a receipt has no trie value.
    #[cfg(feature = "rayon")]
    fn add(&mut self, leaf: HashedReceiptLeaf) {
        match leaf {
            Ok((idx, leaf_hash, bloom)) => {
                self.bloom |= bloom;
                self.entries.push((idx, leaf_hash));
            }
            Err(error) => {
                self.error.get_or_insert(error);
            }
        }
    }

    /// Combines two disjointly-hashed halves of the same [`ReceiptsOrderedLayout`] chunk.
    pub fn merge(mut self, other: Self) -> Self {
        assert_eq!(
            self.layout_len, other.layout_len,
            "HashedReceiptChunk layout mismatch: {} vs {}",
            self.layout_len, other.layout_len
        );
        self.entries.extend(other.entries);
        self.bloom |= other.bloom;
        self.error = self.error.or(other.error);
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
            match receipt_leaf(
                &self.trie,
                *idx,
                receipt,
                *precomputed_bloom,
                rlp_buf,
                leaf_buf,
                crypto,
            ) {
                Ok((leaf_hash, bloom)) => {
                    chunk_bloom |= bloom;
                    entries.push((*idx, leaf_hash));
                }
                Err(error) => {
                    return Some(HashedReceiptChunk {
                        layout_len: self.len,
                        entries,
                        bloom: chunk_bloom,
                        error: Some(error),
                    });
                }
            }
        }
        Some(HashedReceiptChunk {
            layout_len: self.len,
            entries,
            bloom: chunk_bloom,
            error: None,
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
        let hashed: Vec<Option<HashedReceiptLeaf>> = batch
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
                |(_core0_guard, value_buf, leaf_buf), (idx, receipt, precomputed_bloom)| {
                    if aborted.is_some_and(|a| a.load(std::sync::atomic::Ordering::Acquire)) {
                        return None;
                    }
                    Some(
                        receipt_leaf(
                            &self.trie,
                            *idx,
                            receipt,
                            *precomputed_bloom,
                            value_buf,
                            leaf_buf,
                            crypto,
                        )
                        .map(|(leaf_hash, bloom)| (*idx, leaf_hash, bloom)),
                    )
                },
            )
            .collect();
        let mut chunk = HashedReceiptChunk {
            layout_len: self.len,
            entries: Vec::with_capacity(hashed.len()),
            bloom: Bloom::zero(),
            error: None,
        };
        for item in hashed {
            chunk.add(item?);
        }
        Some(chunk)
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
        let hashed: Vec<Option<(usize, HashedReceiptLeaf)>> = flat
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
                |(_core0_guard, value_buf, leaf_buf), &(batch_idx, (idx, receipt, precomputed))| {
                    if aborted.is_some_and(|a| a.load(std::sync::atomic::Ordering::Acquire)) {
                        return None;
                    }
                    let leaf = receipt_leaf(
                        &self.trie,
                        *idx,
                        receipt,
                        *precomputed,
                        value_buf,
                        leaf_buf,
                        crypto,
                    )
                    .map(|(leaf_hash, bloom)| (*idx, leaf_hash, bloom));
                    Some((batch_idx, leaf))
                },
            )
            .collect();
        let mut chunks: Vec<HashedReceiptChunk> = batches
            .iter()
            .map(|b| HashedReceiptChunk {
                layout_len: self.len,
                entries: Vec::with_capacity(b.len()),
                bloom: Bloom::zero(),
                error: None,
            })
            .collect();
        for item in hashed {
            let (batch_idx, leaf) = item?;
            chunks[batch_idx].add(leaf);
        }
        Some(chunks)
    }

    /// The receipts root and logs bloom of the hashed chunks, which together cover every
    /// index of the layout. Fails when a chunk holds a receipt without a trie value (see
    /// [`Receipt::encode_trie_value_into`]): the receipts have no root.
    pub fn finish_chunks<'a>(
        &self,
        chunks: impl IntoIterator<Item = &'a HashedReceiptChunk>,
        crypto: &dyn Crypto,
    ) -> Result<(H256, Bloom), FrameHashError> {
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
            if let Some(error) = chunk.error {
                return Err(error);
            }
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
        Ok((self.trie.root(&leaf_hashes, crypto), logs_bloom))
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

// Checks that the gas_limit fits the gas bounds set by its parent block
fn check_gas_limit(gas_limit: u64, parent_gas_limit: u64) -> bool {
    let max_adjustment_delta = parent_gas_limit / GAS_LIMIT_ADJUSTMENT_FACTOR;

    gas_limit < parent_gas_limit + max_adjustment_delta
        && gas_limit > parent_gas_limit - max_adjustment_delta
        && gas_limit >= GAS_LIMIT_MINIMUM
}

/// Calculates the base fee per blob gas for the current block based on
/// it's parent excess blob gas and the update fraction, which depends on the fork.
pub fn calculate_base_fee_per_blob_gas(parent_excess_blob_gas: u64, update_fraction: u64) -> U256 {
    if update_fraction == 0 {
        return U256::zero();
    }

    // A fee past 2**256 is past every transaction's `max_fee_per_blob_gas`, so it saturates
    // to the largest fee rather than wrapping to a fee every transaction covers.
    fake_exponential(
        U256::from(MIN_BASE_FEE_PER_BLOB_GAS),
        U256::from(parent_excess_blob_gas),
        update_fraction,
    )
    .unwrap_or(U256::MAX)
}

/// Approximates factor * e ** (numerator / denominator) using Taylor expansion
/// https://eips.ethereum.org/EIPS/eip-4844#helpers
///
/// The series is summed exactly, in 512 bits: a result that fits in 256 bits can need
/// intermediates past 256 bits, `factor * denominator` and each term times `numerator`
/// before its division, and narrowing those would lose the result. Only the result is
/// narrowed, after the final division, and one that does not fit in 256 bits is
/// [`FakeExponentialError::ResultOverflow`].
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

    let numerator = U512::from(numerator);
    let denominator = U512::from(denominator);
    // `output / denominator` fits in 256 bits exactly when `output` is below
    // 2**256 * denominator, itself under 2**321. The sum only grows, so a sum that
    // reaches it is an overflow already.
    let output_limit = (U512::from(U256::MAX) + U512::one()) * denominator;

    let mut output = U512::zero();
    // Under 2**320: `factor` has 256 bits and `denominator` 64.
    let mut numerator_accum = U512::from(factor) * denominator;
    let mut i = U512::one();
    while !numerator_accum.is_zero() {
        // A sum past 512 bits has a term past `output_limit`.
        output = output
            .checked_add(numerator_accum)
            .filter(|output| *output < output_limit)
            .ok_or(FakeExponentialError::ResultOverflow)?;
        // `numerator_accum` is at most `output`, under 2**321, so the product leaves 512
        // bits only for a numerator past 2**191, and then the next term, over 2**512
        // divided by `denominator * i`, under 2**128, is past `output_limit` anyway.
        numerator_accum = numerator_accum
            .checked_mul(numerator)
            .ok_or(FakeExponentialError::ResultOverflow)?
            / (denominator * i);
        i += U512::one();
    }

    U256::try_from(output / denominator).map_err(|_| FakeExponentialError::ResultOverflow)
}

#[derive(Debug, thiserror::Error, Serialize, Clone, PartialEq, Deserialize, Eq)]
pub enum FakeExponentialError {
    #[error("FakeExponentialError: Denominator cannot be zero.")]
    DenominatorIsZero,
    #[error("FakeExponentialError: The result does not fit in 256 bits.")]
    ResultOverflow,
}

// Calculates the base fee for the current block based on its gas_limit and parent's gas and fee
// Returns None if the block gas limit is not valid in relation to its parent's gas limit
pub fn calculate_base_fee_per_gas(
    block_gas_limit: u64,
    parent_gas_limit: u64,
    parent_gas_used: u64,
    parent_base_fee_per_gas: u64,
    elasticity_multiplier: u64,
) -> Option<u64> {
    // Check gas limit, if the check passes we can also rest assured that none of the
    // following divisions will have zero as a divider
    if !check_gas_limit(block_gas_limit, parent_gas_limit) {
        return None;
    }

    let parent_gas_target = parent_gas_limit / elasticity_multiplier;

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
}

#[derive(Debug, thiserror::Error)]
pub enum InvalidBlockBodyError {
    #[error("Withdrawals root does not match")]
    WithdrawalsRootNotMatch,
    #[error("Transactions root does not match")]
    TransactionsRootNotMatch,
    /// A frame transaction of the body has no EIP-8141 hashes, so the body has no
    /// transactions root.
    #[error("Transaction has no trie value: {0}")]
    TransactionWithoutTrieValue(FrameHashError),
    #[error("Ommers is not empty")]
    OmmersIsNotEmpty,
}

/// Validates that the header fields are correct in reference to the parent_header
pub fn validate_block_header(
    header: &BlockHeader,
    parent_header: &BlockHeader,
    elasticity_multiplier: u64,
) -> Result<(), InvalidBlockHeaderError> {
    if header.gas_used > header.gas_limit {
        return Err(InvalidBlockHeaderError::GasUsedGreaterThanGasLimit);
    }

    let expected_base_fee_per_gas = if let Some(base_fee) = calculate_base_fee_per_gas(
        header.gas_limit,
        parent_header.gas_limit,
        parent_header.gas_used,
        parent_header.base_fee_per_gas.unwrap_or(INITIAL_BASE_FEE),
        elasticity_multiplier,
    ) {
        base_fee
    } else {
        return Err(InvalidBlockHeaderError::GasLimitTooFarFromParent);
    };

    if expected_base_fee_per_gas != header.base_fee_per_gas.unwrap_or(INITIAL_BASE_FEE) {
        return Err(InvalidBlockHeaderError::BaseFeePerGasIncorrect);
    }

    if header.timestamp <= parent_header.timestamp {
        return Err(InvalidBlockHeaderError::TimestampNotGreaterThanParent);
    }

    if header.number != parent_header.number + 1 {
        return Err(InvalidBlockHeaderError::BlockNumberNotOneGreater);
    }

    if header.extra_data.len() > 32 {
        return Err(InvalidBlockHeaderError::ExtraDataTooLong);
    }

    if !header.difficulty.is_zero() {
        return Err(InvalidBlockHeaderError::DifficultyNotZero);
    }

    if header.nonce != 0 {
        return Err(InvalidBlockHeaderError::NonceNotZero);
    }

    if header.ommers_hash != *DEFAULT_OMMERS_HASH {
        return Err(InvalidBlockHeaderError::OmmersHashNotDefault);
    }

    if header.parent_hash != parent_header.hash() {
        return Err(InvalidBlockHeaderError::ParentHashIncorrect);
    }

    Ok(())
}

/// Validates that the body matches with the header
pub fn validate_block_body(
    block_header: &BlockHeader,
    block_body: &BlockBody,
    crypto: &dyn Crypto,
) -> Result<(), InvalidBlockBodyError> {
    // Validates that:
    //  - Transactions root and withdrawals root matches with the header
    //  - Ommers is empty -> https://eips.ethereum.org/EIPS/eip-3675
    let computed_tx_root = compute_transactions_root(&block_body.transactions, crypto)
        .map_err(InvalidBlockBodyError::TransactionWithoutTrieValue)?;

    if block_header.transactions_root != computed_tx_root {
        return Err(InvalidBlockBodyError::TransactionsRootNotMatch);
    }

    if !block_body.ommers.is_empty() {
        return Err(InvalidBlockBodyError::OmmersIsNotEmpty);
    }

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
        // No excess blob gas is correct after a parent that none follows.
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

/// The excess blob gas of the block after `parent` (EIP-4844), with the EIP-7918 reserve
/// price from Osaka on, or `None` when no block can follow `parent`:
/// - its excess blob gas and the blob gas it used add up past `u64::MAX`;
/// - the reserve price applies and the blob gas used times `max - target` passes `u64::MAX`,
///   also when the quotient by `max` would fit;
/// - the reserve price applies under a `schedule` that does not define it, whose `max` is zero
///   or below its `target`.
///
/// The execution specs raise in the first two, where their 64-bit arithmetic overflows.
pub fn calc_excess_blob_gas(
    parent: &BlockHeader,
    schedule: ForkBlobSchedule,
    fork: Fork,
) -> Option<u64> {
    let parent_blob_gas_used = parent.blob_gas_used.unwrap_or_default();
    let parent_base_fee_per_gas = parent.base_fee_per_gas.unwrap_or_default();
    let parent_excess_blob_gas = parent.excess_blob_gas.unwrap_or_default();

    let excess_blob_gas = parent_excess_blob_gas.checked_add(parent_blob_gas_used)?;
    let target_blob_gas_per_block =
        u64::from(schedule.target).checked_mul(u64::from(GAS_PER_BLOB))?;
    if excess_blob_gas < target_blob_gas_per_block {
        return Some(0);
    }

    // The blob base fee alone can take 256 bits, so its reserve price is compared in 512. The
    // left side is under 2**77, so a fee saturated at `U256::MAX` compares as the exact one
    // would.
    if fork >= Fork::Osaka
        && U512::from(BLOB_BASE_COST) * U512::from(parent_base_fee_per_gas)
            > U512::from(GAS_PER_BLOB)
                * U512::from(calculate_base_fee_per_blob_gas(
                    parent_excess_blob_gas,
                    schedule.base_fee_update_fraction,
                ))
    {
        let max_above_target = schedule.max.checked_sub(schedule.target)?;
        let increase = parent_blob_gas_used
            .checked_mul(u64::from(max_above_target))?
            .checked_div(u64::from(schedule.max))?;
        return parent_excess_blob_gas.checked_add(increase);
    }

    excess_blob_gas.checked_sub(target_blob_gas_per_block)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::constants::EMPTY_KECCAK_HASH;
    use crate::types::{BLOB_BASE_FEE_UPDATE_FRACTION, ELASTICITY_MULTIPLIER, INITIAL_BASE_FEE};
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
        assert!(validate_block_header(&block, &parent_block, ELASTICITY_MULTIPLIER).is_ok());
        assert_eq!(parent_block.encode_to_vec().len(), parent_block.length());
        assert_eq!(block.encode_to_vec().len(), block.length());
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
            compute_transactions_root(&transactions, &ethrex_crypto::NativeCrypto).unwrap();
        let expected_root = H256::from_slice(
            &hex::decode("adf0387d2303fe80aeca23bf6828c979b44d8a8fe4a1ba1d3511bc1567ca80de")
                .unwrap(),
        );
        assert_eq!(transactions_root, expected_root);
    }

    /// The root over encoded transactions SHALL be the root over the transactions, for every
    /// type and past the trie's one-byte keys.
    #[test]
    fn encoded_transactions_root_matches_the_decoded_one() {
        use crate::types::{
            EIP1559Transaction, EIP2930Transaction, EIP4844Transaction, EIP7702Transaction,
            FrameTransaction, LegacyTransaction,
        };
        let crypto = ethrex_crypto::NativeCrypto;
        let types = [
            Transaction::LegacyTransaction(LegacyTransaction::default()),
            Transaction::EIP2930Transaction(EIP2930Transaction::default()),
            Transaction::EIP1559Transaction(EIP1559Transaction::default()),
            Transaction::EIP4844Transaction(EIP4844Transaction::default()),
            Transaction::EIP7702Transaction(EIP7702Transaction::default()),
            Transaction::FrameTransaction(FrameTransaction::default()),
        ];
        let blocks = types.iter().map(|tx| vec![tx.clone()]).chain(
            [0, 6, 15, 16, 130].map(|len| types.iter().cycle().take(len).cloned().collect()),
        );
        for transactions in blocks {
            let encoded: Vec<Vec<u8>> = transactions
                .iter()
                .map(Transaction::encode_canonical_to_vec)
                .collect();
            let encoded: Vec<&[u8]> = encoded.iter().map(Vec::as_slice).collect();
            assert_eq!(
                compute_encoded_transactions_root(&encoded, &crypto),
                compute_transactions_root(&transactions, &crypto).ok(),
                "{} transactions",
                transactions.len()
            );
        }
    }

    /// A transaction that does not decode SHALL be in the root as it is encoded, next to a
    /// frame transaction as its SSZ root, unless it has the form of the trie value of one: a
    /// valid block can have the root that would give, so there SHALL be none.
    #[test]
    fn encoded_transactions_root_of_transactions_that_do_not_decode() {
        let crypto = ethrex_crypto::NativeCrypto;
        let frame = crate::types::FrameTransaction::default();
        let trie_value = frame.trie_value().unwrap().to_vec();
        let encoded = Transaction::FrameTransaction(frame).encode_canonical_to_vec();
        assert_ne!(encoded, trie_value);
        // One byte shorter or longer than such a trie value, no transaction that decodes has it.
        let shorter = trie_value[..trie_value.len() - 1].to_vec();
        let longer = [&trie_value[..], &[0]].concat();
        for undecodable in [vec![0x05, 0xc0], vec![0x06], shorter, longer] {
            assert!(Transaction::decode_canonical(&undecodable).is_err());
            let values = [&trie_value, &undecodable].into_iter().enumerate();
            let expected = Trie::compute_hash_from_unsorted_iter(
                values.map(|(idx, value)| (idx.encode_to_vec(), value.clone())),
                &crypto,
            );
            assert_eq!(
                compute_encoded_transactions_root(&[&encoded, &undecodable], &crypto),
                Some(expected),
                "{undecodable:02x?}"
            );
        }
        for transactions in [&[&trie_value[..]][..], &[&encoded, &trie_value]] {
            assert_eq!(
                compute_encoded_transactions_root(transactions, &crypto),
                None
            );
        }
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
            compute_transactions_root(&[Transaction::EIP1559Transaction(stale_eip1559)], &crypto)
                .unwrap(),
            compute_transactions_root(&[Transaction::EIP1559Transaction(fresh_eip1559)], &crypto)
                .unwrap(),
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
            let got = compute_transactions_root(&txs, &crypto).unwrap();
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

    /// Every excess blob gas the parent's blobs can be added to gives a next one, whatever
    /// blob base fee it stands for: at 160 update fractions the fee has 231 bits, at 177 it
    /// still fits in 256 but its reserve price does not, and at 178 the fee itself does not.
    /// The reserve price is met at all of them, so the excess drops by the target, also for
    /// the largest base fee a header can carry. Past the last excess the parent's blobs fit
    /// in there is no next one, as in the execution specs, whose 64-bit sum raises.
    #[test]
    fn excess_blob_gas_follows_any_representable_excess() {
        let schedule = ForkBlobSchedule {
            target: 6,
            max: 9,
            base_fee_update_fraction: 5_007_716,
        };
        let target = u64::from(schedule.target * GAS_PER_BLOB);
        let used = u64::from(GAS_PER_BLOB);
        let next = |excess: u64, base_fee: u64, fork: Fork| {
            let parent = BlockHeader {
                excess_blob_gas: Some(excess),
                blob_gas_used: Some(used),
                base_fee_per_gas: Some(base_fee),
                ..Default::default()
            };
            calc_excess_blob_gas(&parent, schedule, fork)
        };

        let last_fee = calculate_base_fee_per_blob_gas(
            177 * schedule.base_fee_update_fraction,
            schedule.base_fee_update_fraction,
        );
        assert!(
            last_fee < U256::MAX && last_fee.checked_mul(GAS_PER_BLOB.into()).is_none(),
            "177 fractions must give a fee whose reserve price passes 256 bits"
        );
        for fractions in [160, 177, 178] {
            let excess = fractions * schedule.base_fee_update_fraction;
            for fork in [Fork::Prague, Fork::Osaka, Fork::Hegota] {
                for base_fee in [7, u64::MAX] {
                    assert_eq!(
                        next(excess, base_fee, fork),
                        Some(excess + used - target),
                        "{fractions} fractions, base fee {base_fee}, {fork:?}"
                    );
                }
            }
        }
        for fork in [Fork::Prague, Fork::Osaka, Fork::Hegota] {
            let last = u64::MAX - used;
            assert_eq!(next(last, u64::MAX, fork), Some(u64::MAX - target));
            for excess in [last + 1, u64::MAX] {
                assert_eq!(next(excess, u64::MAX, fork), None, "{excess}, {fork:?}");
            }
        }
    }

    /// The increase the EIP-7918 reserve price gives is exact up to the last blob gas used
    /// whose product with `max - target` fits in 64 bits. Past it there is none, as in the
    /// execution specs, whose 64-bit product raises before the division, nor is there one
    /// under a schedule without blobs or with a target past its maximum. Only that increase
    /// takes the product and reads the maximum.
    #[test]
    fn the_reserve_price_increase_is_exact_or_refused() {
        let next = |target: u32, max: u32, excess: u64, used: u64, fork: Fork| {
            let parent = BlockHeader {
                excess_blob_gas: Some(excess),
                blob_gas_used: Some(used),
                // Above the reserve price of a blob base fee of 1.
                base_fee_per_gas: Some(INITIAL_BASE_FEE),
                ..Default::default()
            };
            let schedule = ForkBlobSchedule {
                target,
                max,
                base_fee_update_fraction: 5_007_716,
            };
            calc_excess_blob_gas(&parent, schedule, fork)
        };

        let blob = u64::from(GAS_PER_BLOB);
        // Three times this is 2**64 - 1, the largest product.
        let last_used = 6_148_914_691_236_517_205;
        assert_eq!(last_used * (9 - 6), u64::MAX);
        // floor((2**64 - 1) / 9)
        let increase = 2_049_638_230_412_172_401;
        assert_eq!(next(6, 9, 0, last_used, Fork::Osaka), Some(increase));
        assert_eq!(next(6, 9, 5, last_used, Fork::Hegota), Some(increase + 5));
        for used in [last_used + 1, u64::MAX] {
            for fork in [Fork::Osaka, Fork::Hegota] {
                assert_eq!(next(6, 9, 0, used, fork), None, "{used}, {fork:?}");
            }
            assert_eq!(
                next(6, 9, 0, used, Fork::Prague),
                Some(used - 6 * blob),
                "{used}"
            );
        }

        for (target, max) in [(0, 0), (10, 9), (10, 0)] {
            let used = 11 * blob;
            assert_eq!(
                next(target, max, 0, used, Fork::Osaka),
                None,
                "{target}/{max}"
            );
            let above_target = used - u64::from(target) * blob;
            assert_eq!(
                next(target, max, 0, used, Fork::Prague),
                Some(above_target),
                "{target}/{max}"
            );
        }
    }

    /// The target is taken in 64 bits: 2**15 blobs are 2**32 blob gas, which 32 bits would
    /// wrap to a target of zero.
    #[test]
    fn a_blob_gas_target_past_32_bits_does_not_wrap() {
        let schedule = ForkBlobSchedule {
            target: 1 << 15,
            max: 1 << 16,
            base_fee_update_fraction: 5_007_716,
        };
        let target = 1u64 << 32;
        for (excess, expected) in [(0, 0), (target - 1, 0), (target, 0), (target + 7, 7)] {
            let parent = BlockHeader {
                excess_blob_gas: Some(excess),
                ..Default::default()
            };
            assert_eq!(
                calc_excess_blob_gas(&parent, schedule, Fork::Prague),
                Some(expected),
                "{excess}"
            );
        }
    }

    #[test]
    fn test_fake_exponential_overflow() {
        // With u64 this overflows
        assert!(fake_exponential(57532635.into(), 3145728.into(), 3338477).is_ok());
    }

    #[test]
    fn test_fake_exponential_bounds_overflow() {
        // A numerator of 400_000_000 at the Cancun update fraction.
        let thing = fake_exponential(
            MIN_BASE_FEE_PER_BLOB_GAS.into(),
            400_000_000.into(),
            BLOB_BASE_FEE_UPDATE_FRACTION,
        );
        // With u64 this overflows
        assert!(thing.is_ok());
    }

    /// Blob base fees at the Prague update fraction, against the EIP-4844 `fake_exponential`
    /// in unbounded integers. At an excess of 160 update fractions the fee has 231 bits,
    /// but a term times the excess reaches 278 bits before its division, past 256; 177
    /// fractions give the last fee that fits in 256 bits and 178 the first that does not.
    #[test]
    fn blob_base_fees_that_fit_in_256_bits_are_exact() {
        const UPDATE_FRACTION: u64 = 5_007_716;
        let fee = |excess: u64| {
            fake_exponential(
                MIN_BASE_FEE_PER_BLOB_GAS.into(),
                excess.into(),
                UPDATE_FRACTION,
            )
        };
        for (excess, expected) in [
            (UPDATE_FRACTION, "2"),
            (50 * UPDATE_FRACTION, "5184705528553908270369"),
            (400_000_000, "48980690787953896757236758600209812"),
            (
                150 * UPDATE_FRACTION,
                "139370958066637969731833323857517293852271362714455183216509218962",
            ),
            (
                160 * UPDATE_FRACTION,
                "3069849640643943129884752814221328988620506035825171386651679075828480",
            ),
            (
                177 * UPDATE_FRACTION,
                "74152073030341598979570263636852238590292260454013196306507018594683824243821",
            ),
        ] {
            let expected = U256::from_dec_str(expected).unwrap();
            assert_eq!(fee(excess), Ok(expected), "excess {excess}");
            assert_eq!(
                calculate_base_fee_per_blob_gas(excess, UPDATE_FRACTION),
                expected,
                "excess {excess}"
            );
        }
        assert_eq!(
            fee(178 * UPDATE_FRACTION),
            Err(FakeExponentialError::ResultOverflow)
        );
        // A fee past 2**256 is one no transaction covers, never one every transaction does.
        assert_eq!(
            calculate_base_fee_per_blob_gas(178 * UPDATE_FRACTION, UPDATE_FRACTION),
            U256::MAX
        );
        assert_eq!(
            calculate_base_fee_per_blob_gas(u64::MAX, UPDATE_FRACTION),
            U256::MAX
        );
    }

    /// A factor and numerator at the top of their 256 bits and a denominator of one: the
    /// result, and the first terms, are far past 2**256, and the sum ends in an error.
    #[test]
    fn fake_exponential_past_256_bits_is_an_error() {
        assert_eq!(
            fake_exponential(U256::MAX, U256::MAX, 1),
            Err(FakeExponentialError::ResultOverflow)
        );
        assert_eq!(
            fake_exponential(U256::MAX, U256::one(), 1),
            Err(FakeExponentialError::ResultOverflow)
        );
        assert_eq!(fake_exponential(U256::MAX, U256::zero(), 1), Ok(U256::MAX));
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
            transactions_root: compute_transactions_root(&[], &crypto).unwrap(),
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
            transactions_root: compute_transactions_root(&[], &crypto).unwrap(),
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

    #[test]
    fn test_normalize_legacy_withdrawals() {
        use crate::constants::EMPTY_WITHDRAWALS_HASH;

        let crypto = NativeCrypto;

        // Legacy shape from trusted history: omitted field + empty-withdrawals
        // header root normalizes to the canonical Some(vec![]), and the
        // normalized body passes validation.
        let header = BlockHeader {
            transactions_root: compute_transactions_root(&[], &crypto).unwrap(),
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
            transactions_root: compute_transactions_root(&[], &crypto).unwrap(),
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
            transactions_root: compute_transactions_root(&[], &crypto).unwrap(),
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

    /// The EIP-8141 receipt vector (`assets/eip-8141/receipt-vectors.json` of the
    /// EIP): the fields of a frame transaction's receipt and the 40-byte root of its
    /// SSZ `Receipt`.
    const RECEIPT_VECTORS: &str = include_str!("testdata/eip8141_receipt_vectors.json");

    fn hex_field(value: &serde_json::Value) -> Vec<u8> {
        hex::decode(value.as_str().unwrap().trim_start_matches("0x")).unwrap()
    }

    fn hex_u64(value: &serde_json::Value) -> u64 {
        u64::from_str_radix(value.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
    }

    /// The receipt of the vector, as execution leaves it: the frame receipts and the
    /// concatenation of their logs.
    fn vector_receipt(vector: &serde_json::Value) -> Receipt {
        use crate::types::{FrameReceipt, Log, TxType};
        let frame_receipts: Vec<FrameReceipt> = vector["frameReceipts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|frame| FrameReceipt {
                status: u8::try_from(hex_u64(&frame["status"])).unwrap(),
                gas_used: hex_u64(&frame["gasUsed"]["execution"]),
                state_gas_used: hex_u64(&frame["gasUsed"]["state"]),
                logs: frame["logs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|log| Log {
                        address: Address::from_slice(&hex_field(&log["address"])),
                        topics: log["topics"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|topic| H256::from_slice(&hex_field(topic)))
                            .collect(),
                        data: Bytes::from(hex_field(&log["data"])),
                    })
                    .collect(),
            })
            .collect();
        let logs = frame_receipts
            .iter()
            .flat_map(|frame| frame.logs.clone())
            .collect();
        let mut receipt = Receipt::new(
            TxType::Frame,
            true,
            hex_u64(&vector["cumulativeGasUsed"]),
            logs,
        );
        receipt.payer = Some(Address::from_slice(&hex_field(&vector["payer"])));
        receipt.frame_receipts = Some(frame_receipts);
        receipt
    }

    #[test]
    fn eip8141_receipt_vector() {
        let vectors: Vec<serde_json::Value> = serde_json::from_str(RECEIPT_VECTORS).unwrap();
        assert_eq!(vectors.len(), 1);
        let vector = &vectors[0];
        assert_eq!(vector["name"], "four-frames");
        let receipt = vector_receipt(vector);
        let root = receipt.frame_receipt_root().unwrap();
        assert_eq!(root.to_vec(), hex_field(&vector["receiptRoot"]));
        let mut value = Vec::new();
        receipt
            .encode_trie_value_into(Bloom::zero(), &mut value)
            .unwrap();
        assert_eq!(value, [&[0x06u8][..], &root].concat());
        // The receipt's RLP encodings, which the network and storage carry, are
        // unchanged: only the trie holds the root.
        let wire = receipt.encode_inner_with_bloom(&ethrex_crypto::NativeCrypto);
        assert_eq!(wire[0], 0x06);
        assert_ne!(wire, value);
        let (decoded, rest) = Receipt::decode_inner_with_bloom(&wire).unwrap();
        assert!(rest.is_empty());
        let listed = Receipt::decode(&receipt.encode_to_vec()).unwrap();
        // Neither wire form repeats the receipt's logs: decoding gives it those of its
        // frames, in frame order, so its bloom is the one the header aggregates.
        assert_eq!(
            receipt.logs.len(),
            2,
            "the vector's second frame logs twice"
        );
        let bloom = crate::types::bloom_from_logs(&receipt.logs, &ethrex_crypto::NativeCrypto);
        for decoded in [decoded, listed] {
            assert_eq!(decoded.logs, receipt.logs);
            assert_eq!(
                crate::types::bloom_from_logs(&decoded.logs, &ethrex_crypto::NativeCrypto),
                bloom
            );
            assert_eq!(decoded.payer, receipt.payer);
            assert_eq!(decoded.frame_receipts, receipt.frame_receipts);
            assert_eq!(decoded.frame_receipt_root(), Ok(root));
        }
    }

    /// A sequential batch holding a receipt without a trie value fails leaving the
    /// builder as it was, of known length or dynamic: no index is marked pushed and no
    /// bloom is taken in, so the corrected batch is pushed and the builder finishes with
    /// the root and bloom of the receipts it holds, as the parallel path leaves it.
    #[test]
    fn a_failing_sequential_receipt_batch_leaves_the_builder_unchanged() {
        use crate::types::{FrameHashError, Log, TxType, bloom_from_logs};
        let crypto = ethrex_crypto::NativeCrypto;
        let vectors: Vec<serde_json::Value> = serde_json::from_str(RECEIPT_VECTORS).unwrap();
        let frame_receipt = vector_receipt(&vectors[0]);
        let ordinary = |i: u64| {
            let log = Log {
                address: Address::from_low_u64_be(0x40 + i),
                topics: vec![H256::from_low_u64_be(i)],
                data: Bytes::from(vec![i as u8; 8]),
            };
            Receipt::new(TxType::EIP1559, true, (i + 1) * 21_000, vec![log])
        };
        // Its first receipt logs what the corrected batch's does not, so a bloom taken
        // in from the failed batch would show in the one the builder finishes with.
        let mut broken = frame_receipt.clone();
        broken.frame_receipts.as_mut().unwrap()[1].logs[0].topics =
            vec![H256::repeat_byte(0x05); 5];
        let failing = [(0, ordinary(7), None), (1, broken, None)];
        let corrected = [(0, ordinary(0), None), (1, frame_receipt, None)];
        let last = (2, ordinary(2), None);
        let receipts = [
            corrected[0].1.clone(),
            corrected[1].1.clone(),
            last.1.clone(),
        ];
        let expected = compute_receipts_root_and_logs_bloom(&receipts, &crypto).unwrap();
        assert_ne!(
            bloom_from_logs(&failing[0].1.logs, &crypto),
            bloom_from_logs(&corrected[0].1.logs, &crypto)
        );

        for (name, mut builder) in [
            ("with_len", ReceiptsTrieBuilder::with_len(3)),
            ("dynamic", ReceiptsTrieBuilder::new()),
        ] {
            assert_eq!(
                builder.push_batch_sequential(&failing, &crypto),
                Err(FrameHashError::TooManyTopics(5)),
                "{name}"
            );
            builder.push_batch_sequential(&corrected, &crypto).unwrap();
            builder.push(last.0, &last.1, last.2, &crypto).unwrap();
            assert_eq!(builder.finish(&crypto), expected, "{name}");
        }
    }

    /// The receipts root of a block mixing ordinary and frame transaction receipts
    /// holds each ordinary receipt's typed encoding and each frame receipt's
    /// `FRAME_TX_TYPE || hash_tree_root(ssz_receipt(...))`, and every way of
    /// computing it agrees: the batch functions, the streaming builder, dynamic or of
    /// known length, sequential or parallel, and the ordered layout. A frame
    /// receipt with a five-topic log gives the block no receipts root on any of them.
    #[test]
    fn a_mixed_receipts_root_holds_frame_receipts_by_their_ssz_root() {
        use crate::types::{Log, TxType, bloom_from_logs};
        let crypto = ethrex_crypto::NativeCrypto;
        let vectors: Vec<serde_json::Value> = serde_json::from_str(RECEIPT_VECTORS).unwrap();
        let frame_receipt = vector_receipt(&vectors[0]);
        let ordinary = |i: u64, logs: usize| {
            let logs = (0..logs)
                .map(|j| Log {
                    address: Address::from_low_u64_be(0x40 + i),
                    topics: vec![H256::from_low_u64_be(j as u64)],
                    data: Bytes::from(vec![i as u8; 8]),
                })
                .collect();
            Receipt::new(TxType::EIP1559, true, (i + 1) * 21_000, logs)
        };
        for (count, heavy) in [(2usize, false), (17, false), (20, true)] {
            let receipts: Vec<Receipt> = (0..count)
                .map(|i| {
                    if i % 2 == 1 {
                        let mut receipt = frame_receipt.clone();
                        receipt.cumulative_gas_used = (i as u64 + 1) * 21_000;
                        receipt
                    } else {
                        ordinary(i as u64, if heavy { 64 } else { 1 })
                    }
                })
                .collect();
            let mut logs_bloom = Bloom::zero();
            let expected_root = Trie::compute_hash_from_unsorted_iter(
                receipts.iter().enumerate().map(|(idx, receipt)| {
                    let bloom = bloom_from_logs(&receipt.logs, &crypto);
                    logs_bloom |= bloom;
                    let value = if receipt.tx_type == TxType::Frame {
                        [&[0x06u8][..], &receipt.frame_receipt_root().unwrap()].concat()
                    } else {
                        receipt.encode_inner_with_bloom(&crypto)
                    };
                    (idx.encode_to_vec(), value)
                }),
                &crypto,
            );
            let expected = (expected_root, logs_bloom);
            assert_eq!(
                compute_receipts_root(&receipts, &crypto),
                Ok(expected_root),
                "{count}"
            );
            assert_eq!(
                compute_receipts_root_and_logs_bloom(&receipts, &crypto),
                Ok(expected),
                "{count}"
            );

            let batch: Vec<(usize, Receipt, Option<Bloom>)> = receipts
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    (
                        i,
                        r.clone(),
                        (i % 3 == 0).then(|| bloom_from_logs(&r.logs, &crypto)),
                    )
                })
                .collect();
            let mut dynamic = ReceiptsTrieBuilder::new();
            for (idx, receipt, bloom) in &batch {
                dynamic.push(*idx, receipt, *bloom, &crypto).unwrap();
            }
            assert_eq!(dynamic.finish(&crypto), expected, "{count}: dynamic");
            let mut ordered = ReceiptsTrieBuilder::with_len(count);
            ordered.push_batch(&batch, &crypto).unwrap();
            assert_eq!(ordered.finish(&crypto), expected, "{count}: with_len");
            let mut sequential = ReceiptsTrieBuilder::with_len(count);
            sequential.push_batch_sequential(&batch, &crypto).unwrap();
            assert_eq!(sequential.finish(&crypto), expected, "{count}: sequential");

            let layout = ReceiptsOrderedLayout::new(count);
            let (head, tail) = batch.split_at(count / 2);
            let chunks = [
                layout
                    .hash_batch_sequential(head, &crypto, None, &mut Vec::new(), &mut Vec::new())
                    .unwrap(),
                layout
                    .hash_batch_sequential(tail, &crypto, None, &mut Vec::new(), &mut Vec::new())
                    .unwrap(),
            ];
            assert_eq!(
                layout.finish_chunks(&chunks, &crypto),
                Ok(expected),
                "{count}"
            );
            #[cfg(feature = "rayon")]
            {
                let parallel = layout.hash_batch_parallel(&batch, &crypto, None).unwrap();
                assert_eq!(layout.finish_chunks([&parallel], &crypto), Ok(expected));
                let slices = layout
                    .hash_batch_slices_parallel(&[head, tail], &crypto, None)
                    .unwrap();
                assert_eq!(layout.finish_chunks(&slices, &crypto), Ok(expected));
            }

            // A frame receipt whose log has five topics has no SSZ root.
            let mut broken = receipts.clone();
            let frame_receipts = broken[1].frame_receipts.as_mut().unwrap();
            frame_receipts[1].logs[0]
                .topics
                .push(H256::repeat_byte(0x05));
            frame_receipts[1].logs[0]
                .topics
                .push(H256::repeat_byte(0x06));
            frame_receipts[1].logs[0]
                .topics
                .push(H256::repeat_byte(0x07));
            let error = crate::types::FrameHashError::TooManyTopics(5);
            assert_eq!(broken[1].frame_receipt_root(), Err(error));
            let mut untouched = vec![0xaa];
            assert_eq!(
                broken[1].encode_trie_value_into(Bloom::zero(), &mut untouched),
                Err(error)
            );
            assert_eq!(untouched, [0xaa]);
            assert_eq!(compute_receipts_root(&broken, &crypto), Err(error));
            assert_eq!(
                compute_receipts_root_and_logs_bloom(&broken, &crypto),
                Err(error)
            );
            let broken_batch: Vec<(usize, Receipt, Option<Bloom>)> = broken
                .iter()
                .enumerate()
                .map(|(i, r)| (i, r.clone(), None))
                .collect();
            assert_eq!(
                ReceiptsTrieBuilder::new().push(1, &broken[1], None, &crypto),
                Err(error)
            );
            assert_eq!(
                ReceiptsTrieBuilder::with_len(count).push_batch(&broken_batch, &crypto),
                Err(error)
            );
            assert_eq!(
                ReceiptsTrieBuilder::with_len(count).push_batch_sequential(&broken_batch, &crypto),
                Err(error)
            );
            let chunk = layout
                .hash_batch_sequential(
                    &broken_batch,
                    &crypto,
                    None,
                    &mut Vec::new(),
                    &mut Vec::new(),
                )
                .unwrap();
            assert_eq!(layout.finish_chunks([&chunk], &crypto), Err(error));
            #[cfg(feature = "rayon")]
            {
                let parallel = layout
                    .hash_batch_parallel(&broken_batch, &crypto, None)
                    .unwrap();
                assert_eq!(layout.finish_chunks([&parallel], &crypto), Err(error));
                let (head, tail) = broken_batch.split_at(1);
                let slices = layout
                    .hash_batch_slices_parallel(&[head, tail], &crypto, None)
                    .unwrap();
                assert_eq!(layout.finish_chunks(&slices, &crypto), Err(error));
            }
            let mut header = BlockHeader::default();
            (header.receipts_root, header.logs_bloom) = expected;
            assert!(
                crate::validation::validate_receipts_root_and_logs_bloom(
                    &header, &receipts, &crypto
                )
                .is_ok()
            );
            assert!(matches!(
                crate::validation::validate_receipts_root_and_logs_bloom(
                    &header, &broken, &crypto
                ),
                Err(crate::errors::InvalidBlockError::ReceiptWithoutTrieValue(e)) if e == error
            ));
        }
    }

    /// A body holding a frame transaction without EIP-8141 hashes has no
    /// transactions root, so it matches no header: validation reports why rather
    /// than compare a root that does not exist.
    #[test]
    fn a_body_with_a_frame_transaction_without_a_tree_hash_fails_validation() {
        use crate::types::{Frame, FrameHashError, FrameTransaction};
        let crypto = ethrex_crypto::NativeCrypto;
        let frame_tx = |max_fee: U256| {
            Transaction::FrameTransaction(FrameTransaction {
                chain_id: U256::one(),
                sender: Address::repeat_byte(0x11),
                frames: vec![Frame {
                    target: Address::repeat_byte(0x11),
                    gas_limit: 21_000,
                    ..Default::default()
                }],
                max_fee,
                ..Default::default()
            })
        };
        let hashable = BlockBody {
            transactions: vec![frame_tx(U256::from(u128::MAX))],
            ommers: Vec::new(),
            withdrawals: None,
        };
        let header = BlockHeader {
            transactions_root: compute_transactions_root(&hashable.transactions, &crypto).unwrap(),
            ..Default::default()
        };
        assert!(validate_block_body(&header, &hashable, &crypto).is_ok());
        let unhashable = BlockBody {
            transactions: vec![frame_tx(U256::from(u128::MAX) + U256::one())],
            ..hashable
        };
        assert!(matches!(
            validate_block_body(&header, &unhashable, &crypto),
            Err(InvalidBlockBodyError::TransactionWithoutTrieValue(
                FrameHashError::MaxFeeTooLarge
            ))
        ));
    }

    #[test]
    fn receipts_trie_builder_matches_compute_receipts_root_and_logs_bloom() {
        use crate::types::{FrameReceipt, Log, TxType, bloom_from_logs};
        let crypto = ethrex_crypto::NativeCrypto;

        // Empty receipts
        let empty_builder = ReceiptsTrieBuilder::new();
        assert_eq!(
            empty_builder.finish(&crypto),
            compute_receipts_root_and_logs_bloom(&[], &crypto).unwrap()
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
                    state_gas_used: 0,
                    logs: receipt.logs.clone(),
                }]);
            }
            receipts.push(receipt);
        }

        let expected = compute_receipts_root_and_logs_bloom(&receipts, &crypto).unwrap();
        let mut builder = ReceiptsTrieBuilder::new();
        for (idx, receipt) in receipts.iter().enumerate() {
            let precomputed = (idx % 2 == 0).then(|| bloom_from_logs(&receipt.logs, &crypto));
            builder.push(idx, receipt, precomputed, &crypto).unwrap();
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
            compute_receipts_root_and_logs_bloom(&[], &crypto).unwrap()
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

        let expected = compute_receipts_root_and_logs_bloom(&receipts, &crypto).unwrap();
        assert_eq!(
            compute_receipts_root(&receipts, &crypto).unwrap(),
            expected.0
        );

        // 1. Streaming `with_len` with mixed `push` and `push_batch` (both small and heavy >=256 log batches)
        let mut builder = ReceiptsTrieBuilder::with_len(receipts.len());
        // Single push for tx 0
        builder.push(0, &receipts[0], None, &crypto).unwrap();
        // Small batch (<256 logs) for txs 1..32
        let small_batch: Vec<_> = (1..32)
            .map(|i| {
                let pre = (i % 3 == 0).then(|| bloom_from_logs(&receipts[i].logs, &crypto));
                (i, receipts[i].clone(), pre)
            })
            .collect();
        builder.push_batch(&small_batch, &crypto).unwrap();
        // Heavy batch (>=256 logs, 480+ logs) for txs 32..40 with mixed Some/None blooms
        let heavy_batch: Vec<_> = (32..40)
            .map(|i| {
                let pre = (i % 2 == 0).then(|| bloom_from_logs(&receipts[i].logs, &crypto));
                (i, receipts[i].clone(), pre)
            })
            .collect();
        builder.push_batch(&heavy_batch, &crypto).unwrap();
        assert_eq!(builder.finish(&crypto), expected);

        // 2. Dynamic `ReceiptsTrieBuilder::new()` matches identical output with `push_batch`
        let mut dynamic_builder = ReceiptsTrieBuilder::new();
        let all_batch: Vec<_> = receipts
            .iter()
            .enumerate()
            .map(|(i, r)| (i, r.clone(), None))
            .collect();
        dynamic_builder.push_batch(&all_batch, &crypto).unwrap();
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
            b.push(2, &r_light, None, &crypto).unwrap();
        }));
        assert!(res.is_err());

        // Duplicate single push panics
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut b = ReceiptsTrieBuilder::with_len(2);
            b.push(0, &r_light, None, &crypto).unwrap();
            b.push(0, &r_light, None, &crypto).unwrap();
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
            let expected = compute_receipts_root_and_logs_bloom(&valid, &crypto).unwrap();

            let mut b = ReceiptsTrieBuilder::with_len(valid.len());
            // Build a 12-item (>8 bitset path) batch whose LAST entry duplicates index 1.
            let mut bad_batch: Vec<_> = (0..11).map(|i| (i, valid[i].clone(), None)).collect();
            bad_batch.push((1, valid[11].clone(), None));
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                b.push_batch(&bad_batch, &crypto).unwrap();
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
                b.push_batch(&oob_batch, &crypto).unwrap();
            }));
            assert!(res.is_err(), "{label}: expected OOB batch panic");

            // If zero partial mutations occurred, pushing all valid entries now succeeds and
            // produces the exact canonical root and bloom!
            let good_batch: Vec<_> = valid
                .iter()
                .enumerate()
                .map(|(i, r)| (i, r.clone(), None))
                .collect();
            b.push_batch(&good_batch, &crypto).unwrap();
            assert_eq!(
                b.finish(&crypto),
                expected,
                "{label}: builder corrupted after panic"
            );
        }

        // Incomplete finish panics
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut b = ReceiptsTrieBuilder::with_len(2);
            b.push(0, &r_light, None, &crypto).unwrap();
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
                            max_priority_fee_per_gas: 1_000,
                            max_fee_per_gas: 3_000_000_000 + i as u64,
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
            let got = compute_transactions_root(&txs, &crypto).unwrap();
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
}
