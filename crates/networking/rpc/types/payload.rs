use std::borrow::Cow;

use bytes::Bytes;
use ethrex_rlp::error::RLPDecodeError;
use ethrex_trie::{NodeHash, OrderedTrie};
use rayon::iter::{IndexedParallelIterator, IntoParallelRefIterator, ParallelIterator};
use serde::{Deserialize, Serialize};

use ethrex_common::{
    Address, Bloom, H256, U256,
    constants::DEFAULT_OMMERS_HASH,
    serde_utils,
    types::{
        BlobsBundle, Block, BlockBody, BlockHash, BlockHeader, DecodedBlock, DecodedTransaction,
        Transaction, Withdrawal, block_access_list::BlockAccessList, compute_withdrawals_root,
        requests::EncodedRequests,
    },
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionPayload {
    pub(crate) parent_hash: H256,
    pub(crate) fee_recipient: Address,
    pub(crate) state_root: H256,
    pub(crate) receipts_root: H256,
    pub(crate) logs_bloom: Bloom,
    pub(crate) prev_randao: H256,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub block_number: u64,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub(crate) gas_limit: u64,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub(crate) gas_used: u64,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub timestamp: u64,
    #[serde(with = "serde_utils::bytes")]
    pub(crate) extra_data: Bytes,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub(crate) base_fee_per_gas: u64,
    pub block_hash: H256,
    pub(crate) transactions: Vec<EncodedTransaction>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub withdrawals: Option<Vec<Withdrawal>>,
    // ExecutionPayloadV3 fields. Optional since we support V2 too
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "serde_utils::u64::hex_str_opt",
        default
    )]
    pub blob_gas_used: Option<u64>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "serde_utils::u64::hex_str_opt",
        default
    )]
    pub excess_blob_gas: Option<u64>,
    // ExecutionPayloadV4 fields (EIP-7843)
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "serde_utils::u64::hex_str_opt",
        default
    )]
    pub slot_number: Option<u64>,
    // ExecutionPayloadV4 fields. Optional since we support previous versions.
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "serde_utils::block_access_list::rlp_str_opt",
        default
    )]
    pub block_access_list: Option<BlockAccessList>,
    // burned_fees (EIP-8079, LStar+): total base + blob fees burned in the block.
    // Part of the header hash at LStar, so it must survive the getPayload →
    // newPayload round-trip or a producer's own LStar block fails its block-hash
    // check on import. `None` for pre-LStar payloads (skipped in serialization).
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "serde_utils::u64::hex_str_opt",
        default
    )]
    pub burned_fees: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct EncodedTransaction(pub Bytes);

impl<'de> Deserialize<'de> for EncodedTransaction {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(EncodedTransaction(serde_utils::bytes::deserialize(
            deserializer,
        )?))
    }
}

impl Serialize for EncodedTransaction {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serde_utils::bytes::serialize(&self.0, serializer)
    }
}

impl EncodedTransaction {
    /// Based on [EIP-2718]
    /// Transactions can be encoded in the following formats:
    /// A) `TransactionType || Transaction` (Where Transaction type is an 8-bit number between 0 and 0x7f, and Transaction is an rlp encoded transaction of type TransactionType)
    /// B) `LegacyTransaction` (An rlp encoded LegacyTransaction)
    #[cfg(test)]
    fn decode(&self) -> Result<Transaction, RLPDecodeError> {
        Transaction::decode_canonical(self.0.as_ref())
    }

    fn encode(tx: &Transaction) -> Self {
        Self(Bytes::from(tx.encode_canonical_to_vec()))
    }
}

/// Payloads with fewer transactions are decoded, and their transactions root hashed,
/// on the calling thread: below this, handing the work to the pool costs more than
/// spreading it saves.
pub(crate) const MIN_TRANSACTIONS_FOR_PAYLOAD_POOL: usize = 32;

/// Maximum threads in the payload pool. Block execution and the block warmer start as
/// soon as a payload is decoded, and idle rayon workers keep spinning briefly before
/// sleeping, so capping by `effective_fast_cpus().clamp(1, 8)` scales decoding and
/// transactions-root hashing across P-cores without oversubscribing hybrid CPUs.
const PAYLOAD_POOL_MAX_THREADS: usize = 8;

/// The pool that decodes engine payloads' transactions and hashes their transactions
/// tries, built on first use.
///
/// Not rayon's global pool: [`ExecutionPayload::into_block`] runs on a tokio worker
/// (the engine API handler), and a caller outside a pool blocks until one of its
/// workers takes the job. The global pool can stay busy for tens of minutes (the
/// post-snap-sync storage trie validation keeps every worker busy), and tokio workers
/// blocked behind it stopped the node's RPC. On its own pool a payload waits only for
/// itself.
///
/// `None` if the pool cannot be built; payloads are then decoded and hashed on the
/// calling thread.
fn payload_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: std::sync::OnceLock<Option<rayon::ThreadPool>> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let threads =
            ethrex_common::utils::effective_fast_cpus().clamp(1, PAYLOAD_POOL_MAX_THREADS);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|index| format!("engine-payload-{index}"))
            .build()
            .ok()
    })
    .as_ref()
}

fn hash_decoded_transaction_leaf(
    index: usize,
    raw: &[u8],
    tx: &Transaction,
    trie: &OrderedTrie,
    leaf_buf: &mut Vec<u8>,
    crypto: &ethrex_crypto::NativeCrypto,
) -> NodeHash {
    // Standard L1 transaction decoders strictly reject non-canonical RLP, so `raw` is already
    // byte-identical to `tx.encode_canonical_to_vec()`. Avoid re-encoding every transaction on
    // the `engine_newPayload` hot path, while keeping `with_canonical_bytes` for newer/L2 types.
    let use_raw_canonical = matches!(
        tx,
        Transaction::LegacyTransaction(_)
            | Transaction::EIP2930Transaction(_)
            | Transaction::EIP1559Transaction(_)
            | Transaction::EIP4844Transaction(_)
            | Transaction::EIP7702Transaction(_)
    );
    if use_raw_canonical {
        debug_assert_eq!(tx.encode_canonical_to_vec().as_slice(), raw);
        trie.leaf_hash_into(index, raw, leaf_buf, crypto)
    } else {
        tx.with_canonical_bytes(|canonical| trie.leaf_hash_into(index, canonical, leaf_buf, crypto))
    }
}

