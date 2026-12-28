#![forbid(unsafe_code)]

//! Immutable flat-file container (`HistoryFileV1`) for canonical Ethereum chain history
//! payloads (block bodies, storage-encoded block receipts, and reserved Glamsterdam block
//! access lists).
//!
//! # On-disk layout (`HistoryFileV1`)
//!
//! ```text
//! ┌──────────────────────────────────────────────────────────────────────┐
//! │ Header (128 bytes)                                                   │
//! │   magic[8]        = b"ETHXHST1"                                      │
//! │   version         = 1u32 LE                                          │
//! │   component       = 1u8 (Bodies) | 2u8 (Receipts) | 3u8 (BALs)       │
//! │   codec           = 1u8 (PackedChunkV1 + Zstd)                       │
//! │   flags           = 0u16 LE                                          │
//! │   chain_id        = u64 LE                                           │
//! │   genesis_hash    = [u8; 32]                                         │
//! │   first_block     = u64 LE                                           │
//! │   last_block      = u64 LE                                           │
//! │   chunk_blocks    = u32 LE  (1..=256, default 64)                    │
//! │   chunk_count     = u32 LE                                           │
//! │   reserved[40]    = [0u8; 40]                                        │
//! ├──────────────────────────────────────────────────────────────────────┤
//! │ Independent Zstd frames (chunk_0 .. chunk_{chunk_count - 1})         │
//! │   Each decompressed frame is a `PackedChunkV1`:                      │
//! │     0x01 || count:u16 BE || [block_hash:32 | payload_len:u32 BE]*    │
//! │          || concatenated payloads                                    │
//! │   Partial frames at arbitrary fork or checkpoint boundaries are      │
//! │   explicitly indexed by `(first_block, block_count)` in the          │
//! │   directory, without requiring global alignment to `chunk_blocks`.   │
//! ├──────────────────────────────────────────────────────────────────────┤
//! │ Chunk Directory (`chunk_count * 64` bytes at `directory_offset`)     │
//! │   Per entry (64 bytes):                                              │
//! │     first_block    : u64 LE                                          │
//! │     block_count    : u32 LE (1..=chunk_blocks)                       │
//! │     reserved       : u32 LE (0)                                      │
//! │     file_offset    : u64 LE                                          │
//! │     compressed_len : u32 LE                                          │
//! │     raw_len        : u32 LE                                          │
//! │     frame_sha256   : [u8; 32] (SHA-256 of compressed frame bytes)    │
//! ├──────────────────────────────────────────────────────────────────────┤
//! │ Footer (56 bytes at EOF)                                             │
//! │   directory_offset : u64 LE                                          │
//! │   directory_len    : u64 LE  (== chunk_count * 64)                   │
//! │   directory_sha256 : [u8; 32] (SHA-256 of directory bytes)           │
//! │   footer_magic     : [u8; 8] = b"1TSHXHTE"                           │
//! └──────────────────────────────────────────────────────────────────────┘
//! ```
//!
//! # Soundness invariants
//! - Fail-closed header/footer/directory validation on `open()` (refuses symlinks, non-files,
//!   bad magic/version/component/codec/reserved fields, size mismatches, non-contiguous chunk
//!   ranges, overlapping offsets, or directory SHA-256 mismatch).
//! - Every compressed frame is verified against its directory `frame_sha256` before Zstd
//!   decompression, bounded by `MAX_FRAME_RAW_BYTES`, and checked against exact `raw_len` and
//!   `block_count`.
//! - Every payload lookup checks BOTH block height AND exact 32-byte `expected_hash` inside
//!   the verified packed frame; a non-canonical sibling hash at the same height returns
//!   `Ok(None)` and can never receive the canonical payload.
//! - Atomic crash-safe publication via temp file + `sync_data` + `rename` + parent dir sync.

use std::{
    cell::Cell,
    fs::{self, File},
    io::{Read, Write},
    marker::PhantomData,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, PoisonError},
};

use ethrex_common::{
    H256,
    types::{BlockHash, BlockNumber},
};
use lru::LruCache;
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use tracing::warn;

use crate::{error::StoreError, history_router::sync_dir};

pub const HISTORY_FILE_MAGIC: &[u8; 8] = b"ETHXHST1";
pub const HISTORY_FILE_FOOTER_MAGIC: &[u8; 8] = b"1TSHXHTE";
pub const HISTORY_FILE_VERSION: u32 = 1;
pub const HISTORY_FILE_HEADER_LEN: usize = 128;
pub const HISTORY_FILE_DIR_ENTRY_LEN: usize = 64;
pub const HISTORY_FILE_FOOTER_LEN: usize = 56;
pub const HISTORY_FILE_CODEC_PACKED_ZSTD: u8 = 1;

pub const DEFAULT_HISTORY_CHUNK_BLOCKS: u32 = 64;
pub const MAX_HISTORY_CHUNK_BLOCKS: u32 = 256;
/// Maximum accepted compressed frame size (128 MiB).
pub const MAX_FRAME_COMPRESSED_BYTES: usize = 128 * 1024 * 1024;
/// Maximum accepted decompressed frame size (256 MiB).
pub const MAX_FRAME_RAW_BYTES: usize = 256 * 1024 * 1024;
/// Decompressed frames held at once while a whole file is verified. A thread each would take
/// [`MAX_FRAME_RAW_BYTES`] times the cores of the host for a file of the largest frames.
const VERIFIED_RAW_BYTES: u64 = 1024 * 1024 * 1024;
/// Maximum accepted chunk directory size (64 MiB -> >1,000,000 chunks).
pub const MAX_DIRECTORY_BYTES: u64 = 64 * 1024 * 1024;
/// Default size of the decompressed frames kept in memory, for all open files together.
pub const DEFAULT_HISTORY_FRAME_CACHE_BYTES: usize = 256 * 1024 * 1024;
/// Environment variable that overrides [`DEFAULT_HISTORY_FRAME_CACHE_BYTES`]. Zero keeps none.
pub const HISTORY_FRAME_CACHE_BYTES_ENV: &str = "ETHREX_HISTORY_FRAME_CACHE_BYTES";

const PACKED_FRAME_VERSION: u8 = 1;
const PACKED_FRAME_ENTRY_LEN: usize = 32 + 4;

/// History payload component stored inside a [`HistoryFileV1`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum HistoryComponent {
    /// RLP-encoded `BlockBody` payloads (identical to `BODIES` / `BODIES_V2` payloads).
    Bodies = 1,
    /// Storage-encoded block receipts (identical to `RECEIPTS_V3` / `RECEIPTS_V4` payloads;
    /// empty slice for blocks with zero receipts).
    Receipts = 2,
    /// Reserved Glamsterdam EIP-7928 `BlockAccessList` payloads (`BLOCK_ACCESS_LISTS`).
    BlockAccessLists = 3,
}

impl HistoryComponent {
    pub fn from_u8(v: u8) -> Result<Self, StoreError> {
        match v {
            1 => Ok(Self::Bodies),
            2 => Ok(Self::Receipts),
            3 => Ok(Self::BlockAccessLists),
            other => Err(StoreError::Custom(format!(
                "unknown HistoryFileV1 component tag {other}"
            ))),
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Bodies => "bodies",
            Self::Receipts => "receipts",
            Self::BlockAccessLists => "bals",
        }
    }
}

/// Parsed and validated 128-byte [`HistoryFileV1`] header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryFileHeader {
    pub version: u32,
    pub component: HistoryComponent,
    pub codec: u8,
    pub flags: u16,
    pub chain_id: u64,
    pub genesis_hash: H256,
    pub first_block: BlockNumber,
    pub last_block: BlockNumber,
    pub chunk_blocks: u32,
    pub chunk_count: u32,
}

impl HistoryFileHeader {
    pub fn encode(&self) -> [u8; HISTORY_FILE_HEADER_LEN] {
        let mut buf = [0u8; HISTORY_FILE_HEADER_LEN];
        buf[0..8].copy_from_slice(HISTORY_FILE_MAGIC);
        buf[8..12].copy_from_slice(&self.version.to_le_bytes());
        buf[12] = self.component as u8;
        buf[13] = self.codec;
        buf[14..16].copy_from_slice(&self.flags.to_le_bytes());
        buf[16..24].copy_from_slice(&self.chain_id.to_le_bytes());
        buf[24..56].copy_from_slice(self.genesis_hash.as_bytes());
        buf[56..64].copy_from_slice(&self.first_block.to_le_bytes());
        buf[64..72].copy_from_slice(&self.last_block.to_le_bytes());
        buf[72..76].copy_from_slice(&self.chunk_blocks.to_le_bytes());
        buf[76..80].copy_from_slice(&self.chunk_count.to_le_bytes());
        // buf[80..128] remains zeroed (reserved).
        buf
    }

