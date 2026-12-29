#![forbid(unsafe_code)]

//! Scalable 256-bucket Compact Transaction Locator (`CompactTxLocatorV2`).
//!
//! Replaces the ~152 GiB RocksDB `TRANSACTION_LOCATIONS` column family for immutable
//! canonical history ranges with a ~14 bytes/tx partitioned index (~43 GiB at 3.3B Mainnet
//! transactions) built locally under `< 2 GiB` peak RAM and queried via O(1) `pread` of
//! 1–2 16 KiB pages.
//!
//! # On-disk format (`ETHXTXL2`, version 2)
//! Each bucket `bucket_XX.txl2` (`XX = tx_hash[0]` in `00..=ff`) contains:
//! 1. **Header (32 bytes):**
//!    - `magic[8]` = `b"ETHXTXL2"`
//!    - `version: u32 LE` = `2`
//!    - `bucket_id: u8`
//!    - `flags: u8` = `0`
//!    - `page_entries: u16 LE` = `1170` (`1170 * 14 = 16,380 B` per data page)
//!    - `entry_count: u64 LE`
//!    - `page_count: u64 LE`
//! 2. **Sorted Entry Pages (`entry_count * 14` bytes):**
//!    - 14-byte records: `prefix[8] (= tx_hash[1..9]) || block_number: u32 BE || tx_index: u16 BE`
//!    - Strictly ascending and deduplicated.
//! 3. **Sparse Fence & Page-CRC Table (`page_count * 12` bytes at `fence_offset`):**
//!    - Per page: `first_prefix[8] || page_crc32: u32 LE`
//!    - Loaded once on `open()` (~33 MiB total RAM across all 256 buckets at 3.3B txs).
//!    - The CRC32C of each bucket's table is in the manifest (`fence_crc32c`), except in the
//!      manifests published before it was added.
//! 4. **Footer (40 bytes at EOF):**
//!    - `fence_offset: u64 LE` (`== 32 + entry_count * 14`)
//!    - `file_sha256: [u8; 32]` (SHA-256 of all preceding bytes, matching manifest).
//!
//! # Soundness guarantees
//! - **Fail-closed contiguous construction:** `push_block` enforces strictly consecutive block
//!   heights (`first_block..=last_block`); skipping any block aborts construction.
//! - **Fence integrity on every open:** a fence that says a page starts later than it does hides
//!   the first entries of that page from every lookup, with each page still matching its CRC32, so
//!   a table that does not match its `fence_crc32c` is refused however the directory is opened.
//! - **Page-level integrity on every lookup:** every `pread` page is verified against its
//!   CRC32 before parsing; corruption or truncation returns `Err(_)`, never a silent miss.
//! - **Collision-safe page boundary traversal:** if a 72-bit prefix spans multiple pages,
//!   `lookup_candidates` scans every overlapping page so no candidate is ever dropped.
//! - **Full 32-byte verification:** callers verify every candidate against the canonical block
//!   body before returning a hit (`Store::canonical_transaction_location`).

use std::{
    fs::{self, File},
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use ethrex_common::{H256, types::BlockNumber};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{error::StoreError, history_router::sync_dir, utils::crc32c};

pub const TX_LOCATOR_V2_MAGIC: &[u8; 8] = b"ETHXTXL2";
pub const TX_LOCATOR_V2_VERSION: u32 = 2;
pub const TX_LOCATOR_V2_HEADER_BYTES: usize = 32;
pub const TX_LOCATOR_V2_ENTRY_BYTES: usize = 14;
pub const TX_LOCATOR_V2_FENCE_BYTES: usize = 12;
pub const TX_LOCATOR_V2_FOOTER_BYTES: usize = 40;
/// 1170 * 14 = 16,380 bytes (~16 KiB) per sorted entry page.
pub const TX_LOCATOR_V2_PAGE_ENTRIES: u16 = 1170;
pub const TX_LOCATOR_V2_MANIFEST_FILE: &str = "tx_locator_v2_manifest.json";
/// Bounded per-bucket spill write buffer (64 KiB * 256 = 16 MiB total during ingest).
const SPILL_BUF_BYTES: usize = 64 * 1024;
/// Maximum concurrent bucket sorts during `finish()` (keeps peak RAM < 1 GiB at 3.3B txs).
const MAX_CONCURRENT_BUCKET_SORTS: usize = 4;

/// Candidate canonical transaction location returned by [`CompactTxLocatorV2::lookup_candidates`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TxLocatorCandidate {
    pub block_number: BlockNumber,
    pub tx_index: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CompactEntry {
    prefix: [u8; 8],
    block_number: u32,
    tx_index: u16,
}

impl CompactEntry {
    #[inline]
    fn encode(self) -> [u8; TX_LOCATOR_V2_ENTRY_BYTES] {
        let mut buf = [0u8; TX_LOCATOR_V2_ENTRY_BYTES];
        buf[0..8].copy_from_slice(&self.prefix);
        buf[8..12].copy_from_slice(&self.block_number.to_be_bytes());
        buf[12..14].copy_from_slice(&self.tx_index.to_be_bytes());
        buf
    }

    #[inline]
    fn decode(raw: &[u8]) -> Result<Self, StoreError> {
        if raw.len() != TX_LOCATOR_V2_ENTRY_BYTES {
            return Err(StoreError::Custom(format!(
                "invalid tx locator v2 entry length {}",
                raw.len()
            )));
        }
        let mut prefix = [0u8; 8];
        prefix.copy_from_slice(&raw[0..8]);
        let block_number = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]);
        let tx_index = u16::from_be_bytes([raw[12], raw[13]]);
        Ok(Self {
            prefix,
            block_number,
            tx_index,
        })
    }
}

/// One 12-byte sparse fence entry describing a single 16 KiB sorted entry page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PageFence {
    first_prefix: [u8; 8],
    page_crc32: u32,
}

impl PageFence {
    #[inline]
    fn encode(self) -> [u8; TX_LOCATOR_V2_FENCE_BYTES] {
        let mut buf = [0u8; TX_LOCATOR_V2_FENCE_BYTES];
        buf[0..8].copy_from_slice(&self.first_prefix);
        buf[8..12].copy_from_slice(&self.page_crc32.to_le_bytes());
        buf
    }

