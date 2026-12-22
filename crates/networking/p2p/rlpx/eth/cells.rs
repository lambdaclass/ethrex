use crate::rlpx::{
    message::RLPxMessage,
    snap::decode_bounded_list,
    utils::{snappy_compress, snappy_decompress_bounded},
};
use bytes::BufMut;
use ethrex_blockchain::mempool::Mempool;
use ethrex_common::{
    H256,
    types::{BYTES_PER_CELL, BlobsBundle, CELLS_PER_EXT_BLOB, MAX_BLOB_COUNT},
};
use ethrex_rlp::{
    error::{RLPDecodeError, RLPEncodeError},
    structs::{Decoder, Encoder},
};
use rustc_hash::FxHashSet;
use tokio_util::sync::CancellationToken;

use super::eth72::transactions::{b16_to_u128, u128_to_b16};

/// A single PeerDAS cell: 2048 bytes (BYTES_PER_CELL = 64 field elements * 32 bytes each).
pub type Cell = [u8; BYTES_PER_CELL];

/// Upper bound on transaction hashes accepted in a single GetCells/Cells message.
/// Caps allocation from a malicious peer; mirrors the GetBlockBodies-style limits.
pub const MAX_CELL_REQUEST_HASHES: usize = 256;

/// Recommended soft limit for a `GetCells` request, per devp2p `caps/eth.md`
/// ("GetCells (0x14)"). We never ask for more in one message; a peer may enforce
/// an arbitrary limit on the response, which is not a protocol violation.
pub const GET_CELLS_SOFT_LIMIT_HASHES: usize = 64;

/// Upper bound on cells per transaction in a `Cells` message: at most
/// `MAX_BLOB_COUNT` blobs * `CELLS_PER_EXT_BLOB` columns. Bounds the per-tx
/// inner-vec allocation at decode time.
pub const MAX_CELLS_PER_TX: usize = MAX_BLOB_COUNT * CELLS_PER_EXT_BLOB;

/// Upper bound on the decompressed size of a `GetCells` request: a request id, at
/// most [`MAX_CELL_REQUEST_HASHES`] 32-byte hashes (33 bytes each once RLP-tagged)
/// and a 16-byte mask, with slack for the list headers. Rejects an oversized frame
/// by its declared length, before the hash-count check can run on decoded data.
const MAX_GET_CELLS_BYTES: usize = MAX_CELL_REQUEST_HASHES * 33 + 256;

/// Recommended soft limit for a `Cells` response, per devp2p `caps/eth.md`
/// ("Cells (0x15)"). Bounds what one `GetCells` can pull out of us.
const MAX_CELLS_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Upper bound on the decompressed size of a `Cells` response, enforced before
/// decompression so an oversized reply is rejected without materializing it.
/// Twice the soft serve limit, leaving room for a peer that overshoots by a
/// transaction, the same headroom the `PooledTransactions` path allows.
const MAX_CELLS_BYTES: usize = 2 * MAX_CELLS_RESPONSE_BYTES;

/// Cell budget for a `Cells` response we *serve*, derived from
/// [`MAX_CELLS_RESPONSE_BYTES`]. We stop before a transaction would push the
/// response past it. devp2p `caps/eth.md` lets a peer "omit entire transactions
/// from the list [...] if they are unavailable or constrained", so a partial
/// response is protocol-legal.
pub const MAX_CELLS_SERVED: usize = MAX_CELLS_RESPONSE_BYTES / BYTES_PER_CELL;

/// Upper bound on full-blob KZG expansions performed for a single `GetCells` request.
/// Even when a peer asks for only 1 column, expanding a full blob computes all 128 cells
/// via KZG FFT, so capping full-blob expansions bounds CPU work per request independently
/// of the cell-count byte budget (always expanding the first transaction).
pub const MAX_FULL_BLOB_EXPANSIONS_PER_GET_CELLS: usize = 16;

/// Worst-case cells one requested hash can pull, used to size a `GetCells`
/// request so a peer applying [`MAX_CELLS_SERVED`] can answer it in full.
#[allow(clippy::as_conversions)]
pub const fn cells_per_hash(cell_mask: u128) -> usize {
    let columns = cell_mask.count_ones() as usize;
    if columns == 0 {
        1
    } else {
        columns * MAX_BLOB_COUNT
    }
}

// https://eips.ethereum.org/EIPS/eip-8070#getcells-0x14
//
// Note: the EIP schema lines show `[[hashes], cell_mask]` without a request id,
// but that is the usual eth/66+ shorthand (the schemas omit the request_id
// wrapper). EIP-8070's rationale confirms the wrapper is intended: the
// "devp2p message schema choices" section accounts for "one uint64 request_id
// and one uint8 message_type" of per-message overhead. The leading `id` field
// is therefore correct and matches the eth/66+ request/response framing.
#[derive(Debug, Clone)]
pub struct GetCells {
    pub id: u64,
    pub transaction_hashes: Vec<H256>,
    /// Bitmask of which cells are requested (128 bits, one per column index 0..127).
    pub cell_mask: u128,
}

impl GetCells {
    pub fn new(id: u64, transaction_hashes: Vec<H256>, cell_mask: u128) -> Self {
        Self {
            id,
            transaction_hashes,
            cell_mask,
        }
    }
}

