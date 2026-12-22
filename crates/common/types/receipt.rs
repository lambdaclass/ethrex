use bytes::Bytes;
use ethereum_types::{Address, Bloom, BloomInput, H256};
use ethrex_crypto::Crypto;
use ethrex_rlp::{
    decode::{RLPDecode, decode_bytes, decode_rlp_item, is_encoded_as_bytes},
    encode::RLPEncode,
    error::RLPDecodeError,
    structs::Decoder,
};
use serde::{Deserialize, Serialize};

use crate::types::{
    TxType,
    frame_ssz::{self, FrameHashError, SszRoot},
};
pub type Index = u64;

/// Frame receipt status codes (EIP-8141).
/// `0x2` is reserved for frames skipped due to a failed atomic batch.
pub const FRAME_RECEIPT_STATUS_FAILURE: u8 = 0;
pub const FRAME_RECEIPT_STATUS_SUCCESS: u8 = 1;
pub const FRAME_RECEIPT_STATUS_SKIPPED: u8 = 2;

/// Per-frame execution result within a frame transaction (EIP-8141)
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct FrameReceipt {
    pub status: u8,
    /// `gas_used.execution` -- execution gas the frame used, before refunds.
    pub gas_used: u64,
    /// `gas_used.state` -- the frame's final state-gas attribution. EIP-8141 makes
    /// this the state gas left standing after every state-gas refill and rollback
    /// in the transaction has been applied, so a later frame can reduce an earlier
    /// frame's value.
    pub state_gas_used: u64,
    pub logs: Vec<Log>,
}

impl RLPEncode for FrameReceipt {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        // EIP-8141: `gas_used` is the `[execution, state]` pair.
        let gas_used = (self.gas_used, self.state_gas_used);
        let payload_len = self.status.length() + gas_used.length() + self.logs.length();
        ethrex_rlp::encode::encode_length(payload_len, buf);
        self.status.encode(buf);
        gas_used.encode(buf);
        self.logs.encode(buf);
    }

    fn length(&self) -> usize {
        let payload_len = self.status.length()
            + (self.gas_used, self.state_gas_used).length()
            + self.logs.length();
        ethrex_rlp::encode::list_length(payload_len)
    }
}

impl RLPDecode for FrameReceipt {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (status, decoder) = decoder.decode_field("status")?;
        let ((gas_used, state_gas_used), decoder): ((u64, u64), _) =
            decoder.decode_field("gas_used")?;
        let (logs, decoder) = decoder.decode_field("logs")?;
        Ok((
            FrameReceipt {
                status,
                gas_used,
                state_gas_used,
                logs,
            },
            decoder.finish()?,
        ))
    }
}

/// A frame transaction's logs: its frames' logs, in frame order (EIP-8141), which its
/// consensus encoding carries only per frame.
fn frame_logs(frame_receipts: &[FrameReceipt]) -> Vec<Log> {
    frame_receipts
        .iter()
        .flat_map(|frame| frame.logs.iter().cloned())
        .collect()
}

/// Result of a transaction
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Receipt {
    pub tx_type: TxType,
    pub succeeded: bool,
    /// Cumulative gas used by this and all previous transactions in the block.
    /// This is always post-refund gas.
    /// Note: Block-level gas accounting (pre-refund for EIP-7778) uses BlockExecutionResult::block_gas_used.
    pub cumulative_gas_used: u64,
    pub logs: Vec<Log>,
    /// For frame transactions: the address that paid for gas (set by APPROVE)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payer: Option<Address>,
    /// For frame transactions: per-frame execution results
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_receipts: Option<Vec<FrameReceipt>>,
}

impl Receipt {
    pub fn new(tx_type: TxType, succeeded: bool, cumulative_gas_used: u64, logs: Vec<Log>) -> Self {
        Self {
            tx_type,
            succeeded,
            cumulative_gas_used,
            logs,
            payer: None,
            frame_receipts: None,
        }
    }

    /// Whether this receipt's logs count for log queries, and for the block-wide index of
    /// every log after them: a successful transaction's do, and a frame transaction's
    /// whether or not each frame succeeded, since the logs it holds are those of its
    /// frames that did not fail (EIP-8141). A failed transaction of any other type keeps
    /// none.
    pub fn logs_count_for_queries(&self) -> bool {
        self.succeeded || self.tx_type == TxType::Frame
    }

    /// The payer and the per-frame receipts of an EIP-8141 frame transaction's
    /// receipt, which execution always gives it. Fails for a receipt without either,
    /// rather than taking the zero address or an empty list for them.
    fn frame_fields(&self) -> Result<(&Address, &Vec<FrameReceipt>), FrameHashError> {
        match (&self.payer, &self.frame_receipts) {
            (Some(payer), Some(frame_receipts)) => Ok((payer, frame_receipts)),
            _ => Err(FrameHashError::IncompleteReceipt),
        }
    }

    /// Whether the receipt holds everything its type's does: a frame transaction's
    /// needs its payer, which may be the zero address, and its per-frame receipts,
    /// which may be none. Without them it has no SSZ root (see
    /// [`Self::frame_receipt_root`]), and it is neither stored nor sent to a peer.
    pub fn check_complete(&self) -> Result<(), FrameHashError> {
        if self.tx_type == TxType::Frame {
            self.frame_fields()?;
        }
        Ok(())
    }

    /// Appends the last two fields of every encoding of a frame transaction's receipt,
    /// `payer, [frame_receipt, ...]`. One the receipt lacks is left out, not stood in
    /// for: every decoder requires both, so none reads an incomplete receipt back as a
    /// complete one, which would give it a root.
    fn encode_frame_fields(&self, buf: &mut Vec<u8>) {
        if let Some(payer) = &self.payer {
            payer.encode(buf);
        }
        if let Some(frame_receipts) = &self.frame_receipts {
            frame_receipts.encode(buf);
        }
    }

    /// How many bytes [`Self::encode_frame_fields`] appends.
    fn frame_fields_length(&self) -> usize {
        self.payer.as_ref().map_or(0, RLPEncode::length)
            + self.frame_receipts.as_ref().map_or(0, RLPEncode::length)
    }

    pub fn encode_inner(&self) -> Vec<u8> {
        let tx_type: u8 = self.tx_type as u8;
        if self.tx_type == TxType::Frame {
            // EIP-8141 receipt: [tx_type, cumulative_gas_used, payer, [frame_receipt, ...]]
            // No top-level succeeded or logs fields.
            let payload_len =
                tx_type.length() + self.cumulative_gas_used.length() + self.frame_fields_length();
            let mut encoded_data = Vec::with_capacity(ethrex_rlp::encode::list_length(payload_len));
            ethrex_rlp::encode::encode_length(payload_len, &mut encoded_data);
            tx_type.encode(&mut encoded_data);
            self.cumulative_gas_used.encode(&mut encoded_data);
            self.encode_frame_fields(&mut encoded_data);
            encoded_data
        } else {
            let payload_len = tx_type.length()
                + self.succeeded.length()
                + self.cumulative_gas_used.length()
                + self.logs.length();
            let mut encoded_data = Vec::with_capacity(ethrex_rlp::encode::list_length(payload_len));
            ethrex_rlp::encode::encode_length(payload_len, &mut encoded_data);
            tx_type.encode(&mut encoded_data);
            self.succeeded.encode(&mut encoded_data);
            self.cumulative_gas_used.encode(&mut encoded_data);
            self.logs.encode(&mut encoded_data);
            encoded_data
        }
    }

    /// Full-fidelity INTERNAL storage encoding. NOT a wire/consensus format:
    /// the receipts trie uses `encode_trie_value_into` and P2P uses the
    /// `RLPEncode` impl (`encode_inner`). For frame receipts this additionally
    /// persists `succeeded` and the aggregated top-level `logs` (needed by
    /// eth_getLogs / eth_getTransactionReceipt), which the consensus layout
    /// intentionally omits. Non-frame receipts reuse the existing layout so
    /// databases written before this change stay readable. Fails for an incomplete
    /// frame receipt (see [`Self::check_complete`]), which is not stored.
    pub fn encode_storage(&self) -> Result<Vec<u8>, FrameHashError> {
        self.check_complete()?;
        if self.tx_type == TxType::Frame {
            let tx_type: u8 = self.tx_type as u8;
            let payload_len = tx_type.length()
                + self.succeeded.length()
                + self.cumulative_gas_used.length()
                + self.logs.length()
                + self.frame_fields_length();
            let mut buf = Vec::with_capacity(ethrex_rlp::encode::list_length(payload_len));
            ethrex_rlp::encode::encode_length(payload_len, &mut buf);
            tx_type.encode(&mut buf);
            self.succeeded.encode(&mut buf);
            self.cumulative_gas_used.encode(&mut buf);
            self.logs.encode(&mut buf);
            self.encode_frame_fields(&mut buf);
            Ok(buf)
        } else {
            Ok(self.encode_inner())
        }
    }

    /// Inverse of `encode_storage`.
    pub fn decode_storage(rlp: &[u8]) -> Result<Receipt, RLPDecodeError> {
        // Peek the tx-type (first field) to choose the layout.
        let (tx_type_byte, _): (u8, _) = Decoder::new(rlp)?.decode_field("tx-type")?;
        if TxType::from_u8(tx_type_byte) != Some(TxType::Frame) {
            // Non-frame receipts use the standard consensus decode (unchanged
            // layout) — old databases remain readable.
            return Receipt::decode(rlp);
        }
        let decoder = Decoder::new(rlp)?;
        let (_, decoder): (u8, _) = decoder.decode_field("tx-type")?;
        let (succeeded, decoder) = decoder.decode_field("succeeded")?;
        let (cumulative_gas_used, decoder) = decoder.decode_field("cumulative_gas_used")?;
        let (logs, decoder): (Vec<Log>, _) = decoder.decode_field("logs")?;
        let (payer, decoder): (Address, _) = decoder.decode_field("payer")?;
        let (frame_receipts, decoder): (Vec<FrameReceipt>, _) =
            decoder.decode_field("frame_receipts")?;
        decoder.finish()?;
        // A frame receipt received from a peer was stored without its logs at the top
        // level, which its consensus encoding does not carry: they are its frames' logs.
        let logs = if logs.is_empty() {
            frame_logs(&frame_receipts)
        } else {
            logs
        };
        Ok(Receipt {
            tx_type: TxType::Frame,
            succeeded,
            cumulative_gas_used,
            logs,
            payer: Some(payer),
            frame_receipts: Some(frame_receipts),
        })
    }

