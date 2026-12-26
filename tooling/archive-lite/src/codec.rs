#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used)]

//! Compact binary framing, Deflate/Snappy/Raw compression, per-segment sharded delta-varint
//! change indexes, durable commit manifest encoding, and Castagnoli CRC32C integrity verification.

use std::collections::BTreeMap;
use std::io::{Read, Write};

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
    types::AccountState,
};
use flate2::{Compression, Decompress, FlushDecompress, Status, write::DeflateEncoder};

use crate::error::ArchiveLiteError;
use crate::types::{CompressionCodec, PrevAccountState, ReverseBlockDiff};

/// Magic bytes for `diff-XXXXXXXX.alst` reverse-diff segment files.
pub const SEGMENT_MAGIC: [u8; 8] = *b"ETHXAL01";
/// Magic bytes for `codes.alcd` immutable bytecode archive files.
pub const CODE_ARCHIVE_MAGIC: [u8; 8] = *b"ETHXCD01";
/// Magic bytes for sharded `idx-XXXXXXXX.alix` per-segment reverse change index files.
pub const INDEX_MAGIC: [u8; 8] = *b"ETHXIX02";
/// Magic bytes for `manifest.almn` atomic durable commit boundary files.
pub const MANIFEST_MAGIC: [u8; 8] = *b"ETHXMN01";
/// Record trailer magic bytes.
pub const RECORD_END_MAGIC: [u8; 4] = *b"ENDR";

pub const FORMAT_VERSION: u16 = 1;
pub const MANIFEST_EMPTY_BYTES: usize = 33;
pub const MANIFEST_COMMITTED_BYTES: usize = 125;
pub const SEGMENT_HEADER_LEN: usize = 24;
pub const RECORD_HEADER_LEN: usize = 24;
pub const RECORD_TRAILER_LEN: usize = 12;
pub const CODE_ARCHIVE_HEADER_LEN: usize = 16;
pub const CODE_RECORD_HEADER_LEN: usize = 48;

/// Hard upper bound on a single decompressed block diff payload (64 MiB) to prevent zip-bomb OOM.
pub const MAX_UNCOMPRESSED_BLOCK_DIFF_BYTES: usize = 64 * 1024 * 1024;
/// Hard upper bound on a single compressed block diff payload (64 MiB).
pub const MAX_COMPRESSED_BLOCK_DIFF_BYTES: usize = 64 * 1024 * 1024;
/// Hard upper bound on a single decompressed contract bytecode (2 MiB, ~85x EIP-170).
pub const MAX_CODE_BYTES: usize = 2 * 1024 * 1024;
/// Hard upper bound on a single sharded per-segment index file (64 MiB), enforced symmetrically on
/// BOTH encode and decode so the writer can never produce a file that fails to reopen.
pub const MAX_SHARD_INDEX_BYTES: usize = 64 * 1024 * 1024;
/// Maximum total on-disk byte size of a valid `idx-XXXXXXXX.alix` file (20-byte header + compressed
/// payload capped at `MAX_SHARD_INDEX_BYTES` + 4-byte CRC32C trailer).
pub const MAX_SHARD_INDEX_FILE_BYTES: usize = 20 + MAX_SHARD_INDEX_BYTES + 4;

