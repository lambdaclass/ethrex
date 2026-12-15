//! Bounded-RAM 16-shard disk-spillable map of cryptographically verified contract storage roots.
//!
//! Mainnet exceeds 29.36M non-empty storage contracts — the exact power-of-2 growth cliff where a
//! monolithic `HashMap<H256, H256>` doubles from 2.03 GiB to 4.06 GiB (spiking to 6.09 GiB during
//! reallocation). [`VerifiedStorageRoots`] shards verified roots across 16 prefix shards matching
//! [`SnapFlatStaging`] and spills sealed or overflowing shards to compact sorted 64-byte-record
//! flat files with a tiny sparse index (~3.7 MiB total RAM for 30M contracts), bounding hot RAM
//! strictly under ~300 MiB across cold sync, early overlap, bulk storage, and checkpoint resume.

use ethrex_common::H256;
use rustc_hash::FxHashMap;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::warn;

/// Number of prefix shards (`acct.0[0] >> 4`), matching `SnapFlatStaging::SHARD_COUNT`.
pub const VERIFIED_ROOT_SHARDS: usize = 16;

/// Per-shard hot-entry cap before auto-spilling when a spill directory is attached.
/// `384_000` fits comfortably inside a `2^19` hashbrown bucket table (`524_288 * 7/8 = 458_752`),
/// guaranteeing no shard ever resizes to a `2^20` table (~33 MiB max per shard).
const MAX_HOT_ENTRIES_PER_SHARD: usize = 384_000;

/// Global hot-entry ceiling across all 16 shards (~260-300 MiB worst-case RAM including table load).
const MAX_TOTAL_HOT_ENTRIES: usize = 3_000_000;

/// Sparse index stride: 1 key per 256 sorted 64-byte records (16 KiB read blocks).
/// For 30M contracts across 16 shards, total sparse-index RAM is `~3.75 MiB`.
const SPARSE_INDEX_STRIDE: usize = 256;

/// Fixed on-disk record size: `32B account_hash || 32B storage_root`.
const RECORD_BYTES: usize = 64;

/// Bounded streaming I/O buffer for shard spills, sequential batch lookups, and checkpoint export.
const IO_BUF_CAPACITY: usize = 64 * 1024;

static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

#[inline]
pub(crate) fn verified_shard_for_account(acct: H256) -> usize {
    let first = acct.0.first().copied().unwrap_or(0);
    usize::from(first >> 4)
}

struct SpilledShard {
    path: PathBuf,
    file: File,
    record_count: usize,
    /// First key of every `SPARSE_INDEX_STRIDE`-record block.
    sparse_index: Vec<H256>,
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
    fn read_exact_at_offset(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        #[cfg(unix)]
        {
            self.file.read_exact_at(buf, offset)
        }
        #[cfg(not(unix))]
        {
            let mut cloned = self.file.try_clone()?;
            cloned.seek(SeekFrom::Start(offset))?;
            cloned.read_exact(buf)
        }
    }