    /// Calls `on_log(index, address, topics, data)` for each log of a receipt encoded with
    /// [`Self::encode_storage`], in order, `index` counting from 0 within the receipt, and
    /// returns how many logs it has, without building the [`Receipt`] or any [`Log`]: the
    /// topics are read into a buffer on the stack, or on the heap past four, and the data
    /// is borrowed from `rlp`.
    ///
    /// The logs of a failed transaction count for no log query, except a frame
    /// transaction's (see [`Self::logs_count_for_queries`]), so for a failed receipt of
    /// another type this returns `Ok(0)` without calling `on_log` or reading past its
    /// status. Any other receipt is checked as [`Self::decode_storage`] checks it, and
    /// fails where it fails,
    /// except that the per-frame receipts of a frame transaction are only checked to be a
    /// list when the receipt holds its logs at the top level. One stored without them, as
    /// a frame receipt received from a peer was, has its frames' logs, in frame order,
    /// which are read from its per-frame receipts. On an error, `on_log` may already have
    /// been called for the logs before the malformed one.
    pub fn scan_storage_logs<F>(rlp: &[u8], mut on_log: F) -> Result<u64, RLPDecodeError>
    where
        F: FnMut(u64, Address, &[H256], &[u8]),
    {
        let (is_list, fields, after) = decode_rlp_item(rlp)?;
        if !is_list {
            return Err(RLPDecodeError::UnexpectedString);
        }
        let (tx_type, fields) = u8::decode_unfinished(fields)?;
        let Some(tx_type) = TxType::from_u8(tx_type) else {
            return Err(RLPDecodeError::Custom(
                "Invalid transaction type".to_string(),
            ));
        };
        // Only the frame layout tolerates bytes after the receipt, as `decode_storage` does.
        if tx_type != TxType::Frame && !after.is_empty() {
            return Err(RLPDecodeError::InvalidLength);
        }
        let (succeeded, fields) = bool::decode_unfinished(fields)?;
        if !succeeded && tx_type != TxType::Frame {
            return Ok(0);
        }
        let (_cumulative_gas_used, fields) = u64::decode_unfinished(fields)?;
        let (is_list, logs, mut fields) = decode_rlp_item(fields)?;
        if !is_list {
            return Err(RLPDecodeError::MalformedData);
        }
        let mut frame_receipts = None;
        if tx_type == TxType::Frame {
            let (_payer, rest) = Address::decode_unfinished(fields)?;
            let (is_list, frames, rest) = decode_rlp_item(rest)?;
            if !is_list {
                return Err(RLPDecodeError::MalformedData);
            }
            frame_receipts = Some(frames);
            fields = rest;
        }
        if !fields.is_empty() {
            return Err(RLPDecodeError::MalformedData);
        }

        let mut scanner = LogScanner::default();
        match frame_receipts {
            Some(mut frames) if logs.is_empty() => {
                while !frames.is_empty() {
                    let (is_list, frame, rest) = decode_rlp_item(frames)?;
                    if !is_list {
                        return Err(RLPDecodeError::UnexpectedString);
                    }
                    frames = rest;
                    let (_status, frame) = u8::decode_unfinished(frame)?;
                    let (_gas_used, frame) = <(u64, u64)>::decode_unfinished(frame)?;
                    let (is_list, frame_logs, frame) = decode_rlp_item(frame)?;
                    if !is_list || !frame.is_empty() {
                        return Err(RLPDecodeError::MalformedData);
                    }
                    scanner.scan(frame_logs, &mut on_log)?;
                }
            }
            _ => scanner.scan(logs, &mut on_log)?,
        }
        Ok(scanner.count)
    }

    pub fn encode_inner_with_bloom(&self, crypto: &dyn Crypto) -> Vec<u8> {
        self.encode_inner_with_precomputed_bloom(bloom_from_logs(&self.logs, crypto))
    }

    /// Like [`Self::encode_inner_with_bloom`] but takes an already-computed bloom, so
    /// callers that also need the bloom for other purposes (e.g. the aggregate header
    /// `logs_bloom`) don't recompute it.
    pub fn encode_inner_with_precomputed_bloom(&self, bloom: Bloom) -> Vec<u8> {
        let mut encode_buf = Vec::new();
        self.encode_inner_with_precomputed_bloom_into(bloom, &mut encode_buf);
        encode_buf
    }

    /// Appends the consensus receipt encoding (`[tx_type] || rlp(...)`) directly into
    /// `encode_buf` with a single exact capacity reservation and no intermediate copy buffer.
    pub fn encode_inner_with_precomputed_bloom_into(&self, bloom: Bloom, encode_buf: &mut Vec<u8>) {
        if self.tx_type == TxType::Frame {
            // EIP-8141 ReceiptPayload:
            // [cumulative_gas_used, payer, [frame_receipt, ...]]
            // No succeeded, no bloom, no top-level logs.
            let payload_len = self.cumulative_gas_used.length() + self.frame_fields_length();
            let list_len = ethrex_rlp::encode::list_length(payload_len);
            encode_buf.reserve(1 + list_len);
            encode_buf.push(self.tx_type as u8);
            ethrex_rlp::encode::encode_length(payload_len, encode_buf);
            self.cumulative_gas_used.encode(encode_buf);
            self.encode_frame_fields(encode_buf);
        } else {
            let payload_len = self.succeeded.length()
                + self.cumulative_gas_used.length()
                + bloom.length()
                + self.logs.length();
            let list_len = ethrex_rlp::encode::list_length(payload_len);
            let type_len = usize::from(self.tx_type != TxType::Legacy);
            encode_buf.reserve(type_len + list_len);
            if self.tx_type != TxType::Legacy {
                encode_buf.push(self.tx_type as u8);
            }
            ethrex_rlp::encode::encode_length(payload_len, encode_buf);
            self.succeeded.encode(encode_buf);
            self.cumulative_gas_used.encode(encode_buf);
            bloom.encode(encode_buf);
            self.logs.encode(encode_buf);
        }
    }

    /// Appends the value the receipt trie holds for this receipt to `buf`: its
    /// consensus encoding (see [`Self::encode_inner_with_precomputed_bloom_into`]),
    /// or for an EIP-8141 frame transaction's receipt
    /// `FRAME_TX_TYPE || hash_tree_root(ssz_receipt(...))`, 41 bytes (see
    /// [`Self::frame_receipt_root`]). Fails, appending nothing, for a frame
    /// transaction's receipt that has no SSZ root.
    pub fn encode_trie_value_into(
        &self,
        bloom: Bloom,
        buf: &mut Vec<u8>,
    ) -> Result<(), FrameHashError> {
        if self.tx_type == TxType::Frame {
            let root = self.frame_receipt_root()?;
            buf.reserve(1 + root.len());
            buf.push(TxType::Frame as u8);
            buf.extend_from_slice(&root);
        } else {
            self.encode_inner_with_precomputed_bloom_into(bloom, buf);
        }
        Ok(())
    }

    /// `hash_tree_root(ssz_receipt(cumulative_gas_used, payer, frame_receipts))`
    /// (EIP-8141 §Merkleization), over the fields an EIP-8141 frame transaction's
    /// receipt holds. Fails for a receipt without its payer or its per-frame
    /// receipts, which execution always gives it, rather than taking the zero
    /// address or an empty list for them, and when a log of a frame receipt has more
    /// than `MAX_TOPICS_PER_LOG` topics, which no execution emits.
    pub fn frame_receipt_root(&self) -> Result<SszRoot, FrameHashError> {
        let (payer, frame_receipts) = self.frame_fields()?;
        frame_ssz::frame_tx_receipt_root(self.cumulative_gas_used, payer, frame_receipts)
    }

    /// Inverse of [`Receipt::encode_inner_with_bloom`].
    ///
    /// Parses a receipt from the RLP form `encode_inner_with_bloom` produces, the
    /// eth/68 wire item: the raw `tx_type || rlp(payload)` (typed) or `rlp(payload)`
    /// (legacy). For every type but an EIP-8141 frame transaction's it is also the
    /// value the receipt trie holds. A frame transaction's receipt trie value is
    /// instead `FRAME_TX_TYPE || hash_tree_root(ssz_receipt(...))`, 41 bytes (see
    /// [`Self::encode_trie_value_into`]), which is not this form and is not decoded.
    /// Returns the decoded receipt and the remaining bytes after the consumed payload.
    ///
    /// For non-frame receipts the layout is `[succeeded, cumulative_gas_used,
    /// bloom, logs]`; the bloom is dropped because [`Receipt`] does not store it.
    /// For frame receipts (tx_type 0x06) the layout is the EIP-8141
    /// `[cumulative_gas_used, payer, [frame_receipt, ...]]`: there is no
    /// top-level `succeeded` (it is derived from the frame statuses, identical
    /// to the `RLPDecode for Receipt` frame branch) and no top-level `logs` (they
    /// are the frames' logs, in frame order, as execution gives them). The payer is
    /// kept as encoded, the zero address included.
    pub fn decode_inner_with_bloom(rlp: &[u8]) -> Result<(Receipt, &[u8]), RLPDecodeError> {
        // Determine the tx type from the optional 1-byte type prefix. A leading
        // byte < 0x7f denotes the EIP-2718 type; otherwise it is a legacy
        // receipt (whose payload starts directly with an RLP list header).
        let (tx_type, payload) = match rlp.first() {
            // A legacy receipt has no type prefix (EIP-2718), and the encoder never
            // writes one: `0x00 || rlp(payload)` would be a second encoding of it.
            Some(0x00) => {
                return Err(RLPDecodeError::Custom(
                    "legacy receipt with a type prefix".to_string(),
                ));
            }
            Some(byte) if *byte < 0x7f => {
                let Some(tx_type) = TxType::from_u8(*byte) else {
                    return Err(RLPDecodeError::Custom(format!(
                        "Invalid transaction type: {byte}"
                    )));
                };
                (tx_type, &rlp[1..])
            }
            _ => (TxType::Legacy, rlp),
        };

        if tx_type == TxType::Frame {
            let decoder = Decoder::new(payload)?;
            let (cumulative_gas_used, decoder) = decoder.decode_field("cumulative_gas_used")?;
            let (payer, decoder): (Address, _) = decoder.decode_field("payer")?;
            let (frame_receipts, decoder): (Vec<FrameReceipt>, _) =
                decoder.decode_field("frame_receipts")?;
            // `finish`: extra fields after the known ones are a malformed receipt.
            let remaining = decoder.finish()?;
            // Derive succeeded from frame receipts: true iff every frame's status
            // is SUCCESS (same rule as `RLPDecode for Receipt`).
            let succeeded = frame_receipts
                .iter()
                .all(|fr| fr.status == FRAME_RECEIPT_STATUS_SUCCESS);
            Ok((
                Receipt {
                    tx_type,
                    succeeded,
                    cumulative_gas_used,
                    logs: frame_logs(&frame_receipts),
                    payer: Some(payer),
                    frame_receipts: Some(frame_receipts),
                },
                remaining,
            ))
        } else {
            let decoder = Decoder::new(payload)?;
            let (succeeded, decoder) = decoder.decode_field("succeeded")?;
            let (cumulative_gas_used, decoder) = decoder.decode_field("cumulative_gas_used")?;
            // Decode and discard the bloom: it is derivable from the logs and is
            // not stored on `Receipt`.
            let (_bloom, decoder): (Bloom, _) = decoder.decode_field("bloom")?;
            let (logs, decoder) = decoder.decode_field("logs")?;
            let remaining = decoder.finish()?;
            Ok((
                Receipt {
                    tx_type,
                    succeeded,
                    cumulative_gas_used,
                    logs,
                    payer: None,
                    frame_receipts: None,
                },
                remaining,
            ))
        }
    }
}

/// Reads the encoded logs of one receipt in place for [`Receipt::scan_storage_logs`],
/// counting them across the lists it is given.
#[derive(Default)]
struct LogScanner {
    count: u64,
    stack_topics: [H256; 4],
    heap_topics: Vec<H256>,
}

impl LogScanner {
    /// Calls `on_log` for each log of the encoded log list `logs`, its index counting on
    /// from the logs of the lists read before it.
    fn scan<F>(&mut self, mut logs: &[u8], on_log: &mut F) -> Result<(), RLPDecodeError>
    where
        F: FnMut(u64, Address, &[H256], &[u8]),
    {
        while !logs.is_empty() {
            let (is_list, log, rest) = decode_rlp_item(logs)?;
            if !is_list {
                return Err(RLPDecodeError::UnexpectedString);
            }
            logs = rest;
            let (address, log) = Address::decode_unfinished(log)?;
            let (is_list, mut topic_items, log) = decode_rlp_item(log)?;
            if !is_list {
                return Err(RLPDecodeError::MalformedData);
            }
            let mut topic_count = 0;
            self.heap_topics.clear();
            while !topic_items.is_empty() {
                let (topic, rest) = H256::decode_unfinished(topic_items)?;
                topic_items = rest;
                match self.stack_topics.get_mut(topic_count) {
                    Some(slot) => *slot = topic,
                    None => {
                        if self.heap_topics.is_empty() {
                            self.heap_topics.extend_from_slice(&self.stack_topics);
                        }
                        self.heap_topics.push(topic);
                    }
                }
                topic_count += 1;
            }
            let (data, log) = decode_bytes(log)?;
            if !log.is_empty() {
                return Err(RLPDecodeError::MalformedData);
            }
            let topics = self
                .stack_topics
                .get(..topic_count)
                .unwrap_or(self.heap_topics.as_slice());
            on_log(self.count, address, topics, data);
            self.count += 1;
        }
        Ok(())
    }
}

