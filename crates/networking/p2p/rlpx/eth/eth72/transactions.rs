use std::collections::HashSet;
use std::sync::Arc;

use crate::rlpx::{
    eth::transactions::{
        BlobRejection, BroadcastTxView, CheckedAnswer, MAX_POOLED_TRANSACTIONS_BYTES,
        POOLED_TX_SIZE_TOLERANCE, PooledHandleOutcome, blob_rejection, check_tree_hashes,
        decode_announced_txs, filter_announced, handle_pooled_transactions_bounded,
        invalid_frame_tx,
    },
    message::RLPxMessage,
    tx_admission::TxAdmissionLimiter,
    utils::{snappy_compress, snappy_decompress, snappy_decompress_bounded},
};
use crate::types::Node;
use bytes::{BufMut, Bytes};
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::error::MempoolError;
use ethrex_common::types::{
    Fork, P2PTransaction, WrappedEIP4844Transaction,
    wrapped_blob_carrying_canonical_len_from_sidecar_fields,
};
use ethrex_common::{H256, types::Transaction};
use ethrex_rlp::{
    encode::{RLPEncode, list_length},
    error::{RLPDecodeError, RLPEncodeError},
    structs::{Decoder, Encoder},
};
use ethrex_storage::error::StoreError;
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// Convert u128 to the `B_16` (uint128) `cell_mask` wire array per EIP-8070.
///
/// The internal convention is column index `i` == bit `i` of the u128
/// (`1u128 << i`). Little-endian byte order therefore places column `i` at
/// byte `i/8`, bit `i%8` (LSB-first), which is the canonical layout used by
/// geth's `types.CustodyBitmap` (`[16]byte`, little-endian:
/// `result[i/8] |= 1 << (i % 8)`). Matching it is required for eth/72 interop.
pub fn u128_to_b16(v: u128) -> [u8; 16] {
    v.to_le_bytes()
}

/// Decode a `B_16` `cell_mask` wire array back to u128 (little-endian, geth
/// `CustodyBitmap`-compatible; see `u128_to_b16`).
pub fn b16_to_u128(b: [u8; 16]) -> u128 {
    u128::from_le_bytes(b)
}

/// Encode `cell_mask: Option<u128>` as RLP bytes:
/// - None  → empty bytes (RLP nil, 0x80)
/// - Some  → 16-byte little-endian (B_16, geth CustodyBitmap layout)
fn cell_mask_to_bytes(mask: Option<u128>) -> Bytes {
    match mask {
        None => Bytes::new(),
        Some(v) => Bytes::from(u128_to_b16(v).to_vec()),
    }
}

/// Decode RLP bytes back to `cell_mask`:
/// - empty bytes → None
/// - 16 bytes    → Some(u128)
/// - other       → error
pub(crate) fn bytes_to_cell_mask(b: &Bytes) -> Result<Option<u128>, RLPDecodeError> {
    if b.is_empty() {
        Ok(None)
    } else if b.len() == 16 {
        let mut arr = [0u8; 16];
        arr.copy_from_slice(b);
        Ok(Some(b16_to_u128(arr)))
    } else {
        Err(RLPDecodeError::Custom(
            "cell_mask must be empty (nil) or exactly 16 bytes".to_string(),
        ))
    }
}

// https://github.com/ethereum/devp2p/blob/master/caps/eth.md#newpooledtransactionhashes-0x08
// eth/72 variant — adds cell_mask field (EIP-8070).
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct NewPooledTransactionHashes72 {
    pub transaction_types: Bytes,
    pub transaction_sizes: Vec<usize>,
    pub transaction_hashes: Vec<H256>,
    /// 128-bit bitmask indicating which cells are held for blob txs.
    /// None encodes to RLP nil (0x80) and MUST be nil when no type-3 tx is
    /// announced.
    pub cell_mask: Option<u128>,
}