    #[inline]
    fn decode(raw: &[u8]) -> Result<Self, StoreError> {
        if raw.len() != TX_LOCATOR_V2_FENCE_BYTES {
            return Err(StoreError::Custom(format!(
                "invalid tx locator v2 fence length {}",
                raw.len()
            )));
        }
        let mut first_prefix = [0u8; 8];
        first_prefix.copy_from_slice(&raw[0..8]);
        let page_crc32 = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
        Ok(Self {
            first_prefix,
            page_crc32,
        })
    }
}

/// Persisted manifest for a verified 256-bucket [`CompactTxLocatorV2`] directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxLocatorV2Manifest {
    pub version: u32,
    pub page_entries: u16,
    pub first_block: BlockNumber,
    pub last_block: BlockNumber,
    pub block_count: u64,
    pub total_transactions: u64,
    pub total_bytes_on_disk: u64,
    /// Per-bucket `(entry_count, page_count, sha256_hex)` across all 256 buckets (`0..=255`).
    pub buckets: Vec<(u64, u64, String)>,
    /// Per-bucket CRC32C of the fence table (0 for a bucket without pages), all 256 of them.
    /// `None` in the manifests published before it was added.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fence_crc32c: Option<Vec<u32>>,
}

pub fn bucket_filename_v2(bucket_id: u8) -> String {
    format!("bucket_{bucket_id:02x}.txl2")
}

/// Bounded-RAM external spill-and-sort builder for [`CompactTxLocatorV2`].
pub struct CompactTxLocatorV2Builder {
    spill_dir: PathBuf,
    writers: Vec<BufWriter<File>>,
    counts: [u64; 256],
    first_block: Option<BlockNumber>,
    next_block: Option<BlockNumber>,
    block_count: u64,
    total_transactions: u64,
    finished: bool,
}

impl CompactTxLocatorV2Builder {
    /// Creates a spill-backed builder whose temporary unsorted buckets live under `spill_dir`.
    pub fn new(spill_dir: &Path) -> Result<Self, StoreError> {
        fs::create_dir_all(spill_dir).map_err(|e| {
            StoreError::Custom(format!(
                "failed to create tx locator v2 spill dir {}: {e}",
                spill_dir.display()
            ))
        })?;
        let mut writers = Vec::with_capacity(256);
        for b in 0..=255u8 {
            let path = spill_dir.join(format!("spill_{b:02x}.raw"));
            let file = File::create(&path).map_err(|e| {
                StoreError::Custom(format!("failed to create spill {}: {e}", path.display()))
            })?;
            writers.push(BufWriter::with_capacity(SPILL_BUF_BYTES, file));
        }
        Ok(Self {
            spill_dir: spill_dir.to_path_buf(),
            writers,
            counts: [0u64; 256],
            first_block: None,
            next_block: None,
            block_count: 0,
            total_transactions: 0,
            finished: false,
        })
    }

    /// Records all transactions of strictly consecutive canonical block `block_number`.
    ///
    /// Empty blocks (`tx_hashes.is_empty()`) MUST still be pushed so missing bodies cannot be
    /// silently skipped.
    pub fn push_block(
        &mut self,
        block_number: BlockNumber,
        tx_hashes: &[H256],
    ) -> Result<(), StoreError> {
        match self.next_block {
            None => {
                self.first_block = Some(block_number);
                self.next_block = block_number.checked_add(1);
            }
            Some(expected) if block_number != expected => {
                return Err(StoreError::Custom(format!(
                    "CompactTxLocatorV2 requires contiguous block coverage: expected {expected}, got {block_number}"
                )));
            }
            Some(_) => {
                self.next_block = block_number.checked_add(1);
            }
        }
        let blk_u32 = u32::try_from(block_number).map_err(|_| {
            StoreError::Custom(format!(
                "block number {block_number} exceeds CompactTxLocatorV2 u32 limit"
            ))
        })?;
        for (idx, tx_hash) in tx_hashes.iter().enumerate() {
            let idx_u16 = u16::try_from(idx).map_err(|_| {
                StoreError::Custom(format!(
                    "tx index {idx} at block {block_number} exceeds CompactTxLocatorV2 u16 limit"
                ))
            })?;
            let raw = tx_hash.as_bytes();
            let bucket = usize::from(raw[0]);
            let mut prefix = [0u8; 8];
            prefix.copy_from_slice(&raw[1..9]);
            let entry = CompactEntry {
                prefix,
                block_number: blk_u32,
                tx_index: idx_u16,
            };
            self.writers[bucket]
                .write_all(&entry.encode())
                .map_err(|e| StoreError::Custom(format!("failed to spill bucket {bucket}: {e}")))?;
            self.counts[bucket] = self.counts[bucket]
                .checked_add(1)
                .ok_or_else(|| StoreError::Custom("bucket tx count overflow".into()))?;
            self.total_transactions = self
                .total_transactions
                .checked_add(1)
                .ok_or_else(|| StoreError::Custom("total tx count overflow".into()))?;
        }
        self.block_count = self
            .block_count
            .checked_add(1)
            .ok_or_else(|| StoreError::Custom("block count overflow".into()))?;
        Ok(())
    }