pub fn bloom_from_logs(logs: &[Log], crypto: &dyn Crypto) -> Bloom {
    let mut bloom = Bloom::zero();
    if logs.is_empty() {
        return bloom;
    }
    let mut inputs: [&[u8]; 8] = [&[]; 8];
    let mut hashes = [[0u8; 32]; 8];
    let mut count = 0usize;

    let flush = |inputs: &[&[u8]], hashes: &mut [[u8; 32]], bloom: &mut Bloom| {
        if inputs.len() == 1 {
            let h = crypto.keccak256(inputs[0]);
            bloom.accrue(BloomInput::Hash(&h));
        } else if !inputs.is_empty() {
            crypto.keccak256_batch(inputs, hashes);
            for hash in hashes.iter() {
                bloom.accrue(BloomInput::Hash(hash));
            }
        }
    };

    if logs.len() == 1 {
        let log = &logs[0];
        inputs[count] = log.address.as_bytes();
        count += 1;
        for topic in log.topics.iter() {
            inputs[count] = topic.as_bytes();
            count += 1;
            if count == 8 {
                flush(&inputs[..8], &mut hashes[..8], &mut bloom);
                count = 0;
            }
        }
        if count > 0 {
            flush(&inputs[..count], &mut hashes[..count], &mut bloom);
        }
        return bloom;
    }

    // Stack-only direct-mapped dedup cache: Bloom OR is idempotent, so repeated emitter
    // addresses and event topics (e.g. ERC-20 Transfer / Swap / Mint batches) skip redundant
    // Keccak-256 hashing with zero heap allocation.
    let mut seen_addrs = [Address::zero(); 8];
    let mut addr_mask = 0u8;
    let mut seen_topics = [H256::zero(); 16];
    let mut topic_mask = 0u16;

    for log in logs {
        let addr_bytes = log.address.as_bytes();
        let addr_slot = ((addr_bytes[19] ^ addr_bytes[0]) & 7) as usize;
        let addr_bit = 1u8 << addr_slot;
        if (addr_mask & addr_bit) == 0 || seen_addrs[addr_slot] != log.address {
            addr_mask |= addr_bit;
            seen_addrs[addr_slot] = log.address;
            inputs[count] = addr_bytes;
            count += 1;
            if count == 8 {
                flush(&inputs[..8], &mut hashes[..8], &mut bloom);
                count = 0;
            }
        }
        for topic in log.topics.iter() {
            let topic_bytes = topic.as_bytes();
            let topic_slot = ((topic_bytes[31] ^ topic_bytes[0]) & 15) as usize;
            let topic_bit = 1u16 << topic_slot;
            if (topic_mask & topic_bit) == 0 || seen_topics[topic_slot] != *topic {
                topic_mask |= topic_bit;
                seen_topics[topic_slot] = *topic;
                inputs[count] = topic_bytes;
                count += 1;
                if count == 8 {
                    flush(&inputs[..8], &mut hashes[..8], &mut bloom);
                    count = 0;
                }
            }
        }
    }
    if count > 0 {
        flush(&inputs[..count], &mut hashes[..count], &mut bloom);
    }
    bloom
}

impl RLPEncode for Receipt {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        let encoded_inner = self.encode_inner();
        buf.put_slice(&encoded_inner);
    }
}

impl RLPDecode for Receipt {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (tx_type, decoder): (u8, _) = decoder.decode_field("tx-type")?;

        let Some(tx_type) = TxType::from_u8(tx_type) else {
            return Err(RLPDecodeError::Custom(
                "Invalid transaction type".to_string(),
            ));
        };

        if tx_type == TxType::Frame {
            // EIP-8141 receipt: [tx_type, cumulative_gas_used, payer, [frame_receipt, ...]]
            let (cumulative_gas_used, decoder) = decoder.decode_field("cumulative_gas_used")?;
            let (payer, decoder): (Address, _) = decoder.decode_field("payer")?;
            let (frame_receipts, decoder): (Vec<FrameReceipt>, _) =
                decoder.decode_field("frame_receipts")?;
            // Derive succeeded from frame receipts: true iff every frame's status is SUCCESS.
            // Any FAILURE or SKIPPED frame disqualifies the transaction from `succeeded`.
            let succeeded = frame_receipts
                .iter()
                .all(|fr| fr.status == FRAME_RECEIPT_STATUS_SUCCESS);
            Ok((
                Receipt {
                    tx_type,
                    succeeded,
                    cumulative_gas_used,
                    logs: frame_logs(&frame_receipts),
                    payer: Some(payer),
                    frame_receipts: Some(frame_receipts),
                },
                decoder.finish()?,
            ))
        } else {
            let (succeeded, decoder) = decoder.decode_field("succeeded")?;
            let (cumulative_gas_used, decoder) = decoder.decode_field("cumulative_gas_used")?;
            let (logs, decoder) = decoder.decode_field("logs")?;
            Ok((
                Receipt {
                    tx_type,
                    succeeded,
                    cumulative_gas_used,
                    logs,
                    payer: None,
                    frame_receipts: None,
                },
                decoder.finish()?,
            ))
        }
    }
}

/// Result of a transaction
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct ReceiptWithBloom {
    pub tx_type: TxType,
    pub succeeded: bool,
    /// Cumulative gas used by this and all previous transactions in the block.
    /// This is always post-refund gas.
    /// Note: Block-level gas accounting (pre-refund for EIP-7778) uses BlockExecutionResult::block_gas_used.
    pub cumulative_gas_used: u64,
    pub bloom: Bloom,
    pub logs: Vec<Log>,
}

impl ReceiptWithBloom {
    pub fn new(tx_type: TxType, succeeded: bool, cumulative_gas_used: u64, logs: Vec<Log>) -> Self {
        Self {
            tx_type,
            succeeded,
            cumulative_gas_used,
            bloom: bloom_from_logs(&logs, &ethrex_crypto::NativeCrypto),
            logs,
        }
    }

    // By reading the typed transactions EIP, and some geth code:
    // - https://eips.ethereum.org/EIPS/eip-2718
    // - https://github.com/ethereum/go-ethereum/blob/330190e476e2a2de4aac712551629a4134f802d5/core/types/receipt.go#L143
    // We've noticed the are some subtleties around encoding receipts and transactions.
    // First, `encode_inner` will encode a receipt according
    // to the RLP of its fields, if typed, the RLP of the fields
    // is padded with the byte representing this type.
    // For P2P messages, receipts are re-encoded as bytes
    // (see the `encode` implementation for receipt).
    // For debug and computing receipt roots, the expected
    // RLP encodings are the ones returned by `encode_inner`.
    // On some documentations, this is also called the `consensus-encoding`
    // for a receipt.

    /// Encodes Receipts in the following formats:
    /// A) Legacy receipts: rlp(receipt)
    /// B) Non legacy receipts: tx_type | rlp(receipt).
    pub fn encode_inner(&self) -> Vec<u8> {
        let payload_len = self.succeeded.length()
            + self.cumulative_gas_used.length()
            + self.bloom.length()
            + self.logs.length();
        let list_len = ethrex_rlp::encode::list_length(payload_len);
        let type_len = usize::from(self.tx_type != TxType::Legacy);
        let mut encode_buff = Vec::with_capacity(type_len + list_len);
        if self.tx_type != TxType::Legacy {
            encode_buff.push(self.tx_type as u8);
        }
        ethrex_rlp::encode::encode_length(payload_len, &mut encode_buff);
        self.succeeded.encode(&mut encode_buff);
        self.cumulative_gas_used.encode(&mut encode_buff);
        self.bloom.encode(&mut encode_buff);
        self.logs.encode(&mut encode_buff);
        encode_buff
    }

    /// Decodes Receipts in the following formats:
    /// A) Legacy receipts: rlp(receipt)
    /// B) Non legacy receipts: tx_type | rlp(receipt).
    pub fn decode_inner(rlp: &[u8]) -> Result<Self, RLPDecodeError> {
        // Obtain TxType
        let (tx_type, rlp) = match rlp.first() {
            Some(tx_type) if *tx_type < 0x7f => {
                let tx_type = match tx_type {
                    0x0 => TxType::Legacy,
                    0x1 => TxType::EIP2930,
                    0x2 => TxType::EIP1559,
                    0x3 => TxType::EIP4844,
                    0x4 => TxType::EIP7702,
                    0x6 => TxType::Frame,
                    0x7d => TxType::FeeToken,
                    0x7e => TxType::Privileged,
                    ty => {
                        return Err(RLPDecodeError::Custom(format!(
                            "Invalid transaction type: {ty}"
                        )));
                    }
                };
                (tx_type, &rlp[1..])
            }
            _ => (TxType::Legacy, rlp),
        };
        let decoder = Decoder::new(rlp)?;
        let (succeeded, decoder) = decoder.decode_field("succeeded")?;
        let (cumulative_gas_used, decoder) = decoder.decode_field("cumulative_gas_used")?;
        let (bloom, decoder) = decoder.decode_field("bloom")?;
        let (logs, decoder) = decoder.decode_field("logs")?;
        decoder.finish()?;

        Ok(Self {
            tx_type,
            succeeded,
            cumulative_gas_used,
            bloom,
            logs,
        })
    }
}

impl RLPEncode for ReceiptWithBloom {
    /// Receipts can be encoded in the following formats:
    /// A) Legacy receipts: rlp(receipt)
    /// B) Non legacy receipts: rlp(Bytes(tx_type | rlp(receipt))).
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        match self.tx_type {
            TxType::Legacy => {
                let legacy_encoded = self.encode_inner();
                buf.put_slice(&legacy_encoded);
            }
            _ => {
                let typed_recepipt_encoded = self.encode_inner();
                let bytes = Bytes::from(typed_recepipt_encoded);
                bytes.encode(buf);
            }
        };
    }
}

impl RLPDecode for ReceiptWithBloom {
    /// Receipts can be encoded in the following formats:
    /// A) Legacy receipts: rlp(receipt)
    /// B) Non legacy receipts: rlp(Bytes(tx_type | rlp(receipt))).
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        // The minimum size for a ReceiptWithBloom is > 256 bytes (due to the Bloom type field) meaning that it is safe
        // to check for bytes prefix to diferenticate between legacy receipts and non-legacy receipt payloads
        let (tx_type, rlp, envelope_rest) = if is_encoded_as_bytes(rlp)? {
            // `decode_bytes` checks the envelope's declared length against the input and
            // splits off what follows it, so a wrong length is rejected rather than ignored.
            let (payload, envelope_rest) = decode_bytes(rlp)?;
            // No `0x0`: a legacy receipt is a bare list, never a typed envelope (EIP-2718),
            // and the encoder never wraps one.
            let tx_type = match payload.first().ok_or(RLPDecodeError::InvalidLength)? {
                0x1 => TxType::EIP2930,
                0x2 => TxType::EIP1559,
                0x3 => TxType::EIP4844,
                0x4 => TxType::EIP7702,
                0x6 => TxType::Frame,
                0x7d => TxType::FeeToken,
                0x7e => TxType::Privileged,
                ty => {
                    return Err(RLPDecodeError::Custom(format!(
                        "Invalid transaction type: {ty}"
                    )));
                }
            };
            (tx_type, &payload[1..], Some(envelope_rest))
        } else {
            (TxType::Legacy, rlp, None)
        };

        let decoder = Decoder::new(rlp)?;
        let (succeeded, decoder) = decoder.decode_field("succeeded")?;
        let (cumulative_gas_used, decoder) = decoder.decode_field("cumulative_gas_used")?;
        let (bloom, decoder) = decoder.decode_field("bloom")?;
        let (logs, decoder) = decoder.decode_field("logs")?;

        Ok((
            ReceiptWithBloom {
                tx_type,
                succeeded,
                cumulative_gas_used,
                bloom,
                logs,
            },
            match (decoder.finish()?, envelope_rest) {
                // The receipt list must fill the typed envelope exactly.
                ([], Some(rest)) => rest,
                (_, Some(_)) => return Err(RLPDecodeError::InvalidLength),
                (rest, None) => rest,
            },
        ))
    }
}