/// Decodes a payload's transactions and computes their transactions root.
///
/// Both run before the block can be executed. On the payload pool, each task decodes a
/// transaction, hashes its canonical bytes directly into a worker-local scratch buffer to
/// compute its ordered-trie leaf hash, seeds the transaction's cached hash, and probes the
/// process-level signer cache (zero ECDSA work). A payload that fails to decode reports its
/// first undecodable transaction, as decoding them in order does.
fn decode_transactions_with_root(
    encoded_transactions: &[EncodedTransaction],
) -> Result<(Vec<DecodedTransaction>, H256), RLPDecodeError> {
    let crypto = &ethrex_crypto::NativeCrypto;
    let pool = match payload_pool() {
        Some(pool) if encoded_transactions.len() >= MIN_TRANSACTIONS_FOR_PAYLOAD_POOL => pool,
        _ => {
            let trie = OrderedTrie::new(encoded_transactions.len());
            let mut transactions = Vec::with_capacity(encoded_transactions.len());
            let mut leaf_hashes = Vec::with_capacity(encoded_transactions.len());
            let mut leaf_buf = Vec::with_capacity(1024);
            for (index, encoded_tx) in encoded_transactions.iter().enumerate() {
                let decoded_tx =
                    DecodedTransaction::decode_canonical(encoded_tx.0.as_ref(), crypto)?;
                let leaf_hash = hash_decoded_transaction_leaf(
                    index,
                    encoded_tx.0.as_ref(),
                    decoded_tx.tx(),
                    &trie,
                    &mut leaf_buf,
                    crypto,
                );
                leaf_hashes.push(leaf_hash);
                transactions.push(decoded_tx);
            }
            let transactions_root = trie.root(&leaf_hashes, crypto);
            return Ok((transactions, transactions_root));
        }
    };
    let trie = OrderedTrie::new(encoded_transactions.len());
    let decoded: Vec<Result<(DecodedTransaction, NodeHash), RLPDecodeError>> = pool.install(|| {
        encoded_transactions
            .par_iter()
            .enumerate()
            .map_init(
                || Vec::with_capacity(2048),
                |leaf_buf, (index, encoded_tx)| {
                    let decoded_tx =
                        DecodedTransaction::decode_canonical(encoded_tx.0.as_ref(), crypto)?;
                    let leaf_hash = hash_decoded_transaction_leaf(
                        index,
                        encoded_tx.0.as_ref(),
                        decoded_tx.tx(),
                        &trie,
                        leaf_buf,
                        crypto,
                    );
                    Ok((decoded_tx, leaf_hash))
                },
            )
            .collect()
    });
    let mut transactions = Vec::with_capacity(decoded.len());
    let mut leaf_hashes = Vec::with_capacity(decoded.len());
    for decoded_tx in decoded {
        let (tx, leaf_hash) = decoded_tx?;
        transactions.push(tx);
        leaf_hashes.push(leaf_hash);
    }
    Ok((transactions, trie.root(&leaf_hashes, crypto)))
}

/// Error produced when hex-decoding and RLP-decoding borrowed transaction strings in a
/// single parallel pass.
///
/// Matches the two-stage serde + RLP error mapping of [`ExecutionPayload`]: any hex
/// decode failure maps to JSON-RPC `-32602` (`WrongParam("payload")`) and takes
/// precedence over RLP decode failures (which map to `PayloadStatus::INVALID`).
#[derive(Debug)]
pub(crate) enum TxDecodeError {
    BadHex,
    BadRlp(RLPDecodeError),
}

/// Deserializes a JSON array of strings, borrowing each unescaped element directly from
/// the input buffer (`Cow::Borrowed`) and only allocating (`Cow::Owned`) when an element
/// contains JSON escapes.
///
/// A bare `#[serde(borrow)] Vec<Cow<'a, str>>` does NOT borrow elements because serde's
/// default `Deserialize` impl for `Cow<'de, str>` uses `deserialize_string`, which copies
/// into an owned `String`. Using a per-element `visit_borrowed_str` visitor avoids every
/// per-transaction heap allocation on the `engine_newPayloadV3/V4` hot path.
fn deserialize_borrowed_str_vec<'de, D>(deserializer: D) -> Result<Vec<Cow<'de, str>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct BorrowedCowStr<'a>(Cow<'a, str>);

    impl<'de> Deserialize<'de> for BorrowedCowStr<'de> {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            struct CowStrVisitor;

            impl<'de> serde::de::Visitor<'de> for CowStrVisitor {
                type Value = BorrowedCowStr<'de>;

                fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                    formatter.write_str("a string")
                }

                fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E>
                where
                    E: serde::de::Error,
                {
                    Ok(BorrowedCowStr(Cow::Borrowed(v)))
                }

                fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
                where
                    E: serde::de::Error,
                {
                    Ok(BorrowedCowStr(Cow::Owned(v.to_owned())))
                }

                fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
                where
                    E: serde::de::Error,
                {
                    Ok(BorrowedCowStr(Cow::Owned(v)))
                }
            }

            deserializer.deserialize_str(CowStrVisitor)
        }
    }

    struct BorrowedStrVecVisitor;

    impl<'de> serde::de::Visitor<'de> for BorrowedStrVecVisitor {
        type Value = Vec<Cow<'de, str>>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a sequence of hex strings")
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
            while let Some(BorrowedCowStr(s)) = seq.next_element()? {
                out.push(s);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_seq(BorrowedStrVecVisitor)
}

/// Borrowing counterpart of [`ExecutionPayload`] for the Auth-RPC `engine_newPayloadV3/V4`
/// fast path.
///
/// Transaction strings are borrowed directly from the raw JSON request body without
/// per-transaction heap allocations or upfront single-threaded hex decoding; hex decode,
/// RLP decode, tx-hash seeding, signer-cache lookup, and ordered-trie leaf hashing all
/// execute together in parallel on [`payload_pool`].
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BorrowedExecutionPayload<'a> {
    pub(crate) parent_hash: H256,
    pub(crate) fee_recipient: Address,
    pub(crate) state_root: H256,
    pub(crate) receipts_root: H256,
    pub(crate) logs_bloom: Bloom,
    pub(crate) prev_randao: H256,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub(crate) block_number: u64,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub(crate) gas_limit: u64,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub(crate) gas_used: u64,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub(crate) timestamp: u64,
    #[serde(with = "serde_utils::bytes")]
    pub(crate) extra_data: Bytes,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub(crate) base_fee_per_gas: u64,
    pub(crate) block_hash: H256,
    #[serde(borrow, deserialize_with = "deserialize_borrowed_str_vec")]
    pub(crate) transactions: Vec<Cow<'a, str>>,
    #[serde(default)]
    pub(crate) withdrawals: Option<Vec<Withdrawal>>,
    #[serde(with = "serde_utils::u64::hex_str_opt", default)]
    pub(crate) blob_gas_used: Option<u64>,
    #[serde(with = "serde_utils::u64::hex_str_opt", default)]
    pub(crate) excess_blob_gas: Option<u64>,
    #[serde(with = "serde_utils::u64::hex_str_opt", default)]
    pub(crate) slot_number: Option<u64>,
    #[serde(with = "serde_utils::block_access_list::rlp_str_opt", default)]
    pub(crate) block_access_list: Option<BlockAccessList>,
    #[serde(with = "serde_utils::u64::hex_str_opt", default)]
    pub(crate) burned_fees: Option<u64>,
}

