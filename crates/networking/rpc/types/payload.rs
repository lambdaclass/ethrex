use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use ethrex_rlp::error::RLPDecodeError;
use ethrex_trie::{NodeHash, OrderedTrie};
use rayon::prelude::{IndexedParallelIterator, ParallelIterator, ParallelSlice, ParallelSliceMut};
use serde::{Deserialize, Serialize};

use ethrex_common::{
    Address, Bloom, H256, U256,
    constants::DEFAULT_OMMERS_HASH,
    serde_utils,
    types::{
        BlobsBundle, Block, BlockBody, BlockHash, BlockHeader, InvalidBlockHeaderError,
        Transaction, Withdrawal, block_access_list::BlockAccessList, compute_withdrawals_root,
        requests::EncodedRequests,
    },
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionPayload {
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub(crate) parent_hash: H256,
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub(crate) fee_recipient: Address,
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub(crate) state_root: H256,
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub(crate) receipts_root: H256,
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub(crate) logs_bloom: Bloom,
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub(crate) prev_randao: H256,
    #[serde(with = "serde_utils::u64::quantity")]
    pub block_number: u64,
    #[serde(with = "serde_utils::u64::quantity")]
    pub(crate) gas_limit: u64,
    #[serde(with = "serde_utils::u64::quantity")]
    pub(crate) gas_used: u64,
    #[serde(with = "serde_utils::u64::quantity")]
    pub timestamp: u64,
    #[serde(with = "serde_utils::data")]
    pub(crate) extra_data: Bytes,
    #[serde(with = "serde_utils::u256::quantity")]
    pub(crate) base_fee_per_gas: U256,
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub block_hash: H256,
    #[serde(deserialize_with = "deserialize_transactions")]
    pub(crate) transactions: Vec<EncodedTransaction>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_withdrawals",
        default
    )]
    pub withdrawals: Option<Vec<Withdrawal>>,
    // ExecutionPayloadV3 fields. Optional since we support V2 too
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "serde_utils::u64::quantity_opt",
        default
    )]
    pub blob_gas_used: Option<u64>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "serde_utils::u64::quantity_opt",
        default
    )]
    pub excess_blob_gas: Option<u64>,
    // ExecutionPayloadV4 fields (EIP-7843)
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "serde_utils::u64::quantity_opt",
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
        with = "serde_utils::u64::quantity_opt",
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
        serde_utils::data::deserialize(deserializer).map(EncodedTransaction)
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
pub(crate) fn payload_pool() -> Option<&'static rayon::ThreadPool> {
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

/// Chunk size for SIMD-batched transaction decoding and ordered-trie leaf hashing on
/// [`payload_pool`]. 16 transactions produce up to 32 combined Keccak inputs (16 tx hashes +
/// 16 ordered-trie leaf hashes) in shared Keccak-block-aligned buckets, saturating 8-way
/// AVX-512 / 4-way AVX2 lanes while keeping 50–100 tx blocks spread across workers.
const TX_DECODE_BATCH_CHUNK: usize = 16;

/// Maximum retained byte capacity for each per-worker scratch buffer after decoding a
/// transaction chunk, so a single large-calldata outlier never permanently pins megabytes on
/// every `engine-payload-*` thread.
const TX_DECODE_SCRATCH_MAX_RETAINED: usize = 128 * 1024;
const TX_DECODE_SCRATCH_INIT_CAPACITY: usize = 8192;
const TX_DECODE_VEC_MAX_RETAINED: usize = TX_DECODE_BATCH_CHUNK * 2;

/// Per-worker scratch buffers checked out once per Rayon chunk via `for_each_init` and
/// recycled back into thread-local storage on drop (including during panic unwinding), with
/// retained capacities capped at [`TX_DECODE_SCRATCH_MAX_RETAINED`] / [`TX_DECODE_VEC_MAX_RETAINED`].
struct TxDecodeScratch {
    hex_buf: Vec<u8>,
    leaf_buf: Vec<u8>,
    tx_scratch: Vec<Result<Transaction, RLPDecodeError>>,
    decoded_scratch: Vec<Result<ethrex_common::DecodedTransactionRlp, RLPDecodeError>>,
}

struct TxDecodeScratchSlot {
    hex_buf: Vec<u8>,
    leaf_buf: Vec<u8>,
    tx_scratch: Vec<Result<Transaction, RLPDecodeError>>,
    decoded_scratch: Vec<Result<ethrex_common::DecodedTransactionRlp, RLPDecodeError>>,
}

std::thread_local! {
    static TX_DECODE_SCRATCH: std::cell::RefCell<Option<TxDecodeScratchSlot>> =
        const { std::cell::RefCell::new(None) };
}

impl TxDecodeScratch {
    #[inline]
    fn take() -> Self {
        let slot = TX_DECODE_SCRATCH
            .try_with(|cell| cell.borrow_mut().take())
            .ok()
            .flatten()
            .unwrap_or_else(|| TxDecodeScratchSlot {
                hex_buf: Vec::with_capacity(TX_DECODE_SCRATCH_INIT_CAPACITY),
                leaf_buf: Vec::with_capacity(TX_DECODE_SCRATCH_INIT_CAPACITY),
                tx_scratch: Vec::with_capacity(TX_DECODE_BATCH_CHUNK),
                decoded_scratch: Vec::with_capacity(TX_DECODE_BATCH_CHUNK),
            });
        Self {
            hex_buf: slot.hex_buf,
            leaf_buf: slot.leaf_buf,
            tx_scratch: slot.tx_scratch,
            decoded_scratch: slot.decoded_scratch,
        }
    }
}