impl RLPxMessage for GetCells {
    const CODE: u8 = 0x14;

    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        use bytes::Bytes;
        let mut encoded_data = vec![];
        let mask_bytes = Bytes::from(u128_to_b16(self.cell_mask).to_vec());
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&self.transaction_hashes)
            .encode_field(&mask_bytes)
            .finish();

        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        use bytes::Bytes;
        // A well-formed request is a request id, at most MAX_CELL_REQUEST_HASHES
        // hashes and a 16-byte mask; bound the declared length so an oversized
        // frame is rejected before it is materialized.
        let decompressed_data = snappy_decompress_bounded(msg_data, MAX_GET_CELLS_BYTES)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder): (u64, _) = decoder.decode_field("request-id")?;
        let (transaction_hashes, decoder) =
            decode_bounded_list::<H256>(decoder, "transactionHashes", MAX_CELL_REQUEST_HASHES)?;
        let (mask_bytes, decoder): (Bytes, _) = decoder.decode_field("cellMask")?;
        // The request has exactly these three fields, and nothing follows it.
        if !decoder.finish()?.is_empty() {
            return Err(RLPDecodeError::MalformedData);
        }

        if mask_bytes.len() != 16 {
            return Err(RLPDecodeError::Custom(
                "GetCells cell_mask must be exactly 16 bytes".to_string(),
            ));
        }
        let mut arr = [0u8; 16];
        arr.copy_from_slice(&mask_bytes);
        let cell_mask = b16_to_u128(arr);

        Ok(Self {
            id,
            transaction_hashes,
            cell_mask,
        })
    }
}

// https://eips.ethereum.org/EIPS/eip-8070#cells-0x15
#[derive(Debug, Clone)]
pub struct Cells {
    pub id: u64,
    pub transaction_hashes: Vec<H256>,
    /// The cells of each transaction, blob by blob and, for each blob, by ascending column:
    /// the cell of blob `b` at the `i`-th column of `cell_mask` is at
    /// `b * popcount(cell_mask) + i`.
    pub cells: Vec<Vec<Cell>>,
    /// Bitmask echoing which cells are provided.
    pub cell_mask: u128,
}

impl Cells {
    pub fn new(
        id: u64,
        transaction_hashes: Vec<H256>,
        cells: Vec<Vec<Cell>>,
        cell_mask: u128,
    ) -> Self {
        Self {
            id,
            transaction_hashes,
            cells,
            cell_mask,
        }
    }

    /// Check this response against the `GetCells` request it claims to answer.
    ///
    /// devp2p `caps/eth.md` lets a peer omit whole transactions or clear indices
    /// when it can't serve them, but never add: the `cells` bitmap "must be a
    /// subset of the corresponding request's bitmap", and a peer "sending invalid
    /// or not requested element must be disconnected". Returns `Err` with the
    /// reason so the caller can log it before dropping the peer.
    ///
    /// The transactions must be requested ones, each at most once, even when the
    /// request names a hash more than once: a peer may leave some out, but not repeat
    /// them. Each group belongs to the hash at its position in this response, not in
    /// the request, so the transactions may come in any order. Each group holds one
    /// cell per blob at each column of `cell_mask`, so its length is a whole, non-zero
    /// number of columns, and zero when the mask has none. A peer holding no cells of
    /// a transaction leaves the transaction out.
    #[allow(clippy::as_conversions)]
    pub fn validate_requested(
        &self,
        requested_hashes: &[H256],
        requested_mask: u128,
    ) -> Result<(), CellsResponseError> {
        if self.cell_mask & !requested_mask != 0 {
            return Err(CellsResponseError::UnrequestedCellIndices);
        }
        let mut answered = FxHashSet::default();
        for hash in &self.transaction_hashes {
            if !requested_hashes.contains(hash) {
                return Err(CellsResponseError::UnrequestedTransaction);
            }
            if !answered.insert(*hash) {
                return Err(CellsResponseError::RepeatedTransaction);
            }
        }
        if self.cells.len() != self.transaction_hashes.len() {
            return Err(CellsResponseError::GroupCount);
        }
        let columns = self.cell_mask.count_ones() as usize;
        for group in &self.cells {
            let whole_columns = if columns == 0 {
                group.is_empty()
            } else {
                !group.is_empty() && group.len().is_multiple_of(columns)
            };
            if !whole_columns {
                return Err(CellsResponseError::CellCount);
            }
        }
        Ok(())
    }
}

/// Why a `Cells` response failed validation against its request.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CellsResponseError {
    #[error("Cells response carries cell indices that were not requested")]
    UnrequestedCellIndices,
    #[error("Cells response carries a transaction hash that was not requested")]
    UnrequestedTransaction,
    #[error("Cells response carries a transaction hash more than once")]
    RepeatedTransaction,
    #[error("Cells response does not carry one cell group per transaction")]
    GroupCount,
    #[error("Cells response carries a cell group that is not a whole number of columns")]
    CellCount,
    #[error("Cells response does not answer any outstanding GetCells request")]
    UnknownRequestId,
}

impl RLPxMessage for Cells {
    const CODE: u8 = 0x15;

    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        use bytes::Bytes;
        let mut encoded_data = vec![];
        let mask_bytes = Bytes::from(u128_to_b16(self.cell_mask).to_vec());
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&self.transaction_hashes)
            .encode_field(&self.cells)
            .encode_field(&mask_bytes)
            .finish();

        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        use bytes::Bytes;
        // Reject an oversized response by its declared decompressed length before
        // materializing the cell matrix, as the `PooledTransactions` path does.
        // See `MAX_CELLS_BYTES`.
        let decompressed_data = snappy_decompress_bounded(msg_data, MAX_CELLS_BYTES)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder): (u64, _) = decoder.decode_field("request-id")?;
        // Both lists are counted before they are decoded: a one-byte empty group `0xc0`
        // would otherwise cost a whole `Vec<Cell>` each, for millions of them.
        let (transaction_hashes, decoder) =
            decode_bounded_list::<H256>(decoder, "transactionHashes", MAX_CELL_REQUEST_HASHES)?;
        let (cells, decoder) =
            decode_bounded_list::<Vec<Cell>>(decoder, "cells", MAX_CELL_REQUEST_HASHES)?;
        let (mask_bytes, decoder): (Bytes, _) = decoder.decode_field("cellMask")?;
        // The response has exactly these four fields, and nothing follows it.
        if !decoder.finish()?.is_empty() {
            return Err(RLPDecodeError::MalformedData);
        }

        // One cell vec per requested tx.
        if cells.len() != transaction_hashes.len() {
            return Err(RLPDecodeError::Custom(
                "Cells: cells count must equal transaction_hashes count".to_string(),
            ));
        }
        // Bound per-tx cell count to MAX_BLOB_COUNT blobs * CELLS_PER_EXT_BLOB columns
        // so a peer can't force a multi-hundred-MB allocation before snappy limits.
        if cells.iter().any(|v| v.len() > MAX_CELLS_PER_TX) {
            return Err(RLPDecodeError::Custom(
                "Cells: too many cells per transaction".to_string(),
            ));
        }
        if mask_bytes.len() != 16 {
            return Err(RLPDecodeError::Custom(
                "Cells cell_mask must be exactly 16 bytes".to_string(),
            ));
        }
        let mut arr = [0u8; 16];
        arr.copy_from_slice(&mask_bytes);
        let cell_mask = b16_to_u128(arr);

        Ok(Self {
            id,
            transaction_hashes,
            cells,
            cell_mask,
        })
    }
}

