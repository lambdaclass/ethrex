//! Bounded-RAM 16-shard disk-spillable map of cryptographically verified contract storage roots.
//!
//! Mainnet exceeds 29.36M non-empty storage contracts — the exact power-of-2 growth cliff where a
//! monolithic `HashMap<H256, H256>` doubles from 2.03 GiB to 4.06 GiB (spiking to 6.09 GiB during
//! reallocation). [`VerifiedStorageRoots`] shards verified roots across 16 prefix shards matching
//! [`SnapFlatStaging`] and spills sealed or overflowing shards to compact sorted 64-byte-record
//! flat files with a tiny sparse index (~3.75 MiB total RAM for 30M contracts), bounding hot RAM
//! strictly under ~200 MiB across cold sync, early overlap, bulk storage, removals, and resume.

use ethrex_common::H256;
use rustc_hash::FxHashMap;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use tracing::warn;

/// Number of prefix shards (`acct.0[0] >> 4`), matching `SnapFlatStaging::SHARD_COUNT`.
pub const VERIFIED_ROOT_SHARDS: usize = 16;

/// Per-shard hot-operation cap before auto-spilling when a spill directory is attached.
/// `100_000` total hot mutations (inserts + removals) is strictly below a `2^17` hashbrown
/// table's resize threshold (`131_072 * 7/8 = 114_688`, ~8.25 MiB), guaranteeing NO shard can
/// ever allocate a `2^18` table even under arbitrary insertion/removal churn (`16 × 8.25 MiB =
/// 132 MiB` absolute upper bound across all 16 shards!).
const MAX_HOT_ENTRIES_PER_SHARD: usize = 100_000;

/// Global hot-operation ceiling across all 16 shards (`<= 1_200_000` active mutations across 16
/// shards -> strictly `<= 132 MiB` worst-case bucket tables + `<= 8 MiB` spill scratch < 150 MiB).
const MAX_TOTAL_HOT_ENTRIES: usize = 1_200_000;

/// Sparse index stride: 1 key per 256 sorted 64-byte records (16 KiB read blocks).
/// For 30M contracts across 16 shards, total sparse-index RAM is `~3.75 MiB`.
const SPARSE_INDEX_STRIDE: usize = 256;

/// Fixed on-disk record size: `32B account_hash || 32B storage_root`.
const RECORD_BYTES: usize = 64;

/// Bounded streaming I/O buffer for shard spills, sequential batch lookups, and checkpoint export
/// (`256 KiB` -> `512 KiB` total during a single sequential spill merge).
const IO_BUF_CAPACITY: usize = 256 * 1024;

static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

#[inline]
pub(crate) fn verified_shard_for_account(acct: H256) -> usize {
    let first = acct.0.first().copied().unwrap_or(0);
    usize::from(first >> 4)
}

/// RAII guard that removes a newly created spill file if compaction fails before commit.
struct UnlinkOnDrop(Option<PathBuf>);

impl UnlinkOnDrop {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for UnlinkOnDrop {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

struct SpilledShard {
    path: PathBuf,
    record_count: usize,
    /// First key of every `SPARSE_INDEX_STRIDE`-record block.
    sparse_index: Vec<H256>,
    /// Largest key stored in this sorted spilled generation for O(1) upper-bound rejection (P2-4).
    max_key: H256,
}

impl std::fmt::Debug for SpilledShard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpilledShard")
            .field("path", &self.path)
            .field("record_count", &self.record_count)
            .field("sparse_blocks", &self.sparse_index.len())
            .finish()
    }
}

impl Drop for SpilledShard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl SpilledShard {
    fn read_exact_at_offset(file: &mut File, buf: &mut [u8], offset: u64) -> io::Result<()> {
        #[cfg(unix)]
        {
            file.read_exact_at(buf, offset)
        }
        #[cfg(not(unix))]
        {
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(buf)
        }
    }

    fn may_contain(&self, acct: &H256) -> bool {
        if self.record_count == 0 {
            return false;
        }
        let Some(&first_key) = self.sparse_index.first() else {
            return false;
        };
        *acct >= first_key && *acct <= self.max_key
    }

    fn get(&self, acct: &H256) -> io::Result<Option<H256>> {
        if !self.may_contain(acct) {
            return Ok(None);
        }
        let mut file = File::open(&self.path)?;
        self.get_with_file(&mut file, acct)
    }

    fn get_with_file(&self, file: &mut File, acct: &H256) -> io::Result<Option<H256>> {
        if self.record_count == 0 || self.sparse_index.is_empty() {
            return Ok(None);
        }
        let Some(&first_key) = self.sparse_index.first() else {
            return Ok(None);
        };
        if *acct < first_key || *acct > self.max_key {
            return Ok(None);
        }
        let block_idx = match self.sparse_index.binary_search(acct) {
            Ok(i) => i,
            Err(ins) => ins.saturating_sub(1),
        };
        let start_rec = block_idx.saturating_mul(SPARSE_INDEX_STRIDE);
        if start_rec >= self.record_count {
            return Ok(None);
        }
        let block_recs = self
            .record_count
            .saturating_sub(start_rec)
            .min(SPARSE_INDEX_STRIDE);
        let byte_len = block_recs.saturating_mul(RECORD_BYTES);
        let byte_off = u64::try_from(start_rec.saturating_mul(RECORD_BYTES))
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "offset overflow"))?;
        let mut buf = vec![0u8; byte_len];
        Self::read_exact_at_offset(file, &mut buf, byte_off)?;

        // Binary search the sorted 64-byte records inside the 16 KiB block.
        let mut lo = 0usize;
        let mut hi = block_recs;
        while lo < hi {
            let mid = lo.saturating_add(hi.saturating_sub(lo) >> 1);
            let rec_off = mid.saturating_mul(RECORD_BYTES);
            let Some(rec) = buf.get(rec_off..rec_off.saturating_add(RECORD_BYTES)) else {
                return Ok(None);
            };
            let Some(key_bytes) = rec.get(..32) else {
                return Ok(None);
            };
            let key = H256::from_slice(key_bytes);
            match key.cmp(acct) {
                std::cmp::Ordering::Equal => {
                    let Some(val_bytes) = rec.get(32..64) else {
                        return Ok(None);
                    };
                    return Ok(Some(H256::from_slice(val_bytes)));
                }
                std::cmp::Ordering::Less => lo = mid.saturating_add(1),
                std::cmp::Ordering::Greater => hi = mid,
            }
        }
        Ok(None)
    }

    /// Return `(start_record_index, byte_offset)` for the first block that may contain `target`.
    fn seek_block_for(&self, first_target: H256) -> (usize, u64) {
        if self.sparse_index.is_empty() {
            return (0, 0);
        }
        let block_idx = match self.sparse_index.binary_search(&first_target) {
            Ok(i) => i,
            Err(ins) => ins.saturating_sub(1),
        };
        let start_rec = block_idx.saturating_mul(SPARSE_INDEX_STRIDE);
        let byte_off = u64::try_from(start_rec.saturating_mul(RECORD_BYTES)).unwrap_or(0);
        (start_rec, byte_off)
    }
}

#[derive(Debug, Default)]
struct VerifiedShard {
    /// Hot overlay: `Some(root)` = live entry overriding disk, `None` = tombstone suppressing disk.
    hot: FxHashMap<H256, Option<H256>>,
    /// Total mutations (inserts + physical removals) applied to `hot` since the last spill/reset.
    /// Bounding `hot_ops < 114_688` mathematically prevents hashbrown from ever growing past a
    /// `2^17`-bucket table even under adversarial insert/remove tombstone churn (P2-1).
    hot_ops: usize,
    spilled: Option<SpilledShard>,
    next_gen: u64,
    /// Exact live entry count in this shard whenever `!len_dirty`.
    exact_len: usize,
    /// Set to `true` when `try_insert_no_prev` inserts into an already-spilled shard without
    /// paying a per-key on-disk `try_get` lookup; cleared automatically on the next `spill_shard`
    /// merge (and resolved exactly on demand if `len()` is queried).
    len_dirty: bool,
}

impl VerifiedShard {
    fn clear(&mut self) {
        self.hot = FxHashMap::default();
        self.hot_ops = 0;
        self.spilled = None;
        self.exact_len = 0;
        self.len_dirty = false;
    }
}

