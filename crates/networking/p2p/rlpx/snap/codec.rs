//! Snap protocol message encoding/decoding
//!
//! This module implements RLPxMessage for snap protocol messages,
//! as well as RLP encoding/decoding for helper types.

use super::messages::{
    AccountRange, AccountRangeUnit, ByteCodes, GetAccountRange, GetByteCodes, GetStorageRanges,
    GetTrieNodes, Snap2BlockAccessLists, Snap2GetBlockAccessLists, StorageRanges, StorageSlot,
    TrieNodes,
};
use crate::rlpx::{
    eth::block_access_lists::decode_optional_bals,
    message::RLPxMessage,
    utils::{decode_leading_hashes, snappy_compress, snappy_decompress, snappy_decompress_bounded},
};
use crate::snap::{
    MAX_SERVE_LOOKUPS,
    constants::{BAL_MAX_REQUEST_HASHES, BYTECODE_CHUNK_SIZE, NODE_BATCH_SIZE, STORAGE_BATCH_SIZE},
};

/// Upper bounds on decompressed `AccountRange` (1.5 MiB, 1.5× the 1 MiB request cap) and
/// `StorageRanges` (1.5 MiB decompressed / 1.78 MiB compressed, aligned with the 1 MiB outgoing
/// fast-peer request cap and Geth's 10% finish-account slack: `ceil(1,153,433 / 33) = 34,953`
/// slots `< 36,864`). Combined with zero-reallocation pre-counting below (single
/// `reserve_exact(exact_count)` per container), this bounds per-message decoding & retained
/// allocations (separate from the per-connection RLPx socket read buffer):
/// - `AccountRange`: `1.5 MiB` decompressed, `4.25 MiB` (`32,768 × 136 B`), and `1.125 MiB` proof
///   = `6.875 MiB <= 8.0 MiB` nominal decode peak (`<= 5.375 MiB` retained after decode).
/// - `StorageRanges`: `2.00 MiB` frame copy (`<= 1,867,776 B` compressed), `1.50 MiB` decompressed
///   (`1,572,864 B`), `2.868 MiB` (`36,864 × 64 B` with worst-case 25% jemalloc size-class
///   rounding across `<= 1,024` lists and outer `Vec`), and `0.38 MiB` (`256 KiB` proof and
///   `<= 2,048` `Bytes` headers with 25% rounding) = `6.748 MiB` size-class decode estimate
///   (plus per-large-allocation allocator page padding; budgeted at `7.50 MiB` per primary or
///   on-demand hedge -> 200 primary workers + 24 simultaneous hedges in 1,680 MiB).
const MAX_ACCOUNT_RANGE_DECOMPRESSED_LEN: usize = 1_572_864;
const MAX_STORAGE_RANGES_DECOMPRESSED_LEN: usize = 1_572_864;
/// Maximum compressed Snappy payload accepted for `StorageRanges`: comfortably above Snappy's
/// worst-case `max_compress_len(1.5 MiB) = 1,835,040 B` while staying inside the `2.00 MiB`
/// jemalloc size class (`2,097,152 B`) even including the RLPx frame header/MAC.
const MAX_STORAGE_RANGES_COMPRESSED_LEN: usize = 1_867_776;

/// Streaming codec bounds enforced during zero-allocation pre-scan BEFORE allocating any output
/// `Vec` container (P1-1 + P1-2).
pub(crate) const CODEC_MAX_ACCOUNTS_PER_RESP: usize = 32_768;
pub(crate) const CODEC_MAX_STORAGE_SLOTS_PER_RESP: usize = 36_864;
pub(crate) const CODEC_MAX_STORAGE_LISTS_PER_RESP: usize = 1_024;
pub(crate) const CODEC_MAX_PROOF_ELEMENTS: usize = 4_096;
pub(crate) const CODEC_MAX_STORAGE_PROOF_ELEMENTS: usize = 2_048;
pub(crate) const CODEC_MAX_PROOF_BYTES: usize = 1024 * 1024;
pub(crate) const CODEC_MAX_STORAGE_PROOF_BYTES: usize = 256 * 1024;
/// Most bytecodes accepted in a `ByteCodes`: as many as the longest request sent names.
pub(crate) const CODEC_MAX_BYTECODES_PER_RESP: usize = BYTECODE_CHUNK_SIZE;
/// Most nodes accepted in a `TrieNodes`: more than any request sent names.
pub(crate) const CODEC_MAX_TRIE_NODES_PER_RESP: usize = MAX_SERVE_LOOKUPS;
const _: () = assert!(
    CODEC_MAX_TRIE_NODES_PER_RESP >= NODE_BATCH_SIZE
        && CODEC_MAX_TRIE_NODES_PER_RESP >= STORAGE_BATCH_SIZE
);
/// Most pathsets, and most paths in all of them together, accepted in a `GetTrieNodes`. A node
/// takes two paths when it is the only one asked for of its storage trie, the first naming the
/// account, so a request for as many nodes as are looked up takes twice that. The rest leaves room
/// for peers that ask for more than they are served; a request past it is refused, and with it the
/// peer, where [`decode_leading_hashes`] can just drop what goes unanswered.
pub(crate) const CODEC_MAX_TRIE_NODE_PATHS: usize = 8 * MAX_SERVE_LOOKUPS;

