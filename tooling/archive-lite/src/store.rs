#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used)]

//! Append-only, CRC32C-checksummed compressed reverse state-diff segment store (`ArchiveLiteStore`).
//!
//! Disk layout inside `dir`:
//! - `archive.lock` — exclusive writer lock preventing concurrent multi-handle / multi-process corruption.
//! - `manifest.almn` — atomic durable commit boundary (`generation`, committed `tip`, active segment length,
//!   and committed `codes.alcd` length).
//! - `diff-00000000.alst`, `diff-00000001.alst`, ... — rotated immutable reverse-diff segments.
//! - `idx-00000000.alix`, `idx-00000001.alix`, ... — per-segment sharded delta-varint change indexes
//!   (strictly bounded in size and O(1) to update per append regardless of chain height).
//! - `codes.alcd` — deduplicated content-addressed bytecode archive (`keccak256(code) == code_hash`),
//!   indexed on open with `O(1)` bytecode RAM overhead and served through a bounded LRU cache.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};

use ethrex_common::{Address, H256, constants::EMPTY_KECCAK_HASH, types::Code};
use lru::LruCache;

use crate::codec::{
    ArchiveManifest, BlockLocation, CODE_ARCHIVE_HEADER_LEN, CodeRecordLoc, CommittedTip,
    MANIFEST_COMMITTED_BYTES, MANIFEST_EMPTY_BYTES, MAX_SHARD_INDEX_FILE_BYTES, RECORD_HEADER_LEN,
    RECORD_TRAILER_LEN, SEGMENT_HEADER_LEN, SegmentHeader, SegmentIndex, decode_code_record,
    decode_manifest, decode_record_frame, decode_record_header, decode_segment_header,
    decode_segment_index, encode_code_archive_header, encode_code_record, encode_manifest,
    encode_record_frame, encode_segment_header, encode_segment_index, scan_code_archive_file,
};
use crate::error::ArchiveLiteError;
use crate::types::{ArchiveLiteConfig, ArchiveLiteStats, PrevAccountState, ReverseBlockDiff};

const LOCK_FILENAME: &str = "archive.lock";
const MANIFEST_FILENAME: &str = "manifest.almn";
const CODE_ARCHIVE_FILENAME: &str = "codes.alcd";
const CODE_CACHE_CAPACITY: usize = 256;

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// In-process registry of currently open canonical archive directories so even same-process double
/// opens fail closed immediately regardless of OS `flock` semantics.
static OPEN_ARCHIVE_DIRS: LazyLock<Mutex<HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Result of an atomic, generation-consistent point lookup in [`ArchiveLiteStore`].
#[derive(Clone, Debug)]
pub(crate) enum SnapshotLookup {
    /// Key was untouched after `target_block` (or `target_block == tip`): read directly from tip.
    UseTip { generation: u64 },
    /// Key was first mutated after `target_block` at `(block_number, location)`.
    RewindAt {
        generation: u64,
        block_number: u64,
        location: BlockLocation,
    },
}

/// Result of an atomic, generation-consistent block-hash lookup in [`ArchiveLiteStore`].
#[derive(Clone, Copy, Debug)]
pub(crate) enum BlockHashLookup {
    /// Canonical hash resolved directly from the archive at the pinned generation.
    Found(H256),
    /// Hash is not inside the archive; caller may fall back to the tip reader starting from
    /// `anchor = Some((base_block, base_block_hash))` when non-empty.
    NeedTipFallback {
        generation: u64,
        anchor: Option<(u64, H256)>,
    },
}

struct StoreState {
    /// Set `true` if a disk write or post-manifest cleanup failed mid-mutation; once set, EVERY
    /// operation on this handle fails closed until the archive is reopened cleanly against
    /// `manifest.almn`.
    needs_recovery: bool,
    manifest: ArchiveManifest,
    manifest_bytes: u64,
    /// Only the active segment's sharded index is retained in memory (sealed shard indexes remain
    /// persisted on disk and are loaded on demand only during multi-segment rollbacks).
    active_segment_index: Option<SegmentIndex>,
    /// Merged in-memory block lookup table (`block_number -> BlockLocation`).
    block_locations: BTreeMap<u64, BlockLocation>,
    /// Merged in-memory sorted account change lists (`Address -> sorted [block_numbers]`).
    account_index: BTreeMap<Address, Vec<u64>>,
    /// Merged in-memory sorted storage change lists (`(Address, Slot) -> sorted [block_numbers]`).
    storage_index: BTreeMap<(Address, H256), Vec<u64>>,
    /// Current total committed byte size of each segment file (`segment_id -> bytes`).
    segment_sizes: BTreeMap<u32, u64>,
    /// Current persisted byte size of each sharded index file (`segment_id -> bytes`).
    index_sizes: BTreeMap<u32, u64>,
    /// On-disk record locations inside `codes.alcd` (`code_hash -> (offset, record_len)`).
    code_locs: BTreeMap<H256, CodeRecordLoc>,
    code_archive_bytes: u64,
}

/// Thread-safe append-only compressed reverse state-diff archive store with `O(log changes)`
/// historical lookups, CRC32C fail-closed integrity, crash-safe `manifest.almn` recovery,
/// per-segment sharded indexes, exclusive writer locking, and atomic reorg rollback.
pub struct ArchiveLiteStore {
    /// Resolved canonical archive directory used consistently for both locking and ALL file I/O.
    dir: PathBuf,
    config: ArchiveLiteConfig,
    /// Exclusive OS file lock held for the lifetime of this store handle.
    _lock_file: File,
    state: RwLock<StoreState>,
    /// Bounded LRU cache keyed by `(block_number, block_hash)` so reorged fork diffs can never
    /// collide with or poison canonical replacement blocks at the same height.
    diff_cache: Mutex<LruCache<(u64, H256), Arc<ReverseBlockDiff>>>,
    /// Bounded LRU cache of verified immutable bytecodes read on demand from `codes.alcd`.
    code_cache: Mutex<LruCache<H256, Code>>,
}

impl Drop for ArchiveLiteStore {
    fn drop(&mut self) {
        if let Ok(mut set) = OPEN_ARCHIVE_DIRS.lock() {
            set.remove(&self.dir);
        }
    }
}

impl ArchiveLiteStore {
    /// Open or create an [`ArchiveLiteStore`] in `dir` with an exclusive writer lock, recovering
    /// any uncommitted crash tails against `manifest.almn` and validating all committed segments,
    /// sharded indexes, and bytecodes fail-closed via CRC32C.
    pub fn open(
        dir: impl AsRef<Path>,
        config: ArchiveLiteConfig,
    ) -> Result<Self, ArchiveLiteError> {
        if config.blocks_per_segment == 0 {
            return Err(ArchiveLiteError::InvalidInput(
                "blocks_per_segment must be >= 1".into(),
            ));
        }
        fs::create_dir_all(dir.as_ref())?;
        let canonical_dir = fs::canonicalize(dir.as_ref())?;

        // 1. Acquire exclusive in-process AND OS-level writer lock on the canonical directory
        //    before inspecting or mutating any files.
        let lock_file = acquire_exclusive_lock(&canonical_dir)?;
        let res = Self::open_locked(canonical_dir.clone(), lock_file, config);
        if res.is_err()
            && let Ok(mut set) = OPEN_ARCHIVE_DIRS.lock()
        {
            set.remove(&canonical_dir);
        }
        res
    }