/// 16-shard disk-spillable map of `(account_hash -> verified_storage_root)`.
#[derive(Debug)]
pub struct VerifiedStorageRoots {
    shards: [VerifiedShard; VERIFIED_ROOT_SHARDS],
    spill_dir: Option<PathBuf>,
    instance_id: u64,
    max_hot_per_shard: usize,
    max_total_hot: usize,
    /// Latched on any disk read/spill I/O failure observed through non-fallible convenience
    /// methods so callers calling [`Self::check_healthy`] abort immediately instead of silently
    /// treating I/O failures as missing roots or corrupting checkpoints.
    io_error: Mutex<Option<String>>,
    /// Optional weak handle to active [`SnapFlatStaging`] so transient spill lookups and rewrites
    /// reserve their FDs through `FdBudget` (avoiding `InsufficientHeadroom` races with concurrent
    /// writers/compactions under tight `RLIMIT_NOFILE`).
    staging: Option<Weak<super::flat_staging::SnapFlatStaging>>,
}

impl Default for VerifiedStorageRoots {
    fn default() -> Self {
        Self::new()
    }
}

impl VerifiedStorageRoots {
    /// Create an in-memory 16-shard map (no disk spilling until [`Self::set_spill_dir`] is called).
    pub fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| VerifiedShard::default()),
            spill_dir: None,
            instance_id: NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
            max_hot_per_shard: MAX_HOT_ENTRIES_PER_SHARD,
            max_total_hot: MAX_TOTAL_HOT_ENTRIES,
            io_error: Mutex::new(None),
            staging: None,
        }
    }

    /// Create a 16-shard map backed by disk spilling inside `spill_dir`.
    pub fn with_spill_dir(spill_dir: PathBuf) -> Self {
        let mut map = Self::new();
        map.spill_dir = Some(spill_dir);
        map
    }

    /// Attach (or replace) the spill directory used for bounded-RAM shard spilling.
    pub fn set_spill_dir(&mut self, spill_dir: PathBuf) {
        self.spill_dir = Some(spill_dir);
    }

    /// Attach active [`SnapFlatStaging`] so transient spill opens/rewrites coordinate through
    /// `FdBudget`. Uses a `Weak` reference so no ownership cycle can occur.
    pub(crate) fn attach_staging(&mut self, staging: &Arc<super::flat_staging::SnapFlatStaging>) {
        self.staging = Some(Arc::downgrade(staging));
    }

    fn reserve_spill_fds(
        &self,
        count: usize,
    ) -> io::Result<Option<super::flat_staging::FdReservationGuard>> {
        if count == 0 {
            return Ok(None);
        }
        let Some(staging) = self.staging.as_ref().and_then(Weak::upgrade) else {
            return Ok(None);
        };
        staging
            .reserve_external_fds(count)
            .map(Some)
            .map_err(|e| io::Error::other(e.to_string()))
    }

    fn latch_io_error(&self, ctx: &str, err: &io::Error) {
        warn!(context = ctx, %err, "VerifiedStorageRoots spill I/O error");
        if let Ok(mut guard) = self.io_error.lock()
            && guard.is_none()
        {
            *guard = Some(format!("{ctx}: {err}"));
        }
    }

    /// Returns `Err` if any prior disk read or spill I/O failure was latched on this map.
    pub fn check_healthy(&self) -> io::Result<()> {
        let guard = self
            .io_error
            .lock()
            .map_err(|_| io::Error::other("verified roots io_error lock poisoned"))?;
        if let Some(ref msg) = *guard {
            return Err(io::Error::other(msg.clone()));
        }
        Ok(())
    }

    /// Fallible exact live entry count across all 16 shards (reconciles any dirty spilled shard
    /// via a single bounded disk pass).
    pub fn try_len(&self) -> io::Result<usize> {
        self.check_healthy()?;
        let mut total = 0usize;
        for shard_idx in 0..VERIFIED_ROOT_SHARDS {
            total = total.saturating_add(self.shard_exact_len(shard_idx)?);
        }
        Ok(total)
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.try_len().unwrap_or(0)
    }

    /// Fallible emptiness check that propagates spilled-shard reconciliation I/O errors instead
    /// of masking them as empty (P0-2).
    pub fn try_is_empty(&self) -> io::Result<bool> {
        self.check_healthy()?;
        let mut has_ambiguous_dirty = false;
        for shard in &self.shards {
            if !shard.len_dirty {
                if shard.exact_len > 0 {
                    return Ok(false);
                }
                continue;
            }
            if shard.hot.values().any(Option::is_some) {
                return Ok(false);
            }
            if shard
                .spilled
                .as_ref()
                .is_some_and(|sp| sp.record_count > shard.hot.len())
            {
                return Ok(false);
            }
            if shard.spilled.is_some() {
                has_ambiguous_dirty = true;
            }
        }
        if has_ambiguous_dirty {
            Ok(self.try_len()? == 0)
        } else {
            Ok(true)
        }
    }

    /// Conservative infallible emptiness check: returns `false` if dirty-shard reconciliation
    /// fails so an unreadable spill can never be treated as an empty map.
    pub fn is_empty(&self) -> bool {
        self.try_is_empty().unwrap_or(false)
    }

    fn shard_exact_len(&self, shard_idx: usize) -> io::Result<usize> {
        let Some(shard) = self.shards.get(shard_idx) else {
            return Ok(0);
        };
        if !shard.len_dirty {
            return Ok(shard.exact_len);
        }
        let Some(ref spilled) = shard.spilled else {
            return Ok(shard.hot.values().filter(|v| v.is_some()).count());
        };
        if shard.hot.is_empty() {
            return Ok(spilled.record_count);
        }
        let mut hot_sorted: Vec<(H256, bool)> =
            shard.hot.iter().map(|(&k, v)| (k, v.is_some())).collect();
        hot_sorted.sort_unstable_by_key(|&(k, _)| k);
        let in_spilled = self.spilled_presence_for_sorted_keys(shard_idx, spilled, &hot_sorted)?;
        let mut live = spilled.record_count;
        for ((_, is_live), on_disk) in hot_sorted.into_iter().zip(in_spilled) {
            match (on_disk, is_live) {
                (true, false) => live = live.saturating_sub(1),
                (false, true) => live = live.saturating_add(1),
                (true, true) | (false, false) => {}
            }
        }
        Ok(live)
    }

    fn spilled_presence_for_sorted_keys(
        &self,
        shard_idx: usize,
        spilled: &SpilledShard,
        sorted_hot: &[(H256, bool)],
    ) -> io::Result<Vec<bool>> {
        let mut present = Vec::with_capacity(sorted_hot.len());
        let mut in_range: usize = 0;
        let mut first_in_range: Option<H256> = None;
        let mut last_in_range = H256::zero();
        for &(acct, _) in sorted_hot {
            if acct > spilled.max_key {
                break;
            }
            if first_in_range.is_none() {
                first_in_range = Some(acct);
            }
            last_in_range = acct;
            in_range = in_range.saturating_add(1);
        }
        let Some(first_disk_acct) = first_in_range else {
            present.resize(sorted_hot.len(), false);
            return Ok(present);
        };
        let _fd_guard = self.reserve_spill_fds(1).inspect_err(|err| {
            self.latch_io_error("verified roots len fd reserve", err);
        })?;
        let (start_rec, seek_off) = spilled.seek_block_for(first_disk_acct);
        let (end_rec, _) = spilled.seek_block_for(last_in_range);
        let start_block = start_rec / SPARSE_INDEX_STRIDE;
        let end_block = end_rec / SPARSE_INDEX_STRIDE;
        let block_span = end_block.saturating_sub(start_block).saturating_add(1);
        if in_range <= 64 || block_span > in_range.saturating_mul(4) {
            let mut open_file: Option<File> = None;
            for &(acct, _) in sorted_hot {
                if acct > spilled.max_key {
                    present.push(false);
                    continue;
                }
                let file = match open_file.as_mut() {
                    Some(f) => f,
                    None => {
                        let opened = File::open(&spilled.path).inspect_err(|err| {
                            self.latch_io_error("verified roots len sparse open", err);
                        })?;
                        open_file.insert(opened)
                    }
                };
                let found = spilled
                    .get_with_file(file, &acct)
                    .inspect_err(|err| {
                        self.latch_io_error("verified roots len sparse lookup", err);
                    })?
                    .is_some();
                present.push(found);
            }
            return Ok(present);
        }
        let mut file = File::open(&spilled.path).inspect_err(|err| {
            self.latch_io_error("verified roots len open", err);
        })?;
        file.seek(SeekFrom::Start(seek_off)).inspect_err(|err| {
            self.latch_io_error("verified roots len seek", err);
        })?;
        let expected_remaining = spilled.record_count.saturating_sub(start_rec);
        let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, file);
        let mut records_read: usize = 0;
        let mut read_one = |r: &mut BufReader<File>| -> io::Result<Option<(H256, H256)>> {
            let rec = read_next_record(r).inspect_err(|err| {
                self.latch_io_error("verified roots len read", err);
            })?;
            match rec {
                Some(pair) => {
                    records_read = records_read.saturating_add(1);
                    Ok(Some(pair))
                }
                None => {
                    if records_read != expected_remaining {
                        let err = io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            format!(
                                "verified roots shard {shard_idx} truncated during len scan: expected {expected_remaining}, read {records_read}"
                            ),
                        );
                        self.latch_io_error("verified roots len eof check", &err);
                        return Err(err);
                    }
                    Ok(None)
                }
            }
        };
        let mut disk_rec = read_one(&mut reader)?;
        for &(acct, _) in sorted_hot {
            if acct > spilled.max_key {
                present.push(false);
                continue;
            }
            while let Some((dk, _)) = disk_rec {
                if dk < acct {
                    disk_rec = read_one(&mut reader)?;
                } else {
                    break;
                }
            }
            present.push(matches!(disk_rec, Some((dk, _)) if dk == acct));
        }
        Ok(present)
    }

    /// Returns `true` if any shard currently has an on-disk spill file (even if all spilled
    /// entries are logically shadowed by hot tombstones).
    #[inline]
    pub fn has_spilled_shards(&self) -> bool {
        self.shards.iter().any(|s| s.spilled.is_some())
    }

    /// Returns `true` if `shard_idx` currently has an on-disk spill file.
    #[inline]
    pub fn has_spilled_shard(&self, shard_idx: usize) -> bool {
        self.shards
            .get(shard_idx)
            .is_some_and(|s| s.spilled.is_some())
    }

    /// Conservative check whether applying `additional_ops` mutations could trigger any disk
    /// spill (used by async callers to decide whether to offload mutation batches off Tokio).
    #[inline]
    pub fn could_spill_on_ops(&self, additional_ops: usize) -> bool {
        if self.spill_dir.is_none() || additional_ops == 0 {
            return false;
        }
        if self.total_hot_entries().saturating_add(additional_ops) >= self.max_total_hot
            || self.total_hot_ops().saturating_add(additional_ops) >= self.max_total_hot
        {
            return true;
        }
        self.shards.iter().any(|s| {
            s.hot.len().saturating_add(additional_ops) >= self.max_hot_per_shard
                || s.hot_ops.saturating_add(additional_ops) >= self.max_hot_per_shard
        })
    }

    #[cfg(test)]
    pub(crate) fn set_test_spill_limits(&mut self, max_hot_per_shard: usize, max_total_hot: usize) {
        self.max_hot_per_shard = max_hot_per_shard.max(1);
        self.max_total_hot = max_total_hot.max(1);
    }

    #[inline]
    pub fn total_hot_entries(&self) -> usize {
        self.shards.iter().map(|s| s.hot.len()).sum()
    }

    #[inline]
    fn total_hot_ops(&self) -> usize {
        self.shards.iter().map(|s| s.hot_ops).sum()
    }

    /// Fallible point lookup that propagates spilled-shard I/O errors instead of masking them.
    pub fn try_get(&self, acct: &H256) -> io::Result<Option<H256>> {
        self.check_healthy()?;
        let idx = verified_shard_for_account(*acct);
        let Some(shard) = self.shards.get(idx) else {
            return Ok(None);
        };
        if let Some(entry) = shard.hot.get(acct) {
            return Ok(*entry);
        }
        let Some(ref spilled) = shard.spilled else {
            return Ok(None);
        };
        if !spilled.may_contain(acct) {
            return Ok(None);
        }
        let _fd_guard = self.reserve_spill_fds(1).inspect_err(|err| {
            self.latch_io_error("verified roots point fd reserve", err);
        })?;
        match spilled.get(acct) {
            Ok(val) => Ok(val),
            Err(err) => {
                self.latch_io_error("verified roots point read", &err);
                Err(err)
            }
        }
    }

    /// Fast O(1) hot-only presence check: returns `Some(bool)` when resolved without disk I/O
    /// (hot hit/tombstone, unspilled shard, or outside `[first_key, max_key]`), or `None` if an
    /// on-disk spill lookup is required.
    #[inline]
    pub fn contains_key_hot(&self, acct: &H256) -> Option<bool> {
        let idx = verified_shard_for_account(*acct);
        let shard = self.shards.get(idx)?;
        if let Some(entry) = shard.hot.get(acct) {
            return Some(entry.is_some());
        }
        match shard.spilled {
            None => Some(false),
            Some(ref spilled) if !spilled.may_contain(acct) => Some(false),
            Some(_) => None,
        }
    }

    #[inline]
    pub fn contains_key(&self, acct: &H256) -> bool {
        self.get(acct).is_some()
    }

    /// Convenience point lookup; latches any underlying spill I/O error for [`Self::check_healthy`].
    #[inline]
    pub fn get(&self, acct: &H256) -> Option<H256> {
        self.try_get(acct).ok().flatten()
    }

    /// Enforce per-shard and global hot-mutation caps across insertions, overrides, and removals.
    fn enforce_hot_limits(&mut self, touched_shard: usize) -> io::Result<()> {
        if self.spill_dir.is_none() {
            return Ok(());
        }
        let shard_over = self.shards.get(touched_shard).is_some_and(|s| {
            s.hot.len() >= self.max_hot_per_shard || s.hot_ops >= self.max_hot_per_shard
        });
        if shard_over {
            self.reset_or_spill_shard(touched_shard)?;
        }
        while self.total_hot_entries() >= self.max_total_hot
            || self.total_hot_ops() >= self.max_total_hot
        {
            let Some((largest_idx, largest_weight)) = self
                .shards
                .iter()
                .enumerate()
                .map(|(i, s)| (i, s.hot_ops.max(s.hot.len())))
                .max_by_key(|&(_, w)| w)
            else {
                break;
            };
            if largest_weight == 0 {
                break;
            }
            self.reset_or_spill_shard(largest_idx)?;
        }
        Ok(())
    }

    fn reset_or_spill_shard(&mut self, shard_idx: usize) -> io::Result<()> {
        if self.shards.get(shard_idx).is_some_and(|s| s.hot.is_empty()) {
            if let Some(shard) = self.shards.get_mut(shard_idx) {
                shard.hot = FxHashMap::default();
                shard.hot_ops = 0;
            }
            return Ok(());
        }
        self.spill_shard(shard_idx)
    }

    /// Fast monotonic import path for sorted checkpoint manifests (P2-2): inserts a key that the
    /// caller guarantees is strictly greater than every key previously inserted into its shard
    /// (avoiding per-entry point lookups into previously spilled shard generations), while still
    /// enforcing all hot-memory spill bounds.
    pub fn try_insert_fresh_sorted(&mut self, acct: H256, root: H256) -> io::Result<()> {
        self.check_healthy()?;
        let idx = verified_shard_for_account(acct);
        if let Some(shard) = self.shards.get_mut(idx) {
            shard.hot.insert(acct, Some(root));
            shard.hot_ops = shard.hot_ops.saturating_add(1);
            if !shard.len_dirty {
                shard.exact_len = shard.exact_len.saturating_add(1);
            }
        }
        if let Err(err) = self.enforce_hot_limits(idx) {
            self.latch_io_error("verified roots auto-spill on sorted insert", &err);
            return Err(err);
        }
        Ok(())
    }

    /// High-throughput O(1) RAM insertion for callers that do not need the previous value
    /// (e.g., `record_verified_storage_root` across 30M+ Mainnet contracts). Completely avoids
    /// per-insert spilled-shard `File::open()` + `/proc/self/fd` probes; exact shard cardinality
    /// is reconciled automatically on the next `spill_shard` merge (or on demand by [`Self::len`]).
    pub fn try_insert_no_prev(&mut self, acct: H256, root: H256) -> io::Result<()> {
        self.check_healthy()?;
        let idx = verified_shard_for_account(acct);
        if let Some(shard) = self.shards.get_mut(idx) {
            let prev_hot = shard.hot.insert(acct, Some(root));
            shard.hot_ops = shard.hot_ops.saturating_add(1);
            if shard.spilled.is_none() {
                if prev_hot.flatten().is_none() {
                    shard.exact_len = shard.exact_len.saturating_add(1);
                }
            } else if !matches!(prev_hot, Some(Some(_))) {
                shard.len_dirty = true;
            }
        }
        if let Err(err) = self.enforce_hot_limits(idx) {
            self.latch_io_error("verified roots auto-spill on blind insert", &err);
            return Err(err);
        }
        Ok(())
    }

    /// Convenience wrapper over [`Self::try_insert_no_prev`] that latches any spill error for
    /// [`Self::check_healthy`].
    pub fn insert_no_prev(&mut self, acct: H256, root: H256) {
        let _ = self.try_insert_no_prev(acct, root);
    }

    /// Fallible insertion that enforces per-shard and global hot-memory bounds and preserves
    /// the hot overlay atomically if a spill fails.
    pub fn try_insert(&mut self, acct: H256, root: H256) -> io::Result<Option<H256>> {
        self.check_healthy()?;
        let idx = verified_shard_for_account(acct);
        let has_spilled = self.shards.get(idx).is_some_and(|s| s.spilled.is_some());
        let prev = if !has_spilled {
            self.shards
                .get(idx)
                .and_then(|s| s.hot.get(&acct).copied().flatten())
        } else {
            self.try_get(&acct)?
        };
        if let Some(shard) = self.shards.get_mut(idx) {
            shard.hot.insert(acct, Some(root));
            shard.hot_ops = shard.hot_ops.saturating_add(1);
            if prev.is_none() && !shard.len_dirty {
                shard.exact_len = shard.exact_len.saturating_add(1);
            }
        }
        if let Err(err) = self.enforce_hot_limits(idx) {
            self.latch_io_error("verified roots auto-spill on insert", &err);
            return Err(err);
        }
        Ok(prev)
    }

    pub fn insert(&mut self, acct: H256, root: H256) -> Option<H256> {
        self.try_insert(acct, root).unwrap_or_default()
    }

    /// Fallible removal that enforces the exact same hot-memory spill limits on tombstones as
    /// insertions. If reading the spilled generation fails, defensively installs the tombstone
    /// anyway (so a stale root can NEVER reappear) and latches & returns the I/O error.
    pub fn try_remove(&mut self, acct: &H256) -> io::Result<Option<H256>> {
        self.check_healthy()?;
        let idx = verified_shard_for_account(*acct);
        let has_spilled = self.shards.get(idx).is_some_and(|s| s.spilled.is_some());
        if !has_spilled {
            let prev = self.shards.get_mut(idx).and_then(|s| {
                let p = s.hot.remove(acct).flatten();
                if p.is_some() {
                    s.hot_ops = s.hot_ops.saturating_add(1);
                    if !s.len_dirty {
                        s.exact_len = s.exact_len.saturating_sub(1);
                    }
                }
                p
            });
            if prev.is_some()
                && let Err(err) = self.enforce_hot_limits(idx)
            {
                self.latch_io_error("verified roots auto-spill on unspilled remove", &err);
                return Err(err);
            }
            return Ok(prev);
        }

        let prev_res = self.try_get(acct);
        match prev_res {
            Ok(Some(prev_val)) => {
                if let Some(shard) = self.shards.get_mut(idx) {
                    shard.hot.insert(*acct, None);
                    shard.hot_ops = shard.hot_ops.saturating_add(1);
                    if !shard.len_dirty {
                        shard.exact_len = shard.exact_len.saturating_sub(1);
                    }
                }
                if let Err(err) = self.enforce_hot_limits(idx) {
                    self.latch_io_error("verified roots auto-spill on remove", &err);
                    return Err(err);
                }
                Ok(Some(prev_val))
            }
            Ok(None) => Ok(None),
            Err(err) => {
                // Defensive tombstone: even on a transient read error, prevent the spilled root
                // from ever reappearing once reads recover, and latch the error!
                if let Some(shard) = self.shards.get_mut(idx) {
                    shard.hot.insert(*acct, None);
                    shard.len_dirty = true;
                }
                self.latch_io_error("verified roots remove pre-read", &err);
                Err(err)
            }
        }
    }

    pub fn remove(&mut self, acct: &H256) -> Option<H256> {
        self.try_remove(acct).unwrap_or_default()
    }

    pub fn clear(&mut self) {
        for shard in &mut self.shards {
            shard.clear();
        }
        if let Ok(mut guard) = self.io_error.lock() {
            *guard = None;
        }
    }

    /// Merge another [`VerifiedStorageRoots`] into `self`. If `self` is empty, performs an `O(1)`
    /// zero-copy move (preserving spill files and avoiding any map reallocation!). When merging
    /// into a non-empty destination, reads source spill shards in bounded FD-budgeted chunks
    /// (closing each source descriptor before inserting into `self`) so source reads never nest
    /// with destination auto-spills.
    pub fn extend_from(&mut self, other: VerifiedStorageRoots) -> io::Result<()> {
        self.check_healthy()?;
        other.check_healthy()?;
        if other.try_is_empty()? {
            return Ok(());
        }
        if self.try_is_empty()? {
            let preferred_spill = self.spill_dir.clone().or(other.spill_dir.clone());
            *self = other;
            if self.spill_dir.is_none() {
                self.spill_dir = preferred_spill;
            }
            return Ok(());
        }
        const MERGE_CHUNK_RECORDS: usize = 16_384;
        for (shard_idx, shard) in other.shards.iter().enumerate() {
            if shard.hot.is_empty() && shard.spilled.is_none() {
                continue;
            }
            if let Some(ref spilled) = shard.spilled {
                let mut offset_recs: usize = 0;
                while offset_recs < spilled.record_count {
                    let take = spilled
                        .record_count
                        .saturating_sub(offset_recs)
                        .min(MERGE_CHUNK_RECORDS);
                    let mut chunk = Vec::with_capacity(take);
                    {
                        let _fd_guard = other.reserve_spill_fds(1).inspect_err(|err| {
                            other.latch_io_error("verified roots extend_from fd reserve", err);
                        })?;
                        let mut file = File::open(&spilled.path).inspect_err(|err| {
                            other.latch_io_error("verified roots extend_from open", err);
                        })?;
                        let byte_off = u64::try_from(offset_recs.saturating_mul(RECORD_BYTES))
                            .map_err(|_| {
                                io::Error::new(io::ErrorKind::InvalidData, "offset overflow")
                            })?;
                        file.seek(SeekFrom::Start(byte_off)).inspect_err(|err| {
                            other.latch_io_error("verified roots extend_from seek", err);
                        })?;
                        let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, file);
                        for _ in 0..take {
                            let Some((dk, dv)) =
                                read_next_record(&mut reader).inspect_err(|err| {
                                    other.latch_io_error("verified roots extend_from read", err);
                                })?
                            else {
                                let err = io::Error::new(
                                    io::ErrorKind::UnexpectedEof,
                                    format!(
                                        "verified root merge shard {shard_idx} truncated at record {offset_recs}"
                                    ),
                                );
                                other.latch_io_error("verified roots extend_from eof", &err);
                                return Err(err);
                            };
                            offset_recs = offset_recs.saturating_add(1);
                            if !shard.hot.contains_key(&dk) {
                                chunk.push((dk, dv));
                            }
                        }
                        if offset_recs == spilled.record_count {
                            let trailing = read_next_record(&mut reader).inspect_err(|err| {
                                other.latch_io_error("verified roots extend_from eof verify", err);
                            })?;
                            if trailing.is_some() {
                                let err = io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    format!(
                                        "verified root merge shard {shard_idx} has trailing records beyond {}",
                                        spilled.record_count
                                    ),
                                );
                                other.latch_io_error("verified roots extend_from trailing", &err);
                                return Err(err);
                            }
                        }
                    }
                    for (acct, root) in chunk {
                        self.try_insert_no_prev(acct, root)?;
                    }
                }
            }
            for (&acct, &root_opt) in &shard.hot {
                if let Some(root) = root_opt {
                    self.try_insert_no_prev(acct, root)?;
                }
            }
        }
        Ok(())
    }

    /// Atomically spill `shard_idx`'s hot overlay merged with any prior spilled run to a compact
    /// sorted file and immediately release the hot HashMap allocation.
    ///
    /// **Failure atomicity:** Never mutates `shard.hot` or `shard.spilled` until the new generation
    /// file is written, flushed, and successfully reopened for reading. Any failure leaves
    /// `shard.hot`, `shard.spilled`, and `self.len` completely untouched and removes the partial
    /// output file via [`UnlinkOnDrop`].
    pub fn spill_shard(&mut self, shard_idx: usize) -> io::Result<()> {
        self.check_healthy()?;
        let Some(spill_dir) = self.spill_dir.clone() else {
            return Ok(());
        };
        let (is_empty, need_fds) = match self.shards.get(shard_idx) {
            Some(s) => (s.hot.is_empty(), if s.spilled.is_some() { 2 } else { 1 }),
            None => return Ok(()),
        };
        if is_empty {
            return Ok(());
        }
        let _fd_guard = self.reserve_spill_fds(need_fds)?;
        let Some(shard) = self.shards.get_mut(shard_idx) else {
            return Ok(());
        };
        fs::create_dir_all(&spill_dir)?;

        // Copy overlay without draining so any I/O failure leaves `shard.hot` 100% intact!
        let mut hot_entries: Vec<(H256, Option<H256>)> =
            shard.hot.iter().map(|(&k, &v)| (k, v)).collect();
        hot_entries.sort_unstable_by_key(|(k, _)| *k);

        let generation = shard.next_gen.saturating_add(1);
        let out_path = spill_dir.join(format!(
            "verified_roots_{}_s{:02}_g{}.bin",
            self.instance_id, shard_idx, generation
        ));
        let mut cleanup_guard = UnlinkOnDrop::new(out_path.clone());

        let out_file = File::create(&out_path)?;
        let mut writer = BufWriter::with_capacity(IO_BUF_CAPACITY, out_file);
        let mut sparse_index: Vec<H256> = Vec::new();
        let mut record_count: usize = 0;
        let mut max_key = H256::zero();

        let mut emit = |acct: H256, root: H256| -> io::Result<()> {
            if record_count.is_multiple_of(SPARSE_INDEX_STRIDE) {
                sparse_index.push(acct);
            }
            max_key = acct;
            writer.write_all(&acct.0)?;
            writer.write_all(&root.0)?;
            record_count = record_count.saturating_add(1);
            Ok(())
        };

        let mut hot_iter = hot_entries.into_iter().peekable();
        if let Some(ref prev_spilled) = shard.spilled {
            let prev_file = File::open(&prev_spilled.path)?;
            let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, prev_file);
            let mut disk_read: usize = 0;
            let mut disk_rec = read_next_record(&mut reader)?;
            if disk_rec.is_some() {
                disk_read = disk_read.saturating_add(1);
            }

            loop {
                match (disk_rec, hot_iter.peek().copied()) {
                    (Some((dk, dv)), Some((hk, hv_opt))) => match dk.cmp(&hk) {
                        std::cmp::Ordering::Less => {
                            emit(dk, dv)?;
                            disk_rec = read_next_record(&mut reader)?;
                            if disk_rec.is_some() {
                                disk_read = disk_read.saturating_add(1);
                            }
                        }
                        std::cmp::Ordering::Equal => {
                            let _ = hot_iter.next();
                            if let Some(hv) = hv_opt {
                                emit(hk, hv)?;
                            }
                            disk_rec = read_next_record(&mut reader)?;
                            if disk_rec.is_some() {
                                disk_read = disk_read.saturating_add(1);
                            }
                        }
                        std::cmp::Ordering::Greater => {
                            let _ = hot_iter.next();
                            if let Some(hv) = hv_opt {
                                emit(hk, hv)?;
                            }
                        }
                    },
                    (Some((dk, dv)), None) => {
                        emit(dk, dv)?;
                        disk_rec = read_next_record(&mut reader)?;
                        if disk_rec.is_some() {
                            disk_read = disk_read.saturating_add(1);
                        }
                    }
                    (None, Some((hk, hv_opt))) => {
                        let _ = hot_iter.next();
                        if let Some(hv) = hv_opt {
                            emit(hk, hv)?;
                        }
                    }
                    (None, None) => break,
                }
            }
            if disk_read != prev_spilled.record_count {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!(
                        "verified root spill shard {shard_idx} truncated: expected {} records, read {disk_read}",
                        prev_spilled.record_count
                    ),
                ));
            }
        } else {
            for (hk, hv_opt) in hot_iter {
                if let Some(hv) = hv_opt {
                    emit(hk, hv)?;
                }
            }
        }

        writer.flush()?;
        drop(writer);

        if record_count == 0 {
            // `cleanup_guard` removes the empty output file on drop; commit empty spilled state.
            shard.next_gen = generation;
            shard.spilled = None;
            shard.hot = FxHashMap::default();
            shard.hot_ops = 0;
            shard.exact_len = 0;
            shard.len_dirty = false;
        } else {
            // Commit point: every fallible step succeeded. Disarm guard and install new generation
            // (dropping any old `SpilledShard` automatically unlinks the superseded generation).
            // Open spill files transiently on demand rather than retaining 16 persistent FDs.
            cleanup_guard.disarm();
            shard.next_gen = generation;
            shard.spilled = Some(SpilledShard {
                path: out_path,
                record_count,
                sparse_index,
                max_key,
            });
            shard.hot = FxHashMap::default();
            shard.hot_ops = 0;
            shard.exact_len = record_count;
            shard.len_dirty = false;
        }
        Ok(())
    }

    /// Fallible sequential batch lookup for sorted `account_hash` keys belonging to `shard_idx`.
    /// Uses pure `O(1)` HashMap lookups when `shard_idx` is not spilled, or a single sequential
    /// `64 KiB` `BufReader` merge-scan when spilled (zero per-key random `pread` syscalls!).
    /// Reserves 1 FD via attached `FdBudget` when opening a spill file.
    pub fn try_lookup_sorted_shard_keys(
        &self,
        shard_idx: usize,
        sorted_keys: &[H256],
    ) -> io::Result<Vec<Option<H256>>> {
        self.try_lookup_sorted_shard_keys_inner(shard_idx, sorted_keys, true)
    }

    fn try_lookup_sorted_shard_keys_inner(
        &self,
        shard_idx: usize,
        sorted_keys: &[H256],
        reserve_fd: bool,
    ) -> io::Result<Vec<Option<H256>>> {
        self.check_healthy()?;
        let mut results = Vec::with_capacity(sorted_keys.len());
        let Some(shard) = self.shards.get(shard_idx) else {
            results.resize(sorted_keys.len(), None);
            return Ok(results);
        };
        let Some(ref spilled) = shard.spilled else {
            for acct in sorted_keys {
                results.push(shard.hot.get(acct).copied().flatten());
            }
            return Ok(results);
        };
        let Some(&first_acct) = sorted_keys.first() else {
            return Ok(results);
        };
        // P2-3 + P2-4: Evaluate density strictly over unresolved keys inside the spilled range
        // (`!hot.contains_key && acct <= max_key`) so mixed batches (e.g. 1 in-range key + 2,047
        // above-max keys) NEVER trigger a 114 MiB full-shard scan!
        let mut in_range_unresolved: usize = 0;
        let mut first_unresolved: Option<H256> = None;
        let mut last_unresolved = first_acct;
        for &acct in sorted_keys {
            if acct > spilled.max_key {
                break;
            }
            if !shard.hot.contains_key(&acct) {
                if first_unresolved.is_none() {
                    first_unresolved = Some(acct);
                }
                last_unresolved = acct;
                in_range_unresolved = in_range_unresolved.saturating_add(1);
            }
        }
        let Some(first_disk_acct) = first_unresolved else {
            for acct in sorted_keys {
                results.push(shard.hot.get(acct).copied().flatten());
            }
            return Ok(results);
        };

        let _fd_guard = if reserve_fd {
            self.reserve_spill_fds(1).inspect_err(|err| {
                self.latch_io_error("verified roots batch fd reserve", err);
            })?
        } else {
            None
        };

        let (start_rec, seek_off) = spilled.seek_block_for(first_disk_acct);
        let (end_rec, _) = spilled.seek_block_for(last_unresolved);
        let start_block = start_rec / SPARSE_INDEX_STRIDE;
        let end_block = end_rec / SPARSE_INDEX_STRIDE;
        let block_span = end_block.saturating_sub(start_block).saturating_add(1);
        // Sparse batches across widely separated unresolved keys jump directly to each key's
        // 16 KiB sparse-index block instead of linearly streaming intervening records!
        if in_range_unresolved <= 64 || block_span > in_range_unresolved.saturating_mul(4) {
            let mut open_file: Option<File> = None;
            for &acct in sorted_keys {
                if let Some(hot_val) = shard.hot.get(&acct) {
                    results.push(*hot_val);
                    continue;
                }
                if acct > spilled.max_key {
                    results.push(None);
                    continue;
                }
                let file = match open_file.as_mut() {
                    Some(f) => f,
                    None => {
                        let opened = File::open(&spilled.path).inspect_err(|err| {
                            self.latch_io_error("verified roots sparse batch open", err);
                        })?;
                        open_file.insert(opened)
                    }
                };
                let val = spilled.get_with_file(file, &acct).inspect_err(|err| {
                    self.latch_io_error("verified roots sparse batch lookup", err);
                })?;
                results.push(val);
            }
            return Ok(results);
        }

        let mut file = File::open(&spilled.path).inspect_err(|err| {
            self.latch_io_error("verified roots batch open", err);
        })?;
        file.seek(SeekFrom::Start(seek_off)).inspect_err(|err| {
            self.latch_io_error("verified roots batch seek", err);
        })?;

        let expected_remaining = spilled.record_count.saturating_sub(start_rec);
        let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, file);
        let mut records_read: usize = 0;
        let mut read_one = |r: &mut BufReader<File>| -> io::Result<Option<(H256, H256)>> {
            let rec = read_next_record(r).inspect_err(|err| {
                self.latch_io_error("verified roots batch read", err);
            })?;
            match rec {
                Some(pair) => {
                    records_read = records_read.saturating_add(1);
                    Ok(Some(pair))
                }
                None => {
                    if records_read != expected_remaining {
                        let err = io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            format!(
                                "verified roots shard {shard_idx} truncated during batch read: expected {expected_remaining}, read {records_read}"
                            ),
                        );
                        self.latch_io_error("verified roots batch eof check", &err);
                        return Err(err);
                    }
                    Ok(None)
                }
            }
        };

        let mut disk_rec = read_one(&mut reader)?;
        for &acct in sorted_keys {
            if let Some(hot_val) = shard.hot.get(&acct) {
                results.push(*hot_val);
                continue;
            }
            if acct > spilled.max_key {
                results.push(None);
                continue;
            }
            while let Some((dk, _)) = disk_rec {
                if dk < acct {
                    disk_rec = read_one(&mut reader)?;
                } else {
                    break;
                }
            }
            match disk_rec {
                Some((dk, dv)) if dk == acct => results.push(Some(dv)),
                _ => results.push(None),
            }
        }
        Ok(results)
    }

    /// Convenience wrapper over [`Self::try_lookup_sorted_shard_keys`] for `(account_hash, root)` slices.
    pub fn try_lookup_sorted_shard_batch(
        &self,
        shard_idx: usize,
        sorted_pairs: &[(H256, H256)],
    ) -> io::Result<Vec<Option<H256>>> {
        let keys: Vec<H256> = sorted_pairs.iter().map(|&(k, _)| k).collect();
        self.try_lookup_sorted_shard_keys(shard_idx, &keys)
    }

    /// Variant of [`Self::try_lookup_sorted_shard_batch`] for callers (such as resumed shard scans)
    /// that ALREADY hold a pre-reserved FD inside an active [`LiveAccountIter`] lease, avoiding
    /// nested `FdBudget` reservations.
    pub fn try_lookup_sorted_shard_batch_pre_reserved(
        &self,
        shard_idx: usize,
        sorted_pairs: &[(H256, H256)],
    ) -> io::Result<Vec<Option<H256>>> {
        let keys: Vec<H256> = sorted_pairs.iter().map(|&(k, _)| k).collect();
        self.try_lookup_sorted_shard_keys_inner(shard_idx, &keys, false)
    }

    /// Stream every live `(account_hash, verified_storage_root)` entry across all 16 shards in
    /// sorted key order with bounded scratch memory (used by `commit_manifest` checkpoint export).
    pub fn try_for_each_entry(
        &self,
        mut f: impl FnMut(H256, H256) -> io::Result<()>,
    ) -> io::Result<()> {
        self.check_healthy()?;
        for (shard_idx, shard) in self.shards.iter().enumerate() {
            if shard.hot.is_empty() && shard.spilled.is_none() {
                continue;
            }
            let mut hot_entries: Vec<(H256, Option<H256>)> =
                shard.hot.iter().map(|(&k, &v)| (k, v)).collect();
            hot_entries.sort_unstable_by_key(|(k, _)| *k);

            let mut hot_iter = hot_entries.into_iter().peekable();
            if let Some(ref spilled) = shard.spilled {
                let file = File::open(&spilled.path)?;
                let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, file);
                let mut disk_read: usize = 0;
                let mut disk_rec = read_next_record(&mut reader)?;
                if disk_rec.is_some() {
                    disk_read = disk_read.saturating_add(1);
                }
                loop {
                    match (disk_rec, hot_iter.peek().copied()) {
                        (Some((dk, dv)), Some((hk, hv_opt))) => match dk.cmp(&hk) {
                            std::cmp::Ordering::Less => {
                                f(dk, dv)?;
                                disk_rec = read_next_record(&mut reader)?;
                                if disk_rec.is_some() {
                                    disk_read = disk_read.saturating_add(1);
                                }
                            }
                            std::cmp::Ordering::Equal => {
                                let _ = hot_iter.next();
                                if let Some(hv) = hv_opt {
                                    f(hk, hv)?;
                                }
                                disk_rec = read_next_record(&mut reader)?;
                                if disk_rec.is_some() {
                                    disk_read = disk_read.saturating_add(1);
                                }
                            }
                            std::cmp::Ordering::Greater => {
                                let _ = hot_iter.next();
                                if let Some(hv) = hv_opt {
                                    f(hk, hv)?;
                                }
                            }
                        },
                        (Some((dk, dv)), None) => {
                            f(dk, dv)?;
                            disk_rec = read_next_record(&mut reader)?;
                            if disk_rec.is_some() {
                                disk_read = disk_read.saturating_add(1);
                            }
                        }
                        (None, Some((hk, hv_opt))) => {
                            let _ = hot_iter.next();
                            if let Some(hv) = hv_opt {
                                f(hk, hv)?;
                            }
                        }
                        (None, None) => break,
                    }
                }
                if disk_read != spilled.record_count {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!(
                            "verified root export shard {shard_idx} truncated: expected {}, read {disk_read}",
                            spilled.record_count
                        ),
                    ));
                }
                continue;
            }
            for (hk, hv_opt) in hot_iter {
                if let Some(hv) = hv_opt {
                    f(hk, hv)?;
                }
            }
        }
        Ok(())
    }
}

