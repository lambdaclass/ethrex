#![forbid(unsafe_code)]

//! Disk-backed immutable Sorted String Table (`idx-NNNNNN.sst`) index for
//! [`EthrexDbChainHistory`](crate::backend::pure_rust_history::EthrexDbChainHistory)
//! (Wave A Stage 3a of RocksDB removal).
//!
//! Replaces the unbounded in-memory `BTreeMap` table index and 512 MiB `manifest.bin` ceiling
//! with compact, CRC32C-verified, block-indexed `.sst` files + Bloom filters + a strictly
//! byte-bounded LRU block cache, using zero `unsafe` code and zero new external crates.
//!
//! ## On-Disk SST Layout (`<datadir>/chain_history/idx-NNNNNN.sst`)
//! ```text
//! +---------------------------------------------------------------+
//! | Data Block 0: [ (klen u32 | key | tag u8 | val_or_loc)* | crc ]|  (~16 KiB target)
//! | Data Block 1: [ ... | crc32c u32 ]                             |
//! | ...                                                            |
//! +---------------------------------------------------------------+
//! | Bloom Filter: [ bitset bytes | bloom_crc32c u32 ]              |  (10 bits/key, k=7)
//! +---------------------------------------------------------------+
//! | Sparse Block Index: [ (klen u32 | first_key | off u64 | len u32)* | index_crc32c u32 ]
//! +---------------------------------------------------------------+
//! | Fixed 80-Byte Footer:                                          |
//! |   magic("EDBI", 4) | version(1, u32) | sst_id(u64) |           |
//! |   table_id(u32) | flags(u32) | entry_count(u64) |              |
//! |   data_end_offset(u64) | bloom_offset(u64) | bloom_len(u32) |  |
//! |   bloom_hash_k(u32) | index_offset(u64) | index_len(u32) |     |
//! |   block_count(u32) | reserved(12) | footer_crc32c(u32)         |
//! +---------------------------------------------------------------+
//! ```

use std::cmp::{Ordering as CmpOrdering, Reverse};
use std::collections::{BTreeMap, BinaryHeap};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, RwLock};

use lru::LruCache;
use rustc_hash::FxHashMap;

use crate::backend::pure_rust_history::{
    HistoryDirHandle, INLINE_VALUE_THRESHOLD, MAX_RECORD_VALUE_BYTES, StoredEntry, ValueLoc,
    crc32c, crc32c_update, pread_exact_at,
};
use crate::error::StoreError;

pub(crate) const SST_MAGIC: [u8; 4] = *b"EDBI";
pub(crate) const SST_VERSION: u32 = 1;
pub(crate) const SST_FOOTER_LEN: usize = 80;
pub(crate) const SST_FLAG_HAS_TOMBSTONES: u32 = 1 << 0;

/// Target uncompressed data-block size (16 KiB).
pub(crate) const SST_BLOCK_TARGET_BYTES: usize = 16 * 1024;
/// Target chunk size when streaming base-level compaction into non-overlapping SSTs (64 MiB).
pub(crate) const SST_TARGET_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Hard safety cap on any single decoded SST data block (64 MiB + framing).
const MAX_SST_BLOCK_BYTES: usize = 68 * 1024 * 1024;
/// Hard safety cap on a single SST Bloom filter (16 MiB).
const MAX_SST_BLOOM_BYTES: usize = 16 * 1024 * 1024;
/// Hard safety cap on a single SST sparse block index (64 MiB).
const MAX_SST_INDEX_BYTES: usize = 64 * 1024 * 1024;

/// Default byte budget for the decoded SST data-block LRU cache (16 MiB).
pub(crate) const DEFAULT_SST_BLOCK_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_SST_BLOCK_CACHE_ENTRIES: usize = 4_096;
/// Upper cap for open read-only SST file descriptors.
const MAX_OPEN_SST_FDS: usize = 64;
/// Upper cap for cached loaded SST metadata (sparse index + Bloom filter).
const MAX_LOADED_SST_METAS: usize = 256;

const SST_ENTRY_TAG_INLINE: u8 = 1;
const SST_ENTRY_TAG_SEGMENT: u8 = 2;
const SST_ENTRY_TAG_TOMBSTONE: u8 = 3;

/// Canonical zero-padded SST index filename (`idx-000001.sst`).
pub(crate) fn sst_filename(id: u64) -> String {
    format!("idx-{id:06}.sst")
}

/// Entry stored inside an immutable SST file or in-memory memtable.
pub(super) type SstKeyEntry = (Box<[u8]>, SstEntry);
pub(super) type SstFileIdentity = Option<(u64, u64)>;
pub(super) type WrittenSstBatch = (Vec<(SstMeta, SstFileIdentity)>, Vec<String>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SstEntry {
    Inline(Box<[u8]>),
    Segment(ValueLoc),
    Tombstone,
}

impl SstEntry {
    pub(super) fn into_stored(self) -> Option<StoredEntry> {
        match self {
            Self::Inline(b) => Some(StoredEntry::Inline(b)),
            Self::Segment(loc) => Some(StoredEntry::Segment(loc)),
            Self::Tombstone => None,
        }
    }

    pub(super) fn encoded_len(&self) -> usize {
        match self {
            Self::Inline(b) => 1 + 4 + b.len(),
            Self::Segment(_) => 1 + 4 + 8 + 4 + 4,
            Self::Tombstone => 1,
        }
    }
}

/// Compact metadata describing one immutable `idx-NNNNNN.sst` file, persisted in `manifest.bin` v3.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SstMeta {
    pub(crate) sst_id: u64,
    pub(crate) table_id: u8,
    pub(crate) file_len: u64,
    pub(crate) footer_crc32c: u32,
    pub(crate) entry_count: u64,
    pub(crate) has_tombstones: bool,
    pub(crate) min_key: Box<[u8]>,
    pub(crate) max_key: Box<[u8]>,
    /// Exact maximum byte offset referenced in each `seg-NNNNNN.dat` by entries inside this SST.
    /// Allows O(#SSTs) segment GC and extent verification with zero SST disk reads.
    pub(crate) seg_extents: BTreeMap<u32, u64>,
}

impl SstMeta {
    /// Exact serialized byte contribution of this descriptor inside `manifest.bin` v3.
    pub(crate) fn serialized_bytes(&self) -> u64 {
        // sst_id(8) + table_id(1) + file_len(8) + footer_crc32c(4) + entry_count(8)
        // + has_tombstones(1) + min_key(4+len) + max_key(4+len)
        // + seg_extents_count(4) + seg_extents*(4+8)
        8 + 1
            + 8
            + 4
            + 8
            + 1
            + 4
            + (self.min_key.len() as u64)
            + 4
            + (self.max_key.len() as u64)
            + 4
            + (self.seg_extents.len() as u64) * 12
    }

    pub(crate) fn encode<F>(&self, mut write: F) -> Result<(), StoreError>
    where
        F: FnMut(&[u8]) -> Result<(), StoreError>,
    {
        write(&self.sst_id.to_le_bytes())?;
        write(&[self.table_id])?;
        write(&self.file_len.to_le_bytes())?;
        write(&self.footer_crc32c.to_le_bytes())?;
        write(&self.entry_count.to_le_bytes())?;
        write(&[u8::from(self.has_tombstones)])?;
        let min_len = u32::try_from(self.min_key.len())
            .map_err(|_| StoreError::Custom("SST min_key exceeds u32::MAX".to_string()))?;
        write(&min_len.to_le_bytes())?;
        write(&self.min_key)?;
        let max_len = u32::try_from(self.max_key.len())
            .map_err(|_| StoreError::Custom("SST max_key exceeds u32::MAX".to_string()))?;
        write(&max_len.to_le_bytes())?;
        write(&self.max_key)?;
        let seg_count = u32::try_from(self.seg_extents.len()).map_err(|_| {
            StoreError::Custom("SST seg_extents count exceeds u32::MAX".to_string())
        })?;
        write(&seg_count.to_le_bytes())?;
        for (&seg_id, &max_end) in &self.seg_extents {
            write(&seg_id.to_le_bytes())?;
            write(&max_end.to_le_bytes())?;
        }
        Ok(())
    }