impl From<&Receipt> for ReceiptWithBloom {
    fn from(receipt: &Receipt) -> Self {
        Self {
            tx_type: receipt.tx_type,
            succeeded: receipt.succeeded,
            cumulative_gas_used: receipt.cumulative_gas_used,
            bloom: bloom_from_logs(&receipt.logs, &ethrex_crypto::NativeCrypto),
            logs: receipt.logs.clone(),
        }
    }
}

impl From<&ReceiptWithBloom> for Receipt {
    fn from(receipt: &ReceiptWithBloom) -> Self {
        Self {
            tx_type: receipt.tx_type,
            succeeded: receipt.succeeded,
            cumulative_gas_used: receipt.cumulative_gas_used,
            logs: receipt.logs.clone(),
            payer: None,
            frame_receipts: None,
        }
    }
}

/// Data record produced during the execution of a transaction.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Log {
    pub address: Address,
    pub topics: Vec<H256>,
    pub data: Bytes,
}

impl RLPEncode for Log {
    #[inline]
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        let payload_len = self.address.length() + self.topics.length() + self.data.length();
        ethrex_rlp::encode::encode_length(payload_len, buf);
        self.address.encode(buf);
        self.topics.encode(buf);
        self.data.encode(buf);
    }

    #[inline]
    fn length(&self) -> usize {
        let payload_len = self.address.length() + self.topics.length() + self.data.length();
        ethrex_rlp::encode::list_length(payload_len)
    }
}

impl RLPDecode for Log {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (address, decoder) = decoder.decode_field("address")?;
        let (topics, decoder) = decoder.decode_field("topics")?;
        let (data, decoder) = decoder.decode_field("data")?;
        let log = Log {
            address,
            topics,
            data,
        };
        Ok((log, decoder.finish()?))
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use ethrex_rlp::structs::Encoder;

    fn h256_from_hex(s: &str) -> H256 {
        H256::from_slice(&hex::decode(s).unwrap())
    }

    /// Before Byzantium (EIP-658) a receipt's first field is a 32-byte post-state
    /// root, not a status flag. `Receipt` has no field for it, so such a receipt
    /// cannot be decoded — the `bool` decode of field 0 rejects the 32-byte
    /// string. This is why history backfill clamps its floor at the Byzantium
    /// block instead of descending to genesis: pre-Byzantium receipts can never be
    /// fetched, and trying would fail every request and penalize honest peers.
    ///
    /// If this test ever starts passing, `Receipt` has gained a representation for
    /// the pre-EIP-658 form and that clamp can be revisited.
    #[test]
    fn pre_byzantium_receipt_cannot_be_decoded() {
        // rlp([post_state_root(32B), cumulative_gas_used, bloom(256B), logs]) —
        // the pre-EIP-658 consensus form.
        // Two receipts identical except for field 0: a post-Byzantium status flag
        // versus a pre-Byzantium 32-byte post-state root. Encoding both and
        // decoding each isolates the failure to that field, without inspecting
        // error text.
        fn encode_with_first_field<T: RLPEncode>(first: &T) -> Vec<u8> {
            let mut buf = Vec::new();
            Encoder::new(&mut buf)
                .encode_field(first)
                .encode_field(&21_000u64)
                .encode_field(&Bloom::zero())
                .encode_field(&Vec::<Log>::new())
                .finish();
            buf
        }

        let post_byzantium = encode_with_first_field(&true);
        assert!(
            Receipt::decode_inner_with_bloom(&post_byzantium).is_ok(),
            "a status-flag (post-Byzantium) receipt must decode"
        );

        let pre_byzantium = encode_with_first_field(&H256::from([0x11u8; 32]));
        assert!(
            Receipt::decode_inner_with_bloom(&pre_byzantium).is_err(),
            "a post-state-root (pre-Byzantium) receipt must not decode"
        );
    }

    #[test]
    fn test_encode_decode_receipt_legacy() {
        let receipt = Receipt {
            tx_type: TxType::Legacy,
            succeeded: true,
            cumulative_gas_used: 1200,
            logs: vec![Log {
                address: Address::random(),
                topics: vec![],
                data: Bytes::from_static(b"foo"),
            }],
            payer: None,
            frame_receipts: None,
        };
        let encoded_receipt = receipt.encode_to_vec();
        assert_eq!(receipt, Receipt::decode(&encoded_receipt).unwrap())
    }

    #[test]
    fn test_encode_decode_receipt_non_legacy() {
        let receipt = Receipt {
            tx_type: TxType::EIP4844,
            succeeded: true,
            cumulative_gas_used: 1500,
            logs: vec![Log {
                address: Address::random(),
                topics: vec![],
                data: Bytes::from_static(b"bar"),
            }],
            payer: None,
            frame_receipts: None,
        };
        let encoded_receipt = receipt.encode_to_vec();
        assert_eq!(receipt, Receipt::decode(&encoded_receipt).unwrap())
    }

    #[test]
    fn test_encode_decode_inner_receipt_legacy() {
        let receipt = ReceiptWithBloom {
            tx_type: TxType::Legacy,
            succeeded: true,
            cumulative_gas_used: 1200,
            bloom: Bloom::random(),
            logs: vec![Log {
                address: Address::random(),
                topics: vec![],
                data: Bytes::from_static(b"foo"),
            }],
        };
        let encoded_receipt = receipt.encode_inner();
        assert_eq!(
            receipt,
            ReceiptWithBloom::decode_inner(&encoded_receipt).unwrap()
        )
    }

    #[test]
    fn test_encode_decode_receipt_inner_non_legacy() {
        let receipt = ReceiptWithBloom {
            tx_type: TxType::EIP4844,
            succeeded: true,
            cumulative_gas_used: 1500,
            bloom: Bloom::random(),
            logs: vec![Log {
                address: Address::random(),
                topics: vec![],
                data: Bytes::from_static(b"bar"),
            }],
        };
        let encoded_receipt = receipt.encode_inner();
        assert_eq!(
            receipt,
            ReceiptWithBloom::decode_inner(&encoded_receipt).unwrap()
        )
    }

    #[test]
    fn test_encode_receipt_with_bloom() {
        let receipt = Receipt {
            tx_type: TxType::EIP1559,
            succeeded: true,
            cumulative_gas_used: 1500,
            logs: vec![Log {
                address: Address::random(),
                topics: vec![
                    h256_from_hex(
                        "e70c0d1060ffbafc84e0e18d028245de3deeb0f41ecbade6562fa657d85ae945",
                    ),
                    h256_from_hex(
                        "e7e9cd61c8c6cb313324d785aa130fe50a7b9885e4d1d7700a327c5e9ae4e183",
                    ),
                    h256_from_hex(
                        "666d827b9db958c08f7186f127e3d9ea6a97288bcc4b527951ce493f6e2b76c4",
                    ),
                    h256_from_hex(
                        "28b4366544dccafad7b61138e9ada51706e85bb217a20cfa1c86e2648f8f369a",
                    ),
                    h256_from_hex(
                        "85cf9717f65c70d71cc6175f653512c13ce7b6a9bc5d9c2b9c49b2d2d6cb9536",
                    ),
                ],
                data: Bytes::from_static(b"bar"),
            }],
            payer: None,
            frame_receipts: None,
        };
        let encoded_receipt = receipt.encode_inner_with_bloom(&ethrex_crypto::NativeCrypto);

        let correct_bloom = {
            let mut bloom = Bloom::zero();
            for log in receipt.logs {
                bloom.accrue(BloomInput::Raw(log.address.as_ref()));
                for topic in log.topics.iter() {
                    bloom.accrue(BloomInput::Raw(topic.as_ref()));
                }
            }
            bloom
        };
        let receipt_with_bloom = ReceiptWithBloom::decode_inner(&encoded_receipt).unwrap();
        assert_eq!(receipt_with_bloom.bloom, correct_bloom);
    }

    #[test]
    fn test_frame_receipt_rlp_roundtrip() {
        let fr = FrameReceipt {
            status: FRAME_RECEIPT_STATUS_SUCCESS,
            gas_used: 21000,
            state_gas_used: 0,
            logs: vec![Log {
                address: Address::random(),
                topics: vec![],
                data: Bytes::from_static(b"test"),
            }],
        };
        let encoded = fr.encode_to_vec();
        let decoded = FrameReceipt::decode(&encoded).unwrap();
        assert_eq!(fr, decoded);
    }

    #[test]
    fn test_frame_receipt_skipped_status_rlp_roundtrip() {
        // EIP-8141 §Receipt: status code 0x2 marks frames skipped by a failed atomic batch.
        let fr = FrameReceipt {
            status: FRAME_RECEIPT_STATUS_SKIPPED,
            gas_used: 0,
            state_gas_used: 0,
            logs: vec![],
        };
        let encoded = fr.encode_to_vec();
        // Consensus bytes: list(5) = [status 0x02, gas_used list(2) = [0x80, 0x80],
        // logs [] (0xc0)]. EIP-8141 makes `gas_used` the `[execution, state]` pair,
        // so a skipped frame's zeros are an inner list rather than one scalar.
        // Asserted literally so a status-code regression (e.g. back to 0x3), or a
        // silent collapse of the pair, fails here and not only at a higher layer.
        assert_eq!(
            encoded,
            vec![0xc5, 0x02, 0xc2, 0x80, 0x80, 0xc0],
            "skipped frame receipt must encode status 0x02 and a two-dimensional gas_used"
        );
        let decoded = FrameReceipt::decode(&encoded).unwrap();
        assert_eq!(fr, decoded);
        assert_eq!(decoded.status, FRAME_RECEIPT_STATUS_SKIPPED);
        assert_eq!(decoded.status, 2, "skipped status must decode back to 2");
    }

    #[test]
    fn test_receipt_with_frame_fields_rlp_roundtrip() {
        // Frame receipts encode as [cumulative_gas_used, payer, [frame_receipts]]
        // without top-level succeeded or logs. On decode, succeeded is derived
        // from frame receipts and the logs are the frames' logs.
        let receipt = Receipt {
            tx_type: TxType::Frame,
            succeeded: true,
            cumulative_gas_used: 315000,
            logs: vec![Log {
                address: Address::from_low_u64_be(0xbeef),
                topics: vec![],
                data: Bytes::from_static(b"frame2"),
            }],
            payer: Some(Address::from_low_u64_be(0x1234)),
            frame_receipts: Some(vec![
                FrameReceipt {
                    status: FRAME_RECEIPT_STATUS_SUCCESS,
                    gas_used: 100000,
                    state_gas_used: 0,
                    logs: vec![],
                },
                FrameReceipt {
                    status: FRAME_RECEIPT_STATUS_SUCCESS,
                    gas_used: 200000,
                    state_gas_used: 0,
                    logs: vec![Log {
                        address: Address::from_low_u64_be(0xbeef),
                        topics: vec![],
                        data: Bytes::from_static(b"frame2"),
                    }],
                },
            ]),
        };
        let encoded = receipt.encode_to_vec();
        let decoded = Receipt::decode(&encoded).unwrap();
        assert_eq!(decoded.tx_type, TxType::Frame);
        assert_eq!(decoded.cumulative_gas_used, 315000);
        assert_eq!(decoded.payer, Some(Address::from_low_u64_be(0x1234)));
        assert!(decoded.succeeded); // derived: all frame receipts succeeded
        assert_eq!(decoded.logs, receipt.logs); // rebuilt from the frames' logs
        assert_eq!(decoded.frame_receipts, receipt.frame_receipts);
        assert_eq!(decoded, receipt);
    }

    #[test]
    fn test_frame_receipt_succeeded_derived_from_frames() {
        let receipt = Receipt {
            tx_type: TxType::Frame,
            succeeded: true, // will be overridden on decode
            cumulative_gas_used: 100000,
            logs: vec![],
            payer: Some(Address::from_low_u64_be(0x1)),
            frame_receipts: Some(vec![
                FrameReceipt {
                    status: FRAME_RECEIPT_STATUS_SUCCESS,
                    gas_used: 50000,
                    state_gas_used: 0,
                    logs: vec![],
                },
                FrameReceipt {
                    status: FRAME_RECEIPT_STATUS_FAILURE,
                    gas_used: 50000,
                    state_gas_used: 0,
                    logs: vec![],
                },
            ]),
        };
        let encoded = receipt.encode_to_vec();
        let decoded = Receipt::decode(&encoded).unwrap();
        assert!(!decoded.succeeded); // one frame failed
    }