/// Zero-allocation pre-scan counting RLP list elements up to `max_items`.
pub(crate) fn count_bounded_rlp_items(
    list_rlp: &[u8],
    field_name: &str,
    max_items: usize,
) -> Result<usize, RLPDecodeError> {
    let mut sub = Decoder::new(list_rlp)?;
    let mut count = 0usize;
    while !sub.is_done() {
        if count >= max_items {
            return Err(RLPDecodeError::Custom(format!(
                "field '{field_name}' exceeded maximum {max_items} elements"
            )));
        }
        let (_, next_sub) = sub.get_encoded_item_ref()?;
        count = count.saturating_add(1);
        sub = next_sub;
    }
    sub.finish()?;
    Ok(count)
}

/// Decodes the next field as a list of at most `max_items` items. They are counted before any is
/// decoded, so a longer list is refused without allocating for its items.
pub(crate) fn decode_bounded_list<'a, T: RLPDecode>(
    decoder: Decoder<'a>,
    field_name: &str,
    max_items: usize,
) -> Result<(Vec<T>, Decoder<'a>), RLPDecodeError> {
    let (list_rlp, rest_decoder) = decoder.get_encoded_item_ref()?;
    let exact_count = count_bounded_rlp_items(list_rlp, field_name, max_items)?;
    let mut out = Vec::new();
    out.reserve_exact(exact_count);
    let mut sub = Decoder::new(list_rlp)?;
    while !sub.is_done() {
        let (item, next_sub) = sub.decode_field::<T>(field_name)?;
        out.push(item);
        sub = next_sub;
    }
    sub.finish()?;
    Ok((out, rest_decoder))
}

/// Decodes the next field as a list of at most `max_lists` lists with at most `max_items` items
/// in all of them together. Both are counted before any item is decoded, as
/// [`decode_bounded_list`] does.
pub(crate) fn decode_bounded_lists<'a, T: RLPDecode>(
    decoder: Decoder<'a>,
    field_name: &str,
    max_lists: usize,
    max_items: usize,
) -> Result<(Vec<Vec<T>>, Decoder<'a>), RLPDecodeError> {
    let (list_rlp, rest_decoder) = decoder.get_encoded_item_ref()?;
    let count = count_bounded_rlp_items(list_rlp, field_name, max_lists)?;
    let mut scan = Decoder::new(list_rlp)?;
    let mut total = 0usize;
    while !scan.is_done() {
        let (inner_rlp, next_scan) = scan.get_encoded_item_ref()?;
        total = total.saturating_add(count_bounded_rlp_items(inner_rlp, field_name, max_items)?);
        if total > max_items {
            return Err(RLPDecodeError::Custom(format!(
                "field '{field_name}' exceeded maximum {max_items} elements in total"
            )));
        }
        scan = next_scan;
    }
    let mut out = Vec::new();
    out.reserve_exact(count);
    let mut sub = Decoder::new(list_rlp)?;
    while !sub.is_done() {
        let (inner, next_sub) = decode_bounded_list(sub, field_name, max_items)?;
        out.push(inner);
        sub = next_sub;
    }
    sub.finish()?;
    Ok((out, rest_decoder))
}

fn decode_bounded_proof(
    decoder: Decoder<'_>,
    max_items: usize,
    max_total_bytes: usize,
) -> Result<(Vec<Bytes>, Decoder<'_>), RLPDecodeError> {
    let (list_rlp, rest_decoder) = decoder.get_encoded_item_ref()?;
    // Zero-allocation pre-pass validating BOTH element count AND cumulative borrowed byte length
    // BEFORE allocating `out` or any owned `Bytes` (P1-2 + P2-3).
    let mut scan = Decoder::new(list_rlp)?;
    let mut exact_count = 0usize;
    let mut total_bytes = 0usize;
    while !scan.is_done() {
        if exact_count >= max_items {
            return Err(RLPDecodeError::Custom(format!(
                "field 'proof' exceeded maximum {max_items} elements"
            )));
        }
        let (encoded_elem, next_scan) = scan.get_encoded_item_ref()?;
        let (borrowed, trailing) = ethrex_rlp::decode::decode_bytes(encoded_elem)?;
        if !trailing.is_empty() {
            return Err(RLPDecodeError::MalformedData);
        }
        total_bytes = total_bytes.saturating_add(borrowed.len());
        if total_bytes > max_total_bytes {
            return Err(RLPDecodeError::Custom(format!(
                "field 'proof' exceeded maximum {max_total_bytes} bytes"
            )));
        }
        exact_count = exact_count.saturating_add(1);
        scan = next_scan;
    }
    scan.finish()?;

    let mut out = Vec::new();
    out.reserve_exact(exact_count);
    let mut sub = Decoder::new(list_rlp)?;
    while !sub.is_done() {
        let (encoded_elem, next_sub) = sub.get_encoded_item_ref()?;
        let (borrowed, _) = ethrex_rlp::decode::decode_bytes(encoded_elem)?;
        out.push(Bytes::copy_from_slice(borrowed));
        sub = next_sub;
    }
    sub.finish()?;
    Ok((out, rest_decoder))
}

