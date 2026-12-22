//! Pillar 3b: Zero-Wire Compact Local Transaction Locator (`CompactTxLocator`).
//!
//! Eliminates downloading the ~152 GiB `transaction_locations` RocksDB column family over the
//! network during Snapshot Sync / HyperSync. Instead, the node builds a compact 256-bucket
//! partitioned index locally from canonical block bodies at **14 bytes per transaction**:
//!
//! - Bucket selection: `tx_hash[0]` (`0x00..=0xFF` -> `bucket_00.txl .. bucket_ff.txl`).
//! - Fixed 14-byte sorted entry:
//!   - `prefix: [u8; 8]` = `tx_hash[1..9]` (combined with bucket byte = 72-bit hash prefix)
//!   - `block_number: u32` (big-endian)
//!   - `tx_index: u16` (big-endian)
//! - Bucket framing: 24-byte header (`ETHXTXL1` magic + version + bucket id + entry count) +
//!   sorted `14 * entry_count` payload + 32-byte SHA-256 integrity footer.
//!
//! **Soundness Guarantee:** `locate_verified` inspects EVERY matching candidate returned by binary
//! search and independently verifies the **full 32-byte transaction hash** against the canonical
//! block body before returning a hit. Even an adversarial 72-bit prefix collision can never return
//! a wrong transaction.

use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

use ethrex_common::{H256, types::BlockNumber};
use ethrex_storage::error::StoreError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const TX_LOCATOR_MAGIC: &[u8; 8] = b"ETHXTXL1";
pub const TX_LOCATOR_VERSION: u32 = 1;
pub const TX_LOCATOR_HEADER_BYTES: usize = 24;
pub const TX_LOCATOR_ENTRY_BYTES: usize = 14;
pub const TX_LOCATOR_FOOTER_BYTES: usize = 32;
pub const TX_LOCATOR_MANIFEST_FILE: &str = "tx_locator_manifest.json";