impl NewPooledTransactionHashes72 {
    pub fn new(
        transactions: Vec<Transaction>,
        blockchain: &Blockchain,
    ) -> Result<Self, StoreError> {
        Self::from_transactions(transactions.iter(), blockchain)
    }

    /// Build an eth/72 announcement from borrowed transactions without cloning any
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

    /// Build an eth/72 announcement from borrowed [`BroadcastTxView`]s, reusing
    /// precomputed immutable metadata for ordinary transactions while reading each blob
    /// transaction's size and cell availability mask under a single mempool read lock.
    pub fn from_tx_views<'a, I>(views: I, blockchain: &Blockchain) -> Result<Self, StoreError>
    where
        I: IntoIterator<Item = BroadcastTxView<'a>>,
    {
        let iter = views.into_iter();
        let (lower, _) = iter.size_hint();
        let mut transaction_types = Vec::with_capacity(lower);
        let mut transaction_sizes = Vec::with_capacity(lower);
        let mut transaction_hashes = Vec::with_capacity(lower);
        let mut has_blob_tx = false;
        // cell_mask MUST be nil when no type-3 tx is announced (EIP-8070, devp2p
        // changes to `NewPooledTransactionHashes`).
        // When blob txs are present, compute the AND of available_cell_mask over
        // every emitted type-3 hash: this is the set of columns available for ALL of them,
        // so receivers know we can serve every requested column for the whole batch.
        // u128::MAX is advertised when we hold the full blob payload (all 128
        // columns derivable); otherwise the sampled-cells mask is used.
        let mut combined_cell_mask = u128::MAX;

        for view in iter {
            let transaction_size = match view.tx {
                // A blob-carrying tx is announced at its wrapped size: an EIP-4844 tx,
                // and an EIP-8141 frame tx with blobs, which eth/72 carries whole since
                // its elided encoding and `cell_mask` are defined for type 3 only.
                transaction if transaction.is_blob_carrying() => {
                    // See `NewPooledTransactionHashes::from_tx_views`: a blob tx whose
                    // bundle is no longer in the pool cannot be served, so it must not be
                    // announced. Eth/72 accepts stored elided bundles as well as full ones.
                    let Some(info) = blockchain
                        .mempool
                        .blob_announcement_info(view.tx_hash, view.hash)?
                    else {
                        continue;
                    };
                    let Some(transaction_size) =
                        wrapped_blob_carrying_canonical_len_from_sidecar_fields(
                            transaction,
                            info.sidecar_fields_rlp_len,
                        )
                    else {
                        continue;
                    };
                    if matches!(transaction, Transaction::EIP4844Transaction(_)) {
                        has_blob_tx = true;
                        combined_cell_mask &= info.available_cell_mask;
                    }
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

        let cell_mask = has_blob_tx.then_some(combined_cell_mask);

        Ok(Self {
            transaction_types: transaction_types.into(),
            transaction_sizes,
            transaction_hashes,
            cell_mask,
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

    /// Whether this announcement carries a blob (type 3) transaction.
    ///
    /// devp2p `caps/eth.md` ("NewPooledTransactionHashes (0x08)") types `cells` as
    /// `B_16` and says it "is only relevant for those entries that refer to blob
    /// transactions, and can be ignored when no blob transactions are announced";
    /// EIP-8070 instead says the field is nil in that case. A peer following devp2p
    /// therefore sends 16 zero bytes on every non-blob announcement, so the mask
    /// carries an availability claim only when this returns true.
    pub fn announces_blob_tx(&self) -> bool {
        self.transaction_types.contains(&3)
    }

    /// Build from pre-computed raw fields.
    pub fn from_raw(
        transaction_types: Bytes,
        transaction_sizes: Vec<usize>,
        transaction_hashes: Vec<H256>,
        cell_mask: Option<u128>,
    ) -> Self {
        Self {
            transaction_types,
            transaction_sizes,
            transaction_hashes,
            cell_mask,
        }
    }

    /// Convert from a v71 announcement (no cell_mask).
    ///
    /// No `Blockchain` handle is available here, so we cannot look up
    /// `available_cell_mask`. We conservatively advertise 0 for blob txs
    /// (signaling no cells held) rather than u128::MAX. This is safe: sampler
    /// peers will simply not request cells from us for this announcement.
    /// Callers with access to the blockchain should prefer `new()` instead.
    pub fn from_v71(
        transaction_types: Bytes,
        transaction_sizes: Vec<usize>,
        transaction_hashes: Vec<H256>,
    ) -> Self {
        let has_blob_tx = transaction_types.contains(&3);
        // Conservative: no blockchain handle → advertise 0 (no cells available).
        let cell_mask = has_blob_tx.then_some(0u128);
        Self {
            transaction_types,
            transaction_sizes,
            transaction_hashes,
            cell_mask,
        }
    }

    /// Convert into a v71-compatible announcement (drops cell_mask).
    pub fn into_v71(self) -> (Bytes, Vec<usize>, Vec<H256>) {
        (
            self.transaction_types,
            self.transaction_sizes,
            self.transaction_hashes,
        )
    }

    /// Return a new announcement containing only the hashes in `requested`,
    /// preserving their original type and size metadata, in announcement order.
    /// The `cell_mask` is preserved from the original announcement.
    pub fn filter_to(&self, requested: &[H256]) -> Self {
        let (types, sizes, hashes) = filter_announced(
            &self.transaction_types,
            &self.transaction_sizes,
            &self.transaction_hashes,
            requested,
        );
        Self {
            transaction_types: types.into(),
            transaction_sizes: sizes,
            transaction_hashes: hashes,
            cell_mask: self.cell_mask,
        }
    }
}

impl RLPxMessage for NewPooledTransactionHashes72 {
    const CODE: u8 = 0x08;

    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        let mask_bytes = cell_mask_to_bytes(self.cell_mask);
        Encoder::new(&mut encoded_data)
            .encode_field(&self.transaction_types)
            .encode_field(&self.transaction_sizes)
            .encode_field(&self.transaction_hashes)
            .encode_field(&mask_bytes)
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
        let (mask_bytes, _): (Bytes, _) = decoder.decode_field("cellMask")?;
        let cell_mask = bytes_to_cell_mask(&mask_bytes)?;

        Ok(Self {
            transaction_types,
            transaction_sizes,
            transaction_hashes,
            cell_mask,
        })
    }
}

/// Build the elided canonical encoding for a blob tx in eth/72:
/// `0x03 || rlp([tx, wrapper_version?, [], commitments, proofs])`
/// The blobs list is empty instead of the full blobs.
pub fn encode_elided_canonical(wrapped: &WrappedEIP4844Transaction) -> Vec<u8> {
    let empty_blobs: Vec<Vec<u8>> = vec![];
    let mut inner = vec![];
    Encoder::new(&mut inner)
        .encode_field(&wrapped.tx)
        .encode_optional_field(&wrapped.wrapper_version)
        .encode_field(&empty_blobs)
        .encode_field(&wrapped.blobs_bundle.commitments)
        .encode_field(&wrapped.blobs_bundle.proofs)
        .finish();
    let mut out = vec![0x03u8];
    out.extend_from_slice(&inner);
    out
}

/// The length of [`encode_elided_canonical`]'s output, without encoding it.
#[allow(clippy::arithmetic_side_effects)]
pub fn elided_canonical_len(wrapped: &WrappedEIP4844Transaction) -> usize {
    // An empty `Vec` does not allocate.
    let empty_blobs: Vec<Vec<u8>> = Vec::new();
    let payload = wrapped.tx.length()
        + wrapped
            .wrapper_version
            .map_or(0, |version| version.length())
        + empty_blobs.length()
        + wrapped.blobs_bundle.commitments.length()
        + wrapped.blobs_bundle.proofs.length();
    // The type byte, then the list.
    1 + list_length(payload)
}

/// A transaction as it appears in an eth/72 `PooledTransactions`: an RLP byte
/// string holding the canonical encoding, with the blob payload elided for type 3.
struct Elided<'a>(&'a P2PTransaction);

impl RLPEncode for Elided<'_> {
    fn encode(&self, buf: &mut dyn BufMut) {
        match self.0 {
            P2PTransaction::EIP4844TransactionWithBlobs(wrapped) => {
                <[u8] as RLPEncode>::encode(&encode_elided_canonical(wrapped), buf)
            }
            // A legacy transaction is emitted as its bare RLP list, never wrapped
            // in a byte string — mirrors `P2PTransaction`'s canonical encoding.
            // Wrapping it would double-encode and no conforming peer could decode
            // the element.
            P2PTransaction::LegacyTransaction(tx) => tx.encode(buf),
            other => <[u8] as RLPEncode>::encode(&other.encode_canonical_to_vec(), buf),
        }
    }
}

// https://github.com/ethereum/devp2p/blob/master/caps/eth.md#pooledtransactions-0x0a
// eth/72 variant: blob transactions encoded with ELIDED blob payload.
#[derive(Debug, Clone)]
pub struct PooledTransactions72 {
    pub id: u64,
    pub pooled_transactions: Vec<P2PTransaction>,
}

impl PooledTransactions72 {
    pub fn new(id: u64, pooled_transactions: Vec<P2PTransaction>) -> Self {
        Self {
            pooled_transactions,
            id,
        }
    }

    /// Validates that received txs match the request.
    /// Size check is skipped for blob txs since announced size reflects full blobs
    /// while eth/72 uses elided encoding.
    /// Validates that the received TXs match the request, returning each one's payload hash
    /// with its size as delivered (blob transactions without their blobs), in wire order. A
    /// delivered transaction answers a request only if its payload hash (see
    /// [`P2PTransaction::try_payload_hash`]) is the requested hash, and a frame transaction
    /// without tree hashes, which has no payload hash, proves the peer invalid.
    ///
    /// It hashes every transaction it reaches, so the answer's room is reserved first (see
    /// `reserve_answer`), and admission takes the hashes from here (see [`CheckedAnswer`]).
    #[allow(clippy::as_conversions, clippy::indexing_slicing)]
    pub fn validate_requested(
        &self,
        requested: &NewPooledTransactionHashes72,
        _fork: Fork,
    ) -> Result<Vec<(H256, usize)>, MempoolError> {
        // A well-formed response contains each requested tx at most once; reject duplicates
        // before any per-tx work so a peer echoing one tx N times can't balloon the response
        // (mirrors the eth/71 path in `PooledTransactions::validate_requested`).
        let mut seen = HashSet::with_capacity(self.pooled_transactions.len());
        let mut delivered = Vec::with_capacity(self.pooled_transactions.len());
        for tx in &self.pooled_transactions {
            let payload_hash = tx.try_payload_hash().map_err(invalid_frame_tx)?;
            if !seen.insert(payload_hash) {
                return Err(MempoolError::DuplicatePooledTx);
            }
            let Some(pos) = requested
                .transaction_hashes
                .iter()
                .position(|&hash| hash == payload_hash)
            else {
                return Err(MempoolError::RequestedPooledTxNotFound);
            };

            let expected_type = requested.transaction_types[pos];
            if tx.tx_type() as u8 != expected_type {
                return Err(MempoolError::InvalidPooledTxType(expected_type));
            }
            // Size validation skipped for blob txs: announced size reflects full-blob
            // encoding while eth/72 elided encoding is smaller.
            let tx_size = tx.encode_canonical_len();
            if tx.tx_type() as u8 != 3 {
                let expected_size = requested.transaction_sizes[pos];
                // Same tolerance as the eth/71 path: geth's tx fetcher allows up to 8 bytes
                // of skew between the announced and actual size before treating it as a
                // protocol violation.
                if tx_size.abs_diff(expected_size) > POOLED_TX_SIZE_TOLERANCE {
                    return Err(MempoolError::InvalidPooledTxSize);
                }
            }
            delivered.push((payload_hash, tx_size));
        }
        Ok(delivered)
    }

    /// Stores transactions; blob txs are stored with commitments+proofs, blobs elided.
    ///
    /// Returns the payload hashes of any transactions skipped for a local failure
    /// ([`MempoolError::is_local_failure`]), such as a full KZG verification queue or a
    /// frame transaction's validation prefix that could not be simulated here.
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
            // An EIP-4844 tx (blobs elided in eth/72, so commitments and proofs are
            // stored and full KZG validation waits for the cells fetched via
            // GetCells) or an EIP-8141 frame tx with blobs, which arrives whole.
            match blobs_bundle {
                Some(blobs_bundle) => {
                    if is_l2_mode {
                        debug!(
                            peer=%node,
                            "Rejecting blob transaction in L2 mode",
                        );
                        continue;
                    }
                    let payload_hash = tx.payload_hash(&ethrex_crypto::NativeCrypto);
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
                            "Error adding blob transaction",
                        );
                        continue;
                    }
                }
                None => {
                    let payload_hash = tx.payload_hash(&ethrex_crypto::NativeCrypto);
                    if let Err(e) = blockchain.add_transaction_to_pool(tx).await {
                        if e.is_local_failure() {
                            overloaded.push(payload_hash);
                        }
                        debug!(
                            peer=%node,
                            error=%e,
                            "Error adding transaction",
                        );
                        continue;
                    }
                }
            }
        }
        Ok(overloaded)
    }

    /// Bounded counterpart of [`Self::handle`] routing consecutive regular-transaction runs
    /// through the shared node-wide [`TxAdmissionLimiter`] in exact wire order. `requested` is
    /// what checking the response against its request gave, `None` for an unsolicited one.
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