    pub fn decode(buf: &[u8; HISTORY_FILE_HEADER_LEN]) -> Result<Self, StoreError> {
        if &buf[0..8] != HISTORY_FILE_MAGIC {
            return Err(StoreError::Custom(
                "invalid HistoryFileV1 header magic".to_string(),
            ));
        }
        let version = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        if version != HISTORY_FILE_VERSION {
            return Err(StoreError::Custom(format!(
                "unsupported HistoryFileV1 version {version}"
            )));
        }
        let component = HistoryComponent::from_u8(buf[12])?;
        let codec = buf[13];
        if codec != HISTORY_FILE_CODEC_PACKED_ZSTD {
            return Err(StoreError::Custom(format!(
                "unsupported HistoryFileV1 codec {codec}"
            )));
        }
        let flags = u16::from_le_bytes([buf[14], buf[15]]);
        if flags != 0 {
            return Err(StoreError::Custom(format!(
                "unsupported non-zero HistoryFileV1 flags {flags:#x}"
            )));
        }
        if buf[80..128].iter().any(|&b| b != 0) {
            return Err(StoreError::Custom(
                "non-zero reserved header bytes in HistoryFileV1".to_string(),
            ));
        }
        let chain_id = u64::from_le_bytes(
            buf[16..24]
                .try_into()
                .map_err(|_| StoreError::Custom("header chain_id slice".into()))?,
        );
        let genesis_hash = H256::from_slice(&buf[24..56]);
        let first_block = u64::from_le_bytes(
            buf[56..64]
                .try_into()
                .map_err(|_| StoreError::Custom("header first_block slice".into()))?,
        );
        let last_block = u64::from_le_bytes(
            buf[64..72]
                .try_into()
                .map_err(|_| StoreError::Custom("header last_block slice".into()))?,
        );
        let chunk_blocks = u32::from_le_bytes([buf[72], buf[73], buf[74], buf[75]]);
        let chunk_count = u32::from_le_bytes([buf[76], buf[77], buf[78], buf[79]]);

        if chunk_blocks == 0 || chunk_blocks > MAX_HISTORY_CHUNK_BLOCKS {
            return Err(StoreError::Custom(format!(
                "invalid HistoryFileV1 chunk_blocks {chunk_blocks}"
            )));
        }
        if chunk_count == 0 {
            return Err(StoreError::Custom(
                "HistoryFileV1 must contain at least one chunk".to_string(),
            ));
        }
        if last_block < first_block {
            return Err(StoreError::Custom(format!(
                "HistoryFileV1 last_block {last_block} < first_block {first_block}"
            )));
        }
        Ok(Self {
            version,
            component,
            codec,
            flags,
            chain_id,
            genesis_hash,
            first_block,
            last_block,
            chunk_blocks,
            chunk_count,
        })
    }

    pub fn block_count(&self) -> Result<u64, StoreError> {
        self.last_block
            .checked_sub(self.first_block)
            .and_then(|d| d.checked_add(1))
            .ok_or_else(|| StoreError::Custom("HistoryFileV1 block count overflow".into()))
    }
}

/// One 64-byte directory entry locating and authenticating a compressed frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryChunkDirEntry {
    pub first_block: BlockNumber,
    pub block_count: u32,
    pub file_offset: u64,
    pub compressed_len: u32,
    pub raw_len: u32,
    pub frame_sha256: [u8; 32],
}

impl HistoryChunkDirEntry {
    pub fn last_block(&self) -> Result<BlockNumber, StoreError> {
        self.first_block
            .checked_add(u64::from(self.block_count).saturating_sub(1))
            .ok_or_else(|| StoreError::Custom("chunk last_block overflow".into()))
    }

    pub fn encode(&self) -> [u8; HISTORY_FILE_DIR_ENTRY_LEN] {
        let mut buf = [0u8; HISTORY_FILE_DIR_ENTRY_LEN];
        buf[0..8].copy_from_slice(&self.first_block.to_le_bytes());
        buf[8..12].copy_from_slice(&self.block_count.to_le_bytes());
        // buf[12..16] = 0u32 reserved
        buf[16..24].copy_from_slice(&self.file_offset.to_le_bytes());
        buf[24..28].copy_from_slice(&self.compressed_len.to_le_bytes());
        buf[28..32].copy_from_slice(&self.raw_len.to_le_bytes());
        buf[32..64].copy_from_slice(&self.frame_sha256);
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self, StoreError> {
        if buf.len() != HISTORY_FILE_DIR_ENTRY_LEN {
            return Err(StoreError::Custom(format!(
                "invalid directory entry length {}",
                buf.len()
            )));
        }
        let reserved = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
        if reserved != 0 {
            return Err(StoreError::Custom(format!(
                "non-zero reserved field {reserved:#x} in chunk directory entry"
            )));
        }
        let first_block = u64::from_le_bytes(
            buf[0..8]
                .try_into()
                .map_err(|_| StoreError::Custom("dir first_block slice".into()))?,
        );
        let block_count = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let file_offset = u64::from_le_bytes(
            buf[16..24]
                .try_into()
                .map_err(|_| StoreError::Custom("dir file_offset slice".into()))?,
        );
        let compressed_len = u32::from_le_bytes([buf[24], buf[25], buf[26], buf[27]]);
        let raw_len = u32::from_le_bytes([buf[28], buf[29], buf[30], buf[31]]);
        let mut frame_sha256 = [0u8; 32];
        frame_sha256.copy_from_slice(&buf[32..64]);
        Ok(Self {
            first_block,
            block_count,
            file_offset,
            compressed_len,
            raw_len,
            frame_sha256,
        })
    }
}

/// Encodes `entries` (1..=`max_blocks`) into a `PackedChunkV1` raw frame.
///
/// Layout: `0x01 || count: u16 BE || [block_hash: 32B | payload_len: u32 BE] * count || payloads`.
pub fn encode_history_packed_frame(
    entries: &[(BlockHash, &[u8])],
    max_blocks: u32,
) -> Result<Vec<u8>, StoreError> {
    let count = u16::try_from(entries.len())
        .ok()
        .filter(|&c| {
            c > 0 && u32::from(c) <= max_blocks && u32::from(c) <= MAX_HISTORY_CHUNK_BLOCKS
        })
        .ok_or_else(|| {
            StoreError::Custom(format!(
                "history packed frame must hold 1..={max_blocks} blocks, got {}",
                entries.len()
            ))
        })?;
    let mut payloads_len = 0usize;
    for (_, payload) in entries {
        payloads_len = payloads_len.checked_add(payload.len()).ok_or_else(|| {
            StoreError::Custom("history packed frame payload length overflow".into())
        })?;
    }
    let header_and_entries = 3usize
        .checked_add(
            entries
                .len()
                .checked_mul(PACKED_FRAME_ENTRY_LEN)
                .ok_or_else(|| {
                    StoreError::Custom("history packed frame entry table overflow".into())
                })?,
        )
        .ok_or_else(|| StoreError::Custom("history packed frame header overflow".into()))?;
    let total_len = header_and_entries
        .checked_add(payloads_len)
        .ok_or_else(|| StoreError::Custom("history packed frame total length overflow".into()))?;
    if total_len > MAX_FRAME_RAW_BYTES {
        return Err(StoreError::Custom(format!(
            "history packed frame raw size {total_len} exceeds limit {MAX_FRAME_RAW_BYTES}"
        )));
    }
    let mut out = Vec::with_capacity(total_len);
    out.push(PACKED_FRAME_VERSION);
    out.extend_from_slice(&count.to_be_bytes());
    for (hash, payload) in entries {
        let len = u32::try_from(payload.len()).map_err(|_| {
            StoreError::Custom(format!(
                "payload of {} bytes exceeds u32 packed frame limit",
                payload.len()
            ))
        })?;
        out.extend_from_slice(hash.as_bytes());
        out.extend_from_slice(&len.to_be_bytes());
    }
    for (_, payload) in entries {
        out.extend_from_slice(payload);
    }
    Ok(out)
}

/// Validated zero-copy view over a decompressed `PackedChunkV1` frame.
pub struct HistoryPackedFrame<'a> {
    entries: &'a [u8],
    payloads: &'a [u8],
}

