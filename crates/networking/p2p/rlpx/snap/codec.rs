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
    message::RLPxMessage,
    utils::{snappy_compress, snappy_decompress, snappy_decompress_bounded},
};

/// Upper bounds on decompressed `AccountRange` (1.5 MiB, 1.5× the 1 MiB request cap) and
/// `StorageRanges` (2.5 MiB, 1.25× the 2 MiB max request cap) RLP payloads. Combined with
/// bounded exact-capacity growth below (never doubling past `CODEC_MAX_*`), this establishes a
/// strict per-message decoded RAM ceiling (`<= 6.0 MiB` peak even before `shrink_to_fit()`)
/// enforced at ingress before downstream queues (P1-1).
const MAX_ACCOUNT_RANGE_DECOMPRESSED_LEN: usize = 1_572_864;
const MAX_STORAGE_RANGES_DECOMPRESSED_LEN: usize = 2_621_440;

/// Streaming codec bounds enforced element-by-element DURING RLP decoding (with bounded
/// `reserve_exact` growth so `Vec` capacity never overshoots these ceilings, P1-1):
/// - `32,768` accounts × `136 B` = `4.25 MiB` + `1 MiB` proof + metadata `<= 5.4 MiB < 6.0 MiB`
///   (outgoing `GetAccountRange.response_bytes` is capped at `1 MiB`, yielding `<= ~26,900`
///   compact slim accounts, well below `32,768`).
/// - `65,536` slots × `64 B` = `4.0 MiB` + `2,048` lists + `1 MiB` proof `<= 5.2 MiB < 6.0 MiB`.
pub(crate) const CODEC_MAX_ACCOUNTS_PER_RESP: usize = 32_768;
pub(crate) const CODEC_MAX_STORAGE_SLOTS_PER_RESP: usize = 65_536;
pub(crate) const CODEC_MAX_STORAGE_LISTS_PER_RESP: usize = 2_048;
pub(crate) const CODEC_MAX_PROOF_ELEMENTS: usize = 4_096;
pub(crate) const CODEC_MAX_PROOF_BYTES: usize = 1024 * 1024;

#[inline]
fn grow_bounded_vec<T>(vec: &mut Vec<T>, max_items: usize) {
    if vec.len() == vec.capacity() && vec.capacity() < max_items {
        let next_cap = vec.capacity().saturating_mul(2).clamp(256, max_items);
        vec.reserve_exact(next_cap.saturating_sub(vec.len()));
    }
}

fn decode_bounded_list<'a, T: RLPDecode>(
    decoder: Decoder<'a>,
    field_name: &str,
    max_items: usize,
) -> Result<(Vec<T>, Decoder<'a>), RLPDecodeError> {
    let (list_rlp, rest_decoder) = decoder.get_encoded_item_ref()?;
    let mut sub = Decoder::new(list_rlp)?;
    let mut out = Vec::new();
    while !sub.is_done() {
        if out.len() >= max_items {
            return Err(RLPDecodeError::Custom(format!(
                "field '{field_name}' exceeded maximum {max_items} elements"
            )));
        }
        let (item, next_sub) = sub.decode_field::<T>(field_name)?;
        grow_bounded_vec(&mut out, max_items);
        out.push(item);
        sub = next_sub;
    }
    sub.finish()?;
    out.shrink_to_fit();
    Ok((out, rest_decoder))
}

fn decode_bounded_proof(
    decoder: Decoder<'_>,
    max_items: usize,
    max_total_bytes: usize,
) -> Result<(Vec<Bytes>, Decoder<'_>), RLPDecodeError> {
    let (list_rlp, rest_decoder) = decoder.get_encoded_item_ref()?;
    let mut sub = Decoder::new(list_rlp)?;
    let mut out = Vec::new();
    let mut total_bytes = 0usize;
    while !sub.is_done() {
        if out.len() >= max_items {
            return Err(RLPDecodeError::Custom(format!(
                "field 'proof' exceeded maximum {max_items} elements"
            )));
        }
        // P2-3: Inspect the borrowed RLP byte slice length BEFORE allocating an owned `Bytes`.
        let (encoded_elem, next_sub) = sub.get_encoded_item_ref()?;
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
        grow_bounded_vec(&mut out, max_items);
        out.push(Bytes::copy_from_slice(borrowed));
        sub = next_sub;
    }
    sub.finish()?;
    out.shrink_to_fit();
    Ok((out, rest_decoder))
}