    fn open_locked(
        dir: PathBuf,
        lock_file: File,
        config: ArchiveLiteConfig,
    ) -> Result<Self, ArchiveLiteError> {
        // Reconcile any abandoned atomic-write temp files left behind by crashed processes
        // under the exclusive directory lock before reading or writing anything.
        cleanup_stale_temp_files(&dir, config.fsync_on_write)?;

        let manifest_path = dir.join(MANIFEST_FILENAME);
        let seg_ids_on_disk = discover_numbered_files(&dir, "diff-", ".alst")?;
        let idx_ids_on_disk = discover_numbered_files(&dir, "idx-", ".alix")?;
        let code_path = dir.join(CODE_ARCHIVE_FILENAME);

        // 2. Load & verify durable commit manifest (bounded metadata check BEFORE allocation!).
        let (manifest, manifest_bytes) = if manifest_path.exists() {
            let meta_len = fs::metadata(&manifest_path)?.len();
            if meta_len != MANIFEST_EMPTY_BYTES as u64
                && meta_len != MANIFEST_COMMITTED_BYTES as u64
            {
                return Err(ArchiveLiteError::Corruption(format!(
                    "manifest.almn size {meta_len} is invalid (expected {MANIFEST_EMPTY_BYTES} or {MANIFEST_COMMITTED_BYTES})"
                )));
            }
            let raw = fs::read(&manifest_path)?;
            let len = raw.len() as u64;
            (decode_manifest(&raw)?, len)
        } else {
            if !seg_ids_on_disk.is_empty() || !idx_ids_on_disk.is_empty() || code_path.exists() {
                return Err(ArchiveLiteError::Corruption(
                    "archive files present without manifest.almn commit boundary".into(),
                ));
            }
            let empty = ArchiveManifest::default();
            let encoded = encode_manifest(&empty);
            let len = encoded.len() as u64;
            atomic_write_file(&manifest_path, &encoded, config.fsync_on_write)?;
            (empty, len)
        };

        // 3. Recover & stream-verify `codes.alcd` against `manifest.committed_code_archive_bytes`.
        let (code_locs, code_archive_bytes) = if manifest.committed_code_archive_bytes == 0 {
            if code_path.exists() {
                fs::remove_file(&code_path)?;
                if config.fsync_on_write {
                    sync_dir(&dir)?;
                }
            }
            (BTreeMap::new(), 0u64)
        } else {
            if !code_path.exists() {
                return Err(ArchiveLiteError::Corruption(format!(
                    "codes.alcd missing (manifest requires {} committed bytes)",
                    manifest.committed_code_archive_bytes
                )));
            }
            let meta_len = fs::metadata(&code_path)?.len();
            if meta_len < manifest.committed_code_archive_bytes {
                return Err(ArchiveLiteError::Corruption(format!(
                    "codes.alcd truncated: {meta_len} < committed {} bytes",
                    manifest.committed_code_archive_bytes
                )));
            }
            if meta_len > manifest.committed_code_archive_bytes {
                let f = OpenOptions::new().write(true).open(&code_path)?;
                f.set_len(manifest.committed_code_archive_bytes)?;
                if config.fsync_on_write {
                    f.sync_all()?;
                }
            }
            let mut reader = BufReader::new(File::open(&code_path)?);
            let locs = scan_code_archive_file(&mut reader, manifest.committed_code_archive_bytes)?;
            (locs, manifest.committed_code_archive_bytes)
        };

        // 4. Recover & verify diff segments and sharded indexes strictly against `manifest.committed`.
        let mut active_segment_index: Option<SegmentIndex> = None;
        let mut block_locations: BTreeMap<u64, BlockLocation> = BTreeMap::new();
        let mut account_index: BTreeMap<Address, Vec<u64>> = BTreeMap::new();
        let mut storage_index: BTreeMap<(Address, H256), Vec<u64>> = BTreeMap::new();
        let mut segment_sizes: BTreeMap<u32, u64> = BTreeMap::new();
        let mut index_sizes: BTreeMap<u32, u64> = BTreeMap::new();

        match manifest.committed {
            None => {
                // Clean up any uncommitted segments or indexes from an interrupted first append
                // or interrupted rollback-to-base.
                let mut removed_any = false;
                for seg_id in seg_ids_on_disk {
                    let p = segment_path(&dir, seg_id);
                    if p.exists() {
                        fs::remove_file(&p)?;
                        removed_any = true;
                    }
                }
                for idx_id in idx_ids_on_disk {
                    let p = index_path(&dir, idx_id);
                    if p.exists() {
                        fs::remove_file(&p)?;
                        removed_any = true;
                    }
                }
                if removed_any && config.fsync_on_write {
                    sync_dir(&dir)?;
                }
            }
            Some(committed) => {
                // Remove any segments / sharded indexes strictly beyond `committed.active_segment_id`
                // (uncommitted rotation or interrupted multi-segment rollback).
                let mut cleaned_stale = false;
                for &seg_id in &seg_ids_on_disk {
                    if seg_id > committed.active_segment_id {
                        fs::remove_file(segment_path(&dir, seg_id))?;
                        cleaned_stale = true;
                    }
                }
                for &idx_id in &idx_ids_on_disk {
                    if idx_id > committed.active_segment_id {
                        fs::remove_file(index_path(&dir, idx_id))?;
                        cleaned_stale = true;
                    }
                }
                if cleaned_stale && config.fsync_on_write {
                    sync_dir(&dir)?;
                }

                // Every committed segment 0..=active_segment_id MUST exist with no gaps.
                let mut next_expected_block = committed.base_block.checked_add(1);
                let mut last_seen_block: Option<u64> = None;
                let mut expected_parent_hash = committed.base_block_hash;

                for seg_id in 0..=committed.active_segment_id {
                    let path = segment_path(&dir, seg_id);
                    if !path.exists() {
                        return Err(ArchiveLiteError::Corruption(format!(
                            "missing committed segment {}",
                            path.display()
                        )));
                    }

                    let idx_file = index_path(&dir, seg_id);
                    let mut recovered_active_tail = false;
                    if seg_id == committed.active_segment_id {
                        let meta_len = fs::metadata(&path)?.len();
                        if meta_len < committed.active_segment_committed_len {
                            return Err(ArchiveLiteError::Corruption(format!(
                                "active segment {} truncated: {meta_len} < committed {}",
                                path.display(),
                                committed.active_segment_committed_len
                            )));
                        }
                        if meta_len > committed.active_segment_committed_len {
                            // Crash-idempotent tail recovery: durably remove the stale active
                            // shard index BEFORE truncating the segment so even a crash mid-recovery
                            // leaves `!idx_file.exists()` and rebuilds cleanly on next open!
                            if idx_file.exists() {
                                fs::remove_file(&idx_file)?;
                                if config.fsync_on_write {
                                    sync_dir(&dir)?;
                                }
                            }
                            let f = OpenOptions::new().write(true).open(&path)?;
                            f.set_len(committed.active_segment_committed_len)?;
                            if config.fsync_on_write {
                                f.sync_all()?;
                            }
                            recovered_active_tail = true;
                        }
                    }

                    let seg_len = fs::metadata(&path)?.len();
                    if seg_len < SEGMENT_HEADER_LEN as u64 {
                        return Err(ArchiveLiteError::Corruption(format!(
                            "truncated segment header in {} ({seg_len} bytes)",
                            path.display()
                        )));
                    }
                    let mut seg_reader = BufReader::new(File::open(&path)?);
                    let mut seg_hdr_bytes = [0u8; SEGMENT_HEADER_LEN];
                    seg_reader.read_exact(&mut seg_hdr_bytes).map_err(|e| {
                        ArchiveLiteError::Corruption(format!(
                            "failed to read segment header in {}: {e}",
                            path.display()
                        ))
                    })?;
                    let hdr = decode_segment_header(&seg_hdr_bytes)?;
                    if hdr.segment_id != seg_id {
                        return Err(ArchiveLiteError::Corruption(format!(
                            "segment {} header reports segment_id {}",
                            path.display(),
                            hdr.segment_id
                        )));
                    }

                    let mut seg_idx = SegmentIndex {
                        segment_id: seg_id,
                        ..Default::default()
                    };
                    let mut offset: u64 = SEGMENT_HEADER_LEN as u64;
                    while offset < seg_len {
                        let remaining = seg_len - offset;
                        if remaining < (RECORD_HEADER_LEN + RECORD_TRAILER_LEN) as u64 {
                            return Err(ArchiveLiteError::Corruption(format!(
                                "truncated committed record tail in {} at offset {offset}",
                                path.display()
                            )));
                        }
                        let mut rec_hdr_bytes = [0u8; RECORD_HEADER_LEN];
                        seg_reader.read_exact(&mut rec_hdr_bytes).map_err(|e| {
                            ArchiveLiteError::Corruption(format!(
                                "failed to read record header in {} at offset {offset}: {e}",
                                path.display()
                            ))
                        })?;
                        let rec_hdr = decode_record_header(&rec_hdr_bytes)?;
                        let record_len = RECORD_HEADER_LEN
                            .checked_add(rec_hdr.compressed_len as usize)
                            .and_then(|v| v.checked_add(RECORD_TRAILER_LEN))
                            .ok_or_else(|| {
                                ArchiveLiteError::Corruption(
                                    "record length overflow on open".into(),
                                )
                            })?;
                        if (record_len as u64) > remaining {
                            return Err(ArchiveLiteError::Corruption(format!(
                                "truncated committed record body in {} at offset {offset}",
                                path.display()
                            )));
                        }
                        let mut frame = vec![0u8; record_len];
                        frame[..RECORD_HEADER_LEN].copy_from_slice(&rec_hdr_bytes);
                        seg_reader
                            .read_exact(&mut frame[RECORD_HEADER_LEN..])
                            .map_err(|e| {
                                ArchiveLiteError::Corruption(format!(
                                    "failed to read record body in {} at offset {offset}: {e}",
                                    path.display()
                                ))
                            })?;
                        let diff = decode_record_frame(&frame)?;
                        let expected_block_num = next_expected_block.ok_or_else(|| {
                            ArchiveLiteError::Corruption("block number overflow on open".into())
                        })?;
                        if diff.block_number != expected_block_num {
                            return Err(ArchiveLiteError::Corruption(format!(
                                "segment {seg_id}: expected block #{expected_block_num}, found #{}",
                                diff.block_number
                            )));
                        }
                        if diff.parent_hash != expected_parent_hash {
                            return Err(ArchiveLiteError::Corruption(format!(
                                "segment {seg_id} block #{}: parent hash mismatch",
                                diff.block_number
                            )));
                        }
                        // Verify archived bytecode availability for every present historical account.
                        for (addr, prev) in &diff.account_diffs {
                            if let PrevAccountState::Present(st) = prev
                                && st.code_hash != *EMPTY_KECCAK_HASH
                                && !code_locs.contains_key(&st.code_hash)
                            {
                                return Err(ArchiveLiteError::Corruption(format!(
                                    "segment {seg_id} block #{}: account {addr:#x} references code_hash {:#x} missing from codes.alcd",
                                    diff.block_number, st.code_hash
                                )));
                            }
                        }

                        let loc = BlockLocation {
                            segment_id: seg_id,
                            offset,
                            record_len: record_len as u32,
                            uncompressed_len: rec_hdr.uncompressed_len,
                            block_hash: diff.block_hash,
                            parent_hash: diff.parent_hash,
                            account_mutations: u32::try_from(diff.account_diffs.len())
                                .unwrap_or(u32::MAX),
                            storage_mutations: u32::try_from(diff.storage_diffs.len())
                                .unwrap_or(u32::MAX),
                        };
                        insert_diff_into_segment_index(&mut seg_idx, &diff, loc);
                        block_locations.insert(diff.block_number, loc);
                        for (addr, _) in &diff.account_diffs {
                            account_index
                                .entry(*addr)
                                .or_default()
                                .push(diff.block_number);
                        }
                        for (addr, slot, _) in &diff.storage_diffs {
                            storage_index
                                .entry((*addr, *slot))
                                .or_default()
                                .push(diff.block_number);
                        }

                        last_seen_block = Some(diff.block_number);
                        expected_parent_hash = diff.block_hash;
                        next_expected_block = diff.block_number.checked_add(1);
                        offset += record_len as u64;
                    }

                    // Validate or reconcile sharded `idx-XXXXXXXX.alix` fail-closed.
                    let idx_len = if recovered_active_tail || !idx_file.exists() {
                        let encoded = encode_segment_index(&seg_idx)?;
                        let len = encoded.len() as u64;
                        atomic_write_file(&idx_file, &encoded, config.fsync_on_write)?;
                        len
                    } else {
                        let (persisted, len) = read_segment_index_checked(&idx_file)?;
                        if persisted != seg_idx {
                            // If a crash occurred during rollback/append leaving a CRC-verified
                            // longer active shard index whose committed prefix matches `seg_idx`
                            // bit-for-bit, reconcile deterministically; any other mismatch fails
                            // closed as corruption!
                            if seg_id == committed.active_segment_id
                                && is_committed_prefix_of(&seg_idx, &persisted, committed.tip_block)
                            {
                                let encoded = encode_segment_index(&seg_idx)?;
                                let new_len = encoded.len() as u64;
                                atomic_write_file(&idx_file, &encoded, config.fsync_on_write)?;
                                new_len
                            } else {
                                return Err(ArchiveLiteError::Corruption(format!(
                                    "sharded index {} does not match verified segment {seg_id}",
                                    idx_file.display()
                                )));
                            }
                        } else {
                            len
                        }
                    };

                    if seg_id == committed.active_segment_id {
                        active_segment_index = Some(seg_idx);
                    }
                    segment_sizes.insert(seg_id, seg_len);
                    index_sizes.insert(seg_id, idx_len);
                }

                // Verify recovered chain tip matches manifest commit boundary bit-for-bit!
                let Some(actual_tip) = last_seen_block else {
                    return Err(ArchiveLiteError::Corruption(
                        "manifest reports committed tip, but segments contain zero blocks".into(),
                    ));
                };
                if actual_tip != committed.tip_block
                    || expected_parent_hash != committed.tip_block_hash
                {
                    return Err(ArchiveLiteError::Corruption(format!(
                        "committed segments end at (#{actual_tip}, {expected_parent_hash:#x}), manifest expects (#{}, {:#x})",
                        committed.tip_block, committed.tip_block_hash
                    )));
                }
            }
        }

        let diff_cache_cap =
            NonZeroUsize::new(config.diff_cache_capacity.max(1)).unwrap_or(NonZeroUsize::MIN);
        let code_cache_cap = NonZeroUsize::new(CODE_CACHE_CAPACITY).unwrap_or(NonZeroUsize::MIN);

        Ok(Self {
            dir,
            config,
            _lock_file: lock_file,
            state: RwLock::new(StoreState {
                needs_recovery: false,
                manifest,
                manifest_bytes,
                active_segment_index,
                block_locations,
                account_index,
                storage_index,
                segment_sizes,
                index_sizes,
                code_locs,
                code_archive_bytes,
            }),
            diff_cache: Mutex::new(LruCache::new(diff_cache_cap)),
            code_cache: Mutex::new(LruCache::new(code_cache_cap)),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn config(&self) -> &ArchiveLiteConfig {
        &self.config
    }

    /// Monotonic archive commit generation (incremented on every `append_block` and `rollback_to`).
    pub fn generation(&self) -> Result<u64, ArchiveLiteError> {
        let g = self.read_state()?;
        check_healthy(&g)?;
        Ok(g.manifest.generation)
    }

    /// Earliest historical block whose post-state is queryable (`first_diff_block - 1`), or `None`
    /// if no diffs have been appended yet.
    pub fn base_block(&self) -> Result<Option<u64>, ArchiveLiteError> {
        let g = self.read_state()?;
        check_healthy(&g)?;
        Ok(g.manifest.committed.map(|c| c.base_block))
    }

    /// Canonical hash of `base_block` (`parent_hash` of the first appended diff).
    pub fn base_block_hash(&self) -> Result<Option<H256>, ArchiveLiteError> {
        let g = self.read_state()?;
        check_healthy(&g)?;
        Ok(g.manifest.committed.map(|c| c.base_block_hash))
    }

    /// Highest canonical block appended to the archive, or `None` if empty.
    pub fn tip_block(&self) -> Result<Option<u64>, ArchiveLiteError> {
        let g = self.read_state()?;
        check_healthy(&g)?;
        Ok(g.manifest.committed.map(|c| c.tip_block))
    }

    /// Canonical hash of `tip_block`, or `None` if empty.
    pub fn tip_block_hash(&self) -> Result<Option<H256>, ArchiveLiteError> {
        let g = self.read_state()?;
        check_healthy(&g)?;
        Ok(g.manifest.committed.map(|c| c.tip_block_hash))
    }

    /// Resolve canonical block hash for any block in `[base_block, tip_block]`.
    pub fn block_hash(&self, block_number: u64) -> Result<Option<H256>, ArchiveLiteError> {
        let g = self.read_state()?;
        check_healthy(&g)?;
        if let Some(c) = g.manifest.committed
            && c.base_block == block_number
        {
            return Ok(Some(c.base_block_hash));
        }
        Ok(g.block_locations.get(&block_number).map(|l| l.block_hash))
    }

    /// Atomically resolve a block hash under a single generation-fenced read lock.
    pub(crate) fn block_hash_snapshot(
        &self,
        requested_block: u64,
        pinned_generation: Option<u64>,
    ) -> Result<BlockHashLookup, ArchiveLiteError> {
        let g = self.read_state()?;
        check_healthy(&g)?;
        if let Some(expected_gen) = pinned_generation
            && g.manifest.generation != expected_gen
        {
            return Err(ArchiveLiteError::TipMismatch(format!(
                "archive generation changed during block hash lookup ({expected_gen} -> {})",
                g.manifest.generation
            )));
        }
        let generation = g.manifest.generation;
        if let Some(c) = g.manifest.committed
            && c.base_block == requested_block
        {
            return Ok(BlockHashLookup::Found(c.base_block_hash));
        }
        if let Some(loc) = g.block_locations.get(&requested_block) {
            return Ok(BlockHashLookup::Found(loc.block_hash));
        }
        Ok(BlockHashLookup::NeedTipFallback {
            generation,
            anchor: g
                .manifest
                .committed
                .map(|c| (c.base_block, c.base_block_hash)),
        })
    }

    /// Return current storage footprint, compression ratio, and mutation counters.
    pub fn stats(&self) -> Result<ArchiveLiteStats, ArchiveLiteError> {
        let g = self.read_state()?;
        check_healthy(&g)?;
        let mut account_mutations: u64 = 0;
        let mut storage_mutations: u64 = 0;
        let mut uncompressed_diff_bytes: u64 = 0;
        for loc in g.block_locations.values() {
            account_mutations = account_mutations.saturating_add(u64::from(loc.account_mutations));
            storage_mutations = storage_mutations.saturating_add(u64::from(loc.storage_mutations));
            uncompressed_diff_bytes =
                uncompressed_diff_bytes.saturating_add(u64::from(loc.uncompressed_len));
        }
        let compressed_segment_bytes: u64 = g.segment_sizes.values().copied().sum();
        let index_file_bytes: u64 = g.index_sizes.values().copied().sum();
        Ok(ArchiveLiteStats {
            base_block: g.manifest.committed.map(|c| c.base_block),
            tip_block: g.manifest.committed.map(|c| c.tip_block),
            blocks_stored: g.block_locations.len() as u64,
            segment_files: g.segment_sizes.len(),
            account_mutations,
            storage_mutations,
            unique_indexed_accounts: g.account_index.len(),
            unique_indexed_slots: g.storage_index.len(),
            archived_codes: g.code_locs.len(),
            uncompressed_diff_bytes,
            compressed_segment_bytes,
            index_file_bytes,
            code_archive_bytes: g.code_archive_bytes,
            manifest_bytes: g.manifest_bytes,
        })
    }

    /// Append one canonical block's reverse state diff to the archive store.
    ///
    /// Crash-safe protocol:
    /// 1. Complete ALL deterministic validation & encoding in memory BEFORE touching disk (so
    ///    invalid diffs or cap violations never leave partial writes or poison the handle).
    /// 2. Append new codes to `codes.alcd` + `fsync`.
    /// 3. Append CRC32C-framed record to active `diff-XXXXXXXX.alst` + `fsync`.
    /// 4. Atomically write only the active segment's sharded `idx-XXXXXXXX.alix` (`O(1)` w.r.t. chain length).
    /// 5. Atomically publish `manifest.almn` (`tmp -> fsync -> rename -> fsync(dir)`).
    ///
    /// If any disk I/O fails once disk mutations begin, this handle is marked `needs_recovery` so
    /// subsequent calls fail closed rather than risking offset drift until reopened cleanly.
    pub fn append_block(&self, diff: &ReverseBlockDiff) -> Result<(), ArchiveLiteError> {
        if diff.block_number == 0 || diff.block_number == u64::MAX {
            return Err(ArchiveLiteError::InvalidInput(
                "reverse block diffs require 1 <= block_number < u64::MAX".into(),
            ));
        }
        diff.validate()?;

        let (frame, uncompressed_len) = encode_record_frame(diff, self.config.codec)?;
        let record_len = u32::try_from(frame.len())
            .map_err(|_| ArchiveLiteError::InvalidInput("encoded record overflows u32".into()))?;

        let mut g = self.write_state()?;
        check_healthy(&g)?;

        // --- Phase 1: 100% pure in-memory validation & encoding (ZERO disk mutations!) ---

        // Enforce strict contiguous canonical continuity.
        let (base_block, base_block_hash) = if let Some(c) = g.manifest.committed {
            let expected_num = c.tip_block.checked_add(1).ok_or_else(|| {
                ArchiveLiteError::ChainContinuity("block number u64 overflow".into())
            })?;
            if diff.block_number != expected_num {
                return Err(ArchiveLiteError::ChainContinuity(format!(
                    "non-contiguous append: expected block #{expected_num}, got #{}",
                    diff.block_number
                )));
            }
            if diff.parent_hash != c.tip_block_hash {
                return Err(ArchiveLiteError::ChainContinuity(format!(
                    "parent hash mismatch at block #{}: expected {:#x}, got {:#x}",
                    diff.block_number, c.tip_block_hash, diff.parent_hash
                )));
            }
            (c.base_block, c.base_block_hash)
        } else {
            (diff.block_number - 1, diff.parent_hash)
        };

        // Enforce bytecode availability invariant: every Present historical account with non-empty
        // `code_hash` MUST be backed by bytecode in `diff.codes` or already archived in `codes.alcd`.
        let diff_code_hashes: HashSet<H256> = diff.codes.iter().map(|(h, _)| *h).collect();
        for (addr, prev) in &diff.account_diffs {
            if let PrevAccountState::Present(st) = prev
                && st.code_hash != *EMPTY_KECCAK_HASH
                && !diff_code_hashes.contains(&st.code_hash)
                && !g.code_locs.contains_key(&st.code_hash)
            {
                return Err(ArchiveLiteError::BytecodeIntegrity(format!(
                    "block #{}: historical account {addr:#x} references code_hash {:#x} absent from both diff.codes and archive codes.alcd",
                    diff.block_number, st.code_hash
                )));
            }
        }

        // Pre-encode all new immutable bytecode records and compute their exact offsets in `codes.alcd`.
        let mut new_code_records: Vec<(H256, Code, Vec<u8>, CodeRecordLoc)> = Vec::new();
        let mut seen_new_codes: HashSet<H256> = HashSet::new();
        let mut next_code_offset = g.code_archive_bytes;
        let creating_code_file = g.code_archive_bytes == 0;
        let mut prepared_code_header = false;
        for (code_hash, bytes) in &diff.codes {
            if *code_hash == *EMPTY_KECCAK_HASH
                || g.code_locs.contains_key(code_hash)
                || !seen_new_codes.insert(*code_hash)
            {
                continue;
            }
            if creating_code_file && !prepared_code_header {
                next_code_offset = next_code_offset
                    .checked_add(CODE_ARCHIVE_HEADER_LEN as u64)
                    .ok_or_else(|| {
                        ArchiveLiteError::InvalidInput("code archive byte length overflow".into())
                    })?;
                prepared_code_header = true;
            }
            let rec = encode_code_record(*code_hash, bytes, self.config.codec)?;
            let rec_len = u32::try_from(rec.len()).map_err(|_| {
                ArchiveLiteError::BytecodeIntegrity("encoded code record overflows u32".into())
            })?;
            let loc = CodeRecordLoc {
                offset: next_code_offset,
                record_len: rec_len,
            };
            next_code_offset = next_code_offset
                .checked_add(u64::from(rec_len))
                .ok_or_else(|| {
                    ArchiveLiteError::InvalidInput("code archive byte length overflow".into())
                })?;
            let verified_code = Code::from_bytecode_unchecked(bytes.clone(), *code_hash);
            new_code_records.push((*code_hash, verified_code, rec, loc));
        }
        let new_code_archive_bytes = next_code_offset;

        // Select active segment (rotating cleanly when `blocks_per_segment` is reached).
        let (seg_id, creating_new_seg) = match g.manifest.committed {
            None => (0u32, true),
            Some(c) => {
                let cur_count = g
                    .active_segment_index
                    .as_ref()
                    .filter(|idx| idx.segment_id == c.active_segment_id)
                    .map(|idx| idx.block_locations.len() as u64)
                    .unwrap_or(0);
                if cur_count >= self.config.blocks_per_segment {
                    let next_id = c.active_segment_id.checked_add(1).ok_or_else(|| {
                        ArchiveLiteError::InvalidInput("segment_id u32 overflow".into())
                    })?;
                    (next_id, true)
                } else {
                    (c.active_segment_id, false)
                }
            }
        };

        let offset = if creating_new_seg {
            SEGMENT_HEADER_LEN as u64
        } else {
            g.segment_sizes.get(&seg_id).copied().unwrap_or(0)
        };
        let new_seg_len = offset
            .checked_add(u64::from(record_len))
            .ok_or_else(|| ArchiveLiteError::InvalidInput("segment byte length overflow".into()))?;

        let loc = BlockLocation {
            segment_id: seg_id,
            offset,
            record_len,
            uncompressed_len,
            block_hash: diff.block_hash,
            parent_hash: diff.parent_hash,
            account_mutations: u32::try_from(diff.account_diffs.len()).map_err(|_| {
                ArchiveLiteError::InvalidInput("account_mutations overflows u32".into())
            })?,
            storage_mutations: u32::try_from(diff.storage_diffs.len()).map_err(|_| {
                ArchiveLiteError::InvalidInput("storage_mutations overflows u32".into())
            })?,
        };

        // Pre-encode active segment's sharded index AND new manifest BEFORE any disk write!
        let mut updated_seg_idx = if creating_new_seg {
            SegmentIndex {
                segment_id: seg_id,
                ..Default::default()
            }
        } else {
            g.active_segment_index
                .as_ref()
                .filter(|idx| idx.segment_id == seg_id)
                .cloned()
                .ok_or_else(|| {
                    ArchiveLiteError::Corruption(format!(
                        "missing active sharded index for segment {seg_id}"
                    ))
                })?
        };
        insert_diff_into_segment_index(&mut updated_seg_idx, diff, loc);
        let encoded_seg_idx = encode_segment_index(&updated_seg_idx)?;
        let new_idx_len = encoded_seg_idx.len() as u64;

        let new_manifest = ArchiveManifest {
            generation: g.manifest.generation.wrapping_add(1),
            committed_code_archive_bytes: new_code_archive_bytes,
            committed: Some(CommittedTip {
                base_block,
                base_block_hash,
                tip_block: diff.block_number,
                tip_block_hash: diff.block_hash,
                active_segment_id: seg_id,
                active_segment_committed_len: new_seg_len,
            }),
        };
        let encoded_manifest = encode_manifest(&new_manifest);
        let new_manifest_bytes = encoded_manifest.len() as u64;

        // --- Phase 2: Disk mutations (any failure marks handle `needs_recovery` fail-closed!) ---
        let disk_res = (|| -> Result<(), ArchiveLiteError> {
            // 2a. Append new immutable bytecodes to `codes.alcd`.
            if !new_code_records.is_empty() {
                let code_path = self.dir.join(CODE_ARCHIVE_FILENAME);
                let mut file = if creating_code_file {
                    OpenOptions::new()
                        .create(true)
                        .write(true)
                        .truncate(true)
                        .open(&code_path)?
                } else {
                    OpenOptions::new().append(true).open(&code_path)?
                };
                if creating_code_file {
                    let hdr = encode_code_archive_header();
                    file.write_all(&hdr)?;
                }
                for (_, _, rec, _) in &new_code_records {
                    file.write_all(rec)?;
                }
                if self.config.fsync_on_write {
                    file.sync_all()?;
                    if creating_code_file {
                        sync_dir(&self.dir)?;
                    }
                }
            }

            // 2b. Write diff record frame to segment file.
            let seg_path = segment_path(&self.dir, seg_id);
            if creating_new_seg {
                let mut file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&seg_path)?;
                let seg_hdr = encode_segment_header(SegmentHeader {
                    version: crate::codec::FORMAT_VERSION,
                    codec: self.config.codec,
                    segment_id: seg_id,
                });
                file.write_all(&seg_hdr)?;
                file.write_all(&frame)?;
                if self.config.fsync_on_write {
                    file.sync_all()?;
                    sync_dir(&self.dir)?;
                }
            } else {
                let mut file = OpenOptions::new().append(true).open(&seg_path)?;
                file.write_all(&frame)?;
                if self.config.fsync_on_write {
                    file.sync_all()?;
                }
            }

            // 2c. Atomically write only the active segment's sharded index `idx-XXXXXXXX.alix`.
            atomic_write_file(
                &index_path(&self.dir, seg_id),
                &encoded_seg_idx,
                self.config.fsync_on_write,
            )?;

            // 2d. Atomically publish the new durable commit boundary `manifest.almn`!
            atomic_write_file(
                &self.dir.join(MANIFEST_FILENAME),
                &encoded_manifest,
                self.config.fsync_on_write,
            )?;
            Ok(())
        })();

        if let Err(err) = disk_res {
            // Disk may now contain uncommitted tail bytes past in-memory offsets; poison this live
            // handle fail-closed so retries cannot append at drifted offsets before reopening.
            g.needs_recovery = true;
            return Err(err);
        }

        // --- Phase 3: Commit in-memory state ONLY AFTER durable manifest swap succeeded! ---
        g.manifest = new_manifest;
        g.manifest_bytes = new_manifest_bytes;
        g.code_archive_bytes = new_code_archive_bytes;
        if let Ok(mut code_cache) = self.code_cache.lock() {
            for (h, verified_code, _, code_loc) in new_code_records {
                g.code_locs.insert(h, code_loc);
                code_cache.put(h, verified_code);
            }
        } else {
            for (h, _, _, code_loc) in new_code_records {
                g.code_locs.insert(h, code_loc);
            }
        }
        g.active_segment_index = Some(updated_seg_idx);
        g.segment_sizes.insert(seg_id, new_seg_len);
        g.index_sizes.insert(seg_id, new_idx_len);
        g.block_locations.insert(diff.block_number, loc);
        for (addr, _) in &diff.account_diffs {
            g.account_index
                .entry(*addr)
                .or_default()
                .push(diff.block_number);
        }
        for (addr, slot, _) in &diff.storage_diffs {
            g.storage_index
                .entry((*addr, *slot))
                .or_default()
                .push(diff.block_number);
        }

        if let Ok(mut cache) = self.diff_cache.lock() {
            let mut cached = diff.clone();
            cached.codes.clear();
            cache.put((diff.block_number, diff.block_hash), Arc::new(cached));
        }

        Ok(())
    }

    /// Atomically roll back the archive to `ancestor_block` on a canonical chain reorg.
    ///
    /// Crash-idempotent protocol:
    /// 1. Pre-compute and encode the rolled-back `manifest.almn` and pruned target shard index
    ///    BEFORE mutating any file on disk.
    /// 2. Atomically publish the rolled-back `manifest.almn` FIRST (commit boundary).
    /// 3. Atomically replace the target segment's `idx-XXXXXXXX.alix` BEFORE truncating the segment,
    ///    then truncate the target segment and delete strictly newer segments/indexes.
    ///    - Crash before step 2: previous archive is 100% intact.
    ///    - Crash between steps 2 and 4: `open()` sees `meta_len > committed_len`, deletes active
    ///      index, truncates segment, deletes stale segments, and rebuilds active index cleanly.
    ///    - Crash after step 3 + truncate: active index ALREADY matches the truncated segment!
    /// 4. If any post-manifest cleanup fails, this handle is marked `needs_recovery` so callers
    ///    cannot observe stale pre-rollback memory state or write past an un-truncated segment tail.
    pub fn rollback_to(&self, ancestor_block: u64) -> Result<u64, ArchiveLiteError> {
        let mut g = self.write_state()?;
        check_healthy(&g)?;

        let Some(committed) = g.manifest.committed else {
            return Err(ArchiveLiteError::BlockOutOfRange(format!(
                "cannot rollback empty archive to block #{ancestor_block}"
            )));
        };
        if ancestor_block < committed.base_block || ancestor_block > committed.tip_block {
            return Err(ArchiveLiteError::BlockOutOfRange(format!(
                "rollback target #{ancestor_block} outside archive range [{}, {}]",
                committed.base_block, committed.tip_block
            )));
        }
        if ancestor_block == committed.tip_block {
            return Ok(0);
        }

        let reverted_blocks = committed.tip_block - ancestor_block;

        if ancestor_block == committed.base_block {
            let new_manifest = ArchiveManifest {
                generation: g.manifest.generation.wrapping_add(1),
                committed_code_archive_bytes: g.code_archive_bytes,
                committed: None,
            };
            let encoded_manifest = encode_manifest(&new_manifest);
            let new_manifest_bytes = encoded_manifest.len() as u64;

            // Publish empty manifest FIRST (commit boundary), then remove all diff segments and
            // sharded indexes (retaining immutable `codes.alcd`). Any I/O error during manifest
            // publication (e.g. post-rename dir sync) or cleanup poisons this handle fail-closed!
            let seg_ids: Vec<u32> = g.segment_sizes.keys().copied().collect();
            let disk_res = (|| -> Result<(), ArchiveLiteError> {
                atomic_write_file(
                    &self.dir.join(MANIFEST_FILENAME),
                    &encoded_manifest,
                    self.config.fsync_on_write,
                )?;
                for seg_id in &seg_ids {
                    let dp = segment_path(&self.dir, *seg_id);
                    if dp.exists() {
                        fs::remove_file(&dp)?;
                    }
                    let ip = index_path(&self.dir, *seg_id);
                    if ip.exists() {
                        fs::remove_file(&ip)?;
                    }
                }
                if self.config.fsync_on_write {
                    sync_dir(&self.dir)?;
                }
                Ok(())
            })();

            if let Err(err) = disk_res {
                g.needs_recovery = true;
                return Err(err);
            }

            g.manifest = new_manifest;
            g.manifest_bytes = new_manifest_bytes;
            g.active_segment_index = None;
            g.block_locations.clear();
            g.account_index.clear();
            g.storage_index.clear();
            g.segment_sizes.clear();
            g.index_sizes.clear();
            return Ok(reverted_blocks);
        }

        let keep_loc = *g.block_locations.get(&ancestor_block).ok_or_else(|| {
            ArchiveLiteError::Corruption(format!(
                "missing block location for rollback target #{ancestor_block}"
            ))
        })?;
        let target_seg = keep_loc.segment_id;
        let truncate_len = keep_loc
            .offset
            .checked_add(u64::from(keep_loc.record_len))
            .ok_or_else(|| ArchiveLiteError::Corruption("truncate offset overflow".into()))?;

        // Prepare pruned sharded index for `target_seg` BEFORE mutating disk!
        let mut pruned_seg_idx = if target_seg == committed.active_segment_id {
            g.active_segment_index
                .as_ref()
                .filter(|idx| idx.segment_id == target_seg)
                .cloned()
                .ok_or_else(|| {
                    ArchiveLiteError::Corruption(format!(
                        "missing active sharded index for segment {target_seg}"
                    ))
                })?
        } else {
            let (loaded, _) = read_segment_index_checked(&index_path(&self.dir, target_seg))?;
            loaded
        };
        prune_segment_index_after(&mut pruned_seg_idx, ancestor_block);
        let encoded_pruned_idx = encode_segment_index(&pruned_seg_idx)?;
        let new_idx_len = encoded_pruned_idx.len() as u64;

        let new_manifest = ArchiveManifest {
            generation: g.manifest.generation.wrapping_add(1),
            committed_code_archive_bytes: g.code_archive_bytes,
            committed: Some(CommittedTip {
                base_block: committed.base_block,
                base_block_hash: committed.base_block_hash,
                tip_block: ancestor_block,
                tip_block_hash: keep_loc.block_hash,
                active_segment_id: target_seg,
                active_segment_committed_len: truncate_len,
            }),
        };
        let encoded_manifest = encode_manifest(&new_manifest);
        let new_manifest_bytes = encoded_manifest.len() as u64;

        // 1. Publish rolled-back manifest FIRST (commit boundary), then replace target shard index,
        //    truncate target segment, and remove stale higher segments/indexes. ANY I/O error
        //    including during manifest publication (e.g. post-rename dir sync) poisons this handle
        //    fail-closed until reopened cleanly.
        let stale_segs: Vec<u32> = g
            .segment_sizes
            .keys()
            .copied()
            .filter(|&id| id > target_seg)
            .collect();
        let disk_res = (|| -> Result<(), ArchiveLiteError> {
            atomic_write_file(
                &self.dir.join(MANIFEST_FILENAME),
                &encoded_manifest,
                self.config.fsync_on_write,
            )?;
            atomic_write_file(
                &index_path(&self.dir, target_seg),
                &encoded_pruned_idx,
                self.config.fsync_on_write,
            )?;
            let target_path = segment_path(&self.dir, target_seg);
            let file = OpenOptions::new().write(true).open(&target_path)?;
            file.set_len(truncate_len)?;
            if self.config.fsync_on_write {
                file.sync_all()?;
            }
            for seg_id in &stale_segs {
                let dp = segment_path(&self.dir, *seg_id);
                if dp.exists() {
                    fs::remove_file(&dp)?;
                }
                let ip = index_path(&self.dir, *seg_id);
                if ip.exists() {
                    fs::remove_file(&ip)?;
                }
            }
            if !stale_segs.is_empty() && self.config.fsync_on_write {
                sync_dir(&self.dir)?;
            }
            Ok(())
        })();

        if let Err(err) = disk_res {
            g.needs_recovery = true;
            return Err(err);
        }

        // 3. Commit in-memory state cleanly.
        g.manifest = new_manifest;
        g.manifest_bytes = new_manifest_bytes;
        for seg_id in &stale_segs {
            g.segment_sizes.remove(seg_id);
            g.index_sizes.remove(seg_id);
        }
        g.active_segment_index = Some(pruned_seg_idx);
        g.segment_sizes.insert(target_seg, truncate_len);
        g.index_sizes.insert(target_seg, new_idx_len);

        let removed_blocks: Vec<u64> = g
            .block_locations
            .range((ancestor_block + 1)..)
            .map(|(&b, _)| b)
            .collect();
        for b in removed_blocks {
            g.block_locations.remove(&b);
        }
        g.account_index.retain(|_, list| {
            let cut = list.partition_point(|&b| b <= ancestor_block);
            list.truncate(cut);
            !list.is_empty()
        });
        g.storage_index.retain(|_, list| {
            let cut = list.partition_point(|&b| b <= ancestor_block);
            list.truncate(cut);
            !list.is_empty()
        });

        Ok(reverted_blocks)
    }

    /// Atomically validate tip consistency, generation pinning, and block range under ONE read
    /// lock, returning the snapshot generation.
    pub(crate) fn validate_snapshot(
        &self,
        target_block: u64,
        live_tip: u64,
        live_tip_hash: H256,
        pinned_generation: Option<u64>,
    ) -> Result<u64, ArchiveLiteError> {
        let g = self.read_state()?;
        check_healthy(&g)?;
        validate_under_lock(&g, target_block, live_tip, live_tip_hash, pinned_generation)?;
        Ok(g.manifest.generation)
    }

    /// Atomically validate tip + generation + range and locate the earliest account mutation
    /// block `> target_block` in `O(log k)` under ONE read lock.
    pub(crate) fn lookup_account_snapshot(
        &self,
        target_block: u64,
        address: Address,
        live_tip: u64,
        live_tip_hash: H256,
        pinned_generation: Option<u64>,
    ) -> Result<SnapshotLookup, ArchiveLiteError> {
        let g = self.read_state()?;
        check_healthy(&g)?;
        let tip_num =
            validate_under_lock(&g, target_block, live_tip, live_tip_hash, pinned_generation)?;
        let generation = g.manifest.generation;
        if target_block == tip_num {
            return Ok(SnapshotLookup::UseTip { generation });
        }
        let Some(list) = g.account_index.get(&address) else {
            return Ok(SnapshotLookup::UseTip { generation });
        };
        let pos = list.partition_point(|&b| b <= target_block);
        let Some(&block_number) = list.get(pos) else {
            return Ok(SnapshotLookup::UseTip { generation });
        };
        let location = *g.block_locations.get(&block_number).ok_or_else(|| {
            ArchiveLiteError::Corruption(format!(
                "missing block location for indexed account block #{block_number}"
            ))
        })?;
        Ok(SnapshotLookup::RewindAt {
            generation,
            block_number,
            location,
        })
    }

    /// Atomically validate tip + generation + range and locate the earliest storage mutation
    /// block `> target_block` in `O(log k)` under ONE read lock.
    pub(crate) fn lookup_storage_snapshot(
        &self,
        target_block: u64,
        address: Address,
        slot: H256,
        live_tip: u64,
        live_tip_hash: H256,
        pinned_generation: Option<u64>,
    ) -> Result<SnapshotLookup, ArchiveLiteError> {
        let g = self.read_state()?;
        check_healthy(&g)?;
        let tip_num =
            validate_under_lock(&g, target_block, live_tip, live_tip_hash, pinned_generation)?;
        let generation = g.manifest.generation;
        if target_block == tip_num {
            return Ok(SnapshotLookup::UseTip { generation });
        }
        let Some(list) = g.storage_index.get(&(address, slot)) else {
            return Ok(SnapshotLookup::UseTip { generation });
        };
        let pos = list.partition_point(|&b| b <= target_block);
        let Some(&block_number) = list.get(pos) else {
            return Ok(SnapshotLookup::UseTip { generation });
        };
        let location = *g.block_locations.get(&block_number).ok_or_else(|| {
            ArchiveLiteError::Corruption(format!(
                "missing block location for indexed storage block #{block_number}"
            ))
        })?;
        Ok(SnapshotLookup::RewindAt {
            generation,
            block_number,
            location,
        })
    }

    /// Load a block's [`ReverseBlockDiff`] at a specific `(block_number, location)` captured at
    /// `expected_generation`.
    ///
    /// Generation-fenced on BOTH LRU cache hits and disk reads (before AND after decoding) so a
    /// concurrent append or rollback fails closed cleanly with [`ArchiveLiteError::TipMismatch`].
    pub(crate) fn load_block_diff_at(
        &self,
        block_number: u64,
        loc: BlockLocation,
        expected_generation: u64,
    ) -> Result<(Arc<ReverseBlockDiff>, bool), ArchiveLiteError> {
        let cache_key = (block_number, loc.block_hash);
        // Release `diff_cache` mutex BEFORE acquiring `state` read lock via `self.generation()`
        // to preserve strict lock ordering (`state` -> `diff_cache`) and eliminate any deadlock
        // with concurrent `append_block` calls!
        let cached_opt = self
            .diff_cache
            .lock()
            .ok()
            .and_then(|mut cache| cache.get(&cache_key).cloned());
        if let Some(cached) = cached_opt {
            let cur_gen = self.generation()?;
            if cur_gen != expected_generation {
                return Err(ArchiveLiteError::TipMismatch(format!(
                    "archive generation changed during cached historical read ({expected_generation} -> {cur_gen})"
                )));
            }
            return Ok((cached, true));
        }

        let path = segment_path(&self.dir, loc.segment_id);
        let read_res = (|| -> Result<Vec<u8>, std::io::Error> {
            let mut file = File::open(&path)?;
            file.seek(SeekFrom::Start(loc.offset))?;
            let mut frame = vec![0u8; loc.record_len as usize];
            file.read_exact(&mut frame)?;
            Ok(frame)
        })();

        // Re-verify generation BEFORE interpreting I/O or decode failures as corruption so a
        // concurrent rollback/truncation returns a clean `TipMismatch`!
        let cur_gen = self.generation()?;
        if cur_gen != expected_generation {
            return Err(ArchiveLiteError::TipMismatch(format!(
                "archive generation changed during historical read ({expected_generation} -> {cur_gen})"
            )));
        }

        let frame = read_res?;
        let diff = decode_record_frame(&frame)?;
        if diff.block_number != block_number || diff.block_hash != loc.block_hash {
            return Err(ArchiveLiteError::Corruption(format!(
                "segment record at {}:{} does not match indexed block #{block_number}",
                path.display(),
                loc.offset
            )));
        }

        // Final post-decode generation fence before returning or caching.
        let post_gen = self.generation()?;
        if post_gen != expected_generation {
            return Err(ArchiveLiteError::TipMismatch(format!(
                "archive generation changed during diff decode ({expected_generation} -> {post_gen})"
            )));
        }

        let arc = Arc::new(diff);
        if let Ok(mut cache) = self.diff_cache.lock() {
            cache.put(cache_key, Arc::clone(&arc));
        }
        Ok((arc, false))
    }

    /// Load verified immutable bytecode by `code_hash` on demand from `codes.alcd` (backed by a
    /// bounded LRU cache).
    pub fn get_code(&self, code_hash: H256) -> Result<Option<Code>, ArchiveLiteError> {
        let loc = {
            let g = self.read_state()?;
            check_healthy(&g)?;
            if code_hash == *EMPTY_KECCAK_HASH {
                return Ok(Some(Code::default()));
            }
            match g.code_locs.get(&code_hash).copied() {
                Some(loc) => loc,
                None => return Ok(None),
            }
        };
        if let Ok(mut cache) = self.code_cache.lock()
            && let Some(cached) = cache.get(&code_hash).cloned()
        {
            return Ok(Some(cached));
        }

        let code_path = self.dir.join(CODE_ARCHIVE_FILENAME);
        let mut file = File::open(&code_path)?;
        file.seek(SeekFrom::Start(loc.offset))?;
        let mut raw_rec = vec![0u8; loc.record_len as usize];
        file.read_exact(&mut raw_rec)?;
        let (decoded_hash, bytecode) = decode_code_record(&raw_rec)?;
        if decoded_hash != code_hash {
            return Err(ArchiveLiteError::Corruption(format!(
                "codes.alcd record at offset {} has hash {decoded_hash:#x}, expected {code_hash:#x}",
                loc.offset
            )));
        }
        let code = Code::from_bytecode_unchecked(bytecode, code_hash);
        if let Ok(mut cache) = self.code_cache.lock() {
            cache.put(code_hash, code.clone());
        }
        Ok(Some(code))
    }

    fn read_state(&self) -> Result<std::sync::RwLockReadGuard<'_, StoreState>, ArchiveLiteError> {
        self.state
            .read()
            .map_err(|_| ArchiveLiteError::Corruption("archive store read lock poisoned".into()))
    }

    fn write_state(&self) -> Result<std::sync::RwLockWriteGuard<'_, StoreState>, ArchiveLiteError> {
        self.state
            .write()
            .map_err(|_| ArchiveLiteError::Corruption("archive store write lock poisoned".into()))
    }
}