impl GetCells {
    /// Serve cells we hold for the requested hashes.
    ///
    /// A `Cells` message carries a single `cell_mask` covering all txs, so we
    /// serve a uniform column set: the requested columns we hold for EVERY
    /// requested tx. The response `cell_mask` is set to that served set (the EIP
    /// permits truncation), keeping it consistent with the packed cells so the
    /// receiver can reconstruct column indices unambiguously.
    ///
    /// `available_cell_mask` is used to compute the served intersection: when a
    /// tx has a full blob payload (blobs non-empty), all 128 columns are available
    /// and we compute cells on demand via `cells_for_columns`. When only sampled
    /// cells are held, the TxCells mask is used.
    ///
    /// Consequence of the uniform mask: if ANY requested hash is unknown, private
    /// or we hold no cells for it, the intersection collapses and we serve zero cells
    /// for the whole batch. This is a protocol-level limitation of the single
    /// per-message `cell_mask`, not a bug; callers should request hashes they
    /// expect us to hold together.
    ///
    /// The response is capped at [`MAX_CELLS_SERVED`] cells: an unbounded reply would
    /// let a peer pull `MAX_CELL_REQUEST_HASHES * MAX_CELLS_PER_TX` cells (~384 MiB)
    /// per request. Each distinct hash is served once, in first-seen order; the first
    /// hash that would not fit and every hash after it are dropped from the response
    /// entirely, which EIP-8070 permits ("the responder MAY truncate its `Cells`
    /// response depending on its current capacity") and which a requester sizing its
    /// batch with [`cells_per_hash`] never triggers.
    ///
    /// Expanding a blob into cells is CPU-bound KZG work, so what gets expanded is
    /// settled first by [`Self::plan`] from mempool bookkeeping alone; a request is cut
    /// to the budget before any cell is computed.
    pub fn handle(&self, mempool: &Mempool) -> Cells {
        self.handle_with(mempool, get_cells_for_tx_from_bundle)
    }

    /// Cooperatively cancellable counterpart of [`Self::handle`] for bounded blocking
    /// serving. Checks `cancel` before planning and before each transaction expansion,
    /// caps full-blob KZG expansions to [`MAX_FULL_BLOB_EXPANSIONS_PER_GET_CELLS`] (always
    /// expanding the first transaction) using the exact bundle snapshot passed to expansion,
    /// counting every expansion that ran, including one whose hash is then left out,
    /// and retains the post-expansion [`MAX_CELLS_SERVED`] cell-budget check. Returns `None`
    /// if `cancel` fires before completion.
    pub fn handle_cancellable(
        &self,
        mempool: &Mempool,
        cancel: &CancellationToken,
    ) -> Option<Cells> {
        self.handle_with_cancellable(mempool, cancel, get_cells_for_tx_from_bundle)
    }

    /// [`Self::handle`] with the per-hash cell expansion injected. The expansion
    /// is the only KZG work in this path, so a caller can count how often it
    /// runs: at most once per planned hash, never for a hash the plan dropped.
    fn handle_with(
        &self,
        mempool: &Mempool,
        expand: impl FnMut(&Mempool, H256, Option<&BlobsBundle>, u128) -> Vec<Cell>,
    ) -> Cells {
        let never = CancellationToken::new();
        self.handle_with_cancellable(mempool, &never, expand)
            .unwrap_or_else(|| Cells::new(self.id, Vec::new(), Vec::new(), 0))
    }