impl RLPxMessage for PooledTransactions72 {
    const CODE: u8 = 0x0A;

    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let elided: Vec<Elided<'_>> = self.pooled_transactions.iter().map(Elided).collect();
        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&elided)
            .finish();
        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        // Bound the declared decompressed length before materializing the tx list, as the
        // eth/71 `PooledTransactions` path does. Elided blob payloads make an eth/72 response
        // strictly smaller than its eth/71 equivalent, so the same cap applies.
        let decompressed_data = snappy_decompress_bounded(msg_data, MAX_POOLED_TRANSACTIONS_BYTES)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder): (u64, _) = decoder.decode_field("request-id")?;
        let (pooled_transactions, _): (Vec<P2PTransaction>, _) =
            decoder.decode_field("pooledTransactions")?;

        Ok(Self::new(id, pooled_transactions))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::types::{BYTES_PER_BLOB, BlobsBundle, EIP4844Transaction};

    #[test]
    fn elided_length_matches_the_elided_encoding() {
        let bare = WrappedEIP4844Transaction {
            tx: EIP4844Transaction::default(),
            wrapper_version: None,
            blobs_bundle: BlobsBundle::default(),
        };
        // A v1 sidecar: one blob, its commitment and its 128 cell proofs, long enough for every
        // list to take a multi-byte RLP length.
        let v1 = WrappedEIP4844Transaction {
            tx: EIP4844Transaction {
                blob_versioned_hashes: vec![H256::zero()],
                ..Default::default()
            },
            wrapper_version: Some(1),
            blobs_bundle: BlobsBundle {
                blobs: vec![[0; BYTES_PER_BLOB]],
                commitments: vec![[1; 48]],
                proofs: vec![[2; 48]; 128],
                version: 1,
            },
        };
        for wrapped in [bare, v1] {
            assert_eq!(
                elided_canonical_len(&wrapped),
                encode_elided_canonical(&wrapped).len()
            );
        }
    }
}