    /// Sorts all 256 spilled buckets with bounded concurrency, builds sparse 16 KiB fence tables,
    /// verifies checksums, and atomically publishes `output_dir`.
    pub fn finish(mut self, output_dir: &Path) -> Result<TxLocatorV2Manifest, StoreError> {
        let first_block = self.first_block.ok_or_else(|| {
            StoreError::Custom("cannot finalize empty CompactTxLocatorV2 (zero blocks)".into())
        })?;
        let last_block = first_block
            .checked_add(self.block_count.saturating_sub(1))
            .ok_or_else(|| StoreError::Custom("last_block overflow".into()))?;

        // Flush and close all 256 spill writers.
        for (b, writer) in self.writers.iter_mut().enumerate() {
            writer
                .flush()
                .map_err(|e| StoreError::Custom(format!("flush spill bucket {b}: {e}")))?;
        }
        self.writers.clear();

        fs::create_dir_all(output_dir).map_err(|e| {
            StoreError::Custom(format!(
                "failed to create output dir {}: {e}",
                output_dir.display()
            ))
        })?;

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(MAX_CONCURRENT_BUCKET_SORTS)
            .build()
            .map_err(|e| StoreError::Custom(format!("failed to create locator sort pool: {e}")))?;

        let spill_dir = self.spill_dir.clone();
        let counts = self.counts;
        let out_dir = output_dir.to_path_buf();

        let results: Vec<FinalizedBucket> = pool.install(|| {
            (0u8..=255u8)
                .into_par_iter()
                .map(|bucket_id| {
                    finalize_single_bucket(
                        bucket_id,
                        counts[usize::from(bucket_id)],
                        &spill_dir,
                        &out_dir,
                    )
                })
                .collect::<Result<Vec<_>, StoreError>>()
        })?;

        let mut buckets = Vec::with_capacity(256);
        let mut fence_crc32c = Vec::with_capacity(256);
        let mut total_bytes_on_disk = 0u64;
        let mut dedup_total_txs = 0u64;
        for bucket in results {
            buckets.push((bucket.entry_count, bucket.page_count, bucket.sha256_hex));
            fence_crc32c.push(bucket.fence_crc32c);
            total_bytes_on_disk = total_bytes_on_disk
                .checked_add(bucket.file_bytes)
                .ok_or_else(|| StoreError::Custom("locator total_bytes_on_disk overflow".into()))?;
            dedup_total_txs = dedup_total_txs
                .checked_add(bucket.entry_count)
                .ok_or_else(|| StoreError::Custom("locator dedup_total_txs overflow".into()))?;
        }

        let manifest = TxLocatorV2Manifest {
            version: TX_LOCATOR_V2_VERSION,
            page_entries: TX_LOCATOR_V2_PAGE_ENTRIES,
            first_block,
            last_block,
            block_count: self.block_count,
            total_transactions: dedup_total_txs,
            total_bytes_on_disk,
            buckets,
            fence_crc32c: Some(fence_crc32c),
        };
        let json = serde_json::to_vec_pretty(&manifest)
            .map_err(|e| StoreError::Custom(format!("serialize tx locator v2 manifest: {e}")))?;
        let manifest_path = output_dir.join(TX_LOCATOR_V2_MANIFEST_FILE);
        let tmp_manifest = output_dir.join(format!(
            ".{TX_LOCATOR_V2_MANIFEST_FILE}.tmp.{}",
            std::process::id()
        ));
        let mut mf = File::create(&tmp_manifest)
            .map_err(|e| StoreError::Custom(format!("create {}: {e}", tmp_manifest.display())))?;
        mf.write_all(&json)
            .map_err(|e| StoreError::Custom(format!("write {}: {e}", tmp_manifest.display())))?;
        mf.sync_data()
            .map_err(|e| StoreError::Custom(format!("fsync {}: {e}", tmp_manifest.display())))?;
        drop(mf);
        // The names of the buckets are durable before the manifest that lists them is.
        sync_dir(output_dir)?;
        fs::rename(&tmp_manifest, &manifest_path).map_err(|e| {
            let _ = fs::remove_file(&tmp_manifest);
            StoreError::Custom(format!("publish {}: {e}", manifest_path.display()))
        })?;
        sync_dir(output_dir)?;
        self.finished = true;
        let _ = fs::remove_dir_all(&self.spill_dir);
        Ok(manifest)
    }
}

impl Drop for CompactTxLocatorV2Builder {
    fn drop(&mut self) {
        if !self.finished {
            self.writers.clear();
            let _ = fs::remove_dir_all(&self.spill_dir);
        }
    }
}

/// What [`finalize_single_bucket`] wrote.
struct FinalizedBucket {
    entry_count: u64,
    page_count: u64,
    sha256_hex: String,
    fence_crc32c: u32,
    file_bytes: u64,
}