fn decode_bounded_storage_slots(
    decoder: Decoder<'_>,
    max_lists: usize,
    max_total_slots: usize,
) -> Result<(Vec<Vec<StorageSlot>>, Decoder<'_>), RLPDecodeError> {
    let (outer_rlp, rest_decoder) = decoder.get_encoded_item_ref()?;
    // Zero-allocation pre-pass validating outer list count + exact cumulative slot count BEFORE
    // allocating any outer or inner `Vec` (eliminates reallocation spikes and clamp bugs, P1-1 + P1-2).
    let mut outer_scan = Decoder::new(outer_rlp)?;
    let mut exact_outer_count = 0usize;
    let mut total_slots = 0usize;
    while !outer_scan.is_done() {
        if exact_outer_count >= max_lists {
            return Err(RLPDecodeError::Custom(format!(
                "field 'slots' exceeded maximum {max_lists} outer lists"
            )));
        }
        let (inner_rlp, next_outer) = outer_scan.get_encoded_item_ref()?;
        let inner_count = count_bounded_rlp_items(
            inner_rlp,
            "slots",
            max_total_slots.saturating_sub(total_slots),
        )?;
        total_slots = total_slots.saturating_add(inner_count);
        exact_outer_count = exact_outer_count.saturating_add(1);
        outer_scan = next_outer;
    }
    outer_scan.finish()?;

    let mut out = Vec::new();
    out.reserve_exact(exact_outer_count);
    let mut outer = Decoder::new(outer_rlp)?;
    while !outer.is_done() {
        let (inner_rlp, next_outer) = outer.get_encoded_item_ref()?;
        let inner_count = count_bounded_rlp_items(inner_rlp, "slots", max_total_slots)?;
        let mut acct_slots = Vec::new();
        acct_slots.reserve_exact(inner_count);
        let mut inner = Decoder::new(inner_rlp)?;
        while !inner.is_done() {
            let (slot, next_inner) = inner.decode_field::<StorageSlot>("slot")?;
            acct_slots.push(slot);
            inner = next_inner;
        }
        inner.finish()?;
        out.push(acct_slots);
        outer = next_outer;
    }
    outer.finish()?;
    Ok((out, rest_decoder))
}
use bytes::{BufMut, Bytes};
use ethrex_common::{
    H256, U256, types::AccountStateSlimCodec, types::block_access_list::BlockAccessList,
};
use ethrex_rlp::{
    decode::RLPDecode,
    encode::RLPEncode,
    error::{RLPDecodeError, RLPEncodeError},
    structs::{Decoder, Encoder},
};

// =============================================================================
// MESSAGE CODES
// =============================================================================

/// Snap protocol message codes
pub mod codes {
    pub const GET_ACCOUNT_RANGE: u8 = 0x00;
    pub const ACCOUNT_RANGE: u8 = 0x01;
    pub const GET_STORAGE_RANGES: u8 = 0x02;
    pub const STORAGE_RANGES: u8 = 0x03;
    pub const GET_BYTE_CODES: u8 = 0x04;
    pub const BYTE_CODES: u8 = 0x05;
    pub const GET_TRIE_NODES: u8 = 0x06;
    pub const TRIE_NODES: u8 = 0x07;
    /// snap/2 only (EIP-8189).
    pub const SNAP2_GET_BLOCK_ACCESS_LISTS: u8 = 0x08;
    /// snap/2 only (EIP-8189).
    pub const SNAP2_BLOCK_ACCESS_LISTS: u8 = 0x09;
}

// =============================================================================
// RLPX MESSAGE IMPLEMENTATIONS
// =============================================================================

impl RLPxMessage for GetAccountRange {
    const CODE: u8 = codes::GET_ACCOUNT_RANGE;

    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&self.root_hash)
            .encode_field(&self.starting_hash)
            .encode_field(&self.limit_hash)
            .encode_field(&self.response_bytes)
            .finish();

        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder) = decoder.decode_field("request-id")?;
        let (root_hash, decoder) = decoder.decode_field("rootHash")?;
        let (starting_hash, decoder) = decoder.decode_field("startingHash")?;
        let (limit_hash, decoder) = decoder.decode_field("limitHash")?;
        let (response_bytes, decoder) = decoder.decode_field("responseBytes")?;
        decoder.finish()?;

        Ok(Self {
            id,
            root_hash,
            starting_hash,
            limit_hash,
            response_bytes,
        })
    }
}

impl RLPxMessage for AccountRange {
    const CODE: u8 = codes::ACCOUNT_RANGE;

    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&self.accounts)
            .encode_field(&self.proof)
            .finish();

        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data =
            snappy_decompress_bounded(msg_data, MAX_ACCOUNT_RANGE_DECOMPRESSED_LEN)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder) = decoder.decode_field("request-id")?;
        let (accounts, decoder) = decode_bounded_list::<AccountRangeUnit>(
            decoder,
            "accounts",
            CODEC_MAX_ACCOUNTS_PER_RESP,
        )?;
        let (proof, decoder) =
            decode_bounded_proof(decoder, CODEC_MAX_PROOF_ELEMENTS, CODEC_MAX_PROOF_BYTES)?;
        decoder.finish()?;

        Ok(Self {
            id,
            accounts,
            proof,
        })
    }
}