    pub(crate) fn decode(bytes: &mut &[u8]) -> Result<Self, StoreError> {
        let sst_id = read_u64(bytes)?;
        let table_id = read_u8(bytes)?;
        let file_len = read_u64(bytes)?;
        let footer_crc32c = read_u32(bytes)?;
        let entry_count = read_u64(bytes)?;
        let has_tombstones = match read_u8(bytes)? {
            0 => false,
            1 => true,
            other => {
                return Err(StoreError::Custom(format!(
                    "corrupt manifest SST meta: invalid has_tombstones byte {other}"
                )));
            }
        };
        let min_len = read_u32(bytes)? as usize;
        let min_key: Box<[u8]> = read_slice(bytes, min_len)?.into();
        let max_len = read_u32(bytes)? as usize;
        let max_key: Box<[u8]> = read_slice(bytes, max_len)?.into();
        if entry_count == 0 || min_key > max_key {
            return Err(StoreError::Custom(format!(
                "corrupt manifest SST meta for idx-{sst_id:06}.sst: invalid entry_count or key bounds"
            )));
        }
        let seg_count = read_u32(bytes)? as usize;
        let mut seg_extents = BTreeMap::new();
        for _ in 0..seg_count {
            let seg_id = read_u32(bytes)?;
            let max_end = read_u64(bytes)?;
            seg_extents.insert(seg_id, max_end);
        }
        Ok(Self {
            sst_id,
            table_id,
            file_len,
            footer_crc32c,
            entry_count,
            has_tombstones,
            min_key,
            max_key,
            seg_extents,
        })
    }

    #[inline]
    pub(crate) fn may_contain_key_range(&self, key: &[u8]) -> bool {
        key >= self.min_key.as_ref() && key <= self.max_key.as_ref()
    }
}

/// Decoded fixed 80-byte SST footer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SstFooter {
    pub(crate) sst_id: u64,
    pub(crate) table_id: u32,
    pub(crate) flags: u32,
    pub(crate) entry_count: u64,
    pub(crate) data_end_offset: u64,
    pub(crate) bloom_offset: u64,
    pub(crate) bloom_len: u32,
    pub(crate) bloom_hash_k: u32,
    pub(crate) index_offset: u64,
    pub(crate) index_len: u32,
    pub(crate) block_count: u32,
    pub(crate) footer_crc32c: u32,
}

impl SstFooter {
    fn encode(&self) -> [u8; SST_FOOTER_LEN] {
        let mut buf = [0u8; SST_FOOTER_LEN];
        buf[0..4].copy_from_slice(&SST_MAGIC);
        buf[4..8].copy_from_slice(&SST_VERSION.to_le_bytes());
        buf[8..16].copy_from_slice(&self.sst_id.to_le_bytes());
        buf[16..20].copy_from_slice(&self.table_id.to_le_bytes());
        buf[20..24].copy_from_slice(&self.flags.to_le_bytes());
        buf[24..32].copy_from_slice(&self.entry_count.to_le_bytes());
        buf[32..40].copy_from_slice(&self.data_end_offset.to_le_bytes());
        buf[40..48].copy_from_slice(&self.bloom_offset.to_le_bytes());
        buf[48..52].copy_from_slice(&self.bloom_len.to_le_bytes());
        buf[52..56].copy_from_slice(&self.bloom_hash_k.to_le_bytes());
        buf[56..64].copy_from_slice(&self.index_offset.to_le_bytes());
        buf[64..68].copy_from_slice(&self.index_len.to_le_bytes());
        buf[68..72].copy_from_slice(&self.block_count.to_le_bytes());
        // bytes 72..76 reserved (0)
        let crc = crc32c(&buf[0..76]);
        buf[76..80].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    fn decode(buf: &[u8; SST_FOOTER_LEN], file_len: u64) -> Result<Self, StoreError> {
        let stored_crc = u32::from_le_bytes([buf[76], buf[77], buf[78], buf[79]]);
        let actual_crc = crc32c(&buf[0..76]);
        if stored_crc != actual_crc {
            return Err(StoreError::Custom(format!(
                "corrupt SST footer: CRC32C mismatch (expected {stored_crc:#010x}, got {actual_crc:#010x})"
            )));
        }
        if buf[0..4] != SST_MAGIC {
            return Err(StoreError::Custom(
                "corrupt SST footer: bad magic".to_string(),
            ));
        }
        let version = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
        if version != SST_VERSION {
            return Err(StoreError::Custom(format!(
                "unsupported SST version {version}"
            )));
        }
        let sst_id = u64::from_le_bytes([
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
        ]);
        let table_id = u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]);
        let flags = u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]);
        let entry_count = u64::from_le_bytes([
            buf[24], buf[25], buf[26], buf[27], buf[28], buf[29], buf[30], buf[31],
        ]);
        let data_end_offset = u64::from_le_bytes([
            buf[32], buf[33], buf[34], buf[35], buf[36], buf[37], buf[38], buf[39],
        ]);
        let bloom_offset = u64::from_le_bytes([
            buf[40], buf[41], buf[42], buf[43], buf[44], buf[45], buf[46], buf[47],
        ]);
        let bloom_len = u32::from_le_bytes([buf[48], buf[49], buf[50], buf[51]]);
        let bloom_hash_k = u32::from_le_bytes([buf[52], buf[53], buf[54], buf[55]]);
        let index_offset = u64::from_le_bytes([
            buf[56], buf[57], buf[58], buf[59], buf[60], buf[61], buf[62], buf[63],
        ]);
        let index_len = u32::from_le_bytes([buf[64], buf[65], buf[66], buf[67]]);
        let block_count = u32::from_le_bytes([buf[68], buf[69], buf[70], buf[71]]);

        if bloom_offset != data_end_offset {
            return Err(StoreError::Custom(format!(
                "corrupt SST idx-{sst_id:06}.sst: bloom_offset ({bloom_offset}) != data_end_offset ({data_end_offset})"
            )));
        }
        let bloom_end = bloom_offset
            .checked_add(u64::from(bloom_len))
            .ok_or_else(|| StoreError::Custom("SST bloom_end overflow".to_string()))?;
        if bloom_end != index_offset {
            return Err(StoreError::Custom(format!(
                "corrupt SST idx-{sst_id:06}.sst: index_offset ({index_offset}) != bloom_end ({bloom_end})"
            )));
        }
        let expected_file_len = index_offset
            .checked_add(u64::from(index_len))
            .and_then(|v| v.checked_add(SST_FOOTER_LEN as u64))
            .ok_or_else(|| StoreError::Custom("SST file_len overflow".to_string()))?;
        if expected_file_len != file_len {
            return Err(StoreError::Custom(format!(
                "corrupt SST idx-{sst_id:06}.sst: footer implies len {expected_file_len}, actual {file_len}"
            )));
        }
        if bloom_len as usize > MAX_SST_BLOOM_BYTES + 4 {
            return Err(StoreError::Custom(format!(
                "corrupt SST idx-{sst_id:06}.sst: bloom_len {bloom_len} exceeds cap"
            )));
        }
        if index_len as usize > MAX_SST_INDEX_BYTES + 4 || index_len < 4 {
            return Err(StoreError::Custom(format!(
                "corrupt SST idx-{sst_id:06}.sst: index_len {index_len} invalid"
            )));
        }
        if entry_count == 0 || block_count == 0 {
            return Err(StoreError::Custom(format!(
                "corrupt SST idx-{sst_id:06}.sst: empty SST not permitted"
            )));
        }
        Ok(Self {
            sst_id,
            table_id,
            flags,
            entry_count,
            data_end_offset,
            bloom_offset,
            bloom_len,
            bloom_hash_k,
            index_offset,
            index_len,
            block_count,
            footer_crc32c: stored_crc,
        })
    }
}