impl Drop for TxDecodeScratch {
    fn drop(&mut self) {
        self.hex_buf.clear();
        self.leaf_buf.clear();
        self.tx_scratch.clear();
        self.decoded_scratch.clear();
        if self.hex_buf.capacity() > TX_DECODE_SCRATCH_MAX_RETAINED {
            self.hex_buf = Vec::with_capacity(TX_DECODE_SCRATCH_INIT_CAPACITY);
        }
        if self.leaf_buf.capacity() > TX_DECODE_SCRATCH_MAX_RETAINED {
            self.leaf_buf = Vec::with_capacity(TX_DECODE_SCRATCH_INIT_CAPACITY);
        }
        if self.tx_scratch.capacity() > TX_DECODE_VEC_MAX_RETAINED {
            self.tx_scratch = Vec::with_capacity(TX_DECODE_BATCH_CHUNK);
        }
        if self.decoded_scratch.capacity() > TX_DECODE_VEC_MAX_RETAINED {
            self.decoded_scratch = Vec::with_capacity(TX_DECODE_BATCH_CHUNK);
        }
        let recycled = TxDecodeScratchSlot {
            hex_buf: std::mem::take(&mut self.hex_buf),
            leaf_buf: std::mem::take(&mut self.leaf_buf),
            tx_scratch: std::mem::take(&mut self.tx_scratch),
            decoded_scratch: std::mem::take(&mut self.decoded_scratch),
        };
        let _ = TX_DECODE_SCRATCH.try_with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                *slot = Some(recycled);
            }
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_encoded_tx_chunk(
    base_index: usize,
    encoded_chunk: &[EncodedTransaction],
    leaf_chunk: &mut [NodeHash],
    decoded_chunk: &mut [Option<Result<ethrex_common::DecodedTransactionRlp, RLPDecodeError>>],
    trie: &OrderedTrie,
    scratch: &mut TxDecodeScratch,
    has_err: &AtomicBool,
    crypto: &ethrex_crypto::NativeCrypto,
) {
    use ethrex_common::DecodedTransactionRlp;

    let chunk_len = encoded_chunk.len();
    let mut trie_indices = [0usize; TX_DECODE_BATCH_CHUNK];
    let mut raws: [&[u8]; TX_DECODE_BATCH_CHUNK] = [&[]; TX_DECODE_BATCH_CHUNK];
    for (j, enc) in encoded_chunk.iter().enumerate() {
        trie_indices[j] = base_index + j;
        raws[j] = enc.0.as_ref();
    }
    DecodedTransactionRlp::decode_canonical_chunk_with_ordered_leaves(
        &trie_indices[..chunk_len],
        &raws[..chunk_len],
        trie,
        crypto,
        &mut scratch.leaf_buf,
        &mut scratch.tx_scratch,
        &mut scratch.decoded_scratch,
        &mut leaf_chunk[..chunk_len],
    );

    for (j, res) in scratch.decoded_scratch.drain(..).enumerate() {
        if res.is_err() {
            has_err.store(true, Ordering::Relaxed);
        }
        decoded_chunk[j] = Some(res);
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_hex_tx_chunk(
    base_index: usize,
    hex_chunk: &[Cow<'_, str>],
    leaf_chunk: &mut [NodeHash],
    decoded_chunk: &mut [Option<Result<ethrex_common::DecodedTransactionRlp, TxDecodeError>>],
    trie: &OrderedTrie,
    scratch: &mut TxDecodeScratch,
    has_err: &AtomicBool,
    crypto: &ethrex_crypto::NativeCrypto,
) {
    use ethrex_common::DecodedTransactionRlp;

    scratch.hex_buf.clear();
    let mut valid_slots = [(0usize, 0usize, 0usize); TX_DECODE_BATCH_CHUNK];
    let mut valid_count = 0usize;

    for (j, tx_hex) in hex_chunk.iter().enumerate() {
        match serde_utils::decode_hex_append(tx_hex.as_ref(), &mut scratch.hex_buf) {
            Ok(range) => {
                valid_slots[valid_count] = (j, range.start, range.end);
                valid_count += 1;
            }
            Err(_) => {
                has_err.store(true, Ordering::Relaxed);
                decoded_chunk[j] = Some(Err(TxDecodeError::BadHex));
            }
        }
    }

    if valid_count == 0 {
        return;
    }

    let mut trie_indices = [0usize; TX_DECODE_BATCH_CHUNK];
    let mut raws: [&[u8]; TX_DECODE_BATCH_CHUNK] = [&[]; TX_DECODE_BATCH_CHUNK];
    for k in 0..valid_count {
        let (j, start, end) = valid_slots[k];
        trie_indices[k] = base_index + j;
        raws[k] = &scratch.hex_buf[start..end];
    }
    let mut local_leaves = [NodeHash::default(); TX_DECODE_BATCH_CHUNK];
    DecodedTransactionRlp::decode_canonical_chunk_with_ordered_leaves(
        &trie_indices[..valid_count],
        &raws[..valid_count],
        trie,
        crypto,
        &mut scratch.leaf_buf,
        &mut scratch.tx_scratch,
        &mut scratch.decoded_scratch,
        &mut local_leaves[..valid_count],
    );

    for (k, res) in scratch.decoded_scratch.drain(..).enumerate() {
        let (j, _, _) = valid_slots[k];
        match res {
            Ok(decoded_tx) => {
                leaf_chunk[j] = local_leaves[k];
                decoded_chunk[j] = Some(Ok(decoded_tx));
            }
            Err(err) => {
                has_err.store(true, Ordering::Relaxed);
                decoded_chunk[j] = Some(Err(TxDecodeError::BadRlp(err)));
            }
        }
    }
}

/// Decoded payload transaction list (with structurally verified RLP length), transactions root,
/// and optional withdrawals root.
pub(crate) type DecodedPayloadBody = (ethrex_common::VerifiedTxRlpVec, H256, Option<H256>);

/// The most transactions a payload holds: `MAX_TRANSACTIONS_PER_PAYLOAD` of the consensus
/// specs (bellatrix/beacon-chain.md, Execution). A consensus client cannot represent a
/// payload with more, so one is malformed. The bound also limits the memory a request can
/// claim, since the smallest array element, `"0x",`, is far smaller than what is kept for it.
const MAX_TRANSACTIONS_PER_PAYLOAD: usize = 1 << 20;

/// How many transactions are decoded before memory is taken for the next ones: a decoded
/// transaction takes some hundred bytes even when its text is a few, so memory is only taken
/// for transactions that follow ones that decoded. Large enough that a block decodes in one
/// or a few windows, each spread over the whole [`payload_pool`].
const TX_DECODE_WINDOW: usize = 4096;

/// What decoding one transaction left, `None` until it is reached.
type DecodedSlot<E> = Option<Result<ethrex_common::DecodedTransactionRlp, E>>;

/// Decodes a payload's transactions with `decode_chunk` and computes their transactions root
/// (and optional withdrawals root overlapped on `payload_pool`).
///
/// Both run before the block can be executed. On the payload pool, each task decodes a
/// transaction, hashes its canonical bytes directly into a thread-local scratch buffer to
/// compute its ordered-trie leaf hash, seeds the transaction's cached hash, and probes the
/// process-level signer cache (zero ECDSA work). A payload that fails to decode reports its
/// first undecodable transaction, as decoding them in order does, and nothing after the
/// [`TX_DECODE_WINDOW`] that holds it is decoded.
///
/// `decode_chunk` takes the index of the chunk's first transaction, the chunk, and for each of
/// its transactions the leaf hash and the slot to fill. It fills every slot, and raises the
/// flag when one holds an error.
fn decode_transactions<T, E, F>(
    encoded_transactions: &[T],
    withdrawals: Option<&[Withdrawal]>,
    decode_chunk: F,
) -> Result<DecodedPayloadBody, E>
where
    T: Sync,
    E: Send,
    F: Fn(
            usize,
            &[T],
            &mut [NodeHash],
            &mut [DecodedSlot<E>],
            &OrderedTrie,
            &mut TxDecodeScratch,
            &AtomicBool,
        ) + Sync,
{
    let crypto = &ethrex_crypto::NativeCrypto;
    let total = encoded_transactions.len();
    let pool = payload_pool().filter(|_| total >= MIN_TRANSACTIONS_FOR_PAYLOAD_POOL);
    let trie = OrderedTrie::new(total);

    let decode_all = || -> Result<(ethrex_common::VerifiedTxRlpVec, H256), E> {
        let first_window = total.min(TX_DECODE_WINDOW);
        let mut transactions = ethrex_common::VerifiedTxRlpVec::with_capacity(first_window);
        let mut leaf_hashes: Vec<NodeHash> = Vec::with_capacity(first_window);
        let mut decoded: Vec<DecodedSlot<E>> = Vec::with_capacity(first_window);
        for window in encoded_transactions.chunks(TX_DECODE_WINDOW) {
            let window_start = leaf_hashes.len();
            leaf_hashes.resize(window_start + window.len(), NodeHash::default());
            decoded.resize_with(window.len(), || None);
            let window_leaves = &mut leaf_hashes[window_start..];
            let has_err = AtomicBool::new(false);
            if pool.is_some() {
                window
                    .par_chunks(TX_DECODE_BATCH_CHUNK)
                    .zip(window_leaves.par_chunks_mut(TX_DECODE_BATCH_CHUNK))
                    .zip(decoded.par_chunks_mut(TX_DECODE_BATCH_CHUNK))
                    .enumerate()
                    .for_each_init(
                        TxDecodeScratch::take,
                        |scratch, (index, ((chunk, leaves), slots))| {
                            let start = window_start + index * TX_DECODE_BATCH_CHUNK;
                            decode_chunk(start, chunk, leaves, slots, &trie, scratch, &has_err);
                        },
                    );
            } else {
                let mut scratch = TxDecodeScratch::take();
                for (index, ((chunk, leaves), slots)) in window
                    .chunks(TX_DECODE_BATCH_CHUNK)
                    .zip(window_leaves.chunks_mut(TX_DECODE_BATCH_CHUNK))
                    .zip(decoded.chunks_mut(TX_DECODE_BATCH_CHUNK))
                    .enumerate()
                {
                    let start = window_start + index * TX_DECODE_BATCH_CHUNK;
                    decode_chunk(start, chunk, leaves, slots, &trie, &mut scratch, &has_err);
                    if has_err.load(Ordering::Relaxed) {
                        break;
                    }
                }
            }
            for slot in decoded.drain(..) {
                let Some(decoded_tx) = slot else {
                    unreachable!("every slot up to the first error is filled");
                };
                transactions.push(decoded_tx?);
            }
        }
        let transactions_root = trie.root(&leaf_hashes, crypto);
        Ok((transactions, transactions_root))
    };

    let withdrawals_root = || withdrawals.map(|w| compute_withdrawals_root(w, crypto));
    let (decoded, withdrawals_root) = match pool {
        Some(pool) if withdrawals.is_some_and(|w| !w.is_empty()) => {
            pool.join(decode_all, withdrawals_root)
        }
        Some(pool) => (pool.install(decode_all), withdrawals_root()),
        None => (decode_all(), withdrawals_root()),
    };
    let (transactions, transactions_root) = decoded?;
    Ok((transactions, transactions_root, withdrawals_root))
}

/// [`decode_transactions`] over the transactions of an [`ExecutionPayload`].
fn decode_transactions_and_withdrawals_root(
    encoded_transactions: &[EncodedTransaction],
    withdrawals: Option<&[Withdrawal]>,
) -> Result<DecodedPayloadBody, RLPDecodeError> {
    decode_transactions(
        encoded_transactions,
        withdrawals,
        |start, chunk, leaves, slots, trie, scratch, has_err| {
            decode_encoded_tx_chunk(
                start,
                chunk,
                leaves,
                slots,
                trie,
                scratch,
                has_err,
                &ethrex_crypto::NativeCrypto,
            )
        },
    )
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

/// A JSON string borrowed from the input buffer (`Cow::Borrowed`) when it has no JSON
/// escapes, and copied (`Cow::Owned`) only when it has some.
///
/// serde's default `Deserialize` impl for `Cow<'de, str>` uses `deserialize_string`, which
/// always copies into an owned `String`, even under `#[serde(borrow)]`.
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

/// Deserializes an optional JSON string as a [`BorrowedCowStr`]: borrowed from the input
/// buffer unless it has JSON escapes. `null` reads as `None`.
fn deserialize_borrowed_str_opt<'de, D>(deserializer: D) -> Result<Option<Cow<'de, str>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<BorrowedCowStr<'de>>::deserialize(deserializer)?.map(|BorrowedCowStr(text)| text))
}

/// Reads the `transactions` of a payload, each as a `T` that `keep` turns into what is kept of
/// it, refusing a payload with more than [`MAX_TRANSACTIONS_PER_PAYLOAD`] when it reaches the
/// first one too many.
fn deserialize_transactions_as<'de, D, T, U>(
    deserializer: D,
    keep: fn(T) -> U,
) -> Result<Vec<U>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct TransactionsVisitor<T, U>(fn(T) -> U);

    impl<'de, T: Deserialize<'de>, U> serde::de::Visitor<'de> for TransactionsVisitor<T, U> {
        type Value = Vec<U>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            write!(
                formatter,
                "at most {MAX_TRANSACTIONS_PER_PAYLOAD} transactions as 0x-prefixed hex data"
            )
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(128).min(TX_DECODE_WINDOW));
            while let Some(transaction) = seq.next_element()? {
                if out.len() == MAX_TRANSACTIONS_PER_PAYLOAD {
                    return Err(serde::de::Error::invalid_length(out.len() + 1, &self));
                }
                out.push((self.0)(transaction));
            }
            Ok(out)
        }
    }

    deserializer.deserialize_seq(TransactionsVisitor(keep))
}