impl RLPxMessage for GetStorageRanges {
    const CODE: u8 = codes::GET_STORAGE_RANGES;

    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&self.root_hash)
            .encode_field(&self.account_hashes)
            .encode_field(&self.starting_hash)
            .encode_field(&self.limit_hash)
            .encode_field(&self.response_bytes)
            .finish();

        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder) = decoder.decode_field("request-id")?;
        let (root_hash, decoder) = decoder.decode_field("rootHash")?;
        // A request may name more accounts than one answer serves; the rest go unanswered.
        let (account_hashes, decoder) =
            decode_leading_hashes(decoder, "accountHashes", MAX_SERVE_LOOKUPS)?;
        // Handle empty starting_hash as default (zero hash)
        let (starting_hash, decoder): (Bytes, _) = decoder.decode_field("startingHash")?;
        // A non-empty bound must be a full hash: `H256::from_slice` panics on any other
        // length, and these bytes come from the peer.
        let starting_hash = match starting_hash.len() {
            0 => Default::default(),
            32 => H256::from_slice(&starting_hash),
            _ => return Err(RLPDecodeError::InvalidLength),
        };
        // Handle empty limit_hash as max hash
        let (limit_hash, decoder): (Bytes, _) = decoder.decode_field("limitHash")?;
        let limit_hash = match limit_hash.len() {
            0 => H256([0xFF; 32]),
            32 => H256::from_slice(&limit_hash),
            _ => return Err(RLPDecodeError::InvalidLength),
        };
        let (response_bytes, decoder) = decoder.decode_field("responseBytes")?;
        decoder.finish()?;

        Ok(Self {
            id,
            root_hash,
            starting_hash,
            account_hashes,
            limit_hash,
            response_bytes,
        })
    }
}

impl RLPxMessage for StorageRanges {
    const CODE: u8 = codes::STORAGE_RANGES;

    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&self.slots)
            .encode_field(&self.proof)
            .finish();

        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        if msg_data.len() > MAX_STORAGE_RANGES_COMPRESSED_LEN {
            return Err(RLPDecodeError::Custom(format!(
                "StorageRanges compressed payload {} exceeded maximum {MAX_STORAGE_RANGES_COMPRESSED_LEN}",
                msg_data.len()
            )));
        }
        let decompressed_data =
            snappy_decompress_bounded(msg_data, MAX_STORAGE_RANGES_DECOMPRESSED_LEN)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder) = decoder.decode_field("request-id")?;
        let (slots, decoder) = decode_bounded_storage_slots(
            decoder,
            CODEC_MAX_STORAGE_LISTS_PER_RESP,
            CODEC_MAX_STORAGE_SLOTS_PER_RESP,
        )?;
        let (proof, decoder) = decode_bounded_proof(
            decoder,
            CODEC_MAX_STORAGE_PROOF_ELEMENTS,
            CODEC_MAX_STORAGE_PROOF_BYTES,
        )?;
        decoder.finish()?;

        Ok(Self { id, slots, proof })
    }
}

impl RLPxMessage for GetByteCodes {
    const CODE: u8 = codes::GET_BYTE_CODES;

    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&self.hashes)
            .encode_field(&self.bytes)
            .finish();

        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder) = decoder.decode_field("request-id")?;
        // A request may name more bytecodes than one answer serves; the rest go unanswered.
        let (hashes, decoder) = decode_leading_hashes(decoder, "hashes", MAX_SERVE_LOOKUPS)?;
        let (bytes, decoder) = decoder.decode_field("bytes")?;
        decoder.finish()?;

        Ok(Self { id, hashes, bytes })
    }
}

impl RLPxMessage for ByteCodes {
    const CODE: u8 = codes::BYTE_CODES;

    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&self.codes)
            .finish();

        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder) = decoder.decode_field("request-id")?;
        let (codes, decoder) = decode_bounded_list(decoder, "codes", CODEC_MAX_BYTECODES_PER_RESP)?;
        decoder.finish()?;

        Ok(Self { id, codes })
    }
}

impl RLPxMessage for GetTrieNodes {
    const CODE: u8 = codes::GET_TRIE_NODES;

    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&self.root_hash)
            .encode_field(&self.paths)
            .encode_field(&self.bytes)
            .finish();

        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder) = decoder.decode_field("request-id")?;
        let (root_hash, decoder) = decoder.decode_field("root_hash")?;
        let (paths, decoder) = decode_bounded_lists(
            decoder,
            "paths",
            CODEC_MAX_TRIE_NODE_PATHS,
            CODEC_MAX_TRIE_NODE_PATHS,
        )?;
        let (bytes, decoder) = decoder.decode_field("bytes")?;
        decoder.finish()?;

        Ok(Self {
            id,
            root_hash,
            paths,
            bytes,
        })
    }
}

impl RLPxMessage for TrieNodes {
    const CODE: u8 = codes::TRIE_NODES;

    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&self.nodes)
            .finish();

        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder) = decoder.decode_field("request-id")?;
        let (nodes, decoder) =
            decode_bounded_list(decoder, "nodes", CODEC_MAX_TRIE_NODES_PER_RESP)?;
        decoder.finish()?;

        Ok(Self { id, nodes })
    }
}

// =============================================================================
// snap/2 CODEC (EIP-8189)
// =============================================================================

impl RLPxMessage for Snap2GetBlockAccessLists {
    const CODE: u8 = codes::SNAP2_GET_BLOCK_ACCESS_LISTS;

    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&self.block_hashes)
            .encode_field(&self.response_bytes)
            .finish();
        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder) = decoder.decode_field("request-id")?;
        // A request may name more hashes than one answer serves; the rest go unanswered.
        let (block_hashes, decoder) =
            decode_leading_hashes(decoder, "blockHashes", BAL_MAX_REQUEST_HASHES)?;
        let (response_bytes, decoder) = decoder.decode_field("responseBytes")?;
        // Nothing follows the request.
        if !decoder.finish()?.is_empty() {
            return Err(RLPDecodeError::MalformedData);
        }
        Ok(Self {
            id,
            block_hashes,
            response_bytes,
        })
    }
}