/// Fast O(1) footer-only integrity check against a manifest's [`SstMeta`] (single 80-byte pread).
pub(crate) fn verify_sst_file_footer(file: &File, meta: &SstMeta) -> Result<SstFooter, StoreError> {
    let actual_len = file
        .metadata()
        .map_err(|e| StoreError::Custom(format!("failed fstat idx-{:06}.sst: {e}", meta.sst_id)))?
        .len();
    if actual_len != meta.file_len || actual_len < SST_FOOTER_LEN as u64 {
        return Err(StoreError::Custom(format!(
            "corrupt SST idx-{:06}.sst: length {actual_len} != expected {}",
            meta.sst_id, meta.file_len
        )));
    }
    let mut footer_bytes = [0u8; SST_FOOTER_LEN];
    pread_exact_at(
        file,
        actual_len - (SST_FOOTER_LEN as u64),
        &mut footer_bytes,
    )
    .map_err(|e| {
        StoreError::Custom(format!(
            "failed reading footer of idx-{:06}.sst: {e}",
            meta.sst_id
        ))
    })?;
    let footer = SstFooter::decode(&footer_bytes, actual_len)?;
    if footer.sst_id != meta.sst_id
        || footer.table_id != u32::from(meta.table_id)
        || footer.entry_count != meta.entry_count
        || footer.footer_crc32c != meta.footer_crc32c
        || ((footer.flags & SST_FLAG_HAS_TOMBSTONES) != 0) != meta.has_tombstones
    {
        return Err(StoreError::Custom(format!(
            "corrupt SST idx-{:06}.sst: footer metadata mismatch against manifest",
            meta.sst_id
        )));
    }
    Ok(footer)
}

#[inline]
fn bloom_pair_hash(key: &[u8]) -> (u32, u32) {
    let h1 = crc32c(key);
    let h2 = crc32c_update(0x9e37_79b9, key) | 1;
    (h1, h2)
}

/// Simple pure-Rust Bloom filter using Kirsch-Mitzenmacher double hashing (`k = 7`, 10 bits/key).
#[derive(Clone, Debug)]
struct BloomFilter {
    bits: Box<[u8]>,
    hash_k: u32,
}

impl BloomFilter {
    fn build(hashes: &[(u32, u32)]) -> (Vec<u8>, u32) {
        if hashes.is_empty() {
            return (Vec::new(), 0);
        }
        let target_bits = hashes.len().saturating_mul(10).max(512);
        let byte_len = target_bits.div_ceil(8).min(MAX_SST_BLOOM_BYTES);
        let num_bits = (byte_len * 8) as u64;
        let hash_k: u32 = 7;
        let mut bits = vec![0u8; byte_len];
        for &(h1, h2) in hashes {
            let mut h = u64::from(h1);
            let step = u64::from(h2);
            for _ in 0..hash_k {
                let bit_idx = (h % num_bits) as usize;
                bits[bit_idx >> 3] |= 1u8 << (bit_idx & 7);
                h = h.wrapping_add(step);
            }
        }
        (bits, hash_k)
    }

    #[inline]
    fn may_contain(&self, key: &[u8]) -> bool {
        if self.bits.is_empty() || self.hash_k == 0 {
            return true;
        }
        let num_bits = (self.bits.len() * 8) as u64;
        let (h1, h2) = bloom_pair_hash(key);
        let mut h = u64::from(h1);
        let step = u64::from(h2);
        for _ in 0..self.hash_k {
            let bit_idx = (h % num_bits) as usize;
            if (self.bits[bit_idx >> 3] & (1u8 << (bit_idx & 7))) == 0 {
                return false;
            }
            h = h.wrapping_add(step);
        }
        true
    }
}

#[derive(Clone, Debug)]
struct BlockIndexEntry {
    first_key: Box<[u8]>,
    offset: u64,
    len: u32,
}

/// Streaming writer for a single immutable `idx-NNNNNN.sst` file.
pub(crate) struct SstWriter {
    sst_id: u64,
    table_id: u8,
    writer: BufWriter<File>,
    file_offset: u64,
    block_buf: Vec<u8>,
    block_first_key: Option<Box<[u8]>>,
    sparse_index: Vec<BlockIndexEntry>,
    bloom_hashes: Vec<(u32, u32)>,
    entry_count: u64,
    has_tombstones: bool,
    min_key: Option<Box<[u8]>>,
    max_key: Option<Box<[u8]>>,
    seg_extents: BTreeMap<u32, u64>,
}

impl SstWriter {
    pub(super) fn create(
        history_dir: &HistoryDirHandle,
        sst_id: u64,
        table_id: u8,
    ) -> Result<Self, StoreError> {
        let name = sst_filename(sst_id);
        let file = history_dir.create_new_rw(&name)?;
        Ok(Self {
            sst_id,
            table_id,
            writer: BufWriter::with_capacity(256 * 1024, file),
            file_offset: 0,
            block_buf: Vec::with_capacity(SST_BLOCK_TARGET_BYTES + 256),
            block_first_key: None,
            sparse_index: Vec::new(),
            bloom_hashes: Vec::new(),
            entry_count: 0,
            has_tombstones: false,
            min_key: None,
            max_key: None,
            seg_extents: BTreeMap::new(),
        })
    }

    pub(crate) fn approximate_bytes_written(&self) -> u64 {
        self.file_offset.saturating_add(self.block_buf.len() as u64)
    }

    pub(crate) fn entry_count(&self) -> u64 {
        self.entry_count
    }

    /// Appends one key-entry pair. Keys MUST be strictly ascending.
    pub(super) fn add(&mut self, key: &[u8], entry: &SstEntry) -> Result<(), StoreError> {
        if let Some(ref prev) = self.max_key
            && key <= prev.as_ref()
        {
            return Err(StoreError::Custom(format!(
                "internal SST error: non-ascending key in idx-{:06}.sst",
                self.sst_id
            )));
        }
        let klen = u32::try_from(key.len())
            .map_err(|_| StoreError::Custom("SST key exceeds u32::MAX".to_string()))?;
        match entry {
            SstEntry::Inline(v) => {
                if v.len() > INLINE_VALUE_THRESHOLD {
                    return Err(StoreError::Custom(format!(
                        "SST inline value length {} exceeds {INLINE_VALUE_THRESHOLD}",
                        v.len()
                    )));
                }
            }
            SstEntry::Segment(loc) => {
                let end = loc.record_end().ok_or_else(|| {
                    StoreError::Custom(format!(
                        "SST segment offset overflow in seg-{:06}.dat",
                        loc.seg_id
                    ))
                })?;
                let slot = self.seg_extents.entry(loc.seg_id).or_insert(0);
                if end > *slot {
                    *slot = end;
                }
            }
            SstEntry::Tombstone => {
                self.has_tombstones = true;
            }
        }

        if !self.block_buf.is_empty()
            && self
                .block_buf
                .len()
                .saturating_add(4 + key.len() + entry.encoded_len())
                > SST_BLOCK_TARGET_BYTES
        {
            self.flush_block()?;
        }

        if self.block_first_key.is_none() {
            self.block_first_key = Some(key.into());
        }
        if self.min_key.is_none() {
            self.min_key = Some(key.into());
        }
        self.max_key = Some(key.into());

        self.block_buf.extend_from_slice(&klen.to_le_bytes());
        self.block_buf.extend_from_slice(key);
        match entry {
            SstEntry::Inline(v) => {
                let vlen = u32::try_from(v.len()).map_err(|_| {
                    StoreError::Custom("SST inline value exceeds u32::MAX".to_string())
                })?;
                self.block_buf.push(SST_ENTRY_TAG_INLINE);
                self.block_buf.extend_from_slice(&vlen.to_le_bytes());
                self.block_buf.extend_from_slice(v);
            }
            SstEntry::Segment(loc) => {
                self.block_buf.push(SST_ENTRY_TAG_SEGMENT);
                self.block_buf.extend_from_slice(&loc.seg_id.to_le_bytes());
                self.block_buf.extend_from_slice(&loc.offset.to_le_bytes());
                self.block_buf.extend_from_slice(&loc.len.to_le_bytes());
                self.block_buf.extend_from_slice(&loc.crc32c.to_le_bytes());
            }
            SstEntry::Tombstone => {
                self.block_buf.push(SST_ENTRY_TAG_TOMBSTONE);
            }
        }

        self.bloom_hashes.push(bloom_pair_hash(key));
        self.entry_count = self
            .entry_count
            .checked_add(1)
            .ok_or_else(|| StoreError::Custom("SST entry_count overflow".to_string()))?;
        Ok(())
    }