/// The transactions of an [`ExecutionPayload`], each decoded from its text as it is read.
fn deserialize_transactions<'de, D>(deserializer: D) -> Result<Vec<EncodedTransaction>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_transactions_as(deserializer, |tx: EncodedTransaction| tx)
}

/// The transactions of a payload as text borrowed from the input buffer (`Cow::Borrowed`),
/// copied (`Cow::Owned`) only for one that contains JSON escapes. Each is checked to be `DATA`
/// as it is read, so that a payload with one that is not is refused with the malformed ones.
///
/// A bare `#[serde(borrow)] Vec<Cow<'a, str>>` does NOT borrow elements (see
/// [`BorrowedCowStr`]). Using a per-element `visit_borrowed_str` visitor avoids every
/// per-transaction heap allocation on the `engine_newPayloadV3/V4` hot path.
fn deserialize_borrowed_transactions<'de, D>(
    deserializer: D,
) -> Result<Vec<Cow<'de, str>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct BorrowedData<'a>(Cow<'a, str>);

    impl<'de> Deserialize<'de> for BorrowedData<'de> {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            let BorrowedCowStr(text) = BorrowedCowStr::deserialize(deserializer)?;
            if !serde_utils::is_data(&text) {
                return Err(serde::de::Error::custom("a transaction is not hex data"));
            }
            Ok(Self(text))
        }
    }

    deserialize_transactions_as(deserializer, |BorrowedData(text)| text)
}