fn finalize_single_bucket(
    bucket_id: u8,
    expected_count: u64,
    spill_dir: &Path,
    output_dir: &Path,
) -> Result<FinalizedBucket, StoreError> {
    let spill_path = spill_dir.join(format!("spill_{bucket_id:02x}.raw"));
    let raw_bytes = fs::read(&spill_path)
        .map_err(|e| StoreError::Custom(format!("read spill {}: {e}", spill_path.display())))?;
    let expected_raw_len = (expected_count as usize)
        .checked_mul(TX_LOCATOR_V2_ENTRY_BYTES)
        .ok_or_else(|| StoreError::Custom("spill byte length overflow".into()))?;
    if raw_bytes.len() != expected_raw_len {
        return Err(StoreError::Custom(format!(
            "spill bucket {bucket_id} byte length {} != expected {expected_raw_len}",
            raw_bytes.len()
        )));
    }
    let mut entries = Vec::with_capacity(expected_count as usize);
    for chunk in raw_bytes.as_chunks::<TX_LOCATOR_V2_ENTRY_BYTES>().0 {
        entries.push(CompactEntry::decode(chunk)?);
    }
    drop(raw_bytes);
    let _ = fs::remove_file(&spill_path);

    entries.sort_unstable();
    entries.dedup();

    let entry_count = entries.len() as u64;
    let page_entries = usize::from(TX_LOCATOR_V2_PAGE_ENTRIES);
    let page_count = if entries.is_empty() {
        0u64
    } else {
        entries.len().div_ceil(page_entries) as u64
    };
    let entries_byte_len = (entries.len() as u64)
        .checked_mul(TX_LOCATOR_V2_ENTRY_BYTES as u64)
        .ok_or_else(|| StoreError::Custom("entries byte length overflow".into()))?;
    let fence_offset = (TX_LOCATOR_V2_HEADER_BYTES as u64)
        .checked_add(entries_byte_len)
        .ok_or_else(|| StoreError::Custom("fence offset overflow".into()))?;

    let filename = bucket_filename_v2(bucket_id);
    let final_path = output_dir.join(&filename);
    let tmp_path = output_dir.join(format!(".{filename}.tmp.{}", std::process::id()));
    let file = File::create(&tmp_path)
        .map_err(|e| StoreError::Custom(format!("create {}: {e}", tmp_path.display())))?;
    let mut writer = BufWriter::with_capacity(256 * 1024, file);
    let mut hasher = Sha256::new();

    // 1. Header (32 bytes)
    let mut hdr = [0u8; TX_LOCATOR_V2_HEADER_BYTES];
    hdr[0..8].copy_from_slice(TX_LOCATOR_V2_MAGIC);
    hdr[8..12].copy_from_slice(&TX_LOCATOR_V2_VERSION.to_le_bytes());
    hdr[12] = bucket_id;
    hdr[13] = 0; // flags
    hdr[14..16].copy_from_slice(&TX_LOCATOR_V2_PAGE_ENTRIES.to_le_bytes());
    hdr[16..24].copy_from_slice(&entry_count.to_le_bytes());
    hdr[24..32].copy_from_slice(&page_count.to_le_bytes());
    writer
        .write_all(&hdr)
        .map_err(|e| StoreError::Custom(format!("write hdr bucket {bucket_id}: {e}")))?;
    hasher.update(hdr);

    // 2. Sorted entry pages + collect per-page fences & CRC32s
    let mut fences = Vec::with_capacity(page_count as usize);
    let mut page_buf = Vec::with_capacity(page_entries * TX_LOCATOR_V2_ENTRY_BYTES);
    for page_slice in entries.chunks(page_entries) {
        page_buf.clear();
        for entry in page_slice {
            page_buf.extend_from_slice(&entry.encode());
        }
        let page_crc32 = crc32fast::hash(&page_buf);
        fences.push(PageFence {
            first_prefix: page_slice[0].prefix,
            page_crc32,
        });
        writer
            .write_all(&page_buf)
            .map_err(|e| StoreError::Custom(format!("write page bucket {bucket_id}: {e}")))?;
        hasher.update(&page_buf);
    }

    // 3. Fence table
    let fence_table: Vec<u8> = fences.into_iter().flat_map(PageFence::encode).collect();
    writer
        .write_all(&fence_table)
        .map_err(|e| StoreError::Custom(format!("write fence bucket {bucket_id}: {e}")))?;
    hasher.update(&fence_table);

    // 4. Footer: fence_offset (8B) hashed, then file_sha256 (32B)
    let fence_off_bytes = fence_offset.to_le_bytes();
    writer
        .write_all(&fence_off_bytes)
        .map_err(|e| StoreError::Custom(format!("write fence_offset bucket {bucket_id}: {e}")))?;
    hasher.update(fence_off_bytes);

    let sha: [u8; 32] = hasher.finalize().into();
    writer
        .write_all(&sha)
        .map_err(|e| StoreError::Custom(format!("write sha bucket {bucket_id}: {e}")))?;
    writer
        .flush()
        .map_err(|e| StoreError::Custom(format!("flush bucket {bucket_id}: {e}")))?;
    let inner = writer
        .into_inner()
        .map_err(|e| StoreError::Custom(format!("into_inner bucket {bucket_id}: {e}")))?;
    inner
        .sync_data()
        .map_err(|e| StoreError::Custom(format!("fsync bucket {bucket_id}: {e}")))?;
    drop(inner);

    fs::rename(&tmp_path, &final_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        StoreError::Custom(format!("publish {}: {e}", final_path.display()))
    })?;

    let file_bytes = (TX_LOCATOR_V2_HEADER_BYTES as u64)
        + entries_byte_len
        + page_count * (TX_LOCATOR_V2_FENCE_BYTES as u64)
        + (TX_LOCATOR_V2_FOOTER_BYTES as u64);
    Ok(FinalizedBucket {
        entry_count,
        page_count,
        sha256_hex: hex::encode(sha),
        fence_crc32c: crc32c(&fence_table),
        file_bytes,
    })
}

#[cfg(unix)]
fn read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> Result<(), StoreError> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
        .map_err(|e| StoreError::Custom(format!("txl2 pread at {offset} ({} B): {e}", buf.len())))
}

#[cfg(not(unix))]
fn read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> Result<(), StoreError> {
    use std::io::{Seek, SeekFrom};
    let mut cloned = file
        .try_clone()
        .map_err(|e| StoreError::Custom(format!("txl2 clone fd: {e}")))?;
    cloned
        .seek(SeekFrom::Start(offset))
        .map_err(|e| StoreError::Custom(format!("txl2 seek {offset}: {e}")))?;
    cloned
        .read_exact(buf)
        .map_err(|e| StoreError::Custom(format!("txl2 read at {offset}: {e}")))
}

struct OpenBucketV2 {
    bucket_id: u8,
    file: Arc<File>,
    entry_count: u64,
    page_entries: usize,
    fences: Vec<PageFence>,
}

/// Thread-safe, O(1)-page-read 256-bucket compact transaction locator (`CompactTxLocatorV2`).
pub struct CompactTxLocatorV2 {
    dir: PathBuf,
    manifest: TxLocatorV2Manifest,
    buckets: Vec<OpenBucketV2>,
}

impl std::fmt::Debug for CompactTxLocatorV2 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompactTxLocatorV2")
            .field("dir", &self.dir)
            .field("first_block", &self.manifest.first_block)
            .field("last_block", &self.manifest.last_block)
            .field("total_transactions", &self.manifest.total_transactions)
            .finish()
    }
}