    fn flush_block(&mut self) -> Result<(), StoreError> {
        if self.block_buf.is_empty() {
            return Ok(());
        }
        let first_key = self
            .block_first_key
            .take()
            .ok_or_else(|| StoreError::Custom("SST block missing first_key".to_string()))?;
        let crc = crc32c(&self.block_buf);
        let block_offset = self.file_offset;
        let block_len = u32::try_from(self.block_buf.len() + 4)
            .map_err(|_| StoreError::Custom("SST block length exceeds u32::MAX".to_string()))?;

        self.writer
            .write_all(&self.block_buf)
            .and_then(|()| self.writer.write_all(&crc.to_le_bytes()))
            .map_err(|e| {
                StoreError::Custom(format!(
                    "failed writing data block to idx-{:06}.sst: {e}",
                    self.sst_id
                ))
            })?;
        self.file_offset = self
            .file_offset
            .checked_add(u64::from(block_len))
            .ok_or_else(|| StoreError::Custom("SST file offset overflow".to_string()))?;
        self.sparse_index.push(BlockIndexEntry {
            first_key,
            offset: block_offset,
            len: block_len,
        });
        self.block_buf.clear();
        Ok(())
    }

    /// Finalizes, fsyncs, and returns `(SstMeta, open File, unix (dev, ino))`.
    pub(super) fn finish(mut self) -> Result<(SstMeta, File, SstFileIdentity), StoreError> {
        if self.entry_count == 0 {
            return Err(StoreError::Custom(format!(
                "refusing to finalize empty SST idx-{:06}.sst",
                self.sst_id
            )));
        }
        self.flush_block()?;
        let data_end_offset = self.file_offset;

        // 1. Bloom filter + CRC32C.
        let bloom_offset = self.file_offset;
        let (bloom_bits, bloom_hash_k) = BloomFilter::build(&self.bloom_hashes);
        let bloom_len: u32 = if bloom_bits.is_empty() {
            0
        } else {
            let bloom_crc = crc32c(&bloom_bits);
            self.writer
                .write_all(&bloom_bits)
                .and_then(|()| self.writer.write_all(&bloom_crc.to_le_bytes()))
                .map_err(|e| {
                    StoreError::Custom(format!(
                        "failed writing bloom filter to idx-{:06}.sst: {e}",
                        self.sst_id
                    ))
                })?;
            let blen = u32::try_from(bloom_bits.len() + 4)
                .map_err(|_| StoreError::Custom("SST bloom_len exceeds u32::MAX".to_string()))?;
            self.file_offset = self
                .file_offset
                .checked_add(u64::from(blen))
                .ok_or_else(|| StoreError::Custom("SST file offset overflow".to_string()))?;
            blen
        };

        // 2. Sparse block index + CRC32C.
        let index_offset = self.file_offset;
        let mut index_buf = Vec::with_capacity(self.sparse_index.len() * 48);
        for entry in &self.sparse_index {
            let klen = u32::try_from(entry.first_key.len())
                .map_err(|_| StoreError::Custom("SST index key exceeds u32::MAX".to_string()))?;
            index_buf.extend_from_slice(&klen.to_le_bytes());
            index_buf.extend_from_slice(&entry.first_key);
            index_buf.extend_from_slice(&entry.offset.to_le_bytes());
            index_buf.extend_from_slice(&entry.len.to_le_bytes());
        }
        if index_buf.len() > MAX_SST_INDEX_BYTES {
            return Err(StoreError::Custom(format!(
                "SST sparse index ({} bytes) exceeds MAX_SST_INDEX_BYTES",
                index_buf.len()
            )));
        }
        let index_crc = crc32c(&index_buf);
        self.writer
            .write_all(&index_buf)
            .and_then(|()| self.writer.write_all(&index_crc.to_le_bytes()))
            .map_err(|e| {
                StoreError::Custom(format!(
                    "failed writing sparse index to idx-{:06}.sst: {e}",
                    self.sst_id
                ))
            })?;
        let index_len = u32::try_from(index_buf.len() + 4)
            .map_err(|_| StoreError::Custom("SST index_len exceeds u32::MAX".to_string()))?;
        self.file_offset = self
            .file_offset
            .checked_add(u64::from(index_len))
            .ok_or_else(|| StoreError::Custom("SST file offset overflow".to_string()))?;

        // 3. Fixed 80-byte Footer.
        let flags = if self.has_tombstones {
            SST_FLAG_HAS_TOMBSTONES
        } else {
            0
        };
        let block_count = u32::try_from(self.sparse_index.len())
            .map_err(|_| StoreError::Custom("SST block_count exceeds u32::MAX".to_string()))?;
        let footer = SstFooter {
            sst_id: self.sst_id,
            table_id: u32::from(self.table_id),
            flags,
            entry_count: self.entry_count,
            data_end_offset,
            bloom_offset,
            bloom_len,
            bloom_hash_k,
            index_offset,
            index_len,
            block_count,
            footer_crc32c: 0,
        };
        let footer_bytes = footer.encode();
        let footer_crc32c = u32::from_le_bytes([
            footer_bytes[76],
            footer_bytes[77],
            footer_bytes[78],
            footer_bytes[79],
        ]);
        self.writer.write_all(&footer_bytes).map_err(|e| {
            StoreError::Custom(format!(
                "failed writing footer to idx-{:06}.sst: {e}",
                self.sst_id
            ))
        })?;
        self.file_offset = self
            .file_offset
            .checked_add(SST_FOOTER_LEN as u64)
            .ok_or_else(|| StoreError::Custom("SST file offset overflow".to_string()))?;

        let file = self.writer.into_inner().map_err(|e| {
            StoreError::Custom(format!("failed flushing idx-{:06}.sst: {e}", self.sst_id))
        })?;
        file.sync_all().map_err(|e| {
            StoreError::Custom(format!("failed fsyncing idx-{:06}.sst: {e}", self.sst_id))
        })?;
        let fmeta = file.metadata().map_err(|e| {
            StoreError::Custom(format!("failed fstat idx-{:06}.sst: {e}", self.sst_id))
        })?;
        if fmeta.len() != self.file_offset {
            return Err(StoreError::Custom(format!(
                "SST idx-{:06}.sst length {} != expected {}",
                self.sst_id,
                fmeta.len(),
                self.file_offset
            )));
        }
        #[cfg(unix)]
        let file_id = {
            use std::os::unix::fs::MetadataExt;
            Some((fmeta.dev(), fmeta.ino()))
        };
        #[cfg(not(unix))]
        let file_id = None;

        let sst_meta = SstMeta {
            sst_id: self.sst_id,
            table_id: self.table_id,
            file_len: self.file_offset,
            footer_crc32c,
            entry_count: self.entry_count,
            has_tombstones: self.has_tombstones,
            min_key: self.min_key.unwrap_or_default(),
            max_key: self.max_key.unwrap_or_default(),
            seg_extents: self.seg_extents,
        };
        Ok((sst_meta, file, file_id))
    }
}

/// Decoded contents of a single 16 KiB SST data block (cached in [`SstBlockCache`]).
type DecodedBlock = Arc<Vec<SstKeyEntry>>;

/// Batch-local pin. Adjacent sorted keys often share one decoded SST block.
#[derive(Default)]
pub(super) struct BatchCursor(Option<(u64, u64, DecodedBlock)>);