/// `WithdrawalV1` of the Engine API (shanghai.md), read strictly: [`Withdrawal`]'s own
/// deserializer, which also serves JSON from elsewhere, takes numbers and addresses without
/// their `0x`, and numbers with leading zeros.
#[derive(Deserialize)]
#[serde(remote = "Withdrawal", rename_all = "camelCase")]
struct WithdrawalV1 {
    #[serde(with = "serde_utils::u64::quantity")]
    index: u64,
    #[serde(with = "serde_utils::u64::quantity")]
    validator_index: u64,
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    address: Address,
    #[serde(with = "serde_utils::u64::quantity")]
    amount: u64,
}

/// The `withdrawals` of a payload, each a [`WithdrawalV1`]. `null` reads as `None`.
fn deserialize_withdrawals<'de, D>(deserializer: D) -> Result<Option<Vec<Withdrawal>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct Strict(#[serde(with = "WithdrawalV1")] Withdrawal);

    let withdrawals = Option::<Vec<Strict>>::deserialize(deserializer)?;
    Ok(withdrawals.map(|list| list.into_iter().map(|Strict(item)| item).collect()))
}

/// The `parentBeaconBlockRoot` parameter of `engine_newPayload`.
#[derive(Deserialize)]
pub(crate) struct ParentBeaconBlockRoot(
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")] pub(crate) H256,
);

/// The `expectedBlobVersionedHashes` parameter of `engine_newPayload`.
#[derive(Deserialize)]
pub(crate) struct ExpectedBlobVersionedHashes(
    #[serde(deserialize_with = "deserialize_hashes")] pub(crate) Vec<H256>,
);

fn deserialize_hashes<'de, D>(deserializer: D) -> Result<Vec<H256>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct Strict(#[serde(deserialize_with = "serde_utils::data::deserialize_fixed")] H256);

    let hashes = Vec::<Strict>::deserialize(deserializer)?;
    Ok(hashes.into_iter().map(|Strict(hash)| hash).collect())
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
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub(crate) parent_hash: H256,
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub(crate) fee_recipient: Address,
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub(crate) state_root: H256,
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub(crate) receipts_root: H256,
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub(crate) logs_bloom: Bloom,
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub(crate) prev_randao: H256,
    #[serde(with = "serde_utils::u64::quantity")]
    pub(crate) block_number: u64,
    #[serde(with = "serde_utils::u64::quantity")]
    pub(crate) gas_limit: u64,
    #[serde(with = "serde_utils::u64::quantity")]
    pub(crate) gas_used: u64,
    #[serde(with = "serde_utils::u64::quantity")]
    pub(crate) timestamp: u64,
    #[serde(with = "serde_utils::data")]
    pub(crate) extra_data: Bytes,
    #[serde(with = "serde_utils::u256::quantity")]
    pub(crate) base_fee_per_gas: U256,
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub(crate) block_hash: H256,
    #[serde(borrow, deserialize_with = "deserialize_borrowed_transactions")]
    pub(crate) transactions: Vec<Cow<'a, str>>,
    #[serde(deserialize_with = "deserialize_withdrawals", default)]
    pub(crate) withdrawals: Option<Vec<Withdrawal>>,
    #[serde(with = "serde_utils::u64::quantity_opt", default)]
    pub(crate) blob_gas_used: Option<u64>,
    #[serde(with = "serde_utils::u64::quantity_opt", default)]
    pub(crate) excess_blob_gas: Option<u64>,
    #[serde(with = "serde_utils::u64::quantity_opt", default)]
    pub(crate) slot_number: Option<u64>,
    #[serde(with = "serde_utils::block_access_list::rlp_str_opt", default)]
    pub(crate) block_access_list: Option<BlockAccessList>,
    #[serde(with = "serde_utils::u64::quantity_opt", default)]
    pub(crate) burned_fees: Option<u64>,
}

/// [`BorrowedExecutionPayload`] for `engine_newPayloadV5`, with the block access list kept
/// as the hex text it arrived as: the header commits to exactly the bytes that text
/// encodes, so they are hashed as received and decoded only once, by the caller.
///
/// A list given as `null` reads as absent. The text is borrowed from the request body, and
/// copied only when it is written with JSON escapes.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BorrowedExecutionPayloadV5<'a> {
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub(crate) parent_hash: H256,
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub(crate) fee_recipient: Address,
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub(crate) state_root: H256,
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub(crate) receipts_root: H256,
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub(crate) logs_bloom: Bloom,
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub(crate) prev_randao: H256,
    #[serde(with = "serde_utils::u64::quantity")]
    pub(crate) block_number: u64,
    #[serde(with = "serde_utils::u64::quantity")]
    pub(crate) gas_limit: u64,
    #[serde(with = "serde_utils::u64::quantity")]
    pub(crate) gas_used: u64,
    #[serde(with = "serde_utils::u64::quantity")]
    pub(crate) timestamp: u64,
    #[serde(with = "serde_utils::data")]
    pub(crate) extra_data: Bytes,
    #[serde(with = "serde_utils::u256::quantity")]
    pub(crate) base_fee_per_gas: U256,
    #[serde(deserialize_with = "serde_utils::data::deserialize_fixed")]
    pub(crate) block_hash: H256,
    #[serde(borrow, deserialize_with = "deserialize_borrowed_transactions")]
    pub(crate) transactions: Vec<Cow<'a, str>>,
    #[serde(deserialize_with = "deserialize_withdrawals", default)]
    pub(crate) withdrawals: Option<Vec<Withdrawal>>,
    #[serde(with = "serde_utils::u64::quantity_opt", default)]
    pub(crate) blob_gas_used: Option<u64>,
    #[serde(with = "serde_utils::u64::quantity_opt", default)]
    pub(crate) excess_blob_gas: Option<u64>,
    #[serde(with = "serde_utils::u64::quantity_opt", default)]
    pub(crate) slot_number: Option<u64>,
    #[serde(borrow, default, deserialize_with = "deserialize_borrowed_str_opt")]
    pub(crate) block_access_list: Option<Cow<'a, str>>,
    #[serde(with = "serde_utils::u64::quantity_opt", default)]
    pub(crate) burned_fees: Option<u64>,
}