/// [`BorrowedExecutionPayload`] for `engine_newPayloadV5`, with the block access list kept
/// as the hex text it arrived as: the header commits to exactly the bytes that text
/// encodes, so they are hashed as received and decoded only once, by the caller.
///
/// A list given as `null` reads as absent, and one written with JSON escapes fails to
/// deserialize; both are left to the request's standard handling.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BorrowedExecutionPayloadV5<'a> {
    pub(crate) parent_hash: H256,
    pub(crate) fee_recipient: Address,
    pub(crate) state_root: H256,
    pub(crate) receipts_root: H256,
    pub(crate) logs_bloom: Bloom,
    pub(crate) prev_randao: H256,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub(crate) block_number: u64,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub(crate) gas_limit: u64,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub(crate) gas_used: u64,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub(crate) timestamp: u64,
    #[serde(with = "serde_utils::bytes")]
    pub(crate) extra_data: Bytes,
    #[serde(with = "serde_utils::u64::hex_str")]
    pub(crate) base_fee_per_gas: u64,
    pub(crate) block_hash: H256,
    #[serde(borrow, deserialize_with = "deserialize_borrowed_str_vec")]
    pub(crate) transactions: Vec<Cow<'a, str>>,
    #[serde(default)]
    pub(crate) withdrawals: Option<Vec<Withdrawal>>,
    #[serde(with = "serde_utils::u64::hex_str_opt", default)]
    pub(crate) blob_gas_used: Option<u64>,
    #[serde(with = "serde_utils::u64::hex_str_opt", default)]
    pub(crate) excess_blob_gas: Option<u64>,
    #[serde(with = "serde_utils::u64::hex_str_opt", default)]
    pub(crate) slot_number: Option<u64>,
    #[serde(borrow, default)]
    pub(crate) block_access_list: Option<&'a str>,
    #[serde(with = "serde_utils::u64::hex_str_opt", default)]
    pub(crate) burned_fees: Option<u64>,
}

impl<'a> BorrowedExecutionPayloadV5<'a> {
    /// Splits off the block access list text, leaving the rest of the payload as a
    /// [`BorrowedExecutionPayload`] without one.
    pub(crate) fn split_block_access_list(self) -> (BorrowedExecutionPayload<'a>, Option<&'a str>) {
        let payload = BorrowedExecutionPayload {
            parent_hash: self.parent_hash,
            fee_recipient: self.fee_recipient,
            state_root: self.state_root,
            receipts_root: self.receipts_root,
            logs_bloom: self.logs_bloom,
            prev_randao: self.prev_randao,
            block_number: self.block_number,
            gas_limit: self.gas_limit,
            gas_used: self.gas_used,
            timestamp: self.timestamp,
            extra_data: self.extra_data,
            base_fee_per_gas: self.base_fee_per_gas,
            block_hash: self.block_hash,
            transactions: self.transactions,
            withdrawals: self.withdrawals,
            blob_gas_used: self.blob_gas_used,
            excess_blob_gas: self.excess_blob_gas,
            slot_number: self.slot_number,
            block_access_list: None,
            burned_fees: self.burned_fees,
        };
        (payload, self.block_access_list)
    }
}