fn decode_data_block(raw: &[u8], sst_id: u64) -> Result<Vec<SstKeyEntry>, StoreError> {
    if raw.len() < 4 || raw.len() > MAX_SST_BLOCK_BYTES {
        return Err(StoreError::Custom(format!(
            "corrupt SST block in idx-{sst_id:06}.sst: invalid length {}",
            raw.len()
        )));
    }
    let (body, crc_slice) = raw.split_at(raw.len() - 4);
    let stored_crc = u32::from_le_bytes([crc_slice[0], crc_slice[1], crc_slice[2], crc_slice[3]]);
    let actual_crc = crc32c(body);
    if stored_crc != actual_crc {
        return Err(StoreError::Custom(format!(
            "corrupt SST block in idx-{sst_id:06}.sst: CRC32C mismatch (expected {stored_crc:#010x}, got {actual_crc:#010x})"
        )));
    }
    let mut cur = body;
    let mut entries = Vec::new();
    while !cur.is_empty() {
        let klen = read_u32(&mut cur)? as usize;
        let key: Box<[u8]> = read_slice(&mut cur, klen)?.into();
        let tag = read_u8(&mut cur)?;
        let entry = match tag {
            SST_ENTRY_TAG_INLINE => {
                let vlen = read_u32(&mut cur)? as usize;
                if vlen > INLINE_VALUE_THRESHOLD {
                    return Err(StoreError::Custom(format!(
                        "corrupt SST block in idx-{sst_id:06}.sst: inline value len {vlen} > {INLINE_VALUE_THRESHOLD}"
                    )));
                }
                SstEntry::Inline(read_slice(&mut cur, vlen)?.into())
            }
            SST_ENTRY_TAG_SEGMENT => {
                let seg_id = read_u32(&mut cur)?;
                let offset = read_u64(&mut cur)?;
                let len = read_u32(&mut cur)?;
                let crc = read_u32(&mut cur)?;
                if len > MAX_RECORD_VALUE_BYTES {
                    return Err(StoreError::Custom(format!(
                        "corrupt SST block in idx-{sst_id:06}.sst: segment len {len} exceeds cap"
                    )));
                }
                SstEntry::Segment(ValueLoc {
                    seg_id,
                    offset,
                    len,
                    crc32c: crc,
                })
            }
            SST_ENTRY_TAG_TOMBSTONE => SstEntry::Tombstone,
            other => {
                return Err(StoreError::Custom(format!(
                    "corrupt SST block in idx-{sst_id:06}.sst: unknown entry tag {other}"
                )));
            }
        };
        entries.push((key, entry));
    }
    Ok(entries)
}

fn block_approx_bytes(block: &[SstKeyEntry]) -> usize {
    let mut total = std::mem::size_of::<Vec<SstKeyEntry>>() + std::mem::size_of_val(block);
    for (k, e) in block {
        total = total.saturating_add(k.len());
        if let SstEntry::Inline(v) = e {
            total = total.saturating_add(v.len());
        }
    }
    total
}

struct SstBlockCache {
    lru: LruCache<(u64, u64), (DecodedBlock, usize)>,
    used_bytes: usize,
    max_bytes: usize,
}

impl SstBlockCache {
    fn new(max_bytes: usize) -> Self {
        Self {
            lru: LruCache::new(
                NonZeroUsize::new(MAX_SST_BLOCK_CACHE_ENTRIES).unwrap_or(NonZeroUsize::MIN),
            ),
            used_bytes: 0,
            max_bytes,
        }
    }

    fn get(&mut self, key: (u64, u64)) -> Option<DecodedBlock> {
        self.lru.get(&key).map(|(b, _)| Arc::clone(b))
    }

    fn insert(&mut self, key: (u64, u64), block: DecodedBlock, bytes: usize) {
        if bytes > self.max_bytes {
            return;
        }
        if let Some((_, old_bytes)) = self.lru.pop(&key) {
            self.used_bytes = self.used_bytes.saturating_sub(old_bytes);
        }
        while self.used_bytes.saturating_add(bytes) > self.max_bytes {
            let Some((_, (_, evicted_bytes))) = self.lru.pop_lru() else {
                break;
            };
            self.used_bytes = self.used_bytes.saturating_sub(evicted_bytes);
        }
        if let Some((_, (_, evicted_bytes))) = self.lru.push(key, (block, bytes)) {
            self.used_bytes = self.used_bytes.saturating_sub(evicted_bytes);
        }
        self.used_bytes = self.used_bytes.saturating_add(bytes);
    }

    fn evict_sst(&mut self, sst_id: u64) {
        let keys: Vec<(u64, u64)> = self
            .lru
            .iter()
            .filter_map(|(&k, _)| (k.0 == sst_id).then_some(k))
            .collect();
        for k in keys {
            if let Some((_, bytes)) = self.lru.pop(&k) {
                self.used_bytes = self.used_bytes.saturating_sub(bytes);
            }
        }
    }
}

/// Cached in-memory metadata for an opened SST (sparse block index + Bloom filter).
struct SstLoaded {
    bloom: BloomFilter,
    blocks: Vec<BlockIndexEntry>,
}

/// Shared bounded FD + sparse-index + decoded-block cache pool for reading `idx-NNNNNN.sst`.
pub(super) struct SstReaderPool {
    history_dir: HistoryDirHandle,
    fds: Mutex<LruCache<u64, Arc<File>>>,
    loaded: RwLock<FxHashMap<u64, Arc<SstLoaded>>>,
    blocks: Mutex<SstBlockCache>,
}

impl SstReaderPool {
    pub(super) fn new(history_dir: HistoryDirHandle, block_cache_bytes: usize) -> Self {
        Self {
            history_dir,
            fds: Mutex::new(LruCache::new(
                NonZeroUsize::new(MAX_OPEN_SST_FDS).unwrap_or(NonZeroUsize::MIN),
            )),
            loaded: RwLock::new(FxHashMap::default()),
            blocks: Mutex::new(SstBlockCache::new(block_cache_bytes)),
        }
    }

    fn get_or_open_fd(&self, meta: &SstMeta) -> Result<Arc<File>, StoreError> {
        {
            let mut fds = self
                .fds
                .lock()
                .map_err(|_| StoreError::Custom("SST FD pool lock poisoned".to_string()))?;
            if let Some(f) = fds.get(&meta.sst_id) {
                return Ok(Arc::clone(f));
            }
        }
        let name = sst_filename(meta.sst_id);
        let file = self
            .history_dir
            .open_ro_nofollow_regular(&name, false, None)?;
        let _ = verify_sst_file_footer(&file, meta)?;
        let arc = Arc::new(file);
        let mut fds = self
            .fds
            .lock()
            .map_err(|_| StoreError::Custom("SST FD pool lock poisoned".to_string()))?;
        fds.put(meta.sst_id, Arc::clone(&arc));
        Ok(arc)
    }

