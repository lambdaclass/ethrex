use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use crate::rlpx::{
    eth::eth72::transactions::elided_canonical_len,
    message::RLPxMessage,
    tx_admission::{
        MAX_TXS_PER_ADMISSION_QUANTUM, TxAdmissionError, TxAdmissionLimiter,
        TxAdmissionReservation, estimated_p2p_tx_bytes,
    },
    utils::{snappy_compress, snappy_decompress, snappy_decompress_bounded},
};
use crate::types::Node;
use bytes::BufMut;
use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::error::MempoolError;
use ethrex_common::types::{
    Fork, MempoolTransaction, P2PTransaction, frame_ssz::FrameHashError,
    wrapped_blob_carrying_canonical_len_from_sidecar_fields,
};
use ethrex_common::{H256, types::Transaction};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::{
    decode::{RLPDecode, decode_rlp_item, get_item_with_prefix},
    error::{RLPDecodeError, RLPEncodeError},
    structs::{Decoder, Encoder},
};
use ethrex_storage::error::StoreError;
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// Allowed skew between a peer's announced pooled-transaction size and the size we compute
/// from the received transaction. The announced size is a soft hint that varies slightly
/// between clients (e.g. geth's `Transaction.Size()` omits the v1 blob-sidecar wrapper
/// version byte), so we tolerate a few bytes before treating it as a protocol violation.
/// Matches go-ethereum's tx fetcher (`eth/fetcher/tx_fetcher.go`).
pub(crate) const POOLED_TX_SIZE_TOLERANCE: usize = 8;

/// Upper bound on the decompressed size of a `PooledTransactions` response, enforced before
/// decompression so an oversized reply is rejected without materializing it. Tighter than the
/// global frame/snappy cap (`MAX_SNAPPY_DECOMPRESSED_LEN`, ~16 MiB): go-ethereum soft-limits a
/// response to `softResponseLimit` (2 MiB) and stops after the first tx that crosses it, so a
/// well-behaved reply is at most ~2 MiB plus one max-size tx (~1 MiB blob wrapper). 4 MiB clears
/// that with margin while staying 4× below the frame cap.
pub(crate) const MAX_POOLED_TRANSACTIONS_BYTES: usize = 4 * 1024 * 1024;

/// Target maximum size of a `PooledTransactions` response we *serve*, matching go-ethereum's
/// `softResponseLimit` (2 MiB). We stop before a transaction would push the response over this,
/// so what we emit stays well under any peer's inbound decode cap
/// ([`MAX_POOLED_TRANSACTIONS_BYTES`]). Partial responses are protocol-legal — the requester
/// re-requests whatever it still needs.
pub(crate) const MAX_POOLED_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Maximum number of transaction hashes probed per `GetPooledTransactions` request, matching
/// ethrex's own request batch cap and go-ethereum's `maxTxRetrievals` (256). Bounds both
/// mempool read-lock churn and `seen` set allocation when a peer sends an oversized all-miss
/// request; partial responses are protocol-legal.
pub const MAX_POOLED_TX_LOOKUPS: usize = 256;

// https://github.com/ethereum/devp2p/blob/master/caps/eth.md#transactions-0x02
// Broadcast message
#[derive(Debug, Clone)]
pub struct Transactions {
    pub transactions: Vec<Transaction>,
}

impl Transactions {
    pub fn new(transactions: Vec<Transaction>) -> Self {
        Self { transactions }
    }
}

impl RLPxMessage for Transactions {
    const CODE: u8 = 0x02;
    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        let mut encoder = Encoder::new(&mut encoded_data);
        let txs_iter = self.transactions.iter();
        for tx in txs_iter {
            encoder = encoder.encode_field(tx)
        }
        encoder.finish();
        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let mut decoder = Decoder::new(&decompressed_data)?;
        let mut transactions: Vec<Transaction> = vec![];
        // This is done like this because the blanket Vec<T> implementation
        // gets confused since a legacy transaction is actually a list,
        // or so it seems.
        //
        // Every element must decode: one that does not makes the whole message
        // malformed, never the end of the list, so that a peer sending it is
        // disconnected (EIP-8141 §Peer Handling counts malformed encoding as a
        // provably invalid payload) rather than having its valid prefix admitted.
        while !decoder.is_done() {
            let (tx, updated_decoder) = decoder.decode_field::<Transaction>("p2p transaction")?;
            decoder = updated_decoder;
            transactions.push(tx);
        }
        // Nothing may follow the list.
        if !decoder.finish()?.is_empty() {
            return Err(RLPDecodeError::MalformedData);
        }
        Ok(Self::new(transactions))
    }
}

/// What a peer handler makes of the pool's refusal of a delivered blob-carrying
/// transaction, an EIP-4844 one or an EIP-8141 frame one with blobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlobRejection {
    /// Its sidecar failed validation or, for a frame transaction, its payload is
    /// provably invalid (EIP-8141 §Peer Handling): the peer is disconnected, and the
    /// request is retried on its other announcers.
    PeerFault,
    /// It could not be checked here, for a reason that says nothing about it
    /// ([`MempoolError::is_local_failure`]): its sidecar could not be verified, or a
    /// read of the node's store failed, before its sidecar was verified or after. The
    /// peer is kept, and the delivery does not complete the request, whose payload
    /// hash is retried on its other announcers.
    LocalFailure,
    /// Refused with a valid sidecar, for a policy or the sender's state, or, before
    /// its sidecar is verified, a frame transaction refused for the node's fork, which
    /// takes no frame transaction from any announcer: the peer is kept, and the
    /// delivery completes the request.
    Refused,
}

/// Classifies the pool's refusal `error` of a delivered blob-carrying transaction,
/// which is a frame transaction when `is_frame` is set.
pub(crate) fn blob_rejection(error: &MempoolError, is_frame: bool) -> BlobRejection {
    if matches!(error, MempoolError::BlobsBundleError(_))
        || (is_frame && error.proves_frame_tx_invalid())
    {
        BlobRejection::PeerFault
    } else if error.is_local_failure() {
        BlobRejection::LocalFailure
    } else {
        BlobRejection::Refused
    }
}

// https://github.com/ethereum/devp2p/blob/master/caps/eth.md#newpooledtransactionhashes-0x08
// Broadcast message
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct NewPooledTransactionHashes {
    pub transaction_types: Bytes,
    pub transaction_sizes: Vec<usize>,
    pub transaction_hashes: Vec<H256>,
}

/// Borrowed view of a transaction with optional precomputed immutable metadata used to build
/// `NewPooledTransactionHashes` / `NewPooledTransactionHashes72` announcements without cloning
/// `Transaction` or `BlobsBundle` structs across peers.
#[derive(Debug, Clone, Copy)]
pub struct BroadcastTxView<'a> {
    pub tx: &'a Transaction,
    /// The hash the transaction is announced and tracked by, its payload hash (see
    /// [`Transaction::payload_hash`]).
    pub hash: H256,
    /// The transaction hash, which keys the pool's own records of the transaction (its
    /// blobs bundle, its place in the broadcast queue). It differs from `hash` only for
    /// an EIP-8141 frame transaction.
    pub tx_hash: H256,
    pub tx_type: u8,
    /// Precomputed canonical length for ordinary (non-blob) transactions; `None` for blob
    /// transactions whose wrapped size depends on the live mempool bundle.
    pub ordinary_canonical_len: Option<usize>,
}

impl<'a> BroadcastTxView<'a> {
    pub fn from_tx(tx: &'a Transaction) -> Self {
        Self::with_payload_hash(tx, tx.payload_hash(&NativeCrypto))
    }

    /// [`Self::from_tx`] for a pooled transaction, whose payload hash is computed once,
    /// when it is pooled.
    pub fn from_mempool_tx(tx: &'a MempoolTransaction) -> Self {
        Self::with_payload_hash(tx.transaction(), tx.payload_hash())
    }

    #[allow(clippy::as_conversions)]
    fn with_payload_hash(tx: &'a Transaction, payload_hash: H256) -> Self {
        let tx_type = tx.tx_type() as u8;
        // A blob-carrying tx (EIP-4844, or an EIP-8141 frame tx with blobs) is announced
        // at its wrapped size, which depends on the live mempool bundle.
        let ordinary_canonical_len = (!tx.is_blob_carrying()).then(|| tx.encode_canonical_len());
        Self {
            tx,
            hash: payload_hash,
            tx_hash: tx.hash(&NativeCrypto),
            tx_type,
            ordinary_canonical_len,
        }
    }
}

impl NewPooledTransactionHashes {
    /// Build from pre-computed raw fields (used when constructing trimmed announcements).
    pub fn from_raw(
        transaction_types: Bytes,
        transaction_sizes: Vec<usize>,
        transaction_hashes: Vec<H256>,
    ) -> Self {
        Self {
            transaction_types,
            transaction_sizes,
            transaction_hashes,
        }
    }

    pub fn new(
        transactions: Vec<Transaction>,
        blockchain: &Blockchain,
    ) -> Result<Self, StoreError> {
        Self::from_transactions(transactions.iter(), blockchain)
    }