/// Decodes borrowed hex transaction strings and computes their transactions root in one
/// pass, reusing per-worker scratch buffers for both hex decode and trie leaf encoding.
pub(crate) fn decode_hex_transactions_with_root(
    hex_transactions: &[Cow<'_, str>],
) -> Result<(Vec<DecodedTransaction>, H256), TxDecodeError> {
    let crypto = &ethrex_crypto::NativeCrypto;
    let pool = match payload_pool() {
        Some(pool) if hex_transactions.len() >= MIN_TRANSACTIONS_FOR_PAYLOAD_POOL => pool,
        _ => {
            let trie = OrderedTrie::new(hex_transactions.len());
            let mut transactions = Vec::with_capacity(hex_transactions.len());
            let mut leaf_hashes = Vec::with_capacity(hex_transactions.len());
            let mut hex_buf = Vec::with_capacity(1024);
            let mut leaf_buf = Vec::with_capacity(1024);
            let mut first_rlp_err: Option<RLPDecodeError> = None;
            for (index, tx_hex) in hex_transactions.iter().enumerate() {
                if serde_utils::decode_hex_into(tx_hex.as_ref(), &mut hex_buf).is_err() {
                    return Err(TxDecodeError::BadHex);
                }
                if first_rlp_err.is_some() {
                    // Keep validating remaining hex strings so any BadHex error still
                    // takes precedence over BadRlp (matching serde-before-RLP order).
                    continue;
                }
                match DecodedTransaction::decode_canonical(hex_buf.as_slice(), crypto) {
                    Ok(decoded_tx) => {
                        let leaf_hash = hash_decoded_transaction_leaf(
                            index,
                            hex_buf.as_slice(),
                            decoded_tx.tx(),
                            &trie,
                            &mut leaf_buf,
                            crypto,
                        );
                        leaf_hashes.push(leaf_hash);
                        transactions.push(decoded_tx);
                    }
                    Err(err) => {
                        first_rlp_err = Some(err);
                    }
                }
            }
            if let Some(err) = first_rlp_err {
                return Err(TxDecodeError::BadRlp(err));
            }
            return Ok((transactions, trie.root(&leaf_hashes, crypto)));
        }
    };

    let trie = OrderedTrie::new(hex_transactions.len());
    let decoded: Vec<Result<(DecodedTransaction, NodeHash), TxDecodeError>> = pool.install(|| {
        hex_transactions
            .par_iter()
            .enumerate()
            .map_init(
                || (Vec::with_capacity(2048), Vec::with_capacity(2048)),
                |(hex_buf, leaf_buf), (index, tx_hex)| {
                    serde_utils::decode_hex_into(tx_hex.as_ref(), hex_buf)
                        .map_err(|_| TxDecodeError::BadHex)?;
                    let decoded_tx =
                        DecodedTransaction::decode_canonical(hex_buf.as_slice(), crypto)
                            .map_err(TxDecodeError::BadRlp)?;
                    let leaf_hash = hash_decoded_transaction_leaf(
                        index,
                        hex_buf.as_slice(),
                        decoded_tx.tx(),
                        &trie,
                        leaf_buf,
                        crypto,
                    );
                    Ok((decoded_tx, leaf_hash))
                },
            )
            .collect()
    });

    // Preserve exact error precedence: any BadHex across the entire payload fails with
    // -32602 (WrongParam("payload")) before any BadRlp reports PayloadStatus::INVALID.
    if decoded
        .iter()
        .any(|res| matches!(res, Err(TxDecodeError::BadHex)))
    {
        return Err(TxDecodeError::BadHex);
    }

    let mut transactions = Vec::with_capacity(decoded.len());
    let mut leaf_hashes = Vec::with_capacity(decoded.len());
    for decoded_tx in decoded {
        let (tx, leaf_hash) = decoded_tx?;
        transactions.push(tx);
        leaf_hashes.push(leaf_hash);
    }
    Ok((transactions, trie.root(&leaf_hashes, crypto)))
}

impl BorrowedExecutionPayload<'_> {
    /// Builds a sealed immutable [`DecodedBlock`] from already-decoded transactions and root,
    /// moving header/body fields out without cloning.
    pub(crate) fn into_decoded_block_with_transactions(
        self,
        transactions: Vec<DecodedTransaction>,
        transactions_root: H256,
        parent_beacon_block_root: Option<H256>,
        requests_hash: Option<H256>,
        block_access_list_hash: Option<H256>,
    ) -> DecodedBlock {
        let withdrawals = self.withdrawals;
        let header = BlockHeader {
            parent_hash: self.parent_hash,
            ommers_hash: *DEFAULT_OMMERS_HASH,
            coinbase: self.fee_recipient,
            state_root: self.state_root,
            transactions_root,
            receipts_root: self.receipts_root,
            logs_bloom: self.logs_bloom,
            difficulty: 0.into(),
            number: self.block_number,
            gas_limit: self.gas_limit,
            gas_used: self.gas_used,
            timestamp: self.timestamp,
            extra_data: self.extra_data,
            prev_randao: self.prev_randao,
            nonce: 0,
            base_fee_per_gas: Some(self.base_fee_per_gas),
            withdrawals_root: withdrawals
                .as_ref()
                .map(|w| compute_withdrawals_root(w, &ethrex_crypto::NativeCrypto)),
            blob_gas_used: self.blob_gas_used,
            excess_blob_gas: self.excess_blob_gas,
            parent_beacon_block_root,
            requests_hash,
            slot_number: self.slot_number,
            block_access_list_hash,
            burned_fees: self.burned_fees,
            ..Default::default()
        };

        DecodedBlock::new(header, transactions, vec![], withdrawals)
    }
}

impl ExecutionPayload {
    /// Converts an `ExecutionPayload` into a block (aka a BlockHeader and BlockBody)
    /// using the parentBeaconBlockRoot received along with the payload in the rpc call `engine_newPayloadV2/V3`
    pub fn into_block(
        self,
        parent_beacon_block_root: Option<H256>,
        requests_hash: Option<H256>,
        block_access_list_hash: Option<H256>,
    ) -> Result<Block, RLPDecodeError> {
        let (transactions, transactions_root) = decode_transactions_with_root(&self.transactions)?;
        let withdrawals = self.withdrawals;
        let header = BlockHeader {
            parent_hash: self.parent_hash,
            ommers_hash: *DEFAULT_OMMERS_HASH,
            coinbase: self.fee_recipient,
            state_root: self.state_root,
            transactions_root,
            receipts_root: self.receipts_root,
            logs_bloom: self.logs_bloom,
            difficulty: 0.into(),
            number: self.block_number,
            gas_limit: self.gas_limit,
            gas_used: self.gas_used,
            timestamp: self.timestamp,
            extra_data: self.extra_data,
            prev_randao: self.prev_randao,
            nonce: 0,
            base_fee_per_gas: Some(self.base_fee_per_gas),
            withdrawals_root: withdrawals
                .as_ref()
                .map(|w| compute_withdrawals_root(w, &ethrex_crypto::NativeCrypto)),
            blob_gas_used: self.blob_gas_used,
            excess_blob_gas: self.excess_blob_gas,
            parent_beacon_block_root,
            // TODO: set the value properly
            requests_hash,
            slot_number: self.slot_number,
            block_access_list_hash,
            burned_fees: self.burned_fees,
            ..Default::default()
        };

        Ok(DecodedBlock::new(header, transactions, vec![], withdrawals).into_block())
    }