fn check_healthy(g: &StoreState) -> Result<(), ArchiveLiteError> {
    if g.needs_recovery {
        return Err(ArchiveLiteError::Corruption(
            "archive store handle requires reopen after a prior disk write or cleanup failure"
                .into(),
        ));
    }
    Ok(())
}

fn validate_under_lock(
    g: &StoreState,
    target_block: u64,
    live_tip: u64,
    live_tip_hash: H256,
    pinned_generation: Option<u64>,
) -> Result<u64, ArchiveLiteError> {
    if let Some(expected_gen) = pinned_generation
        && g.manifest.generation != expected_gen
    {
        return Err(ArchiveLiteError::TipMismatch(format!(
            "archive generation changed during historical call ({expected_gen} -> {})",
            g.manifest.generation
        )));
    }
    match g.manifest.committed {
        Some(c) => {
            if c.tip_block != live_tip {
                return Err(ArchiveLiteError::TipMismatch(format!(
                    "archive tip block #{} != live tip block #{live_tip}",
                    c.tip_block
                )));
            }
            if c.tip_block_hash != live_tip_hash {
                return Err(ArchiveLiteError::TipMismatch(format!(
                    "archive tip hash {:#x} != live tip hash {live_tip_hash:#x}",
                    c.tip_block_hash
                )));
            }
            if target_block < c.base_block || target_block > c.tip_block {
                return Err(ArchiveLiteError::BlockOutOfRange(format!(
                    "block #{target_block} outside queryable archive range [{}, {}]",
                    c.base_block, c.tip_block
                )));
            }
            Ok(c.tip_block)
        }
        None => {
            if target_block != live_tip {
                return Err(ArchiveLiteError::BlockOutOfRange(format!(
                    "empty archive can only serve live tip block #{live_tip} (requested #{target_block})"
                )));
            }
            Ok(live_tip)
        }
    }
}