    /// Build a pre-eth/72 announcement from borrowed transactions without cloning any
    /// `Transaction` or `BlobsBundle`.
    pub fn from_transactions<'a, I>(
        transactions: I,
        blockchain: &Blockchain,
    ) -> Result<Self, StoreError>
    where
        I: IntoIterator<Item = &'a Transaction>,
    {
        let iter = transactions.into_iter();
        let (lower, _) = iter.size_hint();
        let mut views = Vec::with_capacity(lower);
        for tx in iter {
            views.push(BroadcastTxView::from_tx(tx));
        }
        Self::from_tx_views(views.iter().copied(), blockchain)
    }

    /// Build a pre-eth/72 announcement from borrowed [`BroadcastTxView`]s, reusing
    /// precomputed immutable metadata for ordinary transactions while reading fresh blob
    /// bundle availability and size under a single mempool read lock.
    pub fn from_tx_views<'a, I>(views: I, blockchain: &Blockchain) -> Result<Self, StoreError>
    where
        I: IntoIterator<Item = BroadcastTxView<'a>>,
    {
        let iter = views.into_iter();
        let (lower, _) = iter.size_hint();
        let mut transaction_types = Vec::with_capacity(lower);
        let mut transaction_sizes = Vec::with_capacity(lower);
        let mut transaction_hashes = Vec::with_capacity(lower);
        for view in iter {
            // size is defined as the len of the canonical encoding of the transaction
            // as it would appear in a PooledTransactions response.
            // https://eips.ethereum.org/EIPS/eip-2718
            let transaction_size = match view.tx {
                // Blob-carrying transactions use the network (wrapped) representation
                // which includes the blobs bundle: EIP-4844 txs and EIP-8141 frame txs
                // with blobs alike.
                // https://eips.ethereum.org/EIPS/eip-4844#networking
                transaction if transaction.is_blob_carrying() => {
                    // If the bundle is gone (the tx was evicted or pulled into a payload
                    // between the broadcaster's snapshot and now) we cannot serve this tx
                    // either: `Blockchain::get_p2p_transaction_by_hash` errors out on a
                    // blob tx with no bundle, so `GetPooledTransactions` skips it. Skip it
                    // here too. Substituting an empty bundle would announce ~162 bytes for
                    // a ~137 KB transaction, and peers that check the announced size
                    // against the delivered one (geth's tx fetcher, and our own
                    // `validate_requested` below, both with an 8-byte tolerance) will
                    // disconnect us for the mismatch.
                    let Some(info) = blockchain
                        .mempool
                        .blob_announcement_info(view.tx_hash, view.hash)?
                    else {
                        continue;
                    };
                    // A tx ingested over eth/72 may hold an elided bundle (commitments
                    // and proofs, no blobs; cells travel separately). This pre-72
                    // announcement promises a full-blob delivery, but the serve path
                    // drops elided txs from pre-72 responses (`GetPooledTransactions`
                    // arm in `connection/server.rs`), so we would announce a hash we
                    // never deliver — and with a size no full-blob delivery can match.
                    // geth's tx fetcher checks a delivered tx against every peer that
                    // announced its hash, so when another peer delivers the full tx the
                    // mismatch is charged to us. Skip it, mirroring the serve path.
                    if !info.is_full_bundle {
                        continue;
                    }
                    let Some(transaction_size) =
                        wrapped_blob_carrying_canonical_len_from_sidecar_fields(
                            transaction,
                            info.sidecar_fields_rlp_len,
                        )
                    else {
                        continue;
                    };
                    transaction_size
                }
                _ => view
                    .ordinary_canonical_len
                    .unwrap_or_else(|| view.tx.encode_canonical_len()),
            };
            transaction_types.push(view.tx_type);
            transaction_hashes.push(view.hash);
            transaction_sizes.push(transaction_size);
        }
        Ok(Self {
            transaction_types: transaction_types.into(),
            transaction_sizes,
            transaction_hashes,
        })
    }

    pub fn get_transactions_to_request(
        &self,
        blockchain: &Blockchain,
        announcer: H256,
    ) -> Result<Vec<H256>, StoreError> {
        blockchain.mempool.reserve_unknown_hashes(
            &self.transaction_hashes,
            &self.transaction_types,
            &self.transaction_sizes,
            announcer,
        )
    }

    /// Extract only the entries for the given `requested` hashes from this announcement.
    /// Returns a trimmed announcement containing just those hashes with their types and sizes,
    /// in announcement order, taking the first entry of a hash announced twice.
    pub fn filter_to(&self, requested: &[H256]) -> NewPooledTransactionHashes {
        let (types, sizes, hashes) = filter_announced(
            &self.transaction_types,
            &self.transaction_sizes,
            &self.transaction_hashes,
            requested,
        );
        NewPooledTransactionHashes {
            transaction_types: types.into(),
            transaction_sizes: sizes,
            transaction_hashes: hashes,
        }
    }
}

/// The entries of an announcement whose hash is in `requested`, in announcement order and
/// once per hash. One pass over the announcement, so trimming a large one stays linear.
pub(crate) fn filter_announced(
    types: &[u8],
    sizes: &[usize],
    hashes: &[H256],
    requested: &[H256],
) -> (Vec<u8>, Vec<usize>, Vec<H256>) {
    let mut wanted: HashSet<H256> = requested.iter().copied().collect();
    let mut kept_types = Vec::with_capacity(wanted.len());
    let mut kept_sizes = Vec::with_capacity(wanted.len());
    let mut kept_hashes = Vec::with_capacity(wanted.len());
    for ((hash, tx_type), size) in hashes.iter().zip(types).zip(sizes) {
        if wanted.remove(hash) {
            kept_types.push(*tx_type);
            kept_sizes.push(*size);
            kept_hashes.push(*hash);
        }
    }
    (kept_types, kept_sizes, kept_hashes)
}

/// Decodes the `types`, `sizes` and `hashes` fields that every `NewPooledTransactionHashes`
/// version starts with. The three must announce the same number of transactions, and that is
/// checked from the RLP headers alone, before any of them is decoded, so a malformed
/// announcement is rejected without building its vectors.
pub(crate) fn decode_announced_txs(
    decoder: Decoder<'_>,
) -> Result<(Bytes, Vec<usize>, Vec<H256>, Decoder<'_>), RLPDecodeError> {
    let (types, decoder) = decoder.get_encoded_item_ref()?;
    let (sizes, decoder) = decoder.get_encoded_item_ref()?;
    let (hashes, decoder) = decoder.get_encoded_item_ref()?;

    let types_count = match decode_rlp_item(types)? {
        (false, payload, _) => payload.len(),
        (true, _, _) => return Err(RLPDecodeError::UnexpectedList),
    };
    if rlp_list_len(sizes)? != types_count || rlp_list_len(hashes)? != types_count {
        return Err(RLPDecodeError::Custom(
            "transaction_hashes, transaction_sizes and transaction_types must have the same length"
                .to_string(),
        ));
    }

    Ok((
        Bytes::decode(types)?,
        Vec::<usize>::decode(sizes)?,
        Vec::<H256>::decode(hashes)?,
        decoder,
    ))
}

/// Number of items in the RLP list `rlp`, walking their headers without decoding them.
#[allow(clippy::arithmetic_side_effects)]
fn rlp_list_len(rlp: &[u8]) -> Result<usize, RLPDecodeError> {
    let (is_list, mut items, _) = decode_rlp_item(rlp)?;
    if !is_list {
        return Err(RLPDecodeError::UnexpectedString);
    }
    let mut count = 0;
    while !items.is_empty() {
        (_, items) = get_item_with_prefix(items)?;
        count += 1;
    }
    Ok(count)
}

impl RLPxMessage for NewPooledTransactionHashes {
    const CODE: u8 = 0x08;
    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.transaction_types)
            .encode_field(&self.transaction_sizes)
            .encode_field(&self.transaction_hashes)
            .finish();

        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (transaction_types, transaction_sizes, transaction_hashes, decoder) =
            decode_announced_txs(decoder)?;
        // The announcement is exactly three fields until eth/72 adds `cell_mask`
        // (EIP-8070). Reject a longer list instead of ignoring the extra fields,
        // so a peer encoding a newer shape on this session is caught here.
        decoder.finish()?;

        Ok(Self {
            transaction_types,
            transaction_sizes,
            transaction_hashes,
        })
    }
}

// https://github.com/ethereum/devp2p/blob/master/caps/eth.md#getpooledtransactions-0x09
#[derive(Debug, Clone)]
pub struct GetPooledTransactions {
    // id is a u64 chosen by the requesting peer, the responding peer must mirror the value for the response
    // https://github.com/ethereum/devp2p/blob/master/caps/eth.md#protocol-messages
    pub id: u64,
    pub transaction_hashes: Vec<H256>,
}

impl GetPooledTransactions {
    pub fn new(id: u64, transaction_hashes: Vec<H256>) -> Self {
        Self {
            transaction_hashes,
            id,
        }
    }

    /// Answers the request from the pool. With `elide_blobs`, blob transactions are measured
    /// as an eth/72 answer carries them, without their blobs, so the response limit applies to
    /// what is actually sent.
    #[allow(clippy::expect_used)]
    pub fn handle(
        &self,
        blockchain: &Blockchain,
        elide_blobs: bool,
    ) -> Result<PooledTransactions, StoreError> {
        let cancel = CancellationToken::new();
        self.handle_cancellable(blockchain, elide_blobs, &cancel)
            .map(|opt| opt.expect("uncancelled token cannot cancel"))
    }

    /// Cooperative-cancellation variant of [`Self::handle`] used by the P2P serving limiter.
    /// Returns `Ok(None)` if `cancel` is triggered before completion.
    #[allow(clippy::arithmetic_side_effects)]
    pub fn handle_cancellable(
        &self,
        blockchain: &Blockchain,
        elide_blobs: bool,
        cancel: &CancellationToken,
    ) -> Result<Option<PooledTransactions>, StoreError> {
        let mut pooled_transactions = Vec::new();
        let lookup_limit = self.transaction_hashes.len().min(MAX_POOLED_TX_LOOKUPS);
        let mut seen = HashSet::with_capacity(lookup_limit);
        let mut bytes_used = 0usize;
        for hash in self.transaction_hashes.iter().take(MAX_POOLED_TX_LOOKUPS) {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            // Serve each requested hash at most once: a peer padding the request with duplicates
            // must not amplify the response or force repeated mempool lookups (the lookup is
            // skipped for a repeat, so an all-duplicate request costs one probe, not N).
            if !seen.insert(*hash) {
                continue;
            }
            // As per the spec, skipping unavailable transactions is perfectly acceptable,
            // for example if a transaction was taken out of the mempool due to payload
            // building after being advertised.
            let Some(tx) = blockchain.find_p2p_transaction_by_hash(hash)? else {
                continue;
            };
            // Cap the response size (geth `softResponseLimit`): stop before a tx would push the
            // response over the budget so we never emit more than a peer's inbound cap accepts.
            // Always serve at least one tx so a lone oversized (blob) tx still goes out.
            let tx_size = match &tx {
                P2PTransaction::EIP4844TransactionWithBlobs(wrapped) if elide_blobs => {
                    elided_canonical_len(wrapped)
                }
                _ => tx.encode_canonical_len(),
            };
            if !pooled_transactions.is_empty() && bytes_used + tx_size > MAX_POOLED_RESPONSE_BYTES {
                break;
            }
            bytes_used += tx_size;
            pooled_transactions.push(tx);
        }

        Ok(Some(PooledTransactions {
            id: self.id,
            pooled_transactions,
        }))
    }
}

impl RLPxMessage for GetPooledTransactions {
    const CODE: u8 = 0x09;
    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&self.transaction_hashes)
            .finish();

        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder): (u64, _) = decoder.decode_field("request-id")?;
        let (transaction_hashes, _): (Vec<H256>, _) = decoder.decode_field("transactionHashes")?;

        Ok(Self::new(id, transaction_hashes))
    }
}