impl<'a> HistoryPackedFrame<'a> {
    pub fn parse(raw: &'a [u8], expected_count: usize) -> Result<Self, StoreError> {
        let corrupt = |msg: &str| StoreError::Custom(format!("corrupt HistoryFileV1 frame: {msg}"));
        let Some((&version, rest)) = raw.split_first() else {
            return Err(corrupt("empty frame"));
        };
        if version != PACKED_FRAME_VERSION {
            return Err(corrupt(&format!(
                "unsupported packed frame version {version}"
            )));
        }
        let Some(count_bytes) = rest.get(..2) else {
            return Err(corrupt("truncated count"));
        };
        let count = usize::from(u16::from_be_bytes([count_bytes[0], count_bytes[1]]));
        if count == 0 || count != expected_count {
            return Err(corrupt(&format!(
                "block count mismatch: frame has {count}, directory expects {expected_count}"
            )));
        }
        let entries_len = count
            .checked_mul(PACKED_FRAME_ENTRY_LEN)
            .ok_or_else(|| corrupt("entries length overflow"))?;
        let entries_end = 2usize
            .checked_add(entries_len)
            .ok_or_else(|| corrupt("entries offset overflow"))?;
        let (Some(entries), Some(payloads)) = (rest.get(2..entries_end), rest.get(entries_end..))
        else {
            return Err(corrupt("entries table truncated"));
        };
        let total = entries
            .as_chunks::<PACKED_FRAME_ENTRY_LEN>()
            .0
            .iter()
            .try_fold(0usize, |acc, entry| {
                let len = u32::from_be_bytes([entry[32], entry[33], entry[34], entry[35]]) as usize;
                acc.checked_add(len)
            });
        if total != Some(payloads.len()) {
            return Err(corrupt("payload lengths do not match frame size"));
        }
        Ok(Self { entries, payloads })
    }

    pub fn len(&self) -> usize {
        self.entries.len() / PACKED_FRAME_ENTRY_LEN
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, offset: usize) -> Option<(BlockHash, &'a [u8])> {
        if offset >= self.len() {
            return None;
        }
        let mut payload_start = 0usize;
        for (i, entry) in self
            .entries
            .as_chunks::<PACKED_FRAME_ENTRY_LEN>()
            .0
            .iter()
            .enumerate()
        {
            let len = u32::from_be_bytes([entry[32], entry[33], entry[34], entry[35]]) as usize;
            if i == offset {
                let hash = BlockHash::from_slice(&entry[..32]);
                return Some((hash, &self.payloads[payload_start..payload_start + len]));
            }
            payload_start += len;
        }
        None
    }

    pub fn iter(&self) -> impl Iterator<Item = (BlockHash, &'a [u8])> + 'a {
        let entries = self.entries;
        let payloads = self.payloads;
        let mut start = 0usize;
        entries
            .as_chunks::<PACKED_FRAME_ENTRY_LEN>()
            .0
            .iter()
            .map(move |entry| {
                let len = u32::from_be_bytes([entry[32], entry[33], entry[34], entry[35]]) as usize;
                let payload = &payloads[start..start + len];
                start += len;
                (BlockHash::from_slice(&entry[..32]), payload)
            })
    }
}

/// Summary returned after atomically publishing a [`HistoryFileV1`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryFileWriteSummary {
    pub path: PathBuf,
    pub component: HistoryComponent,
    pub first_block: BlockNumber,
    pub last_block: BlockNumber,
    pub block_count: u64,
    pub chunk_count: u32,
    pub raw_bytes: u64,
    pub compressed_frame_bytes: u64,
    pub file_size_bytes: u64,
    pub file_sha256: [u8; 32],
}

/// Streaming crash-atomic writer for [`HistoryFileV1`].
pub struct HistoryFileWriter {
    final_path: PathBuf,
    tmp_path: PathBuf,
    file: File,
    component: HistoryComponent,
    chain_id: u64,
    genesis_hash: H256,
    chunk_blocks: u32,
    zstd_level: i32,
    first_block: Option<BlockNumber>,
    next_block: Option<BlockNumber>,
    pending_first_block: Option<BlockNumber>,
    pending_entries: Vec<(BlockHash, Vec<u8>)>,
    directory: Vec<HistoryChunkDirEntry>,
    write_offset: u64,
    total_raw_bytes: u64,
    total_compressed_bytes: u64,
    finished: bool,
}