    #[test]
    fn test_frame_receipt_skipped_disqualifies_succeeded() {
        // A SKIPPED frame must not count as success: spec implies the tx outcome
        // is not fully successful when any atomic batch failed.
        let receipt = Receipt {
            tx_type: TxType::Frame,
            succeeded: false,
            cumulative_gas_used: 100000,
            logs: vec![],
            payer: Some(Address::from_low_u64_be(0x1)),
            frame_receipts: Some(vec![
                FrameReceipt {
                    status: FRAME_RECEIPT_STATUS_SUCCESS,
                    gas_used: 50000,
                    state_gas_used: 0,
                    logs: vec![],
                },
                FrameReceipt {
                    status: FRAME_RECEIPT_STATUS_SKIPPED,
                    gas_used: 0,
                    state_gas_used: 0,
                    logs: vec![],
                },
            ]),
        };
        let encoded = receipt.encode_to_vec();
        let decoded = Receipt::decode(&encoded).unwrap();
        assert!(!decoded.succeeded);
    }

    #[test]
    fn frame_receipt_storage_roundtrip_preserves_logs_and_status() {
        let log = Log {
            address: Address::from_low_u64_be(1),
            topics: vec![],
            data: Bytes::from(vec![1u8]),
        };
        let receipt = Receipt {
            tx_type: TxType::Frame,
            succeeded: true, // VM rule: no SENDER frame reverted
            cumulative_gas_used: 50_000,
            logs: vec![log.clone()], // aggregated frame logs
            payer: Some(Address::from_low_u64_be(2)),
            frame_receipts: Some(vec![
                FrameReceipt {
                    status: FRAME_RECEIPT_STATUS_FAILURE,
                    gas_used: 1000,
                    state_gas_used: 0,
                    logs: vec![],
                }, // a DEFAULT frame failed
                FrameReceipt {
                    status: FRAME_RECEIPT_STATUS_SUCCESS,
                    gas_used: 2000,
                    state_gas_used: 0,
                    logs: vec![log],
                },
            ]),
        };
        // succeeded=true coexists with a FAILURE frame -> the old derive-rule would
        // have flipped it to false; storage must keep it verbatim.
        let decoded = Receipt::decode_storage(&receipt.encode_storage().unwrap()).unwrap();
        assert_eq!(decoded, receipt);
    }

    /// A frame transaction's receipt as execution gives it: its frames with
    /// `statuses`, the second logging twice, and the logs of its frames, in order.
    fn frame_receipt_with_logs(payer: Address, statuses: [u8; 3]) -> Receipt {
        let log = |n: u64| Log {
            address: Address::from_low_u64_be(n),
            topics: vec![H256::from_low_u64_be(n)],
            data: Bytes::from(vec![n as u8]),
        };
        let frame_receipts = vec![
            FrameReceipt {
                status: statuses[0],
                gas_used: 1000,
                state_gas_used: 0,
                logs: vec![],
            },
            FrameReceipt {
                status: statuses[1],
                gas_used: 2000,
                state_gas_used: 300,
                logs: vec![log(1), log(2)],
            },
            FrameReceipt {
                status: statuses[2],
                gas_used: 0,
                state_gas_used: 0,
                logs: vec![],
            },
        ];
        Receipt {
            tx_type: TxType::Frame,
            succeeded: statuses
                .iter()
                .all(|status| *status == FRAME_RECEIPT_STATUS_SUCCESS),
            cumulative_gas_used: 60_000,
            logs: vec![log(1), log(2)],
            payer: Some(payer),
            frame_receipts: Some(frame_receipts),
        }
    }

    /// Neither wire form of a frame transaction's receipt, the eth/68 item nor the RLP
    /// of the later protocol versions, repeats its logs: decoding gives it those of its
    /// frames, in frame order, so its bloom and its SSZ root are those of the receipt
    /// execution gave. The payer is kept as encoded, the zero address included.
    #[test]
    fn a_decoded_frame_receipt_has_its_frames_logs_and_its_payer() {
        let crypto = ethrex_crypto::NativeCrypto;
        for payer in [Address::from_low_u64_be(0xBEEF), Address::zero()] {
            let receipt = frame_receipt_with_logs(
                payer,
                [
                    FRAME_RECEIPT_STATUS_SUCCESS,
                    FRAME_RECEIPT_STATUS_SUCCESS,
                    FRAME_RECEIPT_STATUS_SKIPPED,
                ],
            );
            let wire = receipt.encode_inner_with_bloom(&crypto);
            let (eth68, rest) = Receipt::decode_inner_with_bloom(&wire).unwrap();
            assert!(rest.is_empty());
            let listed = Receipt::decode(&receipt.encode_to_vec()).unwrap();
            for decoded in [eth68, listed] {
                assert_eq!(decoded, receipt, "payer {payer:#x}");
                assert_eq!(
                    bloom_from_logs(&decoded.logs, &crypto),
                    bloom_from_logs(&receipt.logs, &crypto)
                );
                assert!(decoded.frame_receipt_root().is_ok());
                assert_eq!(decoded.frame_receipt_root(), receipt.frame_receipt_root());
            }
        }
    }

    /// A frame transaction's receipt received from a peer was stored without its logs.
    /// Read back, decoded or scanned for logs, it has its frames' logs, in frame order,
    /// and a stored zero payer is still the payer.
    #[test]
    fn a_frame_receipt_stored_without_its_logs_reads_its_frames_logs() {
        let receipt = frame_receipt_with_logs(Address::zero(), [FRAME_RECEIPT_STATUS_SUCCESS; 3]);
        let stored = Receipt {
            logs: vec![],
            ..receipt.clone()
        }
        .encode_storage()
        .unwrap();
        assert_eq!(Receipt::decode_storage(&stored).unwrap(), receipt);
        for stored in [stored, receipt.encode_storage().unwrap()] {
            let mut scanned = Vec::new();
            let count = Receipt::scan_storage_logs(&stored, |index, address, topics, data| {
                scanned.push((
                    index,
                    Log {
                        address,
                        topics: topics.to_vec(),
                        data: Bytes::copy_from_slice(data),
                    },
                ))
            })
            .unwrap();
            assert_eq!(count, 2);
            assert_eq!(
                scanned,
                receipt
                    .logs
                    .iter()
                    .cloned()
                    .enumerate()
                    .map(|(i, log)| (i as u64, log))
                    .collect::<Vec<_>>()
            );
        }
    }

    /// A frame transaction's receipt without its payer or its per-frame receipts has no
    /// SSZ root, rather than that of a receipt paid by the zero address or of no frames,
    /// and so gives the block's receipts no root.
    #[test]
    fn a_frame_receipt_without_its_payer_or_frames_has_no_root() {
        let receipt = frame_receipt_with_logs(Address::zero(), [FRAME_RECEIPT_STATUS_SUCCESS; 3]);
        assert!(receipt.frame_receipt_root().is_ok());
        let without_payer = Receipt {
            payer: None,
            ..receipt.clone()
        };
        let without_frames = Receipt {
            frame_receipts: None,
            ..receipt.clone()
        };
        for incomplete in [without_payer, without_frames] {
            assert_eq!(
                incomplete.frame_receipt_root(),
                Err(FrameHashError::IncompleteReceipt)
            );
            assert_eq!(
                crate::types::compute_receipts_root(
                    &[receipt.clone(), incomplete],
                    &ethrex_crypto::NativeCrypto
                ),
                Err(FrameHashError::IncompleteReceipt)
            );
        }
    }

    /// A frame transaction's receipt without its payer or its per-frame receipts, which
    /// has no SSZ root, does not get one by being stored or sent: it has no storage
    /// encoding, and what its wire encodings hold is read back as no receipt. A receipt
    /// paid by the zero address or of no frames is complete, and both ways keep it and
    /// its root.
    #[test]
    fn an_incomplete_frame_receipt_gets_no_root_by_a_round_trip() {
        let crypto = ethrex_crypto::NativeCrypto;
        let complete = frame_receipt_with_logs(Address::zero(), [FRAME_RECEIPT_STATUS_SUCCESS; 3]);
        let without_frames = Receipt {
            logs: vec![],
            frame_receipts: Some(vec![]),
            ..complete
        };
        for receipt in [&complete, &without_frames] {
            assert_eq!(receipt.check_complete(), Ok(()));
            let stored = receipt.encode_storage().unwrap();
            let wire = receipt.encode_inner_with_bloom(&crypto);
            for read in [
                Receipt::decode_storage(&stored).unwrap(),
                Receipt::decode(&receipt.encode_to_vec()).unwrap(),
                Receipt::decode_inner_with_bloom(&wire).unwrap().0,
            ] {
                assert_eq!(read, *receipt);
                assert_eq!(read.frame_receipt_root(), receipt.frame_receipt_root());
                assert!(read.frame_receipt_root().is_ok());
            }

            for (payer, frame_receipts) in [
                (None, receipt.frame_receipts.clone()),
                (receipt.payer, None),
                (None, None),
            ] {
                let incomplete = Receipt {
                    payer,
                    frame_receipts,
                    ..receipt.clone()
                };
                let error = Err(FrameHashError::IncompleteReceipt);
                assert_eq!(incomplete.check_complete(), error);
                assert_eq!(
                    incomplete.encode_storage(),
                    Err(FrameHashError::IncompleteReceipt)
                );
                let listed = incomplete.encode_to_vec();
                assert!(Receipt::decode(&listed).is_err(), "{incomplete:?}");
                let wire = incomplete.encode_inner_with_bloom(&crypto);
                assert!(
                    Receipt::decode_inner_with_bloom(&wire).is_err(),
                    "{incomplete:?}"
                );
            }
        }
        // The other types need neither field.
        let legacy = Receipt::new(TxType::Legacy, true, 21_000, vec![]);
        assert_eq!(legacy.check_complete(), Ok(()));
    }

    /// A frame transaction whose frame failed keeps the logs of the frames before it,
    /// and so is not `succeeded`: log queries still count those logs, decoded or scanned
    /// from storage, while a failed transaction of another type has none that count.
    #[test]
    fn a_frame_receipts_surviving_logs_count_when_a_sibling_frame_fails() {
        let receipt = frame_receipt_with_logs(
            Address::from_low_u64_be(0xBEEF),
            [
                FRAME_RECEIPT_STATUS_SUCCESS,
                FRAME_RECEIPT_STATUS_SUCCESS,
                FRAME_RECEIPT_STATUS_FAILURE,
            ],
        );
        assert!(!receipt.succeeded);
        assert!(receipt.logs_count_for_queries());
        let failed = Receipt::new(TxType::EIP1559, false, 21_000, receipt.logs.clone());
        assert!(!failed.logs_count_for_queries());

        let scan = |receipt: &Receipt| {
            let mut scanned = Vec::new();
            let count = Receipt::scan_storage_logs(
                &receipt.encode_storage().unwrap(),
                |index, address, topics, data| {
                    scanned.push((
                        index,
                        Log {
                            address,
                            topics: topics.to_vec(),
                            data: Bytes::copy_from_slice(data),
                        },
                    ))
                },
            )
            .unwrap();
            (count, scanned)
        };
        let expected: Vec<(u64, Log)> = (0..).zip(receipt.logs.iter().cloned()).collect();
        assert_eq!(scan(&receipt), (2, expected));
        assert_eq!(scan(&failed), (0, Vec::new()));
    }

    #[test]
    fn nonframe_receipt_storage_roundtrip_unchanged() {
        let r = Receipt::new(TxType::EIP1559, true, 21000, vec![]);
        assert_eq!(
            Receipt::decode_storage(&r.encode_storage().unwrap()).unwrap(),
            r
        );
        // and that encode_storage matches the legacy encode_inner for non-frame:
        assert_eq!(r.encode_storage().unwrap(), r.encode_inner());
    }