// https://github.com/ethereum/devp2p/blob/master/caps/eth.md#pooledtransactions-0x0a
#[derive(Debug, Clone)]
pub struct PooledTransactions {
    // id is a u64 chosen by the requesting peer, the responding peer must mirror the value for the response
    // https://github.com/ethereum/devp2p/blob/master/caps/eth.md#protocol-messages
    pub id: u64,
    pub pooled_transactions: Vec<P2PTransaction>,
}

impl PooledTransactions {
    pub fn new(id: u64, pooled_transactions: Vec<P2PTransaction>) -> Self {
        Self {
            pooled_transactions,
            id,
        }
    }

    /// Validates that the received TXs match the request, returning each one's payload hash
    /// with its size as delivered, in wire order. A delivered transaction answers a request
    /// only if its payload hash (see [`P2PTransaction::try_payload_hash`]) is the requested
    /// hash: a variant of an EIP-8141 frame transaction that shares only its transaction hash
    /// with the requested one does not, and a frame transaction without tree hashes, which
    /// has no payload hash, proves the peer invalid.
    ///
    /// It hashes every transaction it reaches, so the answer's room is reserved first (see
    /// [`reserve_answer`]), and admission takes the hashes from here (see [`CheckedAnswer`]).
    #[allow(clippy::as_conversions, clippy::indexing_slicing)]
    pub fn validate_requested(
        &self,
        requested: &NewPooledTransactionHashes,
        fork: Fork,
    ) -> Result<Vec<(H256, usize)>, MempoolError> {
        // A well-formed response contains each requested tx at most once. Track seen hashes so
        // a peer can't send duplicates (or more txs than requested) — each would otherwise pass
        // the per-tx checks below, letting a response balloon to the frame cap regardless of
        // how little we asked for.
        let mut seen = HashSet::with_capacity(self.pooled_transactions.len());
        let mut delivered = Vec::with_capacity(self.pooled_transactions.len());
        for tx in &self.pooled_transactions {
            // Reject duplicates before any per-tx work (blob validation, hash lookup) so a peer
            // echoing the same tx N times can't force N rounds of that work — fail fast.
            let payload_hash = tx.try_payload_hash().map_err(invalid_frame_tx)?;
            if !seen.insert(payload_hash) {
                return Err(MempoolError::DuplicatePooledTx);
            }
            if let Some((blob_versioned_hashes, blobs_bundle)) = tx.blob_parts() {
                blobs_bundle.validate_cheap_for_hashes(blob_versioned_hashes, fork)?;
            }
            let Some(pos) = requested
                .transaction_hashes
                .iter()
                .position(|&hash| hash == payload_hash)
            else {
                return Err(MempoolError::RequestedPooledTxNotFound);
            };

            let expected_type = requested.transaction_types[pos];
            let expected_size = requested.transaction_sizes[pos];
            if tx.tx_type() as u8 != expected_type {
                return Err(MempoolError::InvalidPooledTxType(expected_type));
            }
            // The announced size is a soft hint, not an exact value. geth's
            // `Transaction.Size()` under-counts a v1 (EIP-7594 cell-proof) blob sidecar by
            // one byte — it omits the wrapper version byte — so a strict equality check
            // would disconnect geth peers on every v1 blob-tx announcement. Match geth's tx
            // fetcher, which tolerates up to 8 bytes of skew before treating it as a
            // violation (go-ethereum eth/fetcher/tx_fetcher.go).
            let tx_size = tx.encode_canonical_len();
            if tx_size.abs_diff(expected_size) > POOLED_TX_SIZE_TOLERANCE {
                return Err(MempoolError::InvalidPooledTxSize);
            }
            delivered.push((payload_hash, tx_size));
        }
        Ok(delivered)
    }

    /// Saves every incoming pooled transaction to the mempool.
    ///
    /// Returns the payload hashes of any transactions that could not be checked for a
    /// local failure ([`MempoolError::is_local_failure`]), such as a full KZG verification
    /// queue or a frame transaction's validation prefix that could not be simulated here,
    /// so the caller can keep/retry their alternate announcers instead of discarding them.
    pub async fn handle(
        self,
        node: &Node,
        blockchain: &Blockchain,
        is_l2_mode: bool,
    ) -> Result<Vec<H256>, MempoolError> {
        check_tree_hashes(&self.pooled_transactions)?;
        let mut overloaded = Vec::new();
        for tx in self.pooled_transactions {
            let (tx, blobs_bundle) = tx
                .into_transaction_and_blobs()
                .map_err(|error| MempoolError::StoreError(StoreError::Custom(error)))?;
            // An EIP-4844 tx or an EIP-8141 frame tx with blobs, with its sidecar.
            match blobs_bundle {
                Some(blobs_bundle) => {
                    if is_l2_mode {
                        debug!(
                            peer=%node,
                            "Rejecting blob transaction in L2 mode - blob transactions are not supported in L2",
                        );
                        continue;
                    }
                    let payload_hash = tx.payload_hash(&NativeCrypto);
                    let is_frame = matches!(tx, Transaction::FrameTransaction(_));
                    if let Err(e) = blockchain
                        .add_blob_transaction_to_pool(tx, blobs_bundle)
                        .await
                    {
                        match blob_rejection(&e, is_frame) {
                            BlobRejection::PeerFault => return Err(e),
                            BlobRejection::LocalFailure => overloaded.push(payload_hash),
                            BlobRejection::Refused => {}
                        }
                        debug!(
                            peer=%node,
                            error=%e,
                            "Error adding transaction"
                        );
                        continue;
                    }
                }
                None => {
                    let payload_hash = tx.payload_hash(&NativeCrypto);
                    let is_frame = matches!(tx, Transaction::FrameTransaction(_));
                    if let Err(e) = blockchain.add_transaction_to_pool(tx).await {
                        // EIP-8141 §Peer Handling: a provably invalid frame
                        // transaction payload disconnects the peer.
                        if is_frame && e.proves_frame_tx_invalid() {
                            return Err(e);
                        }
                        if e.is_local_failure() {
                            overloaded.push(payload_hash);
                        }
                        debug!(
                            peer=%node,
                            error=%e,
                            "Error adding transaction"
                        );
                        continue;
                    }
                }
            }
        }
        Ok(overloaded)
    }

    /// Bounded counterpart of [`Self::handle`] that routes consecutive regular-transaction
    /// runs through the shared node-wide [`TxAdmissionLimiter`] off the Tokio workers while
    /// preserving exact wire order and keeping C-KZG blob verification independent.
    /// `requested` is what checking the response against its request gave, `None` for an
    /// unsolicited one.
    pub async fn handle_bounded(
        self,
        node: &Node,
        blockchain: &Arc<Blockchain>,
        is_l2_mode: bool,
        requested: Option<CheckedAnswer>,
        limiter: &TxAdmissionLimiter,
        cancel: &CancellationToken,
    ) -> Result<PooledHandleOutcome, MempoolError> {
        handle_pooled_transactions_bounded(
            self.pooled_transactions,
            node,
            blockchain,
            is_l2_mode,
            requested,
            limiter,
            cancel,
        )
        .await
    }
}

/// An answer to one of our requests that was checked against it.
#[derive(Debug)]
pub struct CheckedAnswer {
    /// The payload hash of each transaction it delivers, in wire order, as checking the
    /// answer computed them (see [`PooledTransactions::validate_requested`]): admission
    /// pools and reports a transaction by its hash here and does not compute it again.
    pub payload_hashes: Vec<H256>,
    /// The room the answer was given before any of it was hashed (see [`reserve_answer`]).
    pub reservation: Option<TxAdmissionReservation>,
}

/// Reserves admission room for an answer to one of our requests, for all it delivers, a
/// blob-carrying transaction by its size without its sidecar. The room is reserved before
/// the answer is hashed, which checking it against its request takes, so an answer there is
/// no room for costs no hash: which transactions it delivers is then unknown, and every one
/// it was asked for is left to another announcer. An answer that delivers nothing needs no
/// room and gets `None`: it still counts as the peer's answer.
pub fn reserve_answer(
    limiter: &TxAdmissionLimiter,
    delivered: &[P2PTransaction],
) -> Result<Option<TxAdmissionReservation>, TxAdmissionError> {
    if delivered.is_empty() {
        return Ok(None);
    }
    limiter
        .try_reserve_pooled(estimated_response_bytes(delivered))
        .map(Some)
}

/// The estimated bytes of a pooled response, every transaction counted, a blob-carrying one
/// without its sidecar.
fn estimated_response_bytes(transactions: &[P2PTransaction]) -> usize {
    transactions.iter().fold(0usize, |bytes, tx| {
        bytes.saturating_add(estimated_p2p_tx_bytes(tx))
    })
}

/// Abort details when bounded pooled-transaction admission is cut short, by cancellation, a
/// blocking-worker panic or, for an unsolicited response, a lack of room, before all delivered
/// transactions were processed.
#[derive(Debug)]
pub struct PooledHandleAbort {
    pub error: TxAdmissionError,
    /// Payload hashes of delivered transactions in this response that were not processed
    /// before aborting, so the caller can retry them on alternate announcers before
    /// disconnecting.
    pub unprocessed: Vec<H256>,
}

/// Outcome of bounded pooled-transaction admission for both pre-72 and eth/72 responses.
#[derive(Debug, Default)]
pub struct PooledHandleOutcome {
    /// Payload hashes of an answer's transactions skipped for lack of local capacity, the
    /// KZG verification queue's above all, or for another failure of this node
    /// ([`MempoolError::is_local_failure`]) (callers keep and retry alternate announcers).
    pub overloaded: Vec<H256>,
    /// Set if admission did not reach the end of the response (see [`PooledHandleAbort`]).
    pub aborted: Option<PooledHandleAbort>,
}

/// The error a frame transaction without EIP-8141 tree hashes gives: a malformed proof
/// claim or a fee field of 2**128 or more, which static validation refuses, so the
/// transaction proves the peer that sent it invalid (EIP-8141 §Peer Handling).
pub(crate) fn invalid_frame_tx(error: FrameHashError) -> MempoolError {
    MempoolError::InvalidFrameTransaction(error.to_string())
}