/// Per-slot wrapper for `Option<&BlockAccessList>` in snap/2 responses. Borrows, so the server
/// serializes each (kilobyte-scale) BAL without deep-cloning it purely to encode it.
///
/// Wire format per EIP-8189 §50, §58, which [`decode_optional_bals`] decodes:
///   `None` → RLP empty string (0x80)
///   `Some(bal)` → RLP-encoded `BlockAccessList`
struct Snap2OptionalBalRef<'a>(Option<&'a BlockAccessList>);

impl RLPEncode for Snap2OptionalBalRef<'_> {
    fn encode(&self, buf: &mut dyn BufMut) {
        match self.0 {
            None => buf.put_u8(0x80), // RLP empty string per EIP-8189 §50,§58
            Some(bal) => bal.encode(buf),
        }
    }

    fn length(&self) -> usize {
        match self.0 {
            None => 1,
            Some(bal) => bal.length(),
        }
    }
}

impl RLPxMessage for Snap2BlockAccessLists {
    const CODE: u8 = codes::SNAP2_BLOCK_ACCESS_LISTS;

    fn encode(&self, buf: &mut dyn BufMut) -> Result<(), RLPEncodeError> {
        let mut encoded_data = vec![];
        let bals: Vec<Snap2OptionalBalRef<'_>> = self
            .bals
            .iter()
            .map(|b| Snap2OptionalBalRef(b.as_ref()))
            .collect();
        Encoder::new(&mut encoded_data)
            .encode_field(&self.id)
            .encode_field(&bals)
            .finish();
        let msg_data = snappy_compress(encoded_data)?;
        buf.put_slice(&msg_data);
        Ok(())
    }

    fn decode(msg_data: &[u8]) -> Result<Self, RLPDecodeError> {
        let decompressed_data = snappy_decompress(msg_data)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder): (u64, _) = decoder.decode_field("request-id")?;
        // One entry per requested hash, counted before any is decoded: a one-byte `0x80`
        // entry would otherwise cost a full `Option<BlockAccessList>` each.
        let (bals, decoder) = decode_optional_bals(decoder, "bals", BAL_MAX_REQUEST_HASHES)?;
        // Nothing follows the response.
        if !decoder.finish()?.is_empty() {
            return Err(RLPDecodeError::MalformedData);
        }
        Ok(Self { id, bals })
    }
}

// =============================================================================
// RLP IMPLEMENTATIONS FOR HELPER TYPES
// =============================================================================

impl RLPEncode for AccountRangeUnit {
    fn encode(&self, buf: &mut dyn BufMut) {
        Encoder::new(buf)
            .encode_field(&self.hash)
            .encode_field(&AccountStateSlimCodec(self.account))
            .finish();
    }
}

impl RLPDecode for AccountRangeUnit {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (hash, decoder) = decoder.decode_field("hash")?;
        let (AccountStateSlimCodec(account), decoder) =
            decoder.decode_field::<AccountStateSlimCodec>("account")?;
        Ok((Self { hash, account }, decoder.finish()?))
    }
}

impl RLPEncode for StorageSlot {
    fn encode(&self, buf: &mut dyn BufMut) {
        Encoder::new(buf)
            .encode_field(&self.hash)
            .encode_bytes(&self.data.encode_to_vec())
            .finish();
    }
}

impl RLPDecode for StorageSlot {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (hash, decoder) = decoder.decode_field("hash")?;
        let (data, decoder) = decoder.get_encoded_item()?;
        let data = U256::decode(ethrex_rlp::decode::decode_bytes(&data)?.0)?;
        Ok((Self { hash, data }, decoder.finish()?))
    }
}

#[cfg(test)]
mod decode_tests {
    use super::*;
    use crate::rlpx::snap::GetStorageRanges;
    use crate::rlpx::utils::test_rlp::{list, list_of, message};
    use bytes::Bytes;

    fn get_storage_ranges(starting_hash: &[u8], limit_hash: &[u8]) -> Vec<u8> {
        let mut encoded = Vec::new();
        Encoder::new(&mut encoded)
            .encode_field(&1u64)
            .encode_field(&H256::repeat_byte(9))
            .encode_field(&vec![H256::repeat_byte(10)])
            .encode_field(&Bytes::copy_from_slice(starting_hash))
            .encode_field(&Bytes::copy_from_slice(limit_hash))
            .encode_field(&512u64)
            .finish();
        snappy_compress(encoded).expect("compress")
    }

    /// Found by the `p2p_message` and `rlpx_frame` fuzz targets: a `GetStorageRanges` whose
    /// starting or limit hash was neither empty nor 32 bytes reached `H256::from_slice`,
    /// which panics. Any snap peer could send one.
    #[test]
    fn get_storage_ranges_with_a_short_or_long_bound_is_rejected_not_panicked() {
        for bad in [&[0x01][..], &[0x02; 31][..], &[0x03; 33][..]] {
            assert!(GetStorageRanges::decode(&get_storage_ranges(bad, &[])).is_err());
            assert!(GetStorageRanges::decode(&get_storage_ranges(&[], bad)).is_err());
        }
        let ok = GetStorageRanges::decode(&get_storage_ranges(&[], &[0xee; 32])).expect("valid");
        assert_eq!(ok.starting_hash, H256::zero());
        assert_eq!(ok.limit_hash, H256::repeat_byte(0xee));
    }

    /// Asserts that `result` is the refusal of a list for how many items it has.
    fn assert_too_many<T: std::fmt::Debug>(result: Result<T, RLPDecodeError>, case: &str) {
        let error = result.expect_err(case).to_string();
        assert!(error.contains("exceeded maximum"), "{case}: {error}");
    }