/// Compact candidate location returned by a prefix binary search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TxLocation {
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
    fn encode(&self) -> [u8; TX_LOCATOR_ENTRY_BYTES] {
        let mut buf = [0u8; TX_LOCATOR_ENTRY_BYTES];
        buf[0..8].copy_from_slice(&self.prefix);
        buf[8..12].copy_from_slice(&self.block_number.to_be_bytes());
        buf[12..14].copy_from_slice(&self.tx_index.to_be_bytes());
        buf
    }

    fn decode(raw: &[u8]) -> Result<Self, StoreError> {
        if raw.len() != TX_LOCATOR_ENTRY_BYTES {
            return Err(StoreError::Custom(format!(
                "invalid tx locator entry length {}",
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

/// Persisted manifest describing a verified 256-bucket [`CompactTxLocator`] directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxLocatorManifest {
    pub version: u32,
    pub min_block: BlockNumber,
    pub max_block: BlockNumber,
    pub total_transactions: u64,
    pub total_bytes_on_disk: u64,
    /// Per-bucket `(entry_count, sha256_hex)` across all 256 buckets (`0..=255`).
    pub buckets: Vec<(u64, String)>,
}

/// Builder that partitions transaction hashes into 256 buckets, sorts each bucket deterministically,
/// and publishes a SHA-256 verified [`CompactTxLocator`] atomically to disk.
#[derive(Debug)]
pub struct CompactTxLocatorBuilder {
    buckets: Vec<Vec<CompactEntry>>,
    min_block: Option<BlockNumber>,
    max_block: Option<BlockNumber>,
    total_transactions: u64,
}

impl Default for CompactTxLocatorBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl CompactTxLocatorBuilder {
    pub fn new() -> Self {
        Self {
            buckets: (0..256).map(|_| Vec::new()).collect(),
            min_block: None,
            max_block: None,
            total_transactions: 0,
        }
    }

    /// Inserts one canonical `(tx_hash, block_number, tx_index)` tuple.
    pub fn insert(
        &mut self,
        tx_hash: H256,
        block_number: BlockNumber,
        tx_index: usize,
    ) -> Result<(), StoreError> {
        let blk_u32 = u32::try_from(block_number).map_err(|_| {
            StoreError::Custom(format!(
                "block number {block_number} exceeds compact tx locator u32 limit"
            ))
        })?;
        let idx_u16 = u16::try_from(tx_index).map_err(|_| {
            StoreError::Custom(format!(
                "tx index {tx_index} at block {block_number} exceeds compact tx locator u16 limit"
            ))
        })?;
        let bytes = tx_hash.as_bytes();
        let bucket = usize::from(bytes[0]);
        let mut prefix = [0u8; 8];
        prefix.copy_from_slice(&bytes[1..9]);
        self.buckets[bucket].push(CompactEntry {
            prefix,
            block_number: blk_u32,
            tx_index: idx_u16,
        });
        self.min_block = Some(match self.min_block {
            Some(m) => m.min(block_number),
            None => block_number,
        });
        self.max_block = Some(match self.max_block {
            Some(m) => m.max(block_number),
            None => block_number,
        });
        self.total_transactions += 1;
        Ok(())
    }

    /// Writes all 256 buckets and `tx_locator_manifest.json` atomically to `dir`.
    pub fn finish(mut self, dir: &Path) -> Result<TxLocatorManifest, StoreError> {
        fs::create_dir_all(dir).map_err(|e| {
            StoreError::Custom(format!(
                "failed to create tx locator dir {}: {e}",
                dir.display()
            ))
        })?;

        let mut bucket_summaries = Vec::with_capacity(256);
        let mut total_bytes_on_disk = 0u64;

        for (bucket_id, entries) in self.buckets.iter_mut().enumerate() {
            entries.sort();
            entries.dedup();

            let mut buf = Vec::with_capacity(
                TX_LOCATOR_HEADER_BYTES
                    + entries.len() * TX_LOCATOR_ENTRY_BYTES
                    + TX_LOCATOR_FOOTER_BYTES,
            );
            buf.extend_from_slice(TX_LOCATOR_MAGIC);
            buf.extend_from_slice(&TX_LOCATOR_VERSION.to_le_bytes());
            buf.push(bucket_id as u8);
            buf.extend_from_slice(&[0u8; 3]);
            buf.extend_from_slice(&(entries.len() as u64).to_le_bytes());
            for entry in entries.iter() {
                buf.extend_from_slice(&entry.encode());
            }
            let digest = Sha256::digest(&buf);
            buf.extend_from_slice(&digest);

            let filename = bucket_filename(bucket_id as u8);
            let final_path = dir.join(&filename);
            let tmp_path = dir.join(format!(".{filename}.tmp.{}", std::process::id()));
            let mut f = File::create(&tmp_path).map_err(|e| {
                StoreError::Custom(format!("failed to create {}: {e}", tmp_path.display()))
            })?;
            f.write_all(&buf).map_err(|e| {
                StoreError::Custom(format!("failed to write {}: {e}", tmp_path.display()))
            })?;
            f.sync_data().map_err(|e| {
                StoreError::Custom(format!("failed to fsync {}: {e}", tmp_path.display()))
            })?;
            drop(f);
            fs::rename(&tmp_path, &final_path).map_err(|e| {
                let _ = fs::remove_file(&tmp_path);
                StoreError::Custom(format!("failed to publish {}: {e}", final_path.display()))
            })?;

            total_bytes_on_disk += buf.len() as u64;
            bucket_summaries.push((entries.len() as u64, hex::encode(digest)));
        }

        let manifest = TxLocatorManifest {
            version: TX_LOCATOR_VERSION,
            min_block: self.min_block.unwrap_or(0),
            max_block: self.max_block.unwrap_or(0),
            total_transactions: self.total_transactions,
            total_bytes_on_disk,
            buckets: bucket_summaries,
        };
        let json = serde_json::to_vec_pretty(&manifest).map_err(|e| {
            StoreError::Custom(format!("failed to serialize tx locator manifest: {e}"))
        })?;
        let manifest_path = dir.join(TX_LOCATOR_MANIFEST_FILE);
        let tmp_manifest = dir.join(format!(
            ".{TX_LOCATOR_MANIFEST_FILE}.tmp.{}",
            std::process::id()
        ));
        let mut mf = File::create(&tmp_manifest).map_err(|e| {
            StoreError::Custom(format!("failed to create {}: {e}", tmp_manifest.display()))
        })?;
        mf.write_all(&json).map_err(|e| {
            StoreError::Custom(format!("failed to write {}: {e}", tmp_manifest.display()))
        })?;
        mf.sync_data().map_err(|e| {
            StoreError::Custom(format!("failed to fsync {}: {e}", tmp_manifest.display()))
        })?;
        drop(mf);
        fs::rename(&tmp_manifest, &manifest_path).map_err(|e| {
            let _ = fs::remove_file(&tmp_manifest);
            StoreError::Custom(format!(
                "failed to publish {}: {e}",
                manifest_path.display()
            ))
        })?;
        if let Ok(d) = File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(manifest)
    }
}

/// Read-only, cryptographically verified 256-bucket compact transaction locator.
#[derive(Debug, Clone)]
pub struct CompactTxLocator {
    dir: PathBuf,
    manifest: TxLocatorManifest,
}

impl CompactTxLocator {
    /// Opens a [`CompactTxLocator`] directory, refusing symlinks and verifying the manifest.
    /// When `verify_all_buckets` is `true`, validates every single bucket's header, exact size,
    /// SHA-256 footer, and strict ascending entry order fail-closed.
    pub fn open(dir: &Path, verify_all_buckets: bool) -> Result<Self, StoreError> {
        let manifest_path = dir.join(TX_LOCATOR_MANIFEST_FILE);
        let meta = fs::symlink_metadata(&manifest_path).map_err(|e| {
            StoreError::Custom(format!("failed to stat {}: {e}", manifest_path.display()))
        })?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(StoreError::Custom(format!(
                "refusing symlinked or non-file {}",
                manifest_path.display()
            )));
        }
        let raw = fs::read(&manifest_path).map_err(|e| {
            StoreError::Custom(format!("failed to read {}: {e}", manifest_path.display()))
        })?;
        let manifest: TxLocatorManifest = serde_json::from_slice(&raw).map_err(|e| {
            StoreError::Custom(format!("malformed {}: {e}", manifest_path.display()))
        })?;
        if manifest.version != TX_LOCATOR_VERSION {
            return Err(StoreError::Custom(format!(
                "unsupported tx locator version {}",
                manifest.version
            )));
        }
        if manifest.buckets.len() != 256 {
            return Err(StoreError::Custom(format!(
                "tx locator manifest must have 256 buckets, got {}",
                manifest.buckets.len()
            )));
        }

        let locator = Self {
            dir: dir.to_path_buf(),
            manifest,
        };
        if verify_all_buckets {
            for b in 0..=255u8 {
                let _ = locator.read_and_verify_bucket(b, true)?;
            }
        }
        Ok(locator)
    }

    pub fn manifest(&self) -> &TxLocatorManifest {
        &self.manifest
    }

    fn read_and_verify_bucket(
        &self,
        bucket_id: u8,
        check_sorted: bool,
    ) -> Result<Vec<u8>, StoreError> {
        let path = self.dir.join(bucket_filename(bucket_id));
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| StoreError::Custom(format!("failed to stat {}: {e}", path.display())))?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(StoreError::Custom(format!(
                "refusing symlinked or non-file bucket {}",
                path.display()
            )));
        }
        let raw = fs::read(&path)
            .map_err(|e| StoreError::Custom(format!("failed to read {}: {e}", path.display())))?;
        let min_len = TX_LOCATOR_HEADER_BYTES + TX_LOCATOR_FOOTER_BYTES;
        if raw.len() < min_len {
            return Err(StoreError::Custom(format!(
                "bucket {bucket_id} truncated ({} bytes)",
                raw.len()
            )));
        }

        let (expected_count, ref expected_sha_hex) = self.manifest.buckets[usize::from(bucket_id)];
        let body_len = raw.len() - TX_LOCATOR_FOOTER_BYTES;
        let body = &raw[..body_len];
        let footer = &raw[body_len..];

        let actual_sha = Sha256::digest(body);
        if actual_sha.as_slice() != footer {
            return Err(StoreError::Custom(format!(
                "bucket {bucket_id} SHA-256 footer mismatch"
            )));
        }
        if hex::encode(actual_sha) != *expected_sha_hex {
            return Err(StoreError::Custom(format!(
                "bucket {bucket_id} SHA-256 does not match manifest"
            )));
        }

        if &body[0..8] != TX_LOCATOR_MAGIC {
            return Err(StoreError::Custom(format!(
                "bucket {bucket_id} invalid magic"
            )));
        }
        let ver = u32::from_le_bytes([body[8], body[9], body[10], body[11]]);
        if ver != TX_LOCATOR_VERSION {
            return Err(StoreError::Custom(format!(
                "bucket {bucket_id} unsupported version {ver}"
            )));
        }
        if body[12] != bucket_id {
            return Err(StoreError::Custom(format!(
                "bucket {bucket_id} header id mismatch: got {}",
                body[12]
            )));
        }
        let count = u64::from_le_bytes([
            body[16], body[17], body[18], body[19], body[20], body[21], body[22], body[23],
        ]);
        if count != expected_count {
            return Err(StoreError::Custom(format!(
                "bucket {bucket_id} entry count {count} != manifest {expected_count}"
            )));
        }
        let expected_body_len = TX_LOCATOR_HEADER_BYTES
            + usize::try_from(count)
                .map_err(|_| StoreError::Custom("bucket count overflow".into()))?
                .checked_mul(TX_LOCATOR_ENTRY_BYTES)
                .ok_or_else(|| StoreError::Custom("bucket byte size overflow".into()))?;
        if body.len() != expected_body_len {
            return Err(StoreError::Custom(format!(
                "bucket {bucket_id} size mismatch: got {} bytes, expected {}",
                body.len(),
                expected_body_len
            )));
        }

        if check_sorted {
            let payload = &body[TX_LOCATOR_HEADER_BYTES..];
            let mut prev: Option<CompactEntry> = None;
            for chunk in payload.as_chunks::<TX_LOCATOR_ENTRY_BYTES>().0 {
                let cur = CompactEntry::decode(chunk)?;
                if let Some(p) = prev
                    && cur <= p
                {
                    return Err(StoreError::Custom(format!(
                        "bucket {bucket_id} entries not strictly ascending"
                    )));
                }
                prev = Some(cur);
            }
        }

        Ok(raw)
    }

    /// Returns ALL `(block_number, tx_index)` candidates matching the 72-bit prefix of `tx_hash`.
    /// Callers MUST verify the full 32-byte transaction hash against the canonical block body
    /// (see [`Self::locate_verified`]).
    pub fn lookup_candidates(&self, tx_hash: H256) -> Result<Vec<TxLocation>, StoreError> {
        let bytes = tx_hash.as_bytes();
        let bucket_id = bytes[0];
        let mut target_prefix = [0u8; 8];
        target_prefix.copy_from_slice(&bytes[1..9]);

        let raw = self.read_and_verify_bucket(bucket_id, false)?;
        let payload = &raw[TX_LOCATOR_HEADER_BYTES..raw.len() - TX_LOCATOR_FOOTER_BYTES];
        let count = payload.len() / TX_LOCATOR_ENTRY_BYTES;
        if count == 0 {
            return Ok(Vec::new());
        }

        // Lower-bound binary search on 8-byte prefix.
        let mut lo = 0usize;
        let mut hi = count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let off = mid * TX_LOCATOR_ENTRY_BYTES;
            let pfx = &payload[off..off + 8];
            if pfx < &target_prefix[..] {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }

        let mut candidates = Vec::new();
        let mut idx = lo;
        while idx < count {
            let off = idx * TX_LOCATOR_ENTRY_BYTES;
            if payload[off..off + 8] != target_prefix[..] {
                break;
            }
            let entry = CompactEntry::decode(&payload[off..off + TX_LOCATOR_ENTRY_BYTES])?;
            candidates.push(TxLocation {
                block_number: u64::from(entry.block_number),
                tx_index: entry.tx_index,
            });
            idx += 1;
        }
        Ok(candidates)
    }

    /// Locates `tx_hash` and independently verifies the **full 32-byte transaction hash** against
    /// the canonical block body via `fetch_tx_hash(block_number, tx_index)`.
    ///
    /// Guarantees zero false positives even under adversarial 72-bit prefix collisions.
    pub fn locate_verified<F>(
        &self,
        tx_hash: H256,
        mut fetch_tx_hash: F,
    ) -> Result<Option<TxLocation>, StoreError>
    where
        F: FnMut(BlockNumber, u16) -> Result<Option<H256>, StoreError>,
    {
        for cand in self.lookup_candidates(tx_hash)? {
            if let Some(actual_hash) = fetch_tx_hash(cand.block_number, cand.tx_index)?
                && actual_hash == tx_hash
            {
                return Ok(Some(cand));
            }
        }
        Ok(None)
    }
}

fn bucket_filename(bucket_id: u8) -> String {
    format!("bucket_{bucket_id:02x}.txl")
}