/// Checks, without hashing, that every frame transaction of a pooled response has tree
/// hashes, before anything of it is reserved, tracked or admitted: one without them has no
/// payload hash to be tracked by, and proves the peer invalid (see [`invalid_frame_tx`]).
pub(crate) fn check_tree_hashes(transactions: &[P2PTransaction]) -> Result<(), MempoolError> {
    transactions
        .iter()
        .try_for_each(|tx| tx.check_hashable().map_err(invalid_frame_tx))
}

/// How a quantum of regular pooled transactions ended.
enum QuantumEnd {
    /// Every transaction of the quantum was processed.
    Done,
    /// Cancellation stopped it before every transaction was processed.
    Cancelled,
    /// A frame transaction proved invalid (EIP-8141 §Peer Handling); the rest
    /// was not processed.
    Invalid(MempoolError),
}

/// What a quantum has done with its transactions so far. Its worker updates it after each
/// one, so it holds whatever ends the quantum: a cancelled or panicked one returns nothing.
#[derive(Default)]
struct QuantumProgress {
    /// How many of its transactions, in order, were processed.
    processed: usize,
    /// The positions, among those, of the transactions refused for a failure of this node.
    local_failures: Vec<usize>,
}

/// Adds a regular transaction to the pool, under its payload hash when that is known.
type AdmitTransaction =
    Arc<dyn Fn(Transaction, Option<H256>) -> Result<H256, MempoolError> + Send + Sync>;

/// Processes a `PooledTransactions` / `PooledTransactions72` list in exact wire order:
/// - Consecutive regular transactions are batched through `limiter` on Tokio's blocking pool
///   in bounded quanta, releasing the regular permit BEFORE any blob transaction enters
///   `add_blob_transaction_to_pool` (keeping KZG verification independent), and an answer's
///   queue reservation once no regular transaction is left.
/// - Exact `TryInto<Transaction>` conversion error position (e.g. `FeeTokenTransaction`) and
///   same-nonce / cumulative-balance ordering across categories are preserved.
///
/// An answer to a request comes with the hashes and the room checking it gave (`requested`),
/// so nothing here computes a payload hash to pool or report a transaction. An unsolicited
/// response has neither. It competes for room under the stricter detached limits, for all it
/// holds and before any of it is hashed, its blob commitments included: without room it is
/// dropped whole. Nothing it leaves unprocessed is reported.
pub(crate) async fn handle_pooled_transactions_bounded(
    pooled_transactions: Vec<P2PTransaction>,
    node: &Node,
    blockchain: &Arc<Blockchain>,
    is_l2_mode: bool,
    requested: Option<CheckedAnswer>,
    limiter: &TxAdmissionLimiter,
    cancel: &CancellationToken,
) -> Result<PooledHandleOutcome, MempoolError> {
    let pool = Arc::clone(blockchain);
    handle_pooled_transactions_with(
        pooled_transactions,
        node,
        blockchain,
        is_l2_mode,
        requested,
        limiter,
        cancel,
        Arc::new(move |tx, payload_hash| {
            pool.add_transaction_to_pool_sync_with_payload_hash(tx, payload_hash)
        }),
    )
    .await
}

/// [`handle_pooled_transactions_bounded`], adding the regular transactions with `admit`.
#[allow(clippy::arithmetic_side_effects, clippy::too_many_arguments)]
async fn handle_pooled_transactions_with(
    pooled_transactions: Vec<P2PTransaction>,
    node: &Node,
    blockchain: &Arc<Blockchain>,
    is_l2_mode: bool,
    requested: Option<CheckedAnswer>,
    limiter: &TxAdmissionLimiter,
    cancel: &CancellationToken,
    admit: AdmitTransaction,
) -> Result<PooledHandleOutcome, MempoolError> {
    check_tree_hashes(&pooled_transactions)?;
    let mut outcome = PooledHandleOutcome::default();
    let peer_label = node.to_string();

    // Mixed blob+regular responses never retain uncharged regular tails in memory while
    // awaiting KZG verification or a regular permit: room for them is held from here on.
    // Active CPU permits are still acquired only during regular quanta (never held during
    // KZG), and an answer's reservation is dropped as soon as the last regular tx finishes.
    let is_regular = |tx: &P2PTransaction| tx.blob_parts().is_none();
    let mut remaining_regular_count = pooled_transactions
        .iter()
        .filter(|tx| is_regular(tx))
        .count();
    // Each transaction, with its payload hash when it answers a request.
    let pooled: Vec<(P2PTransaction, Option<H256>)>;
    let mut reservation: Option<TxAdmissionReservation>;
    // An unsolicited response is hashed as each of its transactions is admitted, so it keeps
    // its room to the end, KZG verification included. The KZG queue takes fewer jobs than
    // there are detached batches, so waiting for it cannot leave gossip without room.
    let keeps_room = requested.is_none();
    match requested {
        Some(answer) => {
            if answer.payload_hashes.len() != pooled_transactions.len() {
                return Err(MempoolError::StoreError(StoreError::Custom(format!(
                    "an answer of {} transactions was checked as one of {}",
                    pooled_transactions.len(),
                    answer.payload_hashes.len()
                ))));
            }
            reservation = answer.reservation;
            pooled = pooled_transactions
                .into_iter()
                .zip(answer.payload_hashes.into_iter().map(Some))
                .collect();
        }
        None => {
            reservation = None;
            if !pooled_transactions.is_empty() {
                let bytes = estimated_response_bytes(&pooled_transactions);
                match limiter.try_reserve_detached(node.node_id(), bytes) {
                    Ok(room) => reservation = Some(room),
                    Err(error) => {
                        debug!(
                            peer=%peer_label,
                            count=pooled_transactions.len(),
                            bytes,
                            reason=?error,
                            "Dropping an unsolicited pooled transactions response: no admission room"
                        );
                        outcome.aborted = Some(PooledHandleAbort {
                            error,
                            unprocessed: Vec::new(),
                        });
                        return Ok(outcome);
                    }
                }
            }
            pooled = pooled_transactions
                .into_iter()
                .map(|tx| (tx, None))
                .collect();
        }
    }
    // An answer of blob-carrying transactions alone needed its room to be hashed only.
    if remaining_regular_count == 0 && !keeps_room {
        drop(reservation.take());
    }

    let mut iter = pooled.into_iter().peekable();

    while iter.peek().is_some() {
        if cancel.is_cancelled() {
            outcome.aborted = Some(PooledHandleAbort {
                error: TxAdmissionError::Cancelled,
                unprocessed: iter.filter_map(|(_, hash)| hash).collect(),
            });
            return Ok(outcome);
        }

        // An EIP-4844 tx or an EIP-8141 frame tx with blobs, with its sidecar.
        if iter.peek().is_some_and(|(tx, _)| !is_regular(tx)) {
            let Some((p2p_tx, payload_hash)) = iter.next() else {
                continue;
            };
            let (tx, Some(blobs_bundle)) = p2p_tx
                .into_transaction_and_blobs()
                .map_err(|error| MempoolError::StoreError(StoreError::Custom(error)))?
            else {
                continue;
            };
            if is_l2_mode {
                debug!(
                    peer=%peer_label,
                    "Rejecting blob transaction in L2 mode - blob transactions are not supported in L2",
                );
                continue;
            }
            let is_frame = matches!(tx, Transaction::FrameTransaction(_));
            if let Err(e) = blockchain
                .add_blob_transaction_to_pool_with_payload_hash(tx, payload_hash, blobs_bundle)
                .await
            {
                match blob_rejection(&e, is_frame) {
                    BlobRejection::PeerFault => return Err(e),
                    BlobRejection::LocalFailure => outcome.overloaded.extend(payload_hash),
                    BlobRejection::Refused => {}
                }
                debug!(
                    peer=%peer_label,
                    error=%e,
                    "Error adding transaction"
                );
            }
            continue;
        }

        // Collect a consecutive wire-order run of regular transactions. If an unsupported
        // variant fails `TryInto<Transaction>` mid-run, flush the preceding valid regular txs
        // first so the error fires at the exact wire position.
        let mut regular_run: Vec<(Transaction, Option<H256>)> = Vec::new();
        let mut deferred_convert_err: Option<String> = None;
        while let Some((tx, hash)) = iter.next_if(|(tx, _)| is_regular(tx)) {
            remaining_regular_count = remaining_regular_count.saturating_sub(1);
            match TryInto::<Transaction>::try_into(tx) {
                Ok(regular_tx) => regular_run.push((regular_tx, hash)),
                Err(err) => {
                    deferred_convert_err = Some(err);
                    break;
                }
            }
        }

        if let Some(reservation) = reservation.as_ref() {
            let mut remaining = regular_run.into_iter();
            while remaining.len() > 0 {
                let chunk: Vec<(Transaction, Option<H256>)> = remaining
                    .by_ref()
                    .take(MAX_TXS_PER_ADMISSION_QUANTUM)
                    .collect();
                let chunk_hashes: Vec<Option<H256>> = chunk.iter().map(|(_, hash)| *hash).collect();
                let progress = Arc::new(Mutex::new(QuantumProgress::default()));
                let progress_in_worker = Arc::clone(&progress);
                let admit = Arc::clone(&admit);
                let peer_for_worker = peer_label.clone();

                let ended = limiter
                    .run_quantum(reservation, cancel, move |cancel| {
                        for (index, (tx, payload_hash)) in chunk.into_iter().enumerate() {
                            if cancel.is_cancelled() {
                                return QuantumEnd::Cancelled;
                            }
                            let is_frame = matches!(tx, Transaction::FrameTransaction(_));
                            let mut local_failure = false;
                            if let Err(e) = admit(tx, payload_hash) {
                                // EIP-8141 §Peer Handling: a provably invalid frame
                                // transaction payload disconnects the peer.
                                if is_frame && e.proves_frame_tx_invalid() {
                                    return QuantumEnd::Invalid(e);
                                }
                                local_failure = e.is_local_failure();
                                debug!(
                                    peer=%peer_for_worker,
                                    error=%e,
                                    "Error adding transaction"
                                );
                            }
                            let mut progress =
                                progress_in_worker.lock().unwrap_or_else(|e| e.into_inner());
                            progress.processed += 1;
                            if local_failure {
                                progress.local_failures.push(index);
                            }
                        }
                        QuantumEnd::Done
                    })
                    .await;
                // `run_quantum` returns once its worker has exited, so this is final.
                let QuantumProgress {
                    processed,
                    local_failures,
                } = std::mem::take(&mut *progress.lock().unwrap_or_else(|e| e.into_inner()));
                // A transaction refused for a failure of this node, which says nothing about
                // it, does not complete the request, however the quantum ended: it is asked
                // for again from its other announcers.
                outcome.overloaded.extend(
                    local_failures
                        .into_iter()
                        .filter_map(|index| chunk_hashes.get(index).copied().flatten()),
                );
                let error = match ended {
                    Ok(QuantumEnd::Done) => continue,
                    Ok(QuantumEnd::Invalid(invalid)) => return Err(invalid),
                    Ok(QuantumEnd::Cancelled) => TxAdmissionError::Cancelled,
                    Err(error) => error,
                };
                let unprocessed = chunk_hashes
                    .into_iter()
                    .skip(processed)
                    .chain(remaining.map(|(_, hash)| hash))
                    .chain(iter.map(|(_, hash)| hash))
                    .flatten()
                    .collect();
                outcome.aborted = Some(PooledHandleAbort { error, unprocessed });
                return Ok(outcome);
            }
        } else {
            // An answer has room for all it delivers (see `reserve_answer`). One handed over
            // without it is left to other announcers, not dropped as if it were admitted.
            outcome
                .overloaded
                .extend(regular_run.into_iter().filter_map(|(_, hash)| hash));
        }
        // Release an answer's reservation immediately once no regular transactions remain in
        // `iter` (before any trailing blob transactions enter KZG verification).
        if remaining_regular_count == 0 && !keeps_room {
            drop(reservation.take());
        }

        if let Some(error) = deferred_convert_err {
            return Err(MempoolError::StoreError(StoreError::Custom(error)));
        }
    }

    Ok(outcome)
}