    /// Lists of lists are held to a number of lists and to a number of items in all of them.
    #[test]
    fn bounded_lists_count_lists_and_items_together() {
        let decode = |lists: &[&[u8]]| {
            let field = list(lists);
            let message = list(&[&field]);
            decode_bounded_lists::<u8>(Decoder::new(&message).unwrap(), "lists", 3, 4)
                .map(|(lists, _)| lists)
        };
        let (none, two, three) = (list(&[]), list(&[&[1, 2]]), list(&[&[1, 2, 3]]));
        assert_eq!(
            decode(&[&two, &none, &two]).unwrap(),
            [vec![1, 2], vec![], vec![1, 2]]
        );
        assert_too_many(decode(&[&none, &none, &none, &none]), "lists");
        assert_too_many(decode(&[&two, &three]), "items");
        assert_too_many(decode(&[&list(&[&[1; 5]])]), "items of one list");
        assert!(decode(&[&[1]]).is_err(), "an item that is no list");
    }

    /// A bytecode, a node or a path takes one byte in a message when empty, and 32 once decoded.
    /// A message with more of them than any valid one has is refused by their number.
    #[test]
    fn a_message_with_too_many_empty_items_is_refused() {
        let empty = [0x80];
        let bytecodes = |count| ByteCodes::decode(&message(&[&list_of(count, &empty)]));
        let accepted = bytecodes(CODEC_MAX_BYTECODES_PER_RESP).unwrap();
        assert_eq!(accepted.codes.len(), CODEC_MAX_BYTECODES_PER_RESP);
        assert_too_many(bytecodes(CODEC_MAX_BYTECODES_PER_RESP + 1), "ByteCodes");

        let nodes = |count| TrieNodes::decode(&message(&[&list_of(count, &empty)]));
        let accepted = nodes(CODEC_MAX_TRIE_NODES_PER_RESP).unwrap();
        assert_eq!(accepted.nodes.len(), CODEC_MAX_TRIE_NODES_PER_RESP);
        assert_too_many(nodes(CODEC_MAX_TRIE_NODES_PER_RESP + 1), "TrieNodes");

        const MAX: usize = CODEC_MAX_TRIE_NODE_PATHS;
        let paths = |pathsets: &[u8]| {
            let root = H256::zero().encode_to_vec();
            GetTrieNodes::decode(&message(&[&root, pathsets, &512u64.encode_to_vec()]))
        };
        assert_eq!(
            paths(&list_of(MAX, &[0xc0])).unwrap().paths,
            vec![Vec::<Bytes>::new(); MAX]
        );
        assert_too_many(paths(&list_of(MAX + 1, &[0xc0])), "pathsets");
        let half = list_of(MAX / 2, &empty);
        assert_eq!(paths(&list_of(2, &half)).unwrap().paths.len(), 2);
        assert_too_many(paths(&list_of(1, &list_of(MAX + 1, &empty))), "one pathset");
        assert_too_many(
            paths(&list(&[&half, &half, &list(&[&empty])])),
            "all pathsets",
        );
    }

    /// Requests that name more than they are served are still answered: one for a node of each of
    /// as many storage tries as are looked up, which other clients send, and one for as many
    /// bytecodes as ethrex itself asks for at once.
    #[test]
    fn requests_for_more_than_is_served_are_accepted() {
        let path = Bytes::from_static(&[0x11; 32]);
        let request = GetTrieNodes {
            id: 1,
            root_hash: H256::zero(),
            paths: vec![vec![path.clone(), path]; MAX_SERVE_LOOKUPS],
            bytes: 512,
        };
        let mut encoded = Vec::new();
        request.encode(&mut encoded).unwrap();
        assert_eq!(GetTrieNodes::decode(&encoded).unwrap().paths, request.paths);

        let hashes = hashes(BYTECODE_CHUNK_SIZE);
        let request = GetByteCodes {
            id: 1,
            hashes: hashes.clone(),
            bytes: 512,
        };
        let mut encoded = Vec::new();
        request.encode(&mut encoded).unwrap();
        assert_eq!(
            GetByteCodes::decode(&encoded).unwrap().hashes,
            hashes[..MAX_SERVE_LOOKUPS]
        );

        let request = GetStorageRanges {
            id: 1,
            root_hash: H256::zero(),
            account_hashes: hashes.clone(),
            starting_hash: H256::zero(),
            limit_hash: H256([0xff; 32]),
            response_bytes: 512,
        };
        let mut encoded = Vec::new();
        request.encode(&mut encoded).unwrap();
        assert_eq!(
            GetStorageRanges::decode(&encoded).unwrap().account_hashes,
            hashes[..MAX_SERVE_LOOKUPS]
        );
    }