impl HistoryFileWriter {
    pub fn create(
        path: &Path,
        component: HistoryComponent,
        chain_id: u64,
        genesis_hash: H256,
        chunk_blocks: u32,
        zstd_level: i32,
    ) -> Result<Self, StoreError> {
        if chunk_blocks == 0 || chunk_blocks > MAX_HISTORY_CHUNK_BLOCKS {
            return Err(StoreError::Custom(format!(
                "invalid chunk_blocks {chunk_blocks} (must be 1..={MAX_HISTORY_CHUNK_BLOCKS})"
            )));
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| {
                StoreError::Custom(format!("failed to create dir {}: {e}", parent.display()))
            })?;
        }
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| StoreError::Custom(format!("invalid output path {}", path.display())))?;
        let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));
        let mut file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)
            .map_err(|e| {
                StoreError::Custom(format!("failed to create {}: {e}", tmp_path.display()))
            })?;
        // Reserve 128-byte header; rewritten once first_block/last_block/chunk_count are final.
        file.write_all(&[0u8; HISTORY_FILE_HEADER_LEN])
            .map_err(|e| {
                StoreError::Custom(format!(
                    "failed to write placeholder header to {}: {e}",
                    tmp_path.display()
                ))
            })?;

        Ok(Self {
            final_path: path.to_path_buf(),
            tmp_path,
            file,
            component,
            chain_id,
            genesis_hash,
            chunk_blocks,
            zstd_level,
            first_block: None,
            next_block: None,
            pending_first_block: None,
            pending_entries: Vec::with_capacity(chunk_blocks as usize),
            directory: Vec::new(),
            write_offset: HISTORY_FILE_HEADER_LEN as u64,
            total_raw_bytes: 0,
            total_compressed_bytes: 0,
            finished: false,
        })
    }

    /// Appends one strictly consecutive canonical block payload.
    pub fn push_block(
        &mut self,
        number: BlockNumber,
        hash: BlockHash,
        payload: Vec<u8>,
    ) -> Result<(), StoreError> {
        match self.next_block {
            None => {
                self.first_block = Some(number);
                self.next_block = Some(
                    number
                        .checked_add(1)
                        .ok_or_else(|| StoreError::Custom("block number overflow".into()))?,
                );
            }
            Some(expected) => {
                if number != expected {
                    return Err(StoreError::Custom(format!(
                        "HistoryFileV1 requires contiguous blocks: expected {expected}, got {number}"
                    )));
                }
                self.next_block = number.checked_add(1);
            }
        }
        if self.pending_entries.is_empty() {
            self.pending_first_block = Some(number);
        }
        self.pending_entries.push((hash, payload));
        if self.pending_entries.len() >= self.chunk_blocks as usize {
            self.flush_pending_frame()?;
        }
        Ok(())
    }

    /// Appends a pre-compressed frame (e.g. produced in parallel by a Rayon worker pool).
    ///
    /// Callers must flush or avoid mixing with `push_block` inside the same chunk.
    pub fn push_precompressed_frame(
        &mut self,
        first_block: BlockNumber,
        block_count: u32,
        raw_len: u32,
        compressed: &[u8],
    ) -> Result<(), StoreError> {
        if !self.pending_entries.is_empty() {
            self.flush_pending_frame()?;
        }
        if block_count == 0 || block_count > self.chunk_blocks {
            return Err(StoreError::Custom(format!(
                "invalid precompressed frame block_count {block_count}"
            )));
        }
        if compressed.len() > MAX_FRAME_COMPRESSED_BYTES || raw_len as usize > MAX_FRAME_RAW_BYTES {
            return Err(StoreError::Custom(
                "precompressed frame exceeds configured bounds".to_string(),
            ));
        }
        match self.next_block {
            None => {
                self.first_block = Some(first_block);
            }
            Some(expected) if first_block != expected => {
                return Err(StoreError::Custom(format!(
                    "non-contiguous precompressed frame: expected {expected}, got {first_block}"
                )));
            }
            Some(_) => {}
        }
        let next = first_block
            .checked_add(u64::from(block_count))
            .ok_or_else(|| StoreError::Custom("frame block range overflow".into()))?;
        self.next_block = Some(next);

        let compressed_len = u32::try_from(compressed.len())
            .map_err(|_| StoreError::Custom("compressed frame length exceeds u32".into()))?;
        let frame_sha256: [u8; 32] = Sha256::digest(compressed).into();
        let file_offset = self.write_offset;
        self.file.write_all(compressed).map_err(|e| {
            StoreError::Custom(format!(
                "failed to write frame to {}: {e}",
                self.tmp_path.display()
            ))
        })?;
        self.write_offset = self
            .write_offset
            .checked_add(u64::from(compressed_len))
            .ok_or_else(|| StoreError::Custom("file offset overflow".into()))?;
        self.total_raw_bytes = self
            .total_raw_bytes
            .checked_add(u64::from(raw_len))
            .ok_or_else(|| StoreError::Custom("raw bytes overflow".into()))?;
        self.total_compressed_bytes = self
            .total_compressed_bytes
            .checked_add(u64::from(compressed_len))
            .ok_or_else(|| StoreError::Custom("compressed bytes overflow".into()))?;

        self.directory.push(HistoryChunkDirEntry {
            first_block,
            block_count,
            file_offset,
            compressed_len,
            raw_len,
            frame_sha256,
        });
        Ok(())
    }

    fn flush_pending_frame(&mut self) -> Result<(), StoreError> {
        if self.pending_entries.is_empty() {
            return Ok(());
        }
        let first_block = self
            .pending_first_block
            .take()
            .ok_or_else(|| StoreError::Custom("missing pending_first_block".into()))?;
        let block_count = u32::try_from(self.pending_entries.len())
            .map_err(|_| StoreError::Custom("pending entries overflow u32".into()))?;
        let refs: Vec<(BlockHash, &[u8])> = self
            .pending_entries
            .iter()
            .map(|(h, p)| (*h, p.as_slice()))
            .collect();
        let raw = encode_history_packed_frame(&refs, self.chunk_blocks)?;
        let raw_len = u32::try_from(raw.len())
            .map_err(|_| StoreError::Custom("raw frame length exceeds u32".into()))?;
        let compressed = zstd::bulk::compress(&raw, self.zstd_level).map_err(|e| {
            StoreError::Custom(format!("zstd compress failed for block {first_block}: {e}"))
        })?;
        let compressed_len = u32::try_from(compressed.len())
            .map_err(|_| StoreError::Custom("compressed frame exceeds u32".into()))?;
        if compressed.len() > MAX_FRAME_COMPRESSED_BYTES {
            return Err(StoreError::Custom(format!(
                "compressed frame size {} exceeds limit {MAX_FRAME_COMPRESSED_BYTES}",
                compressed.len()
            )));
        }
        let frame_sha256: [u8; 32] = Sha256::digest(&compressed).into();
        let file_offset = self.write_offset;
        self.file.write_all(&compressed).map_err(|e| {
            StoreError::Custom(format!(
                "failed to write frame to {}: {e}",
                self.tmp_path.display()
            ))
        })?;
        self.write_offset = self
            .write_offset
            .checked_add(u64::from(compressed_len))
            .ok_or_else(|| StoreError::Custom("file offset overflow".into()))?;
        self.total_raw_bytes = self
            .total_raw_bytes
            .checked_add(u64::from(raw_len))
            .ok_or_else(|| StoreError::Custom("raw bytes overflow".into()))?;
        self.total_compressed_bytes = self
            .total_compressed_bytes
            .checked_add(u64::from(compressed_len))
            .ok_or_else(|| StoreError::Custom("compressed bytes overflow".into()))?;

        self.directory.push(HistoryChunkDirEntry {
            first_block,
            block_count,
            file_offset,
            compressed_len,
            raw_len,
            frame_sha256,
        });
        self.pending_entries.clear();
        Ok(())
    }

    /// Finalizes the directory, footer, and header, computes the full-file SHA-256, fsyncs,
    /// and atomically renames into place.
    pub fn finish(mut self) -> Result<HistoryFileWriteSummary, StoreError> {
        use std::io::{Seek, SeekFrom};

        self.flush_pending_frame()?;
        let first_block = self.first_block.ok_or_else(|| {
            StoreError::Custom("cannot finalize empty HistoryFileV1 with zero blocks".into())
        })?;
        let last_entry = self.directory.last().ok_or_else(|| {
            StoreError::Custom("cannot finalize HistoryFileV1 with zero chunks".into())
        })?;
        let last_block = last_entry.last_block()?;
        let chunk_count = u32::try_from(self.directory.len())
            .map_err(|_| StoreError::Custom("chunk_count exceeds u32".into()))?;

        let directory_offset = self.write_offset;
        let directory_len = (self.directory.len() as u64)
            .checked_mul(HISTORY_FILE_DIR_ENTRY_LEN as u64)
            .ok_or_else(|| StoreError::Custom("directory length overflow".into()))?;
        if directory_len > MAX_DIRECTORY_BYTES {
            return Err(StoreError::Custom(format!(
                "directory length {directory_len} exceeds max {MAX_DIRECTORY_BYTES}"
            )));
        }

        let mut dir_bytes = Vec::with_capacity(directory_len as usize);
        for entry in &self.directory {
            dir_bytes.extend_from_slice(&entry.encode());
        }
        let directory_sha256: [u8; 32] = Sha256::digest(&dir_bytes).into();
        self.file
            .write_all(&dir_bytes)
            .map_err(|e| StoreError::Custom(format!("failed to write directory: {e}")))?;

        let mut footer = [0u8; HISTORY_FILE_FOOTER_LEN];
        footer[0..8].copy_from_slice(&directory_offset.to_le_bytes());
        footer[8..16].copy_from_slice(&directory_len.to_le_bytes());
        footer[16..48].copy_from_slice(&directory_sha256);
        footer[48..56].copy_from_slice(HISTORY_FILE_FOOTER_MAGIC);
        self.file
            .write_all(&footer)
            .map_err(|e| StoreError::Custom(format!("failed to write footer: {e}")))?;

        let header = HistoryFileHeader {
            version: HISTORY_FILE_VERSION,
            component: self.component,
            codec: HISTORY_FILE_CODEC_PACKED_ZSTD,
            flags: 0,
            chain_id: self.chain_id,
            genesis_hash: self.genesis_hash,
            first_block,
            last_block,
            chunk_blocks: self.chunk_blocks,
            chunk_count,
        };
        self.file
            .seek(SeekFrom::Start(0))
            .map_err(|e| StoreError::Custom(format!("seek header: {e}")))?;
        self.file
            .write_all(&header.encode())
            .map_err(|e| StoreError::Custom(format!("write header: {e}")))?;
        self.file
            .sync_data()
            .map_err(|e| StoreError::Custom(format!("fsync {}: {e}", self.tmp_path.display())))?;

        // Stream full-file SHA-256 directly from the synced temporary file.
        self.file
            .seek(SeekFrom::Start(0))
            .map_err(|e| StoreError::Custom(format!("seek for sha256: {e}")))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut file_size_bytes = 0u64;
        loop {
            let n = self
                .file
                .read(&mut buf)
                .map_err(|e| StoreError::Custom(format!("read for sha256: {e}")))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            file_size_bytes = file_size_bytes
                .checked_add(n as u64)
                .ok_or_else(|| StoreError::Custom("file size overflow".into()))?;
        }
        let file_sha256: [u8; 32] = hasher.finalize().into();

        // Publish atomically.
        fs::rename(&self.tmp_path, &self.final_path).map_err(|e| {
            StoreError::Custom(format!(
                "failed to publish {}: {e}",
                self.final_path.display()
            ))
        })?;
        self.finished = true;
        match self.final_path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => sync_dir(parent)?,
            _ => sync_dir(Path::new("."))?,
        }

        Ok(HistoryFileWriteSummary {
            path: self.final_path.clone(),
            component: self.component,
            first_block,
            last_block,
            block_count: header.block_count()?,
            chunk_count,
            raw_bytes: self.total_raw_bytes,
            compressed_frame_bytes: self.total_compressed_bytes,
            file_size_bytes,
            file_sha256,
        })
    }
}

impl Drop for HistoryFileWriter {
    fn drop(&mut self) {
        if !self.finished {
            let _ = fs::remove_file(&self.tmp_path);
        }
    }
}

/// Helper to compress one chunk frame independently (usable from Rayon worker threads).
pub fn compress_history_frame(
    entries: &[(BlockHash, &[u8])],
    chunk_blocks: u32,
    zstd_level: i32,
) -> Result<(u32, Vec<u8>), StoreError> {
    let raw = encode_history_packed_frame(entries, chunk_blocks)?;
    let raw_len = u32::try_from(raw.len())
        .map_err(|_| StoreError::Custom("raw frame length exceeds u32".into()))?;
    let compressed = zstd::bulk::compress(&raw, zstd_level)
        .map_err(|e| StoreError::Custom(format!("zstd frame compress error: {e}")))?;
    Ok((raw_len, compressed))
}