    #[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
    fn handle_with_cancellable(
        &self,
        mempool: &Mempool,
        cancel: &CancellationToken,
        mut expand: impl FnMut(&Mempool, H256, Option<&BlobsBundle>, u128) -> Vec<Cell>,
    ) -> Option<Cells> {
        if cancel.is_cancelled() {
            return None;
        }
        let plan = self.plan(mempool);
        let columns = plan.served_mask.count_ones() as usize;
        let mut served_hashes: Vec<H256> = Vec::with_capacity(plan.hashes.len());
        let mut all_cells: Vec<Vec<Cell>> = Vec::with_capacity(plan.hashes.len());
        let mut budget = MAX_CELLS_SERVED;
        let mut full_blobs_expanded = 0usize;
        for tx_hash in plan.hashes {
            if cancel.is_cancelled() {
                return None;
            }
            // Take a single bundle snapshot and use it for BOTH expansion-budget charging
            // and KZG cell computation so a concurrent elided -> full bundle upgrade cannot
            // cause an uncharged KZG expansion.
            let bundle = if plan.served_mask == 0 {
                None
            } else {
                mempool.get_blobs_bundle(tx_hash).unwrap_or(None)
            };
            let full_blobs = bundle.as_ref().map_or(0, |b| b.blobs.len());
            // The blobs a served group must cover, read with the bundle snapshot: those
            // of a full payload, which the expansion reads, or for sampled cells the
            // count the pool keeps for the transaction, which does not change while the
            // pool holds it and reads 0 once it does not.
            let blob_count = if full_blobs > 0 || plan.served_mask == 0 {
                full_blobs
            } else {
                mempool.blob_count(tx_hash)
            };
            // Only the first expansion may exceed the cap, so a transaction with more
            // blobs than the cap is still served when it comes first.
            if full_blobs > 0
                && (full_blobs_expanded > 0 || !served_hashes.is_empty())
                && full_blobs_expanded.saturating_add(full_blobs)
                    > MAX_FULL_BLOB_EXPANSIONS_PER_GET_CELLS
            {
                break;
            }
            let cells = expand(mempool, tx_hash, bundle.as_ref(), plan.served_mask);
            // The expansion has run: it counts against the cap even if the hash is
            // left out below.
            full_blobs_expanded = full_blobs_expanded.saturating_add(full_blobs);
            // The group must hold the cell of every blob at every served column. A pool
            // that changed underneath us can hold fewer, which `Cells::validate_requested`
            // refuses when the group is empty or not a whole number of columns, and
            // which the receiver reads at the wrong columns when it is a whole number of
            // them, as one column of two blobs under two columns is. The hash is left
            // out instead, as the protocol lets a responder do.
            if columns != 0
                && (cells.is_empty() || cells.len() != blob_count.saturating_mul(columns))
            {
                continue;
            }
            // The plan sized this hash from its blob count; re-check the expanded
            // size so the response never exceeds the budget even if the pool
            // changed underneath us.
            if cells.len() > budget {
                break;
            }
            budget -= cells.len();
            served_hashes.push(tx_hash);
            all_cells.push(cells);
        }
        Some(Cells::new(
            self.id,
            served_hashes,
            all_cells,
            plan.served_mask,
        ))
    }

    /// Decide which hashes and columns [`Self::handle`] will serve, without
    /// expanding any cell.
    ///
    /// Hashes are deduplicated (first occurrence wins) so a request repeating one
    /// hash costs one expansion, not one per repeat. The served column set is the
    /// intersection described on [`Self::handle`]. The cells a hash would add are
    /// `blob count * served columns`, read from the pool's bookkeeping; hashes are
    /// admitted in order until one would exceed [`MAX_CELLS_SERVED`], which drops
    /// that hash and every later one.
    #[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
    pub(crate) fn plan(&self, mempool: &Mempool) -> ServePlan {
        let mut seen = FxHashSet::default();
        let distinct: Vec<H256> = self
            .transaction_hashes
            .iter()
            .copied()
            .filter(|hash| seen.insert(*hash))
            .collect();

        // Use available_cell_mask (real availability) for the intersection, so a
        // full-payload provider with u128::MAX availability actually serves all
        // requested columns.
        let mut served = self.cell_mask;
        for &tx_hash in &distinct {
            // A private tx never propagates, so its blob data is treated as
            // unavailable here, exactly like an unknown hash.
            if mempool.is_private(tx_hash).unwrap_or(true) {
                served = 0;
                break;
            }
            served &= mempool.available_cell_mask(tx_hash);
        }

        let columns = served.count_ones() as usize;
        let mut budget = MAX_CELLS_SERVED;
        let mut hashes = Vec::with_capacity(distinct.len());
        for tx_hash in distinct {
            let cells = mempool.servable_blob_count(tx_hash).saturating_mul(columns);
            if cells > budget {
                break;
            }
            budget -= cells;
            hashes.push(tx_hash);
        }
        ServePlan {
            served_mask: served,
            hashes,
        }
    }
}

/// What a `GetCells` request will be answered with, settled by [`GetCells::plan`]
/// from mempool bookkeeping alone: the distinct hashes to serve, in first-seen
/// order and cut to the [`MAX_CELLS_SERVED`] budget, and the column set served
/// for each. Building it expands no cell.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ServePlan {
    pub served_mask: u128,
    pub hashes: Vec<H256>,
}