    /// A frame transaction's receipt goes over the wire as the EIP-8141
    /// `ReceiptPayload` behind its type byte, which is not its receipt trie value.
    #[test]
    fn frame_receipt_wire_encoding_is_eip8141_payload() {
        let receipt = Receipt {
            tx_type: TxType::Frame,
            succeeded: true,
            cumulative_gas_used: 100_000,
            logs: Vec::new(),
            payer: Some(Address::from_low_u64_be(0xBEEF)),
            frame_receipts: Some(vec![FrameReceipt {
                status: FRAME_RECEIPT_STATUS_SUCCESS,
                gas_used: 21_000,
                state_gas_used: 0,
                logs: Vec::new(),
            }]),
        };
        let encoded = receipt.encode_inner_with_bloom(&ethrex_crypto::NativeCrypto);
        // EIP-2718 type prefix
        assert_eq!(encoded[0], 0x06);
        // Spec ReceiptPayload: [cumulative_gas_used, payer, [frame_receipt, ...]]
        let mut expected_payload = Vec::new();
        Encoder::new(&mut expected_payload)
            .encode_field(&100_000u64)
            .encode_field(&Address::from_low_u64_be(0xBEEF))
            .encode_field(receipt.frame_receipts.as_ref().unwrap())
            .finish();
        assert_eq!(&encoded[1..], &expected_payload[..]);
    }

    #[test]
    fn decode_inner_with_bloom_roundtrips_nonframe() {
        // Non-frame: encode_inner_with_bloom carries a bloom that
        // decode_inner_with_bloom drops. Compare every field except the dropped
        // bloom — i.e. the decoded receipt must equal the original Receipt.
        let receipt = Receipt {
            tx_type: TxType::EIP1559,
            succeeded: true,
            cumulative_gas_used: 54321,
            logs: vec![Log {
                address: Address::from_low_u64_be(0xabcd),
                topics: vec![h256_from_hex(
                    "e70c0d1060ffbafc84e0e18d028245de3deeb0f41ecbade6562fa657d85ae945",
                )],
                data: Bytes::from_static(b"hello"),
            }],
            payer: None,
            frame_receipts: None,
        };
        let encoded = receipt.encode_inner_with_bloom(&ethrex_crypto::NativeCrypto);
        let (decoded, rest) = Receipt::decode_inner_with_bloom(&encoded).unwrap();
        assert!(rest.is_empty());
        assert_eq!(decoded, receipt);
    }

    #[test]
    fn decode_inner_with_bloom_is_canonical() {
        // The eth/68 receipt path (`ReceiptItem68`). Found by the `p2p_message` fuzz
        // target: a type-0 prefix and fields past the known ones were accepted.
        let crypto = &ethrex_crypto::NativeCrypto;
        let legacy = Receipt::new(TxType::Legacy, true, 21_000, vec![]);
        let encoded = legacy.encode_inner_with_bloom(crypto);
        assert!(Receipt::decode_inner_with_bloom(&encoded).is_ok());

        let mut typed_zero = vec![0x00];
        typed_zero.extend(&encoded);
        assert!(Receipt::decode_inner_with_bloom(&typed_zero).is_err());

        for receipt in [legacy, Receipt::new(TxType::EIP1559, true, 21_000, vec![])] {
            let encoded = receipt.encode_inner_with_bloom(crypto);
            let (prefix, list) = match receipt.tx_type {
                TxType::Legacy => (&[][..], &encoded[..]),
                _ => encoded.split_at(1),
            };
            // Append one extra field (`0x80`) inside the receipt's list.
            let mut fields = ethrex_rlp::decode::decode_rlp_item(list)
                .unwrap()
                .1
                .to_vec();
            fields.push(0x80);
            let mut extended = prefix.to_vec();
            ethrex_rlp::encode::encode_length(fields.len(), &mut extended);
            extended.extend(fields);
            assert!(
                Receipt::decode_inner_with_bloom(&extended).is_err(),
                "{:?} receipt with an extra field must be rejected",
                receipt.tx_type
            );
        }
    }

    #[test]
    fn decode_inner_with_bloom_roundtrips_legacy() {
        let receipt = Receipt {
            tx_type: TxType::Legacy,
            succeeded: false,
            cumulative_gas_used: 100,
            logs: vec![],
            payer: None,
            frame_receipts: None,
        };
        let encoded = receipt.encode_inner_with_bloom(&ethrex_crypto::NativeCrypto);
        let (decoded, rest) = Receipt::decode_inner_with_bloom(&encoded).unwrap();
        assert!(rest.is_empty());
        assert_eq!(decoded, receipt);
    }

    #[test]
    fn decode_inner_with_bloom_roundtrips_frame_preserving_payer_and_frames() {
        // Frame: payer and frame_receipts MUST survive the roundtrip. succeeded
        // is derived from the frame statuses and the logs are the frames' logs.
        let receipt = Receipt {
            tx_type: TxType::Frame,
            succeeded: true,
            cumulative_gas_used: 315000,
            logs: vec![Log {
                address: Address::from_low_u64_be(0xbeef),
                topics: vec![],
                data: Bytes::from_static(b"frame2"),
            }],
            payer: Some(Address::from_low_u64_be(0x1234)),
            frame_receipts: Some(vec![
                FrameReceipt {
                    status: FRAME_RECEIPT_STATUS_SUCCESS,
                    gas_used: 100000,
                    state_gas_used: 0,
                    logs: vec![],
                },
                FrameReceipt {
                    status: FRAME_RECEIPT_STATUS_SUCCESS,
                    gas_used: 200000,
                    state_gas_used: 0,
                    logs: vec![Log {
                        address: Address::from_low_u64_be(0xbeef),
                        topics: vec![],
                        data: Bytes::from_static(b"frame2"),
                    }],
                },
            ]),
        };
        let encoded = receipt.encode_inner_with_bloom(&ethrex_crypto::NativeCrypto);
        let (decoded, rest) = Receipt::decode_inner_with_bloom(&encoded).unwrap();
        assert!(rest.is_empty());
        assert_eq!(decoded.tx_type, TxType::Frame);
        assert_eq!(decoded.cumulative_gas_used, 315000);
        assert_eq!(decoded.payer, Some(Address::from_low_u64_be(0x1234)));
        assert_eq!(decoded.frame_receipts, receipt.frame_receipts);
        assert!(decoded.succeeded); // derived: all frame receipts succeeded
        assert_eq!(decoded.logs, receipt.logs);
        // Full equality: the whole receipt round-trips.
        assert_eq!(decoded, receipt);
    }

    /// Every frame receipt names its payer, the zero address too: each decoding keeps an
    /// encoded zero payer as the zero address, not as no payer.
    #[test]
    fn a_frame_receipt_keeps_a_zero_payer_through_every_decoding() {
        let receipt = Receipt {
            tx_type: TxType::Frame,
            succeeded: true,
            cumulative_gas_used: 21000,
            logs: vec![],
            payer: Some(Address::zero()),
            frame_receipts: Some(vec![FrameReceipt {
                status: FRAME_RECEIPT_STATUS_SUCCESS,
                gas_used: 21000,
                state_gas_used: 0,
                logs: vec![],
            }]),
        };
        let encoded = receipt.encode_inner_with_bloom(&ethrex_crypto::NativeCrypto);
        let (decoded, _) = Receipt::decode_inner_with_bloom(&encoded).unwrap();
        assert_eq!(decoded.payer, Some(Address::zero()));
        assert_eq!(decoded, receipt);
        assert_eq!(Receipt::decode(&receipt.encode_to_vec()).unwrap(), receipt);
        assert_eq!(
            Receipt::decode_storage(&receipt.encode_storage().unwrap()).unwrap(),
            receipt
        );
    }

    /// Two frame receipts as execution builds them, with logs in more than one frame, a
    /// frame without any, and a failed frame, between two receipts of other types.
    fn a_block_with_frame_receipts() -> Vec<Receipt> {
        let log = |seed: u64| log_with(seed % 3, seed as usize, seed);
        let frame = |status, logs: Vec<Log>| FrameReceipt {
            status,
            gas_used: 21_000,
            state_gas_used: 0,
            logs,
        };
        let frame_receipt = |cumulative_gas_used, payer, frames: Vec<FrameReceipt>| Receipt {
            tx_type: TxType::Frame,
            succeeded: frames
                .iter()
                .all(|frame| frame.status == FRAME_RECEIPT_STATUS_SUCCESS),
            cumulative_gas_used,
            logs: frames.iter().flat_map(|frame| frame.logs.clone()).collect(),
            payer: Some(Address::from_low_u64_be(payer)),
            frame_receipts: Some(frames),
        };
        vec![
            Receipt::new(TxType::EIP1559, true, 21_000, vec![log(1)]),
            frame_receipt(
                84_000,
                0xA,
                vec![
                    frame(FRAME_RECEIPT_STATUS_SUCCESS, vec![log(2), log(3)]),
                    frame(FRAME_RECEIPT_STATUS_SUCCESS, vec![]),
                    frame(FRAME_RECEIPT_STATUS_SUCCESS, vec![log(4)]),
                ],
            ),
            frame_receipt(
                147_000,
                0xB,
                vec![
                    frame(FRAME_RECEIPT_STATUS_SUCCESS, vec![log(5)]),
                    frame(FRAME_RECEIPT_STATUS_FAILURE, vec![]),
                    frame(FRAME_RECEIPT_STATUS_SUCCESS, vec![log(6), log(7)]),
                ],
            ),
            Receipt::new(TxType::Legacy, true, 168_000, vec![log(8)]),
        ]
    }

    /// A frame receipt's consensus encoding carries its logs only per frame, so each wire
    /// decoding rebuilds its logs from its frames', in frame order: the decoded receipts
    /// are the ones execution built, and give the block's receipts root and logs bloom and
    /// each receipt's own bloom.
    #[test]
    fn frame_receipts_decoded_from_the_wire_hold_their_frames_logs() {
        let receipts = a_block_with_frame_receipts();
        let (root, bloom) = crate::types::compute_receipts_root_and_logs_bloom(
            &receipts,
            &ethrex_crypto::NativeCrypto,
        )
        .unwrap();
        let eth68: Vec<Receipt> = receipts
            .iter()
            .map(|receipt| {
                let encoded = receipt.encode_inner_with_bloom(&ethrex_crypto::NativeCrypto);
                let (decoded, rest) = Receipt::decode_inner_with_bloom(&encoded).unwrap();
                assert!(rest.is_empty());
                decoded
            })
            .collect();
        let listed: Vec<Receipt> = receipts
            .iter()
            .map(|receipt| Receipt::decode(&receipt.encode_to_vec()).unwrap())
            .collect();
        for decoded in [eth68, listed] {
            assert_eq!(decoded, receipts);
            let seeds: Vec<u64> = decoded
                .iter()
                .flat_map(|receipt| &receipt.logs)
                .map(|log| log.address.to_low_u64_be())
                .collect();
            assert_eq!(seeds, (1..=8).collect::<Vec<_>>(), "logs in block order");
            assert_eq!(
                crate::types::compute_receipts_root_and_logs_bloom(
                    &decoded,
                    &ethrex_crypto::NativeCrypto
                ),
                Ok((root, bloom))
            );
            for (decoded, receipt) in decoded.iter().zip(&receipts) {
                assert_eq!(
                    bloom_from_logs(&decoded.logs, &ethrex_crypto::NativeCrypto),
                    bloom_from_logs(&receipt.logs, &ethrex_crypto::NativeCrypto)
                );
            }
        }
        // The block's bloom holds every frame's logs.
        for log in receipts.iter().flat_map(|receipt| &receipt.logs) {
            assert!(bloom.contains_input(BloomInput::Raw(log.address.as_bytes())));
        }
    }