    #[test]
    fn bounded_streaming_decode_rejects_oversized_collections_before_growth() {
        // 1. StorageRanges with > CODEC_MAX_STORAGE_LISTS_PER_RESP compact empty lists is rejected
        //    during streaming RLP decoding (P1-1).
        let mut bad_lists = Vec::new();
        let empty_lists: Vec<Vec<StorageSlot>> =
            vec![Vec::new(); CODEC_MAX_STORAGE_LISTS_PER_RESP.saturating_add(1)];
        Encoder::new(&mut bad_lists)
            .encode_field(&1u64)
            .encode_field(&empty_lists)
            .encode_field(&Vec::<Bytes>::new())
            .finish();
        let compressed_lists = snappy_compress(bad_lists).expect("compress");
        assert!(StorageRanges::decode(&compressed_lists).is_err());

        // 2. AccountRange with > CODEC_MAX_PROOF_ELEMENTS empty proof entries is rejected during
        //    streaming RLP decoding.
        let mut bad_proof = Vec::new();
        let too_many_proofs: Vec<Bytes> =
            vec![Bytes::new(); CODEC_MAX_PROOF_ELEMENTS.saturating_add(1)];
        Encoder::new(&mut bad_proof)
            .encode_field(&2u64)
            .encode_field(&Vec::<AccountRangeUnit>::new())
            .encode_field(&too_many_proofs)
            .finish();
        let compressed_proof = snappy_compress(bad_proof).expect("compress");
        assert!(AccountRange::decode(&compressed_proof).is_err());

        // 3. Valid StorageRanges & AccountRange round-trip cleanly.
        let mut valid_sr = Vec::new();
        let slots = vec![vec![StorageSlot {
            hash: H256::repeat_byte(0x11),
            data: U256::from(42),
        }]];
        Encoder::new(&mut valid_sr)
            .encode_field(&3u64)
            .encode_field(&slots)
            .encode_field(&vec![Bytes::from_static(b"edge")])
            .finish();
        let decoded = StorageRanges::decode(&snappy_compress(valid_sr).expect("compress"))
            .expect("valid StorageRanges");
        assert_eq!(decoded.id, 3);
        assert_eq!(decoded.slots.len(), 1);
        assert_eq!(decoded.proof.len(), 1);
        assert_eq!(decoded.slots.capacity(), 1);

        // 4. P1-1 regression: second contract list with remaining_slot_cap in 1..255 MUST decode
        //    cleanly without panicking (exact capacity reserved, zero reallocations)!
        let mut near_cap_sr = Vec::new();
        let first_list: Vec<StorageSlot> = (0..(CODEC_MAX_STORAGE_SLOTS_PER_RESP - 10))
            .map(|i| StorageSlot {
                hash: H256::from_low_u64_be(u64::try_from(i).unwrap_or(0)),
                data: U256::from(1),
            })
            .collect();
        let second_list: Vec<StorageSlot> = (0..10u64)
            .map(|i| StorageSlot {
                hash: H256::from_low_u64_be(i.saturating_add(100_000)),
                data: U256::from(2),
            })
            .collect();
        Encoder::new(&mut near_cap_sr)
            .encode_field(&4u64)
            .encode_field(&vec![first_list, second_list])
            .encode_field(&Vec::<Bytes>::new())
            .finish();
        let decoded_near = StorageRanges::decode(&snappy_compress(near_cap_sr).expect("compress"))
            .expect("near-cap StorageRanges with remaining=10 must succeed");
        assert_eq!(decoded_near.slots.len(), 2);
        assert_eq!(
            decoded_near.slots.first().map(Vec::len),
            Some(CODEC_MAX_STORAGE_SLOTS_PER_RESP - 10)
        );
        assert_eq!(decoded_near.slots.get(1).map(Vec::len), Some(10));
        assert_eq!(decoded_near.slots.get(1).map(Vec::capacity), Some(10));

        // 5. Proof-element boundary round-trips through the actual Snappy/RLP wire codec (P2-3):
        //    StorageRanges accepts 2,048 and rejects 2,049; AccountRange accepts 4,096 and
        //    rejects 4,097 (tested above).
        let mut exact_sr_proof = Vec::new();
        Encoder::new(&mut exact_sr_proof)
            .encode_field(&5u64)
            .encode_field(&Vec::<Vec<StorageSlot>>::new())
            .encode_field(&vec![Bytes::new(); CODEC_MAX_STORAGE_PROOF_ELEMENTS])
            .finish();
        let decoded_sr_proof =
            StorageRanges::decode(&snappy_compress(exact_sr_proof).expect("compress"))
                .expect("2,048 storage proof elements must decode cleanly");
        assert_eq!(
            decoded_sr_proof.proof.len(),
            CODEC_MAX_STORAGE_PROOF_ELEMENTS
        );

        let mut over_sr_proof = Vec::new();
        Encoder::new(&mut over_sr_proof)
            .encode_field(&6u64)
            .encode_field(&Vec::<Vec<StorageSlot>>::new())
            .encode_field(&vec![
                Bytes::new();
                CODEC_MAX_STORAGE_PROOF_ELEMENTS.saturating_add(1)
            ])
            .finish();
        assert!(StorageRanges::decode(&snappy_compress(over_sr_proof).expect("compress")).is_err());

        let mut exact_ar_proof = Vec::new();
        Encoder::new(&mut exact_ar_proof)
            .encode_field(&7u64)
            .encode_field(&Vec::<AccountRangeUnit>::new())
            .encode_field(&vec![Bytes::new(); CODEC_MAX_PROOF_ELEMENTS])
            .finish();
        let decoded_ar_proof =
            AccountRange::decode(&snappy_compress(exact_ar_proof).expect("compress"))
                .expect("4,096 account proof elements must decode cleanly");
        assert_eq!(decoded_ar_proof.proof.len(), CODEC_MAX_PROOF_ELEMENTS);
    }

    /// The RLP list `encode` writes, compressed as a frame body is.
    fn frame(encode: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
        let mut rlp = Vec::new();
        encode(&mut rlp);
        snappy_compress(rlp).expect("compress")
    }