    /// Borrowing variant of [`Self::into_block`] that avoids cloning `transactions` and
    /// `block_access_list` when the caller retains the payload.
    pub fn to_block(
        &self,
        parent_beacon_block_root: Option<H256>,
        requests_hash: Option<H256>,
        block_access_list_hash: Option<H256>,
    ) -> Result<Block, RLPDecodeError> {
        self.to_decoded_block(
            parent_beacon_block_root,
            requests_hash,
            block_access_list_hash,
        )
        .map(DecodedBlock::into_block)
    }

    /// Like [`Self::to_block`], returning a sealed immutable [`DecodedBlock`] that preserves
    /// decode-time verified transaction hashes for block-scoped import consumers.
    pub(crate) fn to_decoded_block(
        &self,
        parent_beacon_block_root: Option<H256>,
        requests_hash: Option<H256>,
        block_access_list_hash: Option<H256>,
    ) -> Result<DecodedBlock, RLPDecodeError> {
        let (transactions, transactions_root) = decode_transactions_with_root(&self.transactions)?;
        let withdrawals = self.withdrawals.clone();
        let header = BlockHeader {
            parent_hash: self.parent_hash,
            ommers_hash: *DEFAULT_OMMERS_HASH,
            coinbase: self.fee_recipient,
            state_root: self.state_root,
            transactions_root,
            receipts_root: self.receipts_root,
            logs_bloom: self.logs_bloom,
            difficulty: 0.into(),
            number: self.block_number,
            gas_limit: self.gas_limit,
            gas_used: self.gas_used,
            timestamp: self.timestamp,
            extra_data: self.extra_data.clone(),
            prev_randao: self.prev_randao,
            nonce: 0,
            base_fee_per_gas: Some(self.base_fee_per_gas),
            withdrawals_root: withdrawals
                .as_ref()
                .map(|w| compute_withdrawals_root(w, &ethrex_crypto::NativeCrypto)),
            blob_gas_used: self.blob_gas_used,
            excess_blob_gas: self.excess_blob_gas,
            parent_beacon_block_root,
            requests_hash,
            slot_number: self.slot_number,
            block_access_list_hash,
            burned_fees: self.burned_fees,
            ..Default::default()
        };

        Ok(DecodedBlock::new(header, transactions, vec![], withdrawals))
    }

    pub fn from_block(block: Block, block_access_list: Option<BlockAccessList>) -> Self {
        Self {
            parent_hash: block.header.parent_hash,
            fee_recipient: block.header.coinbase,
            state_root: block.header.state_root,
            receipts_root: block.header.receipts_root,
            logs_bloom: block.header.logs_bloom,
            prev_randao: block.header.prev_randao,
            block_number: block.header.number,
            gas_limit: block.header.gas_limit,
            gas_used: block.header.gas_used,
            timestamp: block.header.timestamp,
            extra_data: block.header.extra_data.clone(),
            base_fee_per_gas: block.header.base_fee_per_gas.unwrap_or_default(),
            block_hash: block.hash(),
            transactions: block
                .body
                .transactions
                .iter()
                .map(EncodedTransaction::encode)
                .collect(),
            withdrawals: block.body.withdrawals,
            blob_gas_used: block.header.blob_gas_used,
            excess_blob_gas: block.header.excess_blob_gas,
            slot_number: block.header.slot_number,
            block_access_list,
            burned_fees: block.header.burned_fees,
        }
    }

    /// A copy without the block access list, for rebuilding the block: `into_block`
    /// takes the list's hash, not the list. Transactions are reference counted, so this
    /// is cheap where a block access list can be large.
    pub(crate) fn clone_without_block_access_list(&self) -> Self {
        Self {
            parent_hash: self.parent_hash,
            fee_recipient: self.fee_recipient,
            state_root: self.state_root,
            receipts_root: self.receipts_root,
            logs_bloom: self.logs_bloom,
            prev_randao: self.prev_randao,
            block_number: self.block_number,
            gas_limit: self.gas_limit,
            gas_used: self.gas_used,
            timestamp: self.timestamp,
            extra_data: self.extra_data.clone(),
            base_fee_per_gas: self.base_fee_per_gas,
            block_hash: self.block_hash,
            transactions: self.transactions.clone(),
            withdrawals: self.withdrawals.clone(),
            blob_gas_used: self.blob_gas_used,
            excess_blob_gas: self.excess_blob_gas,
            slot_number: self.slot_number,
            block_access_list: None,
            burned_fees: self.burned_fees,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PayloadStatus {
    pub status: PayloadValidationStatus,
    pub latest_valid_hash: Option<H256>,
    pub validation_error: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_hex_bytes"
    )]
    pub witness: Option<Bytes>,
}

/// A [`PayloadStatus`] written with its keys in alphabetical order, the order a JSON tree
/// (`serde_json::Value`) writes an object's keys in. Its bytes are the ones the status gets
/// when turned into such a tree first, without the tree being built.
pub(crate) struct PayloadStatusSortedKeys<'a>(pub &'a PayloadStatus);

impl Serialize for PayloadStatusSortedKeys<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        /// The witness as [`PayloadStatus`] writes it.
        struct Witness<'a>(&'a Option<Bytes>);

        impl Serialize for Witness<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                optional_hex_bytes::serialize(self.0, serializer)
            }
        }

        let status = self.0;
        let fields = if status.witness.is_some() { 4 } else { 3 };
        let mut object = serializer.serialize_struct("PayloadStatus", fields)?;
        object.serialize_field("latestValidHash", &status.latest_valid_hash)?;
        object.serialize_field("status", &status.status)?;
        object.serialize_field("validationError", &status.validation_error)?;
        if status.witness.is_some() {
            object.serialize_field("witness", &Witness(&status.witness))?;
        }
        object.end()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
pub enum PayloadValidationStatus {
    Valid,
    Invalid,
    Syncing,
    Accepted,
}

impl PayloadStatus {
    // Convenience methods to create payload status

    pub fn invalid_with(latest_valid_hash: H256, error: String) -> Self {
        PayloadStatus {
            status: PayloadValidationStatus::Invalid,
            latest_valid_hash: Some(latest_valid_hash),
            validation_error: Some(error),
            witness: None,
        }
    }