impl RLPxMessage for PooledTransactions {
    const CODE: u8 = 0x0A;
    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&self.pooled_transactions)
            .finish();
        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        // Reject an oversized response by its declared decompressed length before allocating and
        // materializing the transaction list (which for blob txs pulls large sidecars into
        // memory). See `MAX_POOLED_TRANSACTIONS_BYTES`.
        let decompressed_data = snappy_decompress_bounded(msg_data, MAX_POOLED_TRANSACTIONS_BYTES)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder): (u64, _) = decoder.decode_field("request-id")?;
        let (pooled_transactions, _): (Vec<P2PTransaction>, _) =
            decoder.decode_field("pooledTransactions")?;

        Ok(Self::new(id, pooled_transactions))
    }
}

/// A frame transaction of `sender` whose leading proof frame carries `proof`: variants
/// built with proofs of the same length share their transaction hash and differ in their
/// payload hash. Never valid (the proof proves nothing), which the request, delivery and
/// relay paths that track transactions by hash do not need.
#[cfg(test)]
pub(crate) fn frame_tx_variant(
    sender: ethrex_common::Address,
    proof: &[u8],
) -> ethrex_common::types::FrameTransaction {
    use ethrex_common::types::{
        APPROVE_EXECUTION_AND_PAYMENT, FRAME_TX_SECP256K1_VERIFIER, Frame, FrameMode,
        FrameTransaction,
    };
    let mut data = vec![32u8, 32];
    data.extend_from_slice(H256::from(sender).as_bytes());
    data.extend_from_slice(&[0u8; 32]);
    data.extend_from_slice(proof);
    FrameTransaction {
        chain_id: ethrex_common::U256::one(),
        sender,
        frames: vec![
            Frame {
                mode: u8::from(FrameMode::Proof),
                flags: 0,
                target: FRAME_TX_SECP256K1_VERIFIER,
                gas_limit: 3_100,
                data: Bytes::from(data),
                ..Default::default()
            },
            Frame {
                mode: u8::from(FrameMode::Verify),
                flags: APPROVE_EXECUTION_AND_PAYMENT,
                target: sender,
                gas_limit: 50_000,
                ..Default::default()
            },
        ],
        max_fee: ethrex_common::U256::from(1_000_000u64),
        max_priority_fee_per_gas: ethrex_common::U256::from(1_000u64),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rlpx::eth::eth72::transactions::{
        NewPooledTransactionHashes72, PooledTransactions72,
    };
    use ethrex_common::types::EIP1559Transaction;
    use ethrex_rlp::encode::RLPEncode;

    /// A compressed announcement with `types`, `sizes` and `hashes` as given, so the field
    /// lengths can disagree, plus an empty `cell_mask` when `eth72` is set. Each hash is
    /// `hash_len` bytes long: a wrong length can only be caught by decoding the item.
    fn raw_announcement(
        types: usize,
        sizes: usize,
        hashes: usize,
        hash_len: usize,
        eth72: bool,
    ) -> Vec<u8> {
        let hashes: Vec<Bytes> = (0..hashes)
            .map(|i| Bytes::from(vec![i as u8 + 1; hash_len]))
            .collect();
        let mut encoded = vec![];
        let encoder = Encoder::new(&mut encoded)
            .encode_field(&Bytes::from(vec![2u8; types]))
            .encode_field(&vec![100usize; sizes])
            .encode_field(&hashes);
        if eth72 {
            encoder.encode_field(&Bytes::new()).finish();
        } else {
            encoder.finish();
        }
        snappy_compress(encoded).unwrap()
    }

    fn decode_announcement(msg: &[u8], eth72: bool) -> Result<usize, RLPDecodeError> {
        if eth72 {
            NewPooledTransactionHashes72::decode(msg).map(|a| a.transaction_hashes.len())
        } else {
            NewPooledTransactionHashes::decode(msg).map(|a| a.transaction_hashes.len())
        }
    }

    /// A compressed `Transactions` message listing `elements`, each already RLP, and
    /// followed by `trailing` bytes.
    fn raw_transactions(elements: &[Vec<u8>], trailing: &[u8]) -> Vec<u8> {
        let mut encoded = vec![];
        elements
            .iter()
            .fold(Encoder::new(&mut encoded), |encoder, element| {
                encoder.encode_raw(element)
            })
            .finish();
        encoded.extend_from_slice(trailing);
        snappy_compress(encoded).unwrap()
    }

    /// A type-6 element whose payload is a list holding one empty string: no frame
    /// transaction decodes from it.
    const MALFORMED_FRAME_TX: [u8; 4] = [0x83, 0x06, 0xc1, 0x80];

    fn listed_transactions() -> Vec<Vec<u8>> {
        [
            Transaction::EIP1559Transaction(EIP1559Transaction::default()),
            Transaction::FrameTransaction(frame_tx_variant(
                ethrex_common::Address::repeat_byte(0x5e),
                &[0xab; 65],
            )),
        ]
        .iter()
        .map(|tx| tx.encode_to_vec())
        .collect()
    }

    #[test]
    fn a_transactions_message_decodes_every_element() {
        let decoded = Transactions::decode(&raw_transactions(&listed_transactions(), &[]))
            .expect("well-formed transactions");
        assert_eq!(decoded.transactions.len(), 2);
        assert!(matches!(
            decoded.transactions[1],
            Transaction::FrameTransaction(_)
        ));
    }

    #[test]
    fn a_transactions_message_with_a_malformed_element_is_malformed() {
        let valid = listed_transactions();
        let malformed = MALFORMED_FRAME_TX.to_vec();
        let cases = [
            ("first", vec![malformed.clone(), valid[0].clone()]),
            ("later", vec![valid[0].clone(), valid[1].clone(), malformed]),
        ];
        for (position, elements) in cases {
            let message = raw_transactions(&elements, &[]);
            let decoded = Transactions::decode(&message);
            assert!(
                decoded.is_err(),
                "a malformed {position} element was not an error: {decoded:?}"
            );
            // The connection decodes it as a malformed message too.
            let version = crate::rlpx::message::EthCapVersion::V68;
            let decoded = crate::rlpx::message::Message::decode(
                version.eth_capability_offset() + Transactions::CODE,
                &message,
                version,
                None,
            );
            assert!(
                decoded.is_err(),
                "the connection decoded a malformed {position} element"
            );
        }
    }

    #[test]
    fn a_transactions_message_with_bytes_after_its_list_is_malformed() {
        let decoded = Transactions::decode(&raw_transactions(&listed_transactions(), &[0x80]));
        assert!(decoded.is_err(), "trailing bytes were ignored: {decoded:?}");
    }

    #[test]
    fn a_blob_rejection_tells_a_peer_fault_from_a_local_failure() {
        use ethrex_common::types::BlobsBundleError;
        for is_frame in [false, true] {
            let invalid_sidecar =
                MempoolError::BlobsBundleError(BlobsBundleError::BlobToCommitmentAndProofError);
            assert_eq!(
                blob_rejection(&invalid_sidecar, is_frame),
                BlobRejection::PeerFault
            );
            for local in [
                MempoolError::KzgVerificationOverloaded,
                MempoolError::KzgVerificationUnavailable("the limiter is closed".into()),
                // A read of the node's store, the fork read before the sidecar is
                // verified among them, failing says nothing about the delivery.
                MempoolError::StoreError(StoreError::Custom("the store is unreadable".into())),
                // The head changed under every validation of a frame transaction.
                MempoolError::FrameTxHeadChanged,
            ] {
                assert_eq!(
                    blob_rejection(&local, is_frame),
                    BlobRejection::LocalFailure,
                    "{local:?}"
                );
            }
            assert_eq!(
                blob_rejection(&MempoolError::NotEnoughBalance, is_frame),
                BlobRejection::Refused
            );
        }
        // A frame transaction's provably invalid payload disconnects its peer.
        assert_eq!(
            blob_rejection(&MempoolError::InvalidFrameProof, true),
            BlobRejection::PeerFault
        );
    }

    #[test]
    fn announcements_with_matching_field_lengths_decode() {
        for eth72 in [false, true] {
            assert_eq!(
                decode_announcement(&raw_announcement(3, 3, 3, 32, eth72), eth72),
                Ok(3)
            );
        }
    }

    #[test]
    fn announcements_with_mismatched_field_lengths_are_rejected() {
        let mismatch = || {
            RLPDecodeError::Custom(
                "transaction_hashes, transaction_sizes and transaction_types must have the same length"
                    .to_string(),
            )
        };
        for eth72 in [false, true] {
            for (types, sizes, hashes) in [(2, 3, 3), (3, 2, 3), (3, 3, 2), (0, 0, 1)] {
                assert_eq!(
                    decode_announcement(&raw_announcement(types, sizes, hashes, 32, eth72), eth72),
                    Err(mismatch()),
                    "types {types}, sizes {sizes}, hashes {hashes}, eth72 {eth72}"
                );
            }
            // The lengths are compared before any hash is decoded: 31-byte hashes are only
            // caught by decoding them, so a mismatch must be reported first.
            assert_eq!(
                decode_announcement(&raw_announcement(2, 2, 3, 31, eth72), eth72),
                Err(mismatch())
            );
            assert_ne!(
                decode_announcement(&raw_announcement(3, 3, 3, 31, eth72), eth72),
                Err(mismatch())
            );
        }
    }

    #[test]
    fn filter_to_keeps_announcement_order_and_first_entries() {
        let h = |n| H256::from_low_u64_be(n);
        let announcement = NewPooledTransactionHashes::from_raw(
            vec![0u8, 1, 2, 3].into(),
            vec![10, 11, 12, 13],
            vec![h(1), h(2), h(3), h(2)],
        );
        let trimmed = announcement.filter_to(&[h(3), h(2), h(9)]);
        assert_eq!(trimmed.transaction_hashes, vec![h(2), h(3)]);
        assert_eq!(trimmed.transaction_types.as_ref(), &[1, 2]);
        assert_eq!(trimmed.transaction_sizes, vec![11, 12]);
    }

    fn p2p_tx(nonce: u64) -> P2PTransaction {
        P2PTransaction::EIP1559Transaction(EIP1559Transaction {
            nonce,
            ..Default::default()
        })
    }

    fn announcement_for(txs: &[P2PTransaction]) -> NewPooledTransactionHashes {
        NewPooledTransactionHashes::from_raw(
            txs.iter()
                .map(|t| t.tx_type() as u8)
                .collect::<Vec<_>>()
                .into(),
            txs.iter().map(|t| t.encode_canonical_len()).collect(),
            txs.iter().map(|t| t.try_payload_hash().unwrap()).collect(),
        )
    }

    #[test]
    fn validate_requested_accepts_each_requested_tx_once() {
        let txs = vec![p2p_tx(0), p2p_tx(1)];
        let announced = announcement_for(&txs);
        let delivered: Vec<(H256, usize)> = txs
            .iter()
            .map(|tx| (tx.try_payload_hash().unwrap(), tx.encode_canonical_len()))
            .collect();
        let response = PooledTransactions::new(0, txs);
        assert_eq!(
            response
                .validate_requested(&announced, Fork::Cancun)
                .unwrap(),
            delivered,
            "each delivered tx with its size as delivered, in wire order"
        );
    }

    #[test]
    fn validate_requested_rejects_duplicate_tx() {
        // We requested one tx; the peer echoes it twice. Both copies pass the per-tx type/size
        // checks, so without the duplicate guard the response could balloon past what we asked.
        let announced = announcement_for(&[p2p_tx(0)]);
        let response = PooledTransactions::new(0, vec![p2p_tx(0), p2p_tx(0)]);
        assert!(matches!(
            response.validate_requested(&announced, Fork::Cancun),
            Err(MempoolError::DuplicatePooledTx)
        ));
    }

    #[tokio::test]
    async fn unsolicited_pooled_transactions_cannot_consume_reserved_pooled_headroom() {
        use crate::rlpx::tx_admission::TxAdmissionConfig;
        use ethrex_common::types::EIP1559Transaction;
        use ethrex_storage::{EngineType, Store};
        use tokio_util::sync::CancellationToken;

        let store = Store::new("memory", EngineType::InMemory).expect("store");
        let blockchain = Arc::new(Blockchain::default_with_store(store));
        let node = Node::from_enode_url(
            "enode://d860a01f9722d78051619d1e2351aba3f43f943f6f00718d1b9baa4101932a1f5011f16bb2b1bb35db20d6fe28fa0bf09636d26a87d31de9ec6203eeedb1f666@127.0.0.1:30303",
        )
        .expect("node");

        // Detached budget allows 1 batch / 1024B; pooled headroom adds 1 batch / 1024B more.
        let limiter = TxAdmissionLimiter::new(TxAdmissionConfig {
            active_permits: 1,
            max_pending_batches: 2,
            max_detached_batches: 1,
            max_pending_bytes: 2048,
            max_detached_bytes: 1024,
            max_detached_batches_per_peer: 1,
            max_detached_bytes_per_peer: 1024,
        });
        let other_peer = H256::from_low_u64_be(0x99);
        // Saturate the entire detached budget so only pooled headroom remains.
        let _detached = limiter
            .try_reserve_detached(other_peer, 1024)
            .expect("detached");

        let big_tx = P2PTransaction::EIP1559Transaction(EIP1559Transaction {
            nonce: 0,
            data: Bytes::from(vec![0xab; 1200]),
            ..Default::default()
        });
        let cancel = CancellationToken::new();

        // An unsolicited response must NOT consume the reserved pooled headroom, and reports
        // none of its overloaded regular txs.
        let unsolicited_outcome = PooledTransactions::new(7, vec![big_tx.clone()])
            .handle_bounded(&node, &blockchain, false, None, &limiter, &cancel)
            .await
            .expect("unsolicited handled");
        assert!(unsolicited_outcome.overloaded.is_empty());
        assert_eq!(limiter.pending_batches(), 1);
        assert_eq!(limiter.pending_bytes(), 1024);

        // A request's answer CAN use the reserved pooled headroom (even though the detached
        // budget is saturated), and gets no room if it exceeds what is left of it.
        assert_eq!(
            reserve_answer(&limiter, &[big_tx]).unwrap_err(),
            TxAdmissionError::Overloaded
        );
        assert_eq!(limiter.pending_batches(), 1);

        let small_tx = p2p_tx(1);
        let requested = CheckedAnswer {
            payload_hashes: vec![small_tx.try_payload_hash().unwrap()],
            reservation: reserve_answer(&limiter, std::slice::from_ref(&small_tx))
                .expect("the pooled headroom"),
        };
        assert_eq!(limiter.pending_batches(), 2);
        let requested_outcome = PooledTransactions::new(9, vec![small_tx])
            .handle_bounded(
                &node,
                &blockchain,
                false,
                Some(requested),
                &limiter,
                &cancel,
            )
            .await
            .expect("requested handled");
        assert!(requested_outcome.overloaded.is_empty());
        assert!(requested_outcome.aborted.is_none());
        assert_eq!(
            limiter.pending_batches(),
            1,
            "the answer's room is released"
        );
    }

    /// An answer's room is its whole footprint, every transaction counted: a blob-carrying
    /// one without its sidecar, which hashing it does not read. An empty answer takes none,
    /// however full the queue is.
    #[test]
    fn an_answer_reserves_room_for_every_transaction_it_delivers() {
        use crate::rlpx::tx_admission::TxAdmissionConfig;
        use ethrex_common::types::{BYTES_PER_BLOB, BlobsBundle, WrappedFrameTransaction};

        let sender = ethrex_common::Address::from_low_u64_be(0x5e);
        let with_blobs = P2PTransaction::FrameTransactionWithBlobs(WrappedFrameTransaction {
            tx: super::frame_tx_variant(sender, &[1; 65]),
            wrapper_version: None,
            blobs_bundle: BlobsBundle {
                blobs: vec![[0; BYTES_PER_BLOB]],
                commitments: vec![[0; 48]],
                proofs: vec![[0; 48]],
                version: 0,
            },
        });
        let answer = [p2p_tx(0), with_blobs];
        let bytes: usize = answer.iter().map(estimated_p2p_tx_bytes).sum();
        assert!(bytes < BYTES_PER_BLOB, "{bytes}");

        let limiter = |max_pending_bytes: usize| {
            TxAdmissionLimiter::new(TxAdmissionConfig {
                max_pending_batches: 1,
                max_pending_bytes,
                ..TxAdmissionConfig::for_cpus(6)
            })
        };
        assert_eq!(
            reserve_answer(&limiter(bytes - 1), &answer).unwrap_err(),
            TxAdmissionError::Overloaded
        );
        let limiter = limiter(bytes);
        let room = reserve_answer(&limiter, &answer).expect("it just fits");
        assert!(room.is_some());
        assert_eq!(limiter.pending_bytes(), bytes);
        // The queue is full: only an empty answer goes on.
        assert_eq!(
            reserve_answer(&limiter, &[p2p_tx(1)]).unwrap_err(),
            TxAdmissionError::Overloaded
        );
        assert!(reserve_answer(&limiter, &[]).expect("no room").is_none());
        drop(room);
        assert_eq!(limiter.pending_bytes(), 0);
    }

    /// The room of a response to no request is its whole footprint as well, its blob-carrying
    /// transactions counted. With a byte less it is dropped whole, before their commitments,
    /// mismatched here, are hashed, and nothing of it is reported. An empty one takes none.
    #[tokio::test]
    async fn an_unsolicited_response_needs_room_for_every_transaction_it_holds() {
        use crate::rlpx::tx_admission::TxAdmissionConfig;
        use ethrex_common::types::{
            BYTES_PER_BLOB, BlobsBundle, CELLS_PER_EXT_BLOB, EIP4844Transaction,
            WrappedEIP4844Transaction,
        };
        use ethrex_storage::{EngineType, Store};

        let blockchain = Arc::new(Blockchain::default_with_store(
            Store::new("memory", EngineType::InMemory).expect("store"),
        ));
        let node = Node::from_enode_url(
            "enode://d860a01f9722d78051619d1e2351aba3f43f943f6f00718d1b9baa4101932a1f5011f16bb2b1bb35db20d6fe28fa0bf09636d26a87d31de9ec6203eeedb1f666@127.0.0.1:30303",
        )
        .expect("node");
        let mismatched = P2PTransaction::EIP4844TransactionWithBlobs(WrappedEIP4844Transaction {
            tx: EIP4844Transaction {
                blob_versioned_hashes: vec![H256::repeat_byte(0x01)],
                ..Default::default()
            },
            wrapper_version: Some(1),
            blobs_bundle: BlobsBundle {
                blobs: vec![[0; BYTES_PER_BLOB]],
                commitments: vec![[0; 48]],
                proofs: vec![[0; 48]; CELLS_PER_EXT_BLOB],
                version: 1,
            },
        });
        for response in [
            vec![mismatched.clone()],
            vec![p2p_tx(0), mismatched.clone()],
            vec![mismatched, p2p_tx(0)],
        ] {
            let bytes: usize = response.iter().map(estimated_p2p_tx_bytes).sum();
            for room in [bytes - 1, bytes] {
                let limiter = TxAdmissionLimiter::new(TxAdmissionConfig {
                    max_detached_bytes_per_peer: room,
                    ..TxAdmissionConfig::for_cpus(6)
                });
                let outcome = PooledTransactions::new(7, response.clone())
                    .handle_bounded(
                        &node,
                        &blockchain,
                        false,
                        None,
                        &limiter,
                        &CancellationToken::new(),
                    )
                    .await;
                if room == bytes {
                    assert!(
                        matches!(outcome, Err(MempoolError::BlobsBundleError(_))),
                        "{outcome:?}"
                    );
                } else {
                    let outcome = outcome.expect("dropped");
                    let abort = outcome.aborted.expect("no room");
                    assert_eq!(abort.error, TxAdmissionError::Overloaded);
                    assert!(abort.unprocessed.is_empty() && outcome.overloaded.is_empty());
                    assert_eq!(limiter.quanta_run(), 0);
                }
                assert_eq!(limiter.pending_batches(), 0);
            }
        }

        let closed = TxAdmissionLimiter::for_cpus(6);
        closed.close();
        let outcome = PooledTransactions::new(7, vec![])
            .handle_bounded(
                &node,
                &blockchain,
                false,
                None,
                &closed,
                &CancellationToken::new(),
            )
            .await
            .expect("nothing to admit");
        assert!(outcome.aborted.is_none());
    }

    #[test]
    fn get_pooled_transactions_caps_lookups_at_max_pooled_tx_lookups() {
        use ethrex_common::{Address, types::MempoolTransaction};
        use ethrex_storage::{EngineType, Store};

        let store = Store::new("memory", EngineType::InMemory).expect("store");
        let blockchain = Blockchain::default_with_store(store);

        // Insert 300 distinct transactions into the mempool.
        let mut real_hashes = Vec::with_capacity(300);
        for i in 0..300u64 {
            let sender = Address::from_low_u64_be(i + 1);
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                nonce: i,
                ..Default::default()
            });
            let hash = tx.hash(&NativeCrypto);
            blockchain
                .mempool
                .add_transaction(
                    hash,
                    sender,
                    MempoolTransaction::new(tx, sender).unwrap(),
                    None,
                    None,
                )
                .expect("insert tx");
            real_hashes.push(hash);
        }

        // Case 1: 256 missing hashes followed by a real hash at index 256 (plus 1,743 more misses
        // for 2,000 total). Lookups must stop after MAX_POOLED_TX_LOOKUPS (256), so the real tx
        // at index 256 is never probed or returned.
        let mut hashes = (0..MAX_POOLED_TX_LOOKUPS)
            .map(|i| H256::from_low_u64_be(0x10_0000 + i as u64))
            .collect::<Vec<_>>();
        hashes.push(real_hashes[0]);
        hashes.extend(
            (0..(2000 - hashes.len())).map(|i| H256::from_low_u64_be(0x20_0000 + i as u64)),
        );
        assert_eq!(hashes.len(), 2000);

        let response = GetPooledTransactions::new(42, hashes)
            .handle(&blockchain, false)
            .expect("handle");
        assert_eq!(response.id, 42);
        assert!(
            response.pooled_transactions.is_empty(),
            "tx past index MAX_POOLED_TX_LOOKUPS must not be looked up"
        );

        // Case 2: Requesting all 300 real txs returns at most MAX_POOLED_TX_LOOKUPS (256),
        // preserving exact request order for the first 256 hashes.
        let response = GetPooledTransactions::new(43, real_hashes.clone())
            .handle(&blockchain, false)
            .expect("handle");
        let returned_hashes: Vec<H256> = response
            .pooled_transactions
            .iter()
            .map(|tx| tx.try_payload_hash().unwrap())
            .collect();
        assert_eq!(returned_hashes, real_hashes[..MAX_POOLED_TX_LOOKUPS]);

        // Case 3: Cooperative cancellation aborts immediately without probing.
        let cancel = CancellationToken::new();
        cancel.cancel();
        let cancelled = GetPooledTransactions::new(44, real_hashes)
            .handle_cancellable(&blockchain, false, &cancel)
            .expect("handle_cancellable");
        assert!(cancelled.is_none());
    }

    /// Two variants of one frame transaction, as P2P transactions: their transaction
    /// hash, shared, and each one's payload hash.
    fn frame_variants() -> (P2PTransaction, P2PTransaction, H256) {
        let sender = ethrex_common::Address::from_low_u64_be(0x5e);
        let valid = super::frame_tx_variant(sender, &[1; 65]);
        let other = super::frame_tx_variant(sender, &[2; 65]);
        let tx_hash = Transaction::FrameTransaction(valid.clone()).hash(&NativeCrypto);
        assert_eq!(
            Transaction::FrameTransaction(other.clone()).hash(&NativeCrypto),
            tx_hash
        );
        let (valid, other) = (
            P2PTransaction::FrameTransaction(valid),
            P2PTransaction::FrameTransaction(other),
        );
        assert_ne!(
            valid.try_payload_hash().unwrap(),
            other.try_payload_hash().unwrap()
        );
        assert_ne!(valid.try_payload_hash().unwrap(), tx_hash);
        (valid, other, tx_hash)
    }

    #[test]
    fn a_delivery_answers_a_request_only_by_its_payload_hash() {
        let (valid, other, tx_hash) = frame_variants();
        let types = Bytes::from(vec![valid.tx_type() as u8]);
        let sizes = vec![valid.encode_canonical_len()];
        let request = |hash: H256| {
            (
                NewPooledTransactionHashes::from_raw(types.clone(), sizes.clone(), vec![hash]),
                NewPooledTransactionHashes72::from_raw(
                    types.clone(),
                    sizes.clone(),
                    vec![hash],
                    None,
                ),
            )
        };
        let deliver = |requested: &(NewPooledTransactionHashes, NewPooledTransactionHashes72),
                       tx: &P2PTransaction| {
            let eth68 = PooledTransactions::new(1, vec![tx.clone()])
                .validate_requested(&requested.0, Fork::Hegota);
            let eth72 = PooledTransactions72::new(1, vec![tx.clone()])
                .validate_requested(&requested.1, Fork::Hegota);
            [eth68, eth72]
        };

        // The requested variant answers the request for its payload hash, keyed by it.
        let by_payload_hash = request(valid.try_payload_hash().unwrap());
        for delivered in deliver(&by_payload_hash, &valid) {
            let delivered = delivered.expect("the requested variant answers");
            assert_eq!(
                delivered,
                vec![(
                    valid.try_payload_hash().unwrap(),
                    valid.encode_canonical_len()
                )]
            );
        }
        // A variant that shares only the transaction hash does not.
        for delivered in deliver(&by_payload_hash, &other) {
            assert!(
                matches!(delivered, Err(MempoolError::RequestedPooledTxNotFound)),
                "another variant answered the request: {delivered:?}"
            );
        }
        // Nor does any variant answer a request for the transaction hash.
        for tx in [&valid, &other] {
            for delivered in deliver(&request(tx_hash), tx) {
                assert!(
                    matches!(delivered, Err(MempoolError::RequestedPooledTxNotFound)),
                    "a variant answered a request for its transaction hash: {delivered:?}"
                );
            }
        }
    }

    #[test]
    fn a_pooled_response_holding_a_frame_tx_in_the_other_form_does_not_decode() {
        use ethrex_common::types::{
            BYTES_PER_BLOB, BlobsBundle, FrameTransaction, WrappedFrameTransaction,
        };
        let sender = ethrex_common::Address::from_low_u64_be(0x5e);
        let bundle = BlobsBundle {
            blobs: vec![[0; BYTES_PER_BLOB]],
            commitments: vec![[0; 48]],
            proofs: vec![[0; 48]],
            version: 0,
        };
        let blobless = super::frame_tx_variant(sender, &[1; 65]);
        let with_blobs = FrameTransaction {
            blob_versioned_hashes: vec![H256::repeat_byte(0x01)],
            ..blobless.clone()
        };
        let encode = |eth72: bool, tx: &P2PTransaction| {
            let mut buf = Vec::new();
            if eth72 {
                PooledTransactions72::new(1, vec![tx.clone()]).encode(&mut buf)
            } else {
                PooledTransactions::new(1, vec![tx.clone()]).encode(&mut buf)
            }
            .expect("encodes");
            buf
        };
        let decode = |eth72: bool, msg: &[u8]| -> Result<Vec<P2PTransaction>, RLPDecodeError> {
            if eth72 {
                PooledTransactions72::decode(msg).map(|m| m.pooled_transactions)
            } else {
                PooledTransactions::decode(msg).map(|m| m.pooled_transactions)
            }
        };

        // A frame transaction with blob versioned hashes but no network wrapper, and
        // the network wrapper around one without them, are malformed: the response
        // never reaches the handler that would count it as an answer.
        let malformed = [
            P2PTransaction::FrameTransaction(with_blobs.clone()),
            P2PTransaction::FrameTransactionWithBlobs(WrappedFrameTransaction {
                tx: blobless.clone(),
                wrapper_version: None,
                blobs_bundle: bundle.clone(),
            }),
        ];
        // Each form around its own body decodes.
        let well_formed = [
            P2PTransaction::FrameTransaction(blobless),
            P2PTransaction::with_blobs_bundle(Transaction::FrameTransaction(with_blobs), bundle)
                .expect("a blob-carrying frame transaction wraps"),
        ];
        for eth72 in [false, true] {
            for (i, tx) in malformed.iter().enumerate() {
                assert!(
                    decode(eth72, &encode(eth72, tx)).is_err(),
                    "eth72={eth72}: malformed form {i} decoded"
                );
            }
            for tx in &well_formed {
                assert_eq!(
                    decode(eth72, &encode(eth72, tx)).expect("decodes"),
                    vec![tx.clone()],
                    "eth72={eth72}"
                );
            }
        }
    }

    #[test]
    fn the_pool_serves_a_frame_tx_for_its_payload_hash_only() {
        use ethrex_common::types::MempoolTransaction;
        use ethrex_storage::{EngineType, Store};

        let (valid, other, tx_hash) = frame_variants();
        let blockchain = Blockchain::default_with_store(
            Store::new("memory", EngineType::InMemory).expect("store"),
        );
        let tx = TryInto::<Transaction>::try_into(valid.clone()).expect("a pooled transaction");
        let sender = tx.sender(&NativeCrypto).expect("explicit sender");
        blockchain
            .mempool
            .add_transaction(
                tx_hash,
                sender,
                MempoolTransaction::new(tx, sender).unwrap(),
                None,
                None,
            )
            .expect("pooled");

        let response = GetPooledTransactions::new(
            1,
            vec![
                tx_hash,
                other.try_payload_hash().unwrap(),
                valid.try_payload_hash().unwrap(),
            ],
        )
        .handle(&blockchain, false)
        .expect("served");
        assert_eq!(
            response
                .pooled_transactions
                .iter()
                .map(|tx| tx.try_payload_hash().unwrap())
                .collect::<Vec<_>>(),
            vec![valid.try_payload_hash().unwrap()]
        );
    }

    #[test]
    fn announcements_name_frame_txs_by_their_payload_hash() {
        use ethrex_common::types::{BlobsBundle, MempoolTransaction};
        use ethrex_storage::{EngineType, Store};

        let blockchain = Blockchain::default_with_store(
            Store::new("memory", EngineType::InMemory).expect("store"),
        );
        let plain = Transaction::FrameTransaction(super::frame_tx_variant(
            ethrex_common::Address::from_low_u64_be(0x61),
            &[1; 65],
        ));
        // A frame transaction with blobs: its bundle is kept under its transaction hash.
        let bundle = BlobsBundle {
            blobs: vec![[0x11; ethrex_common::types::BYTES_PER_BLOB]],
            commitments: vec![[0x22; 48]],
            proofs: vec![[0x33; 48]],
            version: 0,
        };
        let with_blobs = Transaction::FrameTransaction(ethrex_common::types::FrameTransaction {
            blob_versioned_hashes: vec![ethrex_common::types::kzg_commitment_to_versioned_hash(
                &bundle.commitments[0],
            )],
            ..super::frame_tx_variant(ethrex_common::Address::from_low_u64_be(0x62), &[1; 65])
        });
        let mut pooled = Vec::new();
        for (tx, bundle) in [(plain, None), (with_blobs, Some(bundle))] {
            let sender = tx.sender(&NativeCrypto).expect("explicit sender");
            let hash = tx.hash(&NativeCrypto);
            let mempool_tx = MempoolTransaction::new(tx, sender).unwrap();
            pooled.push(mempool_tx.clone());
            match bundle {
                Some(bundle) => blockchain
                    .mempool
                    .add_blob_transaction(hash, sender, mempool_tx, bundle, None, None),
                None => blockchain
                    .mempool
                    .add_transaction(hash, sender, mempool_tx, None, None),
            }
            .expect("pooled");
        }

        let views: Vec<BroadcastTxView<'_>> = pooled
            .iter()
            .map(BroadcastTxView::from_mempool_tx)
            .collect();
        let payload_hashes: Vec<H256> = pooled
            .iter()
            .map(|tx| tx.transaction().payload_hash(&NativeCrypto))
            .collect();
        for (view, tx) in views.iter().zip(&pooled) {
            assert_eq!(view.hash, tx.payload_hash());
            assert_eq!(view.tx_hash, tx.transaction().hash(&NativeCrypto));
            assert_ne!(view.hash, view.tx_hash);
        }
        let eth68 =
            NewPooledTransactionHashes::from_tx_views(views.iter().copied(), &blockchain).unwrap();
        let eth72 = NewPooledTransactionHashes72::from_tx_views(views.iter().copied(), &blockchain)
            .unwrap();
        // Both are announced, the one with blobs at its wrapped size, by payload hash.
        assert_eq!(eth68.transaction_hashes, payload_hashes);
        assert_eq!(eth72.transaction_hashes, payload_hashes);
        let wrapped = blockchain
            .get_p2p_transaction_by_hash(&payload_hashes[1])
            .expect("served with its bundle");
        assert_eq!(eth68.transaction_sizes[1], wrapped.encode_canonical_len());
    }

    /// A transaction refused for a failure of this node is asked for again from its other
    /// announcers also when its quantum then panics or is cancelled: it was processed, so it
    /// is not among those the interruption left unprocessed. An unsolicited response, which
    /// was not hashed and has no other announcers, reports none of it.
    #[tokio::test]
    async fn a_local_failure_is_retried_when_its_quantum_is_cut_short() {
        use ethrex_storage::{EngineType, Store};
        use std::net::{IpAddr, Ipv4Addr};

        #[derive(Clone, Copy, Debug)]
        enum Interruption {
            PanicAt(u64),
            CancelAt(u64),
        }
        let blockchain = Arc::new(Blockchain::default_with_store(
            Store::new("memory", EngineType::InMemory).expect("store"),
        ));
        let peer_key = secp256k1::SecretKey::from_slice(&[9; 32]).expect("peer key");
        let node = Node::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            30303,
            30303,
            crate::utils::public_key_from_signing_key(&peer_key),
        );
        // Told apart by their nonces. The first fails for the node, the others are admitted.
        let delivered: Vec<P2PTransaction> = (0..3)
            .map(|nonce| {
                P2PTransaction::EIP1559Transaction(EIP1559Transaction {
                    nonce,
                    ..Default::default()
                })
            })
            .collect();
        // Made up, as admission reports the hashes it is handed.
        let hashes = [0xa0, 0xa1, 0xa2].map(H256::repeat_byte);

        for (interruption, unprocessed) in [
            // The transaction it panics on is not processed.
            (Interruption::PanicAt(1), &hashes[1..]),
            (Interruption::PanicAt(2), &hashes[2..]),
            // The one it is cancelled during is, and the worker stops before the next, or
            // has none left and returns after the cancellation.
            (Interruption::CancelAt(1), &hashes[2..]),
            (Interruption::CancelAt(2), &[]),
        ] {
            for requested in [true, false] {
                let cancel = CancellationToken::new();
                let cancel_in_worker = cancel.clone();
                let admit = move |tx: Transaction, payload_hash: Option<H256>| {
                    assert_eq!(payload_hash.is_some(), requested);
                    match interruption {
                        Interruption::PanicAt(nonce) if tx.nonce() == nonce => {
                            panic!("interrupted")
                        }
                        Interruption::CancelAt(nonce) if tx.nonce() == nonce => {
                            cancel_in_worker.cancel()
                        }
                        _ => {}
                    }
                    if tx.nonce() == 0 {
                        return Err(MempoolError::StoreError(StoreError::Custom(
                            "read failed".to_string(),
                        )));
                    }
                    Ok(tx.hash(&NativeCrypto))
                };
                let limiter = TxAdmissionLimiter::for_cpus(6);
                let outcome = handle_pooled_transactions_with(
                    delivered.clone(),
                    &node,
                    &blockchain,
                    false,
                    requested.then(|| CheckedAnswer {
                        payload_hashes: hashes.to_vec(),
                        reservation: reserve_answer(&limiter, &delivered).expect("room"),
                    }),
                    &limiter,
                    &cancel,
                    Arc::new(admit),
                )
                .await
                .expect("handled");
                let abort = outcome.aborted.expect("aborted");
                if requested {
                    assert_eq!(outcome.overloaded, hashes[..1], "{interruption:?}");
                    assert_eq!(abort.unprocessed, unprocessed, "{interruption:?}");
                } else {
                    assert!(outcome.overloaded.is_empty(), "{interruption:?}");
                    assert!(abort.unprocessed.is_empty(), "{interruption:?}");
                }
                match interruption {
                    Interruption::PanicAt(_) => {
                        assert!(matches!(abort.error, TxAdmissionError::TaskPanic(_)))
                    }
                    Interruption::CancelAt(_) => {
                        assert!(matches!(abort.error, TxAdmissionError::Cancelled))
                    }
                }
            }
        }
    }

    /// What admission leaves of an answer is reported by the payload hashes checking the
    /// answer computed, never by hashes computed again: the ones here are made up, and come
    /// back as given. An unsolicited response was not hashed, and reports none.
    #[tokio::test]
    async fn frame_txs_left_unadmitted_are_reported_by_the_hashes_their_check_computed() {
        use ethrex_storage::{EngineType, Store};
        use std::net::{IpAddr, Ipv4Addr};

        let blockchain = Arc::new(Blockchain::default_with_store(
            Store::new("memory", EngineType::InMemory).expect("store"),
        ));
        let peer_key = secp256k1::SecretKey::from_slice(&[9; 32]).expect("peer key");
        let node = Node::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            30303,
            30303,
            crate::utils::public_key_from_signing_key(&peer_key),
        );
        let delivered: Vec<P2PTransaction> = [0x61u64, 0x62]
            .into_iter()
            .map(|sender| {
                P2PTransaction::FrameTransaction(super::frame_tx_variant(
                    ethrex_common::Address::from_low_u64_be(sender),
                    &[1; 65],
                ))
            })
            .collect();
        let payload_hashes = vec![H256::repeat_byte(0xa1), H256::repeat_byte(0xa2)];
        let limiter = TxAdmissionLimiter::for_cpus(6);
        let checked = |payload_hashes: Vec<H256>, room: bool| CheckedAnswer {
            payload_hashes,
            reservation: room
                .then(|| reserve_answer(&limiter, &delivered).expect("room"))
                .flatten(),
        };
        let handle = |requested: Option<CheckedAnswer>, cancel: CancellationToken| {
            let (delivered, node) = (delivered.clone(), node.clone());
            let (blockchain, limiter) = (blockchain.clone(), limiter.clone());
            async move {
                handle_pooled_transactions_bounded(
                    delivered,
                    &node,
                    &blockchain,
                    false,
                    requested,
                    &limiter,
                    &cancel,
                )
                .await
            }
        };
        let cancelled = CancellationToken::new();
        cancelled.cancel();

        // A cancelled admission leaves them unprocessed.
        let outcome = handle(
            Some(checked(payload_hashes.clone(), true)),
            cancelled.clone(),
        )
        .await
        .expect("handled");
        assert_eq!(
            outcome.aborted.expect("aborted").unprocessed,
            payload_hashes
        );
        let outcome = handle(None, cancelled).await.expect("handled");
        assert!(outcome.aborted.expect("aborted").unprocessed.is_empty());

        // An answer handed over without room is not admitted, and is reported.
        let outcome = handle(
            Some(checked(payload_hashes.clone(), false)),
            CancellationToken::new(),
        )
        .await
        .expect("handled");
        assert_eq!(outcome.overloaded, payload_hashes);
        assert_eq!(limiter.quanta_run(), 0);

        // One checked as an answer of another length is refused whole.
        let mismatched = handle(
            Some(checked(payload_hashes[..1].to_vec(), true)),
            CancellationToken::new(),
        )
        .await;
        assert!(mismatched.is_err(), "{mismatched:?}");
        assert_eq!(limiter.quanta_run(), 0);
        assert_eq!(limiter.pending_batches(), 0);
    }
}