/// Retrieve cells for `tx_hash` and the given `served_mask` using the already-snapshotted
/// `bundle` (avoiding a second mempool lookup between expansion-cap charging and expansion).
///
/// When `bundle` has a full blob payload (non-empty blobs), compute cells from the bundle on
/// demand (requires `c-kzg`). Otherwise fall back to the stored sampled cells.
fn get_cells_for_tx_from_bundle(
    mempool: &Mempool,
    tx_hash: H256,
    bundle: Option<&BlobsBundle>,
    served_mask: u128,
) -> Vec<Cell> {
    if served_mask == 0 {
        return Vec::new();
    }
    // Try to serve from the exact full blob payload snapshot (c-kzg only).
    #[cfg(feature = "c-kzg")]
    if let Some(bundle) = bundle
        && !bundle.blobs.is_empty()
        && let Ok(blob_cells) = bundle.cells_for_columns(served_mask)
    {
        // `cells_for_columns` returns one Vec per blob, in blob order and each ordered by
        // ascending column, which is the order of a `Cells` group.
        return blob_cells.concat();
    }
    #[cfg(not(feature = "c-kzg"))]
    let _ = bundle;
    // Fall back to stored sampled cells.
    mempool.get_tx_cells_for_mask(tx_hash, served_mask)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::types::{BYTES_PER_BLOB, BlobsBundle};

    /// A full-payload bundle of `blob_count` blobs. Every field element keeps a
    /// zero top byte, so each blob is a valid KZG input; commitments and proofs
    /// are not needed to serve cells.
    fn full_bundle(blob_count: usize, seed: u8) -> BlobsBundle {
        let mut blob = [0u8; BYTES_PER_BLOB];
        for (i, element) in blob.as_chunks_mut::<32>().0.iter_mut().enumerate() {
            element[30] = (i % 251) as u8;
            element[31] = seed;
        }
        BlobsBundle {
            blobs: vec![blob; blob_count],
            commitments: vec![],
            proofs: vec![],
            version: 1,
        }
    }

    fn mempool_with(bundles: &[(H256, BlobsBundle)]) -> Mempool {
        let mempool = Mempool::new(100);
        for (hash, bundle) in bundles {
            mempool
                .add_blobs_bundle(*hash, bundle.clone())
                .expect("add blobs bundle");
        }
        mempool
    }

    /// The RLP list `encode` writes, compressed as a frame body is.
    fn frame(encode: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
        let mut rlp = Vec::new();
        encode(&mut rlp);
        snappy_compress(rlp).unwrap()
    }

    #[test]
    fn get_cells_and_cells_refuse_a_trailing_field() {
        let hashes = vec![H256::from_low_u64_be(1)];
        let mask = bytes::Bytes::from(u128_to_b16(1).to_vec());
        let cells: Vec<Vec<Cell>> = vec![vec![[0u8; BYTES_PER_CELL]]];

        let get_cells = |trailing: Option<u8>| {
            frame(|buf| {
                let mut encoder = Encoder::new(buf)
                    .encode_field(&7u64)
                    .encode_field(&hashes)
                    .encode_field(&mask);
                if let Some(field) = trailing {
                    encoder = encoder.encode_field(&field);
                }
                encoder.finish();
            })
        };
        assert!(GetCells::decode(&get_cells(None)).is_ok());
        assert!(GetCells::decode(&get_cells(Some(0))).is_err());
        assert!(GetCells::decode(&get_cells(Some(0x7f))).is_err());

        let cells_response = |trailing: Option<u8>| {
            frame(|buf| {
                let mut encoder = Encoder::new(buf)
                    .encode_field(&7u64)
                    .encode_field(&hashes)
                    .encode_field(&cells)
                    .encode_field(&mask);
                if let Some(field) = trailing {
                    encoder = encoder.encode_field(&field);
                }
                encoder.finish();
            })
        };
        assert!(Cells::decode(&cells_response(None)).is_ok());
        assert!(Cells::decode(&cells_response(Some(0))).is_err());
        assert!(Cells::decode(&cells_response(Some(0x7f))).is_err());
    }

    /// The frame body of `message` with `byte` appended after its RLP list.
    fn with_trailing_byte(message: &impl RLPxMessage, byte: u8) -> Vec<u8> {
        let mut body = Vec::new();
        message.encode(&mut body).unwrap();
        let mut rlp = crate::rlpx::utils::snappy_decompress(&body).unwrap();
        rlp.push(byte);
        snappy_compress(rlp).unwrap()
    }

    #[test]
    fn get_cells_and_cells_refuse_bytes_after_the_message() {
        let hashes = vec![H256::from_low_u64_be(1)];
        let request = GetCells::new(7, hashes.clone(), 1);
        let response = Cells::new(7, hashes, vec![vec![[0u8; BYTES_PER_CELL]]], 1);
        for byte in [0x00, 0x80, 0xc0] {
            assert_eq!(
                GetCells::decode(&with_trailing_byte(&request, byte)).unwrap_err(),
                RLPDecodeError::MalformedData,
                "{byte:#x}"
            );
            assert_eq!(
                Cells::decode(&with_trailing_byte(&response, byte)).unwrap_err(),
                RLPDecodeError::MalformedData,
                "{byte:#x}"
            );
        }
    }

    /// A frame of under 1 MiB that decompresses to 4,000,000 empty groups `0xc0` is
    /// refused at the hash limit instead of being decoded into as many `Vec`s (over
    /// 90 MiB).
    #[test]
    fn a_flood_of_empty_cell_groups_is_refused_before_it_is_decoded() {
        let groups = 4_000_000;
        let flood = frame(|buf| {
            let empty_groups = vec![0xc0u8; groups];
            let mut list = Vec::new();
            ethrex_rlp::encode::encode_length(empty_groups.len(), &mut list);
            list.extend_from_slice(&empty_groups);
            Encoder::new(buf)
                .encode_field(&1u64)
                .encode_field(&vec![H256::from_low_u64_be(1)])
                .encode_raw(&list)
                .encode_field(&bytes::Bytes::from(u128_to_b16(0).to_vec()))
                .finish();
        });
        assert!(flood.len() < 1 << 20, "{} bytes", flood.len());
        let err = Cells::decode(&flood).unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("exceeded maximum {MAX_CELL_REQUEST_HASHES}")),
            "{err}"
        );
    }

    #[test]
    fn get_cells_and_cells_refuse_more_hashes_than_the_limit() {
        let hashes =
            |count: usize| -> Vec<H256> { (0..count as u64).map(H256::from_low_u64_be).collect() };
        let request = |count: usize| {
            let mut body = Vec::new();
            GetCells::new(1, hashes(count), 1)
                .encode(&mut body)
                .unwrap();
            body
        };
        let response = |count: usize| {
            let groups = vec![vec![[0u8; BYTES_PER_CELL]]; count];
            let mut body = Vec::new();
            Cells::new(1, hashes(count), groups, 1)
                .encode(&mut body)
                .unwrap();
            body
        };
        assert!(GetCells::decode(&request(MAX_CELL_REQUEST_HASHES)).is_ok());
        assert!(Cells::decode(&response(MAX_CELL_REQUEST_HASHES)).is_ok());
        for err in [
            GetCells::decode(&request(MAX_CELL_REQUEST_HASHES + 1)).unwrap_err(),
            Cells::decode(&response(MAX_CELL_REQUEST_HASHES + 1)).unwrap_err(),
        ] {
            assert!(
                err.to_string().contains(&format!(
                    "'transactionHashes' exceeded maximum {MAX_CELL_REQUEST_HASHES}"
                )),
                "{err}"
            );
        }
    }

    /// A `Cells` response to request 1 for the hashes numbered `hashes`, whose groups
    /// hold `group_sizes` cells.
    fn cells_with(hashes: &[u64], group_sizes: &[usize], cell_mask: u128) -> Cells {
        Cells::new(
            1,
            hashes.iter().copied().map(H256::from_low_u64_be).collect(),
            group_sizes
                .iter()
                .map(|&size| vec![[0u8; BYTES_PER_CELL]; size])
                .collect(),
            cell_mask,
        )
    }

    #[test]
    fn validate_requested_accepts_subsets_in_any_order_of_whole_columns() {
        let requested: Vec<H256> = (1..=4).map(H256::from_low_u64_be).collect();
        let two_columns = 0b101;
        for response in [
            // Every requested hash; one blob each, then three blobs.
            cells_with(&[1, 2, 3, 4], &[2, 2, 6, 2], two_columns),
            // Every requested hash, each group with its own hash in a new order.
            cells_with(&[3, 1, 4, 2], &[6, 2, 2, 2], two_columns),
            // A subset with gaps, in request order and out of it.
            cells_with(&[2, 4], &[4, 2], two_columns),
            cells_with(&[4, 2], &[2, 4], two_columns),
            cells_with(&[4], &[2], two_columns),
            // No transactions at all.
            cells_with(&[], &[], two_columns),
            // No columns: an empty group per transaction.
            cells_with(&[1, 3], &[0, 0], 0),
        ] {
            assert_eq!(
                response.validate_requested(&requested, 0b111),
                Ok(()),
                "{:?} with {:?}",
                response.transaction_hashes,
                response.cells.iter().map(Vec::len).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn validate_requested_refuses_repeated_or_unrequested_transactions() {
        let requested: Vec<H256> = (1..=3).map(H256::from_low_u64_be).collect();
        let mask = 0b1;
        for hashes in [&[1, 1][..], &[3, 3][..], &[2, 1, 2][..], &[1, 3, 2, 3][..]] {
            let sizes = vec![1; hashes.len()];
            assert_eq!(
                cells_with(hashes, &sizes, mask).validate_requested(&requested, mask),
                Err(CellsResponseError::RepeatedTransaction),
                "{hashes:?}"
            );
        }
        // A hash the request never named, in any position.
        for hashes in [&[1, 9][..], &[9][..], &[9, 1][..]] {
            let sizes = vec![1; hashes.len()];
            assert_eq!(
                cells_with(hashes, &sizes, mask).validate_requested(&requested, mask),
                Err(CellsResponseError::UnrequestedTransaction),
                "{hashes:?}"
            );
        }
        // The full request, once and in any order, is the longest acceptable answer.
        for hashes in [&[1, 2, 3][..], &[3, 2, 1][..], &[2, 3, 1][..]] {
            assert_eq!(
                cells_with(hashes, &[1, 1, 1], mask).validate_requested(&requested, mask),
                Ok(()),
                "{hashes:?}"
            );
        }

        // A request naming a hash twice is still answered with it once at most.
        let h = H256::from_low_u64_be(1);
        let requested_twice = [h, h];
        assert_eq!(
            cells_with(&[1, 1], &[1, 1], mask).validate_requested(&requested_twice, mask),
            Err(CellsResponseError::RepeatedTransaction)
        );
        assert_eq!(
            cells_with(&[1], &[1], mask).validate_requested(&requested_twice, mask),
            Ok(())
        );
    }

    #[test]
    fn validate_requested_refuses_groups_off_the_column_count() {
        let requested = vec![H256::from_low_u64_be(1), H256::from_low_u64_be(2)];
        let two_columns = 0b101;
        let three_columns = 0b1011;
        for (sizes, mask) in [
            // Cells under a mask with no column.
            (&[1, 0][..], 0),
            (&[0, 2][..], 0),
            // No cell of a transaction under a mask with columns: a peer holding none
            // leaves the transaction out.
            (&[2, 0][..], two_columns),
            (&[0, 3][..], three_columns),
            (&[0, 0][..], 1),
            // Not a whole number of the three columns.
            (&[3, 4][..], three_columns),
            (&[1, 3][..], three_columns),
            (&[3, 5][..], three_columns),
        ] {
            assert_eq!(
                cells_with(&[1, 2], sizes, mask).validate_requested(&requested, u128::MAX),
                Err(CellsResponseError::CellCount),
                "{sizes:?} under {mask:#b}"
            );
        }
        // One group short of the transactions.
        let mut response = cells_with(&[1, 2], &[3, 3], three_columns);
        response.cells.pop();
        assert_eq!(
            response.validate_requested(&requested, u128::MAX),
            Err(CellsResponseError::GroupCount)
        );
    }

    #[test]
    fn served_cells_meet_the_checks_of_their_own_request() {
        let a = H256::from_low_u64_be(1);
        let b = H256::from_low_u64_be(2);
        let mempool = mempool_with(&[(a, full_bundle(1, 1)), (b, full_bundle(1, 2))]);
        let mask = (1u128 << 3) | (1u128 << 70);
        let request = GetCells::new(3, vec![a, b, a, b], mask);

        // Every hash expands to its one blob at each served column.
        let response = request.handle_with(&mempool, |_, _, _, served| {
            vec![[0u8; BYTES_PER_CELL]; served.count_ones().try_into().unwrap()]
        });
        assert_eq!(response.transaction_hashes, vec![a, b]);
        assert_eq!(
            response.validate_requested(&request.transaction_hashes, request.cell_mask),
            Ok(())
        );

        // The pool lost a column of `a` after the plan: `a` is left out, `b` is served.
        let response = request.handle_with(&mempool, |_, hash, _, served| {
            let columns: usize = served.count_ones().try_into().unwrap();
            let held = if hash == a {
                columns.saturating_sub(1)
            } else {
                columns
            };
            vec![[0u8; BYTES_PER_CELL]; held]
        });
        assert_eq!(response.transaction_hashes, vec![b]);
        assert_eq!(response.cells.len(), 1);
        assert_eq!(
            response.validate_requested(&request.transaction_hashes, request.cell_mask),
            Ok(())
        );

        // An unknown hash collapses the served columns to none: every group is empty.
        let unknown = H256::from_low_u64_be(9);
        let request = GetCells::new(4, vec![a, unknown], mask);
        let response = request.handle_with(&mempool, get_cells_for_tx_from_bundle);
        assert_eq!(response.cell_mask, 0);
        assert_eq!(
            response.validate_requested(&request.transaction_hashes, request.cell_mask),
            Ok(())
        );
    }

    #[test]
    fn served_groups_hold_every_blob_at_every_served_column() {
        let two_blobs = H256::from_low_u64_be(1);
        let one_blob = H256::from_low_u64_be(2);
        let mempool = mempool_with(&[
            (two_blobs, full_bundle(2, 1)),
            (one_blob, full_bundle(1, 2)),
        ]);
        let mask = (1u128 << 3) | (1u128 << 70);
        let request = GetCells::new(5, vec![two_blobs, one_blob], mask);
        // Each blob of the bundle at `columns` columns.
        let cells_of = |bundle: Option<&BlobsBundle>, columns: usize| {
            let blobs = bundle.map_or(0, |b| b.blobs.len());
            vec![[0u8; BYTES_PER_CELL]; blobs.saturating_mul(columns)]
        };

        let response = request.handle_with(&mempool, |_, _, bundle, served| {
            cells_of(bundle, served.count_ones().try_into().unwrap())
        });
        assert_eq!(response.transaction_hashes, vec![two_blobs, one_blob]);
        assert_eq!(
            response.cells.iter().map(Vec::len).collect::<Vec<_>>(),
            vec![4, 2]
        );

        // The pool lost a column of `two_blobs` after the plan: its two blobs at the one
        // column left are two cells, a whole number of the two served columns, which the
        // receiver would read as both columns of one blob. It is left out.
        let response = request.handle_with(&mempool, |_, hash, bundle, served| {
            let columns: usize = served.count_ones().try_into().unwrap();
            let held = if hash == two_blobs {
                columns.saturating_sub(1)
            } else {
                columns
            };
            cells_of(bundle, held)
        });
        assert_eq!(response.transaction_hashes, vec![one_blob]);
        assert_eq!(
            response.cells.iter().map(Vec::len).collect::<Vec<_>>(),
            vec![2]
        );

        // Sampled cells of two blobs at both columns, with no bundle in the pool: the
        // blobs are counted from the pool's record of the cells.
        let sampled = H256::from_low_u64_be(3);
        let mempool = Mempool::new(100);
        let cells: Vec<(usize, usize, Box<Cell>)> = [3usize, 70]
            .into_iter()
            .flat_map(|column| {
                (0..2).map(move |blob| (blob, column, Box::new([0u8; BYTES_PER_CELL])))
            })
            .collect();
        mempool.store_cells(sampled, 2, cells).unwrap();
        let request = GetCells::new(6, vec![sampled], mask);
        let response = request.handle(&mempool);
        assert_eq!(response.transaction_hashes, vec![sampled]);
        assert_eq!(
            response.cells.iter().map(Vec::len).collect::<Vec<_>>(),
            vec![4]
        );
        // The pool lost a column after the plan: both blobs at the other one are left out.
        let response = request.handle_with(&mempool, |mempool, hash, _, _| {
            mempool.get_tx_cells_for_mask(hash, 1u128 << 3)
        });
        assert!(response.transaction_hashes.is_empty());
    }

    #[test]
    fn expansions_left_out_count_against_the_expansion_cap() {
        let hashes: Vec<H256> = (1..=20u64).map(H256::from_low_u64_be).collect();
        assert!(hashes.len() > MAX_FULL_BLOB_EXPANSIONS_PER_GET_CELLS);
        let bundles: Vec<(H256, BlobsBundle)> = hashes
            .iter()
            .map(|&hash| (hash, full_bundle(1, 1)))
            .collect();
        let mempool = mempool_with(&bundles);
        let request = GetCells::new(7, hashes.clone(), 1u128 << 3);
        assert_eq!(request.plan(&mempool).hashes, hashes);

        // Every expansion comes back without cells, as when the pool dropped the blobs
        // after the plan: no hash is served, and the expansions stop at the cap.
        let mut expansions = 0usize;
        let response = request.handle_with(&mempool, |_, _, _, _| {
            expansions = expansions.saturating_add(1);
            Vec::new()
        });
        assert!(response.transaction_hashes.is_empty());
        assert_eq!(expansions, MAX_FULL_BLOB_EXPANSIONS_PER_GET_CELLS);
    }

    #[test]
    fn plan_serves_each_distinct_hash_once_in_first_seen_order() {
        let a = H256::from_low_u64_be(1);
        let b = H256::from_low_u64_be(2);
        let mempool = mempool_with(&[(a, full_bundle(1, 1)), (b, full_bundle(1, 2))]);
        let mask = (1u128 << 3) | (1u128 << 70);

        let repeated = GetCells::new(1, vec![a; MAX_CELL_REQUEST_HASHES], mask);
        assert_eq!(
            repeated.plan(&mempool),
            ServePlan {
                served_mask: mask,
                hashes: vec![a]
            }
        );

        let interleaved = GetCells::new(2, vec![b, a, b, a, b], mask);
        assert_eq!(
            interleaved.plan(&mempool),
            ServePlan {
                served_mask: mask,
                hashes: vec![b, a]
            }
        );
    }

    #[test]
    fn plan_cuts_over_budget_hashes_from_blob_counts_alone() {
        // A max-blob tx at all 128 columns: one fits the budget, two do not.
        let per_tx = MAX_BLOB_COUNT * CELLS_PER_EXT_BLOB;
        assert!(per_tx <= MAX_CELLS_SERVED && 2 * per_tx > MAX_CELLS_SERVED);
        let a = H256::from_low_u64_be(1);
        let b = H256::from_low_u64_be(2);
        let mempool = mempool_with(&[
            (a, full_bundle(MAX_BLOB_COUNT, 1)),
            (b, full_bundle(MAX_BLOB_COUNT, 2)),
        ]);
        let request = GetCells::new(1, vec![a, b, a], u128::MAX);
        assert_eq!(
            request.plan(&mempool),
            ServePlan {
                served_mask: u128::MAX,
                hashes: vec![a]
            }
        );

        // A first hash that alone exceeds the budget yields an empty plan: nothing
        // is expanded for it.
        let big = H256::from_low_u64_be(3);
        let too_many_blobs = MAX_CELLS_SERVED / CELLS_PER_EXT_BLOB + 1;
        let mempool = mempool_with(&[(big, full_bundle(too_many_blobs, 3))]);
        let request = GetCells::new(2, vec![big], u128::MAX);
        assert_eq!(
            request.plan(&mempool),
            ServePlan {
                served_mask: u128::MAX,
                hashes: vec![]
            }
        );
        // The rejection happens before any expansion: serving the request never
        // reaches the KZG step.
        let response = request.handle_with(&mempool, |_, hash, _, _| {
            panic!("expanded {hash:?} after the budget rejected it")
        });
        assert_eq!(response.cell_mask, u128::MAX);
        assert!(response.transaction_hashes.is_empty());
        assert!(response.cells.is_empty());
    }

    #[test]
    fn plan_collapses_to_no_columns_on_an_unknown_hash() {
        let known = H256::from_low_u64_be(1);
        let unknown = H256::from_low_u64_be(9);
        let mempool = mempool_with(&[(known, full_bundle(1, 1))]);
        let request = GetCells::new(1, vec![known, unknown, known], u128::MAX);
        // Every distinct hash is listed, with no columns served for any of them.
        assert_eq!(
            request.plan(&mempool),
            ServePlan {
                served_mask: 0,
                hashes: vec![known, unknown]
            }
        );
    }

    #[cfg(feature = "c-kzg")]
    #[test]
    fn repeated_hash_is_served_once_with_its_cells() {
        let hash = H256::from_low_u64_be(1);
        let bundle = full_bundle(1, 7);
        let mempool = mempool_with(&[(hash, bundle.clone())]);
        let mask = (1u128 << 3) | (1u128 << 70);

        let mut expansions = 0;
        let response = GetCells::new(5, vec![hash; MAX_CELL_REQUEST_HASHES], mask).handle_with(
            &mempool,
            |mempool, hash, bundle, mask| {
                expansions += 1;
                get_cells_for_tx_from_bundle(mempool, hash, bundle, mask)
            },
        );

        // 256 occurrences of one hash cost exactly one KZG expansion.
        assert_eq!(expansions, 1);
        assert_eq!(response.id, 5);
        assert_eq!(response.cell_mask, mask);
        assert_eq!(response.transaction_hashes, vec![hash]);
        // One blob, so the wire order is that blob's cells by ascending column.
        let expected = bundle.cells_for_columns(mask).expect("compute cells");
        assert_eq!(response.cells, vec![expected[0].clone()]);
    }

    /// The cell of blob `b` at the `i`-th served column is at `b * columns + i`, whether the
    /// cells are computed from the full blobs or read from the sampled ones the pool stores.
    #[cfg(feature = "c-kzg")]
    #[test]
    fn served_cells_are_listed_blob_by_blob() {
        const BLOBS: usize = 3;
        let columns = [3usize, 70, 71, 127];
        let mask = columns
            .iter()
            .fold(0u128, |mask, column| mask | 1 << column);
        let mut bundle = full_bundle(1, 1);
        for seed in 2..=BLOBS as u8 {
            bundle.blobs.extend(full_bundle(1, seed).blobs);
        }
        let by_blob = bundle.cells_for_columns(mask).expect("compute cells");

        let full = H256::from_low_u64_be(1);
        let sampled = H256::from_low_u64_be(2);
        let mempool = mempool_with(&[(full, bundle)]);
        // Stored column by column: the order they arrive in is not the one they are served in.
        let cells = (0..columns.len())
            .flat_map(|i| (0..BLOBS).map(move |blob| (blob, i)))
            .map(|(blob, i)| (blob, columns[i], Box::new(by_blob[blob][i])))
            .collect();
        mempool.store_cells(sampled, BLOBS, cells).unwrap();

        // A column the pool lacks for one of them is served for neither.
        let request = GetCells::new(8, vec![full, sampled], mask | 1 << 100);
        let response = request.handle(&mempool);
        assert_eq!(response.cell_mask, mask);
        assert_eq!(response.transaction_hashes, vec![full, sampled]);
        for group in &response.cells {
            assert_eq!(group.len(), BLOBS * columns.len());
            for (position, cell) in group.iter().enumerate() {
                let (blob, i) = (position / columns.len(), position % columns.len());
                assert!(
                    cell == &by_blob[blob][i],
                    "blob {blob}, column {}",
                    columns[i]
                );
                // Every blob and column has a cell of its own, so no other order passes.
                assert_eq!(group.iter().filter(|other| *other == cell).count(), 1);
            }
        }
    }

    #[cfg(feature = "c-kzg")]
    #[test]
    fn response_follows_the_plan_within_budget() {
        let a = H256::from_low_u64_be(1);
        let b = H256::from_low_u64_be(2);
        let mempool = mempool_with(&[
            (a, full_bundle(MAX_BLOB_COUNT, 1)),
            (b, full_bundle(MAX_BLOB_COUNT, 2)),
        ]);
        let mut expanded = Vec::new();
        let response = GetCells::new(1, vec![a, b, a], u128::MAX).handle_with(
            &mempool,
            |mempool, hash, bundle, mask| {
                expanded.push(hash);
                get_cells_for_tx_from_bundle(mempool, hash, bundle, mask)
            },
        );
        // Only the hash that fits the budget is ever expanded; `b` is cut by
        // the plan and costs no KZG work.
        assert_eq!(expanded, vec![a]);
        assert_eq!(response.cell_mask, u128::MAX);
        assert_eq!(response.transaction_hashes, vec![a]);
        assert_eq!(response.cells.len(), 1);
        assert_eq!(response.cells[0].len(), MAX_BLOB_COUNT * CELLS_PER_EXT_BLOB);
    }
}