fn read_segment_index_checked(path: &Path) -> Result<(SegmentIndex, u64), ArchiveLiteError> {
    let meta_len = fs::metadata(path)?.len();
    if meta_len > MAX_SHARD_INDEX_FILE_BYTES as u64 {
        return Err(ArchiveLiteError::Corruption(format!(
            "sharded index {} size ({meta_len} bytes) exceeds cap {MAX_SHARD_INDEX_FILE_BYTES}",
            path.display()
        )));
    }
    let raw = fs::read(path)?;
    let len = raw.len() as u64;
    let decoded = decode_segment_index(&raw)?;
    Ok((decoded, len))
}

fn is_committed_prefix_of(
    committed: &SegmentIndex,
    persisted: &SegmentIndex,
    committed_tip: u64,
) -> bool {
    if persisted.segment_id != committed.segment_id {
        return false;
    }
    if !persisted.block_locations.keys().any(|&b| b > committed_tip) {
        return false;
    }
    let mut pruned = persisted.clone();
    prune_segment_index_after(&mut pruned, committed_tip);
    pruned == *committed
}

fn insert_diff_into_segment_index(
    seg_idx: &mut SegmentIndex,
    diff: &ReverseBlockDiff,
    loc: BlockLocation,
) {
    seg_idx.block_locations.insert(diff.block_number, loc);
    for (addr, _) in &diff.account_diffs {
        seg_idx
            .account_index
            .entry(*addr)
            .or_default()
            .push(diff.block_number);
    }
    for (addr, slot, _) in &diff.storage_diffs {
        seg_idx
            .storage_index
            .entry((*addr, *slot))
            .or_default()
            .push(diff.block_number);
    }
}