    fn get_or_load_meta(&self, meta: &SstMeta) -> Result<Arc<SstLoaded>, StoreError> {
        {
            let loaded = self
                .loaded
                .read()
                .map_err(|_| StoreError::Custom("SST loaded meta lock poisoned".to_string()))?;
            if let Some(l) = loaded.get(&meta.sst_id) {
                return Ok(Arc::clone(l));
            }
        }
        let file = self.get_or_open_fd(meta)?;
        let footer = verify_sst_file_footer(&file, meta)?;

        // Load and verify Bloom filter.
        let bloom = if footer.bloom_len == 0 {
            BloomFilter {
                bits: Box::new([]),
                hash_k: 0,
            }
        } else {
            let mut raw = vec![0u8; footer.bloom_len as usize];
            pread_exact_at(&file, footer.bloom_offset, &mut raw).map_err(|e| {
                StoreError::Custom(format!(
                    "failed reading bloom filter from idx-{:06}.sst: {e}",
                    meta.sst_id
                ))
            })?;
            let (body, crc_slice) = raw.split_at(raw.len() - 4);
            let stored =
                u32::from_le_bytes([crc_slice[0], crc_slice[1], crc_slice[2], crc_slice[3]]);
            let actual = crc32c(body);
            if stored != actual {
                return Err(StoreError::Custom(format!(
                    "corrupt bloom filter in idx-{:06}.sst: CRC32C mismatch",
                    meta.sst_id
                )));
            }
            BloomFilter {
                bits: body.into(),
                hash_k: footer.bloom_hash_k,
            }
        };

        // Load and verify sparse block index.
        let mut idx_raw = vec![0u8; footer.index_len as usize];
        pread_exact_at(&file, footer.index_offset, &mut idx_raw).map_err(|e| {
            StoreError::Custom(format!(
                "failed reading sparse index from idx-{:06}.sst: {e}",
                meta.sst_id
            ))
        })?;
        let (idx_body, crc_slice) = idx_raw.split_at(idx_raw.len() - 4);
        let stored = u32::from_le_bytes([crc_slice[0], crc_slice[1], crc_slice[2], crc_slice[3]]);
        let actual = crc32c(idx_body);
        if stored != actual {
            return Err(StoreError::Custom(format!(
                "corrupt sparse index in idx-{:06}.sst: CRC32C mismatch",
                meta.sst_id
            )));
        }
        let mut cur = idx_body;
        let mut blocks = Vec::with_capacity(footer.block_count as usize);
        for _ in 0..footer.block_count {
            let klen = read_u32(&mut cur)? as usize;
            let first_key: Box<[u8]> = read_slice(&mut cur, klen)?.into();
            let offset = read_u64(&mut cur)?;
            let len = read_u32(&mut cur)?;
            let block_end = offset
                .checked_add(u64::from(len))
                .ok_or_else(|| StoreError::Custom("SST block end overflow".to_string()))?;
            if block_end > footer.data_end_offset {
                return Err(StoreError::Custom(format!(
                    "corrupt sparse index in idx-{:06}.sst: block end {block_end} > data_end {}",
                    meta.sst_id, footer.data_end_offset
                )));
            }
            blocks.push(BlockIndexEntry {
                first_key,
                offset,
                len,
            });
        }
        if !cur.is_empty() {
            return Err(StoreError::Custom(format!(
                "corrupt sparse index in idx-{:06}.sst: trailing bytes",
                meta.sst_id
            )));
        }

        let arc = Arc::new(SstLoaded { bloom, blocks });
        let mut loaded = self
            .loaded
            .write()
            .map_err(|_| StoreError::Custom("SST loaded meta write lock poisoned".to_string()))?;
        if loaded.len() >= MAX_LOADED_SST_METAS {
            loaded.clear();
        }
        loaded.insert(meta.sst_id, Arc::clone(&arc));
        Ok(arc)
    }

    fn read_block(
        &self,
        meta: &SstMeta,
        block_offset: u64,
        block_len: u32,
        fill_cache: bool,
    ) -> Result<DecodedBlock, StoreError> {
        let cache_key = (meta.sst_id, block_offset);
        {
            let mut cache = self
                .blocks
                .lock()
                .map_err(|_| StoreError::Custom("SST block cache lock poisoned".to_string()))?;
            if let Some(hit) = cache.get(cache_key) {
                return Ok(hit);
            }
        }
        let file = self.get_or_open_fd(meta)?;
        let mut raw = vec![0u8; block_len as usize];
        pread_exact_at(&file, block_offset, &mut raw).map_err(|e| {
            StoreError::Custom(format!(
                "failed reading block at offset {block_offset} from idx-{:06}.sst: {e}",
                meta.sst_id
            ))
        })?;
        let decoded = decode_data_block(&raw, meta.sst_id)?;
        let approx = block_approx_bytes(&decoded);
        let arc = Arc::new(decoded);
        if fill_cache {
            let mut cache = self
                .blocks
                .lock()
                .map_err(|_| StoreError::Custom("SST block cache lock poisoned".to_string()))?;
            cache.insert(cache_key, Arc::clone(&arc), approx);
        }
        Ok(arc)
    }

    /// Point lookup inside a single SST (returns `Ok(Some(SstEntry))` including `Tombstone`,
    /// or `Ok(None)` if not present in this SST).
    pub(super) fn get_with_cursor(
        &self,
        meta: &SstMeta,
        key: &[u8],
        fill_cache: bool,
        cursor: &mut BatchCursor,
    ) -> Result<Option<SstEntry>, StoreError> {
        if !meta.may_contain_key_range(key) {
            return Ok(None);
        }
        let loaded = self.get_or_load_meta(meta)?;
        if !loaded.bloom.may_contain(key) {
            return Ok(None);
        }
        let pos = loaded
            .blocks
            .partition_point(|b| b.first_key.as_ref() <= key);
        if pos == 0 {
            return Ok(None);
        }
        let blk_meta = &loaded.blocks[pos - 1];
        let block = match &cursor.0 {
            Some((id, offset, block)) if (*id, *offset) == (meta.sst_id, blk_meta.offset) => block,
            _ => {
                &cursor
                    .0
                    .insert((
                        meta.sst_id,
                        blk_meta.offset,
                        self.read_block(meta, blk_meta.offset, blk_meta.len, fill_cache)?,
                    ))
                    .2
            }
        };
        match block.binary_search_by(|(k, _)| k.as_ref().cmp(key)) {
            Ok(idx) => Ok(Some(block[idx].1.clone())),
            Err(_) => Ok(None),
        }
    }

    /// Creates a streaming block-by-block iterator over `meta`, starting at the first key `>= start_key`.
    pub(super) fn iter_from(
        self: &Arc<Self>,
        meta: Arc<SstMeta>,
        start_key: Option<&[u8]>,
        fill_cache: bool,
    ) -> Result<SstRangeIter, StoreError> {
        if let Some(sk) = start_key
            && sk > meta.max_key.as_ref()
        {
            return Ok(SstRangeIter::empty());
        }
        let loaded = self.get_or_load_meta(&meta)?;
        let start_block = match start_key {
            None => 0,
            Some(sk) => {
                let p = loaded
                    .blocks
                    .partition_point(|b| b.first_key.as_ref() <= sk);
                p.saturating_sub(1)
            }
        };
        let mut iter = SstRangeIter {
            pool: Some(Arc::clone(self)),
            meta: Some(meta),
            loaded: Some(loaded),
            next_block_idx: start_block,
            cur_block: None,
            cur_entry_idx: 0,
            fill_cache,
            seek_key: start_key.map(Into::into),
        };
        iter.advance_to_seek()?;
        Ok(iter)
    }

    /// Evicts any cached FD, metadata, and decoded blocks for a reclaimed SST.
    pub(super) fn evict_sst(&self, sst_id: u64) {
        if let Ok(mut fds) = self.fds.lock() {
            fds.pop(&sst_id);
        }
        if let Ok(mut loaded) = self.loaded.write() {
            loaded.remove(&sst_id);
        }
        if let Ok(mut cache) = self.blocks.lock() {
            cache.evict_sst(sst_id);
        }
    }

    /// Returns `(used_bytes, max_bytes)` for the bounded decoded SST data-block cache.
    pub(super) fn block_cache_stats(&self) -> (usize, usize) {
        let guard = self.blocks.lock().unwrap_or_else(|e| e.into_inner());
        (guard.used_bytes, guard.max_bytes)
    }

    /// Creates a lazy reverse iterator over `meta` starting from its highest key (holds at most
    /// one 16 KiB decoded block in memory).
    pub(super) fn iter_rev(
        self: &Arc<Self>,
        meta: Arc<SstMeta>,
        fill_cache: bool,
    ) -> Result<SstRevIter, StoreError> {
        let loaded = self.get_or_load_meta(&meta)?;
        let next_block_idx = loaded.blocks.len();
        Ok(SstRevIter {
            pool: Arc::clone(self),
            meta,
            loaded,
            next_block_idx,
            cur_block: None,
            cur_entry_idx: 0,
            fill_cache,
        })
    }
}

/// Lazy reverse block-by-block iterator over a single immutable SST (highest key first).
pub(super) struct SstRevIter {
    pool: Arc<SstReaderPool>,
    meta: Arc<SstMeta>,
    loaded: Arc<SstLoaded>,
    next_block_idx: usize,
    cur_block: Option<DecodedBlock>,
    cur_entry_idx: usize,
    fill_cache: bool,
}