    /// Creates a PayloadStatus with invalid status and error message
    pub fn invalid_with_err(error: &str) -> Self {
        PayloadStatus {
            status: PayloadValidationStatus::Invalid,
            latest_valid_hash: None,
            validation_error: Some(error.to_string()),
            witness: None,
        }
    }

    /// Creates a PayloadStatus with invalid status and latest valid hash
    pub fn invalid_with_hash(hash: BlockHash) -> Self {
        PayloadStatus {
            status: PayloadValidationStatus::Invalid,
            latest_valid_hash: Some(hash),
            validation_error: None,
            witness: None,
        }
    }

    /// Creates a PayloadStatus with syncing status and no other info
    pub fn syncing() -> Self {
        PayloadStatus {
            status: PayloadValidationStatus::Syncing,
            latest_valid_hash: None,
            validation_error: None,
            witness: None,
        }
    }

    /// Creates a PayloadStatus with valid status and latest valid hash
    pub fn valid_with_hash(hash: BlockHash) -> Self {
        PayloadStatus {
            status: PayloadValidationStatus::Valid,
            latest_valid_hash: Some(hash),
            validation_error: None,
            witness: None,
        }
    }
    /// Creates a PayloadStatus with valid status and latest valid hash
    pub fn valid() -> Self {
        PayloadStatus {
            status: PayloadValidationStatus::Valid,
            latest_valid_hash: None,
            validation_error: None,
            witness: None,
        }
    }

    /// Creates a PayloadStatus with `ACCEPTED` status. Used by the deep-reorg
    /// path when a payload's parent state is not currently
    /// materialized: the block is stored but execution is deferred until a
    /// later forkchoiceUpdated drives the deep-reorg apply.
    pub fn accepted() -> Self {
        PayloadStatus {
            status: PayloadValidationStatus::Accepted,
            latest_valid_hash: None,
            validation_error: None,
            witness: None,
        }
    }
}

mod optional_hex_bytes {
    use bytes::Bytes;
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