impl CompactTxLocatorV2 {
    /// Opens a [`CompactTxLocatorV2`] directory, refusing symlinks, validating every bucket's
    /// header, footer, exact file size, and monotonic sparse fence table, which must also match
    /// the CRC32C the manifest gives, if it gives one.
    ///
    /// When `verify_full_sha256` is `true`, streams SHA-256 over all 256 bucket files in
    /// parallel and verifies strict global entry sort order + every page CRC32.
    pub fn open(dir: &Path, verify_full_sha256: bool) -> Result<Self, StoreError> {
        let manifest_path = dir.join(TX_LOCATOR_V2_MANIFEST_FILE);
        let meta = fs::symlink_metadata(&manifest_path)
            .map_err(|e| StoreError::Custom(format!("stat {}: {e}", manifest_path.display())))?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(StoreError::Custom(format!(
                "refusing symlinked or non-file {}",
                manifest_path.display()
            )));
        }
        let raw = fs::read(&manifest_path)
            .map_err(|e| StoreError::Custom(format!("read {}: {e}", manifest_path.display())))?;
        let manifest: TxLocatorV2Manifest = serde_json::from_slice(&raw).map_err(|e| {
            StoreError::Custom(format!("malformed {}: {e}", manifest_path.display()))
        })?;
        if manifest.version != TX_LOCATOR_V2_VERSION {
            return Err(StoreError::Custom(format!(
                "unsupported tx locator v2 version {}",
                manifest.version
            )));
        }
        if manifest.page_entries == 0 {
            return Err(StoreError::Custom(
                "tx locator v2 page_entries must be > 0".into(),
            ));
        }
        if manifest.buckets.len() != 256 {
            return Err(StoreError::Custom(format!(
                "tx locator v2 manifest must list 256 buckets, got {}",
                manifest.buckets.len()
            )));
        }
        if let Some(checksums) = &manifest.fence_crc32c
            && checksums.len() != 256
        {
            return Err(StoreError::Custom(format!(
                "tx locator v2 manifest must list 256 fence checksums, got {}",
                checksums.len()
            )));
        }

        let buckets: Vec<OpenBucketV2> = (0u8..=255u8)
            .into_par_iter()
            .map(|bucket_id| open_single_bucket(dir, &manifest, bucket_id, verify_full_sha256))
            .collect::<Result<Vec<_>, StoreError>>()?;

        Ok(Self {
            dir: dir.to_path_buf(),
            manifest,
            buckets,
        })
    }

    pub fn manifest(&self) -> &TxLocatorV2Manifest {
        &self.manifest
    }

    pub fn first_block(&self) -> BlockNumber {
        self.manifest.first_block
    }

    pub fn last_block(&self) -> BlockNumber {
        self.manifest.last_block
    }

    /// Returns ALL candidate `(block_number, tx_index)` pairs sharing the 72-bit prefix of
    /// `tx_hash` by `pread`-ing ONLY the 1–2 overlapping 16 KiB pages and verifying each page's
    /// CRC32 fail-closed.
    pub fn lookup_candidates(&self, tx_hash: H256) -> Result<Vec<TxLocatorCandidate>, StoreError> {
        let raw = tx_hash.as_bytes();
        let bucket = &self.buckets[usize::from(raw[0])];
        if bucket.entry_count == 0 || bucket.fences.is_empty() {
            return Ok(Vec::new());
        }
        let mut target_prefix = [0u8; 8];
        target_prefix.copy_from_slice(&raw[1..9]);

        // Find the first page whose first_prefix > target_prefix.
        let upper_page = bucket
            .fences
            .partition_point(|f| f.first_prefix <= target_prefix);
        if upper_page == 0 {
            return Ok(Vec::new());
        }
        // Walk left while previous pages could also hold `target_prefix` (for cross-page
        // prefix collisions).
        let mut first_page = upper_page - 1;
        while first_page > 0 && bucket.fences[first_page].first_prefix == target_prefix {
            first_page -= 1;
        }

        let mut candidates = Vec::new();
        for page_idx in first_page..upper_page {
            let page_bytes = read_and_verify_page(bucket, page_idx)?;
            let count = page_bytes.len() / TX_LOCATOR_V2_ENTRY_BYTES;
            // Binary search lower bound for `target_prefix` within this 16 KiB page.
            let mut lo = 0usize;
            let mut hi = count;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let off = mid * TX_LOCATOR_V2_ENTRY_BYTES;
                if &page_bytes[off..off + 8] < target_prefix.as_slice() {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            let mut idx = lo;
            while idx < count {
                let off = idx * TX_LOCATOR_V2_ENTRY_BYTES;
                if &page_bytes[off..off + 8] != target_prefix.as_slice() {
                    break;
                }
                let entry =
                    CompactEntry::decode(&page_bytes[off..off + TX_LOCATOR_V2_ENTRY_BYTES])?;
                candidates.push(TxLocatorCandidate {
                    block_number: u64::from(entry.block_number),
                    tx_index: entry.tx_index,
                });
                idx += 1;
            }
        }
        Ok(candidates)
    }

    /// Looks up `tx_hash` and verifies EVERY candidate against `verify_full_hash` (which must
    /// read the canonical block body and compare the full 32-byte transaction hash).
    pub fn locate_verified<F>(
        &self,
        tx_hash: H256,
        mut verify_full_hash: F,
    ) -> Result<Option<TxLocatorCandidate>, StoreError>
    where
        F: FnMut(TxLocatorCandidate) -> Result<bool, StoreError>,
    {
        for candidate in self.lookup_candidates(tx_hash)? {
            if verify_full_hash(candidate)? {
                return Ok(Some(candidate));
            }
        }
        Ok(None)
    }
}

fn read_and_verify_page(bucket: &OpenBucketV2, page_idx: usize) -> Result<Vec<u8>, StoreError> {
    let fence = bucket.fences.get(page_idx).ok_or_else(|| {
        StoreError::Custom(format!(
            "bucket {} page {page_idx} out of bounds",
            bucket.bucket_id
        ))
    })?;
    let start_entry = (page_idx as u64)
        .checked_mul(bucket.page_entries as u64)
        .ok_or_else(|| StoreError::Custom("page start_entry overflow".into()))?;
    let remaining = bucket.entry_count.saturating_sub(start_entry);
    let count = remaining.min(bucket.page_entries as u64) as usize;
    let byte_len = count
        .checked_mul(TX_LOCATOR_V2_ENTRY_BYTES)
        .ok_or_else(|| StoreError::Custom("page byte_len overflow".into()))?;
    let offset = (TX_LOCATOR_V2_HEADER_BYTES as u64)
        .checked_add(
            start_entry
                .checked_mul(TX_LOCATOR_V2_ENTRY_BYTES as u64)
                .ok_or_else(|| StoreError::Custom("page offset overflow".into()))?,
        )
        .ok_or_else(|| StoreError::Custom("page file offset overflow".into()))?;

    let mut buf = vec![0u8; byte_len];
    read_exact_at(&bucket.file, offset, &mut buf)?;
    let actual_crc = crc32fast::hash(&buf);
    if actual_crc != fence.page_crc32 {
        return Err(StoreError::Custom(format!(
            "CompactTxLocatorV2 bucket {:02x} page {page_idx} CRC32 mismatch ({actual_crc:#010x} != {:#010x})",
            bucket.bucket_id, fence.page_crc32
        )));
    }
    Ok(buf)
}