impl SstRevIter {
    pub(super) fn next_entry(&mut self) -> Result<Option<SstKeyEntry>, StoreError> {
        loop {
            if let Some(ref block) = self.cur_block {
                if self.cur_entry_idx > 0 {
                    self.cur_entry_idx -= 1;
                    return Ok(Some(block[self.cur_entry_idx].clone()));
                }
                self.cur_block = None;
            }
            if self.next_block_idx == 0 {
                return Ok(None);
            }
            self.next_block_idx -= 1;
            let b = &self.loaded.blocks[self.next_block_idx];
            let decoded = self
                .pool
                .read_block(&self.meta, b.offset, b.len, self.fill_cache)?;
            let len = decoded.len();
            self.cur_block = Some(decoded);
            self.cur_entry_idx = len;
        }
    }
}

/// Max-heap item for reverse k-way merge (highest key first; for ties, smallest `rank` wins).
struct RevMergeHeapItem {
    key: Box<[u8]>,
    rank: usize,
    entry: SstEntry,
}

impl PartialEq for RevMergeHeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.rank == other.rank
    }
}
impl Eq for RevMergeHeapItem {}

impl PartialOrd for RevMergeHeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for RevMergeHeapItem {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        // Larger key pops first; on equal keys, smaller rank (newer source) pops first.
        self.key
            .cmp(&other.key)
            .then_with(|| other.rank.cmp(&self.rank))
    }
}

/// Finds the highest live (non-tombstone, non-range-deleted) key across `mem`, `range_deletes`,
/// and `ssts` in O(1 block) via reverse k-way merge (with an O(#SSTs) zero-I/O fast path when
/// no tombstones or range deletes are present).
pub(super) fn table_last_live_key(
    mem: &BTreeMap<Box<[u8]>, SstEntry>,
    range_deletes: &BTreeMap<Vec<u8>, Vec<u8>>,
    ssts: &[Arc<SstMeta>],
    pool: &Arc<SstReaderPool>,
) -> Result<Option<Vec<u8>>, StoreError> {
    if ssts.is_empty() {
        return Ok(mem
            .iter()
            .rev()
            .find(|(_, e)| !matches!(e, SstEntry::Tombstone))
            .map(|(k, _)| k.to_vec()));
    }
    // Zero-I/O fast path when there are no tombstones or range deletes anywhere in this table.
    let has_mem_tombstone = mem.values().any(|e| matches!(e, SstEntry::Tombstone));
    let has_sst_tombstone = ssts.iter().any(|s| s.has_tombstones);
    if range_deletes.is_empty() && !has_mem_tombstone && !has_sst_tombstone {
        let mut best: Option<&[u8]> = mem.last_key_value().map(|(k, _)| k.as_ref());
        for sst in ssts {
            if best.is_none_or(|b| sst.max_key.as_ref() > b) {
                best = Some(sst.max_key.as_ref());
            }
        }
        return Ok(best.map(|k| k.to_vec()));
    }

    // General exact reverse k-way merge (reads only the tail block(s) needed).
    let mut mem_rev = mem.iter().rev();
    let mut sst_iters = Vec::with_capacity(ssts.len());
    let mut heap: BinaryHeap<RevMergeHeapItem> = BinaryHeap::with_capacity(ssts.len() + 1);
    if let Some((k, e)) = mem_rev.next() {
        heap.push(RevMergeHeapItem {
            key: k.clone(),
            rank: 0,
            entry: e.clone(),
        });
    }
    for (i, sst) in ssts.iter().enumerate() {
        let mut it = pool.iter_rev(Arc::clone(sst), false)?;
        if let Some((k, e)) = it.next_entry()? {
            heap.push(RevMergeHeapItem {
                key: k,
                rank: i + 1,
                entry: e,
            });
        }
        sst_iters.push(it);
    }

    while let Some(winner) = heap.pop() {
        if winner.rank == 0 {
            if let Some((k, e)) = mem_rev.next() {
                heap.push(RevMergeHeapItem {
                    key: k.clone(),
                    rank: 0,
                    entry: e.clone(),
                });
            }
        } else if let Some((k, e)) = sst_iters[winner.rank - 1].next_entry()? {
            heap.push(RevMergeHeapItem {
                key: k,
                rank: winner.rank,
                entry: e,
            });
        }
        while let Some(peek) = heap.peek() {
            if peek.key != winner.key {
                break;
            }
            let Some(dup) = heap.pop() else {
                break;
            };
            if dup.rank == 0 {
                if let Some((k, e)) = mem_rev.next() {
                    heap.push(RevMergeHeapItem {
                        key: k.clone(),
                        rank: 0,
                        entry: e.clone(),
                    });
                }
            } else if let Some((k, e)) = sst_iters[dup.rank - 1].next_entry()? {
                heap.push(RevMergeHeapItem {
                    key: k,
                    rank: dup.rank,
                    entry: e,
                });
            }
        }
        if winner.rank > 0 && is_key_in_range_deletes(range_deletes, &winner.key) {
            continue;
        }
        if matches!(winner.entry, SstEntry::Tombstone) {
            continue;
        }
        return Ok(Some(winner.key.to_vec()));
    }
    Ok(None)
}

/// Lazy streaming iterator over a single immutable SST (holds at most one 16 KiB decoded block).
pub(super) struct SstRangeIter {
    pool: Option<Arc<SstReaderPool>>,
    meta: Option<Arc<SstMeta>>,
    loaded: Option<Arc<SstLoaded>>,
    next_block_idx: usize,
    cur_block: Option<DecodedBlock>,
    cur_entry_idx: usize,
    fill_cache: bool,
    seek_key: Option<Box<[u8]>>,
}

impl SstRangeIter {
    fn empty() -> Self {
        Self {
            pool: None,
            meta: None,
            loaded: None,
            next_block_idx: 0,
            cur_block: None,
            cur_entry_idx: 0,
            fill_cache: false,
            seek_key: None,
        }
    }

    fn advance_to_seek(&mut self) -> Result<(), StoreError> {
        let Some(seek_key) = self.seek_key.take() else {
            return Ok(());
        };
        if !self.load_next_block()? {
            return Ok(());
        }
        if let Some(ref block) = self.cur_block {
            let idx = block.partition_point(|(k, _)| k.as_ref() < seek_key.as_ref());
            self.cur_entry_idx = idx;
        }
        Ok(())
    }

    fn load_next_block(&mut self) -> Result<bool, StoreError> {
        let (Some(pool), Some(meta), Some(loaded)) =
            (self.pool.as_ref(), self.meta.as_ref(), self.loaded.as_ref())
        else {
            return Ok(false);
        };
        if self.next_block_idx >= loaded.blocks.len() {
            self.cur_block = None;
            return Ok(false);
        }
        let b = &loaded.blocks[self.next_block_idx];
        self.next_block_idx += 1;
        let decoded = pool.read_block(meta, b.offset, b.len, self.fill_cache)?;
        self.cur_block = Some(decoded);
        self.cur_entry_idx = 0;
        Ok(true)
    }

    pub(super) fn next_entry(&mut self) -> Result<Option<SstKeyEntry>, StoreError> {
        loop {
            if let Some(ref block) = self.cur_block {
                if self.cur_entry_idx < block.len() {
                    let item = block[self.cur_entry_idx].clone();
                    self.cur_entry_idx += 1;
                    return Ok(Some(item));
                }
                self.cur_block = None;
            }
            if !self.load_next_block()? {
                return Ok(None);
            }
        }
    }
}

/// Checks whether `key` falls inside any half-open interval `[start, end)` in disjoint `ranges`.
#[inline]
pub(crate) fn is_key_in_range_deletes(ranges: &BTreeMap<Vec<u8>, Vec<u8>>, key: &[u8]) -> bool {
    if ranges.is_empty() {
        return false;
    }
    ranges
        .range::<[u8], _>((std::ops::Bound::Unbounded, std::ops::Bound::Included(key)))
        .next_back()
        .is_some_and(|(_, end)| key < end.as_slice())
}