    pub fn serialize<S>(value: &Option<Bytes>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let hex = value
            .as_ref()
            .map(|bytes| format!("0x{}", hex::encode(bytes)));
        Option::<String>::serialize(&hex, serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<Bytes>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Option::<String>::deserialize(deserializer)?;
        match value {
            Some(value) if !value.is_empty() => hex::decode(value.trim_start_matches("0x"))
                .map(Bytes::from)
                .map(Some)
                .map_err(|error| D::Error::custom(error.to_string())),
            _ => Ok(None),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionPayloadBody {
    pub transactions: Vec<EncodedTransaction>,
    pub withdrawals: Option<Vec<Withdrawal>>,
}

impl From<BlockBody> for ExecutionPayloadBody {
    fn from(body: BlockBody) -> Self {
        Self {
            transactions: body
                .transactions
                .iter()
                .map(EncodedTransaction::encode)
                .collect(),
            withdrawals: body.withdrawals,
        }
    }
}

/// ExecutionPayloadBody V2 - includes Block Access List for EIP-7928
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionPayloadBodyV2 {
    pub transactions: Vec<EncodedTransaction>,
    pub withdrawals: Option<Vec<Withdrawal>>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "serde_utils::block_access_list::rlp_str_opt",
        default
    )]
    pub block_access_list: Option<BlockAccessList>,
}

impl ExecutionPayloadBodyV2 {
    pub fn from_body_with_bal(body: BlockBody, bal: Option<BlockAccessList>) -> Self {
        Self {
            transactions: body
                .transactions
                .iter()
                .map(EncodedTransaction::encode)
                .collect(),
            withdrawals: body.withdrawals,
            block_access_list: bal,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionPayloadResponse {
    pub execution_payload: ExecutionPayload,
    // Total fees consumed by the block (fees paid)
    pub block_value: U256,
    pub blobs_bundle: Option<BlobsBundle>,
    pub should_override_builder: Option<bool>, // TODO: look into this
    pub execution_requests: Option<Vec<EncodedRequests>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionPayloadResponseV2 {
    pub execution_payload: ExecutionPayload,
    // Total fees consumed by the block (fees paid)
    pub block_value: U256,
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn deserialize_payload_into_block() {
        // Payload extracted from running kurtosis, only some transactions are included to reduce it's size.
        let json = r#"{"baseFeePerGas":"0x342770c0","blobGasUsed":"0x0","blockHash":"0x4029a2342bb6d54db91457bc8e442be22b3481df8edea24cc721f9d0649f65be","blockNumber":"0x1","excessBlobGas":"0x0","extraData":"0xd883010e06846765746888676f312e32322e34856c696e7578","feeRecipient":"0x8943545177806ed17b9f23f0a21ee5948ecaa776","gasLimit":"0x17dd79d","gasUsed":"0x401640","logsBloom":"0x00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000","parentHash":"0x2971eefd1f71f3548728cad87c16cc91b979ef035054828c59a02e49ae300a84","prevRandao":"0x2971eefd1f71f3548728cad87c16cc91b979ef035054828c59a02e49ae300a84","receiptsRoot":"0x0185e8473b81c3a504c4919249a94a94965a2f61c06367ee6ffb88cb7a3ef02b","stateRoot":"0x0eb8fd0af53174e65bb660d0904e5016425a713d8f11c767c26148b526fc05f3","timestamp":"0x66846fb2","transactions":["0xf86d80843baa0c4082f618946177843db3138ae69679a54b95cf345ed759450d870aa87bee538000808360306ba0151ccc02146b9b11adf516e6787b59acae3e76544fdcd75e77e67c6b598ce65da064c5dd5aae2fbb535830ebbdad0234975cd7ece3562013b63ea18cc0df6c97d4","0xf86d01843baa0c4082f61894687704db07e902e9a8b3754031d168d46e3d586e870aa87bee538000808360306ba0f6c479c3e9135a61d7cca17b7354ddc311cda2d8df265d0378f940bdefd62b54a077786891b0b6bcd438d8c24d00fa6628bc2f1caa554f9dec0a96daa4f40eb0d7","0xf86d02843baa0c4082f6189415e6a5a2e131dd5467fa1ff3acd104f45ee5940b870aa87bee538000808360306ca084469ec8ee41e9104cbe3ad7e7fe4225de86076dd2783749b099a4d155900305a07e64e8848c692f0fc251e78e6f3c388eb303349f3e247481366517c2a5ae2d89","0xf86d03843baa0c4082f6189480c4c7125967139acaa931ee984a9db4100e0f3b870aa87bee538000808360306ba021d2d8a35b8da03d7e0b494f71c9ed1c28a195b94c298407b81d65163a79fbdaa024a9bfcf5bbe75ba35130fa784ab88cd21c12c4e7daf3464de91bc1ed07d1bf6","0xf86d04843baa0c4082f61894d08a63244fcd28b0aec5075052cdce31ba04fead870aa87bee538000808360306ca07ee42fee5e426595056ad406aa65a3c7adb1d3d77279f56ebe2410bcf5118b2ca07b8a0e1d21578e9043a7331f60bafc71d15788d1a2d70d00b3c46e0856ff56d2","0xf86d05843baa0c4082f618940b06ef8be65fcda88f2dbae5813480f997ee8e35870aa87bee538000808360306ba0620669c8d6a781d3131bca874152bf833622af0edcd2247eab1b086875d5242ba01632353388f46946b5ce037130e92128e5837fe35d6c7de2b9e56a0f8cc1f5e6", "0x02f8ef83301824048413f157f8842daf517a830186a094000000000000000000000000000000000000000080b8807a0a600060a0553db8600060c855c77fb29ecd7661d8aefe101a0db652a728af0fded622ff55d019b545d03a7532932a60ad52604260cd5360bf60ce53609460cf53603e60d05360f560d153bc596000609e55600060c6556000601f556000609155535660556057536055605853606e60595360e7605a5360d0605b5360eb60c080a03acb03b1fc20507bc66210f7e18ff5af65038fb22c626ae488ad9513d9b6debca05d38459e9d2a221eb345b0c2761b719b313d062ff1ea3d10cf5b8762c44385a6"],"withdrawals":[]}"#;
        let payload: ExecutionPayload = serde_json::from_str(json).unwrap();
        assert!(payload.into_block(Some(H256::zero()), None, None).is_ok());
    }

    /// Transactions of every type a payload carries on L1, with data sizes that vary
    /// with `index` so the trie's leaves differ in size like a real block's.
    fn sample_transaction(index: usize) -> Transaction {
        use ethrex_common::types::{
            AuthorizationTuple, EIP1559Transaction, EIP2930Transaction, EIP4844Transaction,
            EIP7702Transaction, LegacyTransaction, TxKind,
        };
        let to = Address::repeat_byte(0x11);
        let nonce = index as u64;
        let data = Bytes::from(vec![(index % 251) as u8; (index * 53) % 900]);
        let access_list = vec![(to, vec![H256::repeat_byte(3), H256::zero()])];
        let r = U256::from_big_endian(&[0x7f; 32]);
        let s = U256::from(0x1234_5678u64 + nonce);
        match index % 5 {
            0 => Transaction::LegacyTransaction(LegacyTransaction {
                nonce,
                gas_price: U256::from(1_000_000_000u64),
                gas: 21_000,
                to: TxKind::Call(to),
                value: U256::from(nonce),
                data,
                v: U256::from(37u64),
                r,
                s,
                ..Default::default()
            }),
            1 => Transaction::EIP2930Transaction(EIP2930Transaction {
                chain_id: 1,
                nonce,
                gas_price: U256::from(7u64),
                gas_limit: 50_000,
                to: TxKind::Create,
                data,
                access_list,
                signature_y_parity: U256::one(),
                signature_r: r,
                signature_s: s,
                ..Default::default()
            }),
            2 => Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce,
                max_priority_fee_per_gas: 2,
                max_fee_per_gas: 200,
                gas_limit: 100_000,
                to: TxKind::Call(to),
                value: U256::MAX,
                data,
                access_list,
                signature_r: r,
                signature_s: s,
                ..Default::default()
            }),
            3 => Transaction::EIP4844Transaction(EIP4844Transaction {
                chain_id: 1,
                nonce,
                max_priority_fee_per_gas: 2,
                max_fee_per_gas: 200,
                gas: 100_000,
                to,
                data,
                access_list,
                max_fee_per_blob_gas: U256::from(3u64),
                blob_versioned_hashes: vec![H256::repeat_byte(1)],
                signature_y_parity: U256::one(),
                signature_r: r,
                signature_s: s,
                ..Default::default()
            }),
            _ => Transaction::EIP7702Transaction(EIP7702Transaction {
                chain_id: 1,
                nonce,
                max_priority_fee_per_gas: 2,
                max_fee_per_gas: 200,
                gas_limit: 100_000,
                to,
                data,
                access_list,
                authorization_list: vec![AuthorizationTuple {
                    chain_id: U256::one(),
                    address: to,
                    nonce,
                    y_parity: U256::one(),
                    r_signature: r,
                    s_signature: s,
                }],
                signature_y_parity: U256::one(),
                signature_r: r,
                signature_s: s,
                ..Default::default()
            }),
        }
    }

    fn payload_with_transactions(count: usize) -> ExecutionPayload {
        let body = BlockBody {
            transactions: (0..count).map(sample_transaction).collect(),
            ommers: vec![],
            withdrawals: Some(vec![]),
        };
        ExecutionPayload::from_block(Block::new(BlockHeader::default(), body), None)
    }

    /// Decoding a payload's transactions and hashing their trie on the payload pool must
    /// build the same block as decoding them in order and computing the root with
    /// `compute_transactions_root`, on both sides of the pool threshold and past the 128
    /// and 256 index boundaries where the trie keys change length.
    #[test]
    fn into_block_matches_sequential_decoding_and_root() {
        for count in [
            0,
            1,
            MIN_TRANSACTIONS_FOR_PAYLOAD_POOL - 1,
            MIN_TRANSACTIONS_FOR_PAYLOAD_POOL,
            127,
            128,
            129,
            257,
            700,
        ] {
            let payload = payload_with_transactions(count);
            let sequential: Vec<Transaction> = payload
                .transactions
                .iter()
                .map(|encoded_tx| encoded_tx.decode().unwrap())
                .collect();
            let expected_root = ethrex_common::types::compute_transactions_root(
                &sequential,
                &ethrex_crypto::NativeCrypto,
            );
            let block = payload.into_block(None, None, None).unwrap();
            assert_eq!(block.body.transactions, sequential, "{count} transactions");
            assert_eq!(
                block.header.transactions_root, expected_root,
                "{count} transactions"
            );
        }
    }

    /// A payload with undecodable transactions is answered with the error of the first
    /// one, as when they are decoded in order, even though they are decoded in parallel.
    #[test]
    fn into_block_reports_the_first_undecodable_transaction() {
        let mut payload = payload_with_transactions(4 * MIN_TRANSACTIONS_FOR_PAYLOAD_POOL);
        // An unassigned type byte, then a typed transaction with a truncated body.
        payload.transactions[5] = EncodedTransaction(Bytes::from_static(&[0x05, 0xc0]));
        payload.transactions[40] = EncodedTransaction(Bytes::from_static(&[0x02, 0xc1]));
        let first_error = payload.transactions[5].decode().unwrap_err().to_string();
        assert_ne!(
            first_error,
            payload.transactions[40].decode().unwrap_err().to_string()
        );
        let error = payload.into_block(None, None, None).unwrap_err();
        assert_eq!(error.to_string(), first_error);
    }

    /// `into_block` runs on a tokio worker (the engine API handler builds the block
    /// there), so its parallel work must not wait behind other work on rayon's global
    /// pool, which can stay busy for tens of minutes (the post-snap-sync storage trie
    /// validation keeps every worker busy). A caller outside the pool blocks until a
    /// worker frees up, and once every tokio worker blocked like that the node stopped
    /// answering RPC.
    #[test]
    fn into_block_does_not_wait_on_a_busy_global_pool() {
        use std::sync::{
            Arc, Barrier,
            atomic::{AtomicBool, Ordering},
        };
        use std::time::Duration;

        let payload = payload_with_transactions(300);
        let workers = rayon::current_num_threads();
        let all_busy = Arc::new(Barrier::new(workers + 1));
        let release = Arc::new(AtomicBool::new(false));
        for _ in 0..workers {
            let (all_busy, release) = (all_busy.clone(), release.clone());
            rayon::spawn(move || {
                all_busy.wait();
                while !release.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
        }
        all_busy.wait();

        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(payload.into_block(None, None, None).is_ok());
        });
        let outcome = finished.recv_timeout(Duration::from_secs(5));
        release.store(true, Ordering::Relaxed);
        assert_eq!(
            outcome,
            Ok(true),
            "into_block waited on the busy global rayon pool"
        );
    }

    #[test]
    fn payload_status_omits_absent_witness() {
        let status = PayloadStatus::valid_with_hash(H256::zero());
        let json = serde_json::to_value(status).unwrap();

        assert!(json.get("witness").is_none());
    }

    #[test]
    fn payload_status_serializes_witness_as_hex() {
        let mut status = PayloadStatus::valid_with_hash(H256::zero());
        status.witness = Some(Bytes::from_static(&[0x12, 0x34]));

        let json = serde_json::to_value(status).unwrap();

        assert_eq!(json["witness"], "0x1234");
    }

    #[test]
    fn borrowed_execution_payload_borrows_unescaped_and_handles_escaped_txs() {
        let payload = payload_with_transactions(2);
        let raw = serde_json::to_string(&payload).unwrap();
        let borrowed: BorrowedExecutionPayload<'_> = serde_json::from_str(&raw).unwrap();
        assert_eq!(borrowed.transactions.len(), 2);
        assert!(
            borrowed
                .transactions
                .iter()
                .all(|tx| matches!(tx, Cow::Borrowed(_))),
            "unescaped transaction hex strings must borrow directly from the request body"
        );
        let (decoded_txs, decoded_root) =
            decode_hex_transactions_with_root(&borrowed.transactions).unwrap();
        let expected_block = payload.to_block(None, None, None).unwrap();
        assert_eq!(decoded_txs.len(), expected_block.body.transactions.len());
        assert_eq!(decoded_root, expected_block.header.transactions_root);

        // Escaped JSON string (`\u0030x...`) inside `transactions[0]` still deserializes via
        // Cow::Owned and decodes identically.
        let escaped = raw.replacen("\"transactions\":[\"0x", "\"transactions\":[\"\\u0030x", 1);
        assert_ne!(escaped, raw, "test must mutate transactions[0]");
        let borrowed_escaped: BorrowedExecutionPayload<'_> =
            serde_json::from_str(&escaped).unwrap();
        assert!(matches!(borrowed_escaped.transactions[0], Cow::Owned(_)));
        assert!(matches!(borrowed_escaped.transactions[1], Cow::Borrowed(_)));
        let (_, escaped_root) =
            decode_hex_transactions_with_root(&borrowed_escaped.transactions).unwrap();
        assert_eq!(escaped_root, expected_block.header.transactions_root);
    }

    /// The status written with sorted keys SHALL be byte for byte the status turned into
    /// a JSON tree and written, for every status, with and without each optional field.
    #[test]
    fn sorted_key_status_matches_the_json_tree() {
        let statuses = [
            PayloadValidationStatus::Valid,
            PayloadValidationStatus::Invalid,
            PayloadValidationStatus::Syncing,
            PayloadValidationStatus::Accepted,
        ];
        for status in statuses {
            for latest_valid_hash in [None, Some(H256::repeat_byte(0xab))] {
                for validation_error in [None, Some("bad \"block\"\n\u{1}é".to_string())] {
                    for witness in [None, Some(Bytes::new()), Some(Bytes::from_static(&[1, 2]))] {
                        let payload_status = PayloadStatus {
                            status: status.clone(),
                            latest_valid_hash,
                            validation_error: validation_error.clone(),
                            witness,
                        };
                        let tree = serde_json::to_value(&payload_status).unwrap();
                        assert_eq!(
                            serde_json::to_vec(&PayloadStatusSortedKeys(&payload_status)).unwrap(),
                            serde_json::to_vec(&tree).unwrap(),
                            "{tree}"
                        );
                    }
                }
            }
        }
    }
}