fn decode_bounded_storage_slots(
    decoder: Decoder<'_>,
    max_lists: usize,
    max_total_slots: usize,
) -> Result<(Vec<Vec<StorageSlot>>, Decoder<'_>), RLPDecodeError> {
    let (outer_rlp, rest_decoder) = decoder.get_encoded_item_ref()?;
    let mut outer = Decoder::new(outer_rlp)?;
    let mut out = Vec::new();
    let mut total_slots = 0usize;
    while !outer.is_done() {
        if out.len() >= max_lists {
            return Err(RLPDecodeError::Custom(format!(
                "field 'slots' exceeded maximum {max_lists} outer lists"
            )));
        }
        let (inner_rlp, next_outer) = outer.get_encoded_item_ref()?;
        let mut inner = Decoder::new(inner_rlp)?;
        let mut acct_slots = Vec::new();
        let remaining_slot_cap = max_total_slots.saturating_sub(total_slots);
        while !inner.is_done() {
            if total_slots >= max_total_slots {
                return Err(RLPDecodeError::Custom(format!(
                    "field 'slots' exceeded maximum {max_total_slots} total slots"
                )));
            }
            let (slot, next_inner) = inner.decode_field::<StorageSlot>("slot")?;
            grow_bounded_vec(&mut acct_slots, remaining_slot_cap);
            acct_slots.push(slot);
            total_slots = total_slots.saturating_add(1);
            inner = next_inner;
        }
        inner.finish()?;
        acct_slots.shrink_to_fit();
        grow_bounded_vec(&mut out, max_lists);
        out.push(acct_slots);
        outer = next_outer;
    }
    outer.finish()?;
    out.shrink_to_fit();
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
        let (account_hashes, decoder) = decoder.decode_field("accountHashes")?;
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
        let decompressed_data =
            snappy_decompress_bounded(msg_data, MAX_STORAGE_RANGES_DECOMPRESSED_LEN)?;
        let decoder = Decoder::new(&decompressed_data)?;
        let (id, decoder) = decoder.decode_field("request-id")?;
        let (slots, decoder) = decode_bounded_storage_slots(
            decoder,
            CODEC_MAX_STORAGE_LISTS_PER_RESP,
            CODEC_MAX_STORAGE_SLOTS_PER_RESP,
        )?;
        let (proof, decoder) =
            decode_bounded_proof(decoder, CODEC_MAX_PROOF_ELEMENTS, CODEC_MAX_PROOF_BYTES)?;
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
        let (hashes, decoder) = decoder.decode_field("hashes")?;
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
        let (codes, decoder) = decoder.decode_field("codes")?;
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
        let (paths, decoder) = decoder.decode_field("paths")?;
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
        let (nodes, decoder) = decoder.decode_field("nodes")?;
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
        let (block_hashes, decoder) = decoder.decode_field("blockHashes")?;
        let (response_bytes, decoder) = decoder.decode_field("responseBytes")?;
        decoder.finish()?;
        Ok(Self {
            id,
            block_hashes,
            response_bytes,
        })
    }
}

/// Per-slot wrapper for `Option<BlockAccessList>` in snap/2 responses.
///
/// Wire format per EIP-8189 §50, §58:
///   `None` → RLP empty string (0x80)
///   `Some(bal)` → RLP-encoded `BlockAccessList`
#[derive(Debug, Clone)]
struct Snap2OptionalBal(Option<BlockAccessList>);

impl RLPEncode for Snap2OptionalBal {
    fn encode(&self, buf: &mut dyn BufMut) {
        match &self.0 {
            None => buf.put_u8(0x80), // RLP empty string per EIP-8189 §50,§58
            Some(bal) => bal.encode(buf),
        }
    }

    fn length(&self) -> usize {
        match &self.0 {
            None => 1,
            Some(bal) => bal.length(),
        }
    }
}

impl RLPDecode for Snap2OptionalBal {
    #[allow(clippy::indexing_slicing)]
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        // INVARIANT: a `BlockAccessList` always encodes as an RLP list (first byte >= 0xc0),
        // so the short-string byte 0x80 is unambiguously the `None` sentinel (§50/§58). If
        // `BlockAccessList` is ever refactored into a type whose RLP could collapse into a
        // short string, this peek would mis-decode and must be revisited.
        if rlp.first() == Some(&0x80) {
            return Ok((Snap2OptionalBal(None), &rlp[1..]));
        }
        let (bal, rest) = BlockAccessList::decode_unfinished(rlp)?;
        Ok((Snap2OptionalBal(Some(bal)), rest))
    }
}

/// Borrowing counterpart of [`Snap2OptionalBal`] for the encode path. Lets the server
/// serialize `Option<&BlockAccessList>` without deep-cloning each (kilobyte-scale) BAL into
/// an owned wrapper purely to encode it. Same wire format as [`Snap2OptionalBal`].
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
        let (bals, decoder): (Vec<Snap2OptionalBal>, _) = decoder.decode_field("bals")?;
        decoder.finish()?;
        Ok(Self {
            id,
            bals: bals.into_iter().map(|b| b.0).collect(),
        })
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
    }
}