/// Heap item for k-way streaming merge across `mem` (`rank == 0`) and SSTs (`rank == 1..=N`).
struct MergeHeapItem {
    key: Box<[u8]>,
    rank: usize,
    entry: SstEntry,
}

impl PartialEq for MergeHeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.rank == other.rank
    }
}
impl Eq for MergeHeapItem {}

impl PartialOrd for MergeHeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for MergeHeapItem {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.key
            .cmp(&other.key)
            .then_with(|| self.rank.cmp(&other.rank))
    }
}

/// Streaming k-way merge iterator combining an in-memory delta (`rank = 0`), optional range
/// tombstones shadowing SST keys (`rank > 0`), and `N` immutable SSTs ordered newest-to-oldest.
pub(super) struct SstMergeIter {
    mem_entries: std::vec::IntoIter<(Box<[u8]>, SstEntry)>,
    sst_iters: Vec<SstRangeIter>,
    range_deletes: BTreeMap<Vec<u8>, Vec<u8>>,
    heap: BinaryHeap<Reverse<MergeHeapItem>>,
    drop_tombstones: bool,
    failed: bool,
}

impl SstMergeIter {
    pub(super) fn new(
        mem_entries: Vec<(Box<[u8]>, SstEntry)>,
        range_deletes: BTreeMap<Vec<u8>, Vec<u8>>,
        ssts: &[Arc<SstMeta>],
        pool: &Arc<SstReaderPool>,
        start_key: Option<&[u8]>,
        fill_cache: bool,
        drop_tombstones: bool,
    ) -> Result<Self, StoreError> {
        let mut mem_iter = mem_entries.into_iter();
        let mut sst_iters = Vec::with_capacity(ssts.len());
        let mut heap = BinaryHeap::with_capacity(ssts.len() + 1);

        if let Some((k, e)) = mem_iter.next() {
            heap.push(Reverse(MergeHeapItem {
                key: k,
                rank: 0,
                entry: e,
            }));
        }
        for (i, sst) in ssts.iter().enumerate() {
            let mut it = pool.iter_from(Arc::clone(sst), start_key, fill_cache)?;
            if let Some((k, e)) = it.next_entry()? {
                heap.push(Reverse(MergeHeapItem {
                    key: k,
                    rank: i + 1,
                    entry: e,
                }));
            }
            sst_iters.push(it);
        }

        Ok(Self {
            mem_entries: mem_iter,
            sst_iters,
            range_deletes,
            heap,
            drop_tombstones,
            failed: false,
        })
    }

    fn refill(&mut self, rank: usize) -> Result<(), StoreError> {
        if rank == 0 {
            if let Some((k, e)) = self.mem_entries.next() {
                self.heap.push(Reverse(MergeHeapItem {
                    key: k,
                    rank: 0,
                    entry: e,
                }));
            }
        } else if let Some((k, e)) = self.sst_iters[rank - 1].next_entry()? {
            self.heap.push(Reverse(MergeHeapItem {
                key: k,
                rank,
                entry: e,
            }));
        }
        Ok(())
    }

    pub(super) fn next_entry(&mut self) -> Result<Option<SstKeyEntry>, StoreError> {
        if self.failed {
            return Ok(None);
        }
        while let Some(Reverse(winner)) = self.heap.pop() {
            if let Err(err) = self.refill(winner.rank) {
                self.failed = true;
                return Err(err);
            }
            // Drain any older sources carrying the exact same key.
            while let Some(Reverse(peek)) = self.heap.peek() {
                if peek.key != winner.key {
                    break;
                }
                let Some(Reverse(dup)) = self.heap.pop() else {
                    break;
                };
                if let Err(err) = self.refill(dup.rank) {
                    self.failed = true;
                    return Err(err);
                }
            }
            // SST entries (`rank > 0`) are shadowed by `range_deletes` unless `mem` (`rank == 0`)
            // re-inserted the key after the range delete.
            if winner.rank > 0 && is_key_in_range_deletes(&self.range_deletes, &winner.key) {
                continue;
            }
            if self.drop_tombstones && matches!(winner.entry, SstEntry::Tombstone) {
                continue;
            }
            return Ok(Some((winner.key, winner.entry)));
        }
        Ok(None)
    }
}

impl Iterator for SstMergeIter {
    type Item = Result<(Box<[u8]>, SstEntry), StoreError>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.next_entry() {
            Ok(Some(item)) => Some(Ok(item)),
            Ok(None) => None,
            Err(e) => Some(Err(e)),
        }
    }
}

/// Streams `iter` into one or more immutable, non-overlapping `idx-NNNNNN.sst` files
/// (chunked at `SST_TARGET_FILE_BYTES`), allocating IDs from `next_sst_id`.
///
/// Returns `(Vec<(SstMeta, Option<(u64, u64)>)>, created_filenames)` — on any error, caller can
/// unlink all `created_filenames` cleanly.
pub(super) fn write_chunked_ssts<I>(
    history_dir: &HistoryDirHandle,
    table_id: u8,
    next_sst_id: &mut u64,
    mut iter: I,
    target_file_bytes: u64,
) -> Result<WrittenSstBatch, StoreError>
where
    I: Iterator<Item = Result<SstKeyEntry, StoreError>>,
{
    let mut created_files: Vec<String> = Vec::new();
    let mut out: Vec<(SstMeta, SstFileIdentity)> = Vec::new();
    let mut current: Option<SstWriter> = None;

    let run: Result<(), StoreError> = (|| {
        for item in iter.by_ref() {
            let (key, entry) = item?;
            if let Some(ref w) = current
                && w.entry_count() > 0
                && w.approximate_bytes_written() >= target_file_bytes
                && let Some(finished) = current.take()
            {
                let (meta, _file, fid) = finished.finish()?;
                out.push((meta, fid));
            }
            if current.is_none() {
                let sst_id = *next_sst_id;
                *next_sst_id = sst_id
                    .checked_add(1)
                    .ok_or_else(|| StoreError::Custom("SST id overflow".to_string()))?;
                created_files.push(sst_filename(sst_id));
                current = Some(SstWriter::create(history_dir, sst_id, table_id)?);
            }
            if let Some(ref mut writer) = current {
                writer.add(&key, &entry)?;
            }
        }
        if let Some(finished) = current.take() {
            let (meta, _file, fid) = finished.finish()?;
            out.push((meta, fid));
        }
        Ok(())
    })();

    if let Err(err) = run {
        drop(current);
        for fname in &created_files {
            let _ = history_dir.remove_file_if_present(fname);
        }
        return Err(err);
    }

    Ok((out, created_files))
}

#[inline]
fn read_u8(buf: &mut &[u8]) -> Result<u8, StoreError> {
    if buf.is_empty() {
        return Err(StoreError::Custom(
            "unexpected EOF decoding SST data".to_string(),
        ));
    }
    let v = buf[0];
    *buf = &buf[1..];
    Ok(v)
}

#[inline]
fn read_u32(buf: &mut &[u8]) -> Result<u32, StoreError> {
    if buf.len() < 4 {
        return Err(StoreError::Custom(
            "unexpected EOF decoding SST u32".to_string(),
        ));
    }
    let v = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    *buf = &buf[4..];
    Ok(v)
}

#[inline]
fn read_u64(buf: &mut &[u8]) -> Result<u64, StoreError> {
    if buf.len() < 8 {
        return Err(StoreError::Custom(
            "unexpected EOF decoding SST u64".to_string(),
        ));
    }
    let v = u64::from_le_bytes([
        buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
    ]);
    *buf = &buf[8..];
    Ok(v)
}

#[inline]
fn read_slice<'a>(buf: &mut &'a [u8], len: usize) -> Result<&'a [u8], StoreError> {
    if buf.len() < len {
        return Err(StoreError::Custom(
            "unexpected EOF decoding SST slice".to_string(),
        ));
    }
    let (head, tail) = buf.split_at(len);
    *buf = tail;
    Ok(head)
}