fn read_next_record(reader: &mut BufReader<File>) -> io::Result<Option<(H256, H256)>> {
    let mut buf = [0u8; RECORD_BYTES];
    let mut filled = 0usize;
    while filled < RECORD_BYTES {
        let Some(slice) = buf.get_mut(filled..) else {
            break;
        };
        let n = reader.read(slice)?;
        if n == 0 {
            if filled == 0 {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated verified root spill record",
            ));
        }
        filled = filled.saturating_add(n);
    }
    let Some(k_bytes) = buf.get(..32) else {
        return Ok(None);
    };
    let Some(v_bytes) = buf.get(32..64) else {
        return Ok(None);
    };
    Ok(Some((H256::from_slice(k_bytes), H256::from_slice(v_bytes))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn make_key(shard: u8, n: u32) -> H256 {
        let mut bytes = [0u8; 32];
        bytes[0] = (shard << 4) | 0x05;
        let be = n.to_be_bytes();
        bytes[28] = be[0];
        bytes[29] = be[1];
        bytes[30] = be[2];
        bytes[31] = be[3];
        H256::from(bytes)
    }

    fn make_root(tag: u32) -> H256 {
        let mut bytes = [0xaa; 32];
        let be = tag.to_be_bytes();
        bytes[28] = be[0];
        bytes[29] = be[1];
        bytes[30] = be[2];
        bytes[31] = be[3];
        H256::from(bytes)
    }

    #[test]
    fn spill_override_tombstone_batch_lookup_and_drop_cleanup() {
        let Some(tmp) = tempfile::tempdir().ok() else {
            return;
        };
        let spill_dir = tmp.path().join("spill");

        let mut map = VerifiedStorageRoots::with_spill_dir(spill_dir.clone());
        map.max_hot_per_shard = 600;
        map.max_total_hot = 1_200;

        let mut expected: BTreeMap<H256, H256> = BTreeMap::new();
        for shard in [0u8, 1u8, 15u8] {
            for i in 0u32..1_000 {
                let k = make_key(shard, i);
                let r = make_root(u32::from(shard).saturating_mul(10_000).saturating_add(i));
                assert_eq!(map.try_insert(k, r).ok(), Some(None));
                expected.insert(k, r);
            }
        }
        assert_eq!(map.len(), expected.len());
        assert!(map.total_hot_entries() <= 1_200);

        // Override spilled entries and tombstone others.
        for i in (0u32..1_000).step_by(3) {
            let k = make_key(0, i);
            let new_r = make_root(999_000u32.saturating_add(i));
            assert_eq!(
                map.try_insert(k, new_r).ok(),
                Some(expected.insert(k, new_r))
            );
        }
        for i in (1u32..1_000).step_by(5) {
            let k = make_key(0, i);
            assert_eq!(map.try_remove(&k).ok(), Some(expected.remove(&k)));
            assert_eq!(map.try_remove(&k).ok(), Some(None));
        }
        assert!(map.spill_shard(0).is_ok());
        assert_eq!(map.len(), expected.len());
        assert_eq!(map.shards.first().map(|s| s.hot.len()), Some(0));

        for (&k, &r) in &expected {
            assert_eq!(map.try_get(&k).ok(), Some(Some(r)));
        }
        assert_eq!(map.try_get(&make_key(0, 1)).ok(), Some(None));
        assert_eq!(map.try_get(&make_key(0, 9_999)).ok(), Some(None));

        let mut query_pairs: Vec<(H256, H256)> = Vec::new();
        for i in 0u32..1_020 {
            query_pairs.push((make_key(0, i), H256::zero()));
        }
        let batch_out = map.try_lookup_sorted_shard_batch(0, &query_pairs).ok();
        assert!(batch_out.is_some());
        if let Some(batch_out) = batch_out {
            assert_eq!(batch_out.len(), query_pairs.len());
            for (pair, got) in query_pairs.iter().zip(batch_out.iter()) {
                assert_eq!(*got, expected.get(&pair.0).copied());
            }
        }

        let mut exported: BTreeMap<H256, H256> = BTreeMap::new();
        assert!(
            map.try_for_each_entry(|k, v| {
                exported.insert(k, v);
                Ok(())
            })
            .is_ok()
        );
        assert_eq!(exported, expected);

        let files_before: usize = fs::read_dir(&spill_dir)
            .ok()
            .map(|rd| rd.count())
            .unwrap_or(0);
        assert!(files_before > 0);
        drop(map);
        let files_after: usize = fs::read_dir(&spill_dir)
            .ok()
            .map(|rd| rd.count())
            .unwrap_or(0);
        assert_eq!(files_after, 0);
    }

    #[test]
    fn failed_spill_preserves_overlay_and_prevents_tombstone_resurrection() {
        let Some(tmp) = tempfile::tempdir().ok() else {
            return;
        };
        let good_dir = tmp.path().join("good_spill");
        let mut map = VerifiedStorageRoots::with_spill_dir(good_dir);

        let k_a = make_key(0, 1);
        let k_b = make_key(0, 2);
        let r0 = make_root(10);
        let r1 = make_root(20);
        assert!(map.try_insert(k_a, r0).is_ok());
        assert!(map.spill_shard(0).is_ok());

        // Tombstone A and insert B in the hot overlay.
        assert_eq!(map.try_remove(&k_a).ok(), Some(Some(r0)));
        assert_eq!(map.try_insert(k_b, r1).ok(), Some(None));
        assert_eq!(map.len(), 1);

        // Point spill_dir at a regular file so `create_dir_all` / `File::create` fails!
        let blocking_file = tmp.path().join("not_a_dir");
        assert!(File::create(&blocking_file).is_ok());
        map.set_spill_dir(blocking_file);

        // Spill MUST fail WITHOUT losing B or resurrecting tombstoned A!
        assert!(map.spill_shard(0).is_err());
        assert_eq!(map.len(), 1);
        assert_eq!(map.try_get(&k_a).ok(), Some(None));
        assert_eq!(map.try_get(&k_b).ok(), Some(Some(r1)));

        let mut exported: BTreeMap<H256, H256> = BTreeMap::new();
        assert!(
            map.try_for_each_entry(|k, v| {
                exported.insert(k, v);
                Ok(())
            })
            .is_ok()
        );
        assert_eq!(exported.len(), 1);
        assert_eq!(exported.get(&k_b), Some(&r1));
        assert!(!exported.contains_key(&k_a));
    }

    #[test]
    fn read_failure_returns_err_latches_unhealthy_and_installs_defensive_tombstone() {
        let Some(tmp) = tempfile::tempdir().ok() else {
            return;
        };
        let spill_dir = tmp.path().join("spill_err");
        let mut map = VerifiedStorageRoots::with_spill_dir(spill_dir);

        let k0 = make_key(0, 1);
        let k1 = make_key(0, 2);
        let r0 = make_root(100);
        let r1 = make_root(101);
        assert!(map.try_insert(k0, r0).is_ok());
        assert!(map.try_insert(k1, r1).is_ok());
        assert!(map.spill_shard(0).is_ok());

        // Truncate the spilled file on disk to simulate storage corruption / transient read error.
        let spill_path = map
            .shards
            .first()
            .and_then(|s| s.spilled.as_ref())
            .map(|sp| sp.path.clone());
        assert!(spill_path.is_some());
        if let Some(path) = spill_path {
            assert!(fs::write(&path, [0u8; 10]).is_ok());
        }

        // Batch read MUST return Err (NOT pretend entries are missing) and latch unhealthy!
        assert!(map.try_lookup_sorted_shard_keys(0, &[k0, k1]).is_err());
        assert!(map.check_healthy().is_err());

        // Clear the latch to test `try_remove` defensive tombstone directly.
        if let Ok(mut guard) = map.io_error.lock() {
            *guard = None;
        }
        assert!(map.try_remove(&k0).is_err());
        assert!(map.check_healthy().is_err());
        // Even if the latch were cleared and disk recovered, `k0` is tombstoned in hot overlay!
        if let Ok(mut guard) = map.io_error.lock() {
            *guard = None;
        }
        assert_eq!(map.try_get(&k0).ok(), Some(None));
    }

    #[test]
    fn removal_only_saturation_enforces_both_hot_memory_limits() {
        let Some(tmp) = tempfile::tempdir().ok() else {
            return;
        };
        let spill_dir = tmp.path().join("removal_spill");
        let mut map = VerifiedStorageRoots::with_spill_dir(spill_dir);
        map.max_hot_per_shard = 128;
        map.max_total_hot = 300;

        // Populate & spill 4 shards with 200 entries each (800 spilled entries).
        for shard in 0u8..4 {
            for i in 0u32..200 {
                let k = make_key(shard, i);
                let r = make_root(u32::from(shard).saturating_mul(1_000).saturating_add(i));
                assert!(map.try_insert(k, r).is_ok());
            }
            assert!(map.spill_shard(usize::from(shard)).is_ok());
        }
        assert_eq!(map.len(), 800);
        assert_eq!(map.total_hot_entries(), 0);

        // Remove 700 spilled entries with ZERO intervening inserts: tombstones MUST trigger
        // auto-spills and keep BOTH per-shard and global hot counts strictly below limits!
        for shard in 0u8..4 {
            for i in 0u32..175 {
                let k = make_key(shard, i);
                assert!(map.try_remove(&k).is_ok());
                assert!(map.total_hot_entries() < map.max_total_hot);
                for s in &map.shards {
                    assert!(s.hot.len() < map.max_hot_per_shard);
                }
            }
        }
        assert_eq!(map.len(), 100);
        for shard in 0u8..4 {
            for i in 0u32..175 {
                assert_eq!(map.try_get(&make_key(shard, i)).ok(), Some(None));
            }
            for i in 175u32..200 {
                let expected = make_root(u32::from(shard).saturating_mul(1_000).saturating_add(i));
                assert_eq!(map.try_get(&make_key(shard, i)).ok(), Some(Some(expected)));
            }
        }
    }

    #[test]
    fn sorted_shard_batch_lookup_handles_above_max_sparse_and_dense_queries() {
        let Some(tmp) = tempfile::tempdir().ok() else {
            return;
        };
        let spill_dir = tmp.path().join("spill_sparse_dense");
        let mut map = VerifiedStorageRoots::with_spill_dir(spill_dir);
        // Populate 4 full sparse blocks (4 × 256 = 1024 records) in shard 0.
        for i in 1u32..=1024 {
            assert!(map.try_insert(make_key(0, i), make_root(i)).is_ok());
        }
        assert!(map.spill_shard(0).is_ok());
        // Add a hot override inside spilled range AND a hot entry strictly above `max_key`.
        let hot_override_key = make_key(0, 500);
        let hot_override_val = make_root(99_500);
        let above_max_hot_key = make_key(0, 2000);
        let above_max_hot_val = make_root(99_200);
        let above_max_miss_key = make_key(0, 3000);
        assert!(map.try_insert(hot_override_key, hot_override_val).is_ok());
        assert!(map.try_insert(above_max_hot_key, above_max_hot_val).is_ok());

        // 1. Strictly above `max_key` fast-path (0 disk I/O):
        let above_res = map
            .try_lookup_sorted_shard_keys(0, &[above_max_hot_key, above_max_miss_key])
            .ok();
        assert_eq!(above_res, Some(vec![Some(above_max_hot_val), None]));

        // 2. Sparse query spanning all 4 blocks (uses sparse-index block jumps):
        let sparse_keys = vec![
            make_key(0, 1),
            hot_override_key,
            make_key(0, 1024),
            above_max_hot_key,
            above_max_miss_key,
        ];
        let sparse_res = map.try_lookup_sorted_shard_keys(0, &sparse_keys).ok();
        assert_eq!(
            sparse_res,
            Some(vec![
                Some(make_root(1)),
                Some(hot_override_val),
                Some(make_root(1024)),
                Some(above_max_hot_val),
                None,
            ])
        );

        // 3. Dense query (> 64 keys across adjacent blocks — uses sequential merge scan):
        let dense_keys: Vec<H256> = (1u32..=200).map(|i| make_key(0, i)).collect();
        let dense_res = map.try_lookup_sorted_shard_keys(0, &dense_keys).ok();
        let expected_dense: Vec<Option<H256>> = (1u32..=200).map(|i| Some(make_root(i))).collect();
        assert_eq!(dense_res, Some(expected_dense));

        // 4. P2-4: Mixed sparse batch (1 in-range key + 200 above-max keys) must NOT advance to
        //    EOF and still resolves every hot + above-max entry accurately:
        let mut mixed_keys = vec![make_key(0, 1)];
        mixed_keys.extend((1500u32..1700).map(|i| make_key(0, i)));
        mixed_keys.push(above_max_hot_key);
        let mixed_res = map.try_lookup_sorted_shard_keys(0, &mixed_keys).ok();
        assert!(mixed_res.is_some());
        if let Some(res) = mixed_res {
            assert_eq!(res.first().copied(), Some(Some(make_root(1))));
            assert_eq!(res.last().copied(), Some(Some(above_max_hot_val)));
            assert_eq!(res.len(), mixed_keys.len());
        }
    }

    #[test]
    fn blind_insert_across_spills_maintains_exact_len_and_values() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut map = VerifiedStorageRoots::with_spill_dir(dir.path().to_path_buf());
        map.set_test_spill_limits(128, 256);

        let mut expected = BTreeMap::new();
        // Insert 300 keys into shard 0 (triggering multiple spills) via `try_insert_no_prev`.
        for i in 1u32..=300 {
            let k = make_key(0, i);
            let r = make_root(i);
            map.try_insert_no_prev(k, r).expect("blind insert");
            expected.insert(k, r);
        }
        assert!(map.has_spilled_shard(0));
        assert_eq!(map.len(), expected.len());
        assert!(!map.is_empty());

        // Overwrite existing spilled keys, add new keys, and remove some while shard 0 is spilled.
        for i in (1u32..=100).step_by(2) {
            let k = make_key(0, i);
            let r = make_root(10_000 + i);
            map.try_insert_no_prev(k, r).expect("blind overwrite");
            expected.insert(k, r);
        }
        for i in 301u32..=350 {
            let k = make_key(0, i);
            let r = make_root(i);
            map.try_insert_no_prev(k, r)
                .expect("blind insert post-spill");
            expected.insert(k, r);
        }
        for i in 10u32..30 {
            let k = make_key(0, i);
            let _ = map.try_remove(&k).expect("remove");
            expected.remove(&k);
        }
        assert_eq!(map.len(), expected.len());
        for (&k, &v) in &expected {
            assert_eq!(map.get(&k), Some(v));
        }

        // Remove EVERY remaining key and confirm `is_empty()` and `len() == 0` reconcile exactly.
        let all_keys: Vec<H256> = expected.keys().copied().collect();
        for k in all_keys {
            let _ = map.try_remove(&k).expect("remove all");
        }
        assert_eq!(map.len(), 0);
        assert!(map.is_empty());
    }

    #[test]
    fn dense_reconciliation_unreadable_spill_and_nonempty_extend_from() {
        let dir = tempfile::tempdir().expect("tempdir");

        // 1. Dense sequential reconciliation (> 64 dirty hot keys across adjacent spilled blocks).
        let mut dense = VerifiedStorageRoots::with_spill_dir(dir.path().join("dense"));
        dense.set_test_spill_limits(512, 1024);
        let mut expected = BTreeMap::new();
        for i in 1u32..=600 {
            let k = make_key(0, i);
            let r = make_root(i);
            dense.try_insert_no_prev(k, r).expect("seed");
            expected.insert(k, r);
        }
        assert!(dense.has_spilled_shard(0));
        // Overwrite 100 existing keys and insert 80 brand-new keys inside `[1..=600]` -> dense
        // sequential scan branch in `spilled_presence_for_sorted_keys`.
        for i in 1u32..=100 {
            let k = make_key(0, i);
            let r = make_root(20_000 + i);
            dense.try_insert_no_prev(k, r).expect("overwrite");
            expected.insert(k, r);
        }
        for i in 601u32..=680 {
            let k = make_key(0, i);
            let r = make_root(i);
            dense.try_insert_no_prev(k, r).expect("new");
            expected.insert(k, r);
        }
        assert_eq!(dense.try_len().expect("dense try_len"), expected.len());

        // 2. Non-empty spilled `extend_from` merges source spill + hot without losing or duplicating keys.
        let mut dst = VerifiedStorageRoots::with_spill_dir(dir.path().join("dst"));
        dst.set_test_spill_limits(128, 256);
        for i in 1u32..=200 {
            let k = make_key(0, i);
            let r = make_root(50_000 + i);
            dst.try_insert_no_prev(k, r).expect("dst seed");
        }
        assert!(dst.has_spilled_shard(0));
        dst.extend_from(dense).expect("non-empty extend_from");
        assert_eq!(dst.try_len().expect("merged len"), expected.len());
        for (&k, &v) in &expected {
            assert_eq!(dst.get(&k), Some(v));
        }

        // 3. P0-2 regression: unreadable spill during ambiguous dirty-shard reconciliation MUST
        //    return `Err` from `try_is_empty()` and conservative `false` from `is_empty()`!
        let mut corrupt = VerifiedStorageRoots::with_spill_dir(dir.path().join("corrupt"));
        corrupt.set_test_spill_limits(10, 20);
        let ka = make_key(0, 1);
        let kb = make_key(0, 2);
        let kc = make_key(0, 3);
        corrupt.try_insert_no_prev(ka, make_root(1)).expect("a");
        corrupt.try_insert_no_prev(kc, make_root(3)).expect("c");
        corrupt.spill_shard(0).expect("spill");
        corrupt.try_insert_no_prev(kb, make_root(2)).expect("b");
        let _ = corrupt.try_remove(&ka).expect("rm a");
        let _ = corrupt.try_remove(&kb).expect("rm b");
        // Now `kc` is still live on disk, while `hot` has 2 tombstones (== `spilled.record_count`),
        // forcing reconciliation on `try_is_empty()`! Remove the spill file to simulate I/O error.
        let spill_path = corrupt.shards[0]
            .spilled
            .as_ref()
            .expect("spilled")
            .path
            .clone();
        fs::remove_file(&spill_path).expect("unlink spill");
        assert!(corrupt.try_is_empty().is_err());
        assert!(!corrupt.is_empty());
    }
}