#[cfg(unix)]
fn read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> Result<(), StoreError> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
        .map_err(|e| StoreError::Custom(format!("pread at offset {offset} ({} B): {e}", buf.len())))
}

#[cfg(not(unix))]
fn read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> Result<(), StoreError> {
    use std::io::{Seek, SeekFrom};
    let mut cloned = file
        .try_clone()
        .map_err(|e| StoreError::Custom(format!("clone file handle: {e}")))?;
    cloned
        .seek(SeekFrom::Start(offset))
        .map_err(|e| StoreError::Custom(format!("seek offset {offset}: {e}")))?;
    cloned
        .read_exact(buf)
        .map_err(|e| StoreError::Custom(format!("read at offset {offset}: {e}")))
}

/// The most recently read decompressed frames, up to a total size in bytes.
///
/// One cache serves every open file. A mounted history is thousands of files, and block body
/// requests of peers reach all of them, so a limit per file would bound nothing.
pub struct HistoryFrameCache {
    max_bytes: usize,
    frames: Mutex<CachedFrames>,
}

/// A frame is named by the SHA-256 of the chunk directory of its file, which commits to the
/// contents of every frame of it, and its index there.
type FrameKey = ([u8; 32], usize);

struct CachedFrames {
    by_key: LruCache<FrameKey, Arc<Vec<u8>>>,
    /// Sum of the lengths of the frames in `by_key`.
    bytes: usize,
}

impl HistoryFrameCache {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            frames: Mutex::new(CachedFrames {
                by_key: LruCache::unbounded(),
                bytes: 0,
            }),
        }
    }

    /// The cache of this process, of [`HISTORY_FRAME_CACHE_BYTES_ENV`] bytes.
    pub fn shared() -> Arc<Self> {
        static SHARED: LazyLock<Arc<HistoryFrameCache>> = LazyLock::new(|| {
            let raw = std::env::var(HISTORY_FRAME_CACHE_BYTES_ENV).ok();
            let max_bytes = parse_frame_cache_bytes(raw.as_deref()).unwrap_or_else(|bad| {
                warn!(
                    value = bad,
                    default = DEFAULT_HISTORY_FRAME_CACHE_BYTES,
                    "Ignoring invalid {HISTORY_FRAME_CACHE_BYTES_ENV} (expected a number of bytes)"
                );
                DEFAULT_HISTORY_FRAME_CACHE_BYTES
            });
            Arc::new(HistoryFrameCache::new(max_bytes))
        });
        Arc::clone(&SHARED)
    }

    /// Size of the frames held now, never above the maximum.
    pub fn cached_bytes(&self) -> usize {
        self.frames().bytes
    }

    fn frames(&self) -> std::sync::MutexGuard<'_, CachedFrames> {
        self.frames.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn get(&self, key: &FrameKey) -> Option<Arc<Vec<u8>>> {
        self.frames().by_key.get(key).cloned()
    }

    /// Keeps `frame`, dropping the least recently used ones to make room first. One larger than
    /// the whole cache is not kept, and drops nothing.
    fn insert(&self, key: FrameKey, frame: &Arc<Vec<u8>>) {
        if frame.len() > self.max_bytes {
            return;
        }
        let mut frames = self.frames();
        if let Some(replaced) = frames.by_key.pop(&key) {
            frames.bytes = frames.bytes.saturating_sub(replaced.len());
        }
        while frames.bytes.saturating_add(frame.len()) > self.max_bytes {
            let Some((_, evicted)) = frames.by_key.pop_lru() else {
                break;
            };
            frames.bytes = frames.bytes.saturating_sub(evicted.len());
        }
        frames.bytes = frames.bytes.saturating_add(frame.len());
        frames.by_key.put(key, Arc::clone(frame));
    }
}

/// The cache size `raw`, a value of [`HISTORY_FRAME_CACHE_BYTES_ENV`], asks for, or `raw` back
/// when it is not a number of bytes.
fn parse_frame_cache_bytes(raw: Option<&str>) -> Result<usize, &str> {
    match raw.map(str::trim) {
        None | Some("") => Ok(DEFAULT_HISTORY_FRAME_CACHE_BYTES),
        Some(raw) => raw.parse().map_err(|_| raw),
    }
}

/// Frames of mounted history one request of a peer may have decompressed.
pub const MAX_FRAMES_PER_PEER_REQUEST: usize = 16;
/// Bytes those frames may decompress to together, unless a single one takes more.
pub const MAX_FRAME_BYTES_PER_PEER_REQUEST: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy)]
struct DecodeAllowance {
    frames: usize,
    bytes: usize,
    /// Nothing was decompressed yet: the first frame is allowed whatever its size.
    untouched: bool,
}

thread_local! {
    static DECODE_ALLOWANCE: Cell<Option<DecodeAllowance>> = const { Cell::new(None) };
    #[cfg(any(test, feature = "testing"))]
    static FRAMES_DECODED: Cell<usize> = const { Cell::new(0) };
}

/// How many frames the calling thread has decompressed.
#[cfg(any(test, feature = "testing"))]
pub fn frames_decoded_by_this_thread() -> usize {
    FRAMES_DECODED.get()
}

/// Bounds how much mounted history the calling thread decompresses until this drops. A frame holds
/// many blocks, so a request for one small block of each of many frames costs far more to answer
/// than its answer is long. Reads that go past the bound fail with
/// [`StoreError::HistoryDecodeLimitReached`]; frames in the cache cost nothing.
#[must_use = "the limit ends as soon as this drops"]
pub struct HistoryDecodeLimit {
    outer: Option<DecodeAllowance>,
    /// It is about the thread it was made on.
    _not_send: PhantomData<*const ()>,
}

impl HistoryDecodeLimit {
    pub fn new(frames: usize, bytes: usize) -> Self {
        let allowance = DecodeAllowance {
            frames,
            bytes,
            untouched: true,
        };
        Self {
            outer: DECODE_ALLOWANCE.replace(Some(allowance)),
            _not_send: PhantomData,
        }
    }

    /// What one request of a peer may cost.
    pub fn for_peer_request() -> Self {
        Self::new(
            MAX_FRAMES_PER_PEER_REQUEST,
            MAX_FRAME_BYTES_PER_PEER_REQUEST,
        )
    }

    /// Takes a frame of `bytes` out of what the calling thread may decompress.
    fn charge(bytes: usize) -> Result<(), StoreError> {
        let Some(mut allowance) = DECODE_ALLOWANCE.get() else {
            return Ok(());
        };
        if allowance.frames == 0 || (bytes > allowance.bytes && !allowance.untouched) {
            return Err(StoreError::HistoryDecodeLimitReached);
        }
        allowance.frames -= 1;
        allowance.bytes = allowance.bytes.saturating_sub(bytes);
        allowance.untouched = false;
        DECODE_ALLOWANCE.set(Some(allowance));
        Ok(())
    }
}

impl Drop for HistoryDecodeLimit {
    fn drop(&mut self) {
        DECODE_ALLOWANCE.set(self.outer);
    }
}

/// Thread-safe, immutable random-access reader for a verified [`HistoryFileV1`].
pub struct HistoryFileReader {
    path: PathBuf,
    file: Arc<File>,
    header: HistoryFileHeader,
    directory: Vec<HistoryChunkDirEntry>,
    directory_sha256: [u8; 32],
    frame_cache: Arc<HistoryFrameCache>,
}

impl std::fmt::Debug for HistoryFileReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HistoryFileReader")
            .field("path", &self.path)
            .field("component", &self.header.component)
            .field("first_block", &self.header.first_block)
            .field("last_block", &self.header.last_block)
            .field("chunk_count", &self.header.chunk_count)
            .finish()
    }
}