    /// A frame transaction one of whose frames failed keeps the logs of its other frames:
    /// scanning its stored receipt reports them, in frame order, as for a successful one.
    #[test]
    fn a_frame_receipt_with_a_failed_frame_scans_its_surviving_logs() {
        let receipt = a_block_with_frame_receipts()
            .into_iter()
            .find(|receipt| receipt.tx_type == TxType::Frame && !receipt.succeeded)
            .unwrap();
        let rlp = receipt.encode_storage().unwrap();
        let (count, logs) = scan_logs(&rlp).unwrap();
        assert_eq!(count, 3);
        let seeds: Vec<(u64, u64)> = logs
            .iter()
            .map(|(index, log)| (*index, log.address.to_low_u64_be()))
            .collect();
        assert_eq!(seeds, [(0, 5), (1, 6), (2, 7)]);
        assert_eq!(Receipt::decode_storage(&rlp).unwrap().logs, receipt.logs);
    }

    /// A frame receipt stored as decoded from a peer before its logs were rebuilt holds
    /// none at the top level: reading it back, decoded or scanned in place, gives its
    /// frames' logs, in frame order, with their indices.
    #[test]
    fn a_frame_receipt_stored_without_its_logs_reads_back_its_frames_logs() {
        for receipt in a_block_with_frame_receipts()
            .into_iter()
            .filter(|receipt| receipt.tx_type == TxType::Frame)
        {
            let stored = Receipt {
                logs: Vec::new(),
                ..receipt.clone()
            };
            let rlp = stored.encode_storage().unwrap();
            let decoded = Receipt::decode_storage(&rlp).unwrap();
            assert_eq!(decoded, receipt);
            assert_eq!(scan_logs(&rlp).unwrap(), logs_to_scan(&receipt));
            assert!(logs_to_scan(&receipt).0 > 0);
        }
    }

    /// What scanning a stored receipt reports: the count it returns, and each log with its
    /// index.
    type ScannedLogs = (u64, Vec<(u64, Log)>);

    fn scan_logs(rlp: &[u8]) -> Result<ScannedLogs, RLPDecodeError> {
        let mut logs = Vec::new();
        let count = Receipt::scan_storage_logs(rlp, |index, address, topics, data| {
            let log = Log {
                address,
                topics: topics.to_vec(),
                data: Bytes::copy_from_slice(data),
            };
            logs.push((index, log));
        })?;
        Ok((count, logs))
    }

    /// What scanning `receipt` stored must report: no log of a failed one but a frame
    /// transaction's, and every log of any other, in order.
    fn logs_to_scan(receipt: &Receipt) -> ScannedLogs {
        if !receipt.logs_count_for_queries() {
            return (0, Vec::new());
        }
        let logs: Vec<(u64, Log)> = (0..).zip(receipt.logs.iter().cloned()).collect();
        (logs.len() as u64, logs)
    }

    fn log_with(topics: u64, data_len: usize, seed: u64) -> Log {
        Log {
            address: Address::from_low_u64_be(seed),
            topics: (0..topics)
                .map(|topic| H256::from_low_u64_be(seed * 10 + topic))
                .collect(),
            data: Bytes::from(vec![seed as u8; data_len]),
        }
    }

    fn storage_receipt(tx_type: TxType, succeeded: bool, logs: Vec<Log>) -> Receipt {
        let mut receipt = Receipt::new(tx_type, succeeded, 21_000, logs.clone());
        if tx_type == TxType::Frame {
            receipt.payer = Some(Address::from_low_u64_be(7));
            receipt.frame_receipts = Some(vec![FrameReceipt {
                status: FRAME_RECEIPT_STATUS_SUCCESS,
                gas_used: 21_000,
                state_gas_used: 0,
                logs,
            }]);
        }
        receipt
    }

    /// Scanning a stored receipt SHALL report the logs decoding it gives, in order and with
    /// their indices, for every transaction type, no log, one, or many, with 0 to 5 topics,
    /// with and without data, and none for a failed receipt but a frame transaction's,
    /// whose count is 0.
    #[test]
    fn scanned_storage_logs_match_the_decoded_receipt() {
        let log_sets: Vec<Vec<Log>> = vec![
            vec![],
            vec![log_with(0, 0, 1)],
            (0..=5)
                .map(|topics| log_with(topics, 0, topics + 2))
                .collect(),
            (0..=5)
                .map(|topics| log_with(topics, 3 * topics as usize + 1, topics + 20))
                .collect(),
            vec![
                log_with(3, 100, 40),
                log_with(4, 0, 41),
                log_with(5, 56, 42),
                log_with(2, 1, 43),
            ],
            (0..40)
                .map(|n| log_with(n % 6, (n * 7 % 90) as usize, n + 50))
                .collect(),
        ];
        for tx_type in [
            TxType::Legacy,
            TxType::EIP2930,
            TxType::EIP1559,
            TxType::EIP4844,
            TxType::EIP7702,
            TxType::Frame,
            TxType::FeeToken,
            TxType::Privileged,
        ] {
            for succeeded in [true, false] {
                for logs in &log_sets {
                    let receipt = storage_receipt(tx_type, succeeded, logs.clone());
                    let rlp = receipt.encode_storage().unwrap();
                    let decoded = Receipt::decode_storage(&rlp).unwrap();
                    let scanned = scan_logs(&rlp).unwrap();
                    let what = format!("{tx_type:?} {succeeded} {} logs", logs.len());
                    assert_eq!(scanned, logs_to_scan(&decoded), "{what}");
                    assert_eq!(scanned, logs_to_scan(&receipt), "{what}");
                }
            }
        }
    }

    /// Scanning a stored successful receipt SHALL fail where decoding it fails, and
    /// otherwise report the logs decoding gives: for every truncation of it, a byte appended
    /// to it, and each of its bytes replaced by values that break or reshape RLP items.
    #[test]
    fn scanning_corrupt_storage_receipts_fails_as_decoding_them() {
        let agree = |rlp: &[u8], what: &str| match (Receipt::decode_storage(rlp), scan_logs(rlp)) {
            (Ok(decoded), Ok(scanned)) => assert_eq!(scanned, logs_to_scan(&decoded), "{what}"),
            (Err(_), Err(_)) => {}
            (decoded, scanned) => panic!("{what}: decoded {decoded:?}, scanned {scanned:?}"),
        };
        let logs = vec![log_with(2, 3, 1), log_with(5, 60, 2), log_with(0, 0, 3)];
        for tx_type in [TxType::Legacy, TxType::EIP1559, TxType::Frame] {
            let rlp = storage_receipt(tx_type, true, logs.clone())
                .encode_storage()
                .unwrap();
            for len in 0..rlp.len() {
                assert!(
                    scan_logs(&rlp[..len]).is_err(),
                    "{tx_type:?} cut to {len} bytes"
                );
                agree(&rlp[..len], &format!("{tx_type:?} cut to {len} bytes"));
            }
            let mut extended = rlp.clone();
            extended.push(0x01);
            agree(&extended, &format!("{tx_type:?} with a byte appended"));
            // A frame receipt's per-frame receipts are only checked to be a list, so a byte
            // replaced in them is not caught.
            if tx_type == TxType::Frame {
                continue;
            }
            for position in 0..rlp.len() {
                let original = rlp[position];
                for value in [
                    0x00,
                    0x01,
                    0x05,
                    0x7f,
                    0x80,
                    0x81,
                    0x94,
                    0xa0,
                    0xb7,
                    0xb8,
                    0xc0,
                    0xf7,
                    0xf8,
                    0xff,
                    original ^ 1,
                ] {
                    let mut corrupt = rlp.clone();
                    corrupt[position] = value;
                    agree(
                        &corrupt,
                        &format!("{tx_type:?} byte {position} {original:#x} -> {value:#x}"),
                    );
                }
            }
        }
    }