/// On-disk location of a single immutable bytecode record inside `codes.alcd`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodeRecordLoc {
    pub offset: u64,
    pub record_len: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentHeader {
    pub version: u16,
    pub codec: CompressionCodec,
    pub segment_id: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordHeader {
    pub block_number: u64,
    pub uncompressed_len: u32,
    pub compressed_len: u32,
    pub codec: CompressionCodec,
    pub payload_crc32c: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockLocation {
    pub segment_id: u32,
    pub offset: u64,
    pub record_len: u32,
    pub uncompressed_len: u32,
    pub block_hash: H256,
    pub parent_hash: H256,
    pub account_mutations: u32,
    pub storage_mutations: u32,
}

/// Atomic durable commit boundary (`manifest.almn`).
///
/// Every append and rollback publishes a new `manifest.almn` atomically (`tmp -> fsync -> rename
/// -> fsync(dir)`). On reopen, any uncommitted segment tail past `active_segment_committed_len`
/// or uncommitted newer segment beyond `active_segment_id` is deterministically recovered to this
/// exact committed boundary, while any corruption inside the committed prefix fails closed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArchiveManifest {
    pub generation: u64,
    pub committed_code_archive_bytes: u64,
    pub committed: Option<CommittedTip>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommittedTip {
    pub base_block: u64,
    pub base_block_hash: H256,
    pub tip_block: u64,
    pub tip_block_hash: H256,
    pub active_segment_id: u32,
    pub active_segment_committed_len: u64,
}

/// Sharded per-segment index persisted in `idx-XXXXXXXX.alix` covering ONLY the blocks inside
/// `segment_id` (strictly bounded in size regardless of total chain length).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SegmentIndex {
    pub segment_id: u32,
    pub block_locations: BTreeMap<u64, BlockLocation>,
    pub account_index: BTreeMap<Address, Vec<u64>>,
    pub storage_index: BTreeMap<(Address, H256), Vec<u64>>,
}

pub fn encode_manifest(manifest: &ArchiveManifest) -> Vec<u8> {
    let mut out = Vec::with_capacity(140);
    out.extend_from_slice(&MANIFEST_MAGIC);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&manifest.generation.to_le_bytes());
    out.extend_from_slice(&manifest.committed_code_archive_bytes.to_le_bytes());
    match manifest.committed {
        None => {
            out.push(0);
        }
        Some(c) => {
            out.push(1);
            out.extend_from_slice(&c.base_block.to_le_bytes());
            out.extend_from_slice(c.base_block_hash.as_bytes());
            out.extend_from_slice(&c.tip_block.to_le_bytes());
            out.extend_from_slice(c.tip_block_hash.as_bytes());
            out.extend_from_slice(&c.active_segment_id.to_le_bytes());
            out.extend_from_slice(&c.active_segment_committed_len.to_le_bytes());
        }
    }
    let crc = crc32c::crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

pub fn decode_manifest(bytes: &[u8]) -> Result<ArchiveManifest, ArchiveLiteError> {
    if bytes.len() != MANIFEST_EMPTY_BYTES && bytes.len() != MANIFEST_COMMITTED_BYTES {
        return Err(ArchiveLiteError::Corruption(format!(
            "invalid manifest.almn length {} (expected {MANIFEST_EMPTY_BYTES} or {MANIFEST_COMMITTED_BYTES})",
            bytes.len()
        )));
    }
    if bytes[0..8] != MANIFEST_MAGIC {
        return Err(ArchiveLiteError::Corruption(
            "invalid manifest.almn magic".into(),
        ));
    }
    let body_end = bytes.len() - 4;
    let expected_crc = read_u32_le(bytes, body_end)?;
    let actual_crc = crc32c::crc32c(&bytes[..body_end]);
    if actual_crc != expected_crc {
        return Err(ArchiveLiteError::Corruption(format!(
            "manifest.almn CRC32C mismatch: expected {expected_crc:#010x}, computed {actual_crc:#010x}"
        )));
    }
    let version = read_u16_le(bytes, 8)?;
    if version != FORMAT_VERSION {
        return Err(ArchiveLiteError::Corruption(format!(
            "unsupported manifest.almn version {version}"
        )));
    }
    if bytes[10..12] != [0u8; 2] {
        return Err(ArchiveLiteError::Corruption(
            "non-zero reserved bytes in manifest.almn".into(),
        ));
    }
    let mut cur = Cursor::new(&bytes[12..body_end]);
    let generation = cur.read_u64_le()?;
    let committed_code_archive_bytes = cur.read_u64_le()?;
    let has_committed = cur.read_u8()?;
    let committed = match has_committed {
        0 => None,
        1 => {
            let base_block = cur.read_u64_le()?;
            let base_block_hash = H256::from_slice(cur.read_exact(32)?);
            let tip_block = cur.read_u64_le()?;
            let tip_block_hash = H256::from_slice(cur.read_exact(32)?);
            let active_segment_id = cur.read_u32_le()?;
            let active_segment_committed_len = cur.read_u64_le()?;
            if tip_block <= base_block {
                return Err(ArchiveLiteError::Corruption(format!(
                    "manifest.almn has tip_block #{tip_block} <= base_block #{base_block}"
                )));
            }
            if active_segment_committed_len < SEGMENT_HEADER_LEN as u64 {
                return Err(ArchiveLiteError::Corruption(
                    "manifest.almn active_segment_committed_len smaller than segment header".into(),
                ));
            }
            Some(CommittedTip {
                base_block,
                base_block_hash,
                tip_block,
                tip_block_hash,
                active_segment_id,
                active_segment_committed_len,
            })
        }
        other => {
            return Err(ArchiveLiteError::Corruption(format!(
                "invalid manifest.almn committed flag {other}"
            )));
        }
    };
    if !cur.is_exhausted() {
        return Err(ArchiveLiteError::Corruption(format!(
            "manifest.almn has {} trailing bytes",
            cur.remaining()
        )));
    }
    Ok(ArchiveManifest {
        generation,
        committed_code_archive_bytes,
        committed,
    })
}

pub fn encode_segment_header(hdr: SegmentHeader) -> [u8; SEGMENT_HEADER_LEN] {
    let mut out = [0u8; SEGMENT_HEADER_LEN];
    out[0..8].copy_from_slice(&SEGMENT_MAGIC);
    out[8..10].copy_from_slice(&hdr.version.to_le_bytes());
    out[10] = hdr.codec as u8;
    out[11] = 0;
    out[12..16].copy_from_slice(&hdr.segment_id.to_le_bytes());
    out[16..20].copy_from_slice(&0u32.to_le_bytes());
    let crc = crc32c::crc32c(&out[0..20]);
    out[20..24].copy_from_slice(&crc.to_le_bytes());
    out
}

pub fn decode_segment_header(bytes: &[u8]) -> Result<SegmentHeader, ArchiveLiteError> {
    if bytes.len() < SEGMENT_HEADER_LEN {
        return Err(ArchiveLiteError::Corruption(format!(
            "truncated segment header: {} < {SEGMENT_HEADER_LEN}",
            bytes.len()
        )));
    }
    if bytes[0..8] != SEGMENT_MAGIC {
        return Err(ArchiveLiteError::Corruption(
            "invalid segment header magic".into(),
        ));
    }
    let expected_crc = read_u32_le(bytes, 20)?;
    let actual_crc = crc32c::crc32c(&bytes[0..20]);
    if actual_crc != expected_crc {
        return Err(ArchiveLiteError::Corruption(format!(
            "segment header CRC32C mismatch: expected {expected_crc:#010x}, computed {actual_crc:#010x}"
        )));
    }
    let version = read_u16_le(bytes, 8)?;
    if version != FORMAT_VERSION {
        return Err(ArchiveLiteError::Corruption(format!(
            "unsupported segment format version {version}"
        )));
    }
    let codec = CompressionCodec::from_byte(bytes[10])?;
    let segment_id = read_u32_le(bytes, 12)?;
    Ok(SegmentHeader {
        version,
        codec,
        segment_id,
    })
}

pub fn encode_record_frame(
    diff: &ReverseBlockDiff,
    codec: CompressionCodec,
) -> Result<(Vec<u8>, u32), ArchiveLiteError> {
    let uncompressed = encode_block_diff_payload(diff)?;
    if uncompressed.len() > MAX_UNCOMPRESSED_BLOCK_DIFF_BYTES {
        return Err(ArchiveLiteError::InvalidInput(format!(
            "block #{} uncompressed diff ({} bytes) exceeds limit {MAX_UNCOMPRESSED_BLOCK_DIFF_BYTES}",
            diff.block_number,
            uncompressed.len()
        )));
    }
    let compressed = compress_bytes(codec, &uncompressed)?;
    if compressed.len() > MAX_COMPRESSED_BLOCK_DIFF_BYTES {
        return Err(ArchiveLiteError::InvalidInput(format!(
            "block #{} compressed diff ({} bytes) exceeds limit {MAX_COMPRESSED_BLOCK_DIFF_BYTES}",
            diff.block_number,
            compressed.len()
        )));
    }
    let uncompressed_len = u32::try_from(uncompressed.len()).map_err(|_| {
        ArchiveLiteError::InvalidInput("uncompressed diff length overflows u32".into())
    })?;
    let compressed_len = u32::try_from(compressed.len()).map_err(|_| {
        ArchiveLiteError::InvalidInput("compressed diff length overflows u32".into())
    })?;
    let payload_crc = crc32c::crc32c(&compressed);

    let mut hdr = [0u8; RECORD_HEADER_LEN];
    hdr[0..8].copy_from_slice(&diff.block_number.to_le_bytes());
    hdr[8..12].copy_from_slice(&uncompressed_len.to_le_bytes());
    hdr[12..16].copy_from_slice(&compressed_len.to_le_bytes());
    hdr[16] = codec as u8;
    hdr[17..20].copy_from_slice(&[0u8; 3]);
    hdr[20..24].copy_from_slice(&payload_crc.to_le_bytes());
    let hdr_crc = crc32c::crc32c(&hdr);

    let total_len_usize = RECORD_HEADER_LEN
        .checked_add(compressed.len())
        .and_then(|v| v.checked_add(RECORD_TRAILER_LEN))
        .ok_or_else(|| ArchiveLiteError::InvalidInput("record length overflow".into()))?;
    let total_len = u32::try_from(total_len_usize)
        .map_err(|_| ArchiveLiteError::InvalidInput("record length overflows u32".into()))?;

    let mut frame = Vec::with_capacity(total_len_usize);
    frame.extend_from_slice(&hdr);
    frame.extend_from_slice(&compressed);
    frame.extend_from_slice(&total_len.to_le_bytes());
    frame.extend_from_slice(&RECORD_END_MAGIC);
    frame.extend_from_slice(&hdr_crc.to_le_bytes());

    Ok((frame, uncompressed_len))
}

pub fn decode_record_header(bytes: &[u8]) -> Result<RecordHeader, ArchiveLiteError> {
    if bytes.len() < RECORD_HEADER_LEN {
        return Err(ArchiveLiteError::Corruption(format!(
            "truncated record header: {} < {RECORD_HEADER_LEN}",
            bytes.len()
        )));
    }
    let block_number = read_u64_le(bytes, 0)?;
    let uncompressed_len = read_u32_le(bytes, 8)?;
    let compressed_len = read_u32_le(bytes, 12)?;
    let codec = CompressionCodec::from_byte(bytes[16])?;
    if bytes[17..20] != [0u8; 3] {
        return Err(ArchiveLiteError::Corruption(format!(
            "non-zero reserved bytes in record header for block #{block_number}"
        )));
    }
    if (uncompressed_len as usize) > MAX_UNCOMPRESSED_BLOCK_DIFF_BYTES {
        return Err(ArchiveLiteError::Corruption(format!(
            "block #{block_number} uncompressed_len {uncompressed_len} exceeds cap {MAX_UNCOMPRESSED_BLOCK_DIFF_BYTES}"
        )));
    }
    if (compressed_len as usize) > MAX_COMPRESSED_BLOCK_DIFF_BYTES {
        return Err(ArchiveLiteError::Corruption(format!(
            "block #{block_number} compressed_len {compressed_len} exceeds cap {MAX_COMPRESSED_BLOCK_DIFF_BYTES}"
        )));
    }
    let payload_crc32c = read_u32_le(bytes, 20)?;
    Ok(RecordHeader {
        block_number,
        uncompressed_len,
        compressed_len,
        codec,
        payload_crc32c,
    })
}

pub fn decode_record_frame(frame: &[u8]) -> Result<ReverseBlockDiff, ArchiveLiteError> {
    if frame.len() < RECORD_HEADER_LEN + RECORD_TRAILER_LEN {
        return Err(ArchiveLiteError::Corruption(format!(
            "truncated record frame: {} bytes",
            frame.len()
        )));
    }
    let hdr = decode_record_header(&frame[0..RECORD_HEADER_LEN])?;
    let expected_total = RECORD_HEADER_LEN
        .checked_add(hdr.compressed_len as usize)
        .and_then(|v| v.checked_add(RECORD_TRAILER_LEN))
        .ok_or_else(|| ArchiveLiteError::Corruption("record length overflow".into()))?;
    if frame.len() != expected_total {
        return Err(ArchiveLiteError::Corruption(format!(
            "block #{} record length mismatch: got {}, expected {expected_total}",
            hdr.block_number,
            frame.len()
        )));
    }
    let payload_end = RECORD_HEADER_LEN + hdr.compressed_len as usize;
    let payload = &frame[RECORD_HEADER_LEN..payload_end];
    let trailer = &frame[payload_end..expected_total];

    let trailer_total = read_u32_le(trailer, 0)?;
    if trailer_total as usize != expected_total {
        return Err(ArchiveLiteError::Corruption(format!(
            "block #{} trailer length mismatch: {trailer_total} != {expected_total}",
            hdr.block_number
        )));
    }
    if trailer[4..8] != RECORD_END_MAGIC {
        return Err(ArchiveLiteError::Corruption(format!(
            "block #{} invalid record trailer magic",
            hdr.block_number
        )));
    }
    let expected_hdr_crc = read_u32_le(trailer, 8)?;
    let actual_hdr_crc = crc32c::crc32c(&frame[0..RECORD_HEADER_LEN]);
    if actual_hdr_crc != expected_hdr_crc {
        return Err(ArchiveLiteError::Corruption(format!(
            "block #{} record header CRC32C mismatch: expected {expected_hdr_crc:#010x}, computed {actual_hdr_crc:#010x}",
            hdr.block_number
        )));
    }
    let actual_payload_crc = crc32c::crc32c(payload);
    if actual_payload_crc != hdr.payload_crc32c {
        return Err(ArchiveLiteError::Corruption(format!(
            "block #{} payload CRC32C mismatch: expected {:#010x}, computed {actual_payload_crc:#010x}",
            hdr.block_number, hdr.payload_crc32c
        )));
    }

    let uncompressed = decompress_bytes(
        hdr.codec,
        payload,
        hdr.uncompressed_len as usize,
        MAX_UNCOMPRESSED_BLOCK_DIFF_BYTES,
    )?;
    decode_block_diff_payload(hdr.block_number, &uncompressed)
}

pub fn encode_block_diff_payload(diff: &ReverseBlockDiff) -> Result<Vec<u8>, ArchiveLiteError> {
    let mut out =
        Vec::with_capacity(64 + diff.account_diffs.len() * 52 + diff.storage_diffs.len() * 44);
    out.extend_from_slice(diff.block_hash.as_bytes());
    out.extend_from_slice(diff.parent_hash.as_bytes());

    let acct_count = u32::try_from(diff.account_diffs.len())
        .map_err(|_| ArchiveLiteError::InvalidInput("account_diffs count exceeds u32".into()))?;
    out.extend_from_slice(&acct_count.to_le_bytes());

    // Compact bit-flag encoding for PrevAccountState:
    //   0x00 = Absent
    //   bit 0 (0x01) = Present
    //   bit 1 (0x02) = non-empty code_hash follows
    //   bit 2 (0x04) = non-empty storage_root follows
    for (addr, prev) in &diff.account_diffs {
        out.extend_from_slice(addr.as_bytes());
        match prev {
            PrevAccountState::Absent => out.push(0),
            PrevAccountState::Present(st) => {
                let mut flags = 0x01u8;
                if st.code_hash != *EMPTY_KECCAK_HASH {
                    flags |= 0x02;
                }
                if st.storage_root != *EMPTY_TRIE_HASH {
                    flags |= 0x04;
                }
                out.push(flags);
                encode_uvarint(&mut out, st.nonce);
                encode_compact_u256(&mut out, st.balance);
                if (flags & 0x02) != 0 {
                    out.extend_from_slice(st.code_hash.as_bytes());
                }
                if (flags & 0x04) != 0 {
                    out.extend_from_slice(st.storage_root.as_bytes());
                }
            }
        }
    }

    // Group sorted storage diffs by Address so repeated contract addresses are stored once.
    let mut grouped: Vec<(Address, Vec<(H256, U256)>)> = Vec::new();
    for &(addr, slot, val) in &diff.storage_diffs {
        if let Some((last_addr, slots)) = grouped.last_mut()
            && *last_addr == addr
        {
            slots.push((slot, val));
        } else {
            grouped.push((addr, vec![(slot, val)]));
        }
    }
    let contract_count = u32::try_from(grouped.len())
        .map_err(|_| ArchiveLiteError::InvalidInput("storage contract count exceeds u32".into()))?;
    out.extend_from_slice(&contract_count.to_le_bytes());
    for (addr, slots) in grouped {
        out.extend_from_slice(addr.as_bytes());
        encode_uvarint(&mut out, slots.len() as u64);
        for (slot, val) in slots {
            out.extend_from_slice(slot.as_bytes());
            encode_compact_u256(&mut out, val);
        }
    }

    let payload_crc = crc32c::crc32c(&out);
    out.extend_from_slice(&payload_crc.to_le_bytes());
    Ok(out)
}

pub fn decode_block_diff_payload(
    block_number: u64,
    data: &[u8],
) -> Result<ReverseBlockDiff, ArchiveLiteError> {
    if data.len() < 64 + 8 + 4 {
        return Err(ArchiveLiteError::Corruption(format!(
            "block #{block_number} uncompressed payload truncated ({} bytes)",
            data.len()
        )));
    }
    let body_len = data.len() - 4;
    let expected_crc = read_u32_le(data, body_len)?;
    let actual_crc = crc32c::crc32c(&data[..body_len]);
    if actual_crc != expected_crc {
        return Err(ArchiveLiteError::Corruption(format!(
            "block #{block_number} uncompressed payload CRC32C mismatch: expected {expected_crc:#010x}, computed {actual_crc:#010x}"
        )));
    }

    let body = &data[..body_len];
    let mut cur = Cursor::new(body);
    let block_hash = H256::from_slice(cur.read_exact(32)?);
    let parent_hash = H256::from_slice(cur.read_exact(32)?);

    let acct_count = cur.read_u32_le()? as usize;
    let mut account_diffs = Vec::with_capacity(acct_count.min(4096));
    for _ in 0..acct_count {
        let addr = Address::from_slice(cur.read_exact(20)?);
        let flags = cur.read_u8()?;
        let prev = if flags == 0 {
            PrevAccountState::Absent
        } else if (flags & 0x01) != 0 && (flags & !0x07) == 0 {
            let nonce = cur.read_uvarint()?;
            let balance = cur.read_compact_u256()?;
            let code_hash = if (flags & 0x02) != 0 {
                H256::from_slice(cur.read_exact(32)?)
            } else {
                *EMPTY_KECCAK_HASH
            };
            let storage_root = if (flags & 0x04) != 0 {
                H256::from_slice(cur.read_exact(32)?)
            } else {
                *EMPTY_TRIE_HASH
            };
            PrevAccountState::Present(AccountState {
                nonce,
                balance,
                storage_root,
                code_hash,
            })
        } else {
            return Err(ArchiveLiteError::Corruption(format!(
                "block #{block_number} invalid PrevAccountState flags {flags:#04x}"
            )));
        };
        account_diffs.push((addr, prev));
    }

    let contract_count = cur.read_u32_le()? as usize;
    let mut storage_diffs = Vec::new();
    for _ in 0..contract_count {
        let addr = Address::from_slice(cur.read_exact(20)?);
        let slot_count = usize::try_from(cur.read_uvarint()?).map_err(|_| {
            ArchiveLiteError::Corruption("storage slot count overflows usize".into())
        })?;
        for _ in 0..slot_count {
            let slot = H256::from_slice(cur.read_exact(32)?);
            let val = cur.read_compact_u256()?;
            storage_diffs.push((addr, slot, val));
        }
    }

    if !cur.is_exhausted() {
        return Err(ArchiveLiteError::Corruption(format!(
            "block #{block_number} payload has {} trailing bytes",
            cur.remaining()
        )));
    }

    let diff = ReverseBlockDiff {
        block_number,
        block_hash,
        parent_hash,
        account_diffs,
        storage_diffs,
        codes: Vec::new(),
    };
    diff.validate()
        .map_err(|e| ArchiveLiteError::Corruption(format!("corrupted block diff order: {e}")))?;
    Ok(diff)
}

pub fn encode_code_archive_header() -> [u8; CODE_ARCHIVE_HEADER_LEN] {
    let mut out = [0u8; CODE_ARCHIVE_HEADER_LEN];
    out[0..8].copy_from_slice(&CODE_ARCHIVE_MAGIC);
    out[8..10].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    out[10..12].copy_from_slice(&0u16.to_le_bytes());
    let crc = crc32c::crc32c(&out[0..12]);
    out[12..16].copy_from_slice(&crc.to_le_bytes());
    out
}

pub fn decode_code_archive_header(bytes: &[u8]) -> Result<(), ArchiveLiteError> {
    if bytes.len() < CODE_ARCHIVE_HEADER_LEN {
        return Err(ArchiveLiteError::Corruption(
            "truncated code archive header".into(),
        ));
    }
    if bytes[0..8] != CODE_ARCHIVE_MAGIC {
        return Err(ArchiveLiteError::Corruption(
            "invalid code archive header magic".into(),
        ));
    }
    let expected_crc = read_u32_le(bytes, 12)?;
    let actual_crc = crc32c::crc32c(&bytes[0..12]);
    if actual_crc != expected_crc {
        return Err(ArchiveLiteError::Corruption(format!(
            "code archive header CRC32C mismatch: expected {expected_crc:#010x}, computed {actual_crc:#010x}"
        )));
    }
    let version = read_u16_le(bytes, 8)?;
    if version != FORMAT_VERSION {
        return Err(ArchiveLiteError::Corruption(format!(
            "unsupported code archive format version {version}"
        )));
    }
    Ok(())
}

pub fn encode_code_record(
    code_hash: H256,
    bytecode: &[u8],
    codec: CompressionCodec,
) -> Result<Vec<u8>, ArchiveLiteError> {
    if bytecode.len() > MAX_CODE_BYTES {
        return Err(ArchiveLiteError::BytecodeIntegrity(format!(
            "bytecode for {code_hash:#x} ({} bytes) exceeds cap {MAX_CODE_BYTES}",
            bytecode.len()
        )));
    }
    let compressed = compress_bytes(codec, bytecode)?;
    let uncomp_len = u32::try_from(bytecode.len())
        .map_err(|_| ArchiveLiteError::BytecodeIntegrity("code length overflows u32".into()))?;
    let comp_len = u32::try_from(compressed.len()).map_err(|_| {
        ArchiveLiteError::BytecodeIntegrity("compressed code length overflows u32".into())
    })?;
    let mut hdr = [0u8; CODE_RECORD_HEADER_LEN];
    hdr[0..32].copy_from_slice(code_hash.as_bytes());
    hdr[32..36].copy_from_slice(&uncomp_len.to_le_bytes());
    hdr[36..40].copy_from_slice(&comp_len.to_le_bytes());
    hdr[40] = codec as u8;
    hdr[41..44].copy_from_slice(&[0u8; 3]);
    let mut crc = crc32c::crc32c(&hdr[0..44]);
    crc = crc32c::crc32c_append(crc, &compressed);
    hdr[44..48].copy_from_slice(&crc.to_le_bytes());

    let mut out = Vec::with_capacity(CODE_RECORD_HEADER_LEN + compressed.len());
    out.extend_from_slice(&hdr);
    out.extend_from_slice(&compressed);
    Ok(out)
}

pub fn decode_code_record(bytes: &[u8]) -> Result<(H256, Bytes), ArchiveLiteError> {
    if bytes.len() < CODE_RECORD_HEADER_LEN {
        return Err(ArchiveLiteError::Corruption(
            "truncated code record header".into(),
        ));
    }
    let hdr = &bytes[..CODE_RECORD_HEADER_LEN];
    let code_hash = H256::from_slice(&hdr[0..32]);
    let uncomp_len = read_u32_le(hdr, 32)? as usize;
    let comp_len = read_u32_le(hdr, 36)? as usize;
    let codec = CompressionCodec::from_byte(hdr[40])?;
    if hdr[41..44] != [0u8; 3] {
        return Err(ArchiveLiteError::Corruption(
            "non-zero reserved bytes in code record header".into(),
        ));
    }
    if uncomp_len > MAX_CODE_BYTES || comp_len > MAX_CODE_BYTES.saturating_mul(2) {
        return Err(ArchiveLiteError::Corruption(format!(
            "code record {code_hash:#x} exceeds maximum code length {MAX_CODE_BYTES}"
        )));
    }
    let expected_total = CODE_RECORD_HEADER_LEN
        .checked_add(comp_len)
        .ok_or_else(|| ArchiveLiteError::Corruption("code record length overflow".into()))?;
    if bytes.len() != expected_total {
        return Err(ArchiveLiteError::Corruption(format!(
            "code record {code_hash:#x} length {} != expected {expected_total}",
            bytes.len()
        )));
    }
    let expected_crc = read_u32_le(hdr, 44)?;
    let payload = &bytes[CODE_RECORD_HEADER_LEN..];
    let mut actual_crc = crc32c::crc32c(&hdr[0..44]);
    actual_crc = crc32c::crc32c_append(actual_crc, payload);
    if actual_crc != expected_crc {
        return Err(ArchiveLiteError::Corruption(format!(
            "code record {code_hash:#x} CRC32C mismatch: expected {expected_crc:#010x}, computed {actual_crc:#010x}"
        )));
    }
    let raw = decompress_bytes(codec, payload, uncomp_len, MAX_CODE_BYTES)?;
    let actual_hash = H256(ethrex_crypto::keccak::keccak_hash(&raw));
    if actual_hash != code_hash {
        return Err(ArchiveLiteError::Corruption(format!(
            "code archive entry {code_hash:#x} failed keccak256 verification (got {actual_hash:#x})"
        )));
    }
    Ok((code_hash, Bytes::from(raw)))
}

/// Stream-verify `codes.alcd` record-by-record with `O(1)` bytecode RAM overhead, checking header
/// CRC32C, every record's CRC32C, decompression, and `keccak256(code) == code_hash`, and returning
/// only compact `(offset, record_len)` pointers for on-demand reads.
pub fn scan_code_archive_file(
    reader: &mut impl Read,
    expected_bytes: u64,
) -> Result<BTreeMap<H256, CodeRecordLoc>, ArchiveLiteError> {
    if expected_bytes < CODE_ARCHIVE_HEADER_LEN as u64 {
        return Err(ArchiveLiteError::Corruption(
            "truncated code archive header".into(),
        ));
    }
    let mut file_hdr = [0u8; CODE_ARCHIVE_HEADER_LEN];
    reader.read_exact(&mut file_hdr).map_err(|e| {
        ArchiveLiteError::Corruption(format!("failed to read code archive header: {e}"))
    })?;
    decode_code_archive_header(&file_hdr)?;

    let mut pos: u64 = CODE_ARCHIVE_HEADER_LEN as u64;
    let mut locs = BTreeMap::new();
    while pos < expected_bytes {
        let remaining = expected_bytes - pos;
        if remaining < CODE_RECORD_HEADER_LEN as u64 {
            return Err(ArchiveLiteError::Corruption(format!(
                "truncated code record header at offset {pos}"
            )));
        }
        let mut hdr = [0u8; CODE_RECORD_HEADER_LEN];
        reader.read_exact(&mut hdr).map_err(|e| {
            ArchiveLiteError::Corruption(format!(
                "failed to read code record header at offset {pos}: {e}"
            ))
        })?;
        let uncomp_len = read_u32_le(&hdr, 32)? as usize;
        let comp_len = read_u32_le(&hdr, 36)? as usize;
        if uncomp_len > MAX_CODE_BYTES || comp_len > MAX_CODE_BYTES.saturating_mul(2) {
            return Err(ArchiveLiteError::Corruption(format!(
                "code record at offset {pos} exceeds maximum code length {MAX_CODE_BYTES}"
            )));
        }
        let record_len = CODE_RECORD_HEADER_LEN
            .checked_add(comp_len)
            .ok_or_else(|| ArchiveLiteError::Corruption("code record length overflow".into()))?;
        if (record_len as u64) > remaining {
            return Err(ArchiveLiteError::Corruption(format!(
                "truncated code record payload at offset {pos}"
            )));
        }
        let mut full = vec![0u8; record_len];
        full[..CODE_RECORD_HEADER_LEN].copy_from_slice(&hdr);
        reader
            .read_exact(&mut full[CODE_RECORD_HEADER_LEN..])
            .map_err(|e| {
                ArchiveLiteError::Corruption(format!(
                    "failed to read code record payload at offset {pos}: {e}"
                ))
            })?;
        let (code_hash, _raw) = decode_code_record(&full)?;
        let rec_len_u32 = u32::try_from(record_len)
            .map_err(|_| ArchiveLiteError::Corruption("code record length overflows u32".into()))?;
        locs.insert(
            code_hash,
            CodeRecordLoc {
                offset: pos,
                record_len: rec_len_u32,
            },
        );
        pos += record_len as u64;
    }
    Ok(locs)
}

pub fn encode_segment_index(index: &SegmentIndex) -> Result<Vec<u8>, ArchiveLiteError> {
    let mut raw = Vec::new();
    raw.extend_from_slice(&index.segment_id.to_le_bytes());

    let block_count = u32::try_from(index.block_locations.len()).map_err(|_| {
        ArchiveLiteError::InvalidInput("segment index block_count overflows u32".into())
    })?;
    raw.extend_from_slice(&block_count.to_le_bytes());
    for (&block_num, loc) in &index.block_locations {
        raw.extend_from_slice(&block_num.to_le_bytes());
        raw.extend_from_slice(&loc.segment_id.to_le_bytes());
        raw.extend_from_slice(&loc.offset.to_le_bytes());
        raw.extend_from_slice(&loc.record_len.to_le_bytes());
        raw.extend_from_slice(&loc.uncompressed_len.to_le_bytes());
        raw.extend_from_slice(loc.block_hash.as_bytes());
        raw.extend_from_slice(loc.parent_hash.as_bytes());
        raw.extend_from_slice(&loc.account_mutations.to_le_bytes());
        raw.extend_from_slice(&loc.storage_mutations.to_le_bytes());
    }

    let acct_idx_count = u32::try_from(index.account_index.len()).map_err(|_| {
        ArchiveLiteError::InvalidInput("segment account_index count overflows u32".into())
    })?;
    raw.extend_from_slice(&acct_idx_count.to_le_bytes());
    for (addr, blocks) in &index.account_index {
        raw.extend_from_slice(addr.as_bytes());
        encode_delta_block_list(&mut raw, blocks)?;
    }

    // Group storage index by Address to avoid repeating 20-byte contract addresses.
    type SlotBlockList<'a> = (H256, &'a [u64]);
    let mut storage_grouped: Vec<(Address, Vec<SlotBlockList<'_>>)> = Vec::new();
    for ((addr, slot), blocks) in &index.storage_index {
        if let Some((last_addr, entries)) = storage_grouped.last_mut()
            && *last_addr == *addr
        {
            entries.push((*slot, blocks.as_slice()));
        } else {
            storage_grouped.push((*addr, vec![(*slot, blocks.as_slice())]));
        }
    }
    let storage_contract_count = u32::try_from(storage_grouped.len()).map_err(|_| {
        ArchiveLiteError::InvalidInput("segment storage_index contract count overflows u32".into())
    })?;
    raw.extend_from_slice(&storage_contract_count.to_le_bytes());
    for (addr, slots) in storage_grouped {
        raw.extend_from_slice(addr.as_bytes());
        encode_uvarint(&mut raw, slots.len() as u64);
        for (slot, blocks) in slots {
            raw.extend_from_slice(slot.as_bytes());
            encode_delta_block_list(&mut raw, blocks)?;
        }
    }

    // Enforce identical size cap on encode and decode so the writer can NEVER emit an unopenable shard!
    if raw.len() > MAX_SHARD_INDEX_BYTES {
        return Err(ArchiveLiteError::InvalidInput(format!(
            "segment {} index uncompressed size ({} bytes) exceeds cap {MAX_SHARD_INDEX_BYTES}; reduce blocks_per_segment",
            index.segment_id,
            raw.len()
        )));
    }

    let compressed = compress_bytes(CompressionCodec::Deflate, &raw)?;
    if compressed.len() > MAX_SHARD_INDEX_BYTES {
        return Err(ArchiveLiteError::InvalidInput(format!(
            "segment {} index compressed size ({} bytes) exceeds cap {MAX_SHARD_INDEX_BYTES}",
            index.segment_id,
            compressed.len()
        )));
    }
    let uncomp_len = u32::try_from(raw.len()).map_err(|_| {
        ArchiveLiteError::InvalidInput("segment index uncompressed size overflows u32".into())
    })?;
    let comp_len = u32::try_from(compressed.len()).map_err(|_| {
        ArchiveLiteError::InvalidInput("segment index compressed size overflows u32".into())
    })?;

    let mut file = Vec::with_capacity(20 + compressed.len() + 4);
    file.extend_from_slice(&INDEX_MAGIC);
    file.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    file.push(CompressionCodec::Deflate as u8);
    file.push(0);
    file.extend_from_slice(&uncomp_len.to_le_bytes());
    file.extend_from_slice(&comp_len.to_le_bytes());
    file.extend_from_slice(&compressed);
    let crc = crc32c::crc32c(&file);
    file.extend_from_slice(&crc.to_le_bytes());
    Ok(file)
}

pub fn decode_segment_index(bytes: &[u8]) -> Result<SegmentIndex, ArchiveLiteError> {
    if bytes.len() < 24 {
        return Err(ArchiveLiteError::Corruption(
            "truncated sharded index file".into(),
        ));
    }
    if bytes.len() > MAX_SHARD_INDEX_FILE_BYTES {
        return Err(ArchiveLiteError::Corruption(format!(
            "sharded index file size {} exceeds cap {MAX_SHARD_INDEX_FILE_BYTES}",
            bytes.len()
        )));
    }
    if bytes[0..8] != INDEX_MAGIC {
        return Err(ArchiveLiteError::Corruption(
            "invalid sharded index magic".into(),
        ));
    }
    let body_end = bytes.len() - 4;
    let expected_crc = read_u32_le(bytes, body_end)?;
    let actual_crc = crc32c::crc32c(&bytes[..body_end]);
    if actual_crc != expected_crc {
        return Err(ArchiveLiteError::Corruption(format!(
            "sharded index CRC32C mismatch: expected {expected_crc:#010x}, computed {actual_crc:#010x}"
        )));
    }
    let version = read_u16_le(bytes, 8)?;
    if version != FORMAT_VERSION {
        return Err(ArchiveLiteError::Corruption(format!(
            "unsupported sharded index version {version}"
        )));
    }
    let codec = CompressionCodec::from_byte(bytes[10])?;
    if bytes[11] != 0 {
        return Err(ArchiveLiteError::Corruption(
            "non-zero reserved byte in sharded index header".into(),
        ));
    }
    let uncomp_len = read_u32_le(bytes, 12)? as usize;
    let comp_len = read_u32_le(bytes, 16)? as usize;
    if comp_len > MAX_SHARD_INDEX_BYTES {
        return Err(ArchiveLiteError::Corruption(format!(
            "sharded index compressed size {comp_len} exceeds cap {MAX_SHARD_INDEX_BYTES}"
        )));
    }
    if 20usize.checked_add(comp_len) != Some(body_end) {
        return Err(ArchiveLiteError::Corruption(
            "sharded index compressed length does not match file size".into(),
        ));
    }
    let raw = decompress_bytes(
        codec,
        &bytes[20..body_end],
        uncomp_len,
        MAX_SHARD_INDEX_BYTES,
    )?;
    let mut cur = Cursor::new(&raw);

    let segment_id = cur.read_u32_le()?;
    let block_count = cur.read_u32_le()? as usize;
    let mut block_locations = BTreeMap::new();
    for _ in 0..block_count {
        let block_num = cur.read_u64_le()?;
        let seg_id = cur.read_u32_le()?;
        let offset = cur.read_u64_le()?;
        let record_len = cur.read_u32_le()?;
        let uncompressed_len = cur.read_u32_le()?;
        let block_hash = H256::from_slice(cur.read_exact(32)?);
        let parent_hash = H256::from_slice(cur.read_exact(32)?);
        let account_mutations = cur.read_u32_le()?;
        let storage_mutations = cur.read_u32_le()?;
        if seg_id != segment_id {
            return Err(ArchiveLiteError::Corruption(format!(
                "sharded index {segment_id} contains entry claiming segment {seg_id}"
            )));
        }
        if block_locations
            .insert(
                block_num,
                BlockLocation {
                    segment_id: seg_id,
                    offset,
                    record_len,
                    uncompressed_len,
                    block_hash,
                    parent_hash,
                    account_mutations,
                    storage_mutations,
                },
            )
            .is_some()
        {
            return Err(ArchiveLiteError::Corruption(format!(
                "duplicate block #{block_num} in sharded index {segment_id}"
            )));
        }
    }

    let acct_idx_count = cur.read_u32_le()? as usize;
    let mut account_index = BTreeMap::new();
    for _ in 0..acct_idx_count {
        let addr = Address::from_slice(cur.read_exact(20)?);
        let blocks = decode_delta_block_list(&mut cur)?;
        if account_index.insert(addr, blocks).is_some() {
            return Err(ArchiveLiteError::Corruption(format!(
                "duplicate account {addr:#x} in sharded index {segment_id}"
            )));
        }
    }

    let storage_contract_count = cur.read_u32_le()? as usize;
    let mut storage_index = BTreeMap::new();
    for _ in 0..storage_contract_count {
        let addr = Address::from_slice(cur.read_exact(20)?);
        let slot_count = usize::try_from(cur.read_uvarint()?).map_err(|_| {
            ArchiveLiteError::Corruption("storage index slot count overflows usize".into())
        })?;
        for _ in 0..slot_count {
            let slot = H256::from_slice(cur.read_exact(32)?);
            let blocks = decode_delta_block_list(&mut cur)?;
            if storage_index.insert((addr, slot), blocks).is_some() {
                return Err(ArchiveLiteError::Corruption(format!(
                    "duplicate slot ({addr:#x}, {slot:#x}) in sharded index {segment_id}"
                )));
            }
        }
    }

    if !cur.is_exhausted() {
        return Err(ArchiveLiteError::Corruption(format!(
            "sharded index {segment_id} has {} trailing bytes",
            cur.remaining()
        )));
    }

    Ok(SegmentIndex {
        segment_id,
        block_locations,
        account_index,
        storage_index,
    })
}

pub fn compress_bytes(codec: CompressionCodec, raw: &[u8]) -> Result<Vec<u8>, ArchiveLiteError> {
    match codec {
        CompressionCodec::Raw => Ok(raw.to_vec()),
        CompressionCodec::Deflate => {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(raw)?;
            Ok(enc.finish()?)
        }
        CompressionCodec::Snappy => snap::raw::Encoder::new()
            .compress_vec(raw)
            .map_err(|e| ArchiveLiteError::Corruption(format!("snappy compress failed: {e}"))),
    }
}

pub fn decompress_bytes(
    codec: CompressionCodec,
    compressed: &[u8],
    expected_len: usize,
    max_len: usize,
) -> Result<Vec<u8>, ArchiveLiteError> {
    if expected_len > max_len {
        return Err(ArchiveLiteError::Corruption(format!(
            "declared uncompressed length {expected_len} exceeds cap {max_len}"
        )));
    }
    match codec {
        CompressionCodec::Raw => {
            if compressed.len() != expected_len {
                return Err(ArchiveLiteError::Corruption(format!(
                    "raw payload length {} != declared {expected_len}",
                    compressed.len()
                )));
            }
            Ok(compressed.to_vec())
        }
        CompressionCodec::Deflate => {
            let mut dec = Decompress::new(false);
            let mut out = Vec::with_capacity(expected_len.min(65_536));
            let mut scratch = [0u8; 8192];
            loop {
                let before_in = dec.total_in() as usize;
                let before_out = dec.total_out();
                let remaining_cap = expected_len.saturating_sub(out.len());
                // Allow 1 extra probe byte when `remaining_cap == 0` so oversized streams or
                // streams missing their terminal `StreamEnd` marker are strictly rejected.
                let chunk_len = if remaining_cap == 0 {
                    1
                } else {
                    remaining_cap.min(scratch.len())
                };
                let status = dec
                    .decompress(
                        &compressed[before_in..],
                        &mut scratch[..chunk_len],
                        FlushDecompress::None,
                    )
                    .map_err(|e| {
                        ArchiveLiteError::Corruption(format!("deflate decompress failed: {e}"))
                    })?;
                let produced = (dec.total_out() - before_out) as usize;
                if out.len().saturating_add(produced) > expected_len {
                    return Err(ArchiveLiteError::Corruption(format!(
                        "deflate decompressed length exceeded declared {expected_len}"
                    )));
                }
                out.extend_from_slice(&scratch[..produced]);
                match status {
                    Status::StreamEnd => break,
                    Status::Ok | Status::BufError => {
                        let progressed = (dec.total_in() as usize) > before_in || produced > 0;
                        if !progressed {
                            return Err(ArchiveLiteError::Corruption(
                                "truncated or unterminated deflate stream (missing StreamEnd)"
                                    .into(),
                            ));
                        }
                    }
                }
            }
            if out.len() != expected_len {
                return Err(ArchiveLiteError::Corruption(format!(
                    "deflate decompressed length {} != declared {expected_len}",
                    out.len()
                )));
            }
            if dec.total_in() != compressed.len() as u64 {
                return Err(ArchiveLiteError::Corruption(format!(
                    "deflate stream left {} trailing compressed byte(s)",
                    (compressed.len() as u64).saturating_sub(dec.total_in())
                )));
            }
            Ok(out)
        }
        CompressionCodec::Snappy => {
            let actual_len = snap::raw::decompress_len(compressed)
                .map_err(|e| ArchiveLiteError::Corruption(format!("snappy header invalid: {e}")))?;
            if actual_len != expected_len || actual_len > max_len {
                return Err(ArchiveLiteError::Corruption(format!(
                    "snappy decompressed length {actual_len} != declared {expected_len}"
                )));
            }
            snap::raw::Decoder::new()
                .decompress_vec(compressed)
                .map_err(|e| ArchiveLiteError::Corruption(format!("snappy decompress failed: {e}")))
        }
    }
}

fn encode_uvarint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

fn encode_compact_u256(out: &mut Vec<u8>, val: U256) {
    if val.is_zero() {
        out.push(0);
        return;
    }
    let be = val.to_big_endian();
    let first_nonzero = be.iter().position(|&b| b != 0).unwrap_or(32);
    let slice = &be[first_nonzero..];
    out.push(slice.len() as u8);
    out.extend_from_slice(slice);
}

fn encode_delta_block_list(out: &mut Vec<u8>, blocks: &[u64]) -> Result<(), ArchiveLiteError> {
    encode_uvarint(out, blocks.len() as u64);
    let mut prev: Option<u64> = None;
    for &b in blocks {
        match prev {
            None => encode_uvarint(out, b),
            Some(p) => {
                if b <= p {
                    return Err(ArchiveLiteError::Corruption(format!(
                        "non-monotonic block list in index: {b} <= {p}"
                    )));
                }
                encode_uvarint(out, b - p);
            }
        }
        prev = Some(b);
    }
    Ok(())
}

fn decode_delta_block_list(cur: &mut Cursor<'_>) -> Result<Vec<u64>, ArchiveLiteError> {
    let count = usize::try_from(cur.read_uvarint()?).map_err(|_| {
        ArchiveLiteError::Corruption("delta block list count overflows usize".into())
    })?;
    let mut blocks = Vec::with_capacity(count.min(4096));
    let mut prev: Option<u64> = None;
    for _ in 0..count {
        let v = cur.read_uvarint()?;
        let next = match prev {
            None => v,
            Some(p) => {
                if v == 0 {
                    return Err(ArchiveLiteError::Corruption(
                        "zero delta in strictly increasing block list".into(),
                    ));
                }
                p.checked_add(v).ok_or_else(|| {
                    ArchiveLiteError::Corruption("block number overflow in delta list".into())
                })?
            }
        };
        blocks.push(next);
        prev = Some(next);
    }
    Ok(blocks)
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn is_exhausted(&self) -> bool {
        self.pos == self.buf.len()
    }

    fn read_exact(&mut self, n: usize) -> Result<&'a [u8], ArchiveLiteError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| ArchiveLiteError::Corruption("buffer cursor overflow".into()))?;
        let slice = self.buf.get(self.pos..end).ok_or_else(|| {
            ArchiveLiteError::Corruption(format!(
                "unexpected EOF reading {n} bytes at offset {}",
                self.pos
            ))
        })?;
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, ArchiveLiteError> {
        Ok(self.read_exact(1)?[0])
    }

    fn read_u32_le(&mut self) -> Result<u32, ArchiveLiteError> {
        let b = self.read_exact(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64_le(&mut self) -> Result<u64, ArchiveLiteError> {
        let b = self.read_exact(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_uvarint(&mut self) -> Result<u64, ArchiveLiteError> {
        let mut result: u64 = 0;
        let mut shift: u32 = 0;
        for i in 0..10 {
            let byte = self.read_u8()?;
            if i == 9 && byte > 1 {
                return Err(ArchiveLiteError::Corruption(
                    "uvarint overflow (> 64 bits)".into(),
                ));
            }
            if i > 0 && byte == 0 {
                return Err(ArchiveLiteError::Corruption(
                    "non-canonical trailing zero byte in uvarint".into(),
                ));
            }
            result |= u64::from(byte & 0x7f) << shift;
            if (byte & 0x80) == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Err(ArchiveLiteError::Corruption(
            "unterminated uvarint (> 10 bytes)".into(),
        ))
    }

    fn read_compact_u256(&mut self) -> Result<U256, ArchiveLiteError> {
        let len = usize::from(self.read_u8()?);
        if len == 0 {
            return Ok(U256::zero());
        }
        if len > 32 {
            return Err(ArchiveLiteError::Corruption(format!(
                "compact U256 length {len} exceeds 32 bytes"
            )));
        }
        let slice = self.read_exact(len)?;
        if slice[0] == 0 {
            return Err(ArchiveLiteError::Corruption(
                "non-canonical leading zero byte in compact U256".into(),
            ));
        }
        Ok(U256::from_big_endian(slice))
    }
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Result<u16, ArchiveLiteError> {
    let s = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| ArchiveLiteError::Corruption("unexpected EOF reading u16".into()))?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32, ArchiveLiteError> {
    let s = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| ArchiveLiteError::Corruption("unexpected EOF reading u32".into()))?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_u64_le(bytes: &[u8], offset: usize) -> Result<u64, ArchiveLiteError> {
    let s = bytes
        .get(offset..offset + 8)
        .ok_or_else(|| ArchiveLiteError::Corruption("unexpected EOF reading u64".into()))?;
    Ok(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_all_codecs_storage_roots_manifest_and_rejects_trailing_deflate() {
        let diff = ReverseBlockDiff {
            block_number: 42,
            block_hash: H256::from_low_u64_be(0xaa),
            parent_hash: H256::from_low_u64_be(0x99),
            account_diffs: vec![
                (Address::from_low_u64_be(1), PrevAccountState::Absent),
                (
                    Address::from_low_u64_be(2),
                    PrevAccountState::Present(AccountState {
                        nonce: 7,
                        balance: U256::from(123_456u64),
                        storage_root: *EMPTY_TRIE_HASH,
                        code_hash: *EMPTY_KECCAK_HASH,
                    }),
                ),
                (
                    Address::from_low_u64_be(3),
                    PrevAccountState::Present(AccountState {
                        nonce: u64::MAX,
                        balance: U256::MAX,
                        storage_root: H256::from_low_u64_be(0xcafe),
                        code_hash: H256::from_low_u64_be(0xbeef),
                    }),
                ),
            ],
            storage_diffs: vec![
                (
                    Address::from_low_u64_be(3),
                    H256::from_low_u64_be(0),
                    U256::zero(),
                ),
                (
                    Address::from_low_u64_be(3),
                    H256::from_low_u64_be(1),
                    U256::from(1u64),
                ),
                (
                    Address::from_low_u64_be(3),
                    H256::from_low_u64_be(2),
                    U256::MAX,
                ),
            ],
            codes: vec![],
        };

        for codec in [
            CompressionCodec::Raw,
            CompressionCodec::Deflate,
            CompressionCodec::Snappy,
        ] {
            let (frame, _) = encode_record_frame(&diff, codec).expect("encode");
            let decoded = decode_record_frame(&frame).expect("decode");
            assert_eq!(decoded, diff);
        }

        // Manifest roundtrip
        let manifest = ArchiveManifest {
            generation: 17,
            committed_code_archive_bytes: 512,
            committed: Some(CommittedTip {
                base_block: 0,
                base_block_hash: H256::from_low_u64_be(1),
                tip_block: 42,
                tip_block_hash: H256::from_low_u64_be(42),
                active_segment_id: 2,
                active_segment_committed_len: 1024,
            }),
        };
        assert_eq!(
            decode_manifest(&encode_manifest(&manifest)).expect("manifest roundtrip"),
            manifest
        );

        // Deflate payload with trailing junk bytes MUST fail closed!
        let mut comp = compress_bytes(CompressionCodec::Deflate, b"hello archive lite").expect("c");
        comp.push(0x42);
        assert!(matches!(
            decompress_bytes(CompressionCodec::Deflate, &comp, 18, 1024),
            Err(ArchiveLiteError::Corruption(_))
        ));

        // Unterminated deflate stream (stored non-final block: BFINAL=0, BTYPE=00, LEN=5, NLEN=!5, "hello")
        // produces 5 bytes without reaching `StreamEnd` and MUST fail closed!
        let non_final_deflate = [0x00u8, 0x05, 0x00, 0xfa, 0xff, b'h', b'e', b'l', b'l', b'o'];
        assert!(matches!(
            decompress_bytes(CompressionCodec::Deflate, &non_final_deflate, 5, 1024),
            Err(ArchiveLiteError::Corruption(_))
        ));

        // Declared length above cap MUST be rejected before allocation!
        assert!(matches!(
            decompress_bytes(
                CompressionCodec::Deflate,
                &[],
                MAX_UNCOMPRESSED_BLOCK_DIFF_BYTES + 1,
                MAX_UNCOMPRESSED_BLOCK_DIFF_BYTES
            ),
            Err(ArchiveLiteError::Corruption(_))
        ));

        // Non-canonical uvarint and leading-zero compact U256 MUST fail closed!
        let mut bad_varint = Cursor::new(&[0x80, 0x00]);
        assert!(matches!(
            bad_varint.read_uvarint(),
            Err(ArchiveLiteError::Corruption(_))
        ));
        let mut bad_u256 = Cursor::new(&[0x02, 0x00, 0x01]);
        assert!(matches!(
            bad_u256.read_compact_u256(),
            Err(ArchiveLiteError::Corruption(_))
        ));
    }
}