fn prune_segment_index_after(seg_idx: &mut SegmentIndex, ancestor_block: u64) {
    let removed: Vec<u64> = seg_idx
        .block_locations
        .range((ancestor_block + 1)..)
        .map(|(&b, _)| b)
        .collect();
    for b in removed {
        seg_idx.block_locations.remove(&b);
    }
    seg_idx.account_index.retain(|_, list| {
        let cut = list.partition_point(|&b| b <= ancestor_block);
        list.truncate(cut);
        !list.is_empty()
    });
    seg_idx.storage_index.retain(|_, list| {
        let cut = list.partition_point(|&b| b <= ancestor_block);
        list.truncate(cut);
        !list.is_empty()
    });
}

fn acquire_exclusive_lock(canonical_dir: &Path) -> Result<File, ArchiveLiteError> {
    {
        let mut set = OPEN_ARCHIVE_DIRS
            .lock()
            .map_err(|_| ArchiveLiteError::Corruption("archive lock registry poisoned".into()))?;
        if !set.insert(canonical_dir.to_path_buf()) {
            return Err(ArchiveLiteError::InvalidInput(format!(
                "archive directory '{}' is already open by another writer handle in this process",
                canonical_dir.display()
            )));
        }
    }

    let lock_path = canonical_dir.join(LOCK_FILENAME);
    let open_res = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path);
    let file = match open_res {
        Ok(f) => f,
        Err(e) => {
            if let Ok(mut set) = OPEN_ARCHIVE_DIRS.lock() {
                set.remove(canonical_dir);
            }
            return Err(e.into());
        }
    };

    if let Err(e) = file.try_lock() {
        if let Ok(mut set) = OPEN_ARCHIVE_DIRS.lock() {
            set.remove(canonical_dir);
        }
        return Err(ArchiveLiteError::InvalidInput(format!(
            "archive directory '{}' is locked by another process: {e}",
            canonical_dir.display()
        )));
    }
    Ok(file)
}