impl<'a> BorrowedExecutionPayloadV5<'a> {
    /// Splits off the block access list text, leaving the rest of the payload as a
    /// [`BorrowedExecutionPayload`] without one.
    pub(crate) fn split_block_access_list(
        self,
    ) -> (BorrowedExecutionPayload<'a>, Option<Cow<'a, str>>) {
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
/// pass, reusing per-worker thread-local scratch buffers for both hex decode and trie
/// leaf encoding.
#[cfg(test)]
pub(crate) fn decode_hex_transactions_with_root(
    hex_transactions: &[Cow<'_, str>],
) -> Result<(Vec<Transaction>, H256), TxDecodeError> {
    let (transactions, transactions_root, _) =
        decode_hex_transactions_and_withdrawals_root(hex_transactions, None)?;
    Ok((transactions.into_transactions(), transactions_root))
}

/// Decodes borrowed hex transaction strings, computes their transactions root, accumulates the
/// exact RLP payload byte length of all transactions into [`ethrex_common::VerifiedTxRlpVec`]
/// for O(1) Osaka `MAX_RLP_BLOCK_SIZE` validation, and concurrently computes `withdrawals_root`
/// via `payload_pool.join(...)` when non-empty withdrawals are present, reusing per-worker
/// thread-local scratch buffers across Rayon splits and payloads.
pub(crate) fn decode_hex_transactions_and_withdrawals_root(
    hex_transactions: &[Cow<'_, str>],
    withdrawals: Option<&[Withdrawal]>,
) -> Result<DecodedPayloadBody, TxDecodeError> {
    decode_transactions(
        hex_transactions,
        withdrawals,
        |start, chunk, leaves, slots, trie, scratch, has_err| {
            decode_hex_tx_chunk(
                start,
                chunk,
                leaves,
                slots,
                trie,
                scratch,
                has_err,
                &ethrex_crypto::NativeCrypto,
            )
        },
    )
    .map_err(|err| {
        // Malformed hex anywhere in the payload fails with -32602 (WrongParam("payload"))
        // before any BadRlp reports PayloadStatus::INVALID.
        if hex_transactions.iter().all(|tx| serde_utils::is_data(tx)) {
            err
        } else {
            TxDecodeError::BadHex
        }
    })
}

/// The base fee of a payload as a header holds it. The Engine API gives it 256 bits, while a
/// header holds 64, as does the base fee computed from the parent, so a payload with a larger
/// one is a block with the wrong base fee.
fn header_base_fee(base_fee_per_gas: U256) -> Result<u64, RLPDecodeError> {
    u64::try_from(base_fee_per_gas).map_err(|_| {
        RLPDecodeError::Custom(InvalidBlockHeaderError::BaseFeePerGasIncorrect.to_string())
    })
}

impl BorrowedExecutionPayload<'_> {
    /// Builds a [`ethrex_common::SizedBlock`] from already-decoded transactions and roots,
    /// moving header/body fields out without cloning and binding the exact O(1) Osaka RLP
    /// block length to the resulting immutable `Arc<Block>`.
    pub(crate) fn into_sized_block_with_transactions(
        self,
        transactions: ethrex_common::VerifiedTxRlpVec,
        transactions_root: H256,
        withdrawals_root: Option<H256>,
        parent_beacon_block_root: Option<H256>,
        requests_hash: Option<H256>,
        block_access_list_hash: Option<H256>,
    ) -> Result<ethrex_common::SizedBlock, RLPDecodeError> {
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
            base_fee_per_gas: Some(header_base_fee(self.base_fee_per_gas)?),
            withdrawals_root,
            blob_gas_used: self.blob_gas_used,
            excess_blob_gas: self.excess_blob_gas,
            parent_beacon_block_root,
            requests_hash,
            slot_number: self.slot_number,
            block_access_list_hash,
            burned_fees: self.burned_fees,
            ..Default::default()
        };

        Ok(ethrex_common::SizedBlock::from_decoded_parts(
            header,
            transactions,
            vec![],
            self.withdrawals,
        ))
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
        let (transactions, transactions_root, withdrawals_root) =
            decode_transactions_and_withdrawals_root(
                &self.transactions,
                self.withdrawals.as_deref(),
            )?;
        let body = BlockBody {
            transactions: transactions.into_transactions(),
            ommers: vec![],
            withdrawals: self.withdrawals,
        };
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
            base_fee_per_gas: Some(header_base_fee(self.base_fee_per_gas)?),
            withdrawals_root,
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

        Ok(Block::new(header, body))
    }

    /// Borrowing variant of [`Self::into_block`] that avoids cloning `transactions` and
    /// `block_access_list` when the caller retains the payload.
    pub fn to_block(
        &self,
        parent_beacon_block_root: Option<H256>,
        requests_hash: Option<H256>,
        block_access_list_hash: Option<H256>,
    ) -> Result<Block, RLPDecodeError> {
        self.to_sized_block(
            parent_beacon_block_root,
            requests_hash,
            block_access_list_hash,
        )
        .map(|sized| {
            std::sync::Arc::try_unwrap(sized.into_block()).unwrap_or_else(|arc| (*arc).clone())
        })
    }

    /// Like [`Self::to_block`], returning a [`ethrex_common::SizedBlock`] whose exact RLP byte
    /// length is bound at decode time from the canonical decoded transaction lengths.
    pub(crate) fn to_sized_block(
        &self,
        parent_beacon_block_root: Option<H256>,
        requests_hash: Option<H256>,
        block_access_list_hash: Option<H256>,
    ) -> Result<ethrex_common::SizedBlock, RLPDecodeError> {
        let (transactions, transactions_root, withdrawals_root) =
            decode_transactions_and_withdrawals_root(
                &self.transactions,
                self.withdrawals.as_deref(),
            )?;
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
            base_fee_per_gas: Some(header_base_fee(self.base_fee_per_gas)?),
            withdrawals_root,
            blob_gas_used: self.blob_gas_used,
            excess_blob_gas: self.excess_blob_gas,
            parent_beacon_block_root,
            requests_hash,
            slot_number: self.slot_number,
            block_access_list_hash,
            burned_fees: self.burned_fees,
            ..Default::default()
        };

        Ok(ethrex_common::SizedBlock::from_decoded_parts(
            header,
            transactions,
            vec![],
            self.withdrawals.clone(),
        ))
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
            base_fee_per_gas: block.header.base_fee_per_gas.unwrap_or_default().into(),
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

    /// What a consensus client may hear while the state is not verified: a block that was
    /// executed is not yet known to be valid. It then neither attests nor proposes on it. A block can
    /// be invalid by itself, but nothing is said of its ancestors, except that none is valid (zero).
    pub(crate) fn unless_unverified(self, storage: &ethrex_storage::Store) -> Self {
        if !storage.verification_gate().is_closed() {
            return self;
        }
        match self.status {
            PayloadValidationStatus::Invalid => Self {
                latest_valid_hash: self.latest_valid_hash.filter(|hash| hash.is_zero()),
                ..self
            },
            _ => Self::syncing(),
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
                max_priority_fee_per_gas: U256::from(2u64),
                max_fee_per_gas: U256::from(200u64),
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
                max_priority_fee_per_gas: U256::from(2u64),
                max_fee_per_gas: U256::from(200u64),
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
                max_priority_fee_per_gas: U256::from(2u64),
                max_fee_per_gas: U256::from(200u64),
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

    /// The V5 block access list text is borrowed from the request body without JSON escapes
    /// and unescaped into a copy with them, so both read as the same text. `null` and a
    /// missing member read as no list.
    #[test]
    fn borrowed_v5_payload_reads_the_block_access_list_with_or_without_escapes() {
        let mut payload = serde_json::to_value(payload_with_transactions(1)).unwrap();
        payload["blockAccessList"] = "0xc0".into();
        let raw = serde_json::to_string(&payload).unwrap();
        let borrowed: BorrowedExecutionPayloadV5<'_> = serde_json::from_str(&raw).unwrap();
        assert!(matches!(
            borrowed.block_access_list,
            Some(Cow::Borrowed("0xc0"))
        ));

        let escaped = raw.replacen(
            r#""blockAccessList":"0x"#,
            r#""blockAccessList":"\u0030x"#,
            1,
        );
        assert_ne!(escaped, raw, "test must escape the block access list");
        let borrowed: BorrowedExecutionPayloadV5<'_> = serde_json::from_str(&escaped).unwrap();
        assert!(
            matches!(&borrowed.block_access_list, Some(Cow::Owned(text)) if text == "0xc0"),
            "{:?}",
            borrowed.block_access_list
        );

        payload["blockAccessList"] = serde_json::Value::Null;
        let raw = serde_json::to_string(&payload).unwrap();
        let borrowed: BorrowedExecutionPayloadV5<'_> = serde_json::from_str(&raw).unwrap();
        assert!(borrowed.block_access_list.is_none());

        payload.as_object_mut().unwrap().remove("blockAccessList");
        let raw = serde_json::to_string(&payload).unwrap();
        let borrowed: BorrowedExecutionPayloadV5<'_> = serde_json::from_str(&raw).unwrap();
        assert!(borrowed.block_access_list.is_none());
    }

    /// A payload holds at most `2^20` transactions. The first one too many ends the read, in
    /// each form a payload is read in, whether the text that follows is well-formed or not.
    #[test]
    fn a_payload_with_more_transactions_than_a_consensus_payload_can_hold_is_malformed() {
        let mut payload = serde_json::to_value(payload_with_transactions(0)).unwrap();
        payload["transactions"] = "TRANSACTIONS".into();
        let payload = payload.to_string();
        let with_transactions = |count: usize| {
            let mut transactions = r#""0x","#.repeat(count);
            transactions.pop();
            payload.replace(r#""TRANSACTIONS""#, &format!("[{transactions}]"))
        };

        let most = with_transactions(MAX_TRANSACTIONS_PER_PAYLOAD);
        let owned: ExecutionPayload = serde_json::from_str(&most).unwrap();
        assert_eq!(owned.transactions.len(), 1 << 20);
        let borrowed: BorrowedExecutionPayload<'_> = serde_json::from_str(&most).unwrap();
        assert_eq!(borrowed.transactions.len(), 1 << 20);
        let borrowed: BorrowedExecutionPayloadV5<'_> = serde_json::from_str(&most).unwrap();
        assert_eq!(borrowed.transactions.len(), 1 << 20);

        let too_many = with_transactions(MAX_TRANSACTIONS_PER_PAYLOAD + 1);
        for error in [
            serde_json::from_str::<ExecutionPayload>(&too_many).map(|_| ()),
            serde_json::from_str::<BorrowedExecutionPayload<'_>>(&too_many).map(|_| ()),
            serde_json::from_str::<BorrowedExecutionPayloadV5<'_>>(&too_many).map(|_| ()),
        ] {
            let error = error.expect_err("one transaction too many").to_string();
            assert!(error.contains("at most 1048576 transactions"), "{error}");
        }
    }

    /// Decoding stops at the window that holds the first undecodable transaction, so memory
    /// for decoded transactions is taken a window at a time and never for a payload's whole
    /// count up front.
    #[test]
    fn nothing_past_the_window_of_the_first_undecodable_transaction_is_decoded() {
        let total = 3 * TX_DECODE_WINDOW;
        let decoded = ethrex_common::DecodedTransactionRlp::decode_canonical_seeded(
            &sample_transaction(0).encode_canonical_to_vec(),
            &ethrex_crypto::NativeCrypto,
        )
        .unwrap();
        for (undecodable, windows) in [
            (0, 1),
            (TX_DECODE_WINDOW - 1, 1),
            (TX_DECODE_WINDOW, 2),
            (total - 1, 3),
        ] {
            let transactions: Vec<usize> = (0..total).collect();
            let largest = std::sync::atomic::AtomicUsize::new(0);
            let result = decode_transactions(
                &transactions,
                None,
                |start, chunk, leaves, slots, _, _, has_err| {
                    assert_eq!(chunk[0], start, "chunks carry their place in the payload");
                    assert_eq!((leaves.len(), slots.len()), (chunk.len(), chunk.len()));
                    largest.fetch_max(start + chunk.len(), Ordering::Relaxed);
                    for (transaction, slot) in chunk.iter().zip(slots) {
                        *slot = Some(if *transaction == undecodable {
                            has_err.store(true, Ordering::Relaxed);
                            Err(*transaction)
                        } else {
                            Ok(decoded.clone())
                        });
                    }
                },
            );
            assert_eq!(result.err(), Some(undecodable));
            assert_eq!(
                largest.into_inner(),
                windows * TX_DECODE_WINDOW,
                "undecodable transaction {undecodable}"
            );
        }
    }

    /// Transactions decoded over several windows make the block that decoding them in order
    /// does, from both forms of a payload.
    #[test]
    fn payloads_longer_than_a_decode_window_decode_like_one_transaction_at_a_time() {
        let total = TX_DECODE_WINDOW + TX_DECODE_BATCH_CHUNK + 1;
        let payload = payload_with_transactions(total);
        let expected: Vec<Transaction> = payload
            .transactions
            .iter()
            .map(|tx| tx.decode().unwrap())
            .collect();
        let expected_root = ethrex_common::types::compute_transactions_root(
            &expected,
            &ethrex_crypto::NativeCrypto,
        );

        let block = payload.to_block(None, None, None).unwrap();
        assert_eq!(block.body.transactions, expected);
        assert_eq!(block.header.transactions_root, expected_root);

        let text = serde_json::to_string(&payload).unwrap();
        let borrowed: BorrowedExecutionPayload<'_> = serde_json::from_str(&text).unwrap();
        let (transactions, transactions_root) =
            decode_hex_transactions_with_root(&borrowed.transactions).unwrap();
        assert_eq!(transactions, expected);
        assert_eq!(transactions_root, expected_root);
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

    /// Overlapped `compute_withdrawals_root` (in `payload_pool.join`) and thread-local
    /// scratch buffer reuse must produce bit-identical `transactions_root` and
    /// `withdrawals_root` compared to serial computation across empty, 16-withdrawal,
    /// inline, and parallel payloads (including after an oversized-calldata outlier).
    #[test]
    fn overlapped_withdrawals_root_matches_serial_and_reuses_scratch() {
        let crypto = &ethrex_crypto::NativeCrypto;
        let sixteen_withdrawals: Vec<Withdrawal> = (0..16u64)
            .map(|i| Withdrawal {
                index: i,
                validator_index: 1000 + i,
                address: Address::from_low_u64_be(i + 1),
                amount: 32_000_000_000 + i,
            })
            .collect();

        let withdrawal_cases: [Option<Vec<Withdrawal>>; 3] =
            [None, Some(Vec::new()), Some(sixteen_withdrawals)];
        let tx_counts = [
            0usize,
            1,
            MIN_TRANSACTIONS_FOR_PAYLOAD_POOL - 1,
            32,
            64,
            160,
        ];

        for tx_count in tx_counts {
            for withdrawals in &withdrawal_cases {
                let mut payload = payload_with_transactions(tx_count);
                payload.withdrawals = withdrawals.clone();

                let raw_json = serde_json::to_string(&payload).unwrap();
                let borrowed: BorrowedExecutionPayload<'_> =
                    serde_json::from_str(&raw_json).unwrap();

                let expected_w_root = withdrawals
                    .as_deref()
                    .map(|w| compute_withdrawals_root(w, crypto));
                let serial_txs: Vec<Transaction> = payload
                    .transactions
                    .iter()
                    .map(|t| t.decode().unwrap())
                    .collect();
                let expected_tx_root =
                    ethrex_common::types::compute_transactions_root(&serial_txs, crypto);

                let (txs, tx_root, w_root) = decode_hex_transactions_and_withdrawals_root(
                    &borrowed.transactions,
                    borrowed.withdrawals.as_deref(),
                )
                .unwrap();
                assert_eq!(tx_root, expected_tx_root, "tx_count={tx_count}");
                assert_eq!(w_root, expected_w_root, "tx_count={tx_count}");

                let block_from_borrowed = borrowed
                    .into_sized_block_with_transactions(txs, tx_root, w_root, None, None, None)
                    .unwrap();
                assert_eq!(
                    block_from_borrowed.body.transactions, serial_txs,
                    "tx_count={tx_count}"
                );
                assert_eq!(
                    block_from_borrowed.rlp_size(),
                    Some(ethrex_rlp::encode::RLPEncode::length(
                        block_from_borrowed.block().as_ref()
                    )),
                    "tx_count={tx_count}"
                );
                let block_from_owned = payload.into_block(None, None, None).unwrap();
                assert_eq!(block_from_borrowed.header.withdrawals_root, expected_w_root);
                assert_eq!(block_from_owned.header.withdrawals_root, expected_w_root);
                assert_eq!(
                    block_from_borrowed.header.transactions_root,
                    block_from_owned.header.transactions_root
                );
            }
        }

        // Exercise scratch buffer cap on an oversized (> 64 KiB) calldata transaction and
        // confirm subsequent decodes remain exact.
        let big_tx = Transaction::EIP1559Transaction(ethrex_common::types::EIP1559Transaction {
            chain_id: 1,
            nonce: 99,
            max_priority_fee_per_gas: U256::from(1u64),
            max_fee_per_gas: U256::from(2u64),
            gas_limit: 500_000,
            to: ethrex_common::types::TxKind::Call(Address::repeat_byte(0x11)),
            value: U256::zero(),
            data: Bytes::from(vec![0xab; TX_DECODE_SCRATCH_MAX_RETAINED + 4096]),
            ..Default::default()
        });
        let big_hex = format!("0x{}", hex::encode(big_tx.encode_canonical_to_vec()));
        let txs_in = vec![Cow::Borrowed(big_hex.as_str())];
        let (decoded_big, big_root, _) =
            decode_hex_transactions_and_withdrawals_root(&txs_in, None).unwrap();
        assert_eq!(decoded_big.into_transactions(), vec![big_tx.clone()]);
        assert_eq!(
            big_root,
            ethrex_common::types::compute_transactions_root(&[big_tx], crypto)
        );
        TX_DECODE_SCRATCH.with(|cell| {
            let slot = cell.borrow();
            let s = slot.as_ref().expect("scratch recycled into TLS slot");
            assert!(
                s.hex_buf.capacity() <= TX_DECODE_SCRATCH_MAX_RETAINED,
                "hex_buf capacity should be capped after oversized tx"
            );
            assert!(
                s.leaf_buf.capacity() <= TX_DECODE_SCRATCH_MAX_RETAINED,
                "leaf_buf capacity should be capped after oversized tx"
            );
        });

        // Verify the retention cap and buffer clear also run during panic unwinding.
        let unwound = std::panic::catch_unwind(|| {
            let mut scratch = TxDecodeScratch::take();
            scratch
                .hex_buf
                .resize(TX_DECODE_SCRATCH_MAX_RETAINED + 8192, 0xaa);
            scratch
                .leaf_buf
                .resize(TX_DECODE_SCRATCH_MAX_RETAINED + 8192, 0xbb);
            scratch.tx_scratch.reserve(TX_DECODE_VEC_MAX_RETAINED + 16);
            scratch.tx_scratch.push(Err(RLPDecodeError::InvalidLength));
            scratch
                .decoded_scratch
                .reserve(TX_DECODE_VEC_MAX_RETAINED + 16);
            scratch
                .decoded_scratch
                .push(Err(RLPDecodeError::InvalidLength));
            panic!("simulated unwind");
        });
        assert!(unwound.is_err());
        TX_DECODE_SCRATCH.with(|cell| {
            let slot = cell.borrow();
            let s = slot
                .as_ref()
                .expect("scratch recycled into TLS slot on unwind");
            assert!(s.hex_buf.is_empty());
            assert!(s.leaf_buf.is_empty());
            assert!(s.tx_scratch.is_empty());
            assert!(s.decoded_scratch.is_empty());
            assert!(
                s.hex_buf.capacity() <= TX_DECODE_SCRATCH_MAX_RETAINED,
                "hex_buf capacity must be capped even after panic unwind"
            );
            assert!(
                s.leaf_buf.capacity() <= TX_DECODE_SCRATCH_MAX_RETAINED,
                "leaf_buf capacity must be capped even after panic unwind"
            );
            assert!(
                s.tx_scratch.capacity() <= TX_DECODE_VEC_MAX_RETAINED,
                "tx_scratch capacity must be capped even after panic unwind"
            );
            assert!(
                s.decoded_scratch.capacity() <= TX_DECODE_VEC_MAX_RETAINED,
                "decoded_scratch capacity must be capped even after panic unwind"
            );
        });
    }

    #[test]
    fn batched_decode_matches_scalar_across_tx_types_and_preserves_error_precedence() {
        let crypto = &ethrex_crypto::NativeCrypto;
        let to = ethrex_common::types::TxKind::Call(Address::repeat_byte(0x42));
        let sample_txs = [
            Transaction::LegacyTransaction(ethrex_common::types::LegacyTransaction {
                nonce: 1,
                gas_price: 20_000_000_000u64.into(),
                gas: 21_000,
                to: to.clone(),
                value: U256::from(100),
                data: Bytes::from(vec![0x11; 4]),
                v: U256::from(27),
                r: U256::from(1),
                s: U256::from(2),
                ..Default::default()
            }),
            Transaction::EIP2930Transaction(ethrex_common::types::EIP2930Transaction {
                chain_id: 1,
                nonce: 2,
                gas_price: 20_000_000_000u64.into(),
                gas_limit: 50_000,
                to: to.clone(),
                value: U256::from(200),
                data: Bytes::from(vec![0x22; 140]),
                signature_r: U256::from(3),
                signature_s: U256::from(4),
                ..Default::default()
            }),
            Transaction::EIP1559Transaction(ethrex_common::types::EIP1559Transaction {
                chain_id: 1,
                nonce: 3,
                max_priority_fee_per_gas: U256::from(1_000_000_000u64),
                max_fee_per_gas: U256::from(30_000_000_000u64),
                gas_limit: 120_000,
                to: to.clone(),
                value: U256::from(300),
                data: Bytes::from(vec![0x33; 320]),
                signature_r: U256::from(5),
                signature_s: U256::from(6),
                ..Default::default()
            }),
            Transaction::EIP4844Transaction(ethrex_common::types::EIP4844Transaction {
                chain_id: 1,
                nonce: 4,
                max_priority_fee_per_gas: U256::from(1_000_000_000u64),
                max_fee_per_gas: U256::from(30_000_000_000u64),
                gas: 150_000,
                to: Address::repeat_byte(0x42),
                value: U256::from(400),
                data: Bytes::from(vec![0x44; 80]),
                max_fee_per_blob_gas: U256::from(1000),
                blob_versioned_hashes: vec![H256::repeat_byte(0x01)],
                signature_r: U256::from(7),
                signature_s: U256::from(8),
                ..Default::default()
            }),
            Transaction::EIP7702Transaction(ethrex_common::types::EIP7702Transaction {
                chain_id: 1,
                nonce: 5,
                max_priority_fee_per_gas: U256::from(1_000_000_000u64),
                max_fee_per_gas: U256::from(30_000_000_000u64),
                gas_limit: 200_000,
                to: Address::repeat_byte(0x42),
                value: U256::from(500),
                data: Bytes::from(vec![0x55; 1400]), // > 1024-byte scalar outlier
                signature_r: U256::from(9),
                signature_s: U256::from(10),
                ..Default::default()
            }),
            Transaction::FeeTokenTransaction(ethrex_common::types::FeeTokenTransaction {
                chain_id: 1,
                nonce: 6,
                max_priority_fee_per_gas: 1_000_000_000,
                max_fee_per_gas: 30_000_000_000,
                gas_limit: 100_000,
                to: to.clone(),
                value: U256::from(600),
                data: Bytes::from(vec![0x66; 60]),
                fee_token: Address::repeat_byte(0x99),
                signature_r: U256::from(11),
                signature_s: U256::from(12),
                ..Default::default()
            }),
            Transaction::PrivilegedL2Transaction(ethrex_common::types::PrivilegedL2Transaction {
                chain_id: 1,
                nonce: 7,
                max_priority_fee_per_gas: 1_000_000_000,
                max_fee_per_gas: 30_000_000_000,
                gas_limit: 100_000,
                to,
                value: U256::from(700),
                data: Bytes::from(vec![0x77; 60]),
                from: Address::repeat_byte(0xaa),
                ..Default::default()
            }),
        ];

        // Cover serial single-chunk (7), serial multi-chunk (17, 31), and parallel (32, 33, 49).
        for count in [7usize, 17, 31, 32, 33, 49] {
            let expected_txs: Vec<Transaction> = (0..count)
                .map(|i| sample_txs[i % sample_txs.len()].clone())
                .collect();
            let raw_vecs: Vec<Vec<u8>> = expected_txs
                .iter()
                .map(|tx| tx.encode_canonical_to_vec())
                .collect();
            let hex_strings: Vec<String> = raw_vecs
                .iter()
                .map(|raw| format!("0x{}", hex::encode(raw)))
                .collect();
            let borrowed_hex: Vec<Cow<'_, str>> = hex_strings
                .iter()
                .map(|s| Cow::Borrowed(s.as_str()))
                .collect();

            let (decoded, tx_root, _) =
                decode_hex_transactions_and_withdrawals_root(&borrowed_hex, None).unwrap();
            let decoded_txs = decoded.into_transactions();
            assert_eq!(decoded_txs.len(), count);
            for (i, (got, raw)) in decoded_txs.iter().zip(raw_vecs.iter()).enumerate() {
                let scalar_tx = Transaction::decode_canonical_seeded(raw, crypto).unwrap();
                assert_eq!(got, &scalar_tx, "tx mismatch count={count} i={i}");
                // Directly assert inner_hash was eagerly seeded (not lazily computed) on every
                // cached transaction variant.
                let seeded_hash = match got {
                    Transaction::LegacyTransaction(t) => t.inner_hash.get().copied(),
                    Transaction::EIP2930Transaction(t) => t.inner_hash.get().copied(),
                    Transaction::EIP1559Transaction(t) => t.inner_hash.get().copied(),
                    Transaction::EIP4844Transaction(t) => t.inner_hash.get().copied(),
                    Transaction::EIP7702Transaction(t) => t.inner_hash.get().copied(),
                    Transaction::FeeTokenTransaction(t) => t.inner_hash.get().copied(),
                    Transaction::FrameTransaction(t) => t.inner_hash.get().copied(),
                    Transaction::PrivilegedL2Transaction(_) => None,
                };
                if !matches!(got, Transaction::PrivilegedL2Transaction(_)) {
                    assert_eq!(
                        seeded_hash,
                        Some(scalar_tx.hash(crypto)),
                        "inner_hash must be eagerly seeded with exact digest for count={count} i={i}"
                    );
                }
            }
            assert_eq!(
                tx_root,
                ethrex_common::types::compute_transactions_root(&expected_txs, crypto),
                "transactions_root mismatch count={count}"
            );
        }

        // Verify BadHex-before-BadRlp AND exact first-BadRlp precedence across chunk boundaries
        // (16) and parallel threshold (32).
        let valid_hex = format!("0x{}", hex::encode(sample_txs[0].encode_canonical_to_vec()));
        let bad_rlp_a = "0x00"; // Invalid transaction type 0
        let bad_rlp_b = "0x02c0"; // Truncated/invalid EIP-1559 RLP
        let expected_err_a = Transaction::decode_canonical(&[0x00]).unwrap_err();
        let expected_err_b = Transaction::decode_canonical(&[0x02, 0xc0]).unwrap_err();
        assert_ne!(
            format!("{expected_err_a:?}"),
            format!("{expected_err_b:?}"),
            "distinct RLP errors required to verify first-error ordering"
        );

        for total in [17usize, 31, 32, 33, 49] {
            let mut mixed: Vec<Cow<'_, str>> = vec![Cow::Borrowed(valid_hex.as_str()); total];
            mixed[1] = Cow::Borrowed(bad_rlp_a);
            mixed[total - 2] = Cow::Borrowed(bad_rlp_b);
            mixed[total - 1] = Cow::Borrowed("0xzz"); // invalid hex in final chunk
            let err = decode_hex_transactions_and_withdrawals_root(&mixed, None).unwrap_err();
            assert!(
                matches!(err, TxDecodeError::BadHex),
                "expected BadHex precedence over earlier BadRlp for total={total}, got {err:?}"
            );

            // Remove BadHex: must report the exact FIRST BadRlp (bad_rlp_a at idx 1, not bad_rlp_b).
            mixed[total - 1] = Cow::Borrowed(valid_hex.as_str());
            let err = decode_hex_transactions_and_withdrawals_root(&mixed, None).unwrap_err();
            match err {
                TxDecodeError::BadRlp(got_err) => assert_eq!(
                    format!("{got_err:?}"),
                    format!("{expected_err_a:?}"),
                    "expected earliest BadRlp error for total={total}"
                ),
                other => panic!("expected BadRlp for total={total}, got {other:?}"),
            }
        }
    }
}