fn open_single_bucket(
    dir: &Path,
    manifest: &TxLocatorV2Manifest,
    bucket_id: u8,
    verify_full_sha256: bool,
) -> Result<OpenBucketV2, StoreError> {
    let path = dir.join(bucket_filename_v2(bucket_id));
    let meta = fs::symlink_metadata(&path)
        .map_err(|e| StoreError::Custom(format!("stat {}: {e}", path.display())))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(StoreError::Custom(format!(
            "refusing symlinked or non-file bucket {}",
            path.display()
        )));
    }
    let file_len = meta.len();
    let min_len = (TX_LOCATOR_V2_HEADER_BYTES + TX_LOCATOR_V2_FOOTER_BYTES) as u64;
    if file_len < min_len {
        return Err(StoreError::Custom(format!(
            "bucket {:02x} truncated ({file_len} B)",
            bucket_id
        )));
    }

    let file = File::open(&path)
        .map_err(|e| StoreError::Custom(format!("open {}: {e}", path.display())))?;

    let mut hdr = [0u8; TX_LOCATOR_V2_HEADER_BYTES];
    read_exact_at(&file, 0, &mut hdr)?;
    if &hdr[0..8] != TX_LOCATOR_V2_MAGIC {
        return Err(StoreError::Custom(format!(
            "bucket {:02x} invalid magic",
            bucket_id
        )));
    }
    let version = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    if version != TX_LOCATOR_V2_VERSION {
        return Err(StoreError::Custom(format!(
            "bucket {:02x} unsupported version {version}",
            bucket_id
        )));
    }
    if hdr[12] != bucket_id || hdr[13] != 0 {
        return Err(StoreError::Custom(format!(
            "bucket {:02x} header id/flags mismatch",
            bucket_id
        )));
    }
    let page_entries = u16::from_le_bytes([hdr[14], hdr[15]]);
    if page_entries != manifest.page_entries {
        return Err(StoreError::Custom(format!(
            "bucket {:02x} page_entries {page_entries} != manifest {}",
            bucket_id, manifest.page_entries
        )));
    }
    let entry_count = u64::from_le_bytes(
        hdr[16..24]
            .try_into()
            .map_err(|_| StoreError::Custom("bucket entry_count slice".into()))?,
    );
    let page_count = u64::from_le_bytes(
        hdr[24..32]
            .try_into()
            .map_err(|_| StoreError::Custom("bucket page_count slice".into()))?,
    );
    let (exp_entries, exp_pages, ref exp_sha_hex) = manifest.buckets[usize::from(bucket_id)];
    if entry_count != exp_entries || page_count != exp_pages {
        return Err(StoreError::Custom(format!(
            "bucket {:02x} counts ({entry_count}, {page_count}) != manifest ({exp_entries}, {exp_pages})",
            bucket_id
        )));
    }
    let expected_pages = if entry_count == 0 {
        0
    } else {
        entry_count.div_ceil(u64::from(page_entries))
    };
    if page_count != expected_pages {
        return Err(StoreError::Custom(format!(
            "bucket {:02x} page_count {page_count} != derived {expected_pages}",
            bucket_id
        )));
    }

    let entries_len = entry_count
        .checked_mul(TX_LOCATOR_V2_ENTRY_BYTES as u64)
        .ok_or_else(|| StoreError::Custom("entries_len overflow".into()))?;
    let expected_fence_offset = (TX_LOCATOR_V2_HEADER_BYTES as u64)
        .checked_add(entries_len)
        .ok_or_else(|| StoreError::Custom("fence_offset overflow".into()))?;
    let fence_len = page_count
        .checked_mul(TX_LOCATOR_V2_FENCE_BYTES as u64)
        .ok_or_else(|| StoreError::Custom("fence_len overflow".into()))?;
    let expected_file_len = expected_fence_offset
        .checked_add(fence_len)
        .and_then(|n| n.checked_add(TX_LOCATOR_V2_FOOTER_BYTES as u64))
        .ok_or_else(|| StoreError::Custom("file_len overflow".into()))?;
    if file_len != expected_file_len {
        return Err(StoreError::Custom(format!(
            "bucket {:02x} file_len {file_len} != expected {expected_file_len}",
            bucket_id
        )));
    }

    let mut footer = [0u8; TX_LOCATOR_V2_FOOTER_BYTES];
    read_exact_at(
        &file,
        file_len - TX_LOCATOR_V2_FOOTER_BYTES as u64,
        &mut footer,
    )?;
    let fence_offset = u64::from_le_bytes(
        footer[0..8]
            .try_into()
            .map_err(|_| StoreError::Custom("footer fence_offset slice".into()))?,
    );
    if fence_offset != expected_fence_offset {
        return Err(StoreError::Custom(format!(
            "bucket {:02x} footer fence_offset {fence_offset} != {expected_fence_offset}",
            bucket_id
        )));
    }
    if hex::encode(&footer[8..40]) != *exp_sha_hex {
        return Err(StoreError::Custom(format!(
            "bucket {:02x} footer SHA-256 does not match manifest",
            bucket_id
        )));
    }

    // Load and validate monotonic sparse fence table.
    let mut fence_bytes = vec![0u8; fence_len as usize];
    if !fence_bytes.is_empty() {
        read_exact_at(&file, fence_offset, &mut fence_bytes)?;
    }
    if let Some(checksums) = &manifest.fence_crc32c {
        let (expected, actual) = (checksums[usize::from(bucket_id)], crc32c(&fence_bytes));
        if actual != expected {
            return Err(StoreError::Custom(format!(
                "bucket {bucket_id:02x} fence table CRC32C mismatch ({actual:#010x} != {expected:#010x})"
            )));
        }
    }
    let mut fences = Vec::with_capacity(page_count as usize);
    let mut prev_prefix: Option<[u8; 8]> = None;
    for chunk in fence_bytes.as_chunks::<TX_LOCATOR_V2_FENCE_BYTES>().0 {
        let fence = PageFence::decode(chunk)?;
        if let Some(prev) = prev_prefix
            && fence.first_prefix < prev
        {
            return Err(StoreError::Custom(format!(
                "bucket {:02x} non-monotonic fence table",
                bucket_id
            )));
        }
        prev_prefix = Some(fence.first_prefix);
        fences.push(fence);
    }

    // An older manifest has no checksum of the table, and a fence that starts too late would hide
    // the transactions before it: compare each with the entry its page starts with.
    if manifest.fence_crc32c.is_none() {
        for (page_idx, fence) in (0u64..).zip(&fences) {
            let offset = (page_idx * u64::from(page_entries))
                .checked_mul(TX_LOCATOR_V2_ENTRY_BYTES as u64)
                .and_then(|n| n.checked_add(TX_LOCATOR_V2_HEADER_BYTES as u64))
                .ok_or_else(|| StoreError::Custom("page offset overflow".into()))?;
            let mut first_prefix = [0u8; 8];
            read_exact_at(&file, offset, &mut first_prefix)?;
            if first_prefix != fence.first_prefix {
                return Err(StoreError::Custom(format!(
                    "bucket {bucket_id:02x} page {page_idx} fence prefix mismatch"
                )));
            }
        }
    }

    let opened = OpenBucketV2 {
        bucket_id,
        file: Arc::new(file),
        entry_count,
        page_entries: usize::from(page_entries),
        fences,
    };

    if verify_full_sha256 {
        // Stream full-file SHA-256 and check every page CRC32 + global strict sort order.
        let mut reader = File::open(&path)
            .map_err(|e| StoreError::Custom(format!("reopen {}: {e}", path.display())))?;
        let mut hasher = Sha256::new();
        let mut remaining = file_len - 32;
        let mut buf = vec![0u8; 256 * 1024];
        while remaining > 0 {
            let want = (remaining as usize).min(buf.len());
            reader
                .read_exact(&mut buf[..want])
                .map_err(|e| StoreError::Custom(format!("read {}: {e}", path.display())))?;
            hasher.update(&buf[..want]);
            remaining -= want as u64;
        }
        let actual_sha: [u8; 32] = hasher.finalize().into();
        if actual_sha != footer[8..40] {
            return Err(StoreError::Custom(format!(
                "bucket {:02x} full SHA-256 verification failed",
                bucket_id
            )));
        }
        let mut prev_entry: Option<CompactEntry> = None;
        for page_idx in 0..opened.fences.len() {
            let page = read_and_verify_page(&opened, page_idx)?;
            for (i, raw) in page
                .as_chunks::<TX_LOCATOR_V2_ENTRY_BYTES>()
                .0
                .iter()
                .enumerate()
            {
                let entry = CompactEntry::decode(raw)?;
                if i == 0 && entry.prefix != opened.fences[page_idx].first_prefix {
                    return Err(StoreError::Custom(format!(
                        "bucket {:02x} page {page_idx} fence prefix mismatch",
                        bucket_id
                    )));
                }
                if let Some(prev) = prev_entry
                    && entry <= prev
                {
                    return Err(StoreError::Custom(format!(
                        "bucket {:02x} entries out of strict ascending order",
                        bucket_id
                    )));
                }
                prev_entry = Some(entry);
            }
        }
    }

    Ok(opened)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash_with_prefix(bucket: u8, prefix: [u8; 8], tail: u64) -> H256 {
        let mut b = [0u8; 32];
        b[0] = bucket;
        b[1..9].copy_from_slice(&prefix);
        b[24..32].copy_from_slice(&tail.to_be_bytes());
        H256::from(b)
    }

    #[test]
    fn locator_v2_spill_sort_multipage_and_collision_boundary() {
        let dir = tempfile::tempdir().expect("tempdir");
        let spill = dir.path().join("spill");
        let out = dir.path().join("out");

        let mut builder = CompactTxLocatorV2Builder::new(&spill).expect("new builder");
        // Insert 2,500 transactions into bucket 0x42 (spanning 3 pages of 1,170 entries!)
        // PLUS 5 distinct transactions sharing the EXACT same 72-bit prefix right across a page boundary.
        let mut expected = Vec::new();
        let collision_prefix = [0x50, 0, 0, 0, 0, 0, 0, 0];
        for blk in 100..200u64 {
            let mut txs = Vec::new();
            for i in 0..25u64 {
                let id = (blk - 100) * 25 + i;
                let prefix = if (1168..1173).contains(&id) {
                    collision_prefix
                } else {
                    // Spread prefixes below and above 0x50 so collisions sit right on page 0/1 seam.
                    let hi = if id < 1168 { 0x10u64 } else { 0x90u64 };
                    ((hi << 56) | id).to_be_bytes()
                };
                let h = hash_with_prefix(0x42, prefix, id);
                txs.push(h);
                expected.push((h, blk, i as u16));
            }
            builder.push_block(blk, &txs).expect("push block");
        }
        // Also push an empty block at the end.
        builder.push_block(200, &[]).expect("push empty");

        let manifest = builder.finish(&out).expect("finish");
        assert_eq!(manifest.first_block, 100);
        assert_eq!(manifest.last_block, 200);
        assert_eq!(manifest.block_count, 101);
        assert_eq!(manifest.total_transactions, 2500);
        assert_eq!(manifest.buckets[0x42].0, 2500);
        assert_eq!(manifest.buckets[0x42].1, 3); // 2500 / 1170 -> 3 pages

        let locator = CompactTxLocatorV2::open(&out, true).expect("open full verify");
        // Every single transaction resolves cleanly via 1-2 page pread, including all 5 collisions
        // straddling the page 0 / page 1 boundary!
        for &(tx_hash, blk, idx) in &expected {
            let found = locator
                .locate_verified(tx_hash, |cand| {
                    Ok(cand.block_number == blk && cand.tx_index == idx)
                })
                .expect("locate");
            assert_eq!(
                found,
                Some(TxLocatorCandidate {
                    block_number: blk,
                    tx_index: idx
                })
            );
        }
        // Collision prefix returns all 5 candidates across the page boundary.
        let cands = locator
            .lookup_candidates(hash_with_prefix(0x42, collision_prefix, 999_999))
            .expect("lookup collisions");
        assert_eq!(cands.len(), 5);
    }

    /// A fence table that was damaged without getting out of order SHALL be refused by every open
    /// that has its checksum, as it hides transactions from lookups that then find nothing wrong.
    /// A manifest published without checksums SHALL still open.
    #[test]
    fn a_damaged_fence_table_is_refused_by_every_open() {
        const BUCKET: u8 = 0x42;
        const PAGE: u64 = TX_LOCATOR_V2_PAGE_ENTRIES as u64;
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("out");
        let mut builder = CompactTxLocatorV2Builder::new(&dir.path().join("spill")).expect("new");
        // Three pages, of prefixes 10 apart.
        let hash = |id: u64| hash_with_prefix(BUCKET, (id * 10).to_be_bytes(), id);
        for block in 0..25 {
            let hashes: Vec<H256> = (block * 100..(block + 1) * 100).map(hash).collect();
            builder.push_block(block, &hashes).expect("push");
        }
        let manifest = builder.finish(&out).expect("finish");
        assert_eq!(manifest.buckets[usize::from(BUCKET)].1, 3);
        // Where the second page starts.
        let first_of_page = hash(PAGE);

        let manifest_path = out.join(TX_LOCATOR_V2_MANIFEST_FILE);
        let written = fs::read(&manifest_path).expect("read");
        let rewrite = |change: &dyn Fn(&mut serde_json::Value)| {
            let mut manifest = serde_json::from_slice(&written).expect("JSON");
            change(&mut manifest);
            let manifest = serde_json::to_vec(&manifest).expect("JSON");
            fs::write(&manifest_path, manifest).expect("write");
        };
        let without_checksums = |manifest: &mut serde_json::Value| {
            let fields = manifest.as_object_mut().expect("an object");
            fields.remove("fence_crc32c").expect("written");
        };
        let open = |full| CompactTxLocatorV2::open(&out, full).map_err(|err| err.to_string());
        let candidates = |locator: &CompactTxLocatorV2| {
            locator.lookup_candidates(first_of_page).expect("lookup")
        };

        assert_eq!(candidates(&open(false).expect("open")).len(), 1);
        rewrite(&without_checksums);
        for full in [false, true] {
            assert_eq!(candidates(&open(full).expect("an older manifest")).len(), 1);
        }

        // The second page seems to start later than it does.
        let bucket_path = out.join(bucket_filename_v2(BUCKET));
        let intact = fs::read(&bucket_path).expect("read");
        let table = intact.len() - TX_LOCATOR_V2_FOOTER_BYTES - 3 * TX_LOCATOR_V2_FENCE_BYTES;
        let fence = table + TX_LOCATOR_V2_FENCE_BYTES;
        assert_eq!(intact[fence..fence + 8], (PAGE * 10).to_be_bytes());
        let mut damaged = intact.clone();
        damaged[fence..fence + 8].copy_from_slice(&(PAGE * 10 + 1).to_be_bytes());
        fs::write(&bucket_path, &damaged).expect("write");
        let error = open(false).expect_err("a damaged table of an older manifest");
        assert!(
            error.contains("bucket 42 page 1 fence prefix mismatch"),
            "{error}"
        );
        fs::write(&manifest_path, &written).expect("write");
        let error = open(false).expect_err("a damaged table");
        assert!(
            error.contains("bucket 42 fence table CRC32C mismatch"),
            "{error}"
        );
        assert!(open(true).is_err());

        // Nor is any other change of the table taken, or a manifest that lacks a checksum.
        let mut damaged = intact.clone();
        damaged[table + 9] ^= 1;
        fs::write(&bucket_path, &damaged).expect("write");
        assert!(open(false).is_err());
        fs::write(&bucket_path, &intact).expect("write");
        open(false).expect("intact again");
        rewrite(&|manifest| {
            manifest["fence_crc32c"].as_array_mut().expect("list").pop();
        });
        let error = open(false).expect_err("255 checksums");
        assert!(error.contains("256 fence checksums"), "{error}");
    }

    #[test]
    fn locator_v2_rejects_missing_block_and_page_bitflip_fail_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut builder = CompactTxLocatorV2Builder::new(&dir.path().join("spill")).expect("new");
        builder.push_block(10, &[]).expect("10");
        // Skipping block 11 MUST abort fail-closed!
        assert!(builder.push_block(12, &[]).is_err());

        let out = dir.path().join("out");
        let mut builder = CompactTxLocatorV2Builder::new(&dir.path().join("spill2")).expect("new");
        let h = hash_with_prefix(0x07, [1, 2, 3, 4, 5, 6, 7, 8], 1);
        builder.push_block(10, &[h]).expect("10");
        builder.finish(&out).expect("finish");

        // Bitflip inside entry page 0 of bucket 0x07 -> fast open succeeds, lookup CRC32 FAILS,
        // and full SHA-256 open FAILS!
        let bucket_path = out.join(bucket_filename_v2(0x07));
        let mut raw = fs::read(&bucket_path).expect("read");
        raw[TX_LOCATOR_V2_HEADER_BYTES + 2] ^= 0x01;
        fs::write(&bucket_path, &raw).expect("corrupt");

        let fast = CompactTxLocatorV2::open(&out, false).expect("fast open");
        assert!(fast.lookup_candidates(h).is_err());
        assert!(CompactTxLocatorV2::open(&out, true).is_err());
    }
}