    /// `count` hashes, all different.
    fn hashes(count: usize) -> Vec<H256> {
        (0..u64::try_from(count).expect("count fits u64"))
            .map(H256::from_low_u64_be)
            .collect()
    }

    #[test]
    fn snap2_block_access_list_messages_refuse_a_trailing_field() {
        let request = |trailing: Option<u8>| {
            frame(|buf| {
                let mut encoder = Encoder::new(buf)
                    .encode_field(&1u64)
                    .encode_field(&hashes(2))
                    .encode_field(&1024u64);
                if let Some(field) = trailing {
                    encoder = encoder.encode_field(&field);
                }
                encoder.finish();
            })
        };
        assert!(Snap2GetBlockAccessLists::decode(&request(None)).is_ok());
        assert!(Snap2GetBlockAccessLists::decode(&request(Some(0))).is_err());

        let bal = BlockAccessList::default();
        let bals = vec![Snap2OptionalBalRef(Some(&bal)), Snap2OptionalBalRef(None)];
        let response = |trailing: Option<u8>| {
            frame(|buf| {
                let mut encoder = Encoder::new(buf).encode_field(&1u64).encode_field(&bals);
                if let Some(field) = trailing {
                    encoder = encoder.encode_field(&field);
                }
                encoder.finish();
            })
        };
        assert!(Snap2BlockAccessLists::decode(&response(None)).is_ok());
        assert!(Snap2BlockAccessLists::decode(&response(Some(0))).is_err());
    }

    /// The frame body of `message` with `byte` appended after its RLP list.
    fn with_trailing_byte(message: &impl RLPxMessage, byte: u8) -> Vec<u8> {
        let mut body = Vec::new();
        message.encode(&mut body).expect("encode");
        let mut rlp = snappy_decompress(&body).expect("decompress");
        rlp.push(byte);
        snappy_compress(rlp).expect("compress")
    }

    #[test]
    fn snap2_block_access_list_messages_refuse_bytes_after_the_message() {
        let request = Snap2GetBlockAccessLists {
            id: 1,
            block_hashes: hashes(2),
            response_bytes: 1024,
        };
        let response = Snap2BlockAccessLists {
            id: 1,
            bals: vec![Some(BlockAccessList::default()), None],
        };
        for byte in [0x00, 0x80, 0xc0] {
            assert_eq!(
                Snap2GetBlockAccessLists::decode(&with_trailing_byte(&request, byte))
                    .expect_err("bytes after the request"),
                RLPDecodeError::MalformedData,
                "{byte:#x}"
            );
            assert_eq!(
                Snap2BlockAccessLists::decode(&with_trailing_byte(&response, byte))
                    .expect_err("bytes after the response"),
                RLPDecodeError::MalformedData,
                "{byte:#x}"
            );
        }
    }

    /// A request for more hashes than one answer serves is answered in part, so it decodes to
    /// the hashes that the answer covers, in order, without holding the rest.
    #[test]
    fn snap2_request_past_the_limit_keeps_the_hashes_served() {
        let limit = BAL_MAX_REQUEST_HASHES;
        // The last count is close to what a 16 MiB message holds.
        for (count, served) in [
            (limit.saturating_sub(1), limit.saturating_sub(1)),
            (limit, limit),
            (limit.saturating_add(1), limit),
            (500_000, limit),
        ] {
            let mut buf = Vec::new();
            Snap2GetBlockAccessLists {
                id: 7,
                block_hashes: hashes(count),
                response_bytes: 1024,
            }
            .encode(&mut buf)
            .expect("encode");
            let request = Snap2GetBlockAccessLists::decode(&buf).expect("decode");
            assert_eq!((request.id, request.response_bytes), (7, 1024));
            assert_eq!(request.block_hashes, hashes(served), "{count} hashes");
        }
    }

    #[test]
    fn snap2_response_with_more_entries_than_any_request_is_refused() {
        let encoded = |count| {
            let mut buf = Vec::new();
            Snap2BlockAccessLists {
                id: 1,
                bals: vec![None; count],
            }
            .encode(&mut buf)
            .expect("encode");
            buf
        };
        assert!(Snap2BlockAccessLists::decode(&encoded(BAL_MAX_REQUEST_HASHES)).is_ok());
        assert!(
            Snap2BlockAccessLists::decode(&encoded(BAL_MAX_REQUEST_HASHES.saturating_add(1)))
                .is_err()
        );
    }

    /// A frame of under 1 MiB that decompresses to almost 16 MiB of `0x80` entries, each an
    /// unavailable BAL, is refused at the limit instead of being decoded into millions of
    /// entries (over 380 MiB).
    #[test]
    fn snap2_flood_of_unavailable_entries_is_refused_before_it_is_decoded() {
        let entries = 16_000_000;
        let flood = frame(|buf| {
            let sentinels = vec![0x80u8; entries];
            let mut list = Vec::new();
            ethrex_rlp::encode::encode_length(sentinels.len(), &mut list);
            list.extend_from_slice(&sentinels);
            Encoder::new(buf)
                .encode_field(&1u64)
                .encode_raw(&list)
                .finish();
        });
        assert!(flood.len() < 1 << 20, "{} bytes", flood.len());
        let err = Snap2BlockAccessLists::decode(&flood).expect_err("the flood is refused");
        assert!(
            err.to_string()
                .contains(&format!("exceeded maximum {BAL_MAX_REQUEST_HASHES}")),
            "{err}"
        );
    }
}