fn segment_path(dir: &Path, segment_id: u32) -> PathBuf {
    dir.join(format!("diff-{segment_id:08}.alst"))
}

fn index_path(dir: &Path, segment_id: u32) -> PathBuf {
    dir.join(format!("idx-{segment_id:08}.alix"))
}

fn discover_numbered_files(
    dir: &Path,
    prefix: &str,
    suffix: &str,
) -> Result<Vec<u32>, ArchiveLiteError> {
    let mut ids = BTreeSet::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if let Some(rest) = name_str.strip_prefix(prefix)
            && let Some(num_str) = rest.strip_suffix(suffix)
            && num_str.len() == 8
            && let Ok(id) = num_str.parse::<u32>()
        {
            ids.insert(id);
        }
    }
    Ok(ids.into_iter().collect())
}

fn cleanup_stale_temp_files(dir: &Path, fsync: bool) -> Result<(), ArchiveLiteError> {
    let mut removed_any = false;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if (name_str.starts_with(".manifest.almn.tmp.") || name_str.starts_with(".idx-"))
            && name_str.contains(".tmp.")
            && entry.file_type()?.is_file()
        {
            fs::remove_file(entry.path())?;
            removed_any = true;
        }
    }
    if removed_any && fsync {
        sync_dir(dir)?;
    }
    Ok(())
}

fn atomic_write_file(path: &Path, bytes: &[u8], fsync: bool) -> Result<(), ArchiveLiteError> {
    let parent = path.parent().ok_or_else(|| {
        ArchiveLiteError::InvalidInput(format!(
            "path '{}' missing parent directory",
            path.display()
        ))
    })?;
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("archive");
    let pid = std::process::id();

    let mut chosen: Option<(PathBuf, File)> = None;
    for _ in 0..64 {
        let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".{base_name}.tmp.{pid}.{seq}"));
        match OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)
        {
            Ok(f) => {
                chosen = Some((tmp_path, f));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    let (tmp_path, mut f) = chosen.ok_or_else(|| {
        ArchiveLiteError::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "exhausted unique temporary filenames while writing {}",
                path.display()
            ),
        ))
    })?;

    let write_res = (|| -> Result<(), ArchiveLiteError> {
        f.write_all(bytes)?;
        if fsync {
            f.sync_all()?;
        }
        drop(f);
        fs::rename(&tmp_path, path)?;
        if fsync {
            sync_dir(parent)?;
        }
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

fn sync_dir(dir: &Path) -> Result<(), ArchiveLiteError> {
    #[cfg(unix)]
    {
        let f = File::open(dir)?;
        f.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}