    fn get(&self, acct: &H256) -> io::Result<Option<H256>> {
        if self.record_count == 0 || self.sparse_index.is_empty() {
            return Ok(None);
        }
        let Some(&first_key) = self.sparse_index.first() else {
            return Ok(None);
        };
        if *acct < first_key {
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
        self.read_exact_at_offset(&mut buf, byte_off)?;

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

    /// Seek offset in bytes for the first block that may contain `first_target`.
    fn seek_offset_for(&self, first_target: H256) -> u64 {
        if self.sparse_index.is_empty() {
            return 0;
        }
        let block_idx = match self.sparse_index.binary_search(&first_target) {
            Ok(i) => i,
            Err(ins) => ins.saturating_sub(1),
        };
        let start_rec = block_idx.saturating_mul(SPARSE_INDEX_STRIDE);
        u64::try_from(start_rec.saturating_mul(RECORD_BYTES)).unwrap_or(0)
    }
}

#[derive(Debug, Default)]
struct VerifiedShard {
    /// Hot overlay: `Some(root)` = live entry overriding disk, `None` = tombstone suppressing disk.
    hot: FxHashMap<H256, Option<H256>>,
    spilled: Option<SpilledShard>,
    next_gen: u64,
}

impl VerifiedShard {
    fn get(&self, acct: &H256) -> Option<H256> {
        if let Some(entry) = self.hot.get(acct) {
            return *entry;
        }
        let spilled = self.spilled.as_ref()?;
        match spilled.get(acct) {
            Ok(found) => found,
            Err(err) => {
                warn!(%err, "Failed to read spilled verified storage root shard");
                None
            }
        }
    }

    fn clear(&mut self) {
        self.hot = FxHashMap::default();
        self.spilled = None;
    }
}

/// 16-shard disk-spillable map of `(account_hash -> verified_storage_root)`.
#[derive(Debug)]
pub struct VerifiedStorageRoots {
    shards: [VerifiedShard; VERIFIED_ROOT_SHARDS],
    len: usize,
    spill_dir: Option<PathBuf>,
    instance_id: u64,
    max_hot_per_shard: usize,
    max_total_hot: usize,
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
            len: 0,
            spill_dir: None,
            instance_id: NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
            max_hot_per_shard: MAX_HOT_ENTRIES_PER_SHARD,
            max_total_hot: MAX_TOTAL_HOT_ENTRIES,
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

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn total_hot_entries(&self) -> usize {
        self.shards.iter().map(|s| s.hot.len()).sum()
    }

    #[inline]
    pub fn contains_key(&self, acct: &H256) -> bool {
        self.get(acct).is_some()
    }

    #[inline]
    pub fn get(&self, acct: &H256) -> Option<H256> {
        let idx = verified_shard_for_account(*acct);
        self.shards.get(idx).and_then(|s| s.get(acct))
    }

    pub fn insert(&mut self, acct: H256, root: H256) -> Option<H256> {
        let idx = verified_shard_for_account(acct);
        let prev = self.shards.get(idx).and_then(|s| s.get(&acct));
        if let Some(shard) = self.shards.get_mut(idx) {
            shard.hot.insert(acct, Some(root));
        }
        if prev.is_none() {
            self.len = self.len.saturating_add(1);
        }
        if self.spill_dir.is_some() {
            let shard_over = self
                .shards
                .get(idx)
                .is_some_and(|s| s.hot.len() >= self.max_hot_per_shard);
            if shard_over {
                if let Err(err) = self.spill_shard(idx) {
                    warn!(shard = idx, %err, "Failed to auto-spill verified storage roots shard");
                }
            } else if self.total_hot_entries() >= self.max_total_hot
                && let Some((largest_idx, _)) = self
                    .shards
                    .iter()
                    .enumerate()
                    .max_by_key(|(_, s)| s.hot.len())
                && self
                    .shards
                    .get(largest_idx)
                    .is_some_and(|s| !s.hot.is_empty())
                && let Err(err) = self.spill_shard(largest_idx)
            {
                warn!(
                    shard = largest_idx,
                    %err,
                    "Failed to auto-spill largest verified storage roots shard"
                );
            }
        }
        prev
    }

    pub fn remove(&mut self, acct: &H256) -> Option<H256> {
        let idx = verified_shard_for_account(*acct);
        let shard = self.shards.get_mut(idx)?;
        if shard.spilled.is_none() {
            let prev = shard.hot.remove(acct).flatten();
            if prev.is_some() {
                self.len = self.len.saturating_sub(1);
            }
            return prev;
        }
        let prev = shard.get(acct);
        if prev.is_some() {
            shard.hot.insert(*acct, None);
            self.len = self.len.saturating_sub(1);
        }
        prev
    }

    pub fn clear(&mut self) {
        for shard in &mut self.shards {
            shard.clear();
        }
        self.len = 0;
    }

    /// Merge another [`VerifiedStorageRoots`] into `self`. If `self` is empty, performs an `O(1)`
    /// zero-copy move (preserving spill files and avoiding any map reallocation!).
    pub fn extend_from(&mut self, other: VerifiedStorageRoots) -> io::Result<()> {
        if other.is_empty() {
            return Ok(());
        }
        if self.is_empty() {
            let preferred_spill = self.spill_dir.clone().or(other.spill_dir.clone());
            *self = other;
            if self.spill_dir.is_none() {
                self.spill_dir = preferred_spill;
            }
            return Ok(());
        }
        other.try_for_each_entry(|acct, root| {
            self.insert(acct, root);
            Ok(())
        })
    }

    /// Spill `shard_idx`'s hot overlay merged with any prior spilled run to a compact sorted file
    /// and immediately release the hot HashMap allocation. No-op if `spill_dir` is unset or `hot`
    /// is empty.
    pub fn spill_shard(&mut self, shard_idx: usize) -> io::Result<()> {
        let Some(ref spill_dir) = self.spill_dir else {
            return Ok(());
        };
        let Some(shard) = self.shards.get_mut(shard_idx) else {
            return Ok(());
        };
        if shard.hot.is_empty() {
            return Ok(());
        }
        fs::create_dir_all(spill_dir)?;

        let mut hot_entries: Vec<(H256, Option<H256>)> = shard.hot.drain().collect();
        hot_entries.sort_unstable_by_key(|(k, _)| *k);

        shard.next_gen = shard.next_gen.saturating_add(1);
        let generation = shard.next_gen;
        let out_path = spill_dir.join(format!(
            "verified_roots_{}_s{:02}_g{}.bin",
            self.instance_id, shard_idx, generation
        ));

        let out_file = File::create(&out_path)?;
        let mut writer = BufWriter::with_capacity(IO_BUF_CAPACITY, out_file);
        let mut sparse_index: Vec<H256> = Vec::new();
        let mut record_count: usize = 0;

        let mut emit = |acct: H256, root: H256| -> io::Result<()> {
            if record_count.is_multiple_of(SPARSE_INDEX_STRIDE) {
                sparse_index.push(acct);
            }
            writer.write_all(&acct.0)?;
            writer.write_all(&root.0)?;
            record_count = record_count.saturating_add(1);
            Ok(())
        };

        let mut hot_iter = hot_entries.into_iter().peekable();
        if let Some(ref prev_spilled) = shard.spilled {
            let prev_file = File::open(&prev_spilled.path)?;
            let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, prev_file);
            let mut disk_rec = read_next_record(&mut reader)?;

            loop {
                match (disk_rec, hot_iter.peek().copied()) {
                    (Some((dk, dv)), Some((hk, hv_opt))) => match dk.cmp(&hk) {
                        std::cmp::Ordering::Less => {
                            emit(dk, dv)?;
                            disk_rec = read_next_record(&mut reader)?;
                        }
                        std::cmp::Ordering::Equal => {
                            let _ = hot_iter.next();
                            if let Some(hv) = hv_opt {
                                emit(hk, hv)?;
                            }
                            disk_rec = read_next_record(&mut reader)?;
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
            let _ = fs::remove_file(&out_path);
            shard.spilled = None;
        } else {
            let read_file = File::open(&out_path)?;
            // Replacing `shard.spilled` automatically drops and deletes the old generation file!
            shard.spilled = Some(SpilledShard {
                path: out_path,
                file: read_file,
                record_count,
                sparse_index,
            });
        }
        // Reclaim the hot HashMap allocation immediately.
        shard.hot = FxHashMap::default();
        Ok(())
    }

    /// Fast sequential batch lookup for sorted `(account_hash, _)` entries belonging to `shard_idx`.
    /// Uses pure `O(1)` HashMap lookups when `shard_idx` is not spilled, or a single sequential
    /// `64 KiB` `BufReader` merge-scan when spilled (zero per-key random `pread` syscalls!).
    pub fn lookup_sorted_shard_batch(
        &self,
        shard_idx: usize,
        sorted_pairs: &[(H256, H256)],
    ) -> Vec<Option<H256>> {
        let mut results = Vec::with_capacity(sorted_pairs.len());
        let Some(shard) = self.shards.get(shard_idx) else {
            results.resize(sorted_pairs.len(), None);
            return results;
        };
        let Some(ref spilled) = shard.spilled else {
            for &(acct, _) in sorted_pairs {
                results.push(shard.hot.get(&acct).copied().flatten());
            }
            return results;
        };
        let Some(&(first_acct, _)) = sorted_pairs.first() else {
            return results;
        };

        let Ok(mut file) = File::open(&spilled.path) else {
            for &(acct, _) in sorted_pairs {
                results.push(shard.get(&acct));
            }
            return results;
        };
        let seek_off = spilled.seek_offset_for(first_acct);
        if file.seek(SeekFrom::Start(seek_off)).is_err() {
            for &(acct, _) in sorted_pairs {
                results.push(shard.get(&acct));
            }
            return results;
        }

        let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, file);
        let mut disk_rec = read_next_record(&mut reader).ok().flatten();

        for &(acct, _) in sorted_pairs {
            if let Some(hot_val) = shard.hot.get(&acct) {
                results.push(*hot_val);
                continue;
            }
            while let Some((dk, _)) = disk_rec {
                if dk < acct {
                    disk_rec = read_next_record(&mut reader).ok().flatten();
                } else {
                    break;
                }
            }
            match disk_rec {
                Some((dk, dv)) if dk == acct => results.push(Some(dv)),
                _ => results.push(None),
            }
        }
        results
    }

    /// Stream every live `(account_hash, verified_storage_root)` entry across all 16 shards in
    /// sorted key order with bounded scratch memory (used by `commit_manifest` checkpoint export).
    pub fn try_for_each_entry(
        &self,
        mut f: impl FnMut(H256, H256) -> io::Result<()>,
    ) -> io::Result<()> {
        for shard in &self.shards {
            let mut hot_entries: Vec<(H256, Option<H256>)> =
                shard.hot.iter().map(|(&k, &v)| (k, v)).collect();
            hot_entries.sort_unstable_by_key(|(k, _)| *k);

            let mut hot_iter = hot_entries.into_iter().peekable();
            if let Some(ref spilled) = shard.spilled {
                let file = File::open(&spilled.path)?;
                let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, file);
                let mut disk_rec = read_next_record(&mut reader)?;
                loop {
                    match (disk_rec, hot_iter.peek().copied()) {
                        (Some((dk, dv)), Some((hk, hv_opt))) => match dk.cmp(&hk) {
                            std::cmp::Ordering::Less => {
                                f(dk, dv)?;
                                disk_rec = read_next_record(&mut reader)?;
                            }
                            std::cmp::Ordering::Equal => {
                                let _ = hot_iter.next();
                                if let Some(hv) = hv_opt {
                                    f(hk, hv)?;
                                }
                                disk_rec = read_next_record(&mut reader)?;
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
        let tmp = tempfile::tempdir().ok();
        assert!(tmp.is_some());
        let Some(tmp) = tmp else { return };
        let spill_dir = tmp.path().join("spill");

        let mut map = VerifiedStorageRoots::with_spill_dir(spill_dir.clone());
        map.max_hot_per_shard = 600;
        map.max_total_hot = 1_200;

        let mut expected: BTreeMap<H256, H256> = BTreeMap::new();
        // Insert across multiple shards to trigger multiple auto-spills (> 600 in shard 0 & 1).
        for shard in [0u8, 1u8, 15u8] {
            for i in 0u32..1_000 {
                let k = make_key(shard, i);
                let r = make_root(u32::from(shard).saturating_mul(10_000).saturating_add(i));
                assert_eq!(map.insert(k, r), None);
                expected.insert(k, r);
            }
        }
        assert_eq!(map.len(), expected.len());
        assert!(map.total_hot_entries() <= 1_200);

        // Override spilled entries and tombstone others.
        for i in (0u32..1_000).step_by(3) {
            let k = make_key(0, i);
            let new_r = make_root(999_000u32.saturating_add(i));
            assert_eq!(map.insert(k, new_r), expected.insert(k, new_r));
        }
        for i in (1u32..1_000).step_by(5) {
            let k = make_key(0, i);
            assert_eq!(map.remove(&k), expected.remove(&k));
            // Double remove must be a no-op and not underflow len.
            assert_eq!(map.remove(&k), None);
        }
        // Re-spill shard 0 to compact tombstones & overrides, then remove again.
        assert!(map.spill_shard(0).is_ok());
        assert_eq!(map.len(), expected.len());
        assert_eq!(map.shards.first().map(|s| s.hot.len()), Some(0));

        // Point lookups across spilled + hot shards.
        for (&k, &r) in &expected {
            assert_eq!(map.get(&k), Some(r));
        }
        assert_eq!(map.get(&make_key(0, 1)), None);
        assert_eq!(map.get(&make_key(0, 9_999)), None);

        // Sequential sorted batch lookup on spilled shard 0 (including missing/tombstoned keys).
        let mut query_pairs: Vec<(H256, H256)> = Vec::new();
        for i in 0u32..1_020 {
            query_pairs.push((make_key(0, i), H256::zero()));
        }
        let batch_out = map.lookup_sorted_shard_batch(0, &query_pairs);
        assert_eq!(batch_out.len(), query_pairs.len());
        for (pair, got) in query_pairs.iter().zip(batch_out.iter()) {
            assert_eq!(*got, expected.get(&pair.0).copied());
        }

        // Streaming export matches expected bit-for-bit.
        let mut exported: BTreeMap<H256, H256> = BTreeMap::new();
        let res = map.try_for_each_entry(|k, v| {
            exported.insert(k, v);
            Ok(())
        });
        assert!(res.is_ok());
        assert_eq!(exported, expected);

        // Verify spill files exist now and are deleted cleanly on Drop!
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
}
