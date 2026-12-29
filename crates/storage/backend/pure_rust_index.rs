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
//! | Bloom Filter: [ bitset bytes | bloom_crc32c u32 ]              |  (16 bits/key, k=11)
//! +---------------------------------------------------------------+
//! | Sparse Block Index: [ (klen u32 | first_key | off u64 | len u32)* | index_crc32c u32 ]
//! +---------------------------------------------------------------+
//! | Fixed 80-Byte Footer:                                          |
//! |   magic("EDBI", 4) | version(2, u32) | sst_id(u64) |           |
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
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use lru::LruCache;
use rustc_hash::FxHashMap;

use crate::backend::header_archive::{self, HeaderArchive};
use crate::backend::pure_rust_history::{
    HistoryDirHandle, INLINE_VALUE_THRESHOLD, MAX_RECORD_VALUE_BYTES, StoredEntry, ValueLoc,
    crc32c, crc32c_update, pread_exact_at,
};
use crate::error::StoreError;

pub(crate) const SST_MAGIC: [u8; 4] = *b"EDBI";
/// Files of version 1 have a Bloom filter with 10 bits per key and two hashes that are not
/// independent of each other. Everything else is the same in both versions.
const SST_VERSION_V1: u32 = 1;
pub(crate) const SST_VERSION: u32 = 2;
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
const MAX_OPEN_SST_FDS: usize = 256;
/// Header archives kept open, each with a descriptor and about 3 MB for all blocks of Mainnet.
pub(super) const MAX_OPEN_ARCHIVES: usize = 32;
/// Byte budget for cached SST metadata (sparse index + Bloom filter). It takes about 2.4 bytes per
/// row with 32-byte keys, so this covers some 170 million rows. Past that, lookups read filters
/// from disk again.
const MAX_LOADED_SST_META_BYTES: usize = 384 * 1024 * 1024;

/// Runs of one level that merge into one run of the next.
pub(super) const RUN_FANOUT: usize = 4;
/// Runs of this level do not merge further. No table reaches it: each level holds [`RUN_FANOUT`]
/// times the rows of the one before. Header archives are runs of this level.
pub(super) const MAX_RUN_LEVEL: u8 = 40;
/// Complete runs a level may have waiting for a merge before a commit merges them whatever it
/// costs, which bounds the runs a read visits.
pub(super) const MAX_WAITING_RUNS: usize = 2 * RUN_FANOUT;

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

/// SST files written for one run, in key order.
#[derive(Default)]
pub(super) struct WrittenSsts {
    pub(super) files: Vec<(SstMeta, SstFileIdentity)>,
    /// Every file created, to unlink on a later failure.
    pub(super) names: Vec<String>,
    pub(super) seg_extents: BTreeMap<u32, u64>,
}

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

/// Compact metadata describing one immutable `idx-NNNNNN.sst` file, persisted in `manifest.bin`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SstMeta {
    pub(crate) sst_id: u64,
    pub(crate) table_id: u8,
    pub(crate) file_len: u64,
    pub(crate) footer_crc32c: u32,
    pub(crate) entry_count: u64,
    pub(crate) has_tombstones: bool,
    /// The file is a [`HeaderArchive`], which also is in the runs of other tables.
    pub(crate) is_archive: bool,
    pub(crate) min_key: Box<[u8]>,
    pub(crate) max_key: Box<[u8]>,
}

impl SstMeta {
    /// Exact serialized byte contribution of this descriptor inside `manifest.bin` v4.
    pub(crate) fn serialized_bytes(&self) -> u64 {
        // sst_id(8) + table_id(1) + file_len(8) + footer_crc32c(4) + entry_count(8)
        // + has_tombstones(1) + min_key(4+len) + max_key(4+len)
        8 + 1 + 8 + 4 + 8 + 1 + 4 + (self.min_key.len() as u64) + 4 + (self.max_key.len() as u64)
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
        write(&[u8::from(self.has_tombstones) | u8::from(self.is_archive) << 1])?;
        let min_len = u32::try_from(self.min_key.len())
            .map_err(|_| StoreError::Custom("SST min_key exceeds u32::MAX".to_string()))?;
        write(&min_len.to_le_bytes())?;
        write(&self.min_key)?;
        let max_len = u32::try_from(self.max_key.len())
            .map_err(|_| StoreError::Custom("SST max_key exceeds u32::MAX".to_string()))?;
        write(&max_len.to_le_bytes())?;
        write(&self.max_key)?;
        Ok(())
    }

    /// Decodes a `manifest.bin` v3 descriptor, which the file's own segment extents follow.
    pub(super) fn decode_v3(bytes: &mut &[u8]) -> Result<(Self, BTreeMap<u32, u64>), StoreError> {
        let meta = Self::decode(bytes)?;
        Ok((meta, decode_seg_extents(bytes)?))
    }