    /// A stored successful receipt SHALL NOT scan when its fields or its logs have the
    /// wrong shape, as it does not decode.
    #[test]
    fn scanning_malformed_storage_receipts_fails() {
        let list_of = |items: &[&[u8]]| {
            let mut list = Vec::new();
            items
                .iter()
                .fold(Encoder::new(&mut list), |list, item| list.encode_raw(item))
                .finish();
            list
        };
        let address = Address::from_low_u64_be(1).encode_to_vec();
        let topic = H256::from_low_u64_be(2).encode_to_vec();
        let topics = list_of(&[&topic]);
        let data = Bytes::from_static(b"data").encode_to_vec();
        let stored = |tx_type: u8, logs: &[u8], extra_field: bool| {
            let mut fields = vec![
                tx_type.encode_to_vec(),
                true.encode_to_vec(),
                21_000u64.encode_to_vec(),
                logs.to_vec(),
            ];
            if extra_field {
                fields.push(0u8.encode_to_vec());
            }
            let fields: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
            list_of(&fields)
        };
        let one_log = |log_fields: &[&[u8]]| stored(2, &list_of(&[&list_of(log_fields)]), false);
        let well_formed_logs = list_of(&[&list_of(&[&address, &topics, &data])]);
        assert_eq!(
            scan_logs(&stored(2, &well_formed_logs, false)).unwrap().0,
            1
        );

        let short_address = Bytes::from(vec![1u8; 19]).encode_to_vec();
        let short_topic = list_of(&[&Bytes::from(vec![2u8; 31]).encode_to_vec()]);
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("unknown tx type", stored(5, &well_formed_logs, false)),
            ("field after logs", stored(2, &well_formed_logs, true)),
            ("frame without payer", stored(6, &well_formed_logs, false)),
            ("logs not a list", stored(2, &data, false)),
            ("log not a list", stored(2, &list_of(&[&data]), false)),
            (
                "19-byte address",
                one_log(&[&short_address, &topics, &data]),
            ),
            ("31-byte topic", one_log(&[&address, &short_topic, &data])),
            ("topics not a list", one_log(&[&address, &topic, &data])),
            ("data a list", one_log(&[&address, &topics, &topics])),
            (
                "field after data",
                one_log(&[&address, &topics, &data, &data]),
            ),
            ("log without data", one_log(&[&address, &topics])),
        ];
        for (what, rlp) in cases {
            assert!(Receipt::decode_storage(&rlp).is_err(), "{what} decoded");
            assert!(scan_logs(&rlp).is_err(), "{what} scanned");
        }
    }

    /// A failed receipt's logs SHALL NOT be read: scanning it reports none, even where they
    /// are malformed and decoding the receipt fails.
    #[test]
    fn scanning_a_failed_storage_receipt_reads_no_logs() {
        let stored = |succeeded: bool| {
            let mut rlp = Vec::new();
            Encoder::new(&mut rlp)
                .encode_field(&(TxType::EIP1559 as u8))
                .encode_field(&succeeded)
                .encode_field(&21_000u64)
                .encode_field(&Bytes::from_static(b"not a list of logs"))
                .finish();
            rlp
        };
        assert!(Receipt::decode_storage(&stored(false)).is_err());
        assert_eq!(scan_logs(&stored(false)).unwrap(), (0, Vec::new()));
        assert!(scan_logs(&stored(true)).is_err());
    }

    /// Found by the `rlp_roundtrip` fuzz target: a typed `ReceiptWithBloom` skipped its
    /// envelope's length bytes without checking them, so any declared length was accepted,
    /// and it returned the bytes left inside the envelope instead of after it, so a list
    /// of typed receipts silently lost every receipt after the first.
    #[test]
    fn typed_receipt_with_bloom_checks_its_envelope_length() {
        let receipt = ReceiptWithBloom::new(TxType::EIP1559, true, 21_000, vec![]);
        let encoded = receipt.encode_to_vec();
        assert_eq!(encoded[0], 0xb9, "a typed receipt is a long byte string");
        assert_eq!(ReceiptWithBloom::decode(&encoded), Ok(receipt.clone()));

        let mut wrong_length = encoded;
        wrong_length[1] ^= 0x10;
        assert!(ReceiptWithBloom::decode(&wrong_length).is_err());

        let two = vec![receipt.clone(), receipt];
        assert_eq!(
            Vec::<ReceiptWithBloom>::decode(&two.encode_to_vec()),
            Ok(two)
        );

        // Found by the same target: a legacy receipt wrapped in an envelope with type 0 is
        // a second encoding of it, and was accepted.
        let legacy = ReceiptWithBloom::new(TxType::Legacy, false, 42_000, vec![]);
        let mut wrapped = vec![0x00];
        wrapped.extend(legacy.encode_to_vec());
        assert!(ReceiptWithBloom::decode(&Bytes::from(wrapped).encode_to_vec()).is_err());
        assert_eq!(
            ReceiptWithBloom::decode(&legacy.encode_to_vec()),
            Ok(legacy)
        );
    }

    #[test]
    fn bloom_from_logs_dedup_matches_naive_reference() {
        let crypto = ethrex_crypto::NativeCrypto;
        let naive_bloom = |logs: &[Log]| -> Bloom {
            let mut bloom = Bloom::zero();
            for log in logs {
                let h = crypto.keccak256(log.address.as_bytes());
                bloom.accrue(BloomInput::Hash(&h));
                for topic in &log.topics {
                    let h = crypto.keccak256(topic.as_bytes());
                    bloom.accrue(BloomInput::Hash(&h));
                }
            }
            bloom
        };

        // 0 and 1 log fast paths
        assert_eq!(bloom_from_logs(&[], &crypto), Bloom::zero());
        let single = vec![Log {
            address: Address::from_low_u64_be(0x1234),
            topics: vec![H256::from_low_u64_be(0xabcd), H256::from_low_u64_be(0xef01)],
            data: Bytes::from_static(b"x"),
        }];
        assert_eq!(bloom_from_logs(&single, &crypto), naive_bloom(&single));

        // 500 repeated-emitter logs: repeated emitter & topic0 + distinct recipients/values
        let emitter = Address::from_low_u64_be(0x1111_2222_3333_4444);
        let event_sig = H256::from_low_u64_be(0x5555_6666_7777_8888);
        let batch_logs: Vec<Log> = (0..500u64)
            .map(|i| Log {
                address: emitter,
                topics: vec![
                    event_sig,
                    H256::from_low_u64_be(0x1000 + (i % 4)),
                    H256::from_low_u64_be(0x2000 + i),
                ],
                data: Bytes::from(vec![0u8; 32]),
            })
            .collect();
        assert_eq!(
            bloom_from_logs(&batch_logs, &crypto),
            naive_bloom(&batch_logs)
        );

        // Direct-mapped cache collision stress: 32 distinct addresses (4x 8-slot cache) and
        // 64 distinct topics (4x 16-slot cache) all aliasing into the same hash buckets.
        let mut collision_logs = Vec::with_capacity(32);
        for i in 0..32u64 {
            let mut addr_bytes = [0u8; 20];
            addr_bytes[19] = (i as u8) << 3; // same low 3 bits -> same addr_slot 0!
            addr_bytes[0] = 0;
            addr_bytes[1] = i as u8;
            let mut t0 = [0u8; 32];
            t0[31] = (i as u8) << 4; // same low 4 bits -> same topic_slot 0!
            t0[1] = i as u8;
            let mut t1 = [0u8; 32];
            t1[31] = ((i as u8) << 4) | 0x05;
            t1[2] = i as u8;
            collision_logs.push(Log {
                address: Address::from(addr_bytes),
                topics: vec![H256::from(t0), H256::from(t1)],
                data: Bytes::new(),
            });
        }
        assert_eq!(
            bloom_from_logs(&collision_logs, &crypto),
            naive_bloom(&collision_logs)
        );
    }

    #[test]
    fn receipt_single_pass_encode_into_and_storage_parity() {
        let crypto = ethrex_crypto::NativeCrypto;

        // Independent legacy reference encoders using `Encoder::new` directly (including manual
        // per-field `FrameReceipt` encoding so `FrameReceipt::encode` / `length()` are never
        // shared with the reference).
        let ref_encode_frame_receipts = |frames: &[FrameReceipt]| -> Vec<u8> {
            let mut body = Vec::new();
            for frame in frames {
                Encoder::new(&mut body)
                    .encode_field(&frame.status)
                    .encode_field(&(frame.gas_used, frame.state_gas_used))
                    .encode_field(&frame.logs)
                    .finish();
            }
            let mut list = Vec::new();
            ethrex_rlp::encode::encode_length(body.len(), &mut list);
            list.extend_from_slice(&body);
            list
        };
        let ref_encode_with_bloom = |receipt: &Receipt, bloom: Bloom| -> Vec<u8> {
            let mut buf = Vec::new();
            if receipt.tx_type == TxType::Frame {
                buf.push(receipt.tx_type as u8);
                let empty = Vec::new();
                let frames = receipt.frame_receipts.as_ref().unwrap_or(&empty);
                let payer = receipt.payer.unwrap_or_default();
                let mut payload = Vec::new();
                receipt.cumulative_gas_used.encode(&mut payload);
                payer.encode(&mut payload);
                payload.extend_from_slice(&ref_encode_frame_receipts(frames));
                ethrex_rlp::encode::encode_length(payload.len(), &mut buf);
                buf.extend_from_slice(&payload);
            } else {
                if receipt.tx_type != TxType::Legacy {
                    buf.push(receipt.tx_type as u8);
                }
                Encoder::new(&mut buf)
                    .encode_field(&receipt.succeeded)
                    .encode_field(&receipt.cumulative_gas_used)
                    .encode_field(&bloom)
                    .encode_field(&receipt.logs)
                    .finish();
            }
            buf
        };
        let ref_encode_inner = |receipt: &Receipt| -> Vec<u8> {
            let mut buf = Vec::new();
            let tx_type: u8 = receipt.tx_type as u8;
            if receipt.tx_type == TxType::Frame {
                let empty = Vec::new();
                let frames = receipt.frame_receipts.as_ref().unwrap_or(&empty);
                let payer = receipt.payer.unwrap_or_default();
                let mut payload = Vec::new();
                tx_type.encode(&mut payload);
                receipt.cumulative_gas_used.encode(&mut payload);
                payer.encode(&mut payload);
                payload.extend_from_slice(&ref_encode_frame_receipts(frames));
                ethrex_rlp::encode::encode_length(payload.len(), &mut buf);
                buf.extend_from_slice(&payload);
            } else {
                Encoder::new(&mut buf)
                    .encode_field(&tx_type)
                    .encode_field(&receipt.succeeded)
                    .encode_field(&receipt.cumulative_gas_used)
                    .encode_field(&receipt.logs)
                    .finish();
            }
            buf
        };
        let ref_encode_storage = |receipt: &Receipt| -> Vec<u8> {
            if receipt.tx_type == TxType::Frame {
                let mut buf = Vec::new();
                let tx_type: u8 = receipt.tx_type as u8;
                let empty = Vec::new();
                let frames = receipt.frame_receipts.as_ref().unwrap_or(&empty);
                let payer = receipt.payer.unwrap_or_default();
                let mut payload = Vec::new();
                tx_type.encode(&mut payload);
                receipt.succeeded.encode(&mut payload);
                receipt.cumulative_gas_used.encode(&mut payload);
                receipt.logs.encode(&mut payload);
                payer.encode(&mut payload);
                payload.extend_from_slice(&ref_encode_frame_receipts(frames));
                ethrex_rlp::encode::encode_length(payload.len(), &mut buf);
                buf.extend_from_slice(&payload);
                buf
            } else {
                ref_encode_inner(receipt)
            }
        };

        let make_logs = |count: usize, data_len: usize| -> Vec<Log> {
            (0..count as u64)
                .map(|i| Log {
                    address: Address::from_low_u64_be(0x100 + i),
                    topics: vec![
                        H256::from_low_u64_be(0xaaaa),
                        H256::from_low_u64_be(0x200 + i),
                    ],
                    data: Bytes::from(vec![(i & 0xff) as u8; data_len]),
                })
                .collect()
        };

        // Cover every TxType variant plus RLP payload length boundaries (short <=55B,
        // medium 56..255B, long >255B) and Frame receipts with empty/populated frames.
        let logs_med = make_logs(1, 16);
        let logs_large = make_logs(32, 64);
        let receipts = vec![
            Receipt::new(TxType::Legacy, true, 21_000, Vec::new()),
            Receipt::new(TxType::EIP2930, true, 42_000, logs_med.clone()),
            Receipt::new(TxType::EIP1559, true, 1_500_000, logs_large.clone()),
            Receipt::new(TxType::EIP4844, false, 1_750_000, logs_med.clone()),
            Receipt::new(TxType::EIP7702, false, 2_000_000, Vec::new()),
            Receipt::new(TxType::FeeToken, true, 2_100_000, logs_med.clone()),
            Receipt::new(TxType::Privileged, true, 2_200_000, logs_med.clone()),
            Receipt {
                tx_type: TxType::Frame,
                succeeded: true,
                cumulative_gas_used: 2_500_000,
                logs: Vec::new(),
                payer: Some(Address::zero()),
                frame_receipts: Some(Vec::new()),
            },
            Receipt {
                tx_type: TxType::Frame,
                succeeded: true,
                cumulative_gas_used: 3_000_000,
                logs: logs_large.clone(),
                payer: Some(Address::from_low_u64_be(0xface)),
                frame_receipts: Some(vec![
                    FrameReceipt {
                        status: FRAME_RECEIPT_STATUS_SUCCESS,
                        gas_used: 500_000,
                        state_gas_used: 0,
                        logs: logs_med,
                    },
                    FrameReceipt {
                        status: FRAME_RECEIPT_STATUS_SUCCESS,
                        gas_used: 1_000_000,
                        state_gas_used: 131_488,
                        logs: logs_large[..4].to_vec(),
                    },
                ]),
            },
        ];

        let mut reused_buf = Vec::new();
        let prefix = [0xdeu8, 0xad, 0xbe, 0xef];
        for receipt in &receipts {
            let bloom = bloom_from_logs(&receipt.logs, &crypto);
            let expected_bloom = ref_encode_with_bloom(receipt, bloom);
            let expected_inner = ref_encode_inner(receipt);
            let expected_storage = ref_encode_storage(receipt);

            reused_buf.clear();
            receipt.encode_inner_with_precomputed_bloom_into(bloom, &mut reused_buf);
            assert_eq!(reused_buf, expected_bloom);
            assert_eq!(
                receipt.encode_inner_with_precomputed_bloom(bloom),
                expected_bloom
            );
            assert_eq!(receipt.encode_inner_with_bloom(&crypto), expected_bloom);

            // Verify appending to a non-empty buffer preserves existing prefix bytes.
            let mut prefixed = prefix.to_vec();
            receipt.encode_inner_with_precomputed_bloom_into(bloom, &mut prefixed);
            assert_eq!(&prefixed[..prefix.len()], &prefix);
            assert_eq!(&prefixed[prefix.len()..], expected_bloom.as_slice());

            assert_eq!(receipt.encode_inner(), expected_inner);
            let decoded_inner =
                Receipt::decode(&receipt.encode_inner()).expect("decode encode_inner");
            if receipt.tx_type == TxType::Frame {
                assert_eq!(decoded_inner.payer, receipt.payer);
                assert_eq!(decoded_inner.frame_receipts, receipt.frame_receipts);
                let frames = receipt.frame_receipts.as_deref().unwrap_or_default();
                assert_eq!(decoded_inner.logs, frame_logs(frames));
                assert_eq!(
                    decoded_inner.cumulative_gas_used,
                    receipt.cumulative_gas_used
                );
            } else {
                assert_eq!(decoded_inner, *receipt);
            }

            let stored = receipt.encode_storage().unwrap();
            assert_eq!(stored, expected_storage);
            let decoded_storage = Receipt::decode_storage(&stored).expect("decode_storage");
            assert_eq!(decoded_storage, *receipt);

            // Verify FrameReceipt::length() matches exact encoded byte length.
            if let Some(frames) = &receipt.frame_receipts {
                for frame in frames {
                    let mut frame_buf = Vec::new();
                    frame.encode(&mut frame_buf);
                    assert_eq!(frame.length(), frame_buf.len());
                    assert_eq!(FrameReceipt::decode(&frame_buf).unwrap(), *frame);
                }
            }
        }
    }
}