impl HistoryFileReader {
    /// Opens the file at `path`, keeping the frames read in the cache of the process.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        Self::open_with_cache(path, HistoryFrameCache::shared())
    }

    /// Like [`Self::open`], keeping the frames read in `frame_cache`.
    pub fn open_with_cache(
        path: &Path,
        frame_cache: Arc<HistoryFrameCache>,
    ) -> Result<Self, StoreError> {
        let meta = fs::symlink_metadata(path)
            .map_err(|e| StoreError::Custom(format!("stat {}: {e}", path.display())))?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(StoreError::Custom(format!(
                "refusing symlinked or non-file history object {}",
                path.display()
            )));
        }
        let file_len = meta.len();
        let min_len = (HISTORY_FILE_HEADER_LEN + HISTORY_FILE_FOOTER_LEN) as u64;
        if file_len < min_len {
            return Err(StoreError::Custom(format!(
                "{} is too small ({file_len} B) to be a HistoryFileV1",
                path.display()
            )));
        }
        let file = File::open(path)
            .map_err(|e| StoreError::Custom(format!("open {}: {e}", path.display())))?;

        let mut hdr_buf = [0u8; HISTORY_FILE_HEADER_LEN];
        read_exact_at(&file, 0, &mut hdr_buf)?;
        let header = HistoryFileHeader::decode(&hdr_buf)?;

        let mut footer_buf = [0u8; HISTORY_FILE_FOOTER_LEN];
        read_exact_at(
            &file,
            file_len - HISTORY_FILE_FOOTER_LEN as u64,
            &mut footer_buf,
        )?;
        if &footer_buf[48..56] != HISTORY_FILE_FOOTER_MAGIC {
            return Err(StoreError::Custom(format!(
                "{}: invalid HistoryFileV1 footer magic",
                path.display()
            )));
        }
        let directory_offset = u64::from_le_bytes(
            footer_buf[0..8]
                .try_into()
                .map_err(|_| StoreError::Custom("footer directory_offset slice".into()))?,
        );
        let directory_len = u64::from_le_bytes(
            footer_buf[8..16]
                .try_into()
                .map_err(|_| StoreError::Custom("footer directory_len slice".into()))?,
        );
        let expected_dir_sha = &footer_buf[16..48];
        let expected_dir_len = u64::from(header.chunk_count)
            .checked_mul(HISTORY_FILE_DIR_ENTRY_LEN as u64)
            .ok_or_else(|| StoreError::Custom("expected directory_len overflow".into()))?;
        if directory_len != expected_dir_len || directory_len > MAX_DIRECTORY_BYTES {
            return Err(StoreError::Custom(format!(
                "{}: directory_len {directory_len} does not match expected {expected_dir_len}",
                path.display()
            )));
        }
        let dir_end = directory_offset
            .checked_add(directory_len)
            .ok_or_else(|| StoreError::Custom("directory end overflow".into()))?;
        if directory_offset < HISTORY_FILE_HEADER_LEN as u64
            || dir_end != file_len - HISTORY_FILE_FOOTER_LEN as u64
        {
            return Err(StoreError::Custom(format!(
                "{}: directory [{directory_offset}..{dir_end}) does not abut footer at {}",
                path.display(),
                file_len - HISTORY_FILE_FOOTER_LEN as u64
            )));
        }

        let mut dir_bytes = vec![0u8; directory_len as usize];
        read_exact_at(&file, directory_offset, &mut dir_bytes)?;
        let actual_dir_sha = Sha256::digest(&dir_bytes);
        if actual_dir_sha.as_slice() != expected_dir_sha {
            return Err(StoreError::Custom(format!(
                "{}: chunk directory SHA-256 mismatch",
                path.display()
            )));
        }

        let mut directory = Vec::with_capacity(header.chunk_count as usize);
        let mut expected_block = header.first_block;
        let mut min_offset = HISTORY_FILE_HEADER_LEN as u64;
        for chunk in dir_bytes.as_chunks::<HISTORY_FILE_DIR_ENTRY_LEN>().0 {
            let entry = HistoryChunkDirEntry::decode(chunk)?;
            if entry.block_count == 0 || entry.block_count > header.chunk_blocks {
                return Err(StoreError::Custom(format!(
                    "{}: invalid chunk block_count {}",
                    path.display(),
                    entry.block_count
                )));
            }
            if entry.first_block != expected_block {
                return Err(StoreError::Custom(format!(
                    "{}: non-contiguous chunk start {} != expected {expected_block}",
                    path.display(),
                    entry.first_block
                )));
            }
            if entry.compressed_len as usize > MAX_FRAME_COMPRESSED_BYTES
                || entry.raw_len as usize > MAX_FRAME_RAW_BYTES
            {
                return Err(StoreError::Custom(format!(
                    "{}: chunk at block {} exceeds frame size bounds",
                    path.display(),
                    entry.first_block
                )));
            }
            let frame_end = entry
                .file_offset
                .checked_add(u64::from(entry.compressed_len))
                .ok_or_else(|| StoreError::Custom("chunk frame end overflow".into()))?;
            if entry.file_offset < min_offset || frame_end > directory_offset {
                return Err(StoreError::Custom(format!(
                    "{}: chunk frame [{}..{frame_end}) out of bounds [{min_offset}..{directory_offset})",
                    path.display(),
                    entry.file_offset
                )));
            }
            min_offset = frame_end;
            expected_block = expected_block
                .checked_add(u64::from(entry.block_count))
                .ok_or_else(|| StoreError::Custom("chunk block range overflow".into()))?;
            directory.push(entry);
        }
        let expected_last = expected_block
            .checked_sub(1)
            .ok_or_else(|| StoreError::Custom("empty block range".into()))?;
        if expected_last != header.last_block {
            return Err(StoreError::Custom(format!(
                "{}: directory ends at block {expected_last}, header claims {}",
                path.display(),
                header.last_block
            )));
        }

        Ok(Self {
            path: path.to_path_buf(),
            file: Arc::new(file),
            header,
            directory,
            directory_sha256: actual_dir_sha.into(),
            frame_cache,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn header(&self) -> &HistoryFileHeader {
        &self.header
    }

    pub fn directory(&self) -> &[HistoryChunkDirEntry] {
        &self.directory
    }

    pub fn contains_block(&self, number: BlockNumber) -> bool {
        number >= self.header.first_block && number <= self.header.last_block
    }

    fn locate_chunk(&self, number: BlockNumber) -> Option<(usize, usize)> {
        if !self.contains_block(number) {
            return None;
        }
        let idx = self
            .directory
            .partition_point(|entry| entry.first_block <= number)
            .checked_sub(1)?;
        let entry = self.directory.get(idx)?;
        let offset = usize::try_from(number.checked_sub(entry.first_block)?).ok()?;
        if offset < entry.block_count as usize {
            Some((idx, offset))
        } else {
            None
        }
    }

    fn read_and_decode_chunk(&self, chunk_idx: usize) -> Result<Arc<Vec<u8>>, StoreError> {
        let key = (self.directory_sha256, chunk_idx);
        if let Some(hit) = self.frame_cache.get(&key) {
            return Ok(hit);
        }
        let entry = self
            .directory
            .get(chunk_idx)
            .ok_or_else(|| StoreError::Custom(format!("chunk index {chunk_idx} out of range")))?;
        HistoryDecodeLimit::charge(entry.raw_len as usize)?;
        let frame = Arc::new(self.decompress_and_verify_entry(entry)?);
        self.frame_cache.insert(key, &frame);
        Ok(frame)
    }

    fn decompress_and_verify_entry(
        &self,
        entry: &HistoryChunkDirEntry,
    ) -> Result<Vec<u8>, StoreError> {
        #[cfg(any(test, feature = "testing"))]
        FRAMES_DECODED.set(FRAMES_DECODED.get() + 1);
        let mut compressed = vec![0u8; entry.compressed_len as usize];
        read_exact_at(&self.file, entry.file_offset, &mut compressed)?;
        let actual_sha = Sha256::digest(&compressed);
        if actual_sha.as_slice() != entry.frame_sha256 {
            return Err(StoreError::Custom(format!(
                "{}: frame SHA-256 mismatch at block {}",
                self.path.display(),
                entry.first_block
            )));
        }
        let raw = zstd::bulk::decompress(&compressed, entry.raw_len as usize).map_err(|e| {
            StoreError::Custom(format!(
                "{}: zstd decompress failed at block {}: {e}",
                self.path.display(),
                entry.first_block
            ))
        })?;
        if raw.len() != entry.raw_len as usize {
            return Err(StoreError::Custom(format!(
                "{}: decompressed frame len {} != expected {} at block {}",
                self.path.display(),
                raw.len(),
                entry.raw_len,
                entry.first_block
            )));
        }
        // Validate frame framing fail-closed before caching or returning.
        let _ = HistoryPackedFrame::parse(&raw, entry.block_count as usize)?;
        Ok(raw)
    }

    /// Reads the payload of canonical block `(number, expected_hash)`.
    ///
    /// - Returns `Ok(None)` if `number` is outside this file's range OR if the block hash
    ///   stored at `number` does not match `expected_hash` (preventing a non-canonical sibling
    ///   from ever receiving the canonical payload).
    /// - Returns `Err(_)` on any corruption, SHA-256 mismatch, Zstd error, or framing error.
    pub fn get_payload(
        &self,
        number: BlockNumber,
        expected_hash: BlockHash,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let Some((chunk_idx, offset)) = self.locate_chunk(number) else {
            return Ok(None);
        };
        let entry = &self.directory[chunk_idx];
        let raw = self.read_and_decode_chunk(chunk_idx)?;
        let frame = HistoryPackedFrame::parse(&raw, entry.block_count as usize)?;
        let Some((stored_hash, payload)) = frame.get(offset) else {
            return Err(StoreError::Custom(format!(
                "{}: missing offset {offset} for block {number}",
                self.path.display()
            )));
        };
        if stored_hash != expected_hash {
            return Ok(None);
        }
        Ok(Some(payload.to_vec()))
    }

    /// Reads the stored `(block_hash, payload)` at `number` regardless of expected hash
    /// (used by full-file cryptographic verifiers and offline index builders).
    pub fn get_entry_by_number(
        &self,
        number: BlockNumber,
    ) -> Result<Option<(BlockHash, Vec<u8>)>, StoreError> {
        let Some((chunk_idx, offset)) = self.locate_chunk(number) else {
            return Ok(None);
        };
        let entry = &self.directory[chunk_idx];
        let raw = self.read_and_decode_chunk(chunk_idx)?;
        let frame = HistoryPackedFrame::parse(&raw, entry.block_count as usize)?;
        let Some((stored_hash, payload)) = frame.get(offset) else {
            return Err(StoreError::Custom(format!(
                "{}: missing offset {offset} for block {number}",
                self.path.display()
            )));
        };
        Ok(Some((stored_hash, payload.to_vec())))
    }

    /// Verifies EVERY compressed frame in parallel (SHA-256 + Zstd decompress + exact raw_len
    /// + `HistoryPackedFrame` structural parse), about [`VERIFIED_RAW_BYTES`] of them at a time.
    pub fn verify_all_frames(&self) -> Result<u64, StoreError> {
        let mut blocks = 0;
        let mut frames = self.directory.as_slice();
        while !frames.is_empty() {
            let raw_lens = frames.iter().map(|entry| entry.raw_len);
            let (batch, rest) = frames.split_at(frames_within(raw_lens, VERIFIED_RAW_BYTES));
            blocks += batch
                .par_iter()
                .map(|entry| {
                    let _ = self.decompress_and_verify_entry(entry)?;
                    Ok(u64::from(entry.block_count))
                })
                .collect::<Result<Vec<u64>, StoreError>>()?
                .into_iter()
                .sum::<u64>();
            frames = rest;
        }
        Ok(blocks)
    }
}

/// How many of the first frames, of these decompressed lengths, take up to `budget` bytes in
/// all; at least one.
fn frames_within(raw_lens: impl Iterator<Item = u32>, budget: u64) -> usize {
    let mut total = 0u64;
    raw_lens
        .take_while(|&raw_len| {
            total = total.saturating_add(u64::from(raw_len));
            total <= budget
        })
        .count()
        .max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_are_verified_within_a_budget() {
        let within = |raw_lens: &[u32], budget| frames_within(raw_lens.iter().copied(), budget);
        assert_eq!(within(&[4, 4, 4], 8), 2);
        assert_eq!(within(&[4, 4, 4], 100), 3);
        assert_eq!(within(&[9, 1], 8), 1, "a frame over the budget goes alone");
        let largest = vec![MAX_FRAME_RAW_BYTES as u32; 64];
        assert_eq!(within(&largest, VERIFIED_RAW_BYTES), 4);
    }

    fn test_hash(n: u64) -> H256 {
        let mut b = [0u8; 32];
        b[24..32].copy_from_slice(&n.to_be_bytes());
        H256::from(b)
    }

    /// Writes `count` files of `frames` frames of one block each, whose bodies are all
    /// `body_len` bytes, and returns their paths.
    fn write_files(dir: &Path, count: u64, frames: u64, body_len: usize) -> Vec<PathBuf> {
        (0..count)
            .map(|file| {
                let path = dir.join(format!("segment-{file}.bodies"));
                let mut writer = HistoryFileWriter::create(
                    &path,
                    HistoryComponent::Bodies,
                    1,
                    test_hash(0),
                    1,
                    1,
                )
                .expect("create writer");
                for block in file * frames..(file + 1) * frames {
                    writer
                        .push_block(block, test_hash(block), body_of(block, body_len))
                        .expect("push");
                }
                writer.finish().expect("finish");
                path
            })
            .collect()
    }

    fn body_of(block: u64, len: usize) -> Vec<u8> {
        vec![u8::try_from(block % 251).expect("below 251"); len]
    }

    #[test]
    fn frames_of_all_files_together_stay_within_the_cache_size() {
        const FILES: u64 = 40;
        const FRAMES: u64 = 4;
        const BODY: usize = 1_000;
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = write_files(dir.path(), FILES, FRAMES, BODY);
        // Room for ten frames, out of the 160 there are.
        let frame_len = BODY + 3 + PACKED_FRAME_ENTRY_LEN;
        let max_bytes = 10 * frame_len + frame_len / 2;
        let cache = Arc::new(HistoryFrameCache::new(max_bytes));
        let readers: Vec<HistoryFileReader> = paths
            .iter()
            .map(|path| HistoryFileReader::open_with_cache(path, Arc::clone(&cache)).expect("open"))
            .collect();

        let mut peak = 0;
        for _ in 0..2 {
            for (file, reader) in (0u64..).zip(&readers) {
                for block in file * FRAMES..(file + 1) * FRAMES {
                    assert_eq!(
                        reader.get_payload(block, test_hash(block)).expect("read"),
                        Some(body_of(block, BODY))
                    );
                    let held = cache.cached_bytes();
                    assert!(held <= max_bytes, "{held} bytes cached, over {max_bytes}");
                    assert_eq!(
                        held,
                        cache
                            .frames()
                            .by_key
                            .iter()
                            .map(|(_, f)| f.len())
                            .sum::<usize>()
                    );
                    peak = peak.max(held);
                }
            }
        }
        // Full, not merely small: the limit is what stopped it.
        assert_eq!(peak, 10 * frame_len);
        // The last frame read is still there.
        let last = readers.last().expect("reader");
        assert!(
            cache
                .get(&(
                    last.directory_sha256,
                    usize::try_from(FRAMES).expect("fits") - 1
                ))
                .is_some()
        );
    }

    #[test]
    fn a_frame_larger_than_the_cache_is_read_but_not_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let small = write_files(dir.path(), 1, 2, 100);
        let large_dir = tempfile::tempdir().expect("tempdir");
        let large = write_files(large_dir.path(), 1, 1, 5_000);
        let cache = Arc::new(HistoryFrameCache::new(1_000));
        let open = |path: &Path| {
            HistoryFileReader::open_with_cache(path, Arc::clone(&cache)).expect("open")
        };
        open(&small[0]).get_payload(0, test_hash(0)).expect("read");
        let held = cache.cached_bytes();
        assert!(held > 0);

        let body = open(&large[0]).get_payload(0, test_hash(0)).expect("read");

        assert_eq!(body, Some(body_of(0, 5_000)));
        assert_eq!(
            cache.cached_bytes(),
            held,
            "the small frame was dropped for nothing"
        );
    }

    /// Under a limit, a thread SHALL decompress as many frames and bytes as it allows, the first
    /// frame whatever its size, and read cached ones freely; the limit SHALL end with its guard,
    /// back to the one around it.
    #[test]
    fn a_decode_limit_bounds_what_a_thread_decompresses() {
        let dir = tempfile::tempdir().expect("tempdir");
        let files = write_files(dir.path(), 1, 8, 1_000);
        let cache = Arc::new(HistoryFrameCache::new(1 << 20));
        let reader = HistoryFileReader::open_with_cache(&files[0], cache).expect("open");
        let read = |block: u64| reader.get_payload(block, test_hash(block));
        let refused =
            |block: u64| matches!(read(block), Err(StoreError::HistoryDecodeLimitReached));
        let decoded = frames_decoded_by_this_thread();
        {
            let _limit = HistoryDecodeLimit::new(2, usize::MAX);
            read(0).expect("first");
            read(1).expect("second");
            assert!(refused(2));
            read(0).expect("cached");
            {
                let _inner = HistoryDecodeLimit::new(1, 0);
                read(2).expect("a first frame larger than the limit");
                assert!(refused(3));
            }
            assert!(refused(3));
        }
        {
            let _limit = HistoryDecodeLimit::new(10, 2_500);
            read(3).expect("first");
            read(4).expect("second");
            assert!(refused(5), "a third passes 2,500 bytes");
        }
        assert_eq!(frames_decoded_by_this_thread() - decoded, 5);
        for block in 0..8 {
            read(block).expect("no limit");
        }
        std::thread::scope(|scope| {
            let _limit = HistoryDecodeLimit::new(0, 0);
            let other = scope.spawn(|| HistoryDecodeLimit::charge(1).is_ok());
            assert!(other.join().expect("thread"), "it is this thread's alone");
        });
    }

    #[test]
    fn frame_cache_size_is_read_from_a_number_of_bytes() {
        assert_eq!(
            parse_frame_cache_bytes(None),
            Ok(DEFAULT_HISTORY_FRAME_CACHE_BYTES)
        );
        assert_eq!(
            parse_frame_cache_bytes(Some(" ")),
            Ok(DEFAULT_HISTORY_FRAME_CACHE_BYTES)
        );
        assert_eq!(parse_frame_cache_bytes(Some(" 1048576 ")), Ok(1_048_576));
        assert_eq!(parse_frame_cache_bytes(Some("0")), Ok(0));
        assert_eq!(parse_frame_cache_bytes(Some("256MiB")), Err("256MiB"));
        assert_eq!(parse_frame_cache_bytes(Some("-1")), Err("-1"));
    }

    #[test]
    fn history_file_v1_roundtrip_non_aligned_partial_boundaries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("segment.bodies");
        let genesis = test_hash(0);

        // Deliberately non-64-aligned range: 15_537_394 ..= 15_537_530 (137 blocks = 64 + 64 + 9).
        let first = 15_537_394u64;
        let last = first + 136;
        let mut writer =
            HistoryFileWriter::create(&path, HistoryComponent::Bodies, 1, genesis, 64, 3)
                .expect("create writer");
        for blk in first..=last {
            let payload = format!("body-payload-for-block-{blk}").into_bytes();
            writer
                .push_block(blk, test_hash(blk), payload)
                .expect("push");
        }
        let summary = writer.finish().expect("finish");
        assert_eq!(summary.first_block, first);
        assert_eq!(summary.last_block, last);
        assert_eq!(summary.block_count, 137);
        assert_eq!(summary.chunk_count, 3);

        let reader = HistoryFileReader::open(&path).expect("open reader");
        assert_eq!(reader.header().component, HistoryComponent::Bodies);
        assert_eq!(reader.directory().len(), 3);
        assert_eq!(reader.directory()[0].block_count, 64);
        assert_eq!(reader.directory()[1].block_count, 64);
        assert_eq!(reader.directory()[2].block_count, 9);
        assert_eq!(reader.verify_all_frames().expect("verify all"), 137);

        for blk in first..=last {
            let expected = format!("body-payload-for-block-{blk}").into_bytes();
            assert_eq!(
                reader.get_payload(blk, test_hash(blk)).expect("read"),
                Some(expected)
            );
            // Non-canonical sibling hash at the same height MUST return None.
            assert_eq!(
                reader
                    .get_payload(blk, test_hash(blk ^ 0xffff))
                    .expect("sibling"),
                None
            );
        }
        assert_eq!(
            reader
                .get_payload(first - 1, test_hash(first - 1))
                .expect("below"),
            None
        );
        assert_eq!(
            reader
                .get_payload(last + 1, test_hash(last + 1))
                .expect("above"),
            None
        );
    }

    #[test]
    fn history_file_v1_rejects_bitflip_and_truncation_fail_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("segment.receipts");
        let mut writer =
            HistoryFileWriter::create(&path, HistoryComponent::Receipts, 1, test_hash(0), 16, 3)
                .expect("create");
        for blk in 100..=140u64 {
            // Empty receipts allowed (blocks with 0 txs).
            let payload = if blk % 3 == 0 {
                Vec::new()
            } else {
                vec![0xaa; 64]
            };
            writer
                .push_block(blk, test_hash(blk), payload)
                .expect("push");
        }
        let summary = writer.finish().expect("finish");

        // 1. Bitflip inside compressed frame 0 -> open succeeds (directory intact), read & verify
        // MUST fail specifically on `frame SHA-256 mismatch` before Zstd decompression.
        let corrupt_frame = dir.path().join("corrupt_frame.receipts");
        let mut bytes = fs::read(&path).expect("read");
        bytes[HISTORY_FILE_HEADER_LEN + 4] ^= 0x01;
        fs::write(&corrupt_frame, &bytes).expect("write");
        let r = HistoryFileReader::open(&corrupt_frame).expect("open");
        let err = r
            .get_payload(100, test_hash(100))
            .expect_err("bitflip must fail closed")
            .to_string();
        assert!(
            err.contains("frame SHA-256 mismatch"),
            "expected frame SHA-256 mismatch, got: {err}"
        );
        let verr = r
            .verify_all_frames()
            .expect_err("verify_all_frames must fail closed")
            .to_string();
        assert!(
            verr.contains("frame SHA-256 mismatch"),
            "expected frame SHA-256 mismatch in verify_all_frames, got: {verr}"
        );

        // 1b. Forged valid Zstd frame of identical compressed & raw lengths (swapping 0xaa -> 0xbb)
        // would silently pass Zstd decompression + HistoryPackedFrame::parse if frame_sha256 were
        // omitted — MUST be caught by frame SHA-256 verification.
        let forged_src = dir.path().join("forged_src.receipts");
        let mut fw = HistoryFileWriter::create(
            &forged_src,
            HistoryComponent::Receipts,
            1,
            test_hash(0),
            16,
            3,
        )
        .expect("create forged");
        for blk in 100..=140u64 {
            let payload = if blk % 3 == 0 {
                Vec::new()
            } else {
                vec![0xbb; 64]
            };
            fw.push_block(blk, test_hash(blk), payload)
                .expect("push forged");
        }
        fw.finish().expect("finish forged");
        let orig_reader = HistoryFileReader::open(&path).expect("open orig");
        let forged_reader = HistoryFileReader::open(&forged_src).expect("open forged");
        let e0 = &orig_reader.directory()[0];
        let f0 = &forged_reader.directory()[0];
        assert_eq!(e0.compressed_len, f0.compressed_len);
        assert_eq!(e0.raw_len, f0.raw_len);
        let forged_bytes = fs::read(&forged_src).expect("read forged");
        let mut spliced = fs::read(&path).expect("read orig");
        let off = e0.file_offset as usize;
        let len = e0.compressed_len as usize;
        spliced[off..off + len].copy_from_slice(&forged_bytes[off..off + len]);
        let spliced_path = dir.path().join("spliced_valid_zstd.receipts");
        fs::write(&spliced_path, &spliced).expect("write spliced");
        let sr = HistoryFileReader::open(&spliced_path).expect("open spliced");
        let serr = sr
            .get_payload(101, test_hash(101))
            .expect_err("forged valid Zstd frame must fail frame SHA-256")
            .to_string();
        assert!(
            serr.contains("frame SHA-256 mismatch"),
            "expected frame SHA-256 mismatch on forged Zstd frame, got: {serr}"
        );

        // 2. Bitflip inside directory -> open fails closed!
        let corrupt_dir = dir.path().join("corrupt_dir.receipts");
        let mut bytes = fs::read(&path).expect("read");
        let dir_pos = bytes.len() - HISTORY_FILE_FOOTER_LEN - 10;
        bytes[dir_pos] ^= 0x80;
        fs::write(&corrupt_dir, &bytes).expect("write");
        assert!(HistoryFileReader::open(&corrupt_dir).is_err());

        // 3. Truncation -> open fails closed!
        let truncated = dir.path().join("truncated.receipts");
        let bytes = fs::read(&path).expect("read");
        fs::write(&truncated, &bytes[..bytes.len() - 4]).expect("write");
        assert!(HistoryFileReader::open(&truncated).is_err());

        // 4. Symlink refusal on Unix.
        #[cfg(unix)]
        {
            let link = dir.path().join("link.receipts");
            std::os::unix::fs::symlink(&path, &link).expect("symlink");
            assert!(HistoryFileReader::open(&link).is_err());
        }

        // Verify original file SHA-256 matches reported summary.
        let disk_sha: [u8; 32] = Sha256::digest(fs::read(&path).expect("read")).into();
        assert_eq!(disk_sha, summary.file_sha256);
    }

    #[test]
    fn history_file_v1_rejects_non_contiguous_blocks_on_write() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("gap.bodies");
        let mut writer =
            HistoryFileWriter::create(&path, HistoryComponent::Bodies, 1, test_hash(0), 64, 3)
                .expect("create");
        writer
            .push_block(10, test_hash(10), vec![1])
            .expect("push 10");
        assert!(writer.push_block(12, test_hash(12), vec![2]).is_err());
    }
}