    pub(crate) fn decode(bytes: &mut &[u8]) -> Result<Self, StoreError> {
        let sst_id = read_u64(bytes)?;
        let table_id = read_u8(bytes)?;
        let file_len = read_u64(bytes)?;
        let footer_crc32c = read_u32(bytes)?;
        let entry_count = read_u64(bytes)?;
        let (has_tombstones, is_archive) = match read_u8(bytes)? {
            0 => (false, false),
            1 => (true, false),
            2 => (false, true),
            other => {
                return Err(StoreError::Custom(format!(
                    "corrupt manifest SST meta: invalid flags {other}"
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
        Ok(Self {
            sst_id,
            table_id,
            file_len,
            footer_crc32c,
            entry_count,
            has_tombstones,
            is_archive,
            min_key,
            max_key,
        })
    }

    #[inline]
    pub(crate) fn may_contain_key_range(&self, key: &[u8]) -> bool {
        key >= self.min_key.as_ref() && key <= self.max_key.as_ref()
    }
}

fn decode_seg_extents(bytes: &mut &[u8]) -> Result<BTreeMap<u32, u64>, StoreError> {
    let count = read_u32(bytes)?;
    let mut extents: BTreeMap<u32, u64> = BTreeMap::new();
    for _ in 0..count {
        let seg_id = read_u32(bytes)?;
        if extents
            .last_key_value()
            .is_some_and(|(&last, _)| last >= seg_id)
        {
            return Err(StoreError::Custom(
                "corrupt manifest segment extents: not in order".to_string(),
            ));
        }
        extents.insert(seg_id, read_u64(bytes)?);
    }
    Ok(extents)
}

/// A sorted run: SST files that hold disjoint key ranges, in key order.
///
/// A table lists its runs from the newest to the oldest, and a row in one hides the rows with the
/// same key in the ones after it. Levels never decrease along that list. When
/// [`RUN_FANOUT`] complete runs of a level exist, the oldest ones merge into one run of the next
/// level, so a row is rewritten once per level.
///
/// A merge goes in steps, so that a commit only waits for a share of it that follows from the rows
/// flushed and the levels, not from the size of the table. Between commits a merge can stay
/// unfinished, published as it is by the manifest. The output run follows its inputs in the list. After a step it holds their rows with keys
/// below a resume key, and the inputs only count from that key on ([`Self::resume_at`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct SstRun {
    pub(super) level: u8,
    /// How many of the runs right before this one are still being merged into it.
    pub(super) merging: u8,
    /// Set on the inputs of a merge in progress: rows below this key moved to its output.
    pub(super) resume_at: Option<Box<[u8]>>,
    /// Disjoint half-open key ranges deleted from every older run. The run's own rows were
    /// written after the deletion.
    pub(super) range_deletes: BTreeMap<Vec<u8>, Vec<u8>>,
    pub(super) files: Vec<Arc<SstMeta>>,
    /// Highest byte offset the rows reference in each `seg-NNNNNN.dat`. Allows segment GC and
    /// extent verification without reading any SST. Stays as it is while the run is an input.
    pub(super) seg_extents: BTreeMap<u32, u64>,
}

impl SstRun {
    /// The oldest run of a table that `file` holds rows of.
    pub(super) fn archive(file: SstMeta) -> Self {
        Self {
            level: MAX_RUN_LEVEL,
            files: vec![Arc::new(file)],
            ..Self::default()
        }
    }

    pub(super) fn is_archive(&self) -> bool {
        self.files.iter().any(|file| file.is_archive)
    }

    fn holds(&self, key: &[u8]) -> bool {
        self.resume_at.as_deref().is_none_or(|resume| key >= resume)
    }

    /// Rows and range deletes a merge of this run still has to read, or somewhat more.
    fn rows_left(&self) -> u64 {
        let rows: u64 = self.files.iter().map(|f| f.entry_count).sum();
        rows + self.range_deletes.len() as u64
    }

    /// The file whose key range covers `key`.
    fn file_for(&self, key: &[u8]) -> Option<&Arc<SstMeta>> {
        let at = self.files.partition_point(|f| f.max_key.as_ref() < key);
        self.files.get(at).filter(|f| f.min_key.as_ref() <= key)
    }

    pub(super) fn serialized_bytes(&self) -> u64 {
        // level(1) + merging(1) + has_resume(1) + resume(4+len) + range_delete_count(4)
        // + range_deletes*(8+lens) + file_count(4) + files + extent_count(4) + extents*(4+8)
        let resume = self
            .resume_at
            .as_ref()
            .map_or(0, |key| 4 + key.len() as u64);
        let deletes: u64 = self
            .range_deletes
            .iter()
            .map(|(start, end)| 8 + (start.len() + end.len()) as u64)
            .sum();
        let files: u64 = self.files.iter().map(|f| f.serialized_bytes()).sum();
        3 + resume + 4 + deletes + 4 + files + 4 + self.seg_extents.len() as u64 * 12
    }

    pub(super) fn encode<F>(&self, mut write: F) -> Result<(), StoreError>
    where
        F: FnMut(&[u8]) -> Result<(), StoreError>,
    {
        let count = |len: usize| {
            u32::try_from(len)
                .map(u32::to_le_bytes)
                .map_err(|_| StoreError::Custom("manifest run field exceeds u32::MAX".to_string()))
        };
        write(&[self.level, self.merging, u8::from(self.resume_at.is_some())])?;
        if let Some(key) = &self.resume_at {
            write(&count(key.len())?)?;
            write(key)?;
        }
        write(&count(self.range_deletes.len())?)?;
        for (start, end) in &self.range_deletes {
            write(&count(start.len())?)?;
            write(start)?;
            write(&count(end.len())?)?;
            write(end)?;
        }
        write(&count(self.files.len())?)?;
        for file in &self.files {
            file.encode(&mut write)?;
        }
        write(&count(self.seg_extents.len())?)?;
        for (seg_id, end) in &self.seg_extents {
            write(&seg_id.to_le_bytes())?;
            write(&end.to_le_bytes())?;
        }
        Ok(())
    }

    pub(super) fn decode(bytes: &mut &[u8]) -> Result<Self, StoreError> {
        let corrupt = |what: &str| StoreError::Custom(format!("corrupt manifest run: {what}"));
        let level = read_u8(bytes)?;
        let merging = read_u8(bytes)?;
        let resume_at = match read_u8(bytes)? {
            0 => None,
            1 => {
                let len = read_u32(bytes)? as usize;
                Some(read_slice(bytes, len)?.into())
            }
            _ => return Err(corrupt("invalid resume flag")),
        };
        let mut range_deletes: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        for _ in 0..read_u32(bytes)? {
            let len = read_u32(bytes)? as usize;
            let start = read_slice(bytes, len)?.to_vec();
            let len = read_u32(bytes)? as usize;
            let end = read_slice(bytes, len)?.to_vec();
            let after_last = range_deletes
                .last_key_value()
                .is_none_or(|(_, last_end)| *last_end <= start);
            if start >= end || !after_last {
                return Err(corrupt("invalid range deletes"));
            }
            range_deletes.insert(start, end);
        }
        let mut files: Vec<Arc<SstMeta>> = Vec::new();
        for _ in 0..read_u32(bytes)? {
            let file = SstMeta::decode(bytes)?;
            if files
                .last()
                .is_some_and(|last| last.max_key >= file.min_key)
            {
                return Err(corrupt("overlapping files"));
            }
            files.push(Arc::new(file));
        }
        Ok(Self {
            level,
            merging,
            resume_at,
            range_deletes,
            files,
            seg_extents: decode_seg_extents(bytes)?,
        })
    }
}

/// Checks what [`SstRun`] documents about a table's list of runs.
pub(super) fn validate_runs(runs: &[Arc<SstRun>]) -> Result<(), StoreError> {
    let corrupt = |what: &str| Err(StoreError::Custom(format!("corrupt manifest runs: {what}")));
    if runs.windows(2).any(|pair| pair[0].level > pair[1].level) {
        return corrupt("levels out of order");
    }
    if runs.iter().any(|run| run.level > MAX_RUN_LEVEL) {
        return corrupt("unknown level");
    }
    let is_plain = |run: &SstRun| run.files.len() == 1 && run.level == MAX_RUN_LEVEL;
    let newest_archive = runs.partition_point(|run| !run.is_archive());
    if runs[newest_archive..]
        .iter()
        .any(|run| !run.is_archive() || !is_plain(run))
    {
        return corrupt("a header archive is not among the oldest runs");
    }
    let mut inputs = 0;
    for (at, output) in runs.iter().enumerate().filter(|(_, run)| run.merging > 0) {
        let Some(first) = at.checked_sub(usize::from(output.merging)) else {
            return corrupt("merge without its inputs");
        };
        let merged = &runs[first..at];
        let resume = merged[0].resume_at.as_deref();
        let consistent = resume.is_some_and(|resume| {
            merged.len() == RUN_FANOUT
                && output.level == merged[0].level + 1
                // The resume key is one of a row that is still to merge.
                && merged.iter().any(|run| !run.files.is_empty())
                // Nothing else hides the older rows below it that the inputs delete.
                && (at + 1 == runs.len() || output.range_deletes == merged_range_deletes(merged))
                && output.resume_at.is_none()
                && output
                    .files
                    .last()
                    .is_none_or(|f| f.max_key.as_ref() < resume)
                && merged.iter().all(|run| {
                    run.merging == 0
                        && run.level == merged[0].level
                        && run.resume_at.as_deref() == Some(resume)
                        && run.files.iter().all(|f| f.max_key.as_ref() >= resume)
                })
        });
        if !consistent {
            return corrupt("inconsistent merge");
        }
        inputs += merged.len();
    }
    if runs.iter().filter(|run| run.resume_at.is_some()).count() != inputs {
        return corrupt("merge input without an output");
    }
    Ok(())
}

/// The level a run of `rows` belongs to when memtables of `flush_rows` are written.
pub(super) fn level_for_rows(rows: u64, flush_rows: u64) -> u8 {
    let mut level = 0;
    let mut capacity = flush_rows.max(1).saturating_mul(RUN_FANOUT as u64);
    while rows >= capacity && level < MAX_RUN_LEVEL {
        level += 1;
        capacity = capacity.saturating_mul(RUN_FANOUT as u64);
    }
    level
}

/// Groups the SST list of `manifest.bin` v3, newest first, into runs. Neighbours that continue
/// each other's key range, which is how that version stored the chunks of one merge, form one run.
/// Depends on nothing but the list, so opening the same manifest twice gives the same runs.
pub(super) fn runs_from_v3(
    ssts: Vec<(SstMeta, BTreeMap<u32, u64>)>,
    flush_rows: u64,
) -> Vec<Arc<SstRun>> {
    let mut runs: Vec<SstRun> = Vec::new();
    for (file, extents) in ssts {
        let continues = runs
            .last()
            .and_then(|run| run.files.last())
            .is_some_and(|last| last.max_key < file.min_key);
        if !continues {
            runs.push(SstRun::default());
        }
        if let Some(run) = runs.last_mut() {
            run.files.push(Arc::new(file));
            merge_extents(&mut run.seg_extents, extents);
        }
    }
    let mut level = 0;
    for run in &mut runs {
        let rows = run.files.iter().map(|f| f.entry_count).sum();
        level = level.max(level_for_rows(rows, flush_rows));
        run.level = level;
    }
    runs.into_iter().map(Arc::new).collect()
}

pub(super) fn merge_extents(into: &mut BTreeMap<u32, u64>, from: BTreeMap<u32, u64>) {
    for (seg_id, end) in from {
        let slot = into.entry(seg_id).or_insert(0);
        *slot = end.max(*slot);
    }
}

/// A merge to start or to continue, as positions in a table's list of runs.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct PendingMerge {
    pub(super) level: u8,
    /// Complete runs of the level that wait for the merge after this one.
    pub(super) waiting: usize,
    pub(super) inputs: Range<usize>,
    /// Whether an earlier step already put the output after the inputs.
    pub(super) started: bool,
}

impl PendingMerge {
    /// Rows to merge now so that the merge is done before its level fills up with waiting runs, if
    /// that goes on as fast as it can: a flush adds one run to the lowest level, and the
    /// [`RUN_FANOUT`] times fewer merges of each level one run to the next.
    pub(super) fn rows_due(&self, runs: &[Arc<SstRun>]) -> u64 {
        let left: u64 = runs[self.inputs.clone()]
            .iter()
            .map(|run| run.rows_left())
            .sum();
        let slots = MAX_WAITING_RUNS.saturating_sub(self.waiting).max(1) as u64;
        let flushes = (RUN_FANOUT as u64).saturating_pow(self.level.into());
        left.div_ceil(slots.saturating_mul(flushes))
    }
}

/// The pending merges, at most one per level, lowest level first. A merge takes the oldest runs of
/// its level, so that every run stays between its neighbours in age.
pub(super) fn pending_merges(runs: &[Arc<SstRun>]) -> Vec<PendingMerge> {
    let mut merges = Vec::new();
    let mut start = 0;
    while let Some(level) = runs
        .get(start)
        .map(|run| run.level)
        .filter(|&l| l < MAX_RUN_LEVEL)
    {
        let end = start + runs[start..].partition_point(|run| run.level <= level);
        // An unfinished output of the level below cannot be merged further yet.
        let complete = runs[start..end]
            .iter()
            .filter(|run| run.merging == 0)
            .count();
        // The output of a merge of this level comes right after its inputs, first in the next one.
        let started = runs.get(end).is_some_and(|run| run.merging > 0);
        if started || complete >= RUN_FANOUT {
            merges.push(PendingMerge {
                level,
                waiting: complete.saturating_sub(RUN_FANOUT),
                inputs: end - RUN_FANOUT..end,
                started,
            });
        }
        start = end;
    }
    merges
}

/// Runs `merge` for up to `row_limit` input rows and replaces the runs it touches in `runs`.
/// Returns the rows read and range deletes carried over. The files written are added to `written`, whose names the caller unlinks
/// if it does not publish the result.
#[allow(clippy::too_many_arguments)]
pub(super) fn advance_merge(
    history_dir: &HistoryDirHandle,
    table_id: u8,
    next_sst_id: &mut u64,
    runs: &mut Vec<Arc<SstRun>>,
    merge: PendingMerge,
    pool: &Arc<SstReaderPool>,
    row_limit: u64,
    target_file_bytes: u64,
    created: &mut Vec<(SstMeta, SstFileIdentity)>,
    created_names: &mut Vec<String>,
) -> Result<u64, StoreError> {
    let PendingMerge {
        level,
        inputs,
        started,
        ..
    } = merge;
    let after = inputs.end + usize::from(started);
    // Tombstones and range deletes hide rows of older runs, so they go only when there are none.
    let oldest = after == runs.len();
    let merged = &runs[inputs.clone()];
    let mut rows = SstMergeIter::new(
        Vec::new(),
        BTreeMap::new(),
        merged,
        pool,
        None,
        false,
        oldest,
    )?;
    rows.row_limit = Some(row_limit);
    let written = write_chunked_ssts(
        history_dir,
        table_id,
        next_sst_id,
        &mut rows,
        target_file_bytes,
    )?;
    created_names.extend(written.names);
    created.extend(written.files.iter().cloned());

    let mut output = if started {
        (*runs[inputs.end]).clone()
    } else {
        SstRun {
            level: level + 1,
            range_deletes: merged_range_deletes(merged),
            ..Default::default()
        }
    };
    if oldest {
        output.range_deletes.clear();
    }
    output
        .files
        .extend(written.files.into_iter().map(|(meta, _)| Arc::new(meta)));
    merge_extents(&mut output.seg_extents, written.seg_extents);

    let mut replacement = Vec::with_capacity(RUN_FANOUT + 1);
    output.merging = 0;
    if let Some(resume) = rows.resume_key() {
        for run in merged {
            let mut run = (**run).clone();
            run.files.retain(|f| f.max_key.as_ref() >= resume);
            run.resume_at = Some(resume.into());
            replacement.push(Arc::new(run));
        }
        output.merging = u8::try_from(merged.len())
            .map_err(|_| StoreError::Custom("too many runs in one merge".to_string()))?;
    }
    if output.merging > 0 || !output.files.is_empty() || !output.range_deletes.is_empty() {
        replacement.push(Arc::new(output));
    }
    let deletes: usize = merged.iter().map(|run| run.range_deletes.len()).sum();
    let rows_read = rows.rows_read + deletes as u64;
    drop(rows);
    runs.splice(inputs.start..after, replacement);
    Ok(rows_read)
}

/// Every key some run in `runs` deletes by range, as disjoint ranges.
fn merged_range_deletes(runs: &[Arc<SstRun>]) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let mut ranges: Vec<(&Vec<u8>, &Vec<u8>)> =
        runs.iter().flat_map(|run| &run.range_deletes).collect();
    ranges.sort_unstable();
    let mut merged: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    for (start, end) in ranges {
        match merged.last_entry() {
            Some(mut last) if last.get() >= start => {
                if last.get() < end {
                    last.insert(end.clone());
                }
            }
            _ => {
                merged.insert(start.clone(), end.clone());
            }
        }
    }
    merged
}

/// Decoded fixed 80-byte SST footer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SstFooter {
    pub(crate) version: u32,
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
        buf[4..8].copy_from_slice(&self.version.to_le_bytes());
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
        if version != SST_VERSION && version != SST_VERSION_V1 {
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
            version,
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
/// Check that `file` is the one that `meta` describes, by its length and footer.
pub(crate) fn verify_index_file(file: &File, meta: &SstMeta) -> Result<(), StoreError> {
    if meta.is_archive {
        return header_archive::verify_footer(file, meta);
    }
    verify_sst_file_footer(file, meta).map(drop)
}

fn verify_sst_file_footer(file: &File, meta: &SstMeta) -> Result<SstFooter, StoreError> {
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

/// The two hashes that give a key's bits in the filter of a file of `version`.
#[inline]
fn bloom_pair_hash(version: u32, key: &[u8]) -> (u32, u32) {
    if version == SST_VERSION_V1 {
        // Two CRCs of keys of the same length always differ by the same bits.
        return (crc32c(key), crc32c_update(0x9e37_79b9, key) | 1);
    }
    let mix = |hash: u64| {
        let hash = (hash ^ (hash >> 32)).wrapping_mul(0xd6e8_feb8_6659_fd93);
        hash ^ (hash >> 32)
    };
    let mut hash = 0x9e37_79b9_7f4a_7c15 ^ key.len() as u64;
    for chunk in key.chunks(8) {
        let mut word = [0; 8];
        word[..chunk.len()].copy_from_slice(chunk);
        hash = mix(hash ^ u64::from_le_bytes(word));
    }
    hash = mix(hash);
    (hash as u32, (hash >> 32) as u32 | 1)
}

/// Simple pure-Rust Bloom filter using Kirsch-Mitzenmacher double hashing (`k = 11`, 16 bits/key, and
/// `k = 7`, 10 bits/key in files of version 1).
#[derive(Clone, Debug)]
struct BloomFilter {
    version: u32,
    bits: Box<[u8]>,
    hash_k: u32,
}

impl BloomFilter {
    fn build(version: u32, hashes: &[(u32, u32)]) -> (Vec<u8>, u32) {
        if hashes.is_empty() {
            return (Vec::new(), 0);
        }
        let (bits_per_key, hash_k) = match version {
            SST_VERSION_V1 => (10, 7),
            _ => (16, 11),
        };
        let target_bits = hashes.len().saturating_mul(bits_per_key).max(512);
        let byte_len = target_bits.div_ceil(8).min(MAX_SST_BLOOM_BYTES);
        let num_bits = (byte_len * 8) as u64;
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
    fn may_contain(&self, (h1, h2): (u32, u32)) -> bool {
        if self.bits.is_empty() || self.hash_k == 0 {
            return true;
        }
        let num_bits = (self.bits.len() * 8) as u64;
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

#[cfg(test)]
thread_local! {
    /// Version of the files this thread writes, to test reading the older one.
    pub(super) static WRITE_VERSION: std::cell::Cell<u32> =
        const { std::cell::Cell::new(SST_VERSION) };
}

/// Streaming writer for a single immutable `idx-NNNNNN.sst` file.
pub(crate) struct SstWriter {
    version: u32,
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
            #[cfg(not(test))]
            version: SST_VERSION,
            #[cfg(test)]
            version: WRITE_VERSION.get(),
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

        self.bloom_hashes.push(bloom_pair_hash(self.version, key));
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

    /// Finalizes, fsyncs, and returns the file's descriptor, unix `(dev, ino)` and segment extents.
    pub(super) fn finish(
        mut self,
    ) -> Result<(SstMeta, SstFileIdentity, BTreeMap<u32, u64>), StoreError> {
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
        let (bloom_bits, bloom_hash_k) = BloomFilter::build(self.version, &self.bloom_hashes);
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
            version: self.version,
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
            is_archive: false,
            min_key: self.min_key.unwrap_or_default(),
            max_key: self.max_key.unwrap_or_default(),
        };
        Ok((sst_meta, file_id, self.seg_extents))
    }
}

/// What finds the blocks of an open file.
enum LoadedFile {
    Sst(Arc<SstLoaded>),
    /// Not the archive itself: a scan has one of these for each, and only the pool limits how many
    /// are open.
    Archive {
        blocks: usize,
    },
}

impl LoadedFile {
    fn block_count(&self) -> usize {
        match self {
            Self::Sst(loaded) => loaded.blocks.len(),
            Self::Archive { blocks } => *blocks,
        }
    }
}

/// Decoded contents of a single 16 KiB SST data block (cached in [`SstBlockCache`]).
type DecodedBlock = Arc<Vec<SstKeyEntry>>;

/// What the lookups of a batch share.
#[derive(Default)]
pub(super) struct BatchCursor {
    /// Adjacent sorted keys often share one decoded SST block.
    block: Option<(u64, u64, DecodedBlock)>,
    /// Bloom filter hashes of the key being looked up, for files of one version. Every run is
    /// asked about them.
    key_hash: Option<(u32, (u32, u32))>,
}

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
    bytes: usize,
    /// [`LoadedSsts::clock`] at the last use.
    last_used: AtomicU64,
}

/// Loaded metadata within a byte budget. The least recently used files are dropped a quarter of
/// the budget at a time, so that a lookup needs no exclusive lock.
#[derive(Default)]
struct LoadedSsts {
    files: FxHashMap<u64, Arc<SstLoaded>>,
    bytes: usize,
    clock: AtomicU64,
}

impl LoadedSsts {
    fn get(&self, sst_id: u64) -> Option<Arc<SstLoaded>> {
        let loaded = self.files.get(&sst_id)?;
        let now = self.clock.fetch_add(1, Ordering::Relaxed);
        loaded.last_used.store(now, Ordering::Relaxed);
        Some(Arc::clone(loaded))
    }

    fn insert(&mut self, sst_id: u64, loaded: Arc<SstLoaded>, max_bytes: usize) {
        self.remove(sst_id);
        if self.bytes.saturating_add(loaded.bytes) > max_bytes {
            let mut by_age: Vec<(u64, u64)> = self
                .files
                .iter()
                .map(|(&id, file)| (file.last_used.load(Ordering::Relaxed), id))
                .collect();
            by_age.sort_unstable();
            for (_, id) in by_age {
                if self.bytes.saturating_add(loaded.bytes) <= max_bytes / 4 * 3 {
                    break;
                }
                self.remove(id);
            }
        }
        let now = self.clock.fetch_add(1, Ordering::Relaxed);
        loaded.last_used.store(now, Ordering::Relaxed);
        self.bytes = self.bytes.saturating_add(loaded.bytes);
        self.files.insert(sst_id, loaded);
    }

    fn remove(&mut self, sst_id: u64) {
        if let Some(old) = self.files.remove(&sst_id) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }
    }
}

/// Shared bounded FD + sparse-index + decoded-block cache pool for reading `idx-NNNNNN.sst`.
pub(super) struct SstReaderPool {
    history_dir: HistoryDirHandle,
    fds: Mutex<LruCache<u64, Arc<File>>>,
    loaded: RwLock<LoadedSsts>,
    /// Locked while one is loaded, so that each is loaded once.
    archives: Mutex<LruCache<u64, Arc<HeaderArchive>>>,
    blocks: Mutex<SstBlockCache>,
    /// The files are not trusted: insist on the order and sizes that the writer produces, so
    /// that reading a file costs no more than its length suggests.
    strict: bool,
}

/// Largest data block in a strict pool. The writer starts a new block after 16 KiB, and keys and
/// inline values are short.
const MAX_STRICT_BLOCK_BYTES: u32 = 1024 * 1024;

impl SstReaderPool {
    /// Refuse files whose blocks or rows repeat, overlap, are out of order or are oversized.
    pub(super) fn strict(mut self) -> Self {
        self.strict = true;
        self
    }

    pub(super) fn new(history_dir: HistoryDirHandle, block_cache_bytes: usize) -> Self {
        Self {
            history_dir,
            fds: Mutex::new(LruCache::new(
                NonZeroUsize::new(MAX_OPEN_SST_FDS).unwrap_or(NonZeroUsize::MIN),
            )),
            loaded: RwLock::new(LoadedSsts::default()),
            archives: Mutex::new(LruCache::new(
                NonZeroUsize::new(MAX_OPEN_ARCHIVES).unwrap_or(NonZeroUsize::MIN),
            )),
            blocks: Mutex::new(SstBlockCache::new(block_cache_bytes)),
            strict: false,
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

    pub(super) fn archive(&self, meta: &SstMeta) -> Result<Arc<HeaderArchive>, StoreError> {
        let mut archives = self
            .archives
            .lock()
            .map_err(|_| StoreError::Custom("header archive lock poisoned".to_string()))?;
        if let Some(archive) = archives.get(&meta.sst_id) {
            return Ok(Arc::clone(archive));
        }
        let name = sst_filename(meta.sst_id);
        let file = self
            .history_dir
            .open_ro_nofollow_regular(&name, false, None)?;
        let archive = Arc::new(HeaderArchive::open(file, meta)?);
        archives.put(meta.sst_id, Arc::clone(&archive));
        Ok(archive)
    }

    fn load(&self, meta: &SstMeta) -> Result<LoadedFile, StoreError> {
        Ok(if meta.is_archive {
            LoadedFile::Archive {
                blocks: self.archive(meta)?.block_count(meta.table_id)?,
            }
        } else {
            LoadedFile::Sst(self.get_or_load_meta(meta)?)
        })
    }

    /// Rows of the block at `at`, in key order.
    fn block_at(
        &self,
        meta: &SstMeta,
        loaded: &LoadedFile,
        at: usize,
        fill_cache: bool,
    ) -> Result<DecodedBlock, StoreError> {
        match loaded {
            LoadedFile::Sst(loaded) => {
                let block = &loaded.blocks[at];
                self.read_block(meta, block.offset, block.len, fill_cache)
            }
            LoadedFile::Archive { .. } => {
                let rows = self.archive(meta)?.block(meta.table_id, at)?;
                if self.strict {
                    self.check_order(meta, &rows)?;
                }
                Ok(Arc::new(rows))
            }
        }
    }

    fn check_order(&self, meta: &SstMeta, rows: &[SstKeyEntry]) -> Result<(), StoreError> {
        if rows.is_sorted_by(|(left, _), (right, _)| left < right) {
            return Ok(());
        }
        Err(StoreError::Custom(format!(
            "rows in idx-{:06}.sst are repeated or out of order",
            meta.sst_id
        )))
    }

    fn get_or_load_meta(&self, meta: &SstMeta) -> Result<Arc<SstLoaded>, StoreError> {
        {
            let loaded = self
                .loaded
                .read()
                .map_err(|_| StoreError::Custom("SST loaded meta lock poisoned".to_string()))?;
            if let Some(l) = loaded.get(meta.sst_id) {
                return Ok(l);
            }
        }
        let file = self.get_or_open_fd(meta)?;
        let footer = verify_sst_file_footer(&file, meta)?;

        // Load and verify Bloom filter.
        let bloom = if footer.bloom_len == 0 {
            BloomFilter {
                version: footer.version,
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
                version: footer.version,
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
            if self.strict
                && (len > MAX_STRICT_BLOCK_BYTES
                    || blocks.last().is_some_and(|last: &BlockIndexEntry| {
                        offset < last.offset + u64::from(last.len) || first_key <= last.first_key
                    }))
            {
                return Err(StoreError::Custom(format!(
                    "sparse index in idx-{:06}.sst is repeated, out of order or oversized",
                    meta.sst_id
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

        let keys: usize = blocks.iter().map(|b| b.first_key.len()).sum();
        let arc = Arc::new(SstLoaded {
            bytes: bloom.bits.len() + keys + std::mem::size_of_val(blocks.as_slice()),
            bloom,
            blocks,
            last_used: AtomicU64::new(0),
        });
        let mut loaded = self
            .loaded
            .write()
            .map_err(|_| StoreError::Custom("SST loaded meta write lock poisoned".to_string()))?;
        loaded.insert(meta.sst_id, Arc::clone(&arc), MAX_LOADED_SST_META_BYTES);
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
        if self.strict {
            self.check_order(meta, &decoded)?;
        }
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

    /// The newest row for `key` in `runs`, or `None` if they hold none or delete it.
    pub(super) fn get_in_runs(
        &self,
        runs: &[Arc<SstRun>],
        key: &[u8],
        fill_cache: bool,
        cursor: &mut BatchCursor,
    ) -> Result<Option<SstEntry>, StoreError> {
        cursor.key_hash = None;
        for run in runs.iter().filter(|run| run.holds(key)) {
            if let Some(file) = run.file_for(key)
                && let Some(entry) = self.get_with_cursor(file, key, fill_cache, cursor)?
            {
                return Ok(Some(entry));
            }
            if is_key_in_range_deletes(&run.range_deletes, key) {
                return Ok(None);
            }
        }
        Ok(None)
    }

    /// Point lookup inside a single SST (returns `Ok(Some(SstEntry))` including `Tombstone`,
    /// or `Ok(None)` if not present in this SST).
    fn get_with_cursor(
        &self,
        meta: &SstMeta,
        key: &[u8],
        fill_cache: bool,
        cursor: &mut BatchCursor,
    ) -> Result<Option<SstEntry>, StoreError> {
        if !meta.may_contain_key_range(key) {
            return Ok(None);
        }
        if meta.is_archive {
            return self.archive(meta)?.get(meta.table_id, key);
        }
        let loaded = self.get_or_load_meta(meta)?;
        let version = loaded.bloom.version;
        let hash = match cursor.key_hash {
            Some((known, hash)) if known == version => hash,
            _ => {
                let hash = bloom_pair_hash(version, key);
                cursor.key_hash = Some((version, hash));
                hash
            }
        };
        if !loaded.bloom.may_contain(hash) {
            return Ok(None);
        }
        let pos = loaded
            .blocks
            .partition_point(|b| b.first_key.as_ref() <= key);
        if pos == 0 {
            return Ok(None);
        }
        let blk_meta = &loaded.blocks[pos - 1];
        let block = match &cursor.block {
            Some((id, offset, block)) if (*id, *offset) == (meta.sst_id, blk_meta.offset) => block,
            _ => {
                &cursor
                    .block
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
    fn iter_from(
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
        let loaded = self.load(&meta)?;
        let start_block = match (start_key, &loaded) {
            (None, _) => 0,
            (Some(sk), LoadedFile::Sst(loaded)) => {
                let p = loaded
                    .blocks
                    .partition_point(|b| b.first_key.as_ref() <= sk);
                p.saturating_sub(1)
            }
            (Some(sk), LoadedFile::Archive { .. }) => {
                self.archive(&meta)?.block_of(meta.table_id, sk)?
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
            loaded.remove(sst_id);
        }
        if let Ok(mut archives) = self.archives.lock() {
            archives.pop(&sst_id);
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
    /// Iterates over the rows of a run from `start_key` on, one open file at a time.
    fn iter_run(
        self: &Arc<Self>,
        run: &Arc<SstRun>,
        start_key: Option<&[u8]>,
        fill_cache: bool,
    ) -> RunIter {
        let start: Option<Box<[u8]>> = start_key.max(run.resume_at.as_deref()).map(Into::into);
        let next_file = start.as_deref().map_or(0, |start: &[u8]| {
            run.files.partition_point(|f| f.max_key.as_ref() < start)
        });
        RunIter {
            pool: Arc::clone(self),
            run: Arc::clone(run),
            next_file,
            start,
            rows: None,
            fill_cache,
        }
    }

    pub(super) fn iter_all(
        self: &Arc<Self>,
        file: &Arc<SstMeta>,
    ) -> Result<SstRangeIter, StoreError> {
        self.iter_from(Arc::clone(file), None, false)
    }

    fn iter_rev(
        self: &Arc<Self>,
        meta: Arc<SstMeta>,
        fill_cache: bool,
    ) -> Result<SstRevIter, StoreError> {
        let loaded = self.load(&meta)?;
        let next_block_idx = loaded.block_count();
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

struct RunIter {
    pool: Arc<SstReaderPool>,
    run: Arc<SstRun>,
    next_file: usize,
    start: Option<Box<[u8]>>,
    rows: Option<SstRangeIter>,
    fill_cache: bool,
}

impl RunIter {
    fn next_entry(&mut self) -> Result<Option<SstKeyEntry>, StoreError> {
        loop {
            if let Some(rows) = &mut self.rows {
                if let Some(entry) = rows.next_entry()? {
                    return Ok(Some(entry));
                }
                self.rows = None;
            }
            let Some(file) = self.run.files.get(self.next_file) else {
                return Ok(None);
            };
            self.next_file += 1;
            self.rows = Some(self.pool.iter_from(
                Arc::clone(file),
                self.start.as_deref(),
                self.fill_cache,
            )?);
        }
    }
}

/// [`RunIter`] from the highest key down.
struct RunRevIter {
    pool: Arc<SstReaderPool>,
    run: Arc<SstRun>,
    files_left: usize,
    rows: Option<SstRevIter>,
}

impl RunRevIter {
    fn next_entry(&mut self) -> Result<Option<SstKeyEntry>, StoreError> {
        loop {
            if let Some(rows) = &mut self.rows {
                if let Some(entry) = rows.next_entry()? {
                    return Ok(self.run.holds(&entry.0).then_some(entry));
                }
                self.rows = None;
            }
            let Some(last) = self.files_left.checked_sub(1) else {
                return Ok(None);
            };
            self.files_left = last;
            let file = Arc::clone(&self.run.files[last]);
            self.rows = Some(self.pool.iter_rev(file, false)?);
        }
    }
}

/// Range deletes of runs, for merging rows out of several of them.
struct RunDeletes(Vec<(usize, Arc<SstRun>)>);

impl RunDeletes {
    /// Ranks are positions in `runs` plus one, as in the merge heaps.
    fn new(runs: &[Arc<SstRun>]) -> Self {
        Self(
            runs.iter()
                .enumerate()
                .filter(|(_, run)| !run.range_deletes.is_empty())
                .map(|(at, run)| (at + 1, Arc::clone(run)))
                .collect(),
        )
    }

    /// Whether a run newer than the one at `rank` deletes `key`.
    fn hide(&self, key: &[u8], rank: usize) -> bool {
        self.0
            .iter()
            .take_while(|(newer, _)| *newer < rank)
            .any(|(_, run)| run.holds(key) && is_key_in_range_deletes(&run.range_deletes, key))
    }
}

/// Lazy reverse block-by-block iterator over a single immutable SST (highest key first).
struct SstRevIter {
    pool: Arc<SstReaderPool>,
    meta: Arc<SstMeta>,
    loaded: LoadedFile,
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
            let decoded = self.pool.block_at(
                &self.meta,
                &self.loaded,
                self.next_block_idx,
                self.fill_cache,
            )?;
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
/// and `runs` in O(1 block) via reverse k-way merge (with an O(#SSTs) zero-I/O fast path when
/// no tombstones or range deletes are present).
pub(super) fn table_last_live_key(
    mem: &BTreeMap<Box<[u8]>, SstEntry>,
    range_deletes: &BTreeMap<Vec<u8>, Vec<u8>>,
    runs: &[Arc<SstRun>],
    pool: &Arc<SstReaderPool>,
) -> Result<Option<Vec<u8>>, StoreError> {
    if runs.is_empty() {
        return Ok(mem
            .iter()
            .rev()
            .find(|(_, e)| !matches!(e, SstEntry::Tombstone))
            .map(|(k, _)| k.to_vec()));
    }
    // Zero-I/O fast path when there are no tombstones or range deletes anywhere in this table.
    let has_mem_tombstone = mem.values().any(|e| matches!(e, SstEntry::Tombstone));
    let run_deletes = RunDeletes::new(runs);
    let has_sst_tombstone = runs
        .iter()
        .any(|run| run.files.iter().any(|f| f.has_tombstones));
    if range_deletes.is_empty()
        && run_deletes.0.is_empty()
        && !has_mem_tombstone
        && !has_sst_tombstone
    {
        let mut best: Option<&[u8]> = mem.last_key_value().map(|(k, _)| k.as_ref());
        // Files of a run being merged were dropped once their highest key moved to the output.
        for sst in runs.iter().filter_map(|run| run.files.last()) {
            if best.is_none_or(|b| sst.max_key.as_ref() > b) {
                best = Some(sst.max_key.as_ref());
            }
        }
        return Ok(best.map(|k| k.to_vec()));
    }

    // General exact reverse k-way merge (reads only the tail block(s) needed).
    let mut mem_rev = mem.iter().rev();
    let mut sst_iters = Vec::with_capacity(runs.len());
    let mut heap: BinaryHeap<RevMergeHeapItem> = BinaryHeap::with_capacity(runs.len() + 1);
    if let Some((k, e)) = mem_rev.next() {
        heap.push(RevMergeHeapItem {
            key: k.clone(),
            rank: 0,
            entry: e.clone(),
        });
    }
    for (i, run) in runs.iter().enumerate() {
        let mut it = RunRevIter {
            pool: Arc::clone(pool),
            run: Arc::clone(run),
            files_left: run.files.len(),
            rows: None,
        };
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
        if winner.rank > 0
            && (is_key_in_range_deletes(range_deletes, &winner.key)
                || run_deletes.hide(&winner.key, winner.rank))
        {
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
    loaded: Option<LoadedFile>,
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
        if self.next_block_idx >= loaded.block_count() {
            self.cur_block = None;
            return Ok(false);
        }
        let decoded = pool.block_at(meta, loaded, self.next_block_idx, self.fill_cache)?;
        self.next_block_idx += 1;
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
/// tombstones shadowing SST keys (`rank > 0`), and `N` runs ordered newest-to-oldest.
pub(super) struct SstMergeIter {
    mem_entries: std::vec::IntoIter<(Box<[u8]>, SstEntry)>,
    sst_iters: Vec<RunIter>,
    range_deletes: BTreeMap<Vec<u8>, Vec<u8>>,
    run_deletes: RunDeletes,
    heap: BinaryHeap<Reverse<MergeHeapItem>>,
    drop_tombstones: bool,
    failed: bool,
    /// Rows taken from the sources, including the ones not returned.
    rows_read: u64,
    /// Ends the iteration before a new key once this many rows were read.
    row_limit: Option<u64>,
}

impl SstMergeIter {
    /// The first key not merged, when [`Self::row_limit`] ended the iteration.
    fn resume_key(&self) -> Option<&[u8]> {
        self.heap.peek().map(|Reverse(next)| next.key.as_ref())
    }

    pub(super) fn new(
        mem_entries: Vec<(Box<[u8]>, SstEntry)>,
        range_deletes: BTreeMap<Vec<u8>, Vec<u8>>,
        runs: &[Arc<SstRun>],
        pool: &Arc<SstReaderPool>,
        start_key: Option<&[u8]>,
        fill_cache: bool,
        drop_tombstones: bool,
    ) -> Result<Self, StoreError> {
        let mut mem_iter = mem_entries.into_iter();
        let mut sst_iters = Vec::with_capacity(runs.len());
        let mut heap = BinaryHeap::with_capacity(runs.len() + 1);

        if let Some((k, e)) = mem_iter.next() {
            heap.push(Reverse(MergeHeapItem {
                key: k,
                rank: 0,
                entry: e,
            }));
        }
        for (i, run) in runs.iter().enumerate() {
            let mut it = pool.iter_run(run, start_key, fill_cache);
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
            run_deletes: RunDeletes::new(runs),
            heap,
            drop_tombstones,
            failed: false,
            rows_read: 0,
            row_limit: None,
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
        while self.row_limit.is_none_or(|limit| self.rows_read < limit) {
            let Some(Reverse(winner)) = self.heap.pop() else {
                break;
            };
            self.rows_read += 1;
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
                self.rows_read += 1;
                if let Err(err) = self.refill(dup.rank) {
                    self.failed = true;
                    return Err(err);
                }
            }
            // SST entries (`rank > 0`) are shadowed by `range_deletes` unless `mem` (`rank == 0`)
            // re-inserted the key after the range delete.
            if winner.rank > 0
                && (is_key_in_range_deletes(&self.range_deletes, &winner.key)
                    || self.run_deletes.hide(&winner.key, winner.rank))
            {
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
/// On any error the files created so far are unlinked.
pub(super) fn write_chunked_ssts<I>(
    history_dir: &HistoryDirHandle,
    table_id: u8,
    next_sst_id: &mut u64,
    mut iter: I,
    target_file_bytes: u64,
) -> Result<WrittenSsts, StoreError>
where
    I: Iterator<Item = Result<SstKeyEntry, StoreError>>,
{
    let mut out = WrittenSsts::default();
    let mut current: Option<SstWriter> = None;

    let run: Result<(), StoreError> = (|| {
        for item in iter.by_ref() {
            let (key, entry) = item?;
            if let Some(ref w) = current
                && w.entry_count() > 0
                && w.approximate_bytes_written() >= target_file_bytes
                && let Some(finished) = current.take()
            {
                let (meta, fid, extents) = finished.finish()?;
                out.files.push((meta, fid));
                merge_extents(&mut out.seg_extents, extents);
            }
            if current.is_none() {
                let sst_id = *next_sst_id;
                *next_sst_id = sst_id
                    .checked_add(1)
                    .ok_or_else(|| StoreError::Custom("SST id overflow".to_string()))?;
                current = Some(SstWriter::create(history_dir, sst_id, table_id)?);
                out.names.push(sst_filename(sst_id));
            }
            if let Some(ref mut writer) = current {
                writer.add(&key, &entry)?;
            }
        }
        if let Some(finished) = current.take() {
            let (meta, fid, extents) = finished.finish()?;
            out.files.push((meta, fid));
            merge_extents(&mut out.seg_extents, extents);
        }
        Ok(())
    })();

    if let Err(err) = run {
        drop(current);
        for fname in &out.names {
            let _ = history_dir.remove_file_if_present(fname);
        }
        return Err(err);
    }

    Ok(out)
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::as_conversions)]
    use super::*;

    #[test]
    fn filters_find_every_key_and_few_others() {
        let key = |n: u64| {
            let mut key = [0u8; 32];
            for (i, word) in key.chunks_mut(8).enumerate() {
                let mixed = (n * 4 + i as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                word.copy_from_slice(&(mixed ^ (mixed >> 29)).to_le_bytes());
            }
            key
        };
        let keys = 40_000u64;
        // Hashes, block numbers and short text keys, as the tables have them.
        let kinds: [&dyn Fn(u64) -> Vec<u8>; 3] =
            [&|n| key(n).to_vec(), &|n| n.to_le_bytes().to_vec(), &|n| {
                format!("k{n}").into_bytes()
            }];
        for (kind, key) in kinds.into_iter().enumerate() {
            let hashes: Vec<_> = (0..keys)
                .map(|n| bloom_pair_hash(SST_VERSION, &key(n)))
                .collect();
            let (bits, hash_k) = BloomFilter::build(SST_VERSION, &hashes);
            let filter = BloomFilter {
                version: SST_VERSION,
                bits: bits.into(),
                hash_k,
            };
            assert!(hashes.iter().all(|&hash| filter.may_contain(hash)));
            let wrong = (keys..11 * keys)
                .filter(|&n| filter.may_contain(bloom_pair_hash(SST_VERSION, &key(n))))
                .count();
            // 0.05% in theory.
            assert!(wrong < 400, "kind {kind}: {wrong} of {} keys", 10 * keys);
        }
    }
}
