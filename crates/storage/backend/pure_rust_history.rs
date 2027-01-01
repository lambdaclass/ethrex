#![forbid(unsafe_code)]

//! Pure-Rust on-disk [`ChainHistoryStore`] implementation (`EthrexDbChainHistory`) for Wave A
//! Stage 2b of RocksDB removal.
//!
//! Replaces the remaining 15 active RocksDB sidecar column families (8 cold chain-history tables
//! + 7 mutable consensus/sync/pending-block metadata tables, plus optional legacy bytecode
//! fallback tables when `CodeSlab` is explicitly disabled) with zero C++ dependencies, zero
//! `unsafe` code, and zero new external crates.
//!
//! ## On-Disk Format (`<datadir>/chain_history/`)
//! - `<datadir>/LOCK`: Exclusive POSIX `fcntl(F_SETLK)` + Linux `flock` + shared process-wide
//!   datadir inode registry via [`crate::store::acquire_history_lock_guard`], mutually
//!   exclusive with both legacy RocksDB writers and concurrent `EthrexDbChainHistory` instances
//!   (same-process and cross-process).
//! - `format.id`: Immutable CRC32C-verified format identity header created on initialization so a
//!   missing `manifest.bin` always fails closed instead of silently reopening as empty.
//! - `seg-NNNNNN.dat`: Append-only, CRC32C-checksummed cold value segments (rotated at 256 MiB by
//!   default). Cold values (`> 64 B`) are never held in the in-memory table index — only 20-byte
//!   [`ValueLoc`] pointers (binding `seg_id`, `offset`, `len`, and expected `crc32c`) are indexed,
//!   with a strictly byte-bounded LRU value cache and bounded segment file-descriptor LRU.
//! - `wal-NNNNNN.log`: Crash-safe, CRC32C-checksummed atomic batch commit log with strict
//!   monotonic sequence continuity (`seq == expected_seq`). Each `WriteBatch::commit` appends one
//!   atomic `WAL1` frame after appending any cold values to the active segment. `sync_wal()`
//!   fsyncs dirty segments and directory entries, appends a `WAL_OP_SYNC_BARRIER` frame, and
//!   fsyncs the WAL so corruption in any synced batch always fails closed.
//! - `manifest.bin`: Streamed (`BufWriter` + incremental CRC32C), atomically replaced
//!   (`prepare next WAL + fsync` -> `write-temp` -> `sync_all` -> `rename` -> `dir fsync`) index
//!   snapshot written on initialization, `flush()`, periodic WAL compaction, and
//!   `create_checkpoint()`.
//!
//! ## Memory Model & Stage 3 Scaling Note
//! Cold record payloads (`> 64 B`) live off-heap in `seg-*.dat` with a strictly byte-bounded LRU
//! cache (`<= 32 MiB`) and bounded descriptor cache (`<= 64` FDs). Each table keeps its recent
//! changes in a `BTreeMap` and the rest of its key-to-[`ValueLoc`] index in immutable
//! `idx-NNNNNN.sst` files, grouped into sorted runs (see `pure_rust_index::SstRun`). Runs merge in
//! tiers and in steps, so a commit never waits for a table to be rewritten.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
#[cfg(not(unix))]
use std::fs::OpenOptions;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use ethrex_common::H256;
use lru::LruCache;
use rustc_hash::FxHashMap;

use crate::api::tables::{
    ACCOUNT_CODE_METADATA, ACCOUNT_CODES, ACCOUNT_FLATKEYVALUE, ACCOUNT_TRIE_NODES, BAD_BLOCKS,
    BLOCK_ACCESS_LISTS, BLOCK_NUMBERS, BODIES, CANONICAL_BLOCK_HASHES, CHAIN_DATA,
    EXECUTION_WITNESSES, FULLSYNC_HEADERS, HEADERS, INVALID_CHAINS, MISC_VALUES, PENDING_BLOCKS,
    RECEIPTS_V2, SNAP_STATE, STATE_HISTORY, STORAGE_FLATKEYVALUE, STORAGE_TRIE_NODES,
    TRANSACTION_LOCATIONS,
};
use crate::api::{
    PrefixResult, SpeculativeBatchResult, StorageBackend, StorageLockedView, StorageReadView,
    StorageWriteBatch,
};
use crate::backend::chain_history::ChainHistoryStore;
use crate::backend::header_archive::{self, HeaderArchive, Table, hash_of_key};
use crate::backend::pure_rust_index::{
    BatchCursor, DEFAULT_SST_BLOCK_CACHE_BYTES, MAX_WAITING_RUNS, SST_TARGET_FILE_BYTES, SstEntry,
    SstFileIdentity, SstKeyEntry, SstMergeIter, SstMeta, SstReaderPool, SstRun, advance_merge,
    is_key_in_range_deletes, level_for_rows, pending_merges, runs_from_v3, sst_filename,
    table_last_live_key, validate_runs, verify_index_file, write_chunked_ssts,
};
use crate::error::StoreError;
use crate::store::{HistoryLockGuard, acquire_history_lock_guard};
use ethrex_crypto::keccak::keccak_hash;

/// Subdirectory inside `<datadir>` holding pure-Rust segments, WALs, and manifest.
pub const CHAIN_HISTORY_SUBDIR: &str = "chain_history";

/// Reserved atomic-detach trash directory used during crash-atomic `removedb` / backend
/// transitions so `chain_history/` is moved out of the active namespace and fsynced before
/// recursive deletion.
pub const TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR: &str = ".ethrex_transition_trash_chain_history";

const FORMAT_ID_FILENAME: &str = "format.id";
const FORMAT_MAGIC: [u8; 4] = *b"EDBF";
const FORMAT_VERSION: u32 = 1;

const DURABLE_MARK_FILENAME: &str = "durable.bin";
const DURABLE_MAGIC: [u8; 4] = *b"EDBD";
const DURABLE_RECORD_LEN: usize = 32; // magic(4) + wal_id(8) + durable_len(8) + durable_seq(8) + crc32c(4)

const SEGMENT_MAGIC: [u8; 4] = *b"EDBH";
const SEGMENT_RECORD_HEADER_LEN: usize = 12; // magic(4) + len(4) + crc32c(4)
const WAL_MAGIC: [u8; 4] = *b"WAL1";
const WAL_FRAME_HEADER_LEN: usize = 12; // magic(4) + payload_len(4) + payload_crc32c(4)
const MANIFEST_MAGIC: [u8; 4] = *b"EDBM";
const MANIFEST_VERSION_V2: u32 = 2; // v2 binds ValueLoc.crc32c (in-memory BTreeMap only)
const MANIFEST_VERSION_V3: u32 = 3; // v3 adds disk-backed immutable idx-*.sst descriptors + range_deletes
const MANIFEST_VERSION: u32 = 4; // v4 groups the SSTs of a table into sorted runs with levels
const MANIFEST_VERSION_ARCHIVE: u32 = 5; // v4 with header archives, only written if there are any
/// Tables under this fraction of the flush threshold stay in `manifest.bin` when others are flushed.
const MIN_FLUSH_FRACTION: usize = 4;
/// Rows one step of a run merge reads, in memtables, and the least a commit merges if it can.
const MERGE_STEP_MEMTABLES: usize = 16;

/// Values `<= 64` bytes are stored inline in WAL/manifest (zero extra disk seek for small
/// metadata, `canonical_block_hashes`, and `block_numbers`); larger values go into cold
/// append-only segments so cold payloads stay off the heap.
pub(super) const INLINE_VALUE_THRESHOLD: usize = 64;

/// Default rotation size for active cold value segments (256 MiB).
const DEFAULT_SEGMENT_ROTATE_BYTES: u64 = 256 * 1024 * 1024;

/// Compact manifest & rotate WAL once uncompacted WAL exceeds 32 MiB.
const WAL_COMPACT_THRESHOLD_BYTES: u64 = 32 * 1024 * 1024;

/// Flush a table's in-memory delta to an immutable `idx-NNNNNN.sst` file once it reaches this
/// many entries (eliminating unbounded heap & `manifest.bin` growth on archival histories).
const DEFAULT_SST_FLUSH_THRESHOLD_ENTRIES: usize = 4_096;

/// Explicit safety caps enforced identically on BOTH write and read paths.
pub(super) const MAX_RECORD_VALUE_BYTES: u32 = 64 * 1024 * 1024;
const MAX_WAL_FILE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_MANIFEST_FILE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_WAL_OPS_PER_FRAME: usize = 1_000_000;
/// Headroom reserved in `MAX_WAL_FILE_BYTES` so `sync_wal()` can always append a 26-byte
/// `WAL_OP_SYNC_BARRIER` frame after any accepted commit.
const SYNC_BARRIER_HEADROOM_BYTES: u64 = 64;

/// Upper cap for the bounded cold-value LRU cache.
const MAX_VALUE_CACHE_BYTES: usize = 32 * 1024 * 1024;
const MIN_VALUE_CACHE_BYTES: usize = 1024 * 1024;
const MAX_VALUE_CACHE_ENTRIES: usize = 16_384;

/// Upper cap for open read-only segment file descriptors.
const MAX_OPEN_SEGMENT_FDS: usize = 64;
const MAX_RECOVERY_SEGMENT_FDS: usize = 16;

const WAL_OP_PUT_INLINE: u8 = 1;
const WAL_OP_PUT_SEGMENT: u8 = 2;
const WAL_OP_DELETE: u8 = 3;
const WAL_OP_DELETE_RANGE: u8 = 4;
const WAL_OP_CLEAR_TABLE: u8 = 5;
const WAL_OP_SYNC_BARRIER: u8 = 6;

const ENTRY_TAG_INLINE: u8 = 1;
const ENTRY_TAG_SEGMENT: u8 = 2;
const ENTRY_TAG_TOMBSTONE: u8 = 3;

/// Number of persistent tables stored by `EthrexDbChainHistory`:
/// 8 `CHAIN_HISTORY_TABLES` + 7 `SIDECAR_METADATA_TABLES` + 2 `CODE_TABLES_WITH_LEGACY_FALLBACK`.
const NUM_STORED_TABLES: usize = 17;

pub(super) const HEADERS_ID: u8 = 0;
pub(super) const CANONICAL_BLOCK_HASHES_ID: u8 = 3;
pub(super) const BLOCK_NUMBERS_ID: u8 = 4;

/// Physical table routing classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TableRoute {
    /// Stored persistently at index `0..NUM_STORED_TABLES`.
    Stored(usize),
    /// Handled natively by EthrexDB v6 (`ETHREXDB_STATE_TABLES` and `STATE_HISTORY`):
    /// clean empty-table no-op semantics.
    EmptyNoOp,
}

fn route_table(table: &str) -> Result<TableRoute, StoreError> {
    match table {
        // Category 1: 8 cold chain-history tables
        HEADERS => Ok(TableRoute::Stored(HEADERS_ID.into())),
        BODIES => Ok(TableRoute::Stored(1)),
        RECEIPTS_V2 => Ok(TableRoute::Stored(2)),
        CANONICAL_BLOCK_HASHES => Ok(TableRoute::Stored(CANONICAL_BLOCK_HASHES_ID.into())),
        BLOCK_NUMBERS => Ok(TableRoute::Stored(BLOCK_NUMBERS_ID.into())),
        TRANSACTION_LOCATIONS => Ok(TableRoute::Stored(5)),
        BLOCK_ACCESS_LISTS => Ok(TableRoute::Stored(6)),
        EXECUTION_WITNESSES => Ok(TableRoute::Stored(7)),
        // Category 2: 7 mutable metadata tables
        CHAIN_DATA => Ok(TableRoute::Stored(8)),
        MISC_VALUES => Ok(TableRoute::Stored(9)),
        SNAP_STATE => Ok(TableRoute::Stored(10)),
        FULLSYNC_HEADERS => Ok(TableRoute::Stored(11)),
        PENDING_BLOCKS => Ok(TableRoute::Stored(12)),
        INVALID_CHAINS => Ok(TableRoute::Stored(13)),
        BAD_BLOCKS => Ok(TableRoute::Stored(14)),
        // Bytecode fallback tables (used when CodeSlab is disabled, on pre-CodeSlab fallback
        // reads, or when `ACCOUNT_CODE_METADATA` is written before its corresponding code entry)
        ACCOUNT_CODES => Ok(TableRoute::Stored(15)),
        ACCOUNT_CODE_METADATA => Ok(TableRoute::Stored(16)),
        // Native EthrexDB live state & legacy state journal: empty-table no-op
        ACCOUNT_FLATKEYVALUE | STORAGE_FLATKEYVALUE | ACCOUNT_TRIE_NODES | STORAGE_TRIE_NODES
        | STATE_HISTORY => Ok(TableRoute::EmptyNoOp),
        other => Err(StoreError::Custom(format!(
            "unknown storage table '{other}' in EthrexDbChainHistory"
        ))),
    }
}

/// Pure-Rust Castagnoli CRC32C (`0x82F6_3B78`, RFC 3720 / iSCSI) — zero external crates,
/// zero `unsafe`.
const CRC32C_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0x82F6_3B78;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

// Slicing by eight. Row n is the contribution of a byte followed by n zero
// bytes. Generate the 8 KiB table at compile time from the existing polynomial.
static CRC32C_SLICES: [[u32; 256]; 8] = {
    let mut slices = [CRC32C_TABLE; 8];
    let mut row = 1;
    while row < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = slices[row - 1][i];
            slices[row][i] = (prev >> 8) ^ CRC32C_TABLE[(prev & 255) as usize];
            i += 1;
        }
        row += 1;
    }
    slices
};

#[inline]
pub(crate) fn crc32c_update(mut crc: u32, data: &[u8]) -> u32 {
    crc = !crc;
    let (chunks, tail) = data.as_chunks::<8>();
    for &[a, b, c, d, e, f, g, h] in chunks {
        let [w, x, y, z] = crc.to_le_bytes();
        crc = CRC32C_SLICES[7][usize::from(w ^ a)]
            ^ CRC32C_SLICES[6][usize::from(x ^ b)]
            ^ CRC32C_SLICES[5][usize::from(y ^ c)]
            ^ CRC32C_SLICES[4][usize::from(z ^ d)]
            ^ CRC32C_SLICES[3][usize::from(e)]
            ^ CRC32C_SLICES[2][usize::from(f)]
            ^ CRC32C_SLICES[1][usize::from(g)]
            ^ CRC32C_SLICES[0][usize::from(h)];
    }
    for &b in tail {
        let idx = ((crc ^ (b as u32)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32C_TABLE[idx];
    }
    !crc
}

#[inline]
pub(crate) fn crc32c(data: &[u8]) -> u32 {
    crc32c_update(0, data)
}

/// Safe positional `pread` helper shared with `pure_rust_index` (zero `unsafe`).
pub(super) fn pread_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(buf, offset)
    }
    #[cfg(not(unix))]
    {
        let mut cloned = file.try_clone()?;
        cloned.seek(SeekFrom::Start(offset))?;
        cloned.read_exact(buf)
    }
}

/// Streaming writer that computes Castagnoli CRC32C incrementally and enforces an exact byte
/// budget BEFORE finalizing so the writer can never publish a manifest recovery would reject.
struct Crc32cWriter<W: Write> {
    inner: W,
    crc: u32,
    bytes_written: u64,
    max_body_bytes: u64,
}

impl<W: Write> Crc32cWriter<W> {
    fn new(inner: W, max_total_bytes: u64) -> Self {
        Self {
            inner,
            crc: 0,
            bytes_written: 0,
            max_body_bytes: max_total_bytes.saturating_sub(4),
        }
    }

    fn write_all_checked(&mut self, buf: &[u8]) -> Result<(), StoreError> {
        let next = self
            .bytes_written
            .checked_add(buf.len() as u64)
            .ok_or_else(|| StoreError::Custom("manifest byte counter overflow".to_string()))?;
        if next > self.max_body_bytes {
            return Err(StoreError::Custom(format!(
                "manifest size would exceed MAX_MANIFEST_FILE_BYTES ({MAX_MANIFEST_FILE_BYTES} bytes)"
            )));
        }
        self.crc = crc32c_update(self.crc, buf);
        self.inner
            .write_all(buf)
            .map_err(|e| StoreError::Custom(format!("failed writing manifest stream: {e}")))?;
        self.bytes_written = next;
        Ok(())
    }

    fn finish(mut self) -> Result<(W, u64), StoreError> {
        let crc_bytes = self.crc.to_le_bytes();
        self.inner
            .write_all(&crc_bytes)
            .map_err(|e| StoreError::Custom(format!("failed writing manifest CRC32C: {e}")))?;
        self.inner
            .flush()
            .map_err(|e| StoreError::Custom(format!("failed flushing manifest stream: {e}")))?;
        let total_bytes = self
            .bytes_written
            .checked_add(4)
            .ok_or_else(|| StoreError::Custom("manifest byte counter overflow".to_string()))?;
        Ok((self.inner, total_bytes))
    }
}

/// Compact 20-byte pointer to an immutable CRC32C-verified record inside `seg-NNNNNN.dat`,
/// binding the expected payload `crc32c` so replacing a segment with another valid record of
/// identical length is always detected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct ValueLoc {
    pub(super) seg_id: u32,
    pub(super) offset: u64,
    pub(super) len: u32,
    pub(super) crc32c: u32,
}

impl ValueLoc {
    pub(super) fn record_end(&self) -> Option<u64> {
        self.offset
            .checked_add(SEGMENT_RECORD_HEADER_LEN as u64)
            .and_then(|v| v.checked_add(u64::from(self.len)))
    }
}

/// Indexed value entry: tiny values (`<= 64 B`) stay inline; larger cold values store only
/// a 20-byte [`ValueLoc`] pointer to `seg-NNNNNN.dat`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum StoredEntry {
    Inline(Box<[u8]>),
    Segment(ValueLoc),
}

/// Two-tier persistent table index:
/// - `mem`: bounded recent delta (`Inline` | `Segment` | `Tombstone`), flushed to `idx-*.sst`
///   during manifest compaction once it grows past `sst_flush_threshold_entries`.
/// - `range_deletes`: disjoint half-open intervals `[start, end)` shadowing older keys in `runs`
///   for keys not subsequently re-inserted into `mem`. They move to a run along with `mem`.
/// - `runs`: immutable disk-backed `idx-NNNNNN.sst` files, as sorted runs ordered newest-to-oldest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TableIndex {
    mem: BTreeMap<Box<[u8]>, SstEntry>,
    range_deletes: BTreeMap<Vec<u8>, Vec<u8>>,
    runs: Vec<Arc<SstRun>>,
}

impl TableIndex {
    fn has_archive(&self) -> bool {
        self.runs.last().is_some_and(|run| run.is_archive())
    }

    /// Every SST file of the table.
    fn ssts(&self) -> impl Iterator<Item = &Arc<SstMeta>> {
        self.runs.iter().flat_map(|run| &run.files)
    }

    fn lookup(
        &self,
        key: &[u8],
        sst_pool: &SstReaderPool,
        fill_cache: bool,
    ) -> Result<Option<StoredEntry>, StoreError> {
        self.lookup_with_cursor(key, sst_pool, fill_cache, &mut BatchCursor::default())
    }

    fn lookup_with_cursor(
        &self,
        key: &[u8],
        sst_pool: &SstReaderPool,
        fill_cache: bool,
        cursor: &mut BatchCursor,
    ) -> Result<Option<StoredEntry>, StoreError> {
        if let Some(entry) = self.mem.get(key) {
            return Ok(entry.clone().into_stored());
        }
        if self.runs.is_empty() {
            return Ok(None);
        }
        if is_key_in_range_deletes(&self.range_deletes, key) {
            return Ok(None);
        }
        Ok(sst_pool
            .get_in_runs(&self.runs, key, fill_cache, cursor)?
            .and_then(SstEntry::into_stored))
    }

    fn first_live_key(&self, sst_pool: &Arc<SstReaderPool>) -> Result<Option<Vec<u8>>, StoreError> {
        if self.runs.is_empty() {
            return Ok(self
                .mem
                .iter()
                .find(|(_, e)| !matches!(e, SstEntry::Tombstone))
                .map(|(k, _)| k.to_vec()));
        }
        let mem_entries: Vec<(Box<[u8]>, SstEntry)> = self
            .mem
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut iter = SstMergeIter::new(
            mem_entries,
            self.range_deletes.clone(),
            &self.runs,
            sst_pool,
            None,
            false,
            true,
        )?;
        Ok(iter.next_entry()?.map(|(k, _)| k.to_vec()))
    }

    fn last_live_key(&self, sst_pool: &Arc<SstReaderPool>) -> Result<Option<Vec<u8>>, StoreError> {
        table_last_live_key(&self.mem, &self.range_deletes, &self.runs, sst_pool)
    }

    fn has_live_entries(&self, sst_pool: &Arc<SstReaderPool>) -> Result<bool, StoreError> {
        if self.runs.is_empty() {
            return Ok(self.mem.values().any(|e| !matches!(e, SstEntry::Tombstone)));
        }
        Ok(self.first_live_key(sst_pool)?.is_some())
    }

    fn recompute_manifest_bytes(&self) -> u64 {
        let mut total = 0u64;
        for (k, e) in &self.mem {
            total = total.saturating_add(entry_manifest_bytes(k.len(), e));
        }
        for (s, e) in &self.range_deletes {
            total = total.saturating_add(range_delete_manifest_bytes(s, e));
        }
        for run in &self.runs {
            total = total.saturating_add(run.serialized_bytes());
        }
        total
    }
}

/// Base serialized byte size of an empty `manifest.bin` v4:
/// header (40B: magic+ver+next_wal+next_seq+active_seg+num_tables+next_sst_id)
/// + `NUM_STORED_TABLES` * 16B per-table counts (`mem_count:u64 + range_del_count:u32 + run_count:u32`)
/// + trailing CRC32C (4B).
const MANIFEST_BASE_BYTES: u64 = 40 + (NUM_STORED_TABLES as u64) * 16 + 4;

/// Immutable MVCC snapshot of all persistent table indexes.
///
/// Each table is wrapped in its own `Arc<TableIndex>` so `begin_snapshot_read()` clones only 17
/// `Arc` pointers (~50 ns) and commits mutate untouched tables with zero cloning (and mutate
/// touched tables in place whenever no active snapshot shares that table's `Arc`).
#[derive(Clone, Debug)]
struct IndexState {
    tables: [Arc<TableIndex>; NUM_STORED_TABLES],
    /// Exact serialized byte contribution of each table to `manifest.bin` v4, maintained
    /// incrementally so commit preflight is O(batch) instead of O(total keys).
    table_manifest_bytes: [u64; NUM_STORED_TABLES],
}

impl Default for IndexState {
    fn default() -> Self {
        Self {
            tables: std::array::from_fn(|_| Arc::new(TableIndex::default())),
            table_manifest_bytes: [0u64; NUM_STORED_TABLES],
        }
    }
}

#[inline]
fn entry_manifest_bytes(key_len: usize, entry: &SstEntry) -> u64 {
    match entry {
        SstEntry::Inline(v) => 9u64 + (key_len as u64) + (v.len() as u64),
        SstEntry::Segment(_) => 25u64 + (key_len as u64),
        SstEntry::Tombstone => 5u64 + (key_len as u64),
    }
}

#[inline]
fn range_delete_manifest_bytes(start: &[u8], end: &[u8]) -> u64 {
    8u64 + (start.len() as u64) + (end.len() as u64)
}

#[inline]
fn projected_entry_manifest_bytes(key_len: usize, vlen: usize) -> Result<u64, StoreError> {
    if vlen <= INLINE_VALUE_THRESHOLD {
        9u64.checked_add(key_len as u64)
            .and_then(|n| n.checked_add(vlen as u64))
            .ok_or_else(|| StoreError::Custom("manifest entry size overflow".to_string()))
    } else {
        25u64
            .checked_add(key_len as u64)
            .ok_or_else(|| StoreError::Custom("manifest entry size overflow".to_string()))
    }
}

/// Thread-safe handle to a read-only segment file.
struct ReadSegment {
    #[cfg(unix)]
    file: File,
    #[cfg(not(unix))]
    file: Mutex<File>,
}

/// Kernel-pinned handle to a `chain_history/` directory.
///
/// On Unix, retains an `Arc<rustix::fd::OwnedFd>` opened with
/// `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` so every live mutation, recovery read,
/// segment open, atomic `manifest.bin`/`durable.bin` rename, unlink, fsync, and checkpoint
/// hard-link/copy operates strictly relative to the pinned directory inode — completely immune to
/// concurrent directory substitution.
#[derive(Clone)]
pub(super) struct HistoryDirHandle {
    path: PathBuf,
    #[cfg(unix)]
    dir_fd: Arc<rustix::fd::OwnedFd>,
    /// Whether a sync of anything in the directory failed, for all clones.
    tainted: Arc<AtomicBool>,
}

/// Left in `chain_history/` when the kernel reported that a write did not reach the disk. Linux
/// reports that once, and can keep the pages in memory, marked clean: the next process would read
/// records that the disk does not have, and its own syncs would succeed. EthrexDB does the same for
/// its bytecode file. The marker is written to storage that just failed, so this process also
/// remembers ([`TAINTED_DIRS`]).
pub const TAINT_FILENAME: &str = "writeback.taint";
const TAINT_TEXT: &[u8] = b"A write to this chain history may not have reached the disk.\n\
    Stop the node, reboot or remount the file system, check the storage, and then\n\
    delete this file. If the node does not start after that, sync again.\n";

/// Inodes of the directories tainted since this process started.
static TAINTED_DIRS: Mutex<BTreeSet<(u64, u64)>> = Mutex::new(BTreeSet::new());

/// Directories whose next sync of a file reports an error.
#[cfg(test)]
static FAIL_SYNC_IN: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Directories whose own next sync reports an error.
#[cfg(test)]
static FAIL_DIR_SYNC_IN: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

impl HistoryDirHandle {
    fn inode(&self) -> Option<(u64, u64)> {
        #[cfg(unix)]
        {
            let stat = rustix::fs::fstat(&*self.dir_fd).ok()?;
            Some(crate::store::unix_file_id_from_stat(&stat))
        }
        #[cfg(not(unix))]
        None
    }

    /// Syncs a file whose contents are, or will be, relied on after a restart.
    fn sync_file(&self, file: &File) -> io::Result<()> {
        #[cfg(test)]
        {
            let mut failing = FAIL_SYNC_IN.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(index) = failing.iter().position(|dir| *dir == self.path) {
                failing.remove(index);
                let err = io::Error::other("injected sync failure");
                self.taint(&err);
                return Err(err);
            }
        }
        file.sync_all().inspect_err(|err| self.taint(err))
    }

    /// Records that what was written here may not be on disk.
    fn taint(&self, err: &dyn fmt::Display) {
        self.tainted.store(true, Ordering::Release);
        if let Some(inode) = self.inode() {
            TAINTED_DIRS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(inode);
        }
        let marker = self.entry_display(TAINT_FILENAME);
        // It counts as soon as it exists, whatever becomes of its text.
        let written = match self.entry_exists(TAINT_FILENAME) {
            Ok(true) => Ok(()),
            _ => self
                .create_new_rw(TAINT_FILENAME)
                .and_then(|mut file| {
                    file.write_all(TAINT_TEXT)
                        .and_then(|()| file.sync_all())
                        .map_err(|e| StoreError::Custom(e.to_string()))
                })
                .and_then(|()| self.sync_dir_entries()),
        };
        tracing::error!(
            %err,
            marker = %marker.display(),
            marker_error = written.err().map(|e| e.to_string()),
            "A write to the chain history may not have reached the disk. It cannot be opened again until the marker is deleted, see its text"
        );
    }

    /// Fails while the directory is tainted.
    fn check_not_tainted(&self) -> Result<(), StoreError> {
        self.check_not_tainted_here()?;
        let inode = self.inode();
        if cfg!(unix) && inode.is_none() {
            return Err(StoreError::Custom(format!(
                "failed to identify {}",
                self.path.display()
            )));
        }
        let by_another_handle = inode.is_some_and(|inode| {
            TAINTED_DIRS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&inode)
        });
        self.refuse_if(by_another_handle || self.entry_exists(TAINT_FILENAME)?)
    }

    /// Fails if this handle has tainted the directory. For every write and copy, also after a
    /// failure that left the files as they were: syncs can no longer be trusted.
    fn check_not_tainted_here(&self) -> Result<(), StoreError> {
        self.refuse_if(self.tainted.load(Ordering::Acquire))
    }

    fn refuse_if(&self, tainted: bool) -> Result<(), StoreError> {
        if tainted {
            return Err(StoreError::Custom(format!(
                "a write to {} may not have reached the disk. Reboot or remount the file system, check the storage, and then delete {}",
                self.path.display(),
                self.entry_display(TAINT_FILENAME).display()
            )));
        }
        Ok(())
    }
}

impl fmt::Debug for HistoryDirHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HistoryDirHandle")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl HistoryDirHandle {
    fn open_existing(path: &Path) -> Result<Self, StoreError> {
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags, openat};
            let fd = openat(
                rustix::fs::CWD,
                path,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| {
                StoreError::Custom(format!(
                    "refusing to open non-directory or symlinked chain history path {}: {e}",
                    path.display()
                ))
            })?;
            Ok(Self {
                path: path.to_path_buf(),
                dir_fd: Arc::new(fd),
                tainted: Default::default(),
            })
        }
        #[cfg(not(unix))]
        {
            let meta = fs::symlink_metadata(path).map_err(|e| {
                StoreError::Custom(format!(
                    "failed to stat {} while opening EthrexDbChainHistory: {e}",
                    path.display()
                ))
            })?;
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(StoreError::Custom(format!(
                    "refusing to open non-directory or symlinked chain history path {}",
                    path.display()
                )));
            }
            Ok(Self {
                path: path.to_path_buf(),
                tainted: Default::default(),
            })
        }
    }

    #[cfg(unix)]
    fn open_existing_in(
        parent_fd: &rustix::fd::OwnedFd,
        display_path: &Path,
        name: &str,
    ) -> Result<Self, StoreError> {
        use rustix::fs::{Mode, OFlags, openat};
        let fd = openat(
            parent_fd,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| {
            StoreError::Custom(format!(
                "refusing to open non-directory or symlinked chain history path {}: {e}",
                display_path.display()
            ))
        })?;
        Ok(Self {
            path: display_path.to_path_buf(),
            dir_fd: Arc::new(fd),
            tainted: Default::default(),
        })
    }

    #[cfg(unix)]
    fn from_owned_fd(path: PathBuf, fd: rustix::fd::OwnedFd) -> Self {
        Self {
            path,
            dir_fd: Arc::new(fd),
            tainted: Default::default(),
        }
    }

    #[cfg(unix)]
    fn with_path(&self, path: PathBuf) -> Self {
        Self {
            path,
            dir_fd: Arc::clone(&self.dir_fd),
            tainted: Arc::clone(&self.tainted),
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn entry_display(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    fn entry_exists(&self, name: &str) -> Result<bool, StoreError> {
        #[cfg(unix)]
        {
            use rustix::fs::{AtFlags, statat};
            match statat(&*self.dir_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => Ok(true),
                Err(rustix::io::Errno::NOENT) => Ok(false),
                Err(e) => Err(StoreError::Custom(format!(
                    "failed to statat {}: {e}",
                    self.entry_display(name).display()
                ))),
            }
        }
        #[cfg(not(unix))]
        {
            let p = self.entry_display(name);
            p.try_exists()
                .map_err(|e| StoreError::Custom(format!("failed to stat {}: {e}", p.display())))
        }
    }

    pub(super) fn create_new_rw(&self, name: &str) -> Result<File, StoreError> {
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags, openat};
            let fd = openat(
                &*self.dir_fd,
                name,
                OFlags::CREATE | OFlags::EXCL | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH,
            )
            .map_err(|e| {
                StoreError::Custom(format!(
                    "failed creating {}: {e}",
                    self.entry_display(name).display()
                ))
            })?;
            Ok(fd.into())
        }
        #[cfg(not(unix))]
        {
            let p = self.entry_display(name);
            OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .open(&p)
                .map_err(|e| StoreError::Custom(format!("failed creating {}: {e}", p.display())))
        }
    }

    fn open_existing_mutable_rw(
        &self,
        name: &str,
        expected_id: Option<(u64, u64)>,
    ) -> Result<File, StoreError> {
        let disp = self.entry_display(name);
        #[cfg(unix)]
        {
            use rustix::fs::{FileType, Mode, OFlags, fstat, openat};
            let fd = openat(
                &*self.dir_fd,
                name,
                OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| {
                StoreError::Custom(format!(
                    "failed opening existing {} (O_NOFOLLOW): {e}",
                    disp.display()
                ))
            })?;
            let st = fstat(&fd)
                .map_err(|e| StoreError::Custom(format!("failed fstat {}: {e}", disp.display())))?;
            if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
                return Err(StoreError::Custom(format!(
                    "refusing non-regular mutable file {}",
                    disp.display()
                )));
            }
            #[allow(clippy::unnecessary_cast)]
            let nlink = st.st_nlink as u64;
            if nlink != 1 {
                return Err(StoreError::Custom(format!(
                    "refusing hard-linked mutable file {} (nlink={nlink})",
                    disp.display()
                )));
            }
            if let Some(exp) = expected_id
                && crate::store::unix_file_id_from_stat(&st) != exp
            {
                return Err(StoreError::Custom(format!(
                    "refusing substituted mutable file {} (inode changed since inventory)",
                    disp.display()
                )));
            }
            Ok(fd.into())
        }
        #[cfg(not(unix))]
        {
            let _ = expected_id;
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&disp)
                .map_err(|e| {
                    StoreError::Custom(format!("failed opening existing {}: {e}", disp.display()))
                })?;
            let meta = f
                .metadata()
                .map_err(|e| StoreError::Custom(format!("failed fstat {}: {e}", disp.display())))?;
            if !meta.file_type().is_file() {
                return Err(StoreError::Custom(format!(
                    "refusing non-regular mutable file {}",
                    disp.display()
                )));
            }
            Ok(f)
        }
    }

    pub(super) fn open_ro_nofollow_regular(
        &self,
        name: &str,
        require_exclusive_nlink: bool,
        expected_id: Option<(u64, u64)>,
    ) -> Result<File, StoreError> {
        let disp = self.entry_display(name);
        #[cfg(unix)]
        {
            use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, openat, statat};
            if let Ok(pre_st) = statat(&*self.dir_fd, name, AtFlags::SYMLINK_NOFOLLOW)
                && crate::store::is_active_process_lock_inode(crate::store::unix_file_id_from_stat(
                    &pre_st,
                ))
            {
                return Err(StoreError::LockError);
            }
            let fd = openat(
                &*self.dir_fd,
                name,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .map_err(|e| {
                StoreError::Custom(format!(
                    "failed opening {} (O_NOFOLLOW): {e}",
                    disp.display()
                ))
            })?;
            let st = fstat(&fd)
                .map_err(|e| StoreError::Custom(format!("failed fstat {}: {e}", disp.display())))?;
            let opened_id = crate::store::unix_file_id_from_stat(&st);
            let file: File = fd.into();
            // Park BEFORE rejecting `RegularFile`/`nlink`/`expected_id` so closing a descriptor
            // that aliases another same-process DB's `LOCK` inode can NEVER release its POSIX
            // `fcntl` lock!
            let file = crate::store::park_fd_if_active_process_lock_inode(opened_id, file)?;
            if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
                return Err(StoreError::Custom(format!(
                    "refusing non-regular file {}",
                    disp.display()
                )));
            }
            if require_exclusive_nlink {
                #[allow(clippy::unnecessary_cast)]
                let nlink = st.st_nlink as u64;
                if nlink != 1 {
                    return Err(StoreError::Custom(format!(
                        "refusing hard-linked mutable file {} (nlink={nlink})",
                        disp.display()
                    )));
                }
            }
            if let Some(exp) = expected_id
                && opened_id != exp
            {
                return Err(StoreError::Custom(format!(
                    "refusing substituted file {} (inode changed since inventory)",
                    disp.display()
                )));
            }
            Ok(file)
        }
        #[cfg(not(unix))]
        {
            let _ = (require_exclusive_nlink, expected_id);
            let meta = fs::symlink_metadata(&disp).map_err(|e| {
                StoreError::Custom(format!("failed to stat {}: {e}", disp.display()))
            })?;
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(StoreError::Custom(format!(
                    "refusing non-regular or symlinked file {}",
                    disp.display()
                )));
            }
            File::open(&disp)
                .map_err(|e| StoreError::Custom(format!("failed opening {}: {e}", disp.display())))
        }
    }

    #[allow(clippy::type_complexity)]
    fn read_bounded_file_with_identity(
        &self,
        name: &str,
        require_exclusive_nlink: bool,
        max_bytes: u64,
    ) -> Result<(Vec<u8>, Option<(u64, u64)>, u64), StoreError> {
        let mut f = self.open_ro_nofollow_regular(name, require_exclusive_nlink, None)?;
        let meta = f.metadata().map_err(|e| {
            StoreError::Custom(format!(
                "failed fstat {}: {e}",
                self.entry_display(name).display()
            ))
        })?;
        #[cfg(unix)]
        let file_id = {
            use std::os::unix::fs::MetadataExt;
            Some((meta.dev(), meta.ino()))
        };
        #[cfg(not(unix))]
        let file_id = None;
        let bytes = read_bounded_from_file(&mut f, &self.entry_display(name), max_bytes)?;
        let len = bytes.len() as u64;
        Ok((bytes, file_id, len))
    }

    fn rename_entry(&self, from: &str, to: &str) -> Result<(), StoreError> {
        #[cfg(unix)]
        {
            rustix::fs::renameat(&*self.dir_fd, from, &*self.dir_fd, to).map_err(|e| {
                StoreError::Custom(format!(
                    "failed renaming {} -> {}: {e}",
                    self.entry_display(from).display(),
                    self.entry_display(to).display()
                ))
            })
        }
        #[cfg(not(unix))]
        {
            fs::rename(self.entry_display(from), self.entry_display(to)).map_err(|e| {
                StoreError::Custom(format!(
                    "failed renaming {} -> {}: {e}",
                    self.entry_display(from).display(),
                    self.entry_display(to).display()
                ))
            })
        }
    }

    pub(super) fn remove_file_if_present(&self, name: &str) -> Result<(), StoreError> {
        #[cfg(unix)]
        {
            use rustix::fs::{AtFlags, unlinkat};
            match unlinkat(&*self.dir_fd, name, AtFlags::empty()) {
                Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
                Err(e) => Err(StoreError::Custom(format!(
                    "failed removing {}: {e}",
                    self.entry_display(name).display()
                ))),
            }
        }
        #[cfg(not(unix))]
        {
            let p = self.entry_display(name);
            match fs::remove_file(&p) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(StoreError::Custom(format!(
                    "failed removing {}: {e}",
                    p.display()
                ))),
            }
        }
    }

    /// Strictly read-only, lock-free structural validation of an optional leftover staging/temp
    /// file (`manifest.bin.tmp` / `durable.bin.tmp` / superseded `wal-*.log`) matching
    /// `remove_owned_temp_file_if_present`: rejects symlinks, non-regular files, `nlink != 1`,
    /// and `EDBCODE1` primary CodeSlab data without acquiring any lock or modifying the
    /// filesystem, returning the entry's physical byte length (`0` if absent).
    fn validate_optional_temp_file_readonly(&self, name: &str) -> Result<u64, StoreError> {
        if !self.entry_exists(name)? {
            return Ok(0);
        }
        let mut f = self.open_ro_nofollow_regular(name, true, None)?;
        let flen = f
            .metadata()
            .map_err(|e| {
                StoreError::Custom(format!(
                    "failed fstat temp file {}: {e}",
                    self.entry_display(name).display()
                ))
            })?
            .len();
        if flen >= 8 {
            let mut magic = [0u8; 8];
            f.read_exact(&mut magic).map_err(|e| {
                StoreError::Custom(format!(
                    "failed reading header of temp file {}: {e}",
                    self.entry_display(name).display()
                ))
            })?;
            if &magic == b"EDBCODE1" {
                return Err(StoreError::Custom(format!(
                    "refusing pure-Rust history with temp file {} containing primary EDBCODE1 slab data",
                    self.entry_display(name).display()
                )));
            }
        }
        Ok(flen)
    }

    /// Removes a leftover staging/temp file (`manifest.bin.tmp`, `durable.bin.tmp`, or an
    /// uncommitted prepared `wal-*.log`) only after proving it is a non-symlinked regular file
    /// with `nlink == 1`, is unlocked (`flock(LOCK_EX | LOCK_NB)`), and does NOT contain primary
    /// `EDBCODE1` CodeSlab data.
    fn remove_owned_temp_file_if_present(&self, name: &str) -> Result<bool, StoreError> {
        if !self.entry_exists(name)? {
            return Ok(false);
        }
        let mut f = self.open_ro_nofollow_regular(name, true, None)?;
        #[cfg(unix)]
        {
            use rustix::fs::{FlockOperation, flock};
            flock(&f, FlockOperation::NonBlockingLockExclusive).map_err(|e| {
                StoreError::Custom(format!(
                    "refusing to remove actively locked temp file {}: {e}",
                    self.entry_display(name).display()
                ))
            })?;
        }
        let flen = f
            .metadata()
            .map_err(|e| {
                StoreError::Custom(format!(
                    "failed fstat temp file {}: {e}",
                    self.entry_display(name).display()
                ))
            })?
            .len();
        if flen >= 8 {
            let mut magic = [0u8; 8];
            f.read_exact(&mut magic).map_err(|e| {
                StoreError::Custom(format!(
                    "failed reading header of temp file {}: {e}",
                    self.entry_display(name).display()
                ))
            })?;
            if &magic == b"EDBCODE1" {
                return Err(StoreError::Custom(format!(
                    "refusing to remove temp file {} containing primary EDBCODE1 slab data",
                    self.entry_display(name).display()
                )));
            }
        }
        self.remove_file_if_present(name)?;
        drop(f);
        Ok(true)
    }

    fn fsync_file_verified(
        &self,
        name: &str,
        expected_id: Option<(u64, u64)>,
        min_len: u64,
    ) -> Result<(), StoreError> {
        #[cfg(unix)]
        {
            let f = self.open_ro_nofollow_regular(name, false, expected_id)?;
            let meta = f.metadata().map_err(|e| {
                StoreError::Custom(format!(
                    "failed fstat {} for fsync: {e}",
                    self.entry_display(name).display()
                ))
            })?;
            if meta.len() < min_len {
                return Err(StoreError::Custom(format!(
                    "refusing to fsync truncated file {} ({} bytes < expected {min_len} bytes)",
                    self.entry_display(name).display(),
                    meta.len()
                )));
            }
            self.sync_file(&f).map_err(|e| {
                StoreError::Custom(format!(
                    "failed fsyncing {}: {e}",
                    self.entry_display(name).display()
                ))
            })
        }
        #[cfg(not(unix))]
        {
            let _ = expected_id;
            // On Windows, `File::sync_all` calls `FlushFileBuffers`, which requires
            // `GENERIC_WRITE`; open the verified regular file read-write so recovery segment
            // flushing succeeds on Windows as well.
            let disp = self.entry_display(name);
            let meta = fs::symlink_metadata(&disp).map_err(|e| {
                StoreError::Custom(format!("failed to stat {}: {e}", disp.display()))
            })?;
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(StoreError::Custom(format!(
                    "refusing non-regular or symlinked file {}",
                    disp.display()
                )));
            }
            if meta.len() < min_len {
                return Err(StoreError::Custom(format!(
                    "refusing to fsync truncated file {} ({} bytes < expected {min_len} bytes)",
                    disp.display(),
                    meta.len()
                )));
            }
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&disp)
                .map_err(|e| {
                    StoreError::Custom(format!("failed opening {} for fsync: {e}", disp.display()))
                })?;
            self.sync_file(&f)
                .map_err(|e| StoreError::Custom(format!("failed fsyncing {}: {e}", disp.display())))
        }
    }

    /// Verifies that this pinned `chain_history/` directory is STILL attached at `CHAIN_HISTORY_SUBDIR`
    /// inside the locked parent datadir descriptor (on Unix) so renaming or detaching the entire
    /// `chain_history/` directory while open can NEVER let durability markers advance silently!
    fn verify_dir_attached_in(
        &self,
        #[cfg(unix)] parent_datadir_fd: &rustix::fd::OwnedFd,
    ) -> Result<(), StoreError> {
        #[cfg(unix)]
        {
            use rustix::fs::{AtFlags, FileType, fstat, statat};
            let own_st = fstat(&*self.dir_fd).map_err(|e| {
                StoreError::Custom(format!(
                    "failed fstat pinned history dir {}: {e}",
                    self.path.display()
                ))
            })?;
            let live_st = statat(
                parent_datadir_fd,
                CHAIN_HISTORY_SUBDIR,
                AtFlags::SYMLINK_NOFOLLOW,
            )
            .map_err(|e| {
                StoreError::Custom(format!(
                    "history directory {} missing or detached from locked datadir: {e}",
                    self.path.display()
                ))
            })?;
            if FileType::from_raw_mode(live_st.st_mode) != FileType::Directory
                || crate::store::unix_file_id_from_stat(&live_st)
                    != crate::store::unix_file_id_from_stat(&own_st)
            {
                return Err(StoreError::Custom(format!(
                    "history directory {} was renamed or replaced inside locked datadir",
                    self.path.display()
                )));
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let meta = fs::symlink_metadata(&self.path).map_err(|e| {
                StoreError::Custom(format!(
                    "history directory {} missing before durability barrier: {e}",
                    self.path.display()
                ))
            })?;
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(StoreError::Custom(format!(
                    "history directory {} is no longer a directory",
                    self.path.display()
                )));
            }
            Ok(())
        }
    }

    /// Returns this pinned directory's `(dev, ino)` identity on Unix.
    #[cfg(unix)]
    fn dir_identity(&self) -> Result<(u64, u64), StoreError> {
        let st = rustix::fs::fstat(&*self.dir_fd).map_err(|e| {
            StoreError::Custom(format!(
                "failed fstat history dir {}: {e}",
                self.path.display()
            ))
        })?;
        Ok(crate::store::unix_file_id_from_stat(&st))
    }

    /// Verifies that `name` inside this pinned `history_dir` is still the exact live regular file
    /// (optional `nlink == 1`, matching `(dev, ino)` identity on Unix, and physical byte length
    /// either `>= expected_len` or `== expected_len` when `exact_len == true`) before appending or
    /// advancing durability markers (`durable.bin` or `manifest.bin`).
    fn verify_live_file_state(
        &self,
        name: &str,
        expected_id: Option<(u64, u64)>,
        expected_len: u64,
        exact_len: bool,
        require_exclusive_nlink: bool,
    ) -> Result<(), StoreError> {
        let disp = self.entry_display(name);
        #[cfg(unix)]
        {
            use rustix::fs::{AtFlags, FileType, statat};
            let st = statat(&*self.dir_fd, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|e| {
                StoreError::Custom(format!(
                    "history file {} missing or detached before durability check: {e}",
                    disp.display()
                ))
            })?;
            if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
                return Err(StoreError::Custom(format!(
                    "history file {} is no longer a regular file",
                    disp.display()
                )));
            }
            if require_exclusive_nlink {
                #[allow(clippy::unnecessary_cast)]
                let nlink = st.st_nlink as u64;
                if nlink != 1 {
                    return Err(StoreError::Custom(format!(
                        "history file {} has unexpected link count nlink={nlink} != 1",
                        disp.display()
                    )));
                }
            }
            if let Some(exp) = expected_id
                && crate::store::unix_file_id_from_stat(&st) != exp
            {
                return Err(StoreError::Custom(format!(
                    "history file {} was replaced or detached (inode mismatch)",
                    disp.display()
                )));
            }
            let disk_len = u64::try_from(st.st_size).unwrap_or(0);
            if exact_len {
                if disk_len != expected_len {
                    return Err(StoreError::Custom(format!(
                        "history file {} length changed unexpectedly ({disk_len} bytes != expected {expected_len} bytes)",
                        disp.display()
                    )));
                }
            } else if disk_len < expected_len {
                return Err(StoreError::Custom(format!(
                    "history file {} was truncated in place ({disk_len} bytes < expected {expected_len} bytes)",
                    disp.display()
                )));
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = (expected_id, require_exclusive_nlink);
            let meta = fs::symlink_metadata(&disp).map_err(|e| {
                StoreError::Custom(format!(
                    "history file {} missing before durability check: {e}",
                    disp.display()
                ))
            })?;
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(StoreError::Custom(format!(
                    "history file {} is no longer a regular file",
                    disp.display()
                )));
            }
            if exact_len {
                if meta.len() != expected_len {
                    return Err(StoreError::Custom(format!(
                        "history file {} length changed unexpectedly ({} bytes != expected {expected_len} bytes)",
                        disp.display(),
                        meta.len()
                    )));
                }
            } else if meta.len() < expected_len {
                return Err(StoreError::Custom(format!(
                    "history file {} was truncated in place ({} bytes < expected {expected_len} bytes)",
                    disp.display(),
                    meta.len()
                )));
            }
            Ok(())
        }
    }

    fn verify_live_file_identity(
        &self,
        name: &str,
        expected_id: Option<(u64, u64)>,
        min_len: u64,
        require_exclusive_nlink: bool,
    ) -> Result<(), StoreError> {
        self.verify_live_file_state(name, expected_id, min_len, false, require_exclusive_nlink)
    }

    fn verify_live_file_exact_len(
        &self,
        name: &str,
        expected_id: Option<(u64, u64)>,
        expected_len: u64,
        require_exclusive_nlink: bool,
    ) -> Result<(), StoreError> {
        self.verify_live_file_state(
            name,
            expected_id,
            expected_len,
            true,
            require_exclusive_nlink,
        )
    }

    /// Atomically renames an ALREADY-WRITTEN and FSYNCED temporary metadata file (`tmp_name`)
    /// onto `final_name` while keeping `tmp_file` open across the rename boundary so the inode
    /// cannot be recycled, verifying directory attachment, lock attachment, exact temp file
    /// identity/length/nlink immediately before `renameat`, and final file identity/length +
    /// directory fsync immediately after!
    #[allow(clippy::too_many_arguments)]
    fn publish_verified_temp_file(
        &self,
        tmp_name: &str,
        final_name: &str,
        tmp_file: File,
        tmp_id: Option<(u64, u64)>,
        expected_len: u64,
        #[cfg(unix)] parent_datadir_fd: Option<&rustix::fd::OwnedFd>,
        lock_guard: Option<&HistoryLockGuard>,
    ) -> Result<(Option<(u64, u64)>, u64), StoreError> {
        let tmp_disp = self.entry_display(tmp_name);
        let check_attachments = || -> Result<(), StoreError> {
            #[cfg(unix)]
            if let Some(pfd) = parent_datadir_fd {
                self.verify_dir_attached_in(pfd)?;
            }
            if let Some(lg) = lock_guard {
                lg.verify_lock_attached()?;
            }
            Ok(())
        };
        let pre_res = (|| -> Result<(), StoreError> {
            check_attachments()?;
            let fmeta = tmp_file.metadata().map_err(|e| {
                StoreError::Custom(format!(
                    "failed fstat temp file {} before publish: {e}",
                    tmp_disp.display()
                ))
            })?;
            if fmeta.len() != expected_len {
                return Err(StoreError::Custom(format!(
                    "temp metadata file {} changed length before publish ({} != {expected_len})",
                    tmp_disp.display(),
                    fmeta.len()
                )));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if fmeta.nlink() != 1 {
                    return Err(StoreError::Custom(format!(
                        "temp metadata file {} has nlink={} != 1 before publish",
                        tmp_disp.display(),
                        fmeta.nlink()
                    )));
                }
                if let Some(exp) = tmp_id
                    && (fmeta.dev(), fmeta.ino()) != exp
                {
                    return Err(StoreError::Custom(format!(
                        "temp metadata file {} inode mismatch before publish",
                        tmp_disp.display()
                    )));
                }
            }
            self.verify_live_file_exact_len(tmp_name, tmp_id, expected_len, true)
        })();
        if let Err(err) = pre_res {
            drop(tmp_file);
            return Err(err);
        }

        if let Err(err) = self.rename_entry(tmp_name, final_name) {
            drop(tmp_file);
            return Err(err);
        }

        let post_res = (|| -> Result<(), StoreError> {
            self.verify_live_file_exact_len(final_name, tmp_id, expected_len, true)?;
            self.fsync_dir()?;
            check_attachments()
        })();
        drop(tmp_file);
        post_res?;
        Ok((tmp_id, expected_len))
    }

    fn fsync_dir(&self) -> Result<(), StoreError> {
        self.sync_dir_entries().inspect_err(|err| self.taint(err))
    }

    fn sync_dir_entries(&self) -> Result<(), StoreError> {
        #[cfg(test)]
        {
            let mut failing = FAIL_DIR_SYNC_IN.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(index) = failing.iter().position(|dir| *dir == self.path) {
                failing.remove(index);
                return Err(StoreError::Custom("injected directory sync failure".into()));
            }
        }
        #[cfg(unix)]
        {
            rustix::fs::fsync(&*self.dir_fd).map_err(|e| {
                StoreError::Custom(format!("failed fsyncing dir {}: {e}", self.path.display()))
            })
        }
        #[cfg(not(unix))]
        {
            Err(StoreError::Custom(format!(
                "durable directory fsync on {} requires a Unix platform",
                self.path.display()
            )))
        }
    }

    fn has_durable_state(&self) -> Result<bool, StoreError> {
        #[cfg(unix)]
        {
            use rustix::fs::{Dir, Mode, OFlags, openat};
            let scan_fd = openat(
                &*self.dir_fd,
                ".",
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| {
                StoreError::Custom(format!(
                    "failed reading directory {}: {e}",
                    self.path.display()
                ))
            })?;
            let mut iter = Dir::read_from(&scan_fd).map_err(|e| {
                StoreError::Custom(format!(
                    "failed reading directory {}: {e}",
                    self.path.display()
                ))
            })?;
            while let Some(entry_res) = iter.read() {
                let entry =
                    entry_res.map_err(|e| StoreError::Custom(format!("dir entry error: {e}")))?;
                let bytes = entry.file_name().to_bytes();
                if bytes == b"."
                    || bytes == b".."
                    || bytes == b"manifest.bin.tmp"
                    || bytes == b"durable.bin.tmp"
                {
                    continue;
                }
                return Ok(true);
            }
            Ok(false)
        }
        #[cfg(not(unix))]
        {
            for entry in fs::read_dir(&self.path).map_err(|e| {
                StoreError::Custom(format!(
                    "failed reading directory {}: {e}",
                    self.path.display()
                ))
            })? {
                let entry =
                    entry.map_err(|e| StoreError::Custom(format!("dir entry error: {e}")))?;
                let name = entry.file_name();
                if name != "manifest.bin.tmp" && name != "durable.bin.tmp" {
                    return Ok(true);
                }
            }
            Ok(false)
        }
    }

    fn list_utf8_entry_names(&self) -> Result<Vec<String>, StoreError> {
        let mut names = Vec::new();
        #[cfg(unix)]
        {
            use rustix::fs::{Dir, Mode, OFlags, openat};
            let scan_fd = openat(
                &*self.dir_fd,
                ".",
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| {
                StoreError::Custom(format!(
                    "failed reading directory {}: {e}",
                    self.path.display()
                ))
            })?;
            let mut iter = Dir::read_from(&scan_fd).map_err(|e| {
                StoreError::Custom(format!(
                    "failed reading directory {}: {e}",
                    self.path.display()
                ))
            })?;
            while let Some(entry_res) = iter.read() {
                let entry =
                    entry_res.map_err(|e| StoreError::Custom(format!("dir entry error: {e}")))?;
                let bytes = entry.file_name().to_bytes();
                if bytes == b"." || bytes == b".." {
                    continue;
                }
                if let Ok(s) = std::str::from_utf8(bytes) {
                    names.push(s.to_string());
                }
            }
        }
        #[cfg(not(unix))]
        {
            for entry in fs::read_dir(&self.path).map_err(|e| {
                StoreError::Custom(format!(
                    "failed reading directory {}: {e}",
                    self.path.display()
                ))
            })? {
                let entry =
                    entry.map_err(|e| StoreError::Custom(format!("dir entry error: {e}")))?;
                let name = entry.file_name();
                if let Some(s) = name.to_str() {
                    names.push(s.to_string());
                }
            }
        }
        Ok(names)
    }

    fn list_segment_files(&self) -> Result<Vec<(u32, String)>, StoreError> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for s in self.list_utf8_entry_names()? {
            if s.starts_with("seg-") && s.ends_with(".dat") {
                let Some(id) = is_canonical_u32_name(&s, "seg-", ".dat") else {
                    return Err(StoreError::Custom(format!(
                        "non-canonical segment filename '{s}' in {}",
                        self.path.display()
                    )));
                };
                if !seen.insert(id) {
                    return Err(StoreError::Custom(format!(
                        "duplicate segment generation {id} in {}",
                        self.path.display()
                    )));
                }
                out.push((id, s));
            }
        }
        out.sort_unstable_by_key(|(id, _)| *id);
        Ok(out)
    }

    fn list_wal_files(&self) -> Result<Vec<(u64, String)>, StoreError> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for s in self.list_utf8_entry_names()? {
            if s.starts_with("wal-") && s.ends_with(".log") {
                let Some(id) = is_canonical_u64_name(&s, "wal-", ".log") else {
                    return Err(StoreError::Custom(format!(
                        "non-canonical WAL filename '{s}' in {}",
                        self.path.display()
                    )));
                };
                if !seen.insert(id) {
                    return Err(StoreError::Custom(format!(
                        "duplicate WAL generation {id} in {}",
                        self.path.display()
                    )));
                }
                out.push((id, s));
            }
        }
        out.sort_unstable_by_key(|(id, _)| *id);
        Ok(out)
    }

    fn list_sst_files(&self) -> Result<Vec<(u64, String)>, StoreError> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for s in self.list_utf8_entry_names()? {
            if s.starts_with("idx-") && s.ends_with(".sst") {
                let Some(id) = is_canonical_u64_name(&s, "idx-", ".sst") else {
                    return Err(StoreError::Custom(format!(
                        "non-canonical SST index filename '{s}' in {}",
                        self.path.display()
                    )));
                };
                if !seen.insert(id) {
                    return Err(StoreError::Custom(format!(
                        "duplicate SST index generation {id} in {}",
                        self.path.display()
                    )));
                }
                out.push((id, s));
            }
        }
        out.sort_unstable_by_key(|(id, _)| *id);
        Ok(out)
    }

    /// Collects verified identities for every file required to reopen a staged `chain_history/`
    /// checkpoint (`format.id`, `manifest.bin`, `durable.bin`, active WAL, every required
    /// segment, and every required immutable `idx-*.sst`), checking EVERY file against the exact
    /// `(dev, ino)` and byte length observed during `verify_staged_checkpoint_integrity`
    /// (`verified_info`) so NO file can be substituted between content validation and publication
    /// tracking! Holds open descriptors (`Some(File)`) ONLY for the 5 fixed/mutable files
    /// (`format.id`, `manifest.bin`, `durable.bin`, active WAL, active segment) and records
    /// `(dev, ino, len)` with `_file: None` for immutable sealed segments and SSTs so
    /// checkpointing uses O(1) file descriptors regardless of total chain history size.
    #[cfg(unix)]
    fn collect_verified_checkpoint_files(
        &self,
        required_segs: &BTreeMap<u32, u64>,
        required_ssts: &BTreeMap<u64, Arc<SstMeta>>,
        active_seg_id: u32,
        active_wal_id: u64,
        verified_info: &RecoveryInfo,
    ) -> Result<Vec<crate::store::VerifiedPublishedFile>, StoreError> {
        use std::os::unix::fs::MetadataExt;
        let mut files = Vec::with_capacity(4 + required_segs.len() + required_ssts.len());
        let mut record_file = |name: String,
                               require_exclusive_nlink: bool,
                               keep_fd_open: bool,
                               expected_id: Option<(u64, u64)>,
                               expected_exact_len: Option<u64>|
         -> Result<(), StoreError> {
            let f = self.open_ro_nofollow_regular(&name, require_exclusive_nlink, expected_id)?;
            let meta = f.metadata().map_err(|e| {
                StoreError::Custom(format!(
                    "failed fstat verified checkpoint file {}: {e}",
                    self.entry_display(&name).display()
                ))
            })?;
            if let Some(exp_len) = expected_exact_len
                && meta.len() != exp_len
            {
                return Err(StoreError::Custom(format!(
                    "verified checkpoint file {} length changed after validation ({} != {exp_len})",
                    self.entry_display(&name).display(),
                    meta.len()
                )));
            }
            files.push(crate::store::VerifiedPublishedFile {
                name,
                _file: keep_fd_open.then_some(f),
                id: (meta.dev(), meta.ino()),
                len: meta.len(),
                require_exclusive_nlink,
            });
            Ok(())
        };
        record_file(
            FORMAT_ID_FILENAME.to_string(),
            true,
            true,
            verified_info.format_id_identity.0,
            Some(verified_info.format_id_identity.1),
        )?;
        record_file(
            "manifest.bin".to_string(),
            true,
            true,
            verified_info.manifest_identity.0,
            Some(verified_info.manifest_identity.1),
        )?;
        record_file(
            DURABLE_MARK_FILENAME.to_string(),
            true,
            true,
            verified_info.durable_identity.0,
            Some(verified_info.durable_identity.1),
        )?;
        record_file(
            wal_filename(active_wal_id),
            true,
            true,
            verified_info.active_wal_identity,
            Some(0),
        )?;
        for &seg_id in required_segs.keys() {
            let is_active = seg_id == active_seg_id;
            let expected_seg_id = verified_info
                .seg_identities
                .get(&seg_id)
                .and_then(|(id, _)| *id);
            let expected_exact_len = verified_info
                .seg_physical_lengths
                .get(&seg_id)
                .copied()
                .ok_or_else(|| {
                    StoreError::Custom(format!(
                        "missing inventoried physical length for checkpoint segment seg-{seg_id:06}.dat"
                    ))
                })?;
            record_file(
                segment_filename(seg_id),
                is_active,
                is_active,
                expected_seg_id,
                Some(expected_exact_len),
            )?;
        }
        for (&sst_id, sst_meta) in required_ssts {
            let expected_sst_id = verified_info
                .sst_identities
                .get(&sst_id)
                .and_then(|(id, _)| *id);
            let expected_exact_len = verified_info
                .sst_physical_lengths
                .get(&sst_id)
                .copied()
                .ok_or_else(|| {
                    StoreError::Custom(format!(
                        "missing inventoried physical length for checkpoint SST {}",
                        sst_filename(sst_id)
                    ))
                })?;
            if expected_exact_len != sst_meta.file_len {
                return Err(StoreError::Custom(format!(
                    "checkpoint SST {} length mismatch ({expected_exact_len} != {})",
                    sst_filename(sst_id),
                    sst_meta.file_len
                )));
            }
            record_file(
                sst_filename(sst_id),
                false,
                false,
                expected_sst_id,
                Some(expected_exact_len),
            )?;
        }
        Ok(files)
    }

    fn file_fingerprint(&self, name: &str) -> Result<Option<(u64, u64)>, StoreError> {
        #[cfg(unix)]
        {
            use rustix::fs::{AtFlags, FileType, statat};
            match statat(&*self.dir_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) => {
                    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
                        return Err(StoreError::Custom(format!(
                            "non-regular or symlinked {}",
                            self.entry_display(name).display()
                        )));
                    }
                    #[allow(clippy::unnecessary_cast)]
                    Ok(Some((st.st_ino as u64, st.st_size as u64)))
                }
                Err(rustix::io::Errno::NOENT) => Ok(None),
                Err(e) => Err(StoreError::Custom(format!(
                    "failed stating {}: {e}",
                    self.entry_display(name).display()
                ))),
            }
        }
        #[cfg(not(unix))]
        {
            let p = self.entry_display(name);
            match fs::symlink_metadata(&p) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                        return Err(StoreError::Custom(format!(
                            "non-regular or symlinked {}",
                            p.display()
                        )));
                    }
                    let mtime_nanos = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos() as u64)
                        .unwrap_or(0);
                    Ok(Some((mtime_nanos, meta.len())))
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(StoreError::Custom(format!(
                    "failed stating {}: {e}",
                    p.display()
                ))),
            }
        }
    }

    fn manifest_fingerprint(&self) -> Result<Option<(u64, u64)>, StoreError> {
        self.file_fingerprint("manifest.bin")
    }

    #[allow(clippy::type_complexity)]
    fn generation_fingerprint(
        &self,
    ) -> Result<(Option<(u64, u64)>, Option<(u64, u64)>), StoreError> {
        Ok((
            self.file_fingerprint("manifest.bin")?,
            self.file_fingerprint(DURABLE_MARK_FILENAME)?,
        ))
    }

    /// Hard-links `src_name` from `self` into `dst_dir`/`dst_name` via descriptor-relative
    /// `linkat` on Unix, verifying that the linked destination inode matches `expected_src_id`.
    /// Returns `Ok(true)` if hard-linked, or `Ok(false)` if the filesystem rejects hard links
    /// (`EXDEV`/`EPERM`/`EOPNOTSUPP`) and the caller should copy from the already-opened descriptor.
    fn try_hard_link_to(
        &self,
        src_name: &str,
        dst_dir: &HistoryDirHandle,
        dst_name: &str,
        expected_src_id: Option<(u64, u64)>,
    ) -> Result<bool, StoreError> {
        #[cfg(unix)]
        {
            use rustix::fs::{AtFlags, linkat, statat};
            match linkat(
                &*self.dir_fd,
                src_name,
                &*dst_dir.dir_fd,
                dst_name,
                AtFlags::empty(),
            ) {
                Ok(()) => {
                    let dst_st = statat(&*dst_dir.dir_fd, dst_name, AtFlags::SYMLINK_NOFOLLOW)
                        .map_err(|e| {
                            StoreError::Custom(format!(
                                "failed stating hard-linked checkpoint segment {}: {e}",
                                dst_dir.entry_display(dst_name).display()
                            ))
                        })?;
                    if let Some(exp) = expected_src_id
                        && crate::store::unix_file_id_from_stat(&dst_st) != exp
                    {
                        return Err(StoreError::Custom(format!(
                            "sealed segment {} changed inode during checkpoint hard-link",
                            self.entry_display(src_name).display()
                        )));
                    }
                    Ok(true)
                }
                Err(e)
                    if e == rustix::io::Errno::XDEV
                        || e == rustix::io::Errno::PERM
                        || e == rustix::io::Errno::ACCESS
                        || e == rustix::io::Errno::OPNOTSUPP =>
                {
                    Ok(false)
                }
                Err(e) => Err(StoreError::Custom(format!(
                    "failed hard-linking sealed segment {} -> {}: {e}",
                    self.entry_display(src_name).display(),
                    dst_dir.entry_display(dst_name).display()
                ))),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = expected_src_id;
            let src = self.entry_display(src_name);
            let dst = dst_dir.entry_display(dst_name);
            match fs::hard_link(&src, &dst) {
                Ok(()) => Ok(true),
                Err(e) if is_hardlink_fallback_err(&e) => Ok(false),
                Err(e) => Err(StoreError::Custom(format!(
                    "failed hard-linking sealed segment {} -> {}: {e}",
                    src.display(),
                    dst.display()
                ))),
            }
        }
    }
}

impl ReadSegment {
    fn open_in(history_dir: &HistoryDirHandle, seg_id: u32) -> Result<Self, StoreError> {
        let name = segment_filename(seg_id);
        let file = history_dir.open_ro_nofollow_regular(&name, false, None)?;
        Ok(Self {
            #[cfg(unix)]
            file,
            #[cfg(not(unix))]
            file: Mutex::new(file),
        })
    }

    fn file_len(&self) -> Result<u64, StoreError> {
        #[cfg(unix)]
        {
            self.file
                .metadata()
                .map(|m| m.len())
                .map_err(|e| StoreError::Custom(format!("failed stating segment: {e}")))
        }
        #[cfg(not(unix))]
        {
            let f = self
                .file
                .lock()
                .map_err(|_| StoreError::Custom("segment read mutex poisoned".to_string()))?;
            f.metadata()
                .map(|m| m.len())
                .map_err(|e| StoreError::Custom(format!("failed stating segment: {e}")))
        }
    }

    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.read_exact_at(buf, offset)
        }
        #[cfg(not(unix))]
        {
            let mut f = self
                .file
                .lock()
                .map_err(|_| io::Error::other("segment read mutex poisoned"))?;
            f.seek(SeekFrom::Start(offset))?;
            f.read_exact(buf)
        }
    }
}

/// Strictly byte-bounded LRU cache for recently read cold segment values (`ValueLoc` is immutable
/// because segments are strictly append-only, so cached entries never go stale).
struct BoundedValueCache {
    max_bytes: usize,
    used_bytes: usize,
    lru: LruCache<ValueLoc, Arc<[u8]>>,
}

impl BoundedValueCache {
    fn new(max_bytes: usize) -> Self {
        let cap = NonZeroUsize::new(MAX_VALUE_CACHE_ENTRIES).unwrap_or(NonZeroUsize::MIN);
        Self {
            max_bytes,
            used_bytes: 0,
            lru: LruCache::new(cap),
        }
    }

    fn get(&mut self, loc: &ValueLoc) -> Option<Arc<[u8]>> {
        self.lru.get(loc).cloned()
    }

    fn insert(&mut self, loc: ValueLoc, val: Arc<[u8]>) {
        let sz = val.len();
        if sz == 0 || sz > self.max_bytes / 4 {
            return;
        }
        if let Some(prev) = self.lru.pop(&loc) {
            self.used_bytes = self.used_bytes.saturating_sub(prev.len());
        }
        while self.used_bytes.saturating_add(sz) > self.max_bytes {
            let Some((_, evicted)) = self.lru.pop_lru() else {
                break;
            };
            self.used_bytes = self.used_bytes.saturating_sub(evicted.len());
        }
        if self.used_bytes.saturating_add(sz) <= self.max_bytes {
            if let Some((_, evicted)) = self.lru.push(loc, val) {
                self.used_bytes = self.used_bytes.saturating_sub(evicted.len());
            }
            self.used_bytes = self.used_bytes.saturating_add(sz);
        }
    }
}

/// Shared concurrent reader pool for cold segments with a bounded file-descriptor LRU and a
/// strictly byte-bounded value LRU cache.
struct SegmentReaderPool {
    history_dir: HistoryDirHandle,
    readers: Mutex<LruCache<u32, Arc<ReadSegment>>>,
    cache: Mutex<BoundedValueCache>,
    /// Longest value this pool reads. Lower for files that are not trusted.
    max_value_bytes: u32,
}

impl SegmentReaderPool {
    fn new(history_dir: HistoryDirHandle, cache_bytes: usize) -> Self {
        let fd_cap = NonZeroUsize::new(MAX_OPEN_SEGMENT_FDS).unwrap_or(NonZeroUsize::MIN);
        Self {
            history_dir,
            readers: Mutex::new(LruCache::new(fd_cap)),
            cache: Mutex::new(BoundedValueCache::new(cache_bytes)),
            max_value_bytes: MAX_RECORD_VALUE_BYTES,
        }
    }

    fn evict_segment(&self, seg_id: u32) {
        if let Ok(mut guard) = self.readers.lock() {
            guard.pop(&seg_id);
        }
    }

    fn get_reader(&self, seg_id: u32) -> Result<Arc<ReadSegment>, StoreError> {
        {
            let mut guard = self
                .readers
                .lock()
                .map_err(|_| StoreError::Custom("segment reader lock poisoned".to_string()))?;
            if let Some(r) = guard.get(&seg_id) {
                return Ok(Arc::clone(r));
            }
        }
        let opened = Arc::new(ReadSegment::open_in(&self.history_dir, seg_id)?);
        let mut guard = self
            .readers
            .lock()
            .map_err(|_| StoreError::Custom("segment reader lock poisoned".to_string()))?;
        if let Some(existing) = guard.get(&seg_id) {
            return Ok(Arc::clone(existing));
        }
        guard.put(seg_id, Arc::clone(&opened));
        Ok(opened)
    }

    fn read_value(&self, loc: ValueLoc, use_cache: bool) -> Result<Arc<[u8]>, StoreError> {
        if loc.len > self.max_value_bytes {
            return Err(StoreError::Custom(format!(
                "segment record length {} exceeds limit {} in seg-{:06}.dat",
                loc.len, self.max_value_bytes, loc.seg_id
            )));
        }
        if use_cache {
            let mut cache = self
                .cache
                .lock()
                .map_err(|_| StoreError::Custom("value cache lock poisoned".to_string()))?;
            if let Some(hit) = cache.get(&loc) {
                return Ok(hit);
            }
        }

        let reader = self.get_reader(loc.seg_id)?;
        let expected_end = loc
            .record_end()
            .ok_or_else(|| StoreError::Custom("segment record extent overflow".to_string()))?;
        let file_len = reader.file_len()?;
        if expected_end > file_len {
            return Err(StoreError::Custom(format!(
                "truncated cold segment seg-{:06}.dat: record end {expected_end} exceeds file length {file_len}",
                loc.seg_id
            )));
        }

        // Validate the 12-byte header BEFORE allocating the payload buffer.
        let mut hdr = [0u8; SEGMENT_RECORD_HEADER_LEN];
        reader.read_exact_at(&mut hdr, loc.offset).map_err(|e| {
            StoreError::Custom(format!(
                "failed reading cold segment header seg-{:06}.dat at offset {}: {e}",
                loc.seg_id, loc.offset
            ))
        })?;
        if hdr[0..4] != SEGMENT_MAGIC {
            return Err(StoreError::Custom(format!(
                "corrupt segment record magic in seg-{:06}.dat at offset {}",
                loc.seg_id, loc.offset
            )));
        }
        let stored_len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
        if stored_len != loc.len {
            return Err(StoreError::Custom(format!(
                "segment record length mismatch in seg-{:06}.dat at offset {}: expected {}, found {}",
                loc.seg_id, loc.offset, loc.len, stored_len
            )));
        }
        let stored_crc = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
        if stored_crc != loc.crc32c {
            return Err(StoreError::Custom(format!(
                "segment record header CRC32C mismatch in seg-{:06}.dat at offset {}: indexed {:#010x}, on-disk {stored_crc:#010x}",
                loc.seg_id, loc.offset, loc.crc32c
            )));
        }

        let payload_len = usize::try_from(loc.len)
            .map_err(|_| StoreError::Custom("segment payload length exceeds usize".to_string()))?;
        let mut payload = vec![0u8; payload_len];
        let payload_offset = loc
            .offset
            .checked_add(SEGMENT_RECORD_HEADER_LEN as u64)
            .ok_or_else(|| StoreError::Custom("segment payload offset overflow".to_string()))?;
        reader
            .read_exact_at(&mut payload, payload_offset)
            .map_err(|e| {
                StoreError::Custom(format!(
                    "failed reading cold segment payload seg-{:06}.dat at offset {} len {}: {e}",
                    loc.seg_id, loc.offset, loc.len
                ))
            })?;
        let actual_crc = crc32c(&payload);
        if actual_crc != loc.crc32c {
            return Err(StoreError::Custom(format!(
                "segment record CRC32C mismatch in seg-{:06}.dat at offset {}: expected {:#010x}, got {actual_crc:#010x}",
                loc.seg_id, loc.offset, loc.crc32c
            )));
        }

        let val: Arc<[u8]> = Arc::from(payload);
        if use_cache {
            let mut cache = self
                .cache
                .lock()
                .map_err(|_| StoreError::Custom("value cache lock poisoned".to_string()))?;
            cache.insert(loc, Arc::clone(&val));
        }
        Ok(val)
    }
}

/// Exclusive writer state guarded by `writer` mutex.
struct WriterState {
    active_seg_id: u32,
    active_seg_file: File,
    active_seg_identity: Option<(u64, u64)>,
    /// Identities and expected minimum lengths of segments rotated out since the last completed
    /// durability barrier (`sync_wal` or `compact_manifest_locked`), verified before advancing
    /// `durable.bin` or `manifest.bin`.
    pending_seg_identities: FxHashMap<u32, (Option<(u64, u64)>, u64)>,
    /// Complete inventory of all live/sealed segment `(identity, min_len)` pairs known to this
    /// writer (populated from recovery + segment creation/rotation, pruned only when an
    /// unreferenced sealed segment is reclaimed). Verified for all referenced segments before
    /// publishing `manifest.bin` or returning from the clean-manifest fast path.
    known_seg_identities: FxHashMap<u32, (Option<(u64, u64)>, u64)>,
    /// Next monotonic ID for immutable `idx-NNNNNN.sst` index files (starts at 1).
    next_sst_id: u64,
    /// Complete inventory of all live/unreclaimed SST `(identity, exact_file_len)` pairs known
    /// to this writer. Verified for all referenced SSTs before publishing `manifest.bin` or
    /// returning from the clean-manifest fast path.
    known_sst_identities: FxHashMap<u64, (Option<(u64, u64)>, u64)>,
    /// Union of segment extents referenced by the currently published `manifest.bin` AND every
    /// WAL `PutSegment` frame replayed or appended since the last manifest compaction (even if
    /// later overwritten or deleted in memory before compaction). Recovery replays the full
    /// manifest + WAL chain, so EVERY segment in this map remains a mandatory recovery dependency
    /// until `manifest.bin` is atomically compacted and replaced.
    uncompacted_seg_extents: BTreeMap<u32, u64>,
    /// Verified `(identity, len)` of `format.id`, `manifest.bin`, and `durable.bin`.
    format_id_identity: (Option<(u64, u64)>, u64),
    last_manifest_identity: (Option<(u64, u64)>, u64),
    last_durable_identity: (Option<(u64, u64)>, u64),
    active_seg_len: u64,
    segment_rotate_bytes: u64,
    dirty_segments: HashSet<u32>,
    new_dir_entry_needs_sync: bool,
    active_wal_id: u64,
    active_wal_file: File,
    active_wal_identity: Option<(u64, u64)>,
    active_wal_len: u64,
    wal_dirty: bool,
    /// `true` iff `manifest.bin` on disk reflects 100% of current live state (no uncompacted WAL
    /// mutations exist). Must be `false` after any commit or WAL replay so `flush()` and
    /// `create_checkpoint()` never short-circuit past uncompacted WAL state.
    manifest_clean: bool,
    /// Set when files may have become dead, or old logs may be left. Only a search that went well clears
    /// it, and no removal of files that were found before.
    search_for_dead: bool,
    dead: DeadBatches,
    next_seq: u64,
    /// Latched on any ambiguous durability/rollback failure so subsequent writes, `sync_wal()`,
    /// `flush()`, or checkpoints fail closed instead of reporting false durability.
    poisoned: Option<String>,
}

impl WriterState {
    /// Whether there are files to remove, or may be.
    fn has_dead_files(&self) -> bool {
        self.search_for_dead || self.dead.is_pending()
    }

    fn check_not_poisoned(&self) -> Result<(), StoreError> {
        if let Some(ref reason) = self.poisoned {
            return Err(StoreError::Custom(format!(
                "EthrexDbChainHistory writer is poisoned after prior durability/I/O failure: {reason}"
            )));
        }
        Ok(())
    }

    fn poison(&mut self, reason: String) -> StoreError {
        if self.poisoned.is_none() {
            self.poisoned = Some(reason.clone());
        }
        StoreError::Custom(reason)
    }

    fn append_segment_value(
        &mut self,
        history_dir: &HistoryDirHandle,
        val: &[u8],
    ) -> Result<ValueLoc, StoreError> {
        self.check_not_poisoned()?;
        let val_len = u32::try_from(val.len()).map_err(|_| {
            StoreError::Custom(format!(
                "value exceeds u32::MAX limit ({} bytes)",
                val.len()
            ))
        })?;
        if val_len > MAX_RECORD_VALUE_BYTES {
            return Err(StoreError::Custom(format!(
                "value length {val_len} exceeds MAX_RECORD_VALUE_BYTES ({MAX_RECORD_VALUE_BYTES})"
            )));
        }
        let record_len = (SEGMENT_RECORD_HEADER_LEN as u64) + u64::from(val_len);

        if self.active_seg_len > 0
            && self.active_seg_len.saturating_add(record_len) > self.segment_rotate_bytes
        {
            let next_seg_id = self.active_seg_id.checked_add(1).ok_or_else(|| {
                StoreError::Custom("segment id overflow in EthrexDbChainHistory".to_string())
            })?;
            // Verify the outgoing segment's directory entry STILL matches our open descriptor AND
            // exact length BEFORE rotating away, and retain its `(identity, min_len)` through the
            // next durability barrier!
            if let Err(err) = history_dir.verify_live_file_exact_len(
                &segment_filename(self.active_seg_id),
                self.active_seg_identity,
                self.active_seg_len,
                true,
            ) {
                return Err(self.poison(err.to_string()));
            }
            // Fsync rotating segment BEFORE removing it from `dirty_segments`.
            if self.dirty_segments.contains(&self.active_seg_id) {
                if let Err(e) = history_dir.sync_file(&self.active_seg_file) {
                    let msg = format!(
                        "failed to fsync rotating segment seg-{:06}.dat: {e}",
                        self.active_seg_id
                    );
                    return Err(self.poison(msg));
                }
                self.dirty_segments.remove(&self.active_seg_id);
            }
            let outgoing_seg_id = self.active_seg_id;
            let outgoing_seg_identity = self.active_seg_identity;
            let outgoing_seg_len = self.active_seg_len;
            let next_name = segment_filename(next_seg_id);
            let next_file = history_dir.create_new_rw(&next_name)?;
            #[cfg(unix)]
            let next_seg_identity = {
                use std::os::unix::fs::MetadataExt;
                let m = match next_file.metadata() {
                    Ok(m) => m,
                    Err(e) => {
                        drop(next_file);
                        let _ = history_dir.remove_file_if_present(&next_name);
                        return Err(StoreError::Custom(format!(
                            "failed fstat rotated segment {}: {e}",
                            history_dir.entry_display(&next_name).display()
                        )));
                    }
                };
                Some((m.dev(), m.ino()))
            };
            #[cfg(not(unix))]
            let next_seg_identity = None;
            if let Err(err) = history_dir.fsync_dir() {
                let msg = format!(
                    "failed to fsync directory after rotating to {}: {err}",
                    history_dir.entry_display(&next_name).display()
                );
                return Err(self.poison(msg));
            }
            // Only record `pending_seg_identities` once rotation has committed so a failed
            // `create_new_rw` before rotation cannot leave a stale pending extent after rollback!
            self.pending_seg_identities
                .insert(outgoing_seg_id, (outgoing_seg_identity, outgoing_seg_len));
            self.known_seg_identities
                .insert(outgoing_seg_id, (outgoing_seg_identity, outgoing_seg_len));
            self.active_seg_id = next_seg_id;
            self.active_seg_file = next_file;
            self.active_seg_identity = next_seg_identity;
            self.active_seg_len = 0;
            self.known_seg_identities
                .insert(self.active_seg_id, (self.active_seg_identity, 0));
            self.new_dir_entry_needs_sync = false;
        }

        // Verify exact active segment EOF and live identity BEFORE seeking/writing so an in-place
        // truncation between two commits without rotation can NEVER be concealed by zero-filling!
        let offset = self.active_seg_len;
        let pre_append_check = self
            .active_seg_file
            .metadata()
            .map_err(|e| {
                StoreError::Custom(format!(
                    "failed fstat active segment seg-{:06}.dat before append: {e}",
                    self.active_seg_id
                ))
            })
            .and_then(|meta| {
                if meta.len() != offset {
                    return Err(StoreError::Custom(format!(
                        "active segment seg-{:06}.dat length changed unexpectedly before append ({} != expected {offset})",
                        self.active_seg_id,
                        meta.len()
                    )));
                }
                history_dir.verify_live_file_exact_len(
                    &segment_filename(self.active_seg_id),
                    self.active_seg_identity,
                    offset,
                    true,
                )
            });
        if let Err(err) = pre_append_check {
            return Err(self.poison(err.to_string()));
        }

        let checksum = crc32c(val);
        let mut hdr = [0u8; SEGMENT_RECORD_HEADER_LEN];
        hdr[0..4].copy_from_slice(&SEGMENT_MAGIC);
        hdr[4..8].copy_from_slice(&val_len.to_le_bytes());
        hdr[8..12].copy_from_slice(&checksum.to_le_bytes());

        self.active_seg_file
            .seek(SeekFrom::Start(offset))
            .map_err(|e| {
                StoreError::Custom(format!(
                    "failed seeking segment seg-{:06}.dat: {e}",
                    self.active_seg_id
                ))
            })?;
        self.active_seg_file
            .write_all(&hdr)
            .map_err(|e| StoreError::Custom(format!("failed writing segment header: {e}")))?;
        self.active_seg_file
            .write_all(val)
            .map_err(|e| StoreError::Custom(format!("failed writing segment payload: {e}")))?;
        self.active_seg_len = offset
            .checked_add(record_len)
            .ok_or_else(|| StoreError::Custom("segment offset overflow".to_string()))?;
        self.known_seg_identities.insert(
            self.active_seg_id,
            (self.active_seg_identity, self.active_seg_len),
        );
        self.dirty_segments.insert(self.active_seg_id);

        Ok(ValueLoc {
            seg_id: self.active_seg_id,
            offset,
            len: val_len,
            crc32c: checksum,
        })
    }

    /// Verifies the COMPLETE recovery dependency set (`LOCK`, `chain_history/` attachment,
    /// `format.id`, `manifest.bin`, `durable.bin`, every segment referenced by `snapshot`,
    /// every pending rotated segment, active segment exact EOF, and active WAL exact EOF).
    fn verify_recovery_dependencies(
        &self,
        history_dir: &HistoryDirHandle,
        lock_guard: &HistoryLockGuard,
        snapshot: &IndexState,
        expected_wal_len: u64,
    ) -> Result<(), StoreError> {
        lock_guard.verify_lock_attached()?;
        history_dir.verify_dir_attached_in(
            #[cfg(unix)]
            lock_guard.datadir_fd(),
        )?;
        history_dir.verify_live_file_exact_len(
            FORMAT_ID_FILENAME,
            self.format_id_identity.0,
            self.format_id_identity.1,
            true,
        )?;
        history_dir.verify_live_file_exact_len(
            "manifest.bin",
            self.last_manifest_identity.0,
            self.last_manifest_identity.1,
            true,
        )?;
        history_dir.verify_live_file_exact_len(
            DURABLE_MARK_FILENAME,
            self.last_durable_identity.0,
            self.last_durable_identity.1,
            true,
        )?;
        let mut required_segs = collect_referenced_segment_extents(snapshot)?;
        for (&seg_id, &uncompacted_end) in &self.uncompacted_seg_extents {
            let slot = required_segs.entry(seg_id).or_insert(0);
            if uncompacted_end > *slot {
                *slot = uncompacted_end;
            }
        }
        for (seg_id, req_end) in required_segs {
            let (exp_id, known_len) =
                self.known_seg_identities
                    .get(&seg_id)
                    .copied()
                    .ok_or_else(|| {
                        StoreError::Custom(format!(
                            "referenced segment seg-{seg_id:06}.dat missing from writer inventory"
                        ))
                    })?;
            let min_len = known_len.max(req_end);
            if seg_id == self.active_seg_id {
                history_dir.verify_live_file_exact_len(
                    &segment_filename(seg_id),
                    self.active_seg_identity,
                    self.active_seg_len.max(min_len),
                    true,
                )?;
            } else {
                history_dir.verify_live_file_identity(
                    &segment_filename(seg_id),
                    exp_id,
                    min_len,
                    false,
                )?;
            }
        }
        let mut pending_ids: Vec<u32> = self.pending_seg_identities.keys().copied().collect();
        pending_ids.sort_unstable();
        for seg_id in pending_ids {
            if let Some(&(exp, min_len)) = self.pending_seg_identities.get(&seg_id) {
                history_dir.verify_live_file_identity(
                    &segment_filename(seg_id),
                    exp,
                    min_len,
                    false,
                )?;
            }
        }
        for (sst_id, sst_meta) in collect_referenced_ssts(snapshot) {
            let (exp_id, known_len) =
                self.known_sst_identities
                    .get(&sst_id)
                    .copied()
                    .ok_or_else(|| {
                        StoreError::Custom(format!(
                            "referenced SST {} missing from writer inventory",
                            sst_filename(sst_id)
                        ))
                    })?;
            if known_len != sst_meta.file_len {
                return Err(StoreError::Custom(format!(
                    "referenced SST {} length mismatch in writer inventory ({known_len} != {})",
                    sst_filename(sst_id),
                    sst_meta.file_len
                )));
            }
            history_dir.verify_live_file_exact_len(
                &sst_filename(sst_id),
                exp_id,
                sst_meta.file_len,
                false,
            )?;
        }
        history_dir.verify_live_file_exact_len(
            &segment_filename(self.active_seg_id),
            self.active_seg_identity,
            self.active_seg_len,
            true,
        )?;
        history_dir.verify_live_file_exact_len(
            &wal_filename(self.active_wal_id),
            self.active_wal_identity,
            expected_wal_len,
            true,
        )
    }

    /// Fsyncs all dirty cold segments and directory entries strictly BEFORE appending a
    /// `WAL_OP_SYNC_BARRIER` frame (when dirty) and fsyncing the WAL.
    fn sync_segments_then_wal(
        &mut self,
        history_dir: &HistoryDirHandle,
        lock_guard: &HistoryLockGuard,
        snapshot: &IndexState,
    ) -> Result<(), StoreError> {
        self.check_not_poisoned()?;
        history_dir.check_not_tainted_here()?;

        // 0. Verify the full recovery dependency set (lock, dir attachment, `format.id`,
        //    `manifest.bin`, `durable.bin`, all referenced sealed segments, pending segments,
        //    active segment exact EOF, and active WAL exact EOF) BEFORE fsyncing.
        if let Err(err) = self.verify_recovery_dependencies(
            history_dir,
            lock_guard,
            snapshot,
            self.active_wal_len,
        ) {
            return Err(self.poison(err.to_string()));
        }

        // 1. Fsync every dirty segment; remove each id ONLY AFTER its `sync_all()` succeeds.
        let mut dirty_ids: Vec<u32> = self.dirty_segments.iter().copied().collect();
        dirty_ids.sort_unstable();
        for seg_id in dirty_ids {
            let res: Result<(), StoreError> = if seg_id == self.active_seg_id {
                history_dir
                    .sync_file(&self.active_seg_file)
                    .map_err(|e| StoreError::Custom(e.to_string()))
            } else {
                let (exp_id, min_len) = self
                    .known_seg_identities
                    .get(&seg_id)
                    .copied()
                    .unwrap_or((None, 0));
                history_dir.fsync_file_verified(&segment_filename(seg_id), exp_id, min_len)
            };
            if let Err(e) = res {
                let msg = format!("failed to fsync dirty segment seg-{seg_id:06}.dat: {e}");
                return Err(self.poison(msg));
            }
            self.dirty_segments.remove(&seg_id);
        }

        // 2. Persist any newly created segment/WAL directory entries BEFORE syncing referencing WAL.
        if self.new_dir_entry_needs_sync {
            if let Err(err) = history_dir.fsync_dir() {
                let msg = format!("failed to fsync history dir before WAL sync: {err}");
                return Err(self.poison(msg));
            }
            self.new_dir_entry_needs_sync = false;
        }

        // 3. Append a `WAL_OP_SYNC_BARRIER` frame when the WAL has unsynced mutations, fsync the
        //    WAL, and atomically advance `durable.bin` so recovery knows the exact proven durable
        //    WAL boundary `(active_wal_id, active_wal_len, next_seq)`.
        if self.wal_dirty {
            let seq = self.next_seq;
            let next_seq = seq.checked_add(1).ok_or_else(|| {
                self.poison("WAL sequence number overflow during sync_wal".to_string())
            })?;
            let frame = encode_wal_frame(seq, &[WalOp::SyncBarrier])?;
            let wal_offset = self.active_wal_len;
            let new_len = wal_offset
                .checked_add(frame.len() as u64)
                .ok_or_else(|| self.poison("WAL offset overflow".to_string()))?;
            if new_len > MAX_WAL_FILE_BYTES {
                return Err(self.poison(format!(
                    "WAL sync barrier would exceed MAX_WAL_FILE_BYTES ({new_len} > {MAX_WAL_FILE_BYTES})"
                )));
            }
            // Verify exact WAL EOF right before writing the barrier frame!
            if let Err(err) = self
                .active_wal_file
                .metadata()
                .map_err(|e| StoreError::Custom(format!("failed fstat active WAL: {e}")))
                .and_then(|m| {
                    if m.len() != wal_offset {
                        return Err(StoreError::Custom(format!(
                            "active WAL length changed before sync barrier ({} != {wal_offset})",
                            m.len()
                        )));
                    }
                    Ok(())
                })
            {
                return Err(self.poison(err.to_string()));
            }
            if let Err(e) = self
                .active_wal_file
                .seek(SeekFrom::Start(wal_offset))
                .and_then(|_| self.active_wal_file.write_all(&frame))
            {
                if let Ok(m) = self.active_wal_file.metadata()
                    && m.len() > wal_offset
                {
                    let _ = self.active_wal_file.set_len(wal_offset);
                }
                let msg = format!("failed writing WAL sync barrier seq={seq}: {e}");
                return Err(self.poison(msg));
            }
            if let Err(e) = history_dir.sync_file(&self.active_wal_file) {
                let msg = format!("failed to fsync WAL wal-{:06}.log: {e}", self.active_wal_id);
                return Err(self.poison(msg));
            }
            // Re-verify the complete recovery dependency set immediately BEFORE publishing `durable.bin`!
            if let Err(err) =
                self.verify_recovery_dependencies(history_dir, lock_guard, snapshot, new_len)
            {
                return Err(self.poison(err.to_string()));
            }
            let durable_id = match write_durable_mark_atomic(
                history_dir,
                DurableMark {
                    wal_id: self.active_wal_id,
                    durable_len: new_len,
                    durable_seq: next_seq,
                },
                #[cfg(unix)]
                Some(lock_guard.datadir_fd()),
                Some(lock_guard),
                #[cfg(unix)]
                None,
            ) {
                Ok(id) => id,
                Err(e) => {
                    let msg = format!("failed updating durable boundary after WAL sync: {e}");
                    return Err(self.poison(msg));
                }
            };
            self.last_durable_identity = durable_id;
            self.active_wal_len = new_len;
            self.next_seq = next_seq;
            self.wal_dirty = false;
            self.manifest_clean = false;
        } else if let Err(err) = self.verify_recovery_dependencies(
            history_dir,
            lock_guard,
            snapshot,
            self.active_wal_len,
        ) {
            return Err(self.poison(err.to_string()));
        }
        self.pending_seg_identities.clear();
        Ok(())
    }
}

/// Shared inner state for [`EthrexDbChainHistory`], held inside an `Arc` so `'static`
/// [`StorageWriteBatch`], [`StorageReadView`], and [`StorageLockedView`] handles keep the
/// exclusive datadir lock alive for their entire lifetime.
struct PureRustHistoryInner {
    datadir: PathBuf,
    history_dir: HistoryDirHandle,
    /// Exclusive process + same-process datadir lock (`<datadir>/LOCK`).
    _lock_guard: HistoryLockGuard,
    index: RwLock<IndexState>,
    writer: Mutex<WriterState>,
    segments: Arc<SegmentReaderPool>,
    ssts: Arc<SstReaderPool>,
    sst_flush_threshold_entries: usize,
    sst_target_file_bytes: u64,
    /// Rows written to index files, including the ones a later merge replaced.
    #[cfg(test)]
    index_rows_written: std::sync::atomic::AtomicU64,
    /// Who reads. Files that no manifest names any more go once nobody can read them.
    readers: Readers,
    /// SST ids of files that a job is writing, and that no manifest names yet.
    unpublished: Mutex<Option<std::ops::Range<u64>>>,
    /// Whether header archives are being built. The runs of their tables do not merge meanwhile.
    archiving: AtomicBool,
    #[cfg(test)]
    pub(super) archive_hook: std::sync::OnceLock<ArchiveHook>,
    /// Lifetime-scoped exclusive datadir lock guard attached by `Store::open_with_config`, kept
    /// last so `ethrex.lock` is released only after the inner files, writer, and `LOCK` guard drop.
    exclusive_datadir_lock: std::sync::OnceLock<Arc<dyn std::any::Any + Send + Sync>>,
}

/// SST ids that a build of header archives may use. They are gone if it uses fewer.
pub(super) const ARCHIVE_IDS: u64 = 1 << 20;
/// How many rows a build reads between looks at whether it should stop.
const ROWS_PER_STOP_CHECK: usize = 1 << 14;
/// Archives that go into the next one at most. Their files stay open meanwhile.
const MAX_ABSORBED: usize = 16;

/// How [`EthrexDbChainHistory::archive_headers_with`] goes about it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ArchiveOptions {
    /// Blocks per file at most. Takes 88 bytes of memory for each, and somewhat more while a file is
    /// written. The whole chain takes 3 bits per block.
    pub(crate) window: usize,
    pub(crate) threads: usize,
}

impl Default for ArchiveOptions {
    /// Leaves the other cores to block execution.
    fn default() -> Self {
        Self {
            window: 1 << 21,
            threads: 2,
        }
    }
}

/// The runs of a table, newest first.
type Runs = Vec<Arc<SstRun>>;
/// Runs that are to be replaced, and older ones that stay.
type RunsToReplace<'a> = (Runs, &'a [Arc<SstRun>]);

/// Header archives that are written and synced, but in no manifest yet.
struct HeaderArchives {
    /// The oldest runs of each table when the archives were built, and what replaces them.
    replaced: [(Runs, Runs); 3],
    files: Vec<(SstMeta, SstFileIdentity)>,
    blocks: usize,
    /// Set before a manifest that names the files may replace the old one. From then on only the
    /// reclaimer may remove them: whether an error came before or after does not show in the index.
    may_be_published: AtomicBool,
}

/// Where a test can act while headers are archived, and make the job fail.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ArchiveStage {
    /// The view is taken, nothing is written.
    ViewTaken,
    /// The files are written, no manifest names them.
    Built,
    /// The manifest and the durable mark are written, under the lock for writes.
    Published,
    /// The job failed and lets go of the lock.
    Failed,
}
#[cfg(test)]
pub(super) type ArchiveHook = Box<dyn Fn(ArchiveStage) -> Result<(), StoreError> + Send + Sync>;

impl HeaderArchives {
    /// Puts the archives in the place of the runs that they were built from. Rows that came
    /// meanwhile are in newer runs, which stay in front and hide the archives' rows as they hid the
    /// ones of the old runs. Returns `false`, with `index` as it was, if the old runs are not there.
    fn replace_runs(&self, index: &mut IndexState) -> bool {
        let tables = Table::ALL.map(|(_, id)| usize::from(id));
        let are_there = tables
            .iter()
            .zip(&self.replaced)
            .all(|(table, (old, _))| index.tables[*table].runs.ends_with(old));
        if !are_there {
            return false;
        }
        for (table, (old, new)) in tables.into_iter().zip(&self.replaced) {
            let runs = &mut Arc::make_mut(&mut index.tables[table]).runs;
            runs.truncate(runs.len() - old.len());
            // Levels never decrease from newer to older runs.
            let level = runs.last().map_or(0, |run| run.level);
            runs.extend(new.iter().map(|run| {
                if run.level >= level {
                    return Arc::clone(run);
                }
                let mut run = (**run).clone();
                run.level = level;
                Arc::new(run)
            }));
        }
        true
    }
}

/// Ends the protection of files that a job wrote: the manifest names them, or they are gone.
struct Unpublished<'a>(&'a Mutex<Option<std::ops::Range<u64>>>);

impl Drop for Unpublished<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Set for as long as header archives are being built.
struct Archiving<'a>(&'a AtomicBool);

impl<'a> Archiving<'a> {
    fn begin(flag: &'a AtomicBool) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
            .then(|| Self(flag))
    }
}

impl Drop for Archiving<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// The canonical block numbers of a table, a bit for each.
#[derive(Default)]
struct NumberSet(BTreeMap<u64, Box<[u64; 64]>>);

impl NumberSet {
    fn insert(&mut self, number: u64) {
        let bits = self.0.entry(number >> 12).or_insert_with(|| [0; 64].into());
        bits[(number >> 6) as usize & 63] |= 1 << (number & 63);
    }

    fn contains(&self, number: u64) -> bool {
        let bits = self.0.get(&(number >> 12));
        bits.is_some_and(|bits| bits[(number >> 6) as usize & 63] >> (number & 63) & 1 == 1)
    }

    /// The last numbers without a gap between them.
    fn last_stretch(&self) -> Option<std::ops::Range<u64>> {
        let (high, bits) = self.0.last_key_value()?;
        let word = bits.iter().rposition(|word| *word != 0)?;
        let last = (high << 12) + (word as u64) * 64 + u64::from(bits[word].ilog2());
        let mut first = last;
        while first > 0 && self.contains(first - 1) {
            first -= 1;
        }
        Some(first..last + 1)
    }
}

/// Which rows of a table are in the archives, by their position in it.
#[derive(Default)]
struct RowSet(Vec<u64>);

impl RowSet {
    fn insert(&mut self, row: u64) {
        let word = (row / 64) as usize;
        if self.0.len() <= word {
            self.0.resize(word + 1, 0);
        }
        self.0[word] |= 1 << (row % 64);
    }

    fn contains(&self, row: u64) -> bool {
        let word = self.0.get((row / 64) as usize);
        word.is_some_and(|word| word >> (row % 64) & 1 == 1)
    }
}

/// Pure-Rust on-disk [`ChainHistoryStore`] implementation (Wave A Stage 2b).
pub struct EthrexDbChainHistory {
    inner: Arc<PureRustHistoryInner>,
}

impl fmt::Debug for EthrexDbChainHistory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EthrexDbChainHistory")
            .field("datadir", &self.inner.datadir)
            .field("history_dir", &self.inner.history_dir)
            .finish_non_exhaustive()
    }
}

impl EthrexDbChainHistory {
    /// Opens (or initializes) a pure-Rust `EthrexDbChainHistory` inside `datadir`, acquiring the
    /// exclusive RocksDB-compatible `<datadir>/LOCK` guard before touching any files.
    pub fn open(datadir: &Path, block_cache_size: usize) -> Result<Self, StoreError> {
        Self::open_with_tuning(
            datadir,
            block_cache_size,
            DEFAULT_SEGMENT_ROTATE_BYTES,
            DEFAULT_SST_FLUSH_THRESHOLD_ENTRIES,
            SST_TARGET_FILE_BYTES,
        )
    }

    fn open_with_tuning(
        datadir: &Path,
        block_cache_size: usize,
        segment_rotate_bytes: u64,
        sst_flush_threshold_entries: usize,
        sst_target_file_bytes: u64,
    ) -> Result<Self, StoreError> {
        #[cfg(not(unix))]
        {
            let _ = (
                datadir,
                block_cache_size,
                segment_rotate_bytes,
                sst_flush_threshold_entries,
                sst_target_file_bytes,
            );
            return Err(StoreError::Custom(
                "EthrexDbChainHistory requires a Unix platform (POSIX openat/O_NOFOLLOW, inode/nlink verification, and durable directory fsync are not available on this OS)".to_string(),
            ));
        }
        let lock_guard = acquire_history_lock_guard(datadir)?;
        let history_dir = datadir.join(CHAIN_HISTORY_SUBDIR);

        // Refuse mixed RocksDB + pure-Rust datadirs unconditionally whenever RocksDB `CURRENT`
        // or numeric `MANIFEST-*` remnants exist in the locked datadir descriptor.
        #[cfg(unix)]
        let has_rocksdb = dir_has_rocksdb_remnants_at(lock_guard.datadir_fd(), datadir)?;
        #[cfg(not(unix))]
        let has_rocksdb = dir_has_rocksdb_remnants(datadir)?;
        if has_rocksdb {
            return Err(StoreError::Custom(format!(
                "refusing to open legacy RocksDB datadir {} with pure-Rust EthrexDbChainHistory",
                datadir.display()
            )));
        }

        // Under exclusive `<datadir>/LOCK`, refuse normal open if detached pure-Rust transition
        // trash (`.ethrex_transition_trash_chain_history`) is present on disk.
        #[cfg(unix)]
        {
            use rustix::fs::{AtFlags, statat};
            match statat(
                lock_guard.datadir_fd(),
                TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR,
                AtFlags::SYMLINK_NOFOLLOW,
            ) {
                Ok(_) => {
                    return Err(StoreError::Custom(format!(
                        "datadir {} contains detached pure-Rust transition trash ({TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR}); refusing normal open outside authorized transition recovery",
                        datadir.display()
                    )));
                }
                Err(rustix::io::Errno::NOENT) => {}
                Err(e) => {
                    return Err(StoreError::Custom(format!(
                        "failed checking transition trash in {}: {e}",
                        datadir.display()
                    )));
                }
            }
        }

        // Under exclusive `<datadir>/LOCK`, discard any leftover `.chain_history.init.*` staging
        // directories via the pinned datadir descriptor before inspecting state.
        #[cfg(unix)]
        cleanup_stale_init_staging_dirs_at(lock_guard.datadir_fd(), datadir)?;
        #[cfg(not(unix))]
        cleanup_stale_init_staging_dirs(datadir)?;

        // Pin `chain_history/` strictly relative to the locked datadir descriptor (`O_NOFOLLOW |
        // O_DIRECTORY`), rejecting symlinked or non-directory paths so locked datadirs can never
        // diverge from their opened history directory.
        #[cfg(unix)]
        let existing_dir_handle = {
            use rustix::fs::{AtFlags, FileType, statat};
            match statat(
                lock_guard.datadir_fd(),
                CHAIN_HISTORY_SUBDIR,
                AtFlags::SYMLINK_NOFOLLOW,
            ) {
                Ok(st) => {
                    if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
                        return Err(StoreError::Custom(format!(
                            "refusing to open non-directory or symlinked chain history path {}",
                            history_dir.display()
                        )));
                    }
                    Some(HistoryDirHandle::open_existing_in(
                        lock_guard.datadir_fd(),
                        &history_dir,
                        CHAIN_HISTORY_SUBDIR,
                    )?)
                }
                Err(rustix::io::Errno::NOENT) => None,
                Err(e) => {
                    return Err(StoreError::Custom(format!(
                        "failed to statat {} while opening EthrexDbChainHistory: {e}",
                        history_dir.display()
                    )));
                }
            }
        };
        #[cfg(not(unix))]
        let existing_dir_handle = match fs::symlink_metadata(&history_dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(StoreError::Custom(format!(
                        "refusing to open non-directory or symlinked chain history path {}",
                        history_dir.display()
                    )));
                }
                Some(HistoryDirHandle::open_existing(&history_dir)?)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => {
                return Err(StoreError::Custom(format!(
                    "failed to stat {} while opening EthrexDbChainHistory: {e}",
                    history_dir.display()
                )));
            }
        };

        let is_fresh = match existing_dir_handle {
            Some(ref h) => !h.has_durable_state()?,
            None => true,
        };

        // Never silently initialize an empty chain history over an existing EthrexDB live state
        // datadir (`ethrexdb.dat`, `ethrexdb.dat.prev`, or `ethrexdb.pivot_manifest` present!).
        #[cfg(unix)]
        let has_ethrexdb_state =
            dir_has_existing_ethrexdb_state_at(lock_guard.datadir_fd(), datadir)?;
        #[cfg(not(unix))]
        let has_ethrexdb_state = dir_has_existing_ethrexdb_state(datadir)?;
        if is_fresh && has_ethrexdb_state {
            return Err(StoreError::Custom(format!(
                "refusing to initialize empty EthrexDbChainHistory in {} alongside existing EthrexDB state files (missing or emptied chain_history/)",
                datadir.display()
            )));
        }

        // Remove any leftover temporary files from an interrupted compaction/sync when
        // `history_dir` already exists, verifying first that the file is regular (`nlink == 1`),
        // unlocked, and does NOT contain another database's primary `EDBCODE1` CodeSlab data.
        if let Some(ref h) = existing_dir_handle {
            for tmp_name in ["manifest.bin.tmp", "durable.bin.tmp"] {
                let _ = h.remove_owned_temp_file_if_present(tmp_name)?;
            }
        }

        let (history_dir_handle, index_state, recovery) = if is_fresh {
            let history_dir_existed = existing_dir_handle.is_some();
            drop(existing_dir_handle);
            let (dir_handle, seg0_id, wal0_id, format_id_ident, manifest_id, durable_id) =
                initialize_fresh_history_dir(
                    #[cfg(unix)]
                    lock_guard.datadir_fd(),
                    &history_dir,
                    datadir,
                    history_dir_existed,
                )?;
            let mut seg_identities = FxHashMap::default();
            seg_identities.insert(0u32, (seg0_id, 0u64));
            let mut seg_physical_lengths = FxHashMap::default();
            seg_physical_lengths.insert(0u32, 0u64);
            (
                dir_handle,
                IndexState::default(),
                RecoveryInfo {
                    manifest_version: MANIFEST_VERSION,
                    min_wal_id: 0,
                    active_seg_id: 0,
                    active_wal_id: 0,
                    next_seq: 1,
                    replayed_segments: HashSet::new(),
                    replayed_any_wal_frames: false,
                    needs_recovery_sync_barrier: false,
                    needs_recovery_durable_mark_update: false,
                    max_live_active_seg_end: 0,
                    last_replayed_wal_valid_len: 0,
                    uncommitted_prepared_wals: Vec::new(),
                    has_unreferenced_sealed_segments: false,
                    has_unreferenced_ssts: false,
                    next_sst_id: 1,
                    active_seg_identity: seg0_id,
                    active_wal_identity: wal0_id,
                    seg_identities,
                    seg_physical_lengths,
                    sst_identities: FxHashMap::default(),
                    sst_physical_lengths: FxHashMap::default(),
                    uncompacted_seg_extents: BTreeMap::new(),
                    format_id_identity: format_id_ident,
                    manifest_identity: manifest_id,
                    durable_identity: durable_id,
                    durable_mark: DurableMark {
                        wal_id: 0,
                        durable_len: 0,
                        durable_seq: 0,
                    },
                    wal_count: 1,
                    wal_bytes: 0,
                    superseded_wal_count: 0,
                    superseded_wal_bytes: 0,
                },
            )
        } else {
            let Some(dir_handle) = existing_dir_handle else {
                return Err(StoreError::Custom(
                    "internal error: missing history dir handle for existing database".to_string(),
                ));
            };
            let (idx, rec) = load_and_recover_state(&dir_handle, true)?;
            (dir_handle, idx, rec)
        };

        // Discard any empty uncommitted prepared WAL (`wal-(N+1).log`) left behind by a crash
        // between WAL preparation and `manifest.bin` rename, verifying ownership, flock, and
        // non-`EDBCODE1` header before unlinking.
        for prep_name in recovery.uncommitted_prepared_wals {
            let _ = history_dir_handle.remove_owned_temp_file_if_present(&prep_name)?;
        }

        // Writable recovery durability: fsync every segment referenced by replayed WAL frames
        // using its verified `(identity, min_len)` BEFORE syncing the recovered WAL.
        let mut replayed_segs: Vec<u32> = recovery.replayed_segments.into_iter().collect();
        replayed_segs.sort_unstable();
        for seg_id in &replayed_segs {
            let (exp_id, min_len) =
                recovery
                    .seg_identities
                    .get(seg_id)
                    .copied()
                    .ok_or_else(|| {
                        StoreError::Custom(format!(
                            "missing inventoried identity for replayed segment seg-{seg_id:06}.dat"
                        ))
                    })?;
            history_dir_handle.fsync_file_verified(&segment_filename(*seg_id), exp_id, min_len)?;
        }

        // Open established active segment WITHOUT creation privileges (`O_NOFOLLOW`, `nlink == 1`,
        // AND matching inventoried/initialized `(dev, ino)` identity!) relative to the pinned
        // `history_dir_handle`.
        // On Unix (where duplicate-inode detection and `nlink == 1` enforcement guarantee the
        // active segment is not hard-linked to any sealed segment), safely truncate any torn tail
        // bytes past `recovery.max_live_active_seg_end`.
        // On non-Unix (where portable `std::fs::Metadata` cannot inspect inode/nlink), NEVER
        // truncate or mutate a pre-existing non-empty segment: rotate immediately to a brand-new
        // exclusively created segment `active_seg_id + 1` so a hard-linked durable segment can
        // never be truncated or overwritten!
        let mut known_seg_identities = recovery.seg_identities;
        let (active_seg_id, active_seg_name, active_seg_identity, active_seg_file, active_seg_len) = {
            let active_seg_id = recovery.active_seg_id;
            let active_seg_name = segment_filename(active_seg_id);
            let active_seg_identity = recovery.active_seg_identity;
            let mut active_seg_file = history_dir_handle
                .open_existing_mutable_rw(&active_seg_name, active_seg_identity)?;
            let mut active_seg_len = active_seg_file
                .metadata()
                .map_err(|e| {
                    StoreError::Custom(format!(
                        "failed to stat active segment {}: {e}",
                        history_dir_handle.entry_display(&active_seg_name).display()
                    ))
                })?
                .len();
            if active_seg_len < recovery.max_live_active_seg_end {
                return Err(StoreError::Custom(format!(
                    "corrupt active segment {} during recovery: length {active_seg_len} < verified required end {}",
                    history_dir_handle.entry_display(&active_seg_name).display(),
                    recovery.max_live_active_seg_end
                )));
            }
            #[cfg(unix)]
            {
                if active_seg_len > recovery.max_live_active_seg_end {
                    use rustix::fs::{FlockOperation, flock};
                    use std::os::unix::fs::MetadataExt;
                    let ameta = active_seg_file.metadata().map_err(|e| {
                        StoreError::Custom(format!(
                            "failed fstat active segment {} before tail reclaim: {e}",
                            history_dir_handle.entry_display(&active_seg_name).display()
                        ))
                    })?;
                    if ameta.nlink() != 1 {
                        return Err(StoreError::Custom(format!(
                            "refusing to truncate hard-linked active segment {} (nlink={})",
                            history_dir_handle.entry_display(&active_seg_name).display(),
                            ameta.nlink()
                        )));
                    }
                    flock(&active_seg_file, FlockOperation::NonBlockingLockExclusive).map_err(
                        |e| {
                            StoreError::Custom(format!(
                                "refusing to truncate actively locked active segment {}: {e}",
                                history_dir_handle.entry_display(&active_seg_name).display()
                            ))
                        },
                    )?;
                    if ameta.len() >= 8 {
                        let mut magic = [0u8; 8];
                        active_seg_file.seek(SeekFrom::Start(0)).map_err(|e| {
                            StoreError::Custom(format!(
                                "failed seeking active segment {} before tail reclaim: {e}",
                                history_dir_handle.entry_display(&active_seg_name).display()
                            ))
                        })?;
                        active_seg_file.read_exact(&mut magic).map_err(|e| {
                            StoreError::Custom(format!(
                                "failed reading header of active segment {} before tail reclaim: {e}",
                                history_dir_handle.entry_display(&active_seg_name).display()
                            ))
                        })?;
                        if &magic == b"EDBCODE1" {
                            let _ = flock(&active_seg_file, FlockOperation::Unlock);
                            return Err(StoreError::Custom(format!(
                                "refusing to truncate active segment {} containing primary EDBCODE1 slab data",
                                history_dir_handle.entry_display(&active_seg_name).display()
                            )));
                        }
                    }
                    let truncate_res = (|| -> Result<(), StoreError> {
                        active_seg_file
                            .set_len(recovery.max_live_active_seg_end)
                            .map_err(|e| {
                                StoreError::Custom(format!(
                                    "failed truncating torn tail on active segment {}: {e}",
                                    history_dir_handle.entry_display(&active_seg_name).display()
                                ))
                            })?;
                        history_dir_handle
                            .sync_file(&active_seg_file)
                            .map_err(|e| {
                                StoreError::Custom(format!(
                                    "failed fsyncing active segment {} after tail reclaim: {e}",
                                    history_dir_handle.entry_display(&active_seg_name).display()
                                ))
                            })?;
                        Ok(())
                    })();
                    let _ = flock(&active_seg_file, FlockOperation::Unlock);
                    truncate_res?;
                    active_seg_len = recovery.max_live_active_seg_end;
                }
                (
                    active_seg_id,
                    active_seg_name,
                    active_seg_identity,
                    active_seg_file,
                    active_seg_len,
                )
            }
            #[cfg(not(unix))]
            {
                if active_seg_len > 0 {
                    known_seg_identities
                        .insert(active_seg_id, (active_seg_identity, active_seg_len));
                    let next_seg_id = active_seg_id.checked_add(1).ok_or_else(|| {
                        StoreError::Custom(
                            "segment id overflow during non-Unix recovery".to_string(),
                        )
                    })?;
                    let next_seg_name = segment_filename(next_seg_id);
                    let next_seg_file = history_dir_handle.create_new_rw(&next_seg_name)?;
                    next_seg_file.sync_all().map_err(|e| {
                        StoreError::Custom(format!(
                            "failed fsyncing fresh recovery segment {}: {e}",
                            history_dir_handle.entry_display(&next_seg_name).display()
                        ))
                    })?;
                    history_dir_handle.fsync_dir()?;
                    (next_seg_id, next_seg_name, None, next_seg_file, 0u64)
                } else {
                    (
                        active_seg_id,
                        active_seg_name,
                        active_seg_identity,
                        active_seg_file,
                        active_seg_len,
                    )
                }
            }
        };
        known_seg_identities.insert(active_seg_id, (active_seg_identity, active_seg_len));

        // Open established active WAL WITHOUT creation privileges (`O_NOFOLLOW`, `nlink == 1`,
        // AND matching inventoried/initialized `(dev, ino)` identity!) relative to the pinned
        // `history_dir_handle`, and require exact match with `recovery.last_replayed_wal_valid_len`.
        let active_wal_name = wal_filename(recovery.active_wal_id);
        let mut active_wal_file = history_dir_handle
            .open_existing_mutable_rw(&active_wal_name, recovery.active_wal_identity)?;
        let mut active_wal_len = active_wal_file
            .metadata()
            .map_err(|e| {
                StoreError::Custom(format!(
                    "failed to stat active WAL {}: {e}",
                    history_dir_handle.entry_display(&active_wal_name).display()
                ))
            })?
            .len();
        if active_wal_len != recovery.last_replayed_wal_valid_len {
            return Err(StoreError::Custom(format!(
                "active WAL {} length changed during recovery ({active_wal_len} != verified {})",
                history_dir_handle.entry_display(&active_wal_name).display(),
                recovery.last_replayed_wal_valid_len
            )));
        }
        let mut next_seq = recovery.next_seq;
        let mut last_durable_identity = recovery.durable_identity;

        let verify_recovery_files = |expected_wal_len: u64| -> Result<(), StoreError> {
            lock_guard.verify_lock_attached()?;
            history_dir_handle.verify_dir_attached_in(
                #[cfg(unix)]
                lock_guard.datadir_fd(),
            )?;
            for seg_id in &replayed_segs {
                if let Some(&(exp_id, min_len)) = known_seg_identities.get(seg_id) {
                    history_dir_handle.verify_live_file_identity(
                        &segment_filename(*seg_id),
                        exp_id,
                        min_len,
                        *seg_id == active_seg_id,
                    )?;
                }
            }
            history_dir_handle.verify_live_file_exact_len(
                &active_seg_name,
                active_seg_identity,
                active_seg_len,
                true,
            )?;
            history_dir_handle.verify_live_file_exact_len(
                &active_wal_name,
                recovery.active_wal_identity,
                expected_wal_len,
                true,
            )
        };

        // Idempotent recovery durability boundary:
        // - If the recovered WAL ends with unsynced mutations (`needs_recovery_sync_barrier`),
        //   append a single `WAL_OP_SYNC_BARRIER` frame, fsync the WAL, and advance `durable.bin`.
        // - If the WAL ALREADY ends with a `WAL_OP_SYNC_BARRIER` (e.g., crash right after barrier
        //   fsync and before `durable.bin` rename), fsync the WAL and advance `durable.bin`
        //   WITHOUT appending a duplicate barrier so repeated crashes never consume WAL headroom!
        if recovery.needs_recovery_sync_barrier {
            verify_recovery_files(active_wal_len)?;
            let barrier_seq = next_seq;
            let new_next_seq = barrier_seq.checked_add(1).ok_or_else(|| {
                StoreError::Custom("WAL sequence number overflow during recovery".to_string())
            })?;
            let frame = encode_wal_frame(barrier_seq, &[WalOp::SyncBarrier])?;
            let new_wal_len = active_wal_len
                .checked_add(frame.len() as u64)
                .ok_or_else(|| StoreError::Custom("WAL offset overflow".to_string()))?;
            if new_wal_len > MAX_WAL_FILE_BYTES {
                return Err(StoreError::Custom(format!(
                    "recovered WAL sync barrier would exceed MAX_WAL_FILE_BYTES ({new_wal_len} > {MAX_WAL_FILE_BYTES})"
                )));
            }
            active_wal_file
                .seek(SeekFrom::Start(active_wal_len))
                .and_then(|_| active_wal_file.write_all(&frame))
                .map_err(|e| {
                    StoreError::Custom(format!(
                        "failed writing recovery sync barrier to {}: {e}",
                        history_dir_handle.entry_display(&active_wal_name).display()
                    ))
                })?;
            history_dir_handle
                .sync_file(&active_wal_file)
                .map_err(|e| {
                    StoreError::Custom(format!(
                        "failed fsyncing recovered WAL {}: {e}",
                        history_dir_handle.entry_display(&active_wal_name).display()
                    ))
                })?;
            verify_recovery_files(new_wal_len)?;
            last_durable_identity = write_durable_mark_atomic(
                &history_dir_handle,
                DurableMark {
                    wal_id: recovery.active_wal_id,
                    durable_len: new_wal_len,
                    durable_seq: new_next_seq,
                },
                #[cfg(unix)]
                Some(lock_guard.datadir_fd()),
                Some(&lock_guard),
                #[cfg(unix)]
                None,
            )?;
            active_wal_len = new_wal_len;
            next_seq = new_next_seq;
        } else if recovery.needs_recovery_durable_mark_update {
            history_dir_handle
                .sync_file(&active_wal_file)
                .map_err(|e| {
                    StoreError::Custom(format!(
                        "failed fsyncing recovered WAL {}: {e}",
                        history_dir_handle.entry_display(&active_wal_name).display()
                    ))
                })?;
            verify_recovery_files(active_wal_len)?;
            last_durable_identity = write_durable_mark_atomic(
                &history_dir_handle,
                DurableMark {
                    wal_id: recovery.active_wal_id,
                    durable_len: active_wal_len,
                    durable_seq: next_seq,
                },
                #[cfg(unix)]
                Some(lock_guard.datadir_fd()),
                Some(&lock_guard),
                #[cfg(unix)]
                None,
            )?;
        } else if recovery.replayed_any_wal_frames {
            history_dir_handle
                .sync_file(&active_wal_file)
                .map_err(|e| {
                    StoreError::Custom(format!(
                        "failed fsyncing recovered WAL {}: {e}",
                        history_dir_handle.entry_display(&active_wal_name).display()
                    ))
                })?;
            verify_recovery_files(active_wal_len)?;
        }

        // Clean up any pre-manifest WAL files left behind by a crash between manifest rename
        // and superseded-WAL removal.
        for (wid, wname) in history_dir_handle.list_wal_files()? {
            if wid < recovery.min_wal_id {
                let _ = history_dir_handle.remove_owned_temp_file_if_present(&wname)?;
            }
        }

        // Always fsync both `history_dir_handle` and the locked parent datadir descriptor on
        // writable open so an interrupted initial creation always completes parent durability.
        history_dir_handle.fsync_dir()?;
        #[cfg(unix)]
        rustix::fs::fsync(lock_guard.datadir_fd()).map_err(|e| {
            StoreError::Custom(format!(
                "failed fsyncing locked datadir {}: {e}",
                datadir.display()
            ))
        })?;
        #[cfg(not(unix))]
        fsync_dir(datadir)?;

        let old_manifest = recovery.manifest_version < MANIFEST_VERSION;
        let manifest_clean =
            active_wal_len == 0 && !recovery.replayed_any_wal_frames && !old_manifest;
        let cache_budget = block_cache_size.clamp(MIN_VALUE_CACHE_BYTES, MAX_VALUE_CACHE_BYTES);
        let sst_cache_budget =
            block_cache_size.clamp(MIN_VALUE_CACHE_BYTES, DEFAULT_SST_BLOCK_CACHE_BYTES);
        let segments = Arc::new(SegmentReaderPool::new(
            history_dir_handle.clone(),
            cache_budget,
        ));
        let ssts = Arc::new(SstReaderPool::new(
            history_dir_handle.clone(),
            sst_cache_budget,
        ));

        let history = Self {
            inner: Arc::new(PureRustHistoryInner {
                datadir: datadir.to_path_buf(),
                history_dir: history_dir_handle,
                _lock_guard: lock_guard,
                index: RwLock::new(index_state),
                writer: Mutex::new(WriterState {
                    active_seg_id,
                    active_seg_file,
                    active_seg_identity,
                    pending_seg_identities: FxHashMap::default(),
                    known_seg_identities,
                    next_sst_id: recovery.next_sst_id,
                    known_sst_identities: recovery.sst_identities,
                    uncompacted_seg_extents: recovery.uncompacted_seg_extents,
                    format_id_identity: recovery.format_id_identity,
                    last_manifest_identity: recovery.manifest_identity,
                    last_durable_identity,
                    active_seg_len,
                    segment_rotate_bytes: segment_rotate_bytes.max(1024),
                    dirty_segments: HashSet::new(),
                    new_dir_entry_needs_sync: false,
                    active_wal_id: recovery.active_wal_id,
                    active_wal_file,
                    active_wal_identity: recovery.active_wal_identity,
                    active_wal_len,
                    wal_dirty: false,
                    manifest_clean,
                    search_for_dead: recovery.has_unreferenced_sealed_segments
                        || recovery.has_unreferenced_ssts,
                    dead: DeadBatches::default(),
                    next_seq,
                    poisoned: None,
                }),
                segments,
                ssts,
                sst_flush_threshold_entries: sst_flush_threshold_entries.max(1),
                sst_target_file_bytes: sst_target_file_bytes.max(4096),
                #[cfg(test)]
                index_rows_written: Default::default(),
                readers: Readers::default(),
                unpublished: Mutex::default(),
                archiving: AtomicBool::new(false),
                #[cfg(test)]
                archive_hook: Default::default(),
                exclusive_datadir_lock: std::sync::OnceLock::new(),
            }),
        };
        if old_manifest {
            // Binaries that wrote this version know neither the canonical rows that may be staged
            // above the head nor the marker for them, and would take such rows for canonical. They
            // refuse the current version, so it has to be on disk before the first of those rows.
            // Otherwise that takes until the next compaction.
            let mut writer = history.inner.writer.lock().map_err(|_| {
                StoreError::Custom("chain history writer lock poisoned".to_string())
            })?;
            history.inner.compact_manifest_locked(&mut writer)?;
            tracing::info!(
                from = recovery.manifest_version,
                to = MANIFEST_VERSION,
                "Upgraded the chain history manifest; older versions of ethrex can no longer open this database"
            );
        }
        Ok(history)
    }

    pub(crate) fn value_cache_stats(&self) -> (usize, usize) {
        let guard = self
            .inner
            .segments
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        (guard.used_bytes, guard.max_bytes)
    }

    pub(crate) fn sst_block_cache_stats(&self) -> (usize, usize) {
        self.inner.ssts.block_cache_stats()
    }

    #[cfg(test)]
    pub(crate) fn open_with_small_segments_for_test(
        datadir: &Path,
        block_cache_size: usize,
        segment_rotate_bytes: u64,
    ) -> Result<Self, StoreError> {
        Self::open_with_tuning(
            datadir,
            block_cache_size,
            segment_rotate_bytes,
            DEFAULT_SST_FLUSH_THRESHOLD_ENTRIES,
            SST_TARGET_FILE_BYTES,
        )
    }

    #[cfg(test)]
    pub(crate) fn open_with_sst_tuning_for_test(
        datadir: &Path,
        block_cache_size: usize,
        segment_rotate_bytes: u64,
        sst_flush_threshold_entries: usize,
        sst_target_file_bytes: u64,
    ) -> Result<Self, StoreError> {
        Self::open_with_tuning(
            datadir,
            block_cache_size,
            segment_rotate_bytes,
            sst_flush_threshold_entries,
            sst_target_file_bytes,
        )
    }
}

impl PureRustHistoryInner {
    fn commit_ops(&self, ops: Vec<PendingOp>) -> Result<(), StoreError> {
        self.commit_ops_with_pre_hook(ops, None)
    }

    fn commit_ops_with_pre_hook(
        &self,
        ops: Vec<PendingOp>,
        pre_commit: Option<&mut dyn FnMut() -> Result<(), StoreError>>,
    ) -> Result<(), StoreError> {
        // Serialize writers on `writer` lock; read current index to resolve merges before any I/O.
        let mut writer = self
            .writer
            .lock()
            .map_err(|_| StoreError::Custom("chain history writer lock poisoned".to_string()))?;
        writer.check_not_poisoned()?;
        self.history_dir.check_not_tainted_here()?;

        if ops.is_empty() {
            if let Some(hook) = pre_commit {
                hook()?;
            }
            return Ok(());
        }

        // Step 1: Resolve all TRANSACTION_LOCATIONS merges AND preflight exact WAL frame length,
        // operation count, key/value limits, and projected manifest capacity STRICTLY BEFORE
        // running `pre_commit` (e.g. `CodeSlab::put_batch`), appending ANY cold segment bytes, or
        // mutating the WAL!
        let (resolved_merges, exact_frame_len) = {
            let attempt = || -> Result<(Vec<Vec<u8>>, u64, bool), StoreError> {
                let idx_read = self.index.read().map_err(|_| {
                    StoreError::Custom("chain history index read lock poisoned".to_string())
                })?;
                let resolved =
                    resolve_tx_location_merges(&idx_read, &self.segments, &self.ssts, &ops)?;
                let has_unflushed_mem = idx_read.tables.iter().any(|t| flush_due(t, 1));
                match preflight_batch_limits(&idx_read, &ops, &resolved) {
                    Ok((frame_len, _projected_manifest_bytes)) => Ok((resolved, frame_len, false)),
                    Err(e)
                        if has_unflushed_mem
                            && e.to_string().contains("MAX_MANIFEST_FILE_BYTES") =>
                    {
                        Ok((resolved, 0, true))
                    }
                    Err(e) => Err(e),
                }
            };
            let (resolved, frame_len, needs_sst_flush) = attempt()?;
            if needs_sst_flush {
                // Flush unflushed `mem` entries into immutable SSTs to free manifest budget, then
                // re-validate preflight strictly against the compacted index.
                self.compact_manifest_locked_with_force(&mut writer, true)?;
                let idx_read = self.index.read().map_err(|_| {
                    StoreError::Custom("chain history index read lock poisoned".to_string())
                })?;
                let resolved =
                    resolve_tx_location_merges(&idx_read, &self.segments, &self.ssts, &ops)?;
                let (frame_len, _) = preflight_batch_limits(&idx_read, &ops, &resolved)?;
                (resolved, frame_len)
            } else {
                (resolved, frame_len)
            }
        };

        // Step 1.5: If appending this WAL frame (plus sync-barrier headroom) would exceed
        // `MAX_WAL_FILE_BYTES`, rotate via compaction STRICTLY BEFORE running `pre_commit` or
        // writing any cold segment bytes so compaction reclamation can never delete a segment
        // created by this pending batch.
        let required_with_barrier = exact_frame_len
            .checked_add(SYNC_BARRIER_HEADROOM_BYTES)
            .ok_or_else(|| StoreError::Custom("WAL frame size overflow".to_string()))?;
        if writer.active_wal_len.saturating_add(required_with_barrier) > MAX_WAL_FILE_BYTES
            && writer.active_wal_len > 0
        {
            self.compact_manifest_locked(&mut writer)?;
        }
        if writer.active_wal_len.saturating_add(required_with_barrier) > MAX_WAL_FILE_BYTES {
            return Err(StoreError::Custom(format!(
                "WAL batch frame ({exact_frame_len} bytes) exceeds MAX_WAL_FILE_BYTES ({MAX_WAL_FILE_BYTES} bytes)"
            )));
        }

        // Step 1.75: Run caller's `pre_commit` hook (e.g. content-addressed `CodeSlab::put_batch`)
        // strictly AFTER all fallible history validation & rotation succeeded under `writer.lock()`,
        // and strictly BEFORE writing any history segment/WAL bytes, so:
        // - invalid history batches NEVER leak bytecodes into `CodeSlab`, AND
        // - a failing `CodeSlab::put_batch` (e.g. ENOSPC) NEVER commits history without bytecode!
        if let Some(hook) = pre_commit {
            hook()?;
        }

        // Step 2: Materialize concrete WAL operations and append cold values (> 64 B) to the
        // active data segment. Remember segment start offset to roll back cleanly on error.
        let mut wal_ops = Vec::new();
        let mut merge_iter = resolved_merges.into_iter();
        let start_seg_id = writer.active_seg_id;
        let start_seg_len = writer.active_seg_len;

        let build_result: Result<(), StoreError> = (|| {
            for op in ops {
                match op {
                    PendingOp::PutBatch(table_id, batch) => {
                        for (key, value) in batch {
                            let wal_op = if value.len() <= INLINE_VALUE_THRESHOLD {
                                WalOp::PutInline {
                                    table_id,
                                    key,
                                    value,
                                }
                            } else {
                                let loc = writer.append_segment_value(&self.history_dir, &value)?;
                                WalOp::PutSegment { table_id, key, loc }
                            };
                            wal_ops.push(wal_op);
                        }
                    }
                    PendingOp::Delete(table_id, key) => {
                        wal_ops.push(WalOp::Delete { table_id, key });
                    }
                    PendingOp::DeleteRange(table_id, start, end) => {
                        wal_ops.push(WalOp::DeleteRange {
                            table_id,
                            start,
                            end,
                        });
                    }
                    PendingOp::ClearTable(table_id) => {
                        wal_ops.push(WalOp::ClearTable { table_id });
                    }
                    PendingOp::Merge(table_id, key, _operand) => {
                        let merged = merge_iter.next().ok_or_else(|| {
                            StoreError::Custom(
                                "internal error: resolved merge count mismatch".to_string(),
                            )
                        })?;
                        let wal_op = if merged.len() <= INLINE_VALUE_THRESHOLD {
                            WalOp::PutInline {
                                table_id,
                                key,
                                value: merged,
                            }
                        } else {
                            let loc = writer.append_segment_value(&self.history_dir, &merged)?;
                            WalOp::PutSegment { table_id, key, loc }
                        };
                        wal_ops.push(wal_op);
                    }
                }
            }
            Ok(())
        })();

        if let Err(err) = build_result {
            if writer.poisoned.is_some() {
                return Err(err);
            }
            if writer.active_seg_id == start_seg_id {
                if let Ok(m) = writer.active_seg_file.metadata()
                    && m.len() > start_seg_len
                    && let Err(rb_err) = writer.active_seg_file.set_len(start_seg_len)
                {
                    return Err(writer.poison(format!(
                        "segment rollback failed after write error ({err}): {rb_err}"
                    )));
                }
                writer.active_seg_len = start_seg_len;
                let active_id = writer.active_seg_id;
                let active_ident = writer.active_seg_identity;
                writer
                    .known_seg_identities
                    .insert(active_id, (active_ident, start_seg_len));
            } else {
                // Segment rotated mid-batch before failure; poison writer so abandoned cross-
                // segment state cannot be overwritten ambiguously.
                return Err(writer.poison(format!(
                    "cross-segment batch build failure ({err}); reopening required"
                )));
            }
            return Err(err);
        }

        // Step 3: Encode & write ONE atomic CRC32C-checksummed WAL1 batch frame.
        let seq = writer.next_seq;
        let next_seq = seq
            .checked_add(1)
            .ok_or_else(|| writer.poison("WAL sequence number overflow".to_string()))?;
        let frame = match encode_wal_frame(seq, &wal_ops) {
            Ok(f) => f,
            Err(err) => {
                if writer.poisoned.is_some() {
                    return Err(err);
                }
                if writer.active_seg_id == start_seg_id {
                    if let Ok(m) = writer.active_seg_file.metadata()
                        && m.len() > start_seg_len
                        && let Err(rb_err) = writer.active_seg_file.set_len(start_seg_len)
                    {
                        return Err(writer.poison(format!(
                            "segment rollback failed after WAL encode error ({err}): {rb_err}"
                        )));
                    }
                    writer.active_seg_len = start_seg_len;
                    let active_id = writer.active_seg_id;
                    let active_ident = writer.active_seg_identity;
                    writer
                        .known_seg_identities
                        .insert(active_id, (active_ident, start_seg_len));
                } else {
                    return Err(writer.poison(format!(
                        "WAL encode failed after segment rotation ({err}); reopening required"
                    )));
                }
                return Err(err);
            }
        };
        let wal_offset = writer.active_wal_len;
        let new_wal_len = wal_offset
            .checked_add(frame.len() as u64)
            .ok_or_else(|| writer.poison("WAL offset overflow".to_string()))?;
        // Verify exact active WAL EOF and live identity BEFORE seeking/writing so an in-place
        // truncation between two commits can NEVER be concealed by zero-filling!
        let pre_wal_check = writer
            .active_wal_file
            .metadata()
            .map_err(|e| StoreError::Custom(format!("failed fstat active WAL before append: {e}")))
            .and_then(|meta| {
                if meta.len() != wal_offset {
                    return Err(StoreError::Custom(format!(
                        "active WAL wal-{:06}.log length changed unexpectedly before append ({} != expected {wal_offset})",
                        writer.active_wal_id,
                        meta.len()
                    )));
                }
                self.history_dir.verify_live_file_exact_len(
                    &wal_filename(writer.active_wal_id),
                    writer.active_wal_identity,
                    wal_offset,
                    true,
                )
            });
        if let Err(err) = pre_wal_check {
            return Err(writer.poison(err.to_string()));
        }
        if let Err(e) = writer
            .active_wal_file
            .seek(SeekFrom::Start(wal_offset))
            .and_then(|_| writer.active_wal_file.write_all(&frame))
        {
            if let Ok(m) = writer.active_wal_file.metadata()
                && m.len() > wal_offset
                && let Err(rb_err) = writer.active_wal_file.set_len(wal_offset)
            {
                return Err(writer.poison(format!(
                    "WAL rollback failed after write error ({e}): {rb_err}"
                )));
            }
            if writer.active_seg_id == start_seg_id {
                if let Ok(m) = writer.active_seg_file.metadata()
                    && m.len() > start_seg_len
                    && let Err(rb_err) = writer.active_seg_file.set_len(start_seg_len)
                {
                    return Err(writer.poison(format!(
                        "segment rollback failed after WAL write error ({e}): {rb_err}"
                    )));
                }
                writer.active_seg_len = start_seg_len;
                let active_id = writer.active_seg_id;
                let active_ident = writer.active_seg_identity;
                writer
                    .known_seg_identities
                    .insert(active_id, (active_ident, start_seg_len));
            } else {
                return Err(writer.poison(format!(
                    "WAL write failed after segment rotation ({e}); reopening required"
                )));
            }
            return Err(StoreError::Custom(format!(
                "failed writing WAL frame seq={seq}: {e}"
            )));
        }
        writer.active_wal_len = new_wal_len;
        writer.wal_dirty = true;
        writer.manifest_clean = false;
        writer.next_seq = next_seq;
        for op in &wal_ops {
            if let WalOp::PutSegment { loc, .. } = op
                && let Some(rec_end) = loc.record_end()
            {
                let slot = writer
                    .uncompacted_seg_extents
                    .entry(loc.seg_id)
                    .or_insert(0);
                if rec_end > *slot {
                    *slot = rec_end;
                }
            }
        }

        // Step 4: Publish all ops atomically to the in-memory MVCC index.
        let needs_sst_flush = {
            let mut idx = self.index.write().map_err(|_| {
                StoreError::Custom("chain history index write lock poisoned".to_string())
            })?;
            apply_wal_ops(&mut idx, wal_ops);
            idx.tables
                .iter()
                .any(|t| t.mem.len() >= self.sst_flush_threshold_entries)
        };

        // Step 5: Best-effort maintenance compaction when uncompacted WAL grows large OR any
        // table's memtable reaches `sst_flush_threshold_entries`. Because the batch is ALREADY
        // written to WAL and published in memory, log maintenance errors rather than falsely
        // failing an already-committed batch (subsequent `flush`/`sync_wal` will surface any
        // persistent durability error).
        if (writer.active_wal_len >= WAL_COMPACT_THRESHOLD_BYTES || needs_sst_flush)
            && let Err(err) = self.compact_manifest_locked(&mut writer)
        {
            tracing::warn!(
                error = %err,
                "Background manifest compaction failed after committed WAL batch; will retry on flush"
            );
        }

        Ok(())
    }

    fn compact_manifest_locked(&self, writer: &mut WriterState) -> Result<(), StoreError> {
        self.compact_manifest_locked_with_force(writer, false)
    }

    /// Durably writes a streamed atomic `manifest.bin` snapshot (flushing large memtables to
    /// immutable `idx-NNNNNN.sst` files and k-way compacting L0 SSTs when needed), prepares and
    /// fsyncs the rotated WAL BEFORE publishing `manifest.bin`, updates `durable.bin`, removes
    /// superseded WALs, and reclaims unreferenced sealed segments and dead SSTs when no read
    /// snapshots are active. Must be called with `self.writer` held.
    fn compact_manifest_locked_with_force(
        &self,
        writer: &mut WriterState,
        force_flush_mem: bool,
    ) -> Result<(), StoreError> {
        self.compact_manifest_evicting(writer, force_flush_mem, None)
            .map(drop)
    }

    /// Returns whether `archives` are in the published manifest, see [`Self::build_header_archives`].
    fn compact_manifest_evicting(
        &self,
        writer: &mut WriterState,
        force_flush_mem: bool,
        archives: Option<&HeaderArchives>,
    ) -> Result<bool, StoreError> {
        let first_id = writer.next_sst_id;
        let compacted = self.compact_manifest(writer, force_flush_mem, archives);
        if compacted.is_err() {
            // Merges read files that this attempt created and may have unlinked since.
            for sst_id in first_id..writer.next_sst_id {
                self.ssts.evict_sst(sst_id);
            }
        }
        compacted
    }

    fn compact_manifest(
        &self,
        writer: &mut WriterState,
        force_flush_mem: bool,
        archives: Option<&HeaderArchives>,
    ) -> Result<bool, StoreError> {
        writer.check_not_poisoned()?;
        self.history_dir.check_not_tainted_here()?;
        let mut archived = false;
        // Merges would replace the runs that the archives are made from.
        let may_merge = |tid: usize| {
            !self.archiving.load(Ordering::Acquire)
                || Table::ALL.iter().all(|(_, id)| usize::from(*id) != tid)
        };
        let snapshot = {
            let idx = self.index.read().map_err(|_| {
                StoreError::Custom("chain history index read lock poisoned".to_string())
            })?;
            idx.clone()
        };
        let flush_rows = if force_flush_mem {
            1
        } else {
            self.sst_flush_threshold_entries
        };
        let needs_flush = snapshot.tables.iter().any(|t| flush_due(t, flush_rows));
        // The manifest is rewritten anyway: small memtables go along rather than into it.
        let min_flush_rows = (flush_rows / MIN_FLUSH_FRACTION).max(1);
        let manifest_exists = self.history_dir.entry_exists("manifest.bin")?;
        if manifest_exists
            && writer.manifest_clean
            && !writer.wal_dirty
            && writer.dirty_segments.is_empty()
            && !writer.new_dir_entry_needs_sync
            && !needs_flush
            && archives.is_none()
        {
            // Even on the clean-manifest fast path, verify the complete recovery dependency set
            // (`LOCK`, `chain_history/` attachment, `format.id`, `manifest.bin`, `durable.bin`,
            // ALL referenced sealed segments, ALL referenced SSTs, active segment, and active WAL).
            if let Err(err) = writer.verify_recovery_dependencies(
                &self.history_dir,
                &self._lock_guard,
                &snapshot,
                writer.active_wal_len,
            ) {
                return Err(writer.poison(err.to_string()));
            }
            if writer.has_dead_files() {
                self.reclaim_dead_files(&snapshot, writer)?;
                self.history_dir.fsync_dir()?;
            }
            return Ok(archived);
        }

        // 1. Ensure all referenced segments & current WAL are durable and verify the complete
        //    recovery dependency set before SST writing & manifest publication.
        writer.sync_segments_then_wal(&self.history_dir, &self._lock_guard, &snapshot)?;

        // 1.5. Flush large memtables into new runs and advance pending run merges by a bounded
        //      number of rows, all into brand-new immutable `idx-NNNNNN.sst` files BEFORE
        //      writing `manifest.bin.tmp`.
        //      All newly created SSTs are fsynced and directory-fsynced strictly prior to
        //      manifest publication, and unlinked cleanly on any pre-publish error!
        let mut compacted_index = snapshot.clone();
        let mut next_sst_id = writer.next_sst_id;
        let mut created_sst_files: Vec<String> = Vec::new();
        let mut created_ssts: Vec<(SstMeta, SstFileIdentity)> = Vec::new();
        let mut changed = [false; NUM_STORED_TABLES];

        {
            let sst_build_res: Result<(), StoreError> = (|| {
                // Rows a commit merges: at least one step, and enough to keep up. Every row
                // passes through each level once, so twice the rows flushed for each level is
                // enough in the long run, and what the pending merges need in time covers flushes
                // that get smaller after large ones.
                let step_rows = self
                    .sst_flush_threshold_entries
                    .saturating_mul(MERGE_STEP_MEMTABLES) as u64;
                let mut merge_budget = 0u64;
                for (tid, slot) in compacted_index.tables.iter_mut().enumerate() {
                    if !flush_due(slot, min_flush_rows) {
                        continue;
                    }
                    let mut tbl = TableIndex {
                        runs: slot.runs.clone(),
                        ..Default::default()
                    };
                    let rows = (slot.mem.len() + slot.range_deletes.len()) as u64;
                    // Without older runs there is nothing left for a deletion to hide.
                    let oldest = tbl.runs.is_empty();
                    let written = write_chunked_ssts(
                        &self.history_dir,
                        tid as u8,
                        &mut next_sst_id,
                        slot.mem
                            .iter()
                            .filter(|(_, e)| !(oldest && matches!(e, SstEntry::Tombstone)))
                            .map(|(k, e)| Ok((k.clone(), e.clone()))),
                        self.sst_target_file_bytes,
                    )?;
                    created_sst_files.extend(written.names);
                    created_ssts.extend(written.files.iter().cloned());
                    let run = SstRun {
                        level: level_for_rows(rows, self.sst_flush_threshold_entries as u64)
                            .min(tbl.runs.first().map_or(u8::MAX, |newest| newest.level)),
                        range_deletes: if oldest {
                            BTreeMap::new()
                        } else {
                            slot.range_deletes.clone()
                        },
                        files: written
                            .files
                            .into_iter()
                            .map(|(meta, _)| Arc::new(meta))
                            .collect(),
                        seg_extents: written.seg_extents,
                        ..Default::default()
                    };
                    if !run.files.is_empty() || !run.range_deletes.is_empty() {
                        tbl.runs.insert(0, Arc::new(run));
                    }
                    // Archives do not merge.
                    let oldest = tbl.runs.iter().rfind(|run| !run.is_archive());
                    let levels = oldest.map_or(0, |run| u64::from(run.level) + 1);
                    merge_budget = merge_budget.saturating_add(rows.saturating_mul(2 * levels));
                    *slot = Arc::new(tbl);
                    changed[tid] = true;
                }
                let rows_due: u64 = compacted_index
                    .tables
                    .iter()
                    .enumerate()
                    .filter(|(tid, _)| may_merge(*tid))
                    .flat_map(|(_, tbl)| {
                        pending_merges(&tbl.runs)
                            .into_iter()
                            .map(|merge| merge.rows_due(&tbl.runs))
                    })
                    .sum();
                let merge_budget = merge_budget.max(rows_due).max(step_rows);
                let mut merged_rows = 0u64;
                // The level with the most waiting runs goes first, then the lowest one, whose
                // merges are the shortest.
                while let Some((tid, merge)) = compacted_index
                    .tables
                    .iter()
                    .enumerate()
                    .filter(|(tid, _)| may_merge(*tid))
                    .flat_map(|(tid, tbl)| {
                        pending_merges(&tbl.runs)
                            .into_iter()
                            .map(move |merge| (tid, merge))
                    })
                    .min_by_key(|(tid, merge)| (Reverse(merge.waiting), merge.level, *tid))
                {
                    if merged_rows >= merge_budget && merge.waiting < MAX_WAITING_RUNS {
                        break;
                    }
                    let slot = &mut compacted_index.tables[tid];
                    let mut runs = slot.runs.clone();
                    merged_rows += advance_merge(
                        &self.history_dir,
                        tid as u8,
                        &mut next_sst_id,
                        &mut runs,
                        merge,
                        &self.ssts,
                        step_rows,
                        self.sst_target_file_bytes,
                        &mut created_ssts,
                        &mut created_sst_files,
                    )?;
                    Arc::make_mut(slot).runs = runs;
                    changed[tid] = true;
                }
                if let Some(archives) = archives
                    && archives.replace_runs(&mut compacted_index)
                {
                    archived = true;
                    created_ssts.extend(archives.files.iter().cloned());
                    for (_, id) in Table::ALL {
                        changed[usize::from(id)] = true;
                    }
                }
                for tid in (0..NUM_STORED_TABLES).filter(|&tid| changed[tid]) {
                    compacted_index.table_manifest_bytes[tid] =
                        compacted_index.tables[tid].recompute_manifest_bytes();
                }
                if !created_sst_files.is_empty() || archived {
                    self.history_dir.fsync_dir()?;
                }
                Ok(())
            })();
            // Reserved even if nothing is published: caches know files by their id alone.
            writer.next_sst_id = next_sst_id;
            #[cfg(test)]
            self.index_rows_written.fetch_add(
                created_ssts.iter().map(|(sst, _)| sst.entry_count).sum(),
                Ordering::Relaxed,
            );
            if let Err(err) = sst_build_res {
                for fname in &created_sst_files {
                    let _ = self.history_dir.remove_file_if_present(fname);
                }
                return Err(err);
            }
        }

        let next_wal_id = writer.active_wal_id.checked_add(1).ok_or_else(|| {
            for fname in &created_sst_files {
                let _ = self.history_dir.remove_file_if_present(fname);
            }
            StoreError::Custom("WAL id overflow during manifest compaction".to_string())
        })?;

        // 2. Prepare and durably fsync the NEXT empty WAL strictly BEFORE publishing manifest.bin
        //    so a failure here can NEVER leave a published manifest referencing an unopened WAL.
        let new_wal_name = wal_filename(next_wal_id);
        let new_wal_file = match self.history_dir.create_new_rw(&new_wal_name) {
            Ok(f) => f,
            Err(err) => {
                for fname in &created_sst_files {
                    let _ = self.history_dir.remove_file_if_present(fname);
                }
                return Err(err);
            }
        };
        let cleanup_prepared = |writer: &mut WriterState,
                                tmp_opt: Option<&str>,
                                prep_wal: &str,
                                created_ssts: &[String],
                                cause: String|
         -> StoreError {
            if let Some(tp) = tmp_opt
                && let Err(ce) = self.history_dir.remove_file_if_present(tp)
            {
                return writer.poison(format!(
                    "{cause} (and failed cleaning up {}: {ce})",
                    self.history_dir.entry_display(tp).display()
                ));
            }
            if let Err(ce) = self.history_dir.remove_file_if_present(prep_wal) {
                return writer.poison(format!(
                    "{cause} (and failed cleaning up prepared WAL {}: {ce})",
                    self.history_dir.entry_display(prep_wal).display()
                ));
            }
            for sname in created_ssts {
                if let Err(ce) = self.history_dir.remove_file_if_present(sname) {
                    return writer.poison(format!(
                        "{cause} (and failed cleaning up prepared SST {}: {ce})",
                        self.history_dir.entry_display(sname).display()
                    ));
                }
            }
            StoreError::Custom(cause)
        };

        if let Err(e) = new_wal_file.sync_all() {
            drop(new_wal_file);
            return Err(cleanup_prepared(
                writer,
                None,
                &new_wal_name,
                &created_sst_files,
                format!(
                    "failed to fsync prepared WAL {}: {e}",
                    self.history_dir.entry_display(&new_wal_name).display()
                ),
            ));
        }
        if let Err(e) = self.history_dir.fsync_dir() {
            drop(new_wal_file);
            return Err(cleanup_prepared(
                writer,
                None,
                &new_wal_name,
                &created_sst_files,
                format!("failed to fsync history dir for prepared WAL: {e}"),
            ));
        }

        // 3. Stream `manifest.bin.tmp` via exclusive `create_new` relative to the pinned
        //    `history_dir` with incremental CRC32C and keep its descriptor open across rename!
        //    Track `created_manifest_tmp` so `cleanup_prepared` NEVER unlinks a pre-existing
        //    `manifest.bin.tmp` when `create_new` failed with `EEXIST`.
        let mut created_manifest_tmp = false;
        let (manifest_tmp_file, manifest_tmp_id, manifest_tmp_len) =
            match write_manifest_streaming_in(
                &self.history_dir,
                "manifest.bin.tmp",
                &compacted_index,
                next_wal_id,
                writer.next_seq,
                writer.active_seg_id,
                next_sst_id,
                Some(&mut created_manifest_tmp),
                #[cfg(unix)]
                None,
            ) {
                Ok(v) => v,
                Err(err) => {
                    drop(new_wal_file);
                    return Err(cleanup_prepared(
                        writer,
                        created_manifest_tmp.then_some("manifest.bin.tmp"),
                        &new_wal_name,
                        &created_sst_files,
                        err.to_string(),
                    ));
                }
            };

        // Capture prepared WAL identity (routing failures cleanly through `cleanup_prepared`) and
        // re-verify the COMPLETE recovery dependency set + exact-empty prepared WAL (`len == 0`)
        // + all newly created SST files right BEFORE publishing `manifest.bin`!
        #[cfg(unix)]
        let new_wal_identity = {
            use std::os::unix::fs::MetadataExt;
            let m = match new_wal_file.metadata() {
                Ok(m) => m,
                Err(e) => {
                    drop(manifest_tmp_file);
                    drop(new_wal_file);
                    return Err(cleanup_prepared(
                        writer,
                        Some("manifest.bin.tmp"),
                        &new_wal_name,
                        &created_sst_files,
                        format!(
                            "failed fstat prepared WAL {}: {e}",
                            self.history_dir.entry_display(&new_wal_name).display()
                        ),
                    ));
                }
            };
            Some((m.dev(), m.ino()))
        };
        #[cfg(not(unix))]
        let new_wal_identity = None;
        let pre_publish_check = writer
            .verify_recovery_dependencies(
                &self.history_dir,
                &self._lock_guard,
                &snapshot,
                writer.active_wal_len,
            )
            .and_then(|()| {
                self.history_dir.verify_live_file_exact_len(
                    &new_wal_name,
                    new_wal_identity,
                    0,
                    true,
                )
            })
            .and_then(|()| {
                for (sst, fid) in &created_ssts {
                    self.history_dir.verify_live_file_exact_len(
                        &sst_filename(sst.sst_id),
                        *fid,
                        sst.file_len,
                        false,
                    )?;
                }
                Ok(())
            });
        if let Err(err) = pre_publish_check {
            drop(manifest_tmp_file);
            drop(new_wal_file);
            let _ = self.history_dir.remove_file_if_present("manifest.bin.tmp");
            let _ = self.history_dir.remove_file_if_present(&new_wal_name);
            for sname in &created_sst_files {
                let _ = self.history_dir.remove_file_if_present(sname);
            }
            return Err(writer.poison(err.to_string()));
        }

        // 4. Atomically publish `manifest.bin` while keeping `manifest_tmp_file` open across
        //    `renameat`, verifying attachment, lock, inode, link count, and exact length at the
        //    rename boundary!
        //    CRITICAL: on error here, `renameat` may have already succeeded (e.g., if the
        //    post-rename `fsync_dir` or attachment check failed). NEVER unlink `new_wal_name`
        //    or `created_sst_files` because the published `manifest.bin` already references them!
        if let Some(archives) = archives.filter(|_| archived) {
            archives.may_be_published.store(true, Ordering::Release);
        }
        let published_manifest_id = match self.history_dir.publish_verified_temp_file(
            "manifest.bin.tmp",
            "manifest.bin",
            manifest_tmp_file,
            manifest_tmp_id,
            manifest_tmp_len,
            #[cfg(unix)]
            Some(self._lock_guard.datadir_fd()),
            Some(&self._lock_guard),
        ) {
            Ok(id) => id,
            Err(e) => {
                drop(new_wal_file);
                let _ = self.history_dir.remove_file_if_present("manifest.bin.tmp");
                return Err(writer.poison(e.to_string()));
            }
        };

        // Atomically install the compacted index in memory so future reads & snapshots use the
        // new immutable SSTs (existing snapshots retain `Arc<TableIndex>` to prior SSTs until
        // they drop).
        if changed.contains(&true) {
            let mut idx_write = self.index.write().map_err(|_| {
                writer.poison("chain history index write lock poisoned".to_string())
            })?;
            *idx_write = compacted_index.clone();
        }

        let old_wal_id = writer.active_wal_id;
        writer.active_wal_id = next_wal_id;
        writer.active_wal_file = new_wal_file;
        writer.active_wal_identity = new_wal_identity;
        writer.active_wal_len = 0;
        writer.wal_dirty = false;
        writer.manifest_clean = true;
        writer.new_dir_entry_needs_sync = false;
        writer.last_manifest_identity = published_manifest_id;
        for (sst, fid) in created_ssts {
            writer
                .known_sst_identities
                .insert(sst.sst_id, (fid, sst.file_len));
        }
        writer.uncompacted_seg_extents = collect_referenced_segment_extents(&compacted_index)?;

        // Advance `durable.bin` to the new compacted WAL generation `(next_wal_id, 0, next_seq)`
        // with descriptor-held attachment & identity verification across `renameat`.
        let durable_id = match write_durable_mark_atomic(
            &self.history_dir,
            DurableMark {
                wal_id: next_wal_id,
                durable_len: 0,
                durable_seq: writer.next_seq,
            },
            #[cfg(unix)]
            Some(self._lock_guard.datadir_fd()),
            Some(&self._lock_guard),
            #[cfg(unix)]
            None,
        ) {
            Ok(id) => id,
            Err(err) => {
                return Err(writer.poison(format!(
                    "failed advancing durable.bin after manifest compaction: {err}"
                )));
            }
        };
        writer.last_durable_identity = durable_id;
        #[cfg(test)]
        if archived {
            writer.search_for_dead = true;
            self.archive_stage(ArchiveStage::Published)?;
        }

        // 5. Set `search_for_dead` BEFORE superseded-WAL or dead-segment/SST
        //    cleanup so any transient error retries ALL cleanups on the next clean `flush()`.
        writer.search_for_dead = true;
        for (wid, wname) in self.history_dir.list_wal_files()? {
            if wid <= old_wal_id {
                let _ = self.history_dir.remove_owned_temp_file_if_present(&wname)?;
            }
        }

        // 6. Reclaim completely unreferenced sealed segments (`seg_id < active_seg_id`) AND dead
        //    compacted `idx-*.sst` files that no reader can use any more.
        self.reclaim_dead_files(&compacted_index, writer)?;

        self.history_dir.fsync_dir()?;
        Ok(archived)
    }

    /// Write the rows of the last stretch of canonical blocks below `end` that has all three of
    /// them, and is in no archive yet, to new header archives, and what is left of the runs to one
    /// new run per table. Only reads `index`, whose memtables of these tables are empty, and
    /// needs no lock. The caller keeps the files of `index` alive, and removes the ones in `names`
    /// if nothing uses them.
    ///
    /// Archives that are no longer than the blocks after them are written anew together with these,
    /// so that their number grows with the logarithm of the chain's length.
    ///
    /// Does nothing if ranges were deleted since the last archive that stays, as no node does: the
    /// deletions would have to stay between the two archives, where no run can be.
    fn build_header_archives(
        &self,
        index: &IndexState,
        end: u64,
        window: usize,
        stop: &AtomicBool,
        next_sst_id: &mut u64,
        names: &mut Vec<String>,
    ) -> Result<Option<HeaderArchives>, StoreError> {
        let tables = Table::ALL.map(|(_, id)| &index.tables[usize::from(id)]);
        if tables
            .iter()
            .any(|tbl| !tbl.mem.is_empty() || !tbl.range_deletes.is_empty())
        {
            return Err(StoreError::Custom(
                "cannot archive headers before their memtables are flushed".to_string(),
            ));
        }
        let runs = tables.map(|tbl| {
            let archives = tbl.runs.partition_point(|run| !run.is_archive());
            tbl.runs.split_at(archives)
        });
        // Only their blocks: an open archive keeps its file open.
        let mut archives = Vec::new();
        for file in runs[2].1.iter().flat_map(|run| &run.files) {
            let archive = self.ssts.archive(file)?;
            archives.push((file, archive.first()..archive.end()));
        }
        let first = archives.iter().map(|(_, blocks)| blocks.end).max();
        let first = first.unwrap_or(0);

        let number_of = |key: &[u8]| <[u8; 8]>::try_from(key).ok().map(u64::from_le_bytes);
        let mut numbers = NumberSet::default();
        for row in self.rows_of_run(runs[2].0, 0, stop)? {
            let (key, entry) = row?;
            if let Some(number) = number_of(&key)
                && (first..end).contains(&number)
                && !matches!(entry, SstEntry::Tombstone)
            {
                numbers.insert(number);
            }
        }
        let Some(blocks) = numbers.last_stretch() else {
            return Ok(None);
        };
        drop(numbers);

        // The newest archives that go into the new ones. Each table has the same ones.
        let is_in_all = |at: usize| {
            let ids = runs.map(|(_, archives)| archives.get(at).map(|run| run.files[0].sst_id));
            ids[0].is_some() && ids[0] == ids[1] && ids[1] == ids[2]
        };
        let mut absorbed = Vec::new();
        let mut from = blocks.start;
        while let Some((file, archive)) = archives.get(absorbed.len())
            && absorbed.len() < MAX_ABSORBED
            && archive.end == from
            && from - archive.start <= blocks.end - from
            && blocks.end - archive.start <= window as u64
            && is_in_all(absorbed.len())
        {
            from = archive.start;
            absorbed.push(self.ssts.archive(file)?);
        }
        let deletes_ranges = runs
            .iter()
            .any(|(newer, _)| newer.iter().any(|run| !run.range_deletes.is_empty()));
        for archives in [&absorbed[..], &[]] {
            let absorbed = archives.len();
            // The tables need not have the same archives: one of them can have been cleared.
            let some_stay = runs.iter().any(|(_, all)| all.len() > absorbed);
            if some_stay && deletes_ranges {
                tracing::warn!("Ranges of headers were deleted, the others stay as they are");
                return Ok(None);
            }
            let from = if absorbed > 0 { from } else { blocks.start };
            let sources = runs.map(|(newer, archives)| (newer.len() + absorbed, newer, archives));
            let sources = sources.map(|(len, newer, archives)| {
                let rows: Vec<_> = newer.iter().chain(archives).take(len).cloned().collect();
                (rows, &archives[absorbed..])
            });
            let built = self.write_header_archives(
                sources,
                archives,
                from..blocks.end,
                window,
                stop,
                next_sst_id,
                names,
            )?;
            // A newer row changed an archived block. That archive stays as it is.
            if built.is_some() || absorbed == 0 {
                return Ok(built);
            }
        }
        Ok(None)
    }

    /// The rows that `runs` hold, without those that newer runs hide. Tombstones are among them if
    /// there are `older` runs, whose rows they hide.
    fn rows_of_run<'a>(
        &self,
        runs: &[Arc<SstRun>],
        older: usize,
        stop: &'a AtomicBool,
    ) -> Result<impl Iterator<Item = Result<SstKeyEntry, StoreError>> + use<'a>, StoreError> {
        let (mem, deletes) = Default::default();
        let rows = SstMergeIter::new(mem, deletes, runs, &self.ssts, None, false, older == 0)?;
        Ok(rows.enumerate().map(|(at, row)| {
            if at % ROWS_PER_STOP_CHECK == 0 && stop.load(Ordering::Relaxed) {
                return Err(StoreError::Custom("archiving headers was stopped".into()));
            }
            row
        }))
    }

    /// Does the work of [`Self::build_header_archives`] for `blocks`, which all are canonical in
    /// `sources`: for each table the runs to replace, `absorbed` among them, and the archives that
    /// stay. Gives nothing if a block of an absorbed archive is not what it was, or no block has all
    /// rows.
    #[allow(clippy::too_many_arguments)]
    fn write_header_archives(
        &self,
        sources: [RunsToReplace<'_>; 3],
        absorbed: &[Arc<HeaderArchive>],
        blocks: std::ops::Range<u64>,
        window: usize,
        stop: &AtomicBool,
        next_sst_id: &mut u64,
        names: &mut Vec<String>,
    ) -> Result<Option<HeaderArchives>, StoreError> {
        #[derive(Clone, Copy)]
        enum Record {
            Missing,
            Segment(ValueLoc),
            Archived,
        }
        /// The rows of a block, by their position in each table.
        #[derive(Clone, Copy)]
        struct BlockRows {
            hash: H256,
            record: Record,
            at: [u64; 3],
        }
        let rows_of = |table: usize| {
            let (runs, stay) = &sources[table];
            self.rows_of_run(runs, stay.len(), stop)
        };
        let archive_of = |number: u64| {
            absorbed
                .iter()
                .find(|archive| (archive.first()..archive.end()).contains(&number))
        };
        let mut archived = [(); 3].map(|()| RowSet::default());
        let mut files = Vec::new();
        let mut new_runs = [(); 3].map(|()| Vec::new());
        let mut count = 0;
        let mut left = blocks;
        while !left.is_empty() {
            let len = (left.end - left.start).min(window.max(1) as u64) as usize;
            let first = left.end - len as u64;
            let at_of = |number: &[u8]| {
                let number = <[u8; 8]>::try_from(number).ok().map(u64::from_le_bytes)?;
                let at = usize::try_from(number.checked_sub(first)?).ok()?;
                (at < len).then_some(at)
            };
            let empty = BlockRows {
                hash: H256::zero(),
                record: Record::Missing,
                at: [0; 3],
            };
            let mut chain = vec![empty; len];
            for (row, entry) in (0..).zip(rows_of(2)?) {
                let (key, entry) = entry?;
                if let Some(at) = at_of(&key)
                    && let SstEntry::Inline(value) = entry
                    && let Some(hash) = hash_of_key(&value)
                {
                    chain[at].hash = hash;
                    chain[at].at[2] = row;
                }
            }
            // Both tables are in the order of the hashes.
            let mut numbers = (0..).zip(rows_of(1)?);
            let mut number = numbers.next();
            for (row, entry) in (0..).zip(rows_of(0)?) {
                let (key, entry) = entry?;
                while let Some((_, Ok((other, _)))) = &number
                    && *other < key
                {
                    number = numbers.next();
                }
                let (number_row, value) = match number.take() {
                    Some((_, Err(err))) => return Err(err),
                    Some((at, Ok((other, SstEntry::Inline(value))))) if other == key => (at, value),
                    other => {
                        number = other;
                        continue;
                    }
                };
                number = numbers.next();
                let Some(at) =
                    at_of(&value).filter(|at| hash_of_key(&key) == Some(chain[*at].hash))
                else {
                    continue;
                };
                let record = match entry {
                    SstEntry::Segment(record)
                        if record.len as usize <= header_archive::MAX_HEADER =>
                    {
                        Record::Segment(record)
                    }
                    // Short values in the tables look the same. Only the archived header has this hash.
                    SstEntry::Inline(header)
                        if archive_of(first + at as u64).is_some()
                            && keccak_hash(&header) == chain[at].hash.0 =>
                    {
                        Record::Archived
                    }
                    _ => continue,
                };
                chain[at].record = record;
                chain[at].at[0] = row;
                chain[at].at[1] = number_row;
            }
            let start = chain
                .iter()
                .rposition(|block| matches!(block.record, Record::Missing))
                .map_or(0, |at| at + 1);
            // All rows of an absorbed archive have to go into the new one, as no other file can hold
            // its headers.
            for (at, block) in chain.iter().enumerate() {
                let number = first + at as u64;
                if let Some(archive) = archive_of(number)
                    && (at < start || archive.hash_of(number)? != Some(block.hash))
                {
                    return Ok(None);
                }
            }
            if start < len {
                let blocks = &chain[start..];
                let sst_id = *next_sst_id;
                *next_sst_id = sst_id
                    .checked_add(1)
                    .ok_or_else(|| StoreError::Custom("SST id overflow".to_string()))?;
                let name = sst_filename(sst_id);
                let file = self.history_dir.create_new_rw(&name)?;
                names.push(name);
                let from = first + start as u64;
                let read = |at: usize| {
                    if stop.load(Ordering::Relaxed) {
                        return Err(StoreError::Custom("archiving headers was stopped".into()));
                    }
                    let missing = || StoreError::Custom("a header is missing".to_string());
                    match blocks[at].record {
                        Record::Segment(record) => {
                            Ok(self.segments.read_value(record, false)?.to_vec())
                        }
                        Record::Archived => archive_of(from + at as u64)
                            .ok_or_else(missing)?
                            .header_of(from + at as u64)?
                            .ok_or_else(missing),
                        Record::Missing => Err(missing()),
                    }
                };
                let hashes: Vec<H256> = blocks.iter().map(|block| block.hash).collect();
                let (metas, identity) = header_archive::write(file, sst_id, from, &hashes, read)?;
                files.push((metas[0].clone(), identity));
                for (runs, meta) in new_runs.iter_mut().zip(metas) {
                    runs.push(Arc::new(SstRun::archive(meta)));
                }
                for block in blocks {
                    for (rows, at) in archived.iter_mut().zip(block.at) {
                        rows.insert(at);
                    }
                }
                count += blocks.len();
            }
            if start > 0 {
                break;
            }
            left.end = first;
        }
        if count == 0 {
            return Ok(None);
        }

        // What the archives do not have stays in one run before them.
        for (table, (_, id)) in Table::ALL.into_iter().enumerate() {
            let archived = &archived[table];
            let kept = (0..)
                .zip(rows_of(table)?)
                .filter(|(at, row)| row.is_err() || !archived.contains(*at))
                .map(|(_, row)| row);
            let written = write_chunked_ssts(
                &self.history_dir,
                id,
                next_sst_id,
                kept,
                self.sst_target_file_bytes,
            )?;
            names.extend(written.names);
            files.extend(written.files.iter().cloned());
            if !written.files.is_empty() {
                let rows = written.files.iter().map(|(file, _)| file.entry_count).sum();
                let run = SstRun {
                    level: level_for_rows(rows, self.sst_flush_threshold_entries as u64),
                    files: written
                        .files
                        .into_iter()
                        .map(|(file, _)| Arc::new(file))
                        .collect(),
                    seg_extents: written.seg_extents,
                    ..SstRun::default()
                };
                new_runs[table].insert(0, Arc::new(run));
            }
        }
        self.history_dir.fsync_dir()?;
        let mut new_runs = new_runs.into_iter();
        let replaced = sources.map(|(old, stay)| {
            let mut new = new_runs.next().unwrap_or_default();
            new.extend(stay.iter().cloned());
            let old = old.into_iter().chain(stay.iter().cloned()).collect();
            (old, new)
        });
        Ok(Some(HeaderArchives {
            replaced,
            files,
            blocks: count,
            may_be_published: AtomicBool::new(false),
        }))
    }

    #[cfg(test)]
    fn archive_stage(&self, stage: ArchiveStage) -> Result<(), StoreError> {
        self.archive_hook.get().map_or(Ok(()), |hook| hook(stage))
    }

    fn lock_writer(&self) -> Result<std::sync::MutexGuard<'_, WriterState>, StoreError> {
        let writer = self.writer.lock();
        writer.map_err(|_| StoreError::Custom("chain history writer lock poisoned".to_string()))
    }

    /// Removes the dead files that no reader can use, and does not hold up writers meanwhile. Returns
    /// whether some are left for a later call.
    fn remove_dead_files(&self) -> Result<bool, StoreError> {
        let mut writer = self.lock_writer()?;
        writer.check_not_poisoned()?;
        // What a crash left behind, or an error. Otherwise the next flush looks for it.
        if writer.search_for_dead && writer.manifest_clean {
            let index = self.index.read();
            let index = index
                .map_err(|_| StoreError::Custom("chain history read lock poisoned".to_string()))?
                .clone();
            self.search_for_dead_files(&index, &mut writer)?;
        }
        while let Some(files) = self.take_removable(&mut writer, true) {
            let known = KnownFiles::of(&files, &writer);
            drop(writer);
            let removed = self
                .remove_files(&files, &known)
                .and_then(|()| self.history_dir.fsync_dir());
            writer = self.lock_writer()?;
            self.finish_removal(files, removed, &mut writer)?;
        }
        Ok(writer.has_dead_files())
    }

    /// Finds the files that nothing names any more, and removes what no reader can use. The manifest on
    /// disk has to be the one of `snapshot`.
    fn reclaim_dead_files(
        &self,
        snapshot: &IndexState,
        writer: &mut WriterState,
    ) -> Result<(), StoreError> {
        self.search_for_dead_files(snapshot, writer)?;
        while let Some(files) = self.take_removable(writer, !writer.dead.are_removed_elsewhere) {
            let removed = self.remove_files(&files, &KnownFiles::of(&files, writer));
            self.finish_removal(files, removed, writer)?;
        }
        Ok(())
    }

    /// An error leaves it to the next flush, or to [`Self::remove_dead_files`], to search again. The
    /// manifest on disk has to be the one of `snapshot`.
    fn search_for_dead_files(
        &self,
        snapshot: &IndexState,
        writer: &mut WriterState,
    ) -> Result<(), StoreError> {
        writer.search_for_dead = true;
        self.find_dead_files(snapshot, writer)?;
        self.remove_old_wals(writer)?;
        writer.search_for_dead = false;
        Ok(())
    }

    fn find_dead_files(
        &self,
        snapshot: &IndexState,
        writer: &mut WriterState,
    ) -> Result<(), StoreError> {
        let segments = self.history_dir.list_segment_files()?;
        let ssts = self.history_dir.list_sst_files()?;
        let named_segments = collect_referenced_segments(snapshot);
        let named_ssts = collect_referenced_ssts(snapshot);
        let unpublished = self.unpublished.lock().unwrap_or_else(|e| e.into_inner());
        let dead = &writer.dead;
        let is_known = |known: &dyn Fn(&DeadFiles) -> bool| {
            known(&dead.first) || dead.going.as_ref().is_some_and(known)
        };
        let mut found = DeadFiles::default();
        for (id, _) in segments {
            if id < writer.active_seg_id
                && !named_segments.contains(&id)
                && !is_known(&|files| files.segments.contains(&id))
            {
                found.bytes += writer
                    .known_seg_identities
                    .get(&id)
                    .map_or(0, |file| file.1);
                found.segments.insert(id);
            }
        }
        for (id, _) in ssts {
            if !named_ssts.contains_key(&id)
                && !unpublished.as_ref().is_some_and(|ids| ids.contains(&id))
                && !is_known(&|files| files.ssts.contains(&id))
            {
                found.bytes += writer
                    .known_sst_identities
                    .get(&id)
                    .map_or(0, |file| file.1);
                found.ssts.insert(id);
            }
        }
        drop(unpublished);
        // What was here before is dead still, so it is in what was found.
        writer.dead.next = found;
        Ok(())
    }

    /// Superseded logs that an earlier error left behind.
    fn remove_old_wals(&self, writer: &WriterState) -> Result<(), StoreError> {
        for (id, name) in self.history_dir.list_wal_files()? {
            if id < writer.active_wal_id {
                let _ = self.history_dir.remove_owned_temp_file_if_present(&name)?;
            }
        }
        Ok(())
    }

    /// The oldest batch, if no reader can use its files. Whoever takes it has to remove them and to call
    /// [`Self::finish_removal`]. Without `any_size` a large one stays.
    fn take_removable(&self, writer: &mut WriterState, any_size: bool) -> Option<DeadFiles> {
        let dead = &mut writer.dead;
        if dead.going.is_some() {
            return None;
        }
        if dead.first.is_empty() {
            dead.first = std::mem::take(&mut dead.next);
        }
        if dead.first.is_empty() || !self.readers.earlier_are_done() {
            return None;
        }
        if !dead.first.parted {
            self.readers.part();
            dead.first.parted = true;
            if !self.readers.earlier_are_done() {
                return None;
            }
        }
        if !any_size && dead.first.bytes > MAX_REMOVED_BY_WRITER {
            return None;
        }
        let files = std::mem::take(&mut dead.first);
        dead.going = Some(DeadFiles {
            segments: files.segments.clone(),
            ssts: files.ssts.clone(),
            ..DeadFiles::default()
        });
        Some(files)
    }

    fn finish_removal(
        &self,
        files: DeadFiles,
        removed: Result<(), StoreError>,
        writer: &mut WriterState,
    ) -> Result<(), StoreError> {
        writer.dead.going = None;
        match &removed {
            Ok(()) => {
                for id in &files.segments {
                    writer.known_seg_identities.remove(id);
                }
                for id in &files.ssts {
                    writer.known_sst_identities.remove(id);
                }
            }
            // For the next call. Nothing took the place of this batch while it was going.
            Err(_) => writer.dead.first = files,
        }
        removed
    }

    /// Needs no lock: nothing names these files, and no reader is left that could open one.
    fn remove_files(&self, files: &DeadFiles, known: &KnownFiles) -> Result<(), StoreError> {
        for (id, name) in self.history_dir.list_segment_files()? {
            if files.segments.contains(&id) {
                let file = self.open_dead_file(&name, known.segments.get(&id).copied())?;
                self.segments.evict_segment(id);
                self.history_dir.remove_file_if_present(&name)?;
                drop(file);
            }
        }
        for (id, name) in self.history_dir.list_sst_files()? {
            if files.ssts.contains(&id) {
                let file = self.open_dead_file(&name, known.ssts.get(&id).copied())?;
                self.ssts.evict_sst(id);
                self.history_dir.remove_file_if_present(&name)?;
                drop(file);
            }
        }
        Ok(())
    }

    /// Makes sure that a file is the one that is meant, that no other process uses it, and that it is no
    /// file of bytecode.
    fn open_dead_file(&self, name: &str, known: Option<(u64, u64)>) -> Result<File, StoreError> {
        let shown = self.history_dir.entry_display(name);
        let failed = |what: &str, err: &dyn std::fmt::Display| {
            StoreError::Custom(format!("{what} {} before reclaim: {err}", shown.display()))
        };
        let mut file = self
            .history_dir
            .open_ro_nofollow_regular(name, false, known)?;
        #[cfg(unix)]
        {
            use rustix::fs::{FlockOperation, flock};
            flock(&file, FlockOperation::NonBlockingLockExclusive)
                .map_err(|e| failed("refusing to reclaim: failed locking", &e))?;
        }
        let len = file
            .metadata()
            .map_err(|e| failed("failed fstat", &e))?
            .len();
        if len >= 8 {
            let mut magic = [0u8; 8];
            file.read_exact(&mut magic)
                .map_err(|e| failed("failed reading header of", &e))?;
            if &magic == b"EDBCODE1" {
                return Err(StoreError::Custom(format!(
                    "refusing to reclaim {} containing primary EDBCODE1 slab data",
                    shown.display()
                )));
            }
        }
        Ok(file)
    }
}

/// The inodes of dead files, if they are known.
struct KnownFiles {
    segments: FxHashMap<u32, (u64, u64)>,
    ssts: FxHashMap<u64, (u64, u64)>,
}

impl KnownFiles {
    fn of(files: &DeadFiles, writer: &WriterState) -> Self {
        let segment = |id: &u32| Some((*id, writer.known_seg_identities.get(id)?.0?));
        let sst = |id: &u64| Some((*id, writer.known_sst_identities.get(id)?.0?));
        Self {
            segments: files.segments.iter().filter_map(segment).collect(),
            ssts: files.ssts.iter().filter_map(sst).collect(),
        }
    }
}

impl EthrexDbChainHistory {
    /// Act while headers are archived. Can be set once.
    #[cfg(test)]
    pub(super) fn on_archive(&self, hook: ArchiveHook) {
        assert!(self.inner.archive_hook.set(hook).is_ok());
    }

    #[cfg(test)]
    pub(super) fn sst_files_in_use(&self) -> usize {
        collect_referenced_ssts(&self.inner.index.read().unwrap()).len()
    }

    /// The number after the one of the last block in a header archive.
    pub(super) fn headers_archived_to(&self) -> Result<u64, StoreError> {
        self.read_view()?.archived_headers_end()
    }

    /// Move the headers of canonical blocks below `end` and their entries by number and hash to
    /// compact files. Returns how many blocks went into new files. Older versions cannot open the
    /// history then.
    ///
    /// Reads and writes go on meanwhile. The new files are written from a view, and one manifest,
    /// published like any other, puts them in the place of the old ones. A crash before it leaves
    /// files that nothing names, which go at the next start. `stop` ends it early, without a change.
    pub(crate) fn archive_headers_with(
        &self,
        end: u64,
        options: ArchiveOptions,
        stop: &AtomicBool,
    ) -> Result<usize, StoreError> {
        let inner = &self.inner;
        let lock = || {
            inner
                .writer
                .lock()
                .map_err(|_| StoreError::Custom("chain history writer lock poisoned".to_string()))
        };
        let Some(_archiving) = Archiving::begin(&inner.archiving) else {
            return Ok(0);
        };
        // Whoever holds a view keeps the files that it names.
        let (view, mut next_id) = {
            let mut writer = lock()?;
            inner.compact_manifest_locked_with_force(&mut writer, true)?;
            let first_id = writer.next_sst_id;
            writer.next_sst_id = first_id
                .checked_add(ARCHIVE_IDS)
                .ok_or_else(|| StoreError::Custom("SST id overflow".to_string()))?;
            let unpublished = first_id..writer.next_sst_id;
            *inner.unpublished.lock().unwrap_or_else(|e| e.into_inner()) = Some(unpublished);
            (self.read_view()?, first_id)
        };
        let _unpublished = Unpublished(&inner.unpublished);
        #[cfg(test)]
        inner.archive_stage(ArchiveStage::ViewTaken)?;
        let ids = next_id..next_id + ARCHIVE_IDS;
        let mut names = Vec::new();
        let mut may_be_published = false;
        let archived = (|| {
            let threads = rayon::ThreadPoolBuilder::new()
                .num_threads(options.threads)
                .thread_name(|at| format!("header-archive-{at}"))
                .build()
                .map_err(|e| StoreError::Custom(format!("no threads to archive headers: {e}")))?;
            let index = &view.snapshot;
            let built = threads.install(|| {
                let window = options.window;
                inner.build_header_archives(index, end, window, stop, &mut next_id, &mut names)
            })?;
            let Some(built) = built else {
                return Ok(0);
            };
            if next_id > ids.end {
                return Err(StoreError::Custom("too many files of headers".to_string()));
            }
            #[cfg(test)]
            inner.archive_stage(ArchiveStage::Built)?;
            // Before the manifest that older releases cannot read.
            // In the directory that gets it, even if that was renamed meanwhile.
            #[cfg(unix)]
            crate::migrations::mark_compact_in(inner._lock_guard.datadir_fd(), &inner.datadir)?;
            #[cfg(not(unix))]
            crate::migrations::mark_compact(&inner.datadir)?;
            crash_point!(HeaderArchiveBeforePublish, Some(end), || format!(
                "files={}",
                names.len()
            ));
            let mut writer = lock()?;
            let published = inner.compact_manifest_evicting(&mut writer, false, Some(&built));
            may_be_published = built.may_be_published.load(Ordering::Acquire);
            Ok(if published? { built.blocks } else { 0 })
        })();
        if matches!(archived, Ok(blocks) if blocks > 0) {
            crash_point!(HeaderArchiveAfterPublish, Some(end), || format!(
                "files={}",
                names.len()
            ));
        } else {
            #[cfg(test)]
            inner.archive_stage(ArchiveStage::Failed)?;
            // No manifest has ever named the files then. Otherwise the reclaimer takes care of them.
            if !may_be_published {
                for sst_id in ids.start..next_id {
                    inner.ssts.evict_sst(sst_id);
                }
                for name in &names {
                    inner.history_dir.remove_file_if_present(name)?;
                }
            }
        }
        drop(view);
        let archived = archived?;
        if archived > 0 {
            // What somebody still reads goes in a later call.
            inner.remove_dead_files()?;
        }
        Ok(archived)
    }

    fn read_view(&self) -> Result<PureRustReadView, StoreError> {
        // Increment active snapshot count BEFORE cloning the index so concurrent compaction
        // cannot reclaim any sealed segment referenced by this snapshot.
        let group = self.inner.readers.enter();
        let snapshot = match self.inner.index.read() {
            Ok(guard) => guard.clone(),
            Err(_) => {
                self.inner.readers.leave(group);
                return Err(StoreError::Custom(
                    "chain history read lock poisoned".to_string(),
                ));
            }
        };
        Ok(PureRustReadView {
            segments: Arc::clone(&self.inner.segments),
            ssts: Arc::clone(&self.inner.ssts),
            owner: Some((Arc::clone(&self.inner), group)),
            snapshot,
        })
    }
}

impl StorageBackend for EthrexDbChainHistory {
    fn archived_headers_end(&self) -> Result<u64, StoreError> {
        self.headers_archived_to()
    }

    fn archive_headers(
        &self,
        end: u64,
        stop: &std::sync::atomic::AtomicBool,
    ) -> Result<usize, StoreError> {
        self.archive_headers_with(end, ArchiveOptions::default(), stop)
    }

    fn remove_replaced_files(&self) -> Result<bool, StoreError> {
        let inner = &self.inner;
        inner.lock_writer()?.dead.are_removed_elsewhere = true;
        inner.remove_dead_files()
    }

    fn db_stats(&self) -> Option<crate::api::StorageStats> {
        let (values, value_limit) = self.value_cache_stats();
        let (blocks, block_limit) = self.sst_block_cache_stats();
        Some(crate::api::StorageStats {
            block_cache_usage_bytes: values.saturating_add(blocks) as u64,
            block_cache_capacity_bytes: value_limit.saturating_add(block_limit) as u64,
        })
    }

    fn clear_table(&self, table: &'static str) -> Result<(), StoreError> {
        match route_table(table)? {
            TableRoute::EmptyNoOp => Ok(()),
            TableRoute::Stored(table_id) => {
                self.inner.commit_ops(vec![PendingOp::ClearTable(table_id)])
            }
        }
    }

    fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        Ok(Arc::new(self.read_view()?))
    }

    fn begin_snapshot_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        // `IndexState::clone()` clones only 17 `Arc<TableIndex>` pointers, giving true
        // point-in-time MVCC snapshot isolation across concurrent writes while retaining
        // exclusive datadir ownership through `Arc<PureRustHistoryInner>`.
        self.begin_read()
    }

    fn has_read_cache(&self) -> bool {
        true
    }

    fn get_pinned_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        let TableRoute::Stored(table_id) = route_table(table)? else {
            return Ok(false);
        };
        let _guard = ReaderGuard::new(&self.inner.readers);
        let tbl = {
            let idx =
                self.inner.index.read().map_err(|_| {
                    StoreError::Custom("chain history read lock poisoned".to_string())
                })?;
            Arc::clone(&idx.tables[table_id])
        };
        match tbl.lookup(key, &self.inner.ssts, true)? {
            Some(StoredEntry::Inline(bytes)) => {
                f(&bytes);
                Ok(true)
            }
            Some(StoredEntry::Segment(loc)) => {
                let bytes = self.inner.segments.read_value(loc, true)?;
                f(&bytes);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn get_pinned_no_cache_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        let TableRoute::Stored(table_id) = route_table(table)? else {
            return Ok(false);
        };
        let _guard = ReaderGuard::new(&self.inner.readers);
        let tbl = {
            let idx =
                self.inner.index.read().map_err(|_| {
                    StoreError::Custom("chain history read lock poisoned".to_string())
                })?;
            Arc::clone(&idx.tables[table_id])
        };
        match tbl.lookup(key, &self.inner.ssts, false)? {
            Some(StoredEntry::Inline(bytes)) => {
                f(&bytes);
                Ok(true)
            }
            Some(StoredEntry::Segment(loc)) => {
                let bytes = self.inner.segments.read_value(loc, false)?;
                f(&bytes);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch + 'static>, StoreError> {
        Ok(Box::new(PureRustWriteBatch {
            inner: Arc::clone(&self.inner),
            ops: Vec::new(),
            failed: None,
        }))
    }

    fn begin_locked(
        &self,
        table_name: &'static str,
    ) -> Result<Box<dyn StorageLockedView>, StoreError> {
        let route = route_table(table_name)?;
        let group = self.inner.readers.enter();
        let table_opt = match route {
            TableRoute::EmptyNoOp => None,
            TableRoute::Stored(tid) => match self.inner.index.read() {
                Ok(idx) => Some(Arc::clone(&idx.tables[tid])),
                Err(_) => {
                    self.inner.readers.leave(group);
                    return Err(StoreError::Custom(
                        "chain history read lock poisoned".to_string(),
                    ));
                }
            },
        };
        Ok(Box::new(PureRustLockedView {
            owner: Arc::clone(&self.inner),
            group,
            table: table_opt,
        }))
    }

    fn create_checkpoint(&self, path: &Path) -> Result<(), StoreError> {
        let mut writer =
            self.inner.writer.lock().map_err(|_| {
                StoreError::Custom("chain history writer lock poisoned".to_string())
            })?;
        writer.check_not_poisoned()?;
        self.inner.history_dir.check_not_tainted_here()?;

        // Validate destination and pin its ancestor directory descriptor BEFORE creating ANY
        // directory on disk: rejects non-empty existing directories (including RocksDB or
        // unrelated EthrexDB datadirs), live-datadir aliases (such as `<live>/CURRENT/checkpoint`),
        // symlinks, and parent traversal (`..`), and propagates canonicalization errors strictly.
        let forbidden: [&Path; 2] = [&self.inner.datadir, self.inner.history_dir.path()];
        #[cfg(unix)]
        let forbidden_dir_ids = {
            let datadir_st =
                rustix::fs::fstat(self.inner._lock_guard.datadir_fd()).map_err(|e| {
                    StoreError::Custom(format!(
                        "failed fstat locked datadir during checkpoint: {e}"
                    ))
                })?;
            vec![
                crate::store::unix_file_id_from_stat(&datadir_st),
                self.inner.history_dir.dir_identity()?,
            ]
        };
        let ckpt_target = crate::store::ValidatedCheckpointTarget::prepare(
            path,
            &forbidden,
            #[cfg(unix)]
            &forbidden_dir_ids,
        )?;

        // Stage the ENTIRE checkpoint root inside a private `0o700` dirfd-pinned sibling staging
        // directory. On Unix, reuse `create_staged_checkpoint_locked` so standalone checkpoints
        // acquire the exact same exclusive `flock(LOCK_EX | LOCK_NB)` on `ckpt_fd` and retain
        // verified open descriptors for EVERY file in `ckpt/chain_history/` across publication!
        let mut staging_outer =
            ckpt_target.create_staging_dir(&format!(".{CHAIN_HISTORY_SUBDIR}.ckpt"))?;

        #[cfg(unix)]
        {
            let staged = {
                let mut session = crate::backend::chain_history::CheckpointStagingSession {
                    outer: &mut staging_outer,
                };
                match self.create_staged_checkpoint_locked(&mut writer, &mut session, "ckpt") {
                    Ok(s) => s,
                    Err(err) => {
                        let _ = staging_outer.cleanup();
                        return Err(err);
                    }
                }
            };
            let expected_nested_subdir = staged
                .nested_subdir
                .as_ref()
                .map(|(name, _, id)| (*name, *id));
            let pub_res = ckpt_target.publish_inner_and_cleanup(
                staging_outer,
                "ckpt",
                staged.ckpt_id,
                expected_nested_subdir,
                &[],
                &staged.nested_files,
            );
            drop(staged);
            pub_res?;
            Ok(())
        }

        #[cfg(not(unix))]
        {
            // Compact manifest & fsync all segments so the checkpoint is a crisp, self-contained
            // snapshot with an empty WAL.
            self.inner.compact_manifest_locked(&mut writer)?;

            let compacted_index = {
                let idx = self.inner.index.read().map_err(|_| {
                    StoreError::Custom("chain history index read lock poisoned".to_string())
                })?;
                idx.clone()
            };
            let mut required_segs: BTreeMap<u32, u64> =
                collect_referenced_segment_extents(&compacted_index)?;
            let active_min = required_segs
                .entry(writer.active_seg_id)
                .or_insert(writer.active_seg_len);
            if writer.active_seg_len > *active_min {
                *active_min = writer.active_seg_len;
            }

            let staging_root = staging_outer.path().join("ckpt");
            let staging_history = staging_root.join(CHAIN_HISTORY_SUBDIR);
            let populate_res: Result<(), StoreError> = (|| {
                fs::create_dir(&staging_root).map_err(|e| {
                    StoreError::Custom(format!(
                        "failed creating checkpoint staging root {}: {e}",
                        staging_root.display()
                    ))
                })?;
                fs::create_dir(&staging_history).map_err(|e| {
                    StoreError::Custom(format!(
                        "failed creating checkpoint staging history dir {}: {e}",
                        staging_history.display()
                    ))
                })?;
                let staging_hist_dir = HistoryDirHandle::open_existing(&staging_history)?;
                let required_ssts = collect_referenced_ssts(&compacted_index);
                self.populate_checkpoint_into_hist_dir(
                    &writer,
                    &compacted_index,
                    &required_segs,
                    &required_ssts,
                    &staging_hist_dir,
                )?;
                staging_hist_dir.fsync_dir()?;
                staging_hist_dir.verify_dir_attached_in()?;
                fsync_dir(&staging_root)?;
                Ok(())
            })();

            if let Err(err) = populate_res {
                let _ = staging_outer.cleanup();
                return Err(err);
            }

            ckpt_target.publish_inner_and_cleanup(staging_outer, "ckpt")?;
            Ok(())
        }
    }

    fn flush(&self) -> Result<(), StoreError> {
        let mut writer =
            self.inner.writer.lock().map_err(|_| {
                StoreError::Custom("chain history writer lock poisoned".to_string())
            })?;
        self.inner.compact_manifest_locked(&mut writer)
    }

    fn sync_wal(&self) -> Result<(), StoreError> {
        let mut writer =
            self.inner.writer.lock().map_err(|_| {
                StoreError::Custom("chain history writer lock poisoned".to_string())
            })?;
        let snapshot = {
            let idx = self.inner.index.read().map_err(|_| {
                StoreError::Custom("chain history index read lock poisoned".to_string())
            })?;
            idx.clone()
        };
        writer.sync_segments_then_wal(&self.inner.history_dir, &self.inner._lock_guard, &snapshot)
    }

    fn flush_cancellable(&self, cancel: &std::sync::atomic::AtomicBool) -> Result<(), StoreError> {
        if cancel.load(Ordering::Acquire) {
            return Ok(());
        }
        self.flush()
    }
}

impl EthrexDbChainHistory {
    #[cfg(unix)]
    fn create_staged_checkpoint_locked(
        &self,
        writer: &mut WriterState,
        session: &mut crate::backend::chain_history::CheckpointStagingSession<'_>,
        inner_name: &str,
    ) -> Result<crate::backend::chain_history::StagedHistoryCheckpoint, StoreError> {
        use rustix::fs::{FlockOperation, Mode, OFlags, flock, fstat, fsync, openat};
        writer.check_not_poisoned()?;
        self.inner.history_dir.check_not_tainted_here()?;
        self.inner.compact_manifest_locked(writer)?;

        let compacted_index = {
            let idx = self.inner.index.read().map_err(|_| {
                StoreError::Custom("chain history index read lock poisoned".to_string())
            })?;
            idx.clone()
        };
        let mut required_segs: BTreeMap<u32, u64> =
            collect_referenced_segment_extents(&compacted_index)?;
        let active_min = required_segs
            .entry(writer.active_seg_id)
            .or_insert(writer.active_seg_len);
        if writer.active_seg_len > *active_min {
            *active_min = writer.active_seg_len;
        }

        let ckpt_disp = session.outer.path().join(inner_name);
        let hist_disp = ckpt_disp.join(CHAIN_HISTORY_SUBDIR);

        // Create empty verified `inner_name` and `inner_name/chain_history` subdirectories via
        // `PrivateStagingDir` (verifying emptiness AND registering ownership BEFORE population so
        // any subsequent population error cleans up every directory and hard link cleanly!), and
        // acquire an exclusive directory `flock` on `ckpt_fd` so no concurrent writer can open the
        // staged checkpoint while metadata rebinding runs!
        let ckpt_fd = session.outer.create_owned_subdir(inner_name)?;
        flock(&ckpt_fd, FlockOperation::NonBlockingLockExclusive).map_err(|e| {
            StoreError::Custom(format!(
                "failed locking staged checkpoint root {}: {e}",
                ckpt_disp.display()
            ))
        })?;
        let ckpt_st = fstat(&ckpt_fd).map_err(|e| {
            StoreError::Custom(format!(
                "failed fstat staged checkpoint root {}: {e}",
                ckpt_disp.display()
            ))
        })?;
        let ckpt_id = crate::store::unix_file_id_from_stat(&ckpt_st);

        let hist_fd =
            session
                .outer
                .create_owned_subdir_in(&ckpt_fd, &hist_disp, CHAIN_HISTORY_SUBDIR)?;
        let hist_st = fstat(&hist_fd).map_err(|e| {
            StoreError::Custom(format!(
                "failed fstat staged checkpoint history dir {}: {e}",
                hist_disp.display()
            ))
        })?;
        let hist_id = crate::store::unix_file_id_from_stat(&hist_st);
        let hist_fd_for_handle = openat(
            &hist_fd,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| {
            StoreError::Custom(format!(
                "failed duplicating staged checkpoint history fd {}: {e}",
                hist_disp.display()
            ))
        })?;
        let staging_hist_dir = HistoryDirHandle::from_owned_fd(hist_disp, hist_fd_for_handle);

        let required_ssts = collect_referenced_ssts(&compacted_index);
        let verified_info = self.populate_checkpoint_into_hist_dir(
            writer,
            &compacted_index,
            &required_segs,
            &required_ssts,
            &staging_hist_dir,
            &mut |file_id| session.outer.register_owned_file_id(file_id),
        )?;
        let nested_files = staging_hist_dir.collect_verified_checkpoint_files(
            &required_segs,
            &required_ssts,
            writer.active_seg_id,
            writer.active_wal_id,
            &verified_info,
        )?;
        for ef in &nested_files {
            session.outer.register_owned_file_id(ef.id);
        }
        staging_hist_dir.fsync_dir()?;
        staging_hist_dir.verify_dir_attached_in(&ckpt_fd)?;
        fsync(&ckpt_fd).map_err(|e| {
            StoreError::Custom(format!(
                "failed fsyncing staged checkpoint root {}: {e}",
                ckpt_disp.display()
            ))
        })?;

        Ok(crate::backend::chain_history::StagedHistoryCheckpoint {
            ckpt_fd,
            ckpt_id,
            nested_subdir: Some((CHAIN_HISTORY_SUBDIR, hist_fd, hist_id)),
            nested_files,
        })
    }

    fn populate_checkpoint_into_hist_dir(
        &self,
        writer: &WriterState,
        compacted_index: &IndexState,
        required_segs: &BTreeMap<u32, u64>,
        required_ssts: &BTreeMap<u64, Arc<SstMeta>>,
        staging_hist_dir: &HistoryDirHandle,
        #[cfg(unix)] register_owned: &mut dyn FnMut((u64, u64)),
    ) -> Result<RecoveryInfo, StoreError> {
        #[cfg(unix)]
        fn record_owned_file(
            f: &File,
            reg: &mut dyn FnMut((u64, u64)),
            label: &str,
        ) -> Result<(), StoreError> {
            use std::os::unix::fs::MetadataExt;
            let m = f.metadata().map_err(|e| {
                StoreError::Custom(format!(
                    "failed fstat newly created checkpoint file {label} for ownership tracking: {e}"
                ))
            })?;
            reg((m.dev(), m.ino()));
            Ok(())
        }
        // Copy `format.id`, `durable.bin`, and `manifest.bin` strictly between pinned
        // `HistoryDirHandle` descriptors (`openat(O_NOFOLLOW)` -> `openat(O_CREAT|O_EXCL)`).
        for meta_name in [FORMAT_ID_FILENAME, DURABLE_MARK_FILENAME, "manifest.bin"] {
            let mut reader = self
                .inner
                .history_dir
                .open_ro_nofollow_regular(meta_name, true, None)?;
            let mut dst_file = staging_hist_dir.create_new_rw(meta_name)?;
            #[cfg(unix)]
            record_owned_file(&dst_file, register_owned, meta_name)?;
            io::copy(&mut reader, &mut dst_file).map_err(|e| {
                StoreError::Custom(format!(
                    "failed copying {} -> {}: {e}",
                    self.inner.history_dir.entry_display(meta_name).display(),
                    staging_hist_dir.entry_display(meta_name).display()
                ))
            })?;
            dst_file.sync_all().map_err(|e| {
                StoreError::Custom(format!(
                    "failed fsyncing checkpoint file {}: {e}",
                    staging_hist_dir.entry_display(meta_name).display()
                ))
            })?;
        }

        // Verify & copy/link EVERY required segment explicitly via pinned descriptors!
        for (&seg_id, &min_len) in required_segs {
            let seg_name = segment_filename(seg_id);
            if seg_id == writer.active_seg_id {
                let active_file_len = writer
                    .active_seg_file
                    .metadata()
                    .map_err(|e| {
                        StoreError::Custom(format!(
                            "failed fstat active segment {seg_name} during checkpoint: {e}"
                        ))
                    })?
                    .len();
                if active_file_len < writer.active_seg_len || writer.active_seg_len < min_len {
                    return Err(StoreError::Custom(format!(
                        "corrupt active segment {seg_name} during checkpoint: file_len={active_file_len}, active_seg_len={}, required_min={min_len}",
                        writer.active_seg_len
                    )));
                }
                let dst_file = staging_hist_dir.create_new_rw(&seg_name)?;
                #[cfg(unix)]
                record_owned_file(&dst_file, register_owned, &seg_name)?;
                copy_fd_prefix_into_file_and_fsync(
                    &writer.active_seg_file,
                    &seg_name,
                    dst_file,
                    &staging_hist_dir.entry_display(&seg_name),
                    writer.active_seg_len,
                )?;
            } else if seg_id < writer.active_seg_id {
                let expected_id = writer
                    .known_seg_identities
                    .get(&seg_id)
                    .and_then(|(id, _)| *id);
                let src_fd = self.inner.history_dir.open_ro_nofollow_regular(
                    &seg_name,
                    false,
                    expected_id,
                )?;
                let src_meta = src_fd.metadata().map_err(|e| {
                    StoreError::Custom(format!(
                        "failed fstat sealed segment {} during checkpoint: {e}",
                        self.inner.history_dir.entry_display(&seg_name).display()
                    ))
                })?;
                if src_meta.len() < min_len {
                    return Err(StoreError::Custom(format!(
                        "corrupt sealed segment {} during checkpoint: length {} < required {min_len}",
                        self.inner.history_dir.entry_display(&seg_name).display(),
                        src_meta.len()
                    )));
                }
                #[cfg(unix)]
                let src_id = {
                    use std::os::unix::fs::MetadataExt;
                    Some((src_meta.dev(), src_meta.ino()))
                };
                #[cfg(not(unix))]
                let src_id = None;
                let linked = self.inner.history_dir.try_hard_link_to(
                    &seg_name,
                    staging_hist_dir,
                    &seg_name,
                    src_id,
                )?;
                if linked {
                    #[cfg(unix)]
                    if let Some(id) = src_id {
                        register_owned(id);
                    }
                } else {
                    let dst_file = staging_hist_dir.create_new_rw(&seg_name)?;
                    #[cfg(unix)]
                    record_owned_file(&dst_file, register_owned, &seg_name)?;
                    copy_fd_prefix_into_file_and_fsync(
                        &src_fd,
                        &self
                            .inner
                            .history_dir
                            .entry_display(&seg_name)
                            .display()
                            .to_string(),
                        dst_file,
                        &staging_hist_dir.entry_display(&seg_name),
                        src_meta.len(),
                    )?;
                }
            } else {
                return Err(StoreError::Custom(format!(
                    "corrupt manifest references segment {seg_name} > active_seg_id {}",
                    writer.active_seg_id
                )));
            }
        }

        // Verify & hard-link/copy EVERY required immutable `idx-NNNNNN.sst` explicitly via
        // pinned descriptors!
        for (&sst_id, sst_meta) in required_ssts {
            let sname = sst_filename(sst_id);
            let expected_id = writer
                .known_sst_identities
                .get(&sst_id)
                .and_then(|(id, _)| *id);
            let src_fd =
                self.inner
                    .history_dir
                    .open_ro_nofollow_regular(&sname, false, expected_id)?;
            let src_meta = src_fd.metadata().map_err(|e| {
                StoreError::Custom(format!(
                    "failed fstat SST {} during checkpoint: {e}",
                    self.inner.history_dir.entry_display(&sname).display()
                ))
            })?;
            if src_meta.len() != sst_meta.file_len {
                return Err(StoreError::Custom(format!(
                    "corrupt SST {} during checkpoint: length {} != expected {}",
                    self.inner.history_dir.entry_display(&sname).display(),
                    src_meta.len(),
                    sst_meta.file_len
                )));
            }
            #[cfg(unix)]
            let src_id = {
                use std::os::unix::fs::MetadataExt;
                Some((src_meta.dev(), src_meta.ino()))
            };
            #[cfg(not(unix))]
            let src_id = None;
            let linked = self.inner.history_dir.try_hard_link_to(
                &sname,
                staging_hist_dir,
                &sname,
                src_id,
            )?;
            if linked {
                #[cfg(unix)]
                if let Some(id) = src_id {
                    register_owned(id);
                }
            } else {
                let dst_file = staging_hist_dir.create_new_rw(&sname)?;
                #[cfg(unix)]
                record_owned_file(&dst_file, register_owned, &sname)?;
                copy_fd_prefix_into_file_and_fsync(
                    &src_fd,
                    &self
                        .inner
                        .history_dir
                        .entry_display(&sname)
                        .display()
                        .to_string(),
                    dst_file,
                    &staging_hist_dir.entry_display(&sname),
                    src_meta.len(),
                )?;
            }
        }

        let wal_name = wal_filename(writer.active_wal_id);
        let f = staging_hist_dir.create_new_rw(&wal_name)?;
        #[cfg(unix)]
        record_owned_file(&f, register_owned, &wal_name)?;
        f.sync_all().map_err(|e| {
            StoreError::Custom(format!(
                "failed to fsync checkpoint WAL {}: {e}",
                staging_hist_dir.entry_display(&wal_name).display()
            ))
        })?;

        // Validate complete staged metadata (`format.id`, `manifest.bin`, `durable.bin`,
        // WAL chain, exact index match) AND verify EVERY indexed cold segment record's magic,
        // length, and CRC32C strictly via `staging_hist_dir` BEFORE publishing, returning the
        // exact validated file identities!
        verify_staged_checkpoint_integrity(
            staging_hist_dir,
            compacted_index,
            writer.active_wal_id,
            writer.next_seq,
            writer.active_seg_id,
        )
    }

    /// Existing-only descriptor-pinned metadata rebinding for a staged or finalized checkpoint
    /// `chain_history/` directory. Never creates a fresh database or traverses an unverified path.
    fn rebind_checkpoint_metadata_in_hist_dir(
        hist_dir: &HistoryDirHandle,
        #[cfg(unix)] parent_ckpt_fd: Option<&rustix::fd::OwnedFd>,
        table: &'static str,
        key: &[u8],
        value: &[u8],
        #[cfg(unix)] mut on_created: Option<&mut dyn FnMut((u64, u64))>,
    ) -> Result<RebindCheckpointResult, StoreError> {
        let TableRoute::Stored(table_id) = route_table(table)? else {
            return Err(StoreError::Custom(format!(
                "unsupported table '{table}' in EthrexDbChainHistory::rebind_checkpoint_metadata"
            )));
        };
        if u32::try_from(key.len()).is_err() {
            return Err(StoreError::Custom(format!(
                "checkpoint metadata key exceeds u32::MAX ({})",
                key.len()
            )));
        }
        if value.len() > INLINE_VALUE_THRESHOLD {
            return Err(StoreError::Custom(format!(
                "checkpoint metadata value exceeds inline threshold ({} > {INLINE_VALUE_THRESHOLD})",
                value.len()
            )));
        }
        #[cfg(unix)]
        if let Some(pfd) = parent_ckpt_fd {
            hist_dir.verify_dir_attached_in(pfd)?;
        }
        let (mut index, recovery) = load_and_recover_state(hist_dir, false)?;
        // Fsync and verify EVERY segment referenced by replayed WAL frames BEFORE publishing the
        // rebound manifest or deleting previous WALs so rebinding can never promote non-durable
        // segment bytes into a durable manifest!
        let mut replayed_segs: Vec<u32> = recovery.replayed_segments.iter().copied().collect();
        replayed_segs.sort_unstable();
        for seg_id in replayed_segs {
            let (exp_id, min_len) =
                recovery
                    .seg_identities
                    .get(&seg_id)
                    .copied()
                    .ok_or_else(|| {
                        StoreError::Custom(format!(
                            "missing inventoried identity for replayed segment seg-{seg_id:06}.dat during checkpoint rebind"
                        ))
                    })?;
            hist_dir.fsync_file_verified(&segment_filename(seg_id), exp_id, min_len)?;
        }
        // Under exclusive checkpoint ownership, clean up any abandoned preparation artifacts from
        // an interrupted prior metadata rebind (`wal-(N+1).log`, `manifest.bin.tmp`,
        // `durable.bin.tmp`) after fsyncing the observed directory generation so retrying rebind
        // always succeeds cleanly!
        let mut cleaned_stale = false;
        if !recovery.uncommitted_prepared_wals.is_empty()
            || hist_dir.entry_exists("manifest.bin.tmp")?
            || hist_dir.entry_exists("durable.bin.tmp")?
        {
            hist_dir.fsync_dir()?;
            for prep_name in &recovery.uncommitted_prepared_wals {
                if hist_dir.remove_owned_temp_file_if_present(prep_name)? {
                    cleaned_stale = true;
                }
            }
            for tmp_name in ["manifest.bin.tmp", "durable.bin.tmp"] {
                if hist_dir.remove_owned_temp_file_if_present(tmp_name)? {
                    cleaned_stale = true;
                }
            }
        }
        if cleaned_stale {
            hist_dir.fsync_dir()?;
        }
        let next_wal_id = recovery
            .active_wal_id
            .checked_add(1)
            .ok_or_else(|| StoreError::Custom("checkpoint WAL id overflow".to_string()))?;
        let next_seq = recovery
            .next_seq
            .checked_add(1)
            .ok_or_else(|| StoreError::Custom("checkpoint WAL seq overflow".to_string()))?;

        // Apply the single inline metadata entry directly to the recovered index.
        apply_wal_ops(
            &mut index,
            vec![WalOp::PutInline {
                table_id,
                key: key.into(),
                value: value.into(),
            }],
        );

        let new_wal_name = wal_filename(next_wal_id);
        let new_wal_file = hist_dir.create_new_rw(&new_wal_name)?;
        #[cfg(unix)]
        let new_wal_id = {
            use std::os::unix::fs::MetadataExt;
            let m = new_wal_file.metadata().map_err(|e| {
                StoreError::Custom(format!(
                    "failed fstat rebound checkpoint WAL {}: {e}",
                    hist_dir.entry_display(&new_wal_name).display()
                ))
            })?;
            let id = (m.dev(), m.ino());
            if let Some(ref mut cb) = on_created {
                cb(id);
            }
            Some(id)
        };
        #[cfg(not(unix))]
        let new_wal_id = None;
        new_wal_file.sync_all().map_err(|e| {
            StoreError::Custom(format!(
                "failed fsyncing rebound checkpoint WAL {}: {e}",
                hist_dir.entry_display(&new_wal_name).display()
            ))
        })?;
        hist_dir.fsync_dir()?;

        let (tmp_file, tmp_id, tmp_len) = write_manifest_streaming_in(
            hist_dir,
            "manifest.bin.tmp",
            &index,
            next_wal_id,
            next_seq,
            recovery.active_seg_id,
            recovery.next_sst_id,
            None,
            #[cfg(unix)]
            match on_created {
                Some(ref mut cb) => Some(&mut **cb),
                None => None,
            },
        )?;
        hist_dir.verify_live_file_exact_len(&new_wal_name, new_wal_id, 0, true)?;
        let published_manifest_identity = hist_dir.publish_verified_temp_file(
            "manifest.bin.tmp",
            "manifest.bin",
            tmp_file,
            tmp_id,
            tmp_len,
            #[cfg(unix)]
            parent_ckpt_fd,
            None,
        )?;
        let published_durable_identity = write_durable_mark_atomic(
            hist_dir,
            DurableMark {
                wal_id: next_wal_id,
                durable_len: 0,
                durable_seq: next_seq,
            },
            #[cfg(unix)]
            parent_ckpt_fd,
            None,
            #[cfg(unix)]
            match on_created {
                Some(ref mut cb) => Some(&mut **cb),
                None => None,
            },
        )?;
        for (wid, wname) in hist_dir.list_wal_files()? {
            if wid < next_wal_id {
                let _ = hist_dir.remove_owned_temp_file_if_present(&wname)?;
            }
        }
        hist_dir.fsync_dir()?;
        #[cfg(unix)]
        if let Some(pfd) = parent_ckpt_fd {
            hist_dir.verify_dir_attached_in(pfd)?;
        }
        Ok(RebindCheckpointResult {
            index,
            active_seg_id: recovery.active_seg_id,
            next_wal_id,
            manifest_identity: published_manifest_identity,
            durable_identity: published_durable_identity,
            wal_identity: new_wal_id,
        })
    }
}

struct RebindCheckpointResult {
    index: IndexState,
    active_seg_id: u32,
    next_wal_id: u64,
    manifest_identity: (Option<(u64, u64)>, u64),
    durable_identity: (Option<(u64, u64)>, u64),
    wal_identity: Option<(u64, u64)>,
}

impl ChainHistoryStore for EthrexDbChainHistory {
    fn open_archival_sidecar(dir: &Path, block_cache_size: usize) -> Result<Self, StoreError> {
        Self::open(dir, block_cache_size)
    }

    fn set_exclusive_datadir_lock(&self, lock: std::sync::Arc<dyn std::any::Any + Send + Sync>) {
        let _ = self.inner.exclusive_datadir_lock.set(lock);
    }

    fn has_legacy_state_trie(&self) -> Result<bool, StoreError> {
        Ok(false)
    }

    fn has_existing_chain_history(&self) -> Result<bool, StoreError> {
        let _guard = ReaderGuard::new(&self.inner.readers);
        let snapshot = {
            let idx =
                self.inner.index.read().map_err(|_| {
                    StoreError::Custom("chain history read lock poisoned".to_string())
                })?;
            idx.clone()
        };
        for tbl in &snapshot.tables {
            if tbl.has_live_entries(&self.inner.ssts)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn default_code_slab_enabled() -> bool {
        true
    }

    fn requires_fresh_checkpoint_dir() -> bool {
        true
    }

    #[cfg(unix)]
    fn pinned_datadir_fd(&self) -> Option<&rustix::fd::OwnedFd> {
        Some(self.inner._lock_guard.datadir_fd())
    }

    #[cfg(unix)]
    fn create_staged_checkpoint(
        &self,
        session: &mut crate::backend::chain_history::CheckpointStagingSession<'_>,
        inner_name: &str,
    ) -> Result<crate::backend::chain_history::StagedHistoryCheckpoint, StoreError> {
        let mut writer =
            self.inner.writer.lock().map_err(|_| {
                StoreError::Custom("chain history writer lock poisoned".to_string())
            })?;
        self.create_staged_checkpoint_locked(&mut writer, session, inner_name)
    }

    #[cfg(unix)]
    fn rebind_checkpoint_metadata_pinned(
        staged: &mut crate::backend::chain_history::StagedHistoryCheckpoint,
        checkpoint_dir: &Path,
        table: &'static str,
        key: &[u8],
        value: &[u8],
        register_owned_file: &mut dyn FnMut((u64, u64)),
    ) -> Result<(), StoreError> {
        use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, openat, statat};
        use std::os::unix::fs::MetadataExt;
        let Some((subdir_name, ref hist_fd, expected_hist_id)) = staged.nested_subdir else {
            return Err(StoreError::Custom(format!(
                "staged checkpoint {} missing pinned chain_history descriptor for metadata rebind",
                checkpoint_dir.display()
            )));
        };
        if subdir_name != CHAIN_HISTORY_SUBDIR {
            return Err(StoreError::Custom(format!(
                "unexpected staged checkpoint nested subdir '{subdir_name}'"
            )));
        }
        let hst = fstat(hist_fd).map_err(|e| {
            StoreError::Custom(format!(
                "failed fstat pinned checkpoint history dir {}: {e}",
                checkpoint_dir.display()
            ))
        })?;
        if crate::store::unix_file_id_from_stat(&hst) != expected_hist_id {
            return Err(StoreError::Custom(format!(
                "pinned checkpoint history dir {} identity mismatch before rebind",
                checkpoint_dir.display()
            )));
        }
        // Verify EVERY originally verified checkpoint file (`format.id`, `manifest.bin`,
        // `durable.bin`, the verified empty WAL, AND every `seg-*.dat`) BEFORE consuming rebind
        // inputs, and decode the expected baseline index directly from the pinned `manifest.bin`
        // descriptor so a replacement WAL or manifest can NEVER inject changes during rebind!
        let verify_entries = |entries: &[crate::store::VerifiedPublishedFile],
                              stage: &str|
         -> Result<(), StoreError> {
            for ef in entries {
                let st = statat(hist_fd, ef.name.as_str(), AtFlags::SYMLINK_NOFOLLOW).map_err(
                    |e| {
                        StoreError::Custom(format!(
                            "verified staged checkpoint file {} missing or inaccessible {stage} metadata rebind: {e}",
                            ef.name
                        ))
                    },
                )?;
                #[allow(clippy::unnecessary_cast)]
                let nlink = st.st_nlink as u64;
                let nlink_ok = if ef.require_exclusive_nlink {
                    nlink == 1
                } else {
                    nlink >= 1
                };
                let disk_len = u64::try_from(st.st_size).unwrap_or(0);
                if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile
                    || crate::store::unix_file_id_from_stat(&st) != ef.id
                    || !nlink_ok
                    || disk_len != ef.len
                {
                    return Err(StoreError::Custom(format!(
                        "verified staged checkpoint file {} changed identity or length {stage} metadata rebind",
                        ef.name
                    )));
                }
            }
            Ok(())
        };
        verify_entries(&staged.nested_files, "before")?;

        // Extract expected baseline index directly from the pinned `manifest.bin` descriptor and
        // record the exact single verified empty WAL filename before taking `staged.nested_files`.
        let mut expected_wal_name: Option<String> = None;
        let mut expected_index_opt: Option<IndexState> = None;
        for ef in &staged.nested_files {
            if ef.name.starts_with("wal-") {
                if ef.len != 0 {
                    return Err(StoreError::Custom(format!(
                        "verified staged checkpoint WAL {} is unexpectedly non-empty ({} bytes) before metadata rebind",
                        ef.name, ef.len
                    )));
                }
                if expected_wal_name.replace(ef.name.clone()).is_some() {
                    return Err(StoreError::Custom(
                        "unexpected multiple WAL entries in staged checkpoint before metadata rebind"
                            .to_string(),
                    ));
                }
            } else if ef.name == "manifest.bin" {
                let mut mf = ef
                    ._file
                    .as_ref()
                    .ok_or_else(|| {
                        StoreError::Custom(
                            "staged checkpoint manifest.bin missing pinned descriptor".to_string(),
                        )
                    })?
                    .try_clone()
                    .map_err(|e| {
                        StoreError::Custom(format!(
                            "failed cloning pinned staged manifest.bin descriptor: {e}"
                        ))
                    })?;
                mf.seek(SeekFrom::Start(0)).map_err(|e| {
                    StoreError::Custom(format!(
                        "failed seeking pinned staged manifest.bin descriptor: {e}"
                    ))
                })?;
                let raw = read_bounded_from_file(
                    &mut mf,
                    &checkpoint_dir
                        .join(CHAIN_HISTORY_SUBDIR)
                        .join("manifest.bin"),
                    MAX_MANIFEST_FILE_BYTES,
                )?;
                let (idx, _) = decode_manifest(&raw)?;
                expected_index_opt = Some(idx);
            }
        }
        let expected_wal_name = expected_wal_name.ok_or_else(|| {
            StoreError::Custom(
                "staged checkpoint missing verified WAL entry before metadata rebind".to_string(),
            )
        })?;
        let mut expected_rebound_index = expected_index_opt.ok_or_else(|| {
            StoreError::Custom(
                "staged checkpoint missing verified manifest.bin entry before metadata rebind"
                    .to_string(),
            )
        })?;
        let TableRoute::Stored(rebind_table_id) = route_table(table)? else {
            return Err(StoreError::Custom(format!(
                "unsupported table '{table}' in EthrexDbChainHistory::rebind_checkpoint_metadata_pinned"
            )));
        };
        apply_wal_ops(
            &mut expected_rebound_index,
            vec![WalOp::PutInline {
                table_id: rebind_table_id,
                key: key.to_vec(),
                value: value.to_vec(),
            }],
        );

        let dup_fd = openat(
            hist_fd,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| {
            StoreError::Custom(format!(
                "failed duplicating pinned checkpoint history fd {}: {e}",
                checkpoint_dir.display()
            ))
        })?;
        let hist_handle =
            HistoryDirHandle::from_owned_fd(checkpoint_dir.join(CHAIN_HISTORY_SUBDIR), dup_fd);

        // Confirm NO extra/injected WAL files exist in `chain_history/` before rebinding!
        let existing_wals = hist_handle.list_wal_files()?;
        if existing_wals.len() != 1 || existing_wals[0].1 != expected_wal_name {
            return Err(StoreError::Custom(format!(
                "staged checkpoint WAL set changed before metadata rebind (expected only {expected_wal_name}, found {existing_wals:?})"
            )));
        }

        // Preserve ALL originally verified immutable/segment/SST entries (`format.id`,
        // `seg-*.dat`, and `idx-*.sst`, including the active segment's pinned open descriptor!)
        // so rebinding NEVER discards the initial record-by-record CRC verification or doubles
        // segment descriptor counts.
        let prev_nested = std::mem::take(&mut staged.nested_files);
        let mut preserved_entries: Vec<crate::store::VerifiedPublishedFile> =
            Vec::with_capacity(prev_nested.len());
        let mut preserved_seg_names: HashSet<String> = HashSet::new();
        let mut preserved_sst_names: HashSet<String> = HashSet::new();
        for entry in prev_nested {
            if entry.name == FORMAT_ID_FILENAME
                || entry.name.starts_with("seg-")
                || entry.name.starts_with("idx-")
            {
                if entry.name.starts_with("seg-") {
                    preserved_seg_names.insert(entry.name.clone());
                } else if entry.name.starts_with("idx-") {
                    preserved_sst_names.insert(entry.name.clone());
                }
                preserved_entries.push(entry);
            }
        }

        let rebind_res = Self::rebind_checkpoint_metadata_in_hist_dir(
            &hist_handle,
            Some(&staged.ckpt_fd),
            table,
            key,
            value,
            Some(register_owned_file),
        )?;
        let rebound_index = rebind_res.index;
        let active_seg_id = rebind_res.active_seg_id;
        let next_wal_id = rebind_res.next_wal_id;

        // Prove rebinding changed ONLY the single intended `(table, key, value)` metadata entry!
        for tid in 0..NUM_STORED_TABLES {
            if expected_rebound_index.tables[tid] != rebound_index.tables[tid] {
                return Err(StoreError::Custom(format!(
                    "rebound checkpoint table {tid} diverged from expected single-key metadata delta"
                )));
            }
        }

        // Confirm every segment and SST required after rebinding is still one of the originally
        // verified files, and re-verify all preserved entries AFTER rebinding!
        let mut required_segs = collect_referenced_segment_extents(&rebound_index)?;
        required_segs.entry(active_seg_id).or_insert(0);
        for &seg_id in required_segs.keys() {
            let sname = segment_filename(seg_id);
            if !preserved_seg_names.contains(&sname) {
                return Err(StoreError::Custom(format!(
                    "rebound checkpoint references unexpected unverified segment {sname}"
                )));
            }
        }
        for &sst_id in collect_referenced_ssts(&rebound_index).keys() {
            let sname = sst_filename(sst_id);
            if !preserved_sst_names.contains(&sname) {
                return Err(StoreError::Custom(format!(
                    "rebound checkpoint references unexpected unverified SST {sname}"
                )));
            }
        }
        verify_entries(&preserved_entries, "after")?;

        // Pin ONLY the 3 files intentionally rewritten by rebinding (`manifest.bin`,
        // `durable.bin`, and rotated `wal-{next_wal_id:06}.log`), verifying EVERY ONE against its
        // exact published `(dev, ino)` and exact byte length from `rebind_res`!
        let mut pin_rebound_file = |name: String,
                                    expected_id: Option<(u64, u64)>,
                                    expected_len: u64|
         -> Result<(), StoreError> {
            let f = hist_handle.open_ro_nofollow_regular(&name, true, expected_id)?;
            let meta = f.metadata().map_err(|e| {
                StoreError::Custom(format!(
                    "failed fstat rebound checkpoint file {}: {e}",
                    hist_handle.entry_display(&name).display()
                ))
            })?;
            if meta.len() != expected_len {
                return Err(StoreError::Custom(format!(
                    "rebound checkpoint file {} length diverged after publish ({} != {expected_len})",
                    hist_handle.entry_display(&name).display(),
                    meta.len()
                )));
            }
            preserved_entries.push(crate::store::VerifiedPublishedFile {
                name,
                _file: Some(f),
                id: (meta.dev(), meta.ino()),
                len: meta.len(),
                require_exclusive_nlink: true,
            });
            Ok(())
        };
        pin_rebound_file(
            "manifest.bin".to_string(),
            rebind_res.manifest_identity.0,
            rebind_res.manifest_identity.1,
        )?;
        pin_rebound_file(
            DURABLE_MARK_FILENAME.to_string(),
            rebind_res.durable_identity.0,
            rebind_res.durable_identity.1,
        )?;
        pin_rebound_file(wal_filename(next_wal_id), rebind_res.wal_identity, 0)?;
        staged.nested_files = preserved_entries;
        Ok(())
    }

    fn rebind_checkpoint_metadata(
        checkpoint_dir: &Path,
        table: &'static str,
        key: &[u8],
        value: &[u8],
    ) -> Result<(), StoreError> {
        #[cfg(not(unix))]
        {
            let _ = (checkpoint_dir, table, key, value);
            return Err(StoreError::Custom(
                "EthrexDbChainHistory::rebind_checkpoint_metadata requires a Unix platform"
                    .to_string(),
            ));
        }
        // Existing-only rebinding: verify both `checkpoint_dir` and `chain_history` already exist
        // as real non-symlink directories, pin `checkpoint_dir` via `O_NOFOLLOW | O_DIRECTORY`
        // (`acquire_process_datadir_lock_existing`) WITHOUT creating `LOCK`, verify `chain_history`
        // matches its observed identity and contains `format.id` + `manifest.bin`, and ONLY THEN
        // open/lock `<checkpoint_dir>/LOCK`!
        let pre_hdir = checkpoint_dir.join(CHAIN_HISTORY_SUBDIR);
        let pre_hmeta = fs::symlink_metadata(&pre_hdir).map_err(|e| {
            StoreError::Custom(format!(
                "refusing metadata rebind on checkpoint without existing {}: {e}",
                pre_hdir.display()
            ))
        })?;
        if pre_hmeta.file_type().is_symlink() || !pre_hmeta.file_type().is_dir() {
            return Err(StoreError::Custom(format!(
                "refusing metadata rebind on non-directory/symlink {}",
                pre_hdir.display()
            )));
        }
        #[cfg(unix)]
        let expected_hist_id = {
            use std::os::unix::fs::MetadataExt;
            (pre_hmeta.dev(), pre_hmeta.ino())
        };
        let mut process_guard =
            crate::store::acquire_process_datadir_lock_existing(checkpoint_dir)?;
        #[cfg(unix)]
        let hist_handle = {
            use rustix::fs::{AtFlags, FileType, statat};
            let st = statat(
                process_guard.dir_fd(),
                CHAIN_HISTORY_SUBDIR,
                AtFlags::SYMLINK_NOFOLLOW,
            )
            .map_err(|e| {
                StoreError::Custom(format!(
                    "refusing metadata rebind on checkpoint without existing {}: {e}",
                    checkpoint_dir.join(CHAIN_HISTORY_SUBDIR).display()
                ))
            })?;
            if FileType::from_raw_mode(st.st_mode) != FileType::Directory
                || crate::store::unix_file_id_from_stat(&st) != expected_hist_id
            {
                return Err(StoreError::Custom(format!(
                    "refusing metadata rebind on substituted or non-directory {}",
                    checkpoint_dir.join(CHAIN_HISTORY_SUBDIR).display()
                )));
            }
            let h = HistoryDirHandle::open_existing_in(
                process_guard.dir_fd(),
                &checkpoint_dir.join(CHAIN_HISTORY_SUBDIR),
                CHAIN_HISTORY_SUBDIR,
            )?;
            if h.dir_identity()? != expected_hist_id {
                return Err(StoreError::Custom(format!(
                    "checkpoint {} changed identity while opening for metadata rebind",
                    checkpoint_dir.join(CHAIN_HISTORY_SUBDIR).display()
                )));
            }
            // Perform bounded, no-follow format.id and manifest.bin CRC/header validation BEFORE
            // creating `<checkpoint_dir>/LOCK` so invalid/uninitialized directories fail closed
            // without leaving any unintended filesystem artifacts!
            let _ = verify_format_id_with_identity(&h)?;
            let (pre_manifest_raw, _, _) =
                h.read_bounded_file_with_identity("manifest.bin", true, MAX_MANIFEST_FILE_BYTES)?;
            let _ = decode_manifest(&pre_manifest_raw)?;
            h
        };
        #[cfg(not(unix))]
        let hist_handle = {
            let _ = &mut process_guard;
            return Err(StoreError::Custom(
                "EthrexDbChainHistory::rebind_checkpoint_metadata requires a Unix platform"
                    .to_string(),
            ));
        };
        let native_lock_file = process_guard.open_and_lock_native_file(checkpoint_dir)?;
        struct ExplicitFlockUnlockGuard(Option<File>);
        impl Drop for ExplicitFlockUnlockGuard {
            fn drop(&mut self) {
                #[cfg(target_os = "linux")]
                if let Some(ref f) = self.0 {
                    let _ = rustix::fs::flock(f, rustix::fs::FlockOperation::Unlock);
                }
                let _ = self.0.take();
            }
        }
        let native_lock_guard = ExplicitFlockUnlockGuard(Some(native_lock_file));
        let _ = Self::rebind_checkpoint_metadata_in_hist_dir(
            &hist_handle,
            #[cfg(unix)]
            Some(process_guard.dir_fd()),
            table,
            key,
            value,
            #[cfg(unix)]
            None,
        )?;
        drop(native_lock_guard);
        drop(process_guard);
        Ok(())
    }

    fn read_metadata_value_readonly(
        datadir: &Path,
        table: &'static str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let history_dir = datadir.join(CHAIN_HISTORY_SUBDIR);
        let history_dir_handle = match fs::symlink_metadata(&history_dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(StoreError::Custom(format!(
                        "refusing read-only metadata probe on non-directory/symlink {}",
                        history_dir.display()
                    )));
                }
                HistoryDirHandle::open_existing(&history_dir)?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(StoreError::Custom(format!(
                    "failed to stat {} during read-only metadata probe: {e}",
                    history_dir.display()
                )));
            }
        };
        let TableRoute::Stored(_) = route_table(table)? else {
            return Ok(None);
        };

        // Retry cleanly if a live writer rotates `manifest.bin` / superseded WALs mid-probe.
        // The full lookup (including any cold segment read) runs inside the fingerprint window,
        // and we ONLY return `Ok` when `before_fp == after_fp`.
        let mut out: Option<Vec<u8>> = None;
        Self::read_metadata_snapshot_readonly_inner(&history_dir_handle, &mut |get| {
            out = get(table, key)?;
            Ok(())
        })?;
        Ok(out)
    }
}

impl EthrexDbChainHistory {
    /// Evaluates `f` against a single, consistent read-only recovered `IndexState` snapshot within
    /// a single `manifest_fingerprint` retry window (zero writes, zero locks). Returns `Ok(None)`
    /// if `datadir/chain_history` does not exist.
    #[cfg(feature = "ethrexdb")]
    pub(crate) fn read_metadata_snapshot_readonly<R, F>(
        datadir: &Path,
        mut f: F,
    ) -> Result<Option<R>, StoreError>
    where
        F: FnMut(
            &mut dyn FnMut(&'static str, &[u8]) -> Result<Option<Vec<u8>>, StoreError>,
        ) -> Result<R, StoreError>,
    {
        let history_dir = datadir.join(CHAIN_HISTORY_SUBDIR);
        let history_dir_handle = match fs::symlink_metadata(&history_dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(StoreError::Custom(format!(
                        "refusing read-only snapshot probe on non-directory/symlink {}",
                        history_dir.display()
                    )));
                }
                HistoryDirHandle::open_existing(&history_dir)?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(StoreError::Custom(format!(
                    "failed to stat {} during read-only snapshot probe: {e}",
                    history_dir.display()
                )));
            }
        };
        let res = Self::read_metadata_snapshot_readonly_inner(&history_dir_handle, &mut f)?;
        Ok(Some(res))
    }

    fn read_metadata_snapshot_readonly_inner<R, F>(
        history_dir_handle: &HistoryDirHandle,
        f: &mut F,
    ) -> Result<R, StoreError>
    where
        F: FnMut(
            &mut dyn FnMut(&'static str, &[u8]) -> Result<Option<Vec<u8>>, StoreError>,
        ) -> Result<R, StoreError>,
    {
        const MAX_ROTATION_RETRIES: usize = 3;
        for _ in 0..MAX_ROTATION_RETRIES {
            let before_fp = history_dir_handle.manifest_fingerprint()?;
            let attempt_res: Result<R, StoreError> = (|| {
                let (index, _) = load_and_recover_state(history_dir_handle, false)?;
                let pool =
                    SegmentReaderPool::new(history_dir_handle.clone(), MIN_VALUE_CACHE_BYTES);
                let sst_pool =
                    SstReaderPool::new(history_dir_handle.clone(), MIN_VALUE_CACHE_BYTES);
                let mut getter =
                    |table: &'static str, key: &[u8]| -> Result<Option<Vec<u8>>, StoreError> {
                        let TableRoute::Stored(table_id) = route_table(table)? else {
                            return Ok(None);
                        };
                        match index.tables[table_id].lookup(key, &sst_pool, false)? {
                            Some(StoredEntry::Inline(bytes)) => Ok(Some(bytes.to_vec())),
                            Some(StoredEntry::Segment(loc)) => {
                                Ok(Some(pool.read_value(loc, false)?.to_vec()))
                            }
                            None => Ok(None),
                        }
                    };
                f(&mut getter)
            })();
            let after_fp = history_dir_handle.manifest_fingerprint()?;
            if before_fp != after_fp {
                continue;
            }
            return attempt_res;
        }
        Err(StoreError::Custom(format!(
            "read-only metadata snapshot probe on {} exhausted retries under concurrent manifest rotation",
            history_dir_handle.path.display()
        )))
    }
}

/// Maximum total live segment bytes for which [`inspect_pure_rust_history_readonly`] performs
/// full streaming payload CRC32C verification (256 MiB). Above this threshold, doctor performs
/// structural recovery + segment extent validation and reports `full_segment_crc_verified = false`
/// so operators know full payload checksum verification was skipped.
const MAX_READONLY_FULL_SEGMENT_CRC_BYTES: u64 = 256 * 1024 * 1024;

/// Strictly read-only health summary of a pure-Rust `EthrexDbChainHistory` (`<datadir>/chain_history/`)
/// directory, produced by [`inspect_pure_rust_history_readonly`] with zero locks and zero writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PureRustHistoryHealth {
    pub active_seg_id: u32,
    pub segment_count: usize,
    pub segment_bytes: u64,
    pub sst_count: usize,
    pub sst_bytes: u64,
    pub active_wal_id: u64,
    pub wal_count: usize,
    pub wal_bytes: u64,
    pub superseded_wal_count: usize,
    pub superseded_wal_bytes: u64,
    pub temp_file_bytes: u64,
    pub manifest_bytes: u64,
    pub total_physical_bytes: u64,
    pub durable_wal_id: u64,
    pub durable_wal_len: u64,
    pub durable_seq: u64,
    pub total_entries: usize,
    /// `true` when 100% of live indexed cold-segment records were stream-read and verified against
    /// `SEGMENT_MAGIC`, exact byte length, and CRC32C checksum. `false` when total live segment
    /// bytes exceeded `MAX_READONLY_FULL_SEGMENT_CRC_BYTES` (structural recovery + segment extents
    /// only).
    pub full_segment_crc_verified: bool,
}

/// Strictly read-only validation and health inspection of `<datadir>/chain_history/` (zero locks,
/// zero writes). Returns `Ok(None)` when `chain_history/` does not exist; returns `Err(...)` when
/// `chain_history/` is corrupt, non-directory/symlink, or fails structural or payload-CRC
/// validation.
pub fn inspect_pure_rust_history_readonly(
    datadir: &Path,
) -> Result<Option<PureRustHistoryHealth>, StoreError> {
    inspect_history(datadir, Some(MAX_READONLY_FULL_SEGMENT_CRC_BYTES))
}

/// [`inspect_pure_rust_history_readonly`] that always reads every record, however many there are.
pub fn scrub_pure_rust_history(
    datadir: &Path,
) -> Result<Option<PureRustHistoryHealth>, StoreError> {
    inspect_history(datadir, None)
}

/// [`scrub_pure_rust_history`] of a history that has to exist.
pub fn verify_pure_rust_history_readonly(
    datadir: &Path,
) -> Result<PureRustHistoryHealth, StoreError> {
    scrub_pure_rust_history(datadir)?
        .ok_or_else(|| StoreError::Custom("missing pure history".into()))
}

fn inspect_history(
    datadir: &Path,
    max_segment_bytes: Option<u64>,
) -> Result<Option<PureRustHistoryHealth>, StoreError> {
    let history_dir = datadir.join(CHAIN_HISTORY_SUBDIR);
    let history_dir_handle = match fs::symlink_metadata(&history_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(StoreError::Custom(format!(
                    "pure-Rust chain_history path {} is a symlink or non-directory",
                    history_dir.display()
                )));
            }
            HistoryDirHandle::open_existing(&history_dir)?
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(StoreError::Custom(format!(
                "failed to stat {} during read-only health check: {e}",
                history_dir.display()
            )));
        }
    };

    const MAX_ROTATION_RETRIES: usize = 3;
    for _ in 0..MAX_ROTATION_RETRIES {
        let before_fp = history_dir_handle.generation_fingerprint()?;
        let attempt: Result<PureRustHistoryHealth, StoreError> = (|| {
            // Mirror writable open's validation of optional leftover temp files (`manifest.bin.tmp`
            // and `durable.bin.tmp`) so `ethrex doctor` catches symlinked/hard-linked/EDBCODE1
            // temp entries that writable startup will refuse.
            let tmp_manifest_bytes =
                history_dir_handle.validate_optional_temp_file_readonly("manifest.bin.tmp")?;
            let tmp_durable_bytes =
                history_dir_handle.validate_optional_temp_file_readonly("durable.bin.tmp")?;
            let (index, rec) = load_and_recover_state(&history_dir_handle, false)?;
            let full_segment_crc_verified = verify_indexed_segment_records(
                &history_dir_handle,
                &index,
                &rec,
                max_segment_bytes,
                "read-only health check",
            )?;
            let segment_count = rec.seg_physical_lengths.len();
            let segment_bytes: u64 = rec
                .seg_physical_lengths
                .values()
                .copied()
                .fold(0u64, u64::saturating_add);
            let sst_count = rec.sst_physical_lengths.len();
            let sst_bytes: u64 = rec
                .sst_physical_lengths
                .values()
                .copied()
                .fold(0u64, u64::saturating_add);
            let total_physical_bytes = segment_bytes
                .saturating_add(sst_bytes)
                .saturating_add(rec.wal_bytes)
                .saturating_add(rec.superseded_wal_bytes)
                .saturating_add(tmp_manifest_bytes)
                .saturating_add(tmp_durable_bytes)
                .saturating_add(rec.manifest_identity.1)
                .saturating_add(rec.format_id_identity.1)
                .saturating_add(rec.durable_identity.1);
            let total_entries: usize = index
                .tables
                .iter()
                .map(|t| {
                    let mem_live = t
                        .mem
                        .values()
                        .filter(|e| !matches!(e, SstEntry::Tombstone))
                        .count();
                    let sst_entries: usize = t
                        .ssts()
                        .map(|s| usize::try_from(s.entry_count).unwrap_or(usize::MAX))
                        .fold(0usize, usize::saturating_add);
                    mem_live.saturating_add(sst_entries)
                })
                .fold(0usize, usize::saturating_add);
            Ok(PureRustHistoryHealth {
                active_seg_id: rec.active_seg_id,
                segment_count,
                segment_bytes,
                sst_count,
                sst_bytes,
                active_wal_id: rec.active_wal_id,
                wal_count: rec.wal_count,
                wal_bytes: rec.wal_bytes,
                superseded_wal_count: rec.superseded_wal_count,
                superseded_wal_bytes: rec.superseded_wal_bytes,
                temp_file_bytes: tmp_manifest_bytes.saturating_add(tmp_durable_bytes),
                manifest_bytes: rec.manifest_identity.1,
                total_physical_bytes,
                durable_wal_id: rec.durable_mark.wal_id,
                durable_wal_len: rec.durable_mark.durable_len,
                durable_seq: rec.durable_mark.durable_seq,
                total_entries,
                full_segment_crc_verified,
            })
        })();
        let after_fp = history_dir_handle.generation_fingerprint()?;
        if before_fp != after_fp {
            continue;
        }
        return attempt.map(Some);
    }
    Err(StoreError::Custom(format!(
        "read-only health inspection on {} exhausted retries under concurrent manifest/durable rotation",
        history_dir.display()
    )))
}

fn is_known_pure_rust_history_entry_name(name: &str) -> bool {
    matches!(
        name,
        "manifest.bin.tmp" | "durable.bin.tmp" | TAINT_FILENAME
    ) || is_pure_rust_history_snapshot_file(name)
}

/// True only for canonical, persistent file basenames in chain_history.
/// Temporary publication files must never travel with a snapshot.
pub fn is_pure_rust_history_snapshot_file(name: &str) -> bool {
    matches!(
        name,
        FORMAT_ID_FILENAME | "manifest.bin" | DURABLE_MARK_FILENAME
    ) || is_canonical_u32_name(name, "seg-", ".dat").is_some()
        || is_canonical_u64_name(name, "wal-", ".log").is_some()
        || is_canonical_u64_name(name, "idx-", ".sst").is_some()
}

fn is_known_pure_rust_init_entry_name(name: &str) -> bool {
    matches!(
        name,
        FORMAT_ID_FILENAME
            | "manifest.bin"
            | "manifest.bin.tmp"
            | DURABLE_MARK_FILENAME
            | "durable.bin.tmp"
            | "seg-000000.dat"
            | "wal-000000.log"
    )
}

/// Validates that a reserved pure-Rust history (`chain_history`), atomic transition trash
/// (`.ethrex_transition_trash_chain_history`), or initialization staging
/// (`.chain_history.init.<pid>.<seq>`) entry under `datadir` is a real non-symlinked directory
/// owned by `EthrexDbChainHistory` containing ONLY recognized pure-Rust files (regular files with
/// `nlink == 1` on Unix) and ZERO symlinks or foreign operator files.
///
/// For `.chain_history.init.*` staging roots, enforces the exact private `0o700` layout and
/// initial-file allowlist (`chain_history/{format.id, manifest.bin*, durable.bin*, seg-000000.dat,
/// wal-000000.log}`) used by startup staging cleanup.
/// Validates and optionally removes a reserved pure-Rust history directory (`chain_history`,
/// `.ethrex_transition_trash_chain_history`, or `.chain_history.init.<pid>.<seq>`) strictly
/// relative to a pinned `datadir` file descriptor (zero path re-resolution, zero symlink
/// traversal, `nlink == 1`, allowlisted filenames, `EDBCODE1` primary-slab rejection, and optional
/// non-blocking `flock` check before destructive operations).
#[cfg(unix)]
pub(crate) fn validate_or_remove_pure_rust_history_dir_at_fd(
    datadir_fd: &rustix::fd::OwnedFd,
    datadir: &Path,
    dirname: &str,
    check_active_lock: bool,
    remove_after_validate: bool,
) -> Result<(), StoreError> {
    use rustix::fs::{
        AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, flock, fstat, openat, renameat,
        statat, unlinkat,
    };
    use std::ffi::CString;

    let is_primary = dirname == CHAIN_HISTORY_SUBDIR;
    let is_trash = dirname == TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR;
    let is_init = is_init_staging_dirname(dirname);
    if !is_primary && !is_trash && !is_init {
        return Err(StoreError::Custom(format!(
            "refusing to validate non-pure-Rust directory '{dirname}' in {}",
            datadir.display()
        )));
    }
    let cname = CString::new(dirname).map_err(|_| {
        StoreError::Custom(format!(
            "invalid NUL byte in pure-Rust directory name '{dirname}'"
        ))
    })?;

    // Validate a single entry under `dir_fd`, returning its held open `File` (with exclusive
    // `flock` still held when `check_active_lock == true`) and verified `(dev, ino)` so callers
    // performing deletion can re-verify `statat` identity and `unlinkat` without EVER releasing
    // file ownership or `flock` first!
    let open_and_validate_entry = |dir_fd: &rustix::fd::OwnedFd,
                                   label: &str,
                                   child_cname: &CString,
                                   name: &str|
     -> Result<(File, (u64, u64)), StoreError> {
        let st = statat(dir_fd, child_cname, AtFlags::SYMLINK_NOFOLLOW).map_err(|e| {
            StoreError::Custom(format!(
                "failed statat {}/{label}/{name}: {e}",
                datadir.display()
            ))
        })?;
        #[allow(clippy::unnecessary_cast)]
        let nlink = st.st_nlink as u64;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err(StoreError::Custom(format!(
                "refusing pure-Rust history operation: symlink or non-regular entry {}/{label}/{name}",
                datadir.display()
            )));
        }
        // `EthrexDbChainHistory::create_checkpoint` legitimately hard-links sealed immutable
        // cold-segment files (`seg-XXXXXX.dat`, carrying 4-byte `SEGMENT_MAGIC = b"EDBH"`).
        // Allow `nlink > 1` ONLY for those sealed segments inside `chain_history` or its
        // transition trash (never in `.chain_history.init.*` staging) AND verify `SEGMENT_MAGIC`
        // after opening! Every other file strictly requires `nlink == 1`.
        let may_be_checkpointed_segment =
            !is_init && is_canonical_u32_name(name, "seg-", ".dat").is_some();
        if nlink != 1 && !may_be_checkpointed_segment {
            return Err(StoreError::Custom(format!(
                "refusing pure-Rust history operation: hard-linked file {}/{label}/{name} (nlink={nlink})",
                datadir.display()
            )));
        }
        let st_id = crate::store::unix_file_id_from_stat(&st);
        if crate::store::is_active_process_lock_inode(st_id) {
            return Err(StoreError::Custom(format!(
                "refusing pure-Rust history operation: {}/{label}/{name} aliases active process LOCK inode",
                datadir.display()
            )));
        }
        let ffd = openat(
            dir_fd,
            child_cname,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| {
            StoreError::Custom(format!(
                "failed opening {}/{label}/{name} for ownership validation: {e}",
                datadir.display()
            ))
        })?;
        let fst = fstat(&ffd).map_err(|e| {
            StoreError::Custom(format!(
                "failed fstat {}/{label}/{name}: {e}",
                datadir.display()
            ))
        })?;
        let fid = crate::store::unix_file_id_from_stat(&fst);
        let mut f = crate::store::park_fd_if_active_process_lock_inode(fid, File::from(ffd))?;
        #[allow(clippy::unnecessary_cast)]
        let fnlink = fst.st_nlink as u64;
        if FileType::from_raw_mode(fst.st_mode) != FileType::RegularFile
            || (fnlink != 1 && !may_be_checkpointed_segment)
        {
            return Err(StoreError::Custom(format!(
                "refusing pure-Rust history operation: non-regular or hard-linked file {}/{label}/{name}",
                datadir.display()
            )));
        }
        if check_active_lock {
            flock(&f, FlockOperation::NonBlockingLockExclusive).map_err(|e| {
                StoreError::Custom(format!(
                    "refusing pure-Rust history operation: actively locked file {}/{label}/{name}: {e}",
                    datadir.display()
                ))
            })?;
        }
        if fst.st_size >= 8 {
            let mut magic = [0u8; 8];
            f.read_exact(&mut magic).map_err(|e| {
                StoreError::Custom(format!(
                    "failed reading header of {}/{label}/{name}: {e}",
                    datadir.display()
                ))
            })?;
            if &magic == b"EDBCODE1" {
                return Err(StoreError::Custom(format!(
                    "refusing pure-Rust history operation: {}/{label}/{name} contains primary EDBCODE1 slab data",
                    datadir.display()
                )));
            }
            if fnlink != 1 && magic[0..4] != SEGMENT_MAGIC {
                return Err(StoreError::Custom(format!(
                    "refusing pure-Rust history operation: hard-linked segment {}/{label}/{name} does not carry pure-Rust SEGMENT_MAGIC (nlink={fnlink})",
                    datadir.display()
                )));
            }
        } else if fnlink != 1 {
            return Err(StoreError::Custom(format!(
                "refusing pure-Rust history operation: hard-linked segment {}/{label}/{name} is too small to carry SEGMENT_MAGIC (size={}, nlink={fnlink})",
                datadir.display(),
                fst.st_size
            )));
        }
        Ok((f, fid))
    };

    let validate_inner_fd = |dir_fd: &rustix::fd::OwnedFd,
                             label: &str,
                             init_only: bool|
     -> Result<Vec<(CString, String)>, StoreError> {
        let mut dir = Dir::read_from(dir_fd).map_err(|e| {
            StoreError::Custom(format!(
                "failed reading pure-Rust history dir {}/{label}: {e}",
                datadir.display()
            ))
        })?;
        let mut files = Vec::new();
        while let Some(entry_res) = dir.read() {
            let entry = entry_res.map_err(|e| {
                StoreError::Custom(format!(
                    "failed enumerating entry in {}/{label}: {e}",
                    datadir.display()
                ))
            })?;
            let bytes = entry.file_name().to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            let Ok(name) = std::str::from_utf8(bytes) else {
                return Err(StoreError::Custom(format!(
                    "refusing pure-Rust history operation: non-UTF-8 entry inside {}/{label}",
                    datadir.display()
                )));
            };
            let allowed = if init_only {
                is_known_pure_rust_init_entry_name(name)
            } else {
                is_known_pure_rust_history_entry_name(name)
            };
            if !allowed {
                return Err(StoreError::Custom(format!(
                    "refusing pure-Rust history operation: unrecognized file '{name}' inside {}/{label}",
                    datadir.display()
                )));
            }
            let child_cname = CString::new(name).map_err(|_| {
                StoreError::Custom(format!(
                    "invalid NUL byte in entry name '{name}' inside {}/{label}",
                    datadir.display()
                ))
            })?;
            let (f, _fid) = open_and_validate_entry(dir_fd, label, &child_cname, name)?;
            drop(f);
            files.push((child_cname, name.to_string()));
        }
        Ok(files)
    };

    let unlink_validated_files = |dir_fd: &rustix::fd::OwnedFd,
                                  label: &str,
                                  files: &[(CString, String)]|
     -> Result<(), StoreError> {
        for (fc, name) in files {
            // Re-validate and hold `f` + exclusive `flock` continuously across `statat` inode &
            // link-count recheck AND `unlinkat` so a concurrently substituted file can never be
            // unlinked without passing ownership/lock/EDBCODE1 validation.
            let (f, validated_id) = match open_and_validate_entry(dir_fd, label, fc, name) {
                Ok(v) => v,
                Err(_)
                    if matches!(
                        statat(dir_fd, fc, AtFlags::SYMLINK_NOFOLLOW),
                        Err(rustix::io::Errno::NOENT)
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            };
            let may_be_checkpointed_segment =
                !is_init && is_canonical_u32_name(name, "seg-", ".dat").is_some();
            let post_st = statat(dir_fd, fc, AtFlags::SYMLINK_NOFOLLOW).map_err(|e| {
                StoreError::Custom(format!(
                    "failed re-statting {}/{label}/{name} before unlink: {e}",
                    datadir.display()
                ))
            })?;
            #[allow(clippy::unnecessary_cast)]
            let post_nlink = post_st.st_nlink as u64;
            if FileType::from_raw_mode(post_st.st_mode) != FileType::RegularFile
                || crate::store::unix_file_id_from_stat(&post_st) != validated_id
                || (post_nlink != 1 && !may_be_checkpointed_segment)
            {
                return Err(StoreError::Custom(format!(
                    "refusing to unlink substituted or hard-linked file {}/{label}/{name}",
                    datadir.display()
                )));
            }
            match unlinkat(dir_fd, fc, AtFlags::empty()) {
                Ok(()) | Err(rustix::io::Errno::NOENT) => {}
                Err(e) => {
                    return Err(StoreError::Custom(format!(
                        "failed unlinking validated file in {}/{label}/{name}: {e}",
                        datadir.display()
                    )));
                }
            }
            drop(f);
        }
        Ok(())
    };

    let root_fd = match openat(
        datadir_fd,
        &cname,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) if remove_after_validate => return Ok(()),
        Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => {
            return Err(StoreError::Custom(format!(
                "reserved pure-Rust path {}/{dirname} is a symlink or non-directory; refusing operation",
                datadir.display()
            )));
        }
        Err(e) => {
            return Err(StoreError::Custom(format!(
                "failed opening reserved pure-Rust entry {}/{dirname}: {e}",
                datadir.display()
            )));
        }
    };
    let root_st = fstat(&root_fd).map_err(|e| {
        StoreError::Custom(format!(
            "failed fstat reserved pure-Rust entry {}/{dirname}: {e}",
            datadir.display()
        ))
    })?;
    let root_id = crate::store::unix_file_id_from_stat(&root_st);

    if is_primary || is_trash {
        if !remove_after_validate {
            let _ = validate_inner_fd(&root_fd, dirname, false)?;
            return Ok(());
        }
        // For live `chain_history/`, atomically detach into `.ethrex_transition_trash_chain_history`
        // via `renameat` relative to the pinned `datadir_fd`, fsync the parent directory, and
        // verify `(dev, ino)` identity before unlinking a single file!
        let (active_name, active_fd, active_id) = if is_primary {
            let trash_cname = CString::new(TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR)
                .expect("constant trash dirname");
            match statat(datadir_fd, &trash_cname, AtFlags::SYMLINK_NOFOLLOW) {
                Err(rustix::io::Errno::NOENT) => {}
                Ok(_) => {
                    return Err(StoreError::Custom(format!(
                        "cannot detach {}/{CHAIN_HISTORY_SUBDIR}: {}/{TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR} already exists",
                        datadir.display(),
                        datadir.display()
                    )));
                }
                Err(e) => {
                    return Err(StoreError::Custom(format!(
                        "failed checking transition trash before detaching {}/{CHAIN_HISTORY_SUBDIR}: {e}",
                        datadir.display()
                    )));
                }
            }
            renameat(datadir_fd, &cname, datadir_fd, &trash_cname).map_err(|e| {
                StoreError::Custom(format!(
                    "failed detaching {}/{CHAIN_HISTORY_SUBDIR} to {TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR}: {e}",
                    datadir.display()
                ))
            })?;
            rustix::fs::fsync(datadir_fd).map_err(|e| {
                StoreError::Custom(format!(
                    "failed fsyncing {} after detaching {CHAIN_HISTORY_SUBDIR}: {e}",
                    datadir.display()
                ))
            })?;
            let detached_fd = openat(
                datadir_fd,
                &trash_cname,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| {
                StoreError::Custom(format!(
                    "failed reopening detached {}/{TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR}: {e}",
                    datadir.display()
                ))
            })?;
            let detached_st = fstat(&detached_fd).map_err(|e| {
                StoreError::Custom(format!(
                    "failed fstat detached {}/{TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR}: {e}",
                    datadir.display()
                ))
            })?;
            let detached_id = crate::store::unix_file_id_from_stat(&detached_st);
            if detached_id != root_id {
                return Err(StoreError::Custom(format!(
                    "refusing to delete substituted pure-Rust history directory {}/{TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR} after detach",
                    datadir.display()
                )));
            }
            drop(root_fd);
            (trash_cname, detached_fd, detached_id)
        } else {
            (cname, root_fd, root_id)
        };

        let label = active_name.to_string_lossy().into_owned();
        let files = validate_inner_fd(&active_fd, &label, false)?;
        unlink_validated_files(&active_fd, &label, &files)?;
        let recheck = statat(datadir_fd, &active_name, AtFlags::SYMLINK_NOFOLLOW).map_err(|e| {
            StoreError::Custom(format!(
                "failed re-statting {}/{label} before rmdir: {e}",
                datadir.display()
            ))
        })?;
        if crate::store::unix_file_id_from_stat(&recheck) != active_id {
            return Err(StoreError::Custom(format!(
                "refusing to remove substituted directory {}/{label}",
                datadir.display()
            )));
        }
        drop(active_fd);
        unlinkat(datadir_fd, &active_name, AtFlags::REMOVEDIR).map_err(|e| {
            StoreError::Custom(format!(
                "failed removing pure-Rust history dir {}/{label} (unexpected contents or I/O error): {e}",
                datadir.display()
            ))
        })?;
        Ok(())
    } else {
        #[allow(clippy::unnecessary_cast)]
        let mode = (root_st.st_mode as u32) & 0o777;
        if mode != 0o700 {
            return Err(StoreError::Custom(format!(
                "refusing pure-Rust init staging operation: {}/{dirname} has non-private mode {mode:#o} (expected 0o700)",
                datadir.display()
            )));
        }
        let mut outer_dir = Dir::read_from(&root_fd).map_err(|e| {
            StoreError::Custom(format!(
                "failed reading pure-Rust init staging dir {}/{dirname}: {e}",
                datadir.display()
            ))
        })?;
        let mut has_inner_history = false;
        while let Some(entry_res) = outer_dir.read() {
            let entry = entry_res.map_err(|e| {
                StoreError::Custom(format!(
                    "failed enumerating entry in {}/{dirname}: {e}",
                    datadir.display()
                ))
            })?;
            let bytes = entry.file_name().to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            if bytes == CHAIN_HISTORY_SUBDIR.as_bytes() {
                has_inner_history = true;
            } else {
                let name = String::from_utf8_lossy(bytes);
                return Err(StoreError::Custom(format!(
                    "refusing pure-Rust init staging operation: unrecognized entry '{name}' inside {}/{dirname}",
                    datadir.display()
                )));
            }
        }
        drop(outer_dir);

        if has_inner_history {
            let inner_fd = openat(
                &root_fd,
                CHAIN_HISTORY_SUBDIR,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| {
                StoreError::Custom(format!(
                    "refusing pure-Rust init staging operation: {}/{dirname}/{CHAIN_HISTORY_SUBDIR} is a symlink or unreadable: {e}",
                    datadir.display()
                ))
            })?;
            let inner_st = fstat(&inner_fd).map_err(|e| {
                StoreError::Custom(format!(
                    "failed fstat {}/{dirname}/{CHAIN_HISTORY_SUBDIR}: {e}",
                    datadir.display()
                ))
            })?;
            let inner_id = crate::store::unix_file_id_from_stat(&inner_st);
            let inner_label = format!("{dirname}/{CHAIN_HISTORY_SUBDIR}");
            let files = validate_inner_fd(&inner_fd, &inner_label, true)?;
            if remove_after_validate {
                unlink_validated_files(&inner_fd, &inner_label, &files)?;
                let inner_recheck =
                    statat(&root_fd, CHAIN_HISTORY_SUBDIR, AtFlags::SYMLINK_NOFOLLOW).map_err(
                        |e| {
                            StoreError::Custom(format!(
                                "failed re-statting {}/{inner_label}: {e}",
                                datadir.display()
                            ))
                        },
                    )?;
                if crate::store::unix_file_id_from_stat(&inner_recheck) != inner_id {
                    return Err(StoreError::Custom(format!(
                        "refusing to remove substituted init subdir {}/{inner_label}",
                        datadir.display()
                    )));
                }
                drop(inner_fd);
                unlinkat(&root_fd, CHAIN_HISTORY_SUBDIR, AtFlags::REMOVEDIR).map_err(|e| {
                    StoreError::Custom(format!(
                        "failed removing init subdir {}/{inner_label}: {e}",
                        datadir.display()
                    ))
                })?;
            }
        }

        if remove_after_validate {
            let outer_recheck =
                statat(datadir_fd, &cname, AtFlags::SYMLINK_NOFOLLOW).map_err(|e| {
                    StoreError::Custom(format!(
                        "failed re-statting {}/{dirname}: {e}",
                        datadir.display()
                    ))
                })?;
            if crate::store::unix_file_id_from_stat(&outer_recheck) != root_id {
                return Err(StoreError::Custom(format!(
                    "refusing to remove substituted init dir {}/{dirname}",
                    datadir.display()
                )));
            }
            drop(root_fd);
            unlinkat(datadir_fd, &cname, AtFlags::REMOVEDIR).map_err(|e| {
                StoreError::Custom(format!(
                    "failed removing pure-Rust init staging dir {}/{dirname}: {e}",
                    datadir.display()
                ))
            })?;
        }
        Ok(())
    }
}

#[cfg(unix)]
fn validate_or_remove_pure_rust_history_dir_unix(
    datadir: &Path,
    dirname: &str,
    check_active_lock: bool,
    remove_after_validate: bool,
) -> Result<(), StoreError> {
    use rustix::fs::{Mode, OFlags, open};
    let datadir_fd = open(
        datadir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| {
        StoreError::Custom(format!(
            "failed opening non-symlink datadir {} for pure-Rust history check: {e}",
            datadir.display()
        ))
    })?;
    validate_or_remove_pure_rust_history_dir_at_fd(
        &datadir_fd,
        datadir,
        dirname,
        check_active_lock,
        remove_after_validate,
    )
}

/// Strictly read-only, lock-free validation of a reserved pure-Rust history directory (used by
/// `ethrex doctor` so diagnostic checks NEVER acquire exclusive `flock` locks!).
pub fn validate_pure_rust_history_dir_readonly(
    datadir: &Path,
    dirname: &str,
) -> Result<(), StoreError> {
    #[cfg(unix)]
    {
        validate_or_remove_pure_rust_history_dir_unix(datadir, dirname, false, false)
    }
    #[cfg(not(unix))]
    {
        validate_pure_rust_history_dir_non_unix(datadir, dirname, false)
    }
}

/// Validates that a reserved pure-Rust history directory (`chain_history`,
/// `.ethrex_transition_trash_chain_history`, or `.chain_history.init.<pid>.<seq>`) contains ONLY
/// genuine, non-symlink, single-link, non-locked, non-`EDBCODE1` pure-Rust chain-history files
/// before any destructive wipe can proceed.
///
/// Called strictly BEFORE marker publication and BEFORE any deletion in `removedb` or backend
/// transitions so unexpected entry types or unrecognized contents fail closed before a single
/// database file is deleted.
pub fn validate_pure_rust_history_dir_for_wipe(
    datadir: &Path,
    dirname: &str,
) -> Result<(), StoreError> {
    #[cfg(unix)]
    {
        validate_or_remove_pure_rust_history_dir_unix(datadir, dirname, true, false)
    }
    #[cfg(not(unix))]
    {
        validate_pure_rust_history_dir_non_unix(datadir, dirname, false)
    }
}

/// Crate-internal non-Unix helper; callers MUST hold a [`crate::HistoryLockGuard`] and
/// invoke `HistoryLockGuard::remove_pure_rust_history_dir_safe`.
#[cfg(not(unix))]
pub(crate) fn remove_pure_rust_history_dir_safe(
    datadir: &Path,
    dirname: &str,
) -> Result<(), StoreError> {
    validate_pure_rust_history_dir_non_unix(datadir, dirname, true)
}

/// Strictly read-only (zero locks, zero writes) validation of any `.chain_history.init.*` staging
/// directories in `datadir`, enforcing the exact same mode, allowlist, symlink, `nlink == 1`, and
/// `EDBCODE1` safety checks as startup cleanup (used by `ethrex doctor` for parity with startup).
pub fn validate_pure_rust_init_staging_readonly(datadir: &Path) -> Result<(), StoreError> {
    let entries = match fs::read_dir(datadir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(StoreError::Custom(format!(
                "failed to read datadir {} while validating pure-Rust init staging: {e}",
                datadir.display()
            )));
        }
    };
    for entry in entries {
        let entry = entry.map_err(|e| {
            StoreError::Custom(format!(
                "failed to enumerate {} while validating pure-Rust init staging: {e}",
                datadir.display()
            ))
        })?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if is_init_staging_dirname(&name) {
            #[cfg(unix)]
            {
                validate_or_remove_pure_rust_history_dir_unix(datadir, &name, false, false)?;
            }
            #[cfg(not(unix))]
            {
                validate_pure_rust_history_dir_non_unix(datadir, &name, false)?;
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn validate_pure_rust_history_dir_non_unix(
    datadir: &Path,
    dirname: &str,
    remove_after_validate: bool,
) -> Result<(), StoreError> {
    let is_primary_or_trash =
        dirname == CHAIN_HISTORY_SUBDIR || dirname == TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR;
    let is_init = is_init_staging_dirname(dirname);
    if !is_primary_or_trash && !is_init {
        return Err(StoreError::Custom(format!(
            "refusing to validate non-pure-Rust directory '{dirname}' in {}",
            datadir.display()
        )));
    }
    let root = datadir.join(dirname);
    let root_meta = match fs::symlink_metadata(&root) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound && remove_after_validate => return Ok(()),
        Err(e) => {
            return Err(StoreError::Custom(format!(
                "failed to stat reserved pure-Rust entry {} before wipe: {e}",
                root.display()
            )));
        }
    };
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return Err(StoreError::Custom(format!(
            "reserved pure-Rust path {} is a symlink or non-directory; refusing operation",
            root.display()
        )));
    }

    let validate_inner_history_dir = |dir: &Path, init_only: bool| -> Result<(), StoreError> {
        for entry in fs::read_dir(dir).map_err(|e| {
            StoreError::Custom(format!(
                "failed to read pure-Rust history dir {}: {e}",
                dir.display()
            ))
        })? {
            let entry = entry.map_err(|e| {
                StoreError::Custom(format!(
                    "failed to enumerate entry in {}: {e}",
                    dir.display()
                ))
            })?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).map_err(|e| {
                StoreError::Custom(format!("failed to stat {}: {e}", path.display()))
            })?;
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(StoreError::Custom(format!(
                    "refusing pure-Rust history operation: unexpected symlink or non-regular entry {}",
                    path.display()
                )));
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                return Err(StoreError::Custom(format!(
                    "refusing pure-Rust history operation: non-UTF-8 entry inside {}",
                    dir.display()
                )));
            };
            let allowed = if init_only {
                is_known_pure_rust_init_entry_name(&name)
            } else {
                is_known_pure_rust_history_entry_name(&name)
            };
            if !allowed {
                return Err(StoreError::Custom(format!(
                    "refusing pure-Rust history operation: unrecognized file '{name}' inside {}",
                    dir.display()
                )));
            }
            if meta.len() >= 8 {
                let mut f = File::open(&path).map_err(|e| {
                    StoreError::Custom(format!("failed to open {}: {e}", path.display()))
                })?;
                let mut magic = [0u8; 8];
                f.read_exact(&mut magic).map_err(|e| {
                    StoreError::Custom(format!("failed reading {}: {e}", path.display()))
                })?;
                if &magic == b"EDBCODE1" {
                    return Err(StoreError::Custom(format!(
                        "refusing pure-Rust history operation: {} contains primary EDBCODE1 slab data",
                        path.display()
                    )));
                }
            }
        }
        Ok(())
    };

    if is_primary_or_trash {
        validate_inner_history_dir(&root, false)?;
    } else {
        for entry in fs::read_dir(&root).map_err(|e| {
            StoreError::Custom(format!(
                "failed to read pure-Rust init staging dir {}: {e}",
                root.display()
            ))
        })? {
            let entry = entry.map_err(|e| {
                StoreError::Custom(format!(
                    "failed to enumerate entry in {}: {e}",
                    root.display()
                ))
            })?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).map_err(|e| {
                StoreError::Custom(format!("failed to stat {}: {e}", path.display()))
            })?;
            if meta.file_type().is_symlink() {
                return Err(StoreError::Custom(format!(
                    "refusing pure-Rust init staging operation: symlink {}",
                    path.display()
                )));
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                return Err(StoreError::Custom(format!(
                    "refusing pure-Rust init staging operation: non-UTF-8 entry inside {}",
                    root.display()
                )));
            };
            if name == CHAIN_HISTORY_SUBDIR && meta.file_type().is_dir() {
                validate_inner_history_dir(&path, true)?;
            } else {
                return Err(StoreError::Custom(format!(
                    "refusing pure-Rust init staging operation: unrecognized entry '{name}' inside {}",
                    root.display()
                )));
            }
        }
    }
    if remove_after_validate {
        fs::remove_dir_all(&root)
            .map_err(|e| StoreError::Custom(format!("failed removing {}: {e}", root.display())))?;
    }
    Ok(())
}

/// Strictly read-only snapshot view over `<datadir>/chain_history/` (zero locks, zero writes).
/// Returns `Ok(None)` when `chain_history/` does not exist.
pub(crate) fn open_pure_rust_history_read_only_view(
    datadir: &Path,
) -> Result<Option<Arc<dyn StorageReadView>>, StoreError> {
    let views = open_history_read_only_views(datadir, [MAX_RECORD_VALUE_BYTES], false)?;
    Ok(views.map(|[view]| Arc::new(view) as Arc<dyn StorageReadView>))
}

/// A view of a history and where its header archives end.
#[cfg(feature = "ethrexdb")]
pub(crate) type ViewWithArchives = (Arc<dyn StorageReadView>, u64);

/// The view and [`EthrexDbChainHistory::headers_archived_to`] of a history that no node writes to.
#[cfg(feature = "ethrexdb")]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // Only for `repack-db`.
pub(crate) fn open_read_only_with_archived_end(
    datadir: &Path,
) -> Result<Option<ViewWithArchives>, StoreError> {
    let views = open_history_read_only_views(datadir, [MAX_RECORD_VALUE_BYTES], false)?;
    let Some([view]) = views else {
        return Ok(None);
    };
    let end = view.archived_headers_end()?;
    Ok(Some((Arc::new(view), end)))
}

/// Views of history files that are not trusted, one per limit on the size of the values that it
/// loads. The limit holds however many keys point to the same value.
pub(crate) fn open_untrusted_history_views<const N: usize>(
    datadir: &Path,
    max_value_bytes: [u32; N],
) -> Result<Option<[Arc<dyn StorageReadView>; N]>, StoreError> {
    let views = open_history_read_only_views(datadir, max_value_bytes, true)?;
    Ok(views.map(|views| views.map(|view| Arc::new(view) as Arc<dyn StorageReadView>)))
}

fn open_history_read_only_views<const N: usize>(
    datadir: &Path,
    max_value_bytes: [u32; N],
    strict: bool,
) -> Result<Option<[PureRustReadView; N]>, StoreError> {
    let history_dir = datadir.join(CHAIN_HISTORY_SUBDIR);
    let history_dir_handle = match fs::symlink_metadata(&history_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(StoreError::Custom(format!(
                    "pure-Rust chain_history path {} is a symlink or non-directory",
                    history_dir.display()
                )));
            }
            HistoryDirHandle::open_existing(&history_dir)?
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(StoreError::Custom(format!(
                "failed to stat {} during read-only view open: {e}",
                history_dir.display()
            )));
        }
    };

    const MAX_ROTATION_RETRIES: usize = 3;
    for _ in 0..MAX_ROTATION_RETRIES {
        let before_fp = history_dir_handle.manifest_fingerprint()?;
        let attempt = load_and_recover_state(&history_dir_handle, false);
        let after_fp = history_dir_handle.manifest_fingerprint()?;
        if before_fp != after_fp {
            continue;
        }
        let (index, _) = attempt?;
        let sst_pool = SstReaderPool::new(history_dir_handle.clone(), MIN_VALUE_CACHE_BYTES);
        let sst_pool = Arc::new(if strict { sst_pool.strict() } else { sst_pool });
        return Ok(Some(max_value_bytes.map(|limit| {
            let mut pool =
                SegmentReaderPool::new(history_dir_handle.clone(), MIN_VALUE_CACHE_BYTES);
            pool.max_value_bytes = limit.min(MAX_RECORD_VALUE_BYTES);
            PureRustReadView {
                owner: None,
                segments: Arc::new(pool),
                ssts: Arc::clone(&sst_pool),
                snapshot: index.clone(),
            }
        })));
    }
    Err(StoreError::Custom(format!(
        "read-only view open on {} exhausted retries under concurrent manifest rotation",
        history_dir.display()
    )))
}

/// Counts the readers of a history in two groups: the ones that began before the last call of
/// [`Self::part`], and the ones since.
///
/// A node that follows the chain always has some reader, so "nobody reads" may never be true. But every
/// reader ends some time, and whoever begins after an index was replaced only sees the new one.
#[derive(Default)]
struct Readers {
    counts: [AtomicUsize; 2],
    current: AtomicUsize,
}

impl Readers {
    /// Has to come before the reader clones the index. A reader that is slow here may count in the older
    /// group. It gets the new index then, and only delays the next removal.
    fn enter(&self) -> usize {
        let group = self.current.load(Ordering::Acquire) & 1;
        self.counts[group].fetch_add(1, Ordering::AcqRel);
        group
    }

    fn leave(&self, group: usize) {
        self.counts[group].fetch_sub(1, Ordering::AcqRel);
    }

    /// Whether everybody from before the last [`Self::part`] is done.
    fn earlier_are_done(&self) -> bool {
        let earlier = (self.current.load(Ordering::Acquire) + 1) & 1;
        self.counts[earlier].load(Ordering::Acquire) == 0
    }

    /// New readers count in the other group from here on. That has to be empty
    /// ([`Self::earlier_are_done`]), or a reader from before would count as a new one.
    fn part(&self) {
        self.current.fetch_add(1, Ordering::AcqRel);
    }
}

struct ReaderGuard<'a>(&'a Readers, usize);

impl<'a> ReaderGuard<'a> {
    fn new(readers: &'a Readers) -> Self {
        Self(readers, readers.enter())
    }
}

impl Drop for ReaderGuard<'_> {
    fn drop(&mut self) {
        self.0.leave(self.1);
    }
}

/// Files that no manifest names, and that only readers from before a certain time can use.
#[derive(Default)]
struct DeadFiles {
    segments: HashSet<u32>,
    ssts: HashSet<u64>,
    /// How much they hold, as far as is known.
    bytes: u64,
    /// Whether [`Readers::part`] came after they were found.
    parted: bool,
}

impl DeadFiles {
    fn is_empty(&self) -> bool {
        self.segments.is_empty() && self.ssts.is_empty()
    }
}

/// The dead files of a history. A batch goes once the readers from before it are done.
#[derive(Default)]
struct DeadBatches {
    /// Waits for its readers.
    first: DeadFiles,
    /// Found while the first one waited. All that is dead now and in no other batch.
    next: DeadFiles,
    /// Somebody removes these without the writer lock.
    going: Option<DeadFiles>,
    /// Whether somebody calls [`StorageBackend::remove_replaced_files`] now and then.
    are_removed_elsewhere: bool,
}

impl DeadBatches {
    fn is_pending(&self) -> bool {
        self.going.is_some() || !self.first.is_empty() || !self.next.is_empty()
    }
}

/// A writer removes no more than this, as blocks wait for it, if somebody else does.
const MAX_REMOVED_BY_WRITER: u64 = if cfg!(test) { 1 } else { 64 << 20 };

struct PureRustWriteBatch {
    inner: Arc<PureRustHistoryInner>,
    ops: Vec<PendingOp>,
    /// Latched on any failed commit so retrying `commit()` on a failed batch ALWAYS fails closed
    /// instead of silently succeeding over cleared pending operations.
    failed: Option<String>,
}

impl PureRustWriteBatch {
    fn check_not_failed(&self) -> Result<(), StoreError> {
        if let Some(ref reason) = self.failed {
            return Err(StoreError::Custom(format!(
                "PureRustWriteBatch already failed: {reason}"
            )));
        }
        Ok(())
    }
}

impl StorageWriteBatch for PureRustWriteBatch {
    fn put_batch(
        &mut self,
        table: &'static str,
        batch: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<(), StoreError> {
        self.check_not_failed()?;
        match route_table(table)? {
            TableRoute::EmptyNoOp => Ok(()),
            TableRoute::Stored(table_id) => {
                if !batch.is_empty() {
                    self.ops.push(PendingOp::PutBatch(table_id, batch));
                }
                Ok(())
            }
        }
    }

    fn delete(&mut self, table: &'static str, key: &[u8]) -> Result<(), StoreError> {
        self.check_not_failed()?;
        match route_table(table)? {
            TableRoute::EmptyNoOp => Ok(()),
            TableRoute::Stored(table_id) => {
                self.ops.push(PendingOp::Delete(table_id, key.to_vec()));
                Ok(())
            }
        }
    }

    fn delete_range(
        &mut self,
        table: &'static str,
        start: &[u8],
        end: &[u8],
    ) -> Result<(), StoreError> {
        self.check_not_failed()?;
        match route_table(table)? {
            TableRoute::EmptyNoOp => Ok(()),
            TableRoute::Stored(table_id) => {
                if start < end {
                    self.ops.push(PendingOp::DeleteRange(
                        table_id,
                        start.to_vec(),
                        end.to_vec(),
                    ));
                }
                Ok(())
            }
        }
    }

    fn merge(&mut self, table: &'static str, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        self.check_not_failed()?;
        if table != TRANSACTION_LOCATIONS {
            return Err(StoreError::Custom(format!(
                "merge is only supported on {TRANSACTION_LOCATIONS}, not '{table}'"
            )));
        }
        let TableRoute::Stored(table_id) = route_table(table)? else {
            return Err(StoreError::Custom(
                "TRANSACTION_LOCATIONS route misconfigured".to_string(),
            ));
        };
        self.ops
            .push(PendingOp::Merge(table_id, key.to_vec(), value.to_vec()));
        Ok(())
    }

    fn commit(&mut self) -> Result<(), StoreError> {
        self.check_not_failed()?;
        let ops = std::mem::take(&mut self.ops);
        let res = self.inner.commit_ops(ops);
        if let Err(ref err) = res {
            self.failed = Some(err.to_string());
        }
        res
    }

    fn commit_with_pre_hook(
        &mut self,
        pre_commit: &mut dyn FnMut() -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        self.check_not_failed()?;
        let ops = std::mem::take(&mut self.ops);
        let res = self.inner.commit_ops_with_pre_hook(ops, Some(pre_commit));
        if let Err(ref err) = res {
            self.failed = Some(err.to_string());
        }
        res
    }
}

struct PureRustReadView {
    /// Retains exclusive datadir lock ownership for live snapshots (`None` for standalone read-only views),
    /// with the group in [`Readers`].
    owner: Option<(Arc<PureRustHistoryInner>, usize)>,
    segments: Arc<SegmentReaderPool>,
    ssts: Arc<SstReaderPool>,
    snapshot: IndexState,
}

impl PureRustReadView {
    fn archived_headers_end(&self) -> Result<u64, StoreError> {
        let numbers = &self.snapshot.tables[usize::from(CANONICAL_BLOCK_HASHES_ID)];
        let archives = numbers.runs.iter().filter(|run| run.is_archive());
        let ends = archives
            .flat_map(|run| &run.files)
            .map(|file| Ok(self.ssts.archive(file)?.end()));
        let ends = ends.collect::<Result<Vec<_>, StoreError>>()?;
        Ok(ends.into_iter().max().unwrap_or(0))
    }
}

impl Drop for PureRustReadView {
    fn drop(&mut self) {
        if let Some((owner, group)) = &self.owner {
            owner.readers.leave(*group);
        }
    }
}

impl StorageReadView for PureRustReadView {
    fn multi_get(
        &self,
        table: &'static str,
        keys: &[&[u8]],
    ) -> Vec<Result<Option<Vec<u8>>, StoreError>> {
        let Ok(TableRoute::Stored(id)) = route_table(table) else {
            return keys.iter().map(|key| self.get(table, key)).collect();
        };
        let table = &self.snapshot.tables[id];
        let mut cursor = BatchCursor::default();
        keys.iter()
            .map(
                |key| match table.lookup_with_cursor(key, &self.ssts, true, &mut cursor)? {
                    Some(StoredEntry::Inline(bytes)) => Ok(Some(bytes.into_vec())),
                    Some(StoredEntry::Segment(loc)) => {
                        Ok(Some(self.segments.read_value(loc, true)?.to_vec()))
                    }
                    None => Ok(None),
                },
            )
            .collect()
    }

    fn get(&self, table: &'static str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let TableRoute::Stored(table_id) = route_table(table)? else {
            return Ok(None);
        };
        match self.snapshot.tables[table_id].lookup(key, &self.ssts, true)? {
            Some(StoredEntry::Inline(bytes)) => Ok(Some(bytes.to_vec())),
            Some(StoredEntry::Segment(loc)) => {
                Ok(Some(self.segments.read_value(loc, true)?.to_vec()))
            }
            None => Ok(None),
        }
    }

    fn get_pinned_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        let TableRoute::Stored(table_id) = route_table(table)? else {
            return Ok(false);
        };
        match self.snapshot.tables[table_id].lookup(key, &self.ssts, true)? {
            Some(StoredEntry::Inline(bytes)) => {
                f(&bytes);
                Ok(true)
            }
            Some(StoredEntry::Segment(loc)) => {
                let bytes = self.segments.read_value(loc, true)?;
                f(&bytes);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn get_pinned_no_cache_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        let TableRoute::Stored(table_id) = route_table(table)? else {
            return Ok(false);
        };
        match self.snapshot.tables[table_id].lookup(key, &self.ssts, false)? {
            Some(StoredEntry::Inline(bytes)) => {
                f(&bytes);
                Ok(true)
            }
            Some(StoredEntry::Segment(loc)) => {
                let bytes = self.segments.read_value(loc, false)?;
                f(&bytes);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn prefix_iterator(
        &self,
        table: &'static str,
        prefix: &[u8],
    ) -> Result<Box<dyn Iterator<Item = PrefixResult> + '_>, StoreError> {
        let TableRoute::Stored(table_id) = route_table(table)? else {
            return Ok(Box::new(std::iter::empty()));
        };
        let tbl = &self.snapshot.tables[table_id];
        let segments = Arc::clone(&self.segments);
        let start: Box<[u8]> = prefix.into();
        if tbl.runs.is_empty() {
            // Fast path: O(log N) seek into the ordered in-memory BTreeMap.
            let iter = tbl.mem.range(start..).filter_map(move |(k, entry)| {
                let val_res: Result<Box<[u8]>, StoreError> = match entry {
                    SstEntry::Inline(bytes) => Ok(bytes.clone()),
                    SstEntry::Segment(loc) => {
                        segments.read_value(*loc, true).map(|v| v.as_ref().into())
                    }
                    SstEntry::Tombstone => return None,
                };
                Some(val_res.map(|val| (k.clone(), val)))
            });
            return Ok(Box::new(iter));
        }
        // Disk-backed SST path: streaming k-way merge across `mem`, `range_deletes`, and `runs`.
        let mem_entries: Vec<(Box<[u8]>, SstEntry)> = tbl
            .mem
            .range(start..)
            .map(|(k, e)| (k.clone(), e.clone()))
            .collect();
        let merge_iter = SstMergeIter::new(
            mem_entries,
            tbl.range_deletes.clone(),
            &tbl.runs,
            &self.ssts,
            Some(prefix),
            true,
            true,
        )?;
        let iter = merge_iter.map(move |item| {
            let (k, entry) = item?;
            let val: Box<[u8]> = match entry {
                SstEntry::Inline(bytes) => bytes,
                SstEntry::Segment(loc) => segments.read_value(loc, true)?.as_ref().into(),
                SstEntry::Tombstone => unreachable!("drop_tombstones=true"),
            };
            Ok((k, val))
        });
        Ok(Box::new(iter))
    }

    fn first_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        let TableRoute::Stored(table_id) = route_table(table)? else {
            return Ok(None);
        };
        self.snapshot.tables[table_id].first_live_key(&self.ssts)
    }

    fn last_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        let TableRoute::Stored(table_id) = route_table(table)? else {
            return Ok(None);
        };
        self.snapshot.tables[table_id].last_live_key(&self.ssts)
    }

    fn speculative_multi_get_until(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        fill_cache: bool,
        max_value_bytes: Option<usize>,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> SpeculativeBatchResult {
        if should_stop() {
            return SpeculativeBatchResult::Cancelled;
        }
        let table_id = match route_table(table) {
            Ok(TableRoute::Stored(tid)) => tid,
            Ok(TableRoute::EmptyNoOp) => {
                return SpeculativeBatchResult::Completed(keys.iter().map(|_| Ok(None)).collect());
            }
            Err(e) => {
                return SpeculativeBatchResult::Completed(
                    keys.iter()
                        .map(|_| Err(StoreError::Custom(e.to_string())))
                        .collect(),
                );
            }
        };
        let tbl = &self.snapshot.tables[table_id];
        let mut out = Vec::with_capacity(keys.len());
        for &key in keys {
            if should_stop() {
                return SpeculativeBatchResult::Cancelled;
            }
            match tbl.lookup(key, &self.ssts, fill_cache) {
                Err(e) => out.push(Err(e)),
                Ok(None) => out.push(Ok(None)),
                Ok(Some(StoredEntry::Inline(bytes))) => {
                    if max_value_bytes.is_some_and(|max| bytes.len() > max) {
                        out.push(Err(StoreError::Custom(format!(
                            "speculative read value exceeds max size ({} bytes)",
                            bytes.len()
                        ))));
                    } else {
                        out.push(Ok(Some(bytes.to_vec())));
                    }
                }
                Ok(Some(StoredEntry::Segment(loc))) => {
                    // Check `ValueLoc.len` BEFORE performing cold disk I/O or allocating.
                    let len_usize = usize::try_from(loc.len).unwrap_or(usize::MAX);
                    if max_value_bytes.is_some_and(|max| len_usize > max) {
                        out.push(Err(StoreError::Custom(format!(
                            "speculative read value exceeds max size ({} bytes)",
                            loc.len
                        ))));
                    } else {
                        match self.segments.read_value(loc, fill_cache) {
                            Ok(bytes) => out.push(Ok(Some(bytes.to_vec()))),
                            Err(e) => out.push(Err(e)),
                        }
                    }
                }
            }
        }
        if should_stop() {
            return SpeculativeBatchResult::Cancelled;
        }
        SpeculativeBatchResult::Completed(out)
    }
}

struct PureRustLockedView {
    /// Retains exclusive datadir lock ownership and segment/SST pools for the locked view's lifetime.
    owner: Arc<PureRustHistoryInner>,
    group: usize,
    table: Option<Arc<TableIndex>>,
}

impl Drop for PureRustLockedView {
    fn drop(&mut self) {
        self.owner.readers.leave(self.group);
    }
}

impl StorageLockedView for PureRustLockedView {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(ref tbl) = self.table else {
            return Ok(None);
        };
        match tbl.lookup(key, &self.owner.ssts, true)? {
            Some(StoredEntry::Inline(bytes)) => Ok(Some(bytes.to_vec())),
            Some(StoredEntry::Segment(loc)) => {
                Ok(Some(self.owner.segments.read_value(loc, true)?.to_vec()))
            }
            None => Ok(None),
        }
    }
}

enum PendingOp {
    PutBatch(usize, Vec<(Vec<u8>, Vec<u8>)>),
    Delete(usize, Vec<u8>),
    DeleteRange(usize, Vec<u8>, Vec<u8>),
    ClearTable(usize),
    Merge(usize, Vec<u8>, Vec<u8>),
}

enum WalOp {
    PutInline {
        table_id: usize,
        key: Vec<u8>,
        value: Vec<u8>,
    },
    PutSegment {
        table_id: usize,
        key: Vec<u8>,
        loc: ValueLoc,
    },
    Delete {
        table_id: usize,
        key: Vec<u8>,
    },
    DeleteRange {
        table_id: usize,
        start: Vec<u8>,
        end: Vec<u8>,
    },
    ClearTable {
        table_id: usize,
    },
    SyncBarrier,
}

fn resolve_tx_location_merges(
    index: &IndexState,
    segments: &SegmentReaderPool,
    ssts: &SstReaderPool,
    ops: &[PendingOp],
) -> Result<Vec<Vec<u8>>, StoreError> {
    let TableRoute::Stored(tx_loc_tid) = route_table(TRANSACTION_LOCATIONS)? else {
        return Err(StoreError::Custom(
            "TRANSACTION_LOCATIONS route misconfigured".to_string(),
        ));
    };

    #[derive(Clone, Copy)]
    enum Slot<'a> {
        Put(&'a [u8]),
        Merged(usize),
        Deleted,
    }

    let merge_count = ops
        .iter()
        .filter(|op| matches!(op, PendingOp::Merge(..)))
        .count();
    if merge_count == 0 {
        return Ok(Vec::new());
    }

    let mut merged: Vec<Vec<u8>> = Vec::with_capacity(merge_count);
    let mut written: BTreeMap<&[u8], Slot<'_>> = BTreeMap::new();
    let mut deleted_ranges: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut table_cleared = false;
    let table = &index.tables[tx_loc_tid];

    for op in ops {
        match op {
            PendingOp::PutBatch(tid, batch) if *tid == tx_loc_tid => {
                for (k, v) in batch {
                    written.insert(k.as_slice(), Slot::Put(v.as_slice()));
                }
            }
            PendingOp::Delete(tid, key) if *tid == tx_loc_tid => {
                written.insert(key.as_slice(), Slot::Deleted);
            }
            PendingOp::DeleteRange(tid, start, end) if *tid == tx_loc_tid => {
                if start < end {
                    let matched: Vec<&[u8]> = written
                        .range(start.as_slice()..end.as_slice())
                        .map(|(&k, _)| k)
                        .collect();
                    for k in matched {
                        written.remove(k);
                    }
                    let _ = merge_deleted_range_uncovered(
                        &mut deleted_ranges,
                        start.clone(),
                        end.clone(),
                    );
                }
            }
            PendingOp::ClearTable(tid) if *tid == tx_loc_tid => {
                written.clear();
                deleted_ranges.clear();
                table_cleared = true;
            }
            PendingOp::Merge(tid, key, operand) if *tid == tx_loc_tid => {
                let disk_buf: Arc<[u8]>;
                let existing: Option<&[u8]> = match written.get(key.as_slice()) {
                    Some(Slot::Put(v)) => Some(*v),
                    Some(Slot::Merged(i)) => Some(merged[*i].as_slice()),
                    Some(Slot::Deleted) => None,
                    None if table_cleared
                        || is_key_in_deleted_ranges(&deleted_ranges, key.as_slice()) =>
                    {
                        None
                    }
                    None => match table.lookup(key.as_slice(), ssts, true)? {
                        Some(StoredEntry::Inline(bytes)) => {
                            disk_buf = Arc::from(bytes);
                            Some(disk_buf.as_ref())
                        }
                        Some(StoredEntry::Segment(loc)) => {
                            disk_buf = segments.read_value(loc, true)?;
                            Some(disk_buf.as_ref())
                        }
                        None => None,
                    },
                };
                let value =
                    crate::store::tx_locations_merge(existing, std::iter::once(operand.as_slice()))
                        .ok_or_else(|| {
                            StoreError::Custom("tx_locations_merge returned None".to_string())
                        })?;
                written.insert(key.as_slice(), Slot::Merged(merged.len()));
                merged.push(value);
            }
            _ => {}
        }
    }
    Ok(merged)
}

fn apply_wal_ops(index: &mut IndexState, ops: Vec<WalOp>) {
    for op in ops {
        match op {
            WalOp::PutInline {
                table_id,
                key,
                value,
            } => {
                let klen = key.len();
                let new_entry = SstEntry::Inline(value.into_boxed_slice());
                let add_bytes = entry_manifest_bytes(klen, &new_entry);
                let tbl = Arc::make_mut(&mut index.tables[table_id]);
                if let Some(old) = tbl.mem.insert(key.into_boxed_slice(), new_entry) {
                    index.table_manifest_bytes[table_id] = index.table_manifest_bytes[table_id]
                        .saturating_sub(entry_manifest_bytes(klen, &old));
                }
                index.table_manifest_bytes[table_id] =
                    index.table_manifest_bytes[table_id].saturating_add(add_bytes);
            }
            WalOp::PutSegment { table_id, key, loc } => {
                let klen = key.len();
                let new_entry = SstEntry::Segment(loc);
                let add_bytes = entry_manifest_bytes(klen, &new_entry);
                let tbl = Arc::make_mut(&mut index.tables[table_id]);
                if let Some(old) = tbl.mem.insert(key.into_boxed_slice(), new_entry) {
                    index.table_manifest_bytes[table_id] = index.table_manifest_bytes[table_id]
                        .saturating_sub(entry_manifest_bytes(klen, &old));
                }
                index.table_manifest_bytes[table_id] =
                    index.table_manifest_bytes[table_id].saturating_add(add_bytes);
            }
            WalOp::Delete { table_id, key } => {
                let klen = key.len();
                let tbl = Arc::make_mut(&mut index.tables[table_id]);
                if tbl.runs.is_empty() {
                    if let Some(old) = tbl.mem.remove(key.as_slice()) {
                        index.table_manifest_bytes[table_id] = index.table_manifest_bytes[table_id]
                            .saturating_sub(entry_manifest_bytes(klen, &old));
                    }
                } else if is_key_in_range_deletes(&tbl.range_deletes, key.as_slice()) {
                    // Range delete already shadows older SST entries; simply drop any memtable
                    // re-insertion for `key`.
                    if let Some(old) = tbl.mem.remove(key.as_slice()) {
                        index.table_manifest_bytes[table_id] = index.table_manifest_bytes[table_id]
                            .saturating_sub(entry_manifest_bytes(klen, &old));
                    }
                } else {
                    let tomb = SstEntry::Tombstone;
                    let add_bytes = entry_manifest_bytes(klen, &tomb);
                    if let Some(old) = tbl.mem.insert(key.into_boxed_slice(), tomb) {
                        index.table_manifest_bytes[table_id] = index.table_manifest_bytes[table_id]
                            .saturating_sub(entry_manifest_bytes(klen, &old));
                    }
                    index.table_manifest_bytes[table_id] =
                        index.table_manifest_bytes[table_id].saturating_add(add_bytes);
                }
            }
            WalOp::DeleteRange {
                table_id,
                start,
                end,
            } => {
                if start >= end {
                    continue;
                }
                let tbl = Arc::make_mut(&mut index.tables[table_id]);
                let start_box: Box<[u8]> = start.as_slice().into();
                let end_box: Box<[u8]> = end.as_slice().into();
                let to_remove: Vec<Box<[u8]>> = tbl
                    .mem
                    .range(start_box..end_box)
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in to_remove {
                    if let Some(old) = tbl.mem.remove(&k) {
                        index.table_manifest_bytes[table_id] = index.table_manifest_bytes[table_id]
                            .saturating_sub(entry_manifest_bytes(k.len(), &old));
                    }
                }
                if !tbl.runs.is_empty() {
                    let _ = merge_deleted_range_uncovered(&mut tbl.range_deletes, start, end);
                    index.table_manifest_bytes[table_id] = tbl.recompute_manifest_bytes();
                }
            }
            WalOp::ClearTable { table_id } => {
                let tbl = Arc::make_mut(&mut index.tables[table_id]);
                tbl.mem.clear();
                tbl.range_deletes.clear();
                tbl.runs.clear();
                index.table_manifest_bytes[table_id] = 0;
            }
            WalOp::SyncBarrier => {}
        }
    }
}

/// Whether `tbl` holds at least `min_rows` changes that no run has yet.
fn flush_due(tbl: &TableIndex, min_rows: usize) -> bool {
    tbl.mem.len() >= min_rows || tbl.range_deletes.len() >= min_rows
}

fn collect_referenced_ssts(index: &IndexState) -> BTreeMap<u64, Arc<SstMeta>> {
    let mut referenced = BTreeMap::new();
    for tbl in &index.tables {
        for sst in tbl.ssts() {
            referenced.insert(sst.sst_id, Arc::clone(sst));
        }
    }
    referenced
}

fn collect_referenced_segments(index: &IndexState) -> HashSet<u32> {
    let mut referenced = HashSet::new();
    for tbl in &index.tables {
        for entry in tbl.mem.values() {
            if let SstEntry::Segment(loc) = entry {
                referenced.insert(loc.seg_id);
            }
        }
        for run in &tbl.runs {
            for &seg_id in run.seg_extents.keys() {
                referenced.insert(seg_id);
            }
        }
    }
    referenced
}

fn collect_referenced_segment_extents(
    index: &IndexState,
) -> Result<BTreeMap<u32, u64>, StoreError> {
    let mut extents: BTreeMap<u32, u64> = BTreeMap::new();
    for tbl in &index.tables {
        for entry in tbl.mem.values() {
            if let SstEntry::Segment(loc) = entry {
                let end = loc.record_end().ok_or_else(|| {
                    StoreError::Custom(format!(
                        "corrupt index segment offset overflow in seg-{:06}.dat",
                        loc.seg_id
                    ))
                })?;
                let slot = extents.entry(loc.seg_id).or_insert(0);
                if end > *slot {
                    *slot = end;
                }
            }
        }
        for run in &tbl.runs {
            for (&seg_id, &end) in &run.seg_extents {
                let slot = extents.entry(seg_id).or_insert(0);
                if end > *slot {
                    *slot = end;
                }
            }
        }
    }
    Ok(extents)
}

fn account_preflight_put(
    op_count: &mut usize,
    frame_len: &mut u64,
    klen: usize,
    vlen: usize,
) -> Result<u64, StoreError> {
    *op_count = op_count
        .checked_add(1)
        .ok_or_else(|| StoreError::Custom("WAL op count overflow".to_string()))?;
    if *op_count > MAX_WAL_OPS_PER_FRAME {
        return Err(StoreError::Custom(format!(
            "WAL batch operation count exceeds MAX_WAL_OPS_PER_FRAME ({MAX_WAL_OPS_PER_FRAME})"
        )));
    }
    let _ = u32::try_from(klen)
        .map_err(|_| StoreError::Custom("WAL key exceeds u32::MAX".to_string()))?;
    let vlen_u32 = u32::try_from(vlen)
        .map_err(|_| StoreError::Custom("WAL value exceeds u32::MAX".to_string()))?;
    if vlen > INLINE_VALUE_THRESHOLD && vlen_u32 > MAX_RECORD_VALUE_BYTES {
        return Err(StoreError::Custom(format!(
            "value length {vlen} exceeds MAX_RECORD_VALUE_BYTES ({MAX_RECORD_VALUE_BYTES})"
        )));
    }
    let wal_op_bytes: u64 = if vlen <= INLINE_VALUE_THRESHOLD {
        10u64
            .checked_add(klen as u64)
            .and_then(|n| n.checked_add(vlen as u64))
            .ok_or_else(|| StoreError::Custom("WAL op size overflow".to_string()))?
    } else {
        // tag(1) + table_id(1) + klen(4) + seg_id(4) + offset(8) + len(4) + crc(4) + key
        26u64
            .checked_add(klen as u64)
            .ok_or_else(|| StoreError::Custom("WAL op size overflow".to_string()))?
    };
    *frame_len = frame_len
        .checked_add(wal_op_bytes)
        .ok_or_else(|| StoreError::Custom("WAL frame size overflow".to_string()))?;
    projected_entry_manifest_bytes(klen, vlen)
}

/// Merges `[start, end)` into a set of disjoint half-open intervals `ranges` (`start -> end`)
/// and returns ONLY the sub-intervals of `[start, end)` that were NOT already covered.
/// Guarantees every underlying index key is scanned at most once across an entire batch even
/// under arbitrarily many overlapping `DeleteRange` operations.
fn merge_deleted_range_uncovered(
    ranges: &mut BTreeMap<Vec<u8>, Vec<u8>>,
    start: Vec<u8>,
    end: Vec<u8>,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    if start >= end {
        return Vec::new();
    }
    let mut uncovered = Vec::new();
    let mut merged_start = start.clone();
    let mut merged_end = end.clone();
    let mut cur = start;
    let mut to_remove = Vec::new();

    // Check one interval strictly before `cur` whose end might overlap or touch `cur`.
    if let Some((prev_s, prev_e)) = ranges.range(..=cur.clone()).next_back()
        && prev_e.as_slice() >= cur.as_slice()
    {
        merged_start = prev_s.clone();
        if prev_e.as_slice() >= merged_end.as_slice() {
            // Entire `[start, end)` is already covered!
            return Vec::new();
        }
        cur = prev_e.clone();
        to_remove.push(prev_s.clone());
    }

    // Walk overlapping/adjacent intervals starting in `[cur, end]`.
    for (iv_s, iv_e) in ranges.range(cur.clone()..=end.clone()) {
        if iv_s.as_slice() > cur.as_slice() {
            uncovered.push((cur.clone(), iv_s.clone()));
        }
        if iv_e.as_slice() > merged_end.as_slice() {
            merged_end = iv_e.clone();
        }
        if iv_e.as_slice() > cur.as_slice() {
            cur = iv_e.clone();
        }
        to_remove.push(iv_s.clone());
    }
    if cur < end {
        uncovered.push((cur, end));
    }
    for k in to_remove {
        ranges.remove(&k);
    }
    ranges.insert(merged_start, merged_end);
    uncovered
}

fn is_key_in_deleted_ranges(ranges: &BTreeMap<Vec<u8>, Vec<u8>>, key: &[u8]) -> bool {
    ranges
        .range::<[u8], _>((std::ops::Bound::Unbounded, std::ops::Bound::Included(key)))
        .next_back()
        .is_some_and(|(_, iv_end)| key < iv_end.as_slice())
}

/// Validates exact WAL frame length, op count, key/value bounds, and exact net projected
/// `manifest.bin` size BEFORE writing any cold segment or WAL bytes so oversized or uncompactable
/// batches fail cleanly with zero disk side effects while same-size overwrites and deletions near
/// the 512 MiB ceiling succeed in strictly sub-quadratic amortized time.
fn preflight_batch_limits(
    index: &IndexState,
    ops: &[PendingOp],
    resolved_merges: &[Vec<u8>],
) -> Result<(u64, u64), StoreError> {
    let mut op_count: usize = 0;
    // Frame header (12) + payload seq(8) + op_count(4)
    let mut frame_len: u64 = (WAL_FRAME_HEADER_LEN as u64) + 12;
    let mut merge_idx: usize = 0;

    let mut projected_table_bytes = index.table_manifest_bytes;
    let mut cleared = [false; NUM_STORED_TABLES];
    let mut overlay: [BTreeMap<Vec<u8>, Option<u64>>; NUM_STORED_TABLES] =
        std::array::from_fn(|_| BTreeMap::new());
    let mut deleted_base_ranges: [BTreeMap<Vec<u8>, Vec<u8>>; NUM_STORED_TABLES] =
        std::array::from_fn(|_| BTreeMap::new());
    let mut projected_range_deletes: [BTreeMap<Vec<u8>, Vec<u8>>; NUM_STORED_TABLES] =
        std::array::from_fn(|tid| index.tables[tid].range_deletes.clone());
    let mut projected_range_del_bytes: [u64; NUM_STORED_TABLES] = std::array::from_fn(|tid| {
        index.tables[tid]
            .range_deletes
            .iter()
            .map(|(s, e)| range_delete_manifest_bytes(s, e))
            .fold(0u64, u64::saturating_add)
    });

    let current_entry_size = |tid: usize,
                              key: &[u8],
                              overlay: &[BTreeMap<Vec<u8>, Option<u64>>; NUM_STORED_TABLES],
                              cleared: &[bool; NUM_STORED_TABLES],
                              deleted_ranges: &[BTreeMap<Vec<u8>, Vec<u8>>; NUM_STORED_TABLES]|
     -> Option<u64> {
        if let Some(&opt) = overlay[tid].get(key) {
            opt
        } else if cleared[tid] || is_key_in_deleted_ranges(&deleted_ranges[tid], key) {
            None
        } else {
            index.tables[tid]
                .mem
                .get(key)
                .map(|e| entry_manifest_bytes(key.len(), e))
        }
    };

    for op in ops {
        match op {
            PendingOp::PutBatch(tid, batch) => {
                let tid = *tid;
                for (k, v) in batch {
                    let new_sz =
                        account_preflight_put(&mut op_count, &mut frame_len, k.len(), v.len())?;
                    if let Some(old_sz) =
                        current_entry_size(tid, k, &overlay, &cleared, &deleted_base_ranges)
                    {
                        projected_table_bytes[tid] =
                            projected_table_bytes[tid].saturating_sub(old_sz);
                    }
                    projected_table_bytes[tid] = projected_table_bytes[tid]
                        .checked_add(new_sz)
                        .ok_or_else(|| {
                            StoreError::Custom("manifest capacity overflow".to_string())
                        })?;
                    overlay[tid].insert(k.clone(), Some(new_sz));
                }
            }
            PendingOp::Merge(tid, k, _) => {
                let tid = *tid;
                let merged = resolved_merges.get(merge_idx).ok_or_else(|| {
                    StoreError::Custom("internal error: resolved merge count mismatch".to_string())
                })?;
                merge_idx += 1;
                let new_sz =
                    account_preflight_put(&mut op_count, &mut frame_len, k.len(), merged.len())?;
                if let Some(old_sz) =
                    current_entry_size(tid, k, &overlay, &cleared, &deleted_base_ranges)
                {
                    projected_table_bytes[tid] = projected_table_bytes[tid].saturating_sub(old_sz);
                }
                projected_table_bytes[tid] = projected_table_bytes[tid]
                    .checked_add(new_sz)
                    .ok_or_else(|| StoreError::Custom("manifest capacity overflow".to_string()))?;
                overlay[tid].insert(k.clone(), Some(new_sz));
            }
            PendingOp::Delete(tid, k) => {
                let tid = *tid;
                op_count = op_count
                    .checked_add(1)
                    .ok_or_else(|| StoreError::Custom("WAL op count overflow".to_string()))?;
                if op_count > MAX_WAL_OPS_PER_FRAME {
                    return Err(StoreError::Custom(format!(
                        "WAL batch operation count exceeds MAX_WAL_OPS_PER_FRAME ({MAX_WAL_OPS_PER_FRAME})"
                    )));
                }
                let _ = u32::try_from(k.len())
                    .map_err(|_| StoreError::Custom("WAL key exceeds u32::MAX".to_string()))?;
                frame_len = frame_len
                    .checked_add(6u64.saturating_add(k.len() as u64))
                    .ok_or_else(|| StoreError::Custom("WAL frame size overflow".to_string()))?;
                if let Some(old_sz) =
                    current_entry_size(tid, k, &overlay, &cleared, &deleted_base_ranges)
                {
                    projected_table_bytes[tid] = projected_table_bytes[tid].saturating_sub(old_sz);
                }
                let has_ssts = !cleared[tid] && !index.tables[tid].runs.is_empty();
                if has_ssts && !is_key_in_range_deletes(&projected_range_deletes[tid], k) {
                    let tomb_sz = entry_manifest_bytes(k.len(), &SstEntry::Tombstone);
                    projected_table_bytes[tid] = projected_table_bytes[tid]
                        .checked_add(tomb_sz)
                        .ok_or_else(|| {
                            StoreError::Custom("manifest capacity overflow".to_string())
                        })?;
                    overlay[tid].insert(k.clone(), Some(tomb_sz));
                } else {
                    overlay[tid].insert(k.clone(), None);
                }
            }
            PendingOp::DeleteRange(tid, s, e) => {
                let tid = *tid;
                op_count = op_count
                    .checked_add(1)
                    .ok_or_else(|| StoreError::Custom("WAL op count overflow".to_string()))?;
                if op_count > MAX_WAL_OPS_PER_FRAME {
                    return Err(StoreError::Custom(format!(
                        "WAL batch operation count exceeds MAX_WAL_OPS_PER_FRAME ({MAX_WAL_OPS_PER_FRAME})"
                    )));
                }
                let _ = u32::try_from(s.len()).map_err(|_| {
                    StoreError::Custom("WAL range start exceeds u32::MAX".to_string())
                })?;
                let _ = u32::try_from(e.len()).map_err(|_| {
                    StoreError::Custom("WAL range end exceeds u32::MAX".to_string())
                })?;
                frame_len = frame_len
                    .checked_add(10u64.saturating_add((s.len() + e.len()) as u64))
                    .ok_or_else(|| StoreError::Custom("WAL frame size overflow".to_string()))?;
                if s < e {
                    if !cleared[tid] {
                        let uncovered = merge_deleted_range_uncovered(
                            &mut deleted_base_ranges[tid],
                            s.clone(),
                            e.clone(),
                        );
                        for (sub_s, sub_e) in uncovered {
                            let start_box: Box<[u8]> = sub_s.into_boxed_slice();
                            let end_box: Box<[u8]> = sub_e.into_boxed_slice();
                            for (bk, bentry) in index.tables[tid].mem.range(start_box..end_box) {
                                if !overlay[tid].contains_key(bk.as_ref()) {
                                    projected_table_bytes[tid] = projected_table_bytes[tid]
                                        .saturating_sub(entry_manifest_bytes(bk.len(), bentry));
                                }
                            }
                        }
                        if !index.tables[tid].runs.is_empty() {
                            let _ = merge_deleted_range_uncovered(
                                &mut projected_range_deletes[tid],
                                s.clone(),
                                e.clone(),
                            );
                            let new_rd_bytes: u64 = projected_range_deletes[tid]
                                .iter()
                                .map(|(rs, re)| range_delete_manifest_bytes(rs, re))
                                .fold(0u64, u64::saturating_add);
                            projected_table_bytes[tid] = projected_table_bytes[tid]
                                .saturating_sub(projected_range_del_bytes[tid])
                                .checked_add(new_rd_bytes)
                                .ok_or_else(|| {
                                    StoreError::Custom("manifest capacity overflow".to_string())
                                })?;
                            projected_range_del_bytes[tid] = new_rd_bytes;
                        }
                    }
                    let matched_overlay: Vec<Vec<u8>> = overlay[tid]
                        .range(s.clone()..e.clone())
                        .map(|(k, _)| k.clone())
                        .collect();
                    for ok in matched_overlay {
                        if let Some(Some(sz)) = overlay[tid].remove(&ok) {
                            projected_table_bytes[tid] =
                                projected_table_bytes[tid].saturating_sub(sz);
                        }
                    }
                }
            }
            PendingOp::ClearTable(tid) => {
                let tid = *tid;
                op_count = op_count
                    .checked_add(1)
                    .ok_or_else(|| StoreError::Custom("WAL op count overflow".to_string()))?;
                if op_count > MAX_WAL_OPS_PER_FRAME {
                    return Err(StoreError::Custom(format!(
                        "WAL batch operation count exceeds MAX_WAL_OPS_PER_FRAME ({MAX_WAL_OPS_PER_FRAME})"
                    )));
                }
                frame_len = frame_len
                    .checked_add(2)
                    .ok_or_else(|| StoreError::Custom("WAL frame size overflow".to_string()))?;
                projected_table_bytes[tid] = 0;
                overlay[tid].clear();
                deleted_base_ranges[tid].clear();
                projected_range_deletes[tid].clear();
                projected_range_del_bytes[tid] = 0;
                cleared[tid] = true;
            }
        }
    }

    if frame_len.saturating_add(SYNC_BARRIER_HEADROOM_BYTES) > MAX_WAL_FILE_BYTES {
        return Err(StoreError::Custom(format!(
            "WAL batch frame ({frame_len} bytes) exceeds MAX_WAL_FILE_BYTES ({MAX_WAL_FILE_BYTES} bytes)"
        )));
    }
    let mut projected_total = MANIFEST_BASE_BYTES;
    for tb in projected_table_bytes {
        projected_total = projected_total
            .checked_add(tb)
            .ok_or_else(|| StoreError::Custom("manifest capacity overflow".to_string()))?;
    }
    if projected_total > MAX_MANIFEST_FILE_BYTES {
        return Err(StoreError::Custom(format!(
            "batch would produce manifest.bin of {projected_total} bytes, exceeding MAX_MANIFEST_FILE_BYTES ({MAX_MANIFEST_FILE_BYTES} bytes)"
        )));
    }
    Ok((frame_len, projected_total))
}

fn encode_wal_frame(seq: u64, ops: &[WalOp]) -> Result<Vec<u8>, StoreError> {
    if ops.len() > MAX_WAL_OPS_PER_FRAME {
        return Err(StoreError::Custom(format!(
            "WAL batch operation count {} exceeds MAX_WAL_OPS_PER_FRAME ({MAX_WAL_OPS_PER_FRAME})",
            ops.len()
        )));
    }
    let op_count = u32::try_from(ops.len())
        .map_err(|_| StoreError::Custom("WAL batch exceeds u32::MAX operations".to_string()))?;
    let initial_cap = 12usize.saturating_add(ops.len().min(4096).saturating_mul(48));
    let mut payload = Vec::with_capacity(initial_cap);
    payload.extend_from_slice(&seq.to_le_bytes());
    payload.extend_from_slice(&op_count.to_le_bytes());
    for op in ops {
        match op {
            WalOp::PutInline {
                table_id,
                key,
                value,
            } => {
                let klen = u32::try_from(key.len())
                    .map_err(|_| StoreError::Custom("WAL key exceeds u32::MAX".to_string()))?;
                let vlen = u32::try_from(value.len())
                    .map_err(|_| StoreError::Custom("WAL value exceeds u32::MAX".to_string()))?;
                payload.push(WAL_OP_PUT_INLINE);
                payload.push(*table_id as u8);
                payload.extend_from_slice(&klen.to_le_bytes());
                payload.extend_from_slice(&vlen.to_le_bytes());
                payload.extend_from_slice(key);
                payload.extend_from_slice(value);
            }
            WalOp::PutSegment { table_id, key, loc } => {
                let klen = u32::try_from(key.len())
                    .map_err(|_| StoreError::Custom("WAL key exceeds u32::MAX".to_string()))?;
                payload.push(WAL_OP_PUT_SEGMENT);
                payload.push(*table_id as u8);
                payload.extend_from_slice(&klen.to_le_bytes());
                payload.extend_from_slice(&loc.seg_id.to_le_bytes());
                payload.extend_from_slice(&loc.offset.to_le_bytes());
                payload.extend_from_slice(&loc.len.to_le_bytes());
                payload.extend_from_slice(&loc.crc32c.to_le_bytes());
                payload.extend_from_slice(key);
            }
            WalOp::Delete { table_id, key } => {
                let klen = u32::try_from(key.len())
                    .map_err(|_| StoreError::Custom("WAL key exceeds u32::MAX".to_string()))?;
                payload.push(WAL_OP_DELETE);
                payload.push(*table_id as u8);
                payload.extend_from_slice(&klen.to_le_bytes());
                payload.extend_from_slice(key);
            }
            WalOp::DeleteRange {
                table_id,
                start,
                end,
            } => {
                let slen = u32::try_from(start.len()).map_err(|_| {
                    StoreError::Custom("WAL range start exceeds u32::MAX".to_string())
                })?;
                let elen = u32::try_from(end.len()).map_err(|_| {
                    StoreError::Custom("WAL range end exceeds u32::MAX".to_string())
                })?;
                payload.push(WAL_OP_DELETE_RANGE);
                payload.push(*table_id as u8);
                payload.extend_from_slice(&slen.to_le_bytes());
                payload.extend_from_slice(&elen.to_le_bytes());
                payload.extend_from_slice(start);
                payload.extend_from_slice(end);
            }
            WalOp::ClearTable { table_id } => {
                payload.push(WAL_OP_CLEAR_TABLE);
                payload.push(*table_id as u8);
            }
            WalOp::SyncBarrier => {
                payload.push(WAL_OP_SYNC_BARRIER);
                payload.push(0);
            }
        }
    }

    let payload_len = u32::try_from(payload.len())
        .map_err(|_| StoreError::Custom("WAL frame exceeds u32::MAX bytes".to_string()))?;
    let crc = crc32c(&payload);
    let mut frame = Vec::with_capacity(WAL_FRAME_HEADER_LEN + payload.len());
    frame.extend_from_slice(&WAL_MAGIC);
    frame.extend_from_slice(&payload_len.to_le_bytes());
    frame.extend_from_slice(&crc.to_le_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

fn decode_wal_payload(payload: &[u8]) -> Result<(u64, Vec<WalOp>), StoreError> {
    let mut cur = ByteCursor::new(payload);
    let seq = cur.read_u64()?;
    let op_count = cur.read_u32()? as usize;
    if op_count > MAX_WAL_OPS_PER_FRAME {
        return Err(StoreError::Custom(format!(
            "corrupt WAL frame: op_count {op_count} exceeds MAX_WAL_OPS_PER_FRAME ({MAX_WAL_OPS_PER_FRAME})"
        )));
    }
    let mut ops = Vec::with_capacity(op_count.min(4096));
    for _ in 0..op_count {
        let tag = cur.read_u8()?;
        let table_id = cur.read_u8()? as usize;
        if tag == WAL_OP_SYNC_BARRIER {
            if table_id != 0 {
                return Err(StoreError::Custom(format!(
                    "corrupt WAL sync barrier table_id {table_id}"
                )));
            }
            ops.push(WalOp::SyncBarrier);
            continue;
        }
        if table_id >= NUM_STORED_TABLES {
            return Err(StoreError::Custom(format!(
                "corrupt WAL table_id {table_id} >= {NUM_STORED_TABLES}"
            )));
        }
        match tag {
            WAL_OP_PUT_INLINE => {
                let klen = cur.read_u32()? as usize;
                let vlen = cur.read_u32()? as usize;
                if vlen > INLINE_VALUE_THRESHOLD {
                    return Err(StoreError::Custom(format!(
                        "corrupt WAL inline value length {vlen} > {INLINE_VALUE_THRESHOLD}"
                    )));
                }
                let key = cur.read_bytes(klen)?.to_vec();
                let value = cur.read_bytes(vlen)?.to_vec();
                ops.push(WalOp::PutInline {
                    table_id,
                    key,
                    value,
                });
            }
            WAL_OP_PUT_SEGMENT => {
                let klen = cur.read_u32()? as usize;
                let seg_id = cur.read_u32()?;
                let offset = cur.read_u64()?;
                let len = cur.read_u32()?;
                let crc = cur.read_u32()?;
                if len > MAX_RECORD_VALUE_BYTES {
                    return Err(StoreError::Custom(format!(
                        "corrupt WAL segment record length {len} exceeds limit"
                    )));
                }
                let key = cur.read_bytes(klen)?.to_vec();
                ops.push(WalOp::PutSegment {
                    table_id,
                    key,
                    loc: ValueLoc {
                        seg_id,
                        offset,
                        len,
                        crc32c: crc,
                    },
                });
            }
            WAL_OP_DELETE => {
                let klen = cur.read_u32()? as usize;
                let key = cur.read_bytes(klen)?.to_vec();
                ops.push(WalOp::Delete { table_id, key });
            }
            WAL_OP_DELETE_RANGE => {
                let slen = cur.read_u32()? as usize;
                let elen = cur.read_u32()? as usize;
                let start = cur.read_bytes(slen)?.to_vec();
                let end = cur.read_bytes(elen)?.to_vec();
                ops.push(WalOp::DeleteRange {
                    table_id,
                    start,
                    end,
                });
            }
            WAL_OP_CLEAR_TABLE => {
                ops.push(WalOp::ClearTable { table_id });
            }
            other => {
                return Err(StoreError::Custom(format!("corrupt WAL op tag {other}")));
            }
        }
    }
    if !cur.is_empty() {
        return Err(StoreError::Custom(
            "trailing unparsed bytes inside WAL frame".to_string(),
        ));
    }
    Ok((seq, ops))
}

#[allow(clippy::type_complexity, clippy::too_many_arguments)]
fn write_manifest_streaming_in(
    history_dir: &HistoryDirHandle,
    tmp_name: &str,
    index: &IndexState,
    next_wal_id: u64,
    next_seq: u64,
    active_seg_id: u32,
    next_sst_id: u64,
    created_tmp: Option<&mut bool>,
    #[cfg(unix)] on_created: Option<&mut dyn FnMut((u64, u64))>,
) -> Result<(File, Option<(u64, u64)>, u64), StoreError> {
    // Exclusive creation (`create_new`) relative to the pinned `history_dir` prevents overwriting
    // or following a pre-existing alias.
    let tmp_disp = history_dir.entry_display(tmp_name);
    let file = history_dir.create_new_rw(tmp_name)?;
    if let Some(flag) = created_tmp {
        *flag = true;
    }
    #[cfg(unix)]
    if let Some(cb) = on_created {
        use std::os::unix::fs::MetadataExt;
        let m = file.metadata().map_err(|e| {
            StoreError::Custom(format!(
                "failed fstat newly created {}: {e}",
                tmp_disp.display()
            ))
        })?;
        cb((m.dev(), m.ino()));
    }
    let mut w = Crc32cWriter::new(
        BufWriter::with_capacity(256 * 1024, file),
        MAX_MANIFEST_FILE_BYTES,
    );

    w.write_all_checked(&MANIFEST_MAGIC)?;
    let has_archive = index.tables.iter().any(|tbl| tbl.has_archive());
    let version = if has_archive {
        MANIFEST_VERSION_ARCHIVE
    } else {
        MANIFEST_VERSION
    };
    w.write_all_checked(&version.to_le_bytes())?;
    w.write_all_checked(&next_wal_id.to_le_bytes())?;
    w.write_all_checked(&next_seq.to_le_bytes())?;
    w.write_all_checked(&active_seg_id.to_le_bytes())?;
    w.write_all_checked(&(NUM_STORED_TABLES as u32).to_le_bytes())?;
    w.write_all_checked(&next_sst_id.to_le_bytes())?;

    for tbl in &index.tables {
        let mem_count = u64::try_from(tbl.mem.len())
            .map_err(|_| StoreError::Custom("manifest table entry count overflow".to_string()))?;
        let rd_count = u32::try_from(tbl.range_deletes.len())
            .map_err(|_| StoreError::Custom("manifest range_deletes count overflow".to_string()))?;
        let run_count = u32::try_from(tbl.runs.len())
            .map_err(|_| StoreError::Custom("manifest run count overflow".to_string()))?;
        w.write_all_checked(&mem_count.to_le_bytes())?;
        w.write_all_checked(&rd_count.to_le_bytes())?;
        w.write_all_checked(&run_count.to_le_bytes())?;

        for (k, entry) in &tbl.mem {
            let klen = u32::try_from(k.len())
                .map_err(|_| StoreError::Custom("manifest key exceeds u32::MAX".to_string()))?;
            w.write_all_checked(&klen.to_le_bytes())?;
            w.write_all_checked(k)?;
            match entry {
                SstEntry::Inline(v) => {
                    let vlen = u32::try_from(v.len()).map_err(|_| {
                        StoreError::Custom("manifest inline value exceeds u32::MAX".to_string())
                    })?;
                    w.write_all_checked(&[ENTRY_TAG_INLINE])?;
                    w.write_all_checked(&vlen.to_le_bytes())?;
                    w.write_all_checked(v)?;
                }
                SstEntry::Segment(loc) => {
                    w.write_all_checked(&[ENTRY_TAG_SEGMENT])?;
                    w.write_all_checked(&loc.seg_id.to_le_bytes())?;
                    w.write_all_checked(&loc.offset.to_le_bytes())?;
                    w.write_all_checked(&loc.len.to_le_bytes())?;
                    w.write_all_checked(&loc.crc32c.to_le_bytes())?;
                }
                SstEntry::Tombstone => {
                    w.write_all_checked(&[ENTRY_TAG_TOMBSTONE])?;
                }
            }
        }
        for (start, end) in &tbl.range_deletes {
            let slen = u32::try_from(start.len()).map_err(|_| {
                StoreError::Custom("manifest range_delete start exceeds u32::MAX".to_string())
            })?;
            let elen = u32::try_from(end.len()).map_err(|_| {
                StoreError::Custom("manifest range_delete end exceeds u32::MAX".to_string())
            })?;
            w.write_all_checked(&slen.to_le_bytes())?;
            w.write_all_checked(start)?;
            w.write_all_checked(&elen.to_le_bytes())?;
            w.write_all_checked(end)?;
        }
        for run in &tbl.runs {
            run.encode(|chunk| w.write_all_checked(chunk))?;
        }
    }

    let (buf_writer, expected_len) = w.finish()?;
    let file = buf_writer
        .into_inner()
        .map_err(|e| StoreError::Custom(format!("failed flushing {}: {e}", tmp_disp.display())))?;
    file.sync_all()
        .map_err(|e| StoreError::Custom(format!("failed fsyncing {}: {e}", tmp_disp.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| StoreError::Custom(format!("failed fstat {}: {e}", tmp_disp.display())))?;
    if meta.len() != expected_len {
        return Err(StoreError::Custom(format!(
            "manifest temp file {} length {} != independently streamed length {expected_len}",
            tmp_disp.display(),
            meta.len()
        )));
    }
    #[cfg(unix)]
    let file_id = {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino()))
    };
    #[cfg(not(unix))]
    let file_id = None;
    Ok((file, file_id, expected_len))
}

struct ManifestMeta {
    next_wal_id: u64,
    next_seq: u64,
    active_seg_id: u32,
    next_sst_id: u64,
    version: u32,
}

fn decode_manifest(bytes: &[u8]) -> Result<(IndexState, ManifestMeta), StoreError> {
    if bytes.len() < 4 + 4 + 8 + 8 + 4 + 4 + 4 {
        return Err(StoreError::Custom(
            "corrupt manifest.bin: truncated file".to_string(),
        ));
    }
    let (body, crc_slice) = bytes.split_at(bytes.len() - 4);
    let stored_crc = u32::from_le_bytes([crc_slice[0], crc_slice[1], crc_slice[2], crc_slice[3]]);
    let actual_crc = crc32c(body);
    if actual_crc != stored_crc {
        return Err(StoreError::Custom(format!(
            "corrupt manifest.bin: CRC32C mismatch (expected {stored_crc:#010x}, got {actual_crc:#010x})"
        )));
    }
    let mut cur = ByteCursor::new(body);
    let magic = cur.read_bytes(4)?;
    if magic != MANIFEST_MAGIC {
        return Err(StoreError::Custom(
            "corrupt manifest.bin: bad magic".to_string(),
        ));
    }
    let version = cur.read_u32()?;
    if !(MANIFEST_VERSION_V2..=MANIFEST_VERSION_ARCHIVE).contains(&version) {
        return Err(StoreError::Custom(format!(
            "unsupported manifest.bin version {version}"
        )));
    }
    let next_wal_id = cur.read_u64()?;
    let next_seq = cur.read_u64()?;
    let active_seg_id = cur.read_u32()?;
    let num_tables = cur.read_u32()? as usize;
    if num_tables != NUM_STORED_TABLES {
        return Err(StoreError::Custom(format!(
            "corrupt manifest.bin: expected {NUM_STORED_TABLES} tables, got {num_tables}"
        )));
    }
    let next_sst_id = if version >= MANIFEST_VERSION_V3 {
        cur.read_u64()?
    } else {
        1
    };

    let mut index = IndexState::default();
    let mut seen_sst_ids: HashSet<u64> = HashSet::new();
    let mut archives: Vec<(u64, u8)> = Vec::new();
    for (tid, tbl_arc) in index.tables.iter_mut().enumerate() {
        let mem_count = usize::try_from(cur.read_u64()?)
            .map_err(|_| StoreError::Custom("manifest entry count exceeds usize".to_string()))?;
        // Runs since v4, single SSTs in v3.
        let (rd_count, run_count) = if version >= MANIFEST_VERSION_V3 {
            (cur.read_u32()? as usize, cur.read_u32()? as usize)
        } else {
            (0usize, 0usize)
        };
        let tbl = Arc::make_mut(tbl_arc);
        let mut tbl_bytes: u64 = 0;
        for _ in 0..mem_count {
            let klen = cur.read_u32()? as usize;
            let key: Box<[u8]> = cur.read_bytes(klen)?.into();
            let tag = cur.read_u8()?;
            let entry = match tag {
                ENTRY_TAG_INLINE => {
                    let vlen = cur.read_u32()? as usize;
                    if vlen > INLINE_VALUE_THRESHOLD {
                        return Err(StoreError::Custom(format!(
                            "corrupt manifest.bin: inline value length {vlen} > {INLINE_VALUE_THRESHOLD}"
                        )));
                    }
                    SstEntry::Inline(cur.read_bytes(vlen)?.into())
                }
                ENTRY_TAG_SEGMENT => {
                    let seg_id = cur.read_u32()?;
                    let offset = cur.read_u64()?;
                    let len = cur.read_u32()?;
                    let crc = cur.read_u32()?;
                    if len > MAX_RECORD_VALUE_BYTES {
                        return Err(StoreError::Custom(format!(
                            "corrupt manifest.bin: segment record length {len} exceeds limit"
                        )));
                    }
                    SstEntry::Segment(ValueLoc {
                        seg_id,
                        offset,
                        len,
                        crc32c: crc,
                    })
                }
                ENTRY_TAG_TOMBSTONE if version >= MANIFEST_VERSION_V3 => SstEntry::Tombstone,
                other => {
                    return Err(StoreError::Custom(format!(
                        "corrupt manifest.bin entry tag {other}"
                    )));
                }
            };
            let add_bytes = entry_manifest_bytes(klen, &entry);
            if let Some(old) = tbl.mem.insert(key, entry) {
                tbl_bytes = tbl_bytes.saturating_sub(entry_manifest_bytes(klen, &old));
            }
            tbl_bytes = tbl_bytes.saturating_add(add_bytes);
        }
        let mut prev_rd_end: Option<Vec<u8>> = None;
        for _ in 0..rd_count {
            let slen = cur.read_u32()? as usize;
            let start = cur.read_bytes(slen)?.to_vec();
            let elen = cur.read_u32()? as usize;
            let end = cur.read_bytes(elen)?.to_vec();
            if start >= end {
                return Err(StoreError::Custom(
                    "corrupt manifest.bin: range_delete start >= end".to_string(),
                ));
            }
            if let Some(ref prev_end) = prev_rd_end
                && start < *prev_end
            {
                return Err(StoreError::Custom(
                    "corrupt manifest.bin: overlapping or unsorted range_deletes".to_string(),
                ));
            }
            tbl_bytes = tbl_bytes.saturating_add(range_delete_manifest_bytes(&start, &end));
            prev_rd_end = Some(end.clone());
            tbl.range_deletes.insert(start, end);
        }
        let mut rem = cur.remaining();
        let start_len = rem.len();
        if version == MANIFEST_VERSION_V3 {
            let mut ssts = Vec::new();
            for _ in 0..run_count {
                ssts.push(SstMeta::decode_v3(&mut rem)?);
            }
            tbl.runs = runs_from_v3(ssts, DEFAULT_SST_FLUSH_THRESHOLD_ENTRIES as u64);
        } else {
            for _ in 0..run_count {
                tbl.runs.push(Arc::new(SstRun::decode(&mut rem)?));
            }
        }
        let consumed = start_len - rem.len();
        let _ = cur.read_bytes(consumed)?;
        validate_runs(&tbl.runs)?;
        for sst in tbl.runs.iter().flat_map(|run| &run.files) {
            if usize::from(sst.table_id) != tid {
                return Err(StoreError::Custom(format!(
                    "corrupt manifest.bin: SST idx-{:06}.sst table_id {} != {tid}",
                    sst.sst_id, sst.table_id
                )));
            }
            if sst.sst_id >= next_sst_id {
                return Err(StoreError::Custom(format!(
                    "corrupt manifest.bin: SST id {} >= next_sst_id {next_sst_id}",
                    sst.sst_id
                )));
            }
            if sst.is_archive && version < MANIFEST_VERSION_ARCHIVE {
                return Err(StoreError::Custom(
                    "corrupt manifest.bin: header archive in an old version".to_string(),
                ));
            }
            if sst.is_archive {
                archives.push((sst.sst_id, sst.table_id));
            } else if !seen_sst_ids.insert(sst.sst_id) {
                return Err(StoreError::Custom(format!(
                    "corrupt manifest.bin: duplicate SST id {}",
                    sst.sst_id
                )));
            }
        }
        for run in &tbl.runs {
            tbl_bytes = tbl_bytes.saturating_add(run.serialized_bytes());
        }
        index.table_manifest_bytes[tid] = tbl_bytes;
    }
    if !cur.is_empty() {
        return Err(StoreError::Custom(
            "corrupt manifest.bin: trailing unparsed bytes".to_string(),
        ));
    }
    archives.sort_unstable();
    let repeated = archives.windows(2).any(|pair| pair[0] == pair[1]);
    if repeated || archives.iter().any(|(id, _)| seen_sst_ids.contains(id)) {
        return Err(StoreError::Custom(
            "corrupt manifest.bin: duplicate header archive".to_string(),
        ));
    }

    Ok((
        index,
        ManifestMeta {
            version,
            next_wal_id,
            next_seq,
            active_seg_id,
            next_sst_id,
        },
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DurableMark {
    wal_id: u64,
    durable_len: u64,
    durable_seq: u64,
}

fn write_durable_mark_atomic(
    history_dir: &HistoryDirHandle,
    mark: DurableMark,
    #[cfg(unix)] parent_datadir_fd: Option<&rustix::fd::OwnedFd>,
    lock_guard: Option<&HistoryLockGuard>,
    #[cfg(unix)] on_created: Option<&mut dyn FnMut((u64, u64))>,
) -> Result<(Option<(u64, u64)>, u64), StoreError> {
    let mut buf = [0u8; DURABLE_RECORD_LEN];
    buf[0..4].copy_from_slice(&DURABLE_MAGIC);
    buf[4..12].copy_from_slice(&mark.wal_id.to_le_bytes());
    buf[12..20].copy_from_slice(&mark.durable_len.to_le_bytes());
    buf[20..28].copy_from_slice(&mark.durable_seq.to_le_bytes());
    let crc = crc32c(&buf[0..28]);
    buf[28..32].copy_from_slice(&crc.to_le_bytes());

    let tmp_name = "durable.bin.tmp";
    let mut f = history_dir.create_new_rw(tmp_name)?;
    #[cfg(unix)]
    let tmp_id = {
        use std::os::unix::fs::MetadataExt;
        let m = f.metadata().map_err(|e| {
            StoreError::Custom(format!(
                "failed fstat {}: {e}",
                history_dir.entry_display(tmp_name).display()
            ))
        })?;
        let id = (m.dev(), m.ino());
        if let Some(cb) = on_created {
            cb(id);
        }
        Some(id)
    };
    #[cfg(not(unix))]
    let tmp_id = None;
    if let Err(e) = f.write_all(&buf).and_then(|_| f.sync_all()) {
        drop(f);
        let _ = history_dir.remove_file_if_present(tmp_name);
        return Err(StoreError::Custom(format!(
            "failed writing/fsyncing {}: {e}",
            history_dir.entry_display(tmp_name).display()
        )));
    }
    let res = history_dir.publish_verified_temp_file(
        tmp_name,
        DURABLE_MARK_FILENAME,
        f,
        tmp_id,
        DURABLE_RECORD_LEN as u64,
        #[cfg(unix)]
        parent_datadir_fd,
        lock_guard,
    );
    if res.is_err() {
        let _ = history_dir.remove_file_if_present(tmp_name);
    }
    res
}

#[allow(clippy::type_complexity)]
fn read_durable_mark_with_identity(
    history_dir: &HistoryDirHandle,
) -> Result<(DurableMark, Option<(u64, u64)>, u64), StoreError> {
    let disp = history_dir.entry_display(DURABLE_MARK_FILENAME);
    if !history_dir.entry_exists(DURABLE_MARK_FILENAME)? {
        return Err(StoreError::Custom(format!(
            "corrupt EthrexDbChainHistory: missing {} in initialized directory {}",
            disp.display(),
            history_dir.path().display()
        )));
    }
    let (raw, durable_id, durable_len) =
        history_dir.read_bounded_file_with_identity(DURABLE_MARK_FILENAME, true, 64)?;
    if raw.len() != DURABLE_RECORD_LEN {
        return Err(StoreError::Custom(format!(
            "corrupt {}: expected {DURABLE_RECORD_LEN} bytes, got {}",
            disp.display(),
            raw.len()
        )));
    }
    if raw[0..4] != DURABLE_MAGIC {
        return Err(StoreError::Custom(format!(
            "corrupt {}: bad magic",
            disp.display()
        )));
    }
    let stored_crc = u32::from_le_bytes([raw[28], raw[29], raw[30], raw[31]]);
    let actual_crc = crc32c(&raw[0..28]);
    if stored_crc != actual_crc {
        return Err(StoreError::Custom(format!(
            "corrupt {}: CRC32C mismatch",
            disp.display()
        )));
    }
    Ok((
        DurableMark {
            wal_id: u64::from_le_bytes([
                raw[4], raw[5], raw[6], raw[7], raw[8], raw[9], raw[10], raw[11],
            ]),
            durable_len: u64::from_le_bytes([
                raw[12], raw[13], raw[14], raw[15], raw[16], raw[17], raw[18], raw[19],
            ]),
            durable_seq: u64::from_le_bytes([
                raw[20], raw[21], raw[22], raw[23], raw[24], raw[25], raw[26], raw[27],
            ]),
        },
        durable_id,
        durable_len,
    ))
}

const INIT_STAGING_PREFIX: &str = ".chain_history.init.";

/// Strictly matches the exact canonical decimal initializer staging grammar
/// `.chain_history.init.<pid>.<seq>` where `<pid>` is a canonical `u32` decimal (`pid.to_string()`)
/// and `<seq>` is a canonical `u64` decimal (`seq.to_string()`, no leading zeros such as `0001`),
/// so unrelated operator directories such as `.chain_history.init.backup/` or
/// `.chain_history.init.0001.0002/` are NEVER matched.
pub fn is_pure_rust_history_init_dirname(name: &str) -> bool {
    is_init_staging_dirname(name)
}

fn is_init_staging_dirname(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(INIT_STAGING_PREFIX) else {
        return false;
    };
    let mut parts = rest.split('.');
    let (Some(pid_str), Some(seq_str), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    if pid_str.is_empty()
        || seq_str.is_empty()
        || !pid_str.bytes().all(|b| b.is_ascii_digit())
        || !seq_str.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let (Ok(pid), Ok(seq)) = (pid_str.parse::<u32>(), seq_str.parse::<u64>()) else {
        return false;
    };
    pid.to_string() == pid_str && seq.to_string() == seq_str
}

#[cfg(not(unix))]
fn is_allowed_init_staging_file(name: &str) -> bool {
    matches!(
        name,
        FORMAT_ID_FILENAME
            | "seg-000000.dat"
            | "wal-000000.log"
            | "manifest.bin"
            | "manifest.bin.tmp"
            | DURABLE_MARK_FILENAME
            | "durable.bin.tmp"
    )
}

/// Validates that a matched `.chain_history.init.<pid>.<seq>` directory is private (`0o700` on
/// Unix) and contains ONLY the exact files produced by `initialize_fresh_history_dir` (empty, or a
/// single `chain_history/` subdirectory containing only initial regular files). Refuses and fails
/// closed if any unexpected file, symlink, or directory is present!
fn remove_verified_stale_init_staging_dir(
    #[cfg(unix)] datadir_fd: &rustix::fd::OwnedFd,
    datadir: &Path,
    name: &str,
) -> Result<(), StoreError> {
    #[cfg(unix)]
    {
        validate_or_remove_pure_rust_history_dir_at_fd(datadir_fd, datadir, name, true, true)?;
        rustix::fs::fsync(datadir_fd).map_err(|e| {
            StoreError::Custom(format!(
                "failed fsyncing datadir {} after stale init cleanup: {e}",
                datadir.display()
            ))
        })?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let outer = datadir.join(name);
        let meta = match fs::symlink_metadata(&outer) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(StoreError::Custom(format!(
                    "failed stating stale init dir {}: {e}",
                    outer.display()
                )));
            }
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return Err(StoreError::Custom(format!(
                "refusing to clean non-directory stale init path {}",
                outer.display()
            )));
        }
        // Validate EVERY outer entry AND every inner file BEFORE deleting a single file or dir!
        let mut inner_opt: Option<PathBuf> = None;
        for entry in fs::read_dir(&outer)
            .map_err(|e| StoreError::Custom(format!("failed reading {}: {e}", outer.display())))?
        {
            let entry =
                entry.map_err(|e| StoreError::Custom(format!("stale init entry error: {e}")))?;
            if entry.file_name() != CHAIN_HISTORY_SUBDIR || inner_opt.is_some() {
                return Err(StoreError::Custom(format!(
                    "refusing to delete stale init dir {}: unexpected entry",
                    outer.display()
                )));
            }
            inner_opt = Some(entry.path());
        }
        let mut inner_files = Vec::new();
        if let Some(ref inner) = inner_opt {
            let imeta = fs::symlink_metadata(inner).map_err(|e| {
                StoreError::Custom(format!("failed stating {}: {e}", inner.display()))
            })?;
            if imeta.file_type().is_symlink() || !imeta.file_type().is_dir() {
                return Err(StoreError::Custom(format!(
                    "refusing to clean stale init dir {}: unexpected non-dir",
                    outer.display()
                )));
            }
            for fe in fs::read_dir(inner).map_err(|e| {
                StoreError::Custom(format!("failed reading {}: {e}", inner.display()))
            })? {
                let fe = fe.map_err(|e| StoreError::Custom(format!("inner entry error: {e}")))?;
                let fname = fe.file_name();
                let Some(s) = fname.to_str() else {
                    return Err(StoreError::Custom(format!(
                        "refusing to delete stale init dir {}: non-UTF-8 file",
                        outer.display()
                    )));
                };
                if !is_allowed_init_staging_file(s) {
                    return Err(StoreError::Custom(format!(
                        "refusing to delete stale init dir {}: unexpected inner file '{s}'",
                        outer.display()
                    )));
                }
                let fmeta = fs::symlink_metadata(fe.path()).map_err(|e| {
                    StoreError::Custom(format!("failed stating {}: {e}", fe.path().display()))
                })?;
                if fmeta.file_type().is_symlink() || !fmeta.file_type().is_file() {
                    return Err(StoreError::Custom(format!(
                        "refusing to delete stale init dir {}: non-regular inner file '{s}'",
                        outer.display()
                    )));
                }
                inner_files.push(fe.path());
            }
        }
        if let Some(inner) = inner_opt {
            for fp in inner_files {
                fs::remove_file(&fp).map_err(|e| {
                    StoreError::Custom(format!("failed removing {}: {e}", fp.display()))
                })?;
            }
            fs::remove_dir(&inner).map_err(|e| {
                StoreError::Custom(format!("failed removing {}: {e}", inner.display()))
            })?;
        }
        fs::remove_dir(&outer)
            .map_err(|e| StoreError::Custom(format!("failed removing {}: {e}", outer.display())))
    }
}

#[cfg(unix)]
fn cleanup_stale_init_staging_dirs_at(
    datadir_fd: &rustix::fd::OwnedFd,
    datadir: &Path,
) -> Result<(), StoreError> {
    use rustix::fs::{Dir, Mode, OFlags, openat};
    let scan_fd = openat(
        datadir_fd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| {
        StoreError::Custom(format!(
            "failed reading datadir {} for stale init staging cleanup: {e}",
            datadir.display()
        ))
    })?;
    let mut iter = Dir::read_from(&scan_fd).map_err(|e| {
        StoreError::Custom(format!(
            "failed reading datadir {} for stale init staging cleanup: {e}",
            datadir.display()
        ))
    })?;
    let mut matched = Vec::new();
    while let Some(entry_res) = iter.read() {
        let entry =
            entry_res.map_err(|e| StoreError::Custom(format!("datadir entry error: {e}")))?;
        let bytes = entry.file_name().to_bytes();
        if let Ok(s) = std::str::from_utf8(bytes)
            && is_init_staging_dirname(s)
        {
            matched.push(s.to_string());
        }
    }
    drop(iter);
    drop(scan_fd);
    for s in matched {
        remove_verified_stale_init_staging_dir(datadir_fd, datadir, &s)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn cleanup_stale_init_staging_dirs(datadir: &Path) -> Result<(), StoreError> {
    let entries = match fs::read_dir(datadir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(StoreError::Custom(format!(
                "failed reading datadir {} for stale init staging cleanup: {e}",
                datadir.display()
            )));
        }
    };
    for entry in entries {
        let entry = entry.map_err(|e| StoreError::Custom(format!("datadir entry error: {e}")))?;
        let name = entry.file_name();
        if let Some(s) = name.to_str()
            && is_init_staging_dirname(s)
        {
            remove_verified_stale_init_staging_dir(datadir, s)?;
        }
    }
    Ok(())
}

/// Atomically initializes a brand-new `chain_history/` directory by staging ALL FIVE initial
/// files (`format.id`, `seg-000000.dat`, `wal-000000.log`, `manifest.bin`, `durable.bin`) inside
/// a private `0o700` dirfd-pinned staging directory, populating them strictly via a pinned
/// `HistoryDirHandle`, and atomically publishing via `renameat`. Returns the pinned live
/// `HistoryDirHandle` together with the exact `(dev, ino)` identities of `seg-000000.dat` and
/// `wal-000000.log` so subsequent opens enforce identity continuity with zero TOCTOU window.
#[allow(clippy::type_complexity)]
fn initialize_fresh_history_dir(
    #[cfg(unix)] datadir_fd: &rustix::fd::OwnedFd,
    history_dir: &Path,
    datadir: &Path,
    history_dir_existed_empty: bool,
) -> Result<
    (
        HistoryDirHandle,
        Option<(u64, u64)>,
        Option<(u64, u64)>,
        (Option<(u64, u64)>, u64),
        (Option<(u64, u64)>, u64),
        (Option<(u64, u64)>, u64),
    ),
    StoreError,
> {
    static INIT_STAGING_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = INIT_STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging_name = format!("{INIT_STAGING_PREFIX}{}.{seq}", std::process::id());
    #[cfg(unix)]
    let mut staging_outer = crate::store::PrivateStagingDir::create_in_parent_fd_pub(
        datadir_fd,
        datadir,
        &staging_name,
    )?;
    #[cfg(not(unix))]
    let mut staging_outer = crate::store::PrivateStagingDir::create(datadir, &staging_name)?;
    let staging_hist_path = staging_outer.path().join(CHAIN_HISTORY_SUBDIR);

    #[allow(clippy::type_complexity)]
    let stage_res: Result<
        (
            HistoryDirHandle,
            Option<(u64, u64)>,
            Option<(u64, u64)>,
            (Option<(u64, u64)>, u64),
            (Option<(u64, u64)>, u64),
            (Option<(u64, u64)>, u64),
        ),
        StoreError,
    > = (|| {
        #[cfg(unix)]
        let staging_hist = {
            let hist_fd = staging_outer.create_owned_subdir(CHAIN_HISTORY_SUBDIR)?;
            HistoryDirHandle::from_owned_fd(staging_hist_path.clone(), hist_fd)
        };
        #[cfg(not(unix))]
        let staging_hist = {
            fs::create_dir(&staging_hist_path).map_err(|e| {
                StoreError::Custom(format!(
                    "failed creating init staging dir {}: {e}",
                    staging_hist_path.display()
                ))
            })?;
            HistoryDirHandle::open_existing(&staging_hist_path)?
        };

        // 1. Write durable format identity header (`format.id`).
        let mut fmt_buf = [0u8; 12];
        fmt_buf[0..4].copy_from_slice(&FORMAT_MAGIC);
        fmt_buf[4..8].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        let fmt_crc = crc32c(&fmt_buf[0..8]);
        fmt_buf[8..12].copy_from_slice(&fmt_crc.to_le_bytes());
        let mut fmt_file = staging_hist.create_new_rw(FORMAT_ID_FILENAME)?;
        #[cfg(unix)]
        let format_id_ident = {
            use std::os::unix::fs::MetadataExt;
            let m = fmt_file.metadata().map_err(|e| {
                StoreError::Custom(format!("failed fstat initial {FORMAT_ID_FILENAME}: {e}"))
            })?;
            let id = (m.dev(), m.ino());
            staging_outer.register_owned_file_id(id);
            (Some(id), 12u64)
        };
        #[cfg(not(unix))]
        let format_id_ident = (None, 12u64);
        fmt_file.write_all(&fmt_buf).map_err(|e| {
            StoreError::Custom(format!(
                "failed writing {}: {e}",
                staging_hist.entry_display(FORMAT_ID_FILENAME).display()
            ))
        })?;
        fmt_file.sync_all().map_err(|e| {
            StoreError::Custom(format!(
                "failed fsyncing {}: {e}",
                staging_hist.entry_display(FORMAT_ID_FILENAME).display()
            ))
        })?;

        // 2. Create initial segment `seg-000000.dat` and empty WAL `wal-000000.log` and
        //    capture their exact `(dev, ino)` identities directly from the opened descriptors.
        let seg0 = staging_hist.create_new_rw(&segment_filename(0))?;
        #[cfg(unix)]
        let seg0_id = {
            use std::os::unix::fs::MetadataExt;
            let m = seg0.metadata().map_err(|e| {
                StoreError::Custom(format!("failed fstat initial seg-000000.dat: {e}"))
            })?;
            let id = (m.dev(), m.ino());
            staging_outer.register_owned_file_id(id);
            Some(id)
        };
        #[cfg(not(unix))]
        let seg0_id = None;
        seg0.sync_all().map_err(|e| {
            StoreError::Custom(format!("failed fsyncing initial seg-000000.dat: {e}"))
        })?;

        let wal0 = staging_hist.create_new_rw(&wal_filename(0))?;
        #[cfg(unix)]
        let wal0_id = {
            use std::os::unix::fs::MetadataExt;
            let m = wal0.metadata().map_err(|e| {
                StoreError::Custom(format!("failed fstat initial wal-000000.log: {e}"))
            })?;
            let id = (m.dev(), m.ino());
            staging_outer.register_owned_file_id(id);
            Some(id)
        };
        #[cfg(not(unix))]
        let wal0_id = None;
        wal0.sync_all().map_err(|e| {
            StoreError::Custom(format!("failed fsyncing initial wal-000000.log: {e}"))
        })?;

        // 3. Write & publish initial `manifest.bin` and `durable.bin` strictly via staging_hist.
        #[cfg(unix)]
        let mut reg_init_file = |id| staging_outer.register_owned_file_id(id);
        let (m_tmp_file, m_tmp_id, m_tmp_len) = write_manifest_streaming_in(
            &staging_hist,
            "manifest.bin.tmp",
            &IndexState::default(),
            0,
            1,
            0,
            1,
            None,
            #[cfg(unix)]
            Some(&mut reg_init_file),
        )?;
        let manifest_id = staging_hist.publish_verified_temp_file(
            "manifest.bin.tmp",
            "manifest.bin",
            m_tmp_file,
            m_tmp_id,
            m_tmp_len,
            #[cfg(unix)]
            None,
            None,
        )?;
        let durable_id = write_durable_mark_atomic(
            &staging_hist,
            DurableMark {
                wal_id: 0,
                durable_len: 0,
                durable_seq: 1,
            },
            #[cfg(unix)]
            None,
            None,
            #[cfg(unix)]
            Some(&mut reg_init_file),
        )?;

        staging_hist.fsync_dir()?;
        Ok((
            staging_hist,
            seg0_id,
            wal0_id,
            format_id_ident,
            manifest_id,
            durable_id,
        ))
    })();

    let (staged_handle, seg0_id, wal0_id, format_id_ident, manifest_id, durable_id) =
        match stage_res {
            Ok(v) => v,
            Err(err) => {
                let _ = staging_outer.cleanup();
                return Err(err);
            }
        };

    #[cfg(not(unix))]
    if history_dir_existed_empty {
        fs::remove_dir(history_dir).map_err(|e| {
            StoreError::Custom(format!(
                "failed removing empty pre-existing {}: {e}",
                history_dir.display()
            ))
        })?;
    }
    #[cfg(unix)]
    let _ = history_dir_existed_empty;

    #[cfg(unix)]
    let expected_hist_id = staged_handle.dir_identity()?;
    staging_outer.publish_inner_to_parent_leaf(
        CHAIN_HISTORY_SUBDIR,
        history_dir,
        #[cfg(unix)]
        expected_hist_id,
        #[cfg(unix)]
        None,
    )?;
    #[cfg(unix)]
    let live_handle = staged_handle.with_path(history_dir.to_path_buf());
    #[cfg(not(unix))]
    let live_handle = {
        drop(staged_handle);
        HistoryDirHandle::open_existing(history_dir)?
    };
    Ok((
        live_handle,
        seg0_id,
        wal0_id,
        format_id_ident,
        manifest_id,
        durable_id,
    ))
}

fn verify_format_id_with_identity(
    history_dir: &HistoryDirHandle,
) -> Result<(Option<(u64, u64)>, u64), StoreError> {
    let fmt_disp = history_dir.entry_display(FORMAT_ID_FILENAME);
    let (raw, fmt_id, fmt_len) =
        history_dir.read_bounded_file_with_identity(FORMAT_ID_FILENAME, true, 64)?;
    if raw.len() != 12 {
        return Err(StoreError::Custom(format!(
            "corrupt {}: expected 12 bytes, got {}",
            fmt_disp.display(),
            raw.len()
        )));
    }
    if raw[0..4] != FORMAT_MAGIC {
        return Err(StoreError::Custom(format!(
            "corrupt {}: bad magic",
            fmt_disp.display()
        )));
    }
    let version = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
    if version != FORMAT_VERSION {
        return Err(StoreError::Custom(format!(
            "unsupported {} version {version}",
            fmt_disp.display()
        )));
    }
    let stored_crc = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
    let actual_crc = crc32c(&raw[0..8]);
    if stored_crc != actual_crc {
        return Err(StoreError::Custom(format!(
            "corrupt {}: CRC32C mismatch",
            fmt_disp.display()
        )));
    }
    Ok((fmt_id, fmt_len))
}

struct RecoveryInfo {
    manifest_version: u32,
    min_wal_id: u64,
    active_seg_id: u32,
    active_wal_id: u64,
    next_seq: u64,
    next_sst_id: u64,
    replayed_segments: HashSet<u32>,
    replayed_any_wal_frames: bool,
    needs_recovery_sync_barrier: bool,
    needs_recovery_durable_mark_update: bool,
    max_live_active_seg_end: u64,
    last_replayed_wal_valid_len: u64,
    uncommitted_prepared_wals: Vec<String>,
    has_unreferenced_sealed_segments: bool,
    has_unreferenced_ssts: bool,
    active_seg_identity: Option<(u64, u64)>,
    active_wal_identity: Option<(u64, u64)>,
    seg_identities: FxHashMap<u32, (Option<(u64, u64)>, u64)>,
    seg_physical_lengths: FxHashMap<u32, u64>,
    sst_identities: FxHashMap<u64, (Option<(u64, u64)>, u64)>,
    sst_physical_lengths: FxHashMap<u64, u64>,
    uncompacted_seg_extents: BTreeMap<u32, u64>,
    format_id_identity: (Option<(u64, u64)>, u64),
    manifest_identity: (Option<(u64, u64)>, u64),
    durable_identity: (Option<(u64, u64)>, u64),
    durable_mark: DurableMark,
    wal_count: usize,
    wal_bytes: u64,
    superseded_wal_count: usize,
    superseded_wal_bytes: u64,
}

enum SegmentCheck {
    Valid,
    Truncated,
    Corrupt(String),
}

fn load_and_recover_state(
    history_dir: &HistoryDirHandle,
    allow_tail_truncate: bool,
) -> Result<(IndexState, RecoveryInfo), StoreError> {
    history_dir.check_not_tainted()?;
    // Verify format identity, `manifest.bin`, and `durable.bin` strictly via `history_dir`.
    let format_id_identity = verify_format_id_with_identity(history_dir)?;

    let manifest_disp = history_dir.entry_display("manifest.bin");
    if !history_dir.entry_exists("manifest.bin")? {
        return Err(StoreError::Custom(format!(
            "corrupt EthrexDbChainHistory: missing {} in initialized directory {}",
            manifest_disp.display(),
            history_dir.path().display()
        )));
    }
    let (manifest_raw, manifest_id, manifest_len) = history_dir.read_bounded_file_with_identity(
        "manifest.bin",
        true,
        MAX_MANIFEST_FILE_BYTES,
    )?;
    let (mut index, meta) = decode_manifest(&manifest_raw)?;
    let min_wal_id = meta.next_wal_id;
    let mut expected_seq = meta.next_seq;
    let mut active_seg_id = meta.active_seg_id;

    // Read durable WAL boundary (`durable.bin`). Note: a crash right after `manifest.bin` rename
    // and BEFORE `durable.bin` rename leaves `durable.wal_id < min_wal_id`, in which case
    // `manifest.bin` already superseded `durable.wal_id` (and `durable.durable_seq` MUST NOT exceed
    // `meta.next_seq`) and the durable floor in `min_wal_id` is 0.
    let (durable, durable_id, durable_len) = read_durable_mark_with_identity(history_dir)?;
    let durable_superseded = durable.wal_id < min_wal_id;
    let (durable_wal_id, durable_wal_len) = if durable_superseded {
        if durable.durable_seq > meta.next_seq {
            return Err(StoreError::Custom(format!(
                "corrupt durable.bin: superseded wal_id={} has durable_seq={} > manifest next_seq={}",
                durable.wal_id, durable.durable_seq, meta.next_seq
            )));
        }
        (min_wal_id, 0u64)
    } else {
        (durable.wal_id, durable.durable_len)
    };

    // Inventory existing segment files strictly via `history_dir` (rejecting symlinks,
    // non-canonical names, AND duplicate inodes within the history directory!).
    let seg_files = history_dir.list_segment_files()?;
    let mut seg_lengths: FxHashMap<u32, u64> = FxHashMap::default();
    let mut seg_identities: FxHashMap<u32, (u64, u64)> = FxHashMap::default();
    let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();
    for (seg_id, sname) in &seg_files {
        let mut f = history_dir.open_ro_nofollow_regular(sname, false, None)?;
        let meta = f.metadata().map_err(|e| {
            StoreError::Custom(format!(
                "failed fstat {}: {e}",
                history_dir.entry_display(sname).display()
            ))
        })?;
        if meta.len() >= 8 {
            let mut magic = [0u8; 8];
            f.read_exact(&mut magic).map_err(|e| {
                StoreError::Custom(format!(
                    "failed reading header of segment {}: {e}",
                    history_dir.entry_display(sname).display()
                ))
            })?;
            if &magic == b"EDBCODE1" {
                return Err(StoreError::Custom(format!(
                    "corrupt EthrexDbChainHistory: segment {} contains primary EDBCODE1 slab data",
                    history_dir.entry_display(sname).display()
                )));
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let key = (meta.dev(), meta.ino());
            if !seen_inodes.insert(key) {
                return Err(StoreError::Custom(format!(
                    "corrupt EthrexDbChainHistory: duplicate hard-linked inode detected at {}",
                    history_dir.entry_display(sname).display()
                )));
            }
            seg_identities.insert(*seg_id, key);
        }
        seg_lengths.insert(*seg_id, meta.len());
        if *seg_id > active_seg_id {
            #[cfg(unix)]
            if allow_tail_truncate {
                use rustix::fs::{FlockOperation, flock};
                use std::os::unix::fs::MetadataExt;
                if meta.nlink() != 1 {
                    return Err(StoreError::Custom(format!(
                        "corrupt EthrexDbChainHistory: unreferenced segment {} is hard-linked (nlink={})",
                        history_dir.entry_display(sname).display(),
                        meta.nlink()
                    )));
                }
                flock(&f, FlockOperation::NonBlockingLockExclusive).map_err(|e| {
                    StoreError::Custom(format!(
                        "corrupt EthrexDbChainHistory: segment {} is actively locked by another owner: {e}",
                        history_dir.entry_display(sname).display()
                    ))
                })?;
                let _ = flock(&f, FlockOperation::Unlock);
            }
            active_seg_id = *seg_id;
        }
    }
    if !seg_lengths.contains_key(&active_seg_id) {
        return Err(StoreError::Custom(format!(
            "corrupt EthrexDbChainHistory: missing active segment seg-{active_seg_id:06}.dat"
        )));
    }
    // Verify active segment has exclusive link ownership (`nlink == 1`) AND matches inventoried id.
    let _active_seg_check = history_dir.open_ro_nofollow_regular(
        &segment_filename(active_seg_id),
        true,
        seg_identities.get(&active_seg_id).copied(),
    )?;

    // Inventory existing immutable SST index files (`idx-NNNNNN.sst`), rejecting symlinks,
    // non-canonical names, duplicate inodes, and `EDBCODE1` primary-slab files, and validate
    // every manifest-referenced SST's exact file length & CRC32C-verified `EDBI` footer.
    let sst_files = history_dir.list_sst_files()?;
    let mut sst_lengths: FxHashMap<u64, u64> = FxHashMap::default();
    let mut sst_identities_raw: FxHashMap<u64, (u64, u64)> = FxHashMap::default();
    let mut max_observed_sst_id: u64 = 0;
    for (sst_id, sname) in &sst_files {
        let mut f = history_dir.open_ro_nofollow_regular(sname, false, None)?;
        let smeta = f.metadata().map_err(|e| {
            StoreError::Custom(format!(
                "failed fstat SST {}: {e}",
                history_dir.entry_display(sname).display()
            ))
        })?;
        if smeta.len() >= 8 {
            let mut magic = [0u8; 8];
            f.read_exact(&mut magic).map_err(|e| {
                StoreError::Custom(format!(
                    "failed reading header of SST {}: {e}",
                    history_dir.entry_display(sname).display()
                ))
            })?;
            if &magic == b"EDBCODE1" {
                return Err(StoreError::Custom(format!(
                    "corrupt EthrexDbChainHistory: SST {} contains primary EDBCODE1 slab data",
                    history_dir.entry_display(sname).display()
                )));
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let key = (smeta.dev(), smeta.ino());
            if !seen_inodes.insert(key) {
                return Err(StoreError::Custom(format!(
                    "corrupt EthrexDbChainHistory: duplicate hard-linked inode detected at {}",
                    history_dir.entry_display(sname).display()
                )));
            }
            sst_identities_raw.insert(*sst_id, key);
        }
        sst_lengths.insert(*sst_id, smeta.len());
        if *sst_id > max_observed_sst_id {
            max_observed_sst_id = *sst_id;
        }
    }
    let next_sst_id = meta.next_sst_id.max(max_observed_sst_id.saturating_add(1));

    let mut max_live_seg_end: FxHashMap<u32, u64> = FxHashMap::default();
    let mut manifest_referenced_ssts: HashSet<u64> = HashSet::new();
    for tbl in &index.tables {
        for entry in tbl.mem.values() {
            if let SstEntry::Segment(loc) = entry {
                let Some(file_len) = seg_lengths.get(&loc.seg_id).copied() else {
                    return Err(StoreError::Custom(format!(
                        "corrupt EthrexDbChainHistory: manifest references missing segment seg-{:06}.dat",
                        loc.seg_id
                    )));
                };
                let Some(rec_end) = loc.record_end() else {
                    return Err(StoreError::Custom(format!(
                        "corrupt manifest segment offset overflow in seg-{:06}.dat",
                        loc.seg_id
                    )));
                };
                if rec_end > file_len {
                    return Err(StoreError::Custom(format!(
                        "corrupt EthrexDbChainHistory: manifest record end {rec_end} exceeds seg-{:06}.dat length {file_len}",
                        loc.seg_id
                    )));
                }
                let e = max_live_seg_end.entry(loc.seg_id).or_insert(0);
                if rec_end > *e {
                    *e = rec_end;
                }
            }
        }
        for sst in tbl.ssts() {
            manifest_referenced_ssts.insert(sst.sst_id);
            let sname = sst_filename(sst.sst_id);
            let Some(disk_len) = sst_lengths.get(&sst.sst_id).copied() else {
                return Err(StoreError::Custom(format!(
                    "corrupt EthrexDbChainHistory: manifest references missing SST {sname}"
                )));
            };
            if disk_len != sst.file_len {
                return Err(StoreError::Custom(format!(
                    "corrupt EthrexDbChainHistory: SST {sname} length {disk_len} != manifest expected {}",
                    sst.file_len
                )));
            }
            let sst_file = history_dir.open_ro_nofollow_regular(
                &sname,
                false,
                sst_identities_raw.get(&sst.sst_id).copied(),
            )?;
            verify_index_file(&sst_file, sst)?;
        }
        for run in &tbl.runs {
            for (&seg_id, &req_end) in &run.seg_extents {
                let Some(file_len) = seg_lengths.get(&seg_id).copied() else {
                    return Err(StoreError::Custom(format!(
                        "corrupt EthrexDbChainHistory: SST run references missing segment seg-{seg_id:06}.dat"
                    )));
                };
                if req_end > file_len {
                    return Err(StoreError::Custom(format!(
                        "corrupt EthrexDbChainHistory: SST run segment extent {req_end} exceeds seg-{seg_id:06}.dat length {file_len}"
                    )));
                }
                let e = max_live_seg_end.entry(seg_id).or_insert(0);
                if req_end > *e {
                    *e = req_end;
                }
            }
        }
    }

    // Validate ALL WAL files — including superseded generations (`wid < min_wal_id`) that
    // writable startup will inspect and unlink — so read-only `ethrex doctor` rejects symlinked,
    // non-regular, hard-linked, or `EDBCODE1`-bearing superseded WALs identically to startup, and
    // accurately accounts for their physical disk usage!
    let all_wals = history_dir.list_wal_files()?;
    let mut wals: Vec<(u64, String)> = Vec::new();
    let mut superseded_wal_count: usize = 0;
    let mut superseded_wal_bytes: u64 = 0;
    for (wid, wname) in all_wals {
        if wid < min_wal_id {
            let sz = history_dir.validate_optional_temp_file_readonly(&wname)?;
            superseded_wal_count += 1;
            superseded_wal_bytes = superseded_wal_bytes.saturating_add(sz);
        } else {
            wals.push((wid, wname));
        }
    }
    if wals.is_empty() {
        return Err(StoreError::Custom(format!(
            "corrupt EthrexDbChainHistory: missing active WAL wal-{min_wal_id:06}.log"
        )));
    }
    let mut wal_identities: FxHashMap<u64, (u64, u64)> = FxHashMap::default();
    let mut wal_lengths: FxHashMap<u64, u64> = FxHashMap::default();
    for (idx, (wid, wname)) in wals.iter().enumerate() {
        let wf = history_dir.open_ro_nofollow_regular(wname, true, None)?;
        let wm = wf.metadata().map_err(|e| {
            StoreError::Custom(format!(
                "failed fstat {}: {e}",
                history_dir.entry_display(wname).display()
            ))
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let key = (wm.dev(), wm.ino());
            if !seen_inodes.insert(key) {
                return Err(StoreError::Custom(format!(
                    "corrupt EthrexDbChainHistory: duplicate hard-linked inode detected at {}",
                    history_dir.entry_display(wname).display()
                )));
            }
            wal_identities.insert(*wid, key);
        }
        wal_lengths.insert(*wid, wm.len());
        let expected_wid = min_wal_id
            .checked_add(idx as u64)
            .ok_or_else(|| StoreError::Custom("WAL generation id overflow".to_string()))?;
        if *wid != expected_wid {
            return Err(StoreError::Custom(format!(
                "corrupt EthrexDbChainHistory WAL chain: expected wal-{expected_wid:06}.log, found wal-{wid:06}.log"
            )));
        }
    }

    // Handle an uncommitted empty prepared WAL (`wal-(N+1).log` created before `manifest.bin`
    // rename crashed): discard it from replay so `active_wal_id` stays at `N`.
    let mut uncommitted_prepared_wals = Vec::new();
    while wals.len() > 1 {
        let last_idx = wals.len() - 1;
        let (last_wid, _) = &wals[last_idx];
        let last_len = wal_lengths.get(last_wid).copied().unwrap_or(0);
        if last_len == 0 && *last_wid > durable_wal_id {
            let (_, wname) = wals.remove(last_idx);
            uncommitted_prepared_wals.push(wname);
        } else {
            break;
        }
    }

    // Durable WAL generation must be present in the chain.
    if wals.last().is_none_or(|(wid, _)| *wid < durable_wal_id) {
        return Err(StoreError::Custom(format!(
            "corrupt EthrexDbChainHistory: missing durable WAL generation wal-{durable_wal_id:06}.log"
        )));
    }

    // Secure the observed `manifest.bin` / `durable.bin` / segment / WAL directory generation on
    // disk STRICTLY BEFORE any destructive recovery operation (WAL tail truncation, uncommitted
    // prepared WAL removal, active segment tail truncation, superseded WAL removal) or recovery
    // durability promotion, so a power loss mid-recovery can never revert `manifest.bin` to an
    // older generation while retaining truncated segment bytes!
    if allow_tail_truncate {
        history_dir.fsync_dir()?;
    }

    let mut active_wal_id = min_wal_id;
    let mut active_wal_identity: Option<(u64, u64)> = None;
    let mut replayed_segments: HashSet<u32> = HashSet::new();
    let mut replayed_any_wal_frames = false;
    let mut last_replayed_wal_valid_len: u64 = 0;
    let mut last_frame_was_sync_barrier = true;
    let mut recovery_seg_cache: LruCache<u32, (File, u64)> =
        LruCache::new(NonZeroUsize::new(MAX_RECOVERY_SEGMENT_FDS).unwrap_or(NonZeroUsize::MIN));

    let total_wals = wals.len();
    let mut wal_bytes_total: u64 = 0;
    for (wal_idx, (wid, wname)) in wals.into_iter().enumerate() {
        active_wal_id = wid;
        let is_last_wal = wal_idx + 1 == total_wals;
        let expected_wal_id = wal_identities.get(&wid).copied();
        let wdisp = history_dir.entry_display(&wname);
        // Open ONCE via `history_dir` (`O_NOFOLLOW`, `nlink == 1`, AND matching inventoried
        // `(dev, ino)` identity!) so WAL reading and any trailing-suffix `set_len` truncation
        // execute on the EXACT same verified descriptor!
        let mut wal_file = if allow_tail_truncate {
            history_dir.open_existing_mutable_rw(&wname, expected_wal_id)?
        } else {
            history_dir.open_ro_nofollow_regular(&wname, true, expected_wal_id)?
        };
        active_wal_identity = expected_wal_id;
        let raw = read_bounded_from_file(&mut wal_file, &wdisp, MAX_WAL_FILE_BYTES)?;
        wal_bytes_total = wal_bytes_total.saturating_add(raw.len() as u64);
        if raw.len() >= 8 && &raw[0..8] == b"EDBCODE1" {
            return Err(StoreError::Custom(format!(
                "corrupt EthrexDbChainHistory: WAL {} contains primary EDBCODE1 slab data",
                wdisp.display()
            )));
        }

        // Proven durable byte floor within this WAL file (`u64::MAX` for WALs strictly before
        // `durable_wal_id`, `durable_wal_len` for `durable_wal_id`, `0` for later WALs).
        let required_durable_len: u64 = if wid < durable_wal_id {
            raw.len() as u64
        } else if wid == durable_wal_id {
            durable_wal_len
        } else {
            0
        };
        if (raw.len() as u64) < required_durable_len {
            return Err(StoreError::Custom(format!(
                "corrupt WAL {}: physical length {} is shorter than proven durable boundary {required_durable_len}",
                wdisp.display(),
                raw.len()
            )));
        }

        let mut pos = 0usize;
        let mut last_valid_pos = 0usize;
        let mut truncated_tail = false;
        let mut hit_durable_boundary = required_durable_len == 0;
        let mut seq_at_durable_boundary: Option<u64> =
            (required_durable_len == 0).then_some(expected_seq);
        let mut barrier_at_durable_boundary = required_durable_len == 0;
        while pos < raw.len() {
            let in_durable_prefix = (pos as u64) < required_durable_len;
            let rem = raw.len() - pos;
            if rem < WAL_FRAME_HEADER_LEN {
                if is_last_wal && !in_durable_prefix {
                    truncated_tail = true;
                    break;
                }
                return Err(StoreError::Custom(format!(
                    "corrupt WAL {} at byte {pos}: truncated header inside durable prefix",
                    wdisp.display()
                )));
            }
            let magic = &raw[pos..pos + 4];
            if magic != WAL_MAGIC {
                // Strictly beyond the proven durable boundary on the final WAL, sudden power loss
                // can leave all-zero OR partially written header magic bytes on an unsynced tail
                // (`EDBCODE1` at offset 0 was already rejected above). Inside the durable prefix or
                // earlier WALs, invalid magic MUST fail closed!
                if is_last_wal && !in_durable_prefix {
                    truncated_tail = true;
                    break;
                }
                return Err(StoreError::Custom(format!(
                    "corrupt WAL {} at byte {pos}: invalid frame magic (mid-log or durable corruption)",
                    wdisp.display()
                )));
            }

            let payload_len =
                u32::from_le_bytes([raw[pos + 4], raw[pos + 5], raw[pos + 6], raw[pos + 7]])
                    as usize;
            let stored_crc =
                u32::from_le_bytes([raw[pos + 8], raw[pos + 9], raw[pos + 10], raw[pos + 11]]);

            let Some(end) = pos
                .checked_add(WAL_FRAME_HEADER_LEN)
                .and_then(|v| v.checked_add(payload_len))
            else {
                return Err(StoreError::Custom(format!(
                    "corrupt WAL {} at byte {pos}: frame length overflow",
                    wdisp.display()
                )));
            };

            if end > raw.len() {
                // Incomplete trailing frame (EOF mid-payload) ONLY permitted strictly beyond
                // the proven durable boundary on the final WAL.
                if is_last_wal && !in_durable_prefix {
                    truncated_tail = true;
                    break;
                }
                return Err(StoreError::Custom(format!(
                    "corrupt WAL {} at byte {pos}: truncated frame inside durable prefix",
                    wdisp.display()
                )));
            }

            // Full-length frame present: inside the proven durable prefix (or earlier WALs), ANY
            // CRC mismatch is corruption and MUST fail closed. Strictly beyond `durable.bin` on
            // the final WAL, sudden power loss on ext4/XFS/NVMe can leave a full-length unsynced
            // tail with partially flushed/zeroed blocks -> treat as torn unsynced tail!
            let payload = &raw[pos + WAL_FRAME_HEADER_LEN..end];
            let actual_crc = crc32c(payload);
            if actual_crc != stored_crc {
                if is_last_wal && !in_durable_prefix {
                    truncated_tail = true;
                    break;
                }
                return Err(StoreError::Custom(format!(
                    "corrupt WAL {} at byte {pos}: CRC32C mismatch inside durable prefix (expected {stored_crc:#010x}, got {actual_crc:#010x})",
                    wdisp.display()
                )));
            }
            let (seq, ops) = match decode_wal_payload(payload) {
                Ok(decoded) => decoded,
                Err(err) => {
                    // Intact magic followed by zeroed length/CRC (empty payload passes CRC32C==0)
                    // or partially persisted unsynced tail beyond `durable.bin` recovers cleanly.
                    if is_last_wal && !in_durable_prefix {
                        truncated_tail = true;
                        break;
                    }
                    return Err(err);
                }
            };
            if seq != expected_seq {
                return Err(StoreError::Custom(format!(
                    "corrupt WAL {} at byte {pos}: sequence gap/reorder (expected seq={expected_seq}, found seq={seq})",
                    wdisp.display()
                )));
            }

            match verify_wal_segment_refs(
                history_dir,
                &ops,
                &mut recovery_seg_cache,
                #[cfg(unix)]
                &seg_identities,
            )? {
                SegmentCheck::Valid => {
                    let is_sync = ops.len() == 1 && matches!(ops[0], WalOp::SyncBarrier);
                    for op in &ops {
                        if let WalOp::PutSegment { loc, .. } = op {
                            if loc.seg_id > active_seg_id {
                                active_seg_id = loc.seg_id;
                            }
                            replayed_segments.insert(loc.seg_id);
                            if let Some(rec_end) = loc.record_end() {
                                let e = max_live_seg_end.entry(loc.seg_id).or_insert(0);
                                if rec_end > *e {
                                    *e = rec_end;
                                }
                            }
                        }
                    }
                    apply_wal_ops(&mut index, ops);
                    expected_seq = expected_seq.checked_add(1).ok_or_else(|| {
                        StoreError::Custom("WAL sequence number overflow".to_string())
                    })?;
                    replayed_any_wal_frames = true;
                    last_frame_was_sync_barrier = is_sync;
                    pos = end;
                    last_valid_pos = end;
                    if wid == durable_wal_id
                        && required_durable_len > 0
                        && (pos as u64) == required_durable_len
                    {
                        hit_durable_boundary = true;
                        seq_at_durable_boundary = Some(expected_seq);
                        barrier_at_durable_boundary = is_sync;
                    }
                }
                SegmentCheck::Truncated => {
                    // Truncated/missing segment record is recoverable ONLY strictly beyond the
                    // proven durable boundary on the final WAL (even when multiple unsynced
                    // frames follow it). Within the durable prefix it MUST fail closed!
                    if is_last_wal && !in_durable_prefix {
                        truncated_tail = true;
                        break;
                    }
                    return Err(StoreError::Custom(format!(
                        "corrupt WAL {} at byte {pos}: truncated/missing segment referenced inside durable prefix",
                        wdisp.display()
                    )));
                }
                SegmentCheck::Corrupt(msg) => {
                    // An unsynced trailing segment record strictly beyond `durable.bin` on the
                    // final WAL may have partially flushed/zeroed blocks after sudden power loss;
                    // drop only the unsynced tail while ALWAYS failing closed inside the durable
                    // prefix!
                    if is_last_wal && !in_durable_prefix {
                        truncated_tail = true;
                        break;
                    }
                    return Err(StoreError::Custom(format!(
                        "corrupt WAL {} at byte {pos}: {msg}",
                        wdisp.display()
                    )));
                }
            }
        }

        if (last_valid_pos as u64) < required_durable_len {
            return Err(StoreError::Custom(format!(
                "corrupt WAL {}: valid replay length {last_valid_pos} fell short of durable boundary {required_durable_len}",
                wdisp.display()
            )));
        }
        if wid == durable_wal_id && !durable_superseded {
            if seq_at_durable_boundary != Some(durable.durable_seq) {
                return Err(StoreError::Custom(format!(
                    "corrupt WAL {}: sequence at durable boundary ({seq_at_durable_boundary:?}) disagrees with durable.bin durable_seq={}",
                    wdisp.display(),
                    durable.durable_seq
                )));
            }
            if required_durable_len > 0 {
                if !hit_durable_boundary {
                    return Err(StoreError::Custom(format!(
                        "corrupt WAL {}: durable boundary {required_durable_len} does not align with a valid WAL frame end",
                        wdisp.display()
                    )));
                }
                if !barrier_at_durable_boundary {
                    return Err(StoreError::Custom(format!(
                        "corrupt WAL {}: durable boundary {required_durable_len} does not terminate on a WAL_OP_SYNC_BARRIER frame",
                        wdisp.display()
                    )));
                }
            }
        }

        if truncated_tail && allow_tail_truncate {
            tracing::warn!(
                wal = %wdisp.display(),
                old_len = raw.len(),
                valid_len = last_valid_pos,
                "Truncating incomplete uncommitted trailing WAL suffix during EthrexDbChainHistory crash recovery"
            );
            // Fsync any replayed segments referenced by earlier retained frames using their
            // inventoried identities & extents BEFORE syncing the truncated WAL.
            let mut segs: Vec<u32> = replayed_segments.iter().copied().collect();
            segs.sort_unstable();
            for seg_id in segs {
                let exp_id = seg_identities.get(&seg_id).copied();
                let min_len = max_live_seg_end.get(&seg_id).copied().unwrap_or(0);
                history_dir.fsync_file_verified(&segment_filename(seg_id), exp_id, min_len)?;
            }
            // Re-verify the open `wal_file` descriptor AND directory entry STILL match the exact
            // original observed length (`raw.len()`), identity, and `nlink == 1` immediately
            // before truncating, so recovery can NEVER extend a concurrently shortened WAL with
            // zero bytes!
            let cur_wal_meta = wal_file.metadata().map_err(|e| {
                StoreError::Custom(format!(
                    "failed fstat WAL {} before tail truncation: {e}",
                    wdisp.display()
                ))
            })?;
            if cur_wal_meta.len() != raw.len() as u64
                || (last_valid_pos as u64) > cur_wal_meta.len()
            {
                return Err(StoreError::Custom(format!(
                    "WAL {} length changed during recovery ({} != observed {}); refusing truncation",
                    wdisp.display(),
                    cur_wal_meta.len(),
                    raw.len()
                )));
            }
            history_dir.verify_live_file_exact_len(
                &wname,
                wal_identities.get(&wid).copied(),
                raw.len() as u64,
                true,
            )?;
            #[cfg(unix)]
            {
                use rustix::fs::{FlockOperation, flock};
                flock(&wal_file, FlockOperation::NonBlockingLockExclusive).map_err(|e| {
                    StoreError::Custom(format!(
                        "refusing to truncate actively locked WAL {}: {e}",
                        wdisp.display()
                    ))
                })?;
            }
            let trunc_res = (|| -> Result<(), StoreError> {
                wal_file.set_len(last_valid_pos as u64).map_err(|e| {
                    StoreError::Custom(format!(
                        "failed truncating WAL {} to {last_valid_pos}: {e}",
                        wdisp.display()
                    ))
                })?;
                history_dir.sync_file(&wal_file).map_err(|e| {
                    StoreError::Custom(format!(
                        "failed fsyncing truncated WAL {}: {e}",
                        wdisp.display()
                    ))
                })?;
                Ok(())
            })();
            #[cfg(unix)]
            {
                let _ = rustix::fs::flock(&wal_file, rustix::fs::FlockOperation::Unlock);
            }
            trunc_res?;
        }
        last_replayed_wal_valid_len = last_valid_pos as u64;
    }

    let behind_durable_mark = replayed_any_wal_frames
        && (active_wal_id > durable_wal_id || last_replayed_wal_valid_len > durable_wal_len);
    let needs_recovery_sync_barrier = replayed_any_wal_frames && !last_frame_was_sync_barrier;
    let needs_recovery_durable_mark_update = behind_durable_mark && !needs_recovery_sync_barrier;
    let referenced_segs = collect_referenced_segments(&index);
    let has_unreferenced_sealed_segments = seg_files
        .iter()
        .any(|(seg_id, _)| *seg_id < active_seg_id && !referenced_segs.contains(seg_id));
    let referenced_ssts = collect_referenced_ssts(&index);
    let has_unreferenced_ssts = sst_files.iter().any(|(sst_id, _)| {
        !referenced_ssts.contains_key(sst_id) || !manifest_referenced_ssts.contains(sst_id)
    });
    let max_live_active_seg_end = max_live_seg_end.get(&active_seg_id).copied().unwrap_or(0);
    let active_seg_identity = seg_identities.get(&active_seg_id).copied();
    let mut verified_seg_identities: FxHashMap<u32, (Option<(u64, u64)>, u64)> =
        FxHashMap::default();
    for (seg_id, _) in &seg_files {
        let min_len = max_live_seg_end
            .get(seg_id)
            .copied()
            .unwrap_or_else(|| seg_lengths.get(seg_id).copied().unwrap_or(0));
        verified_seg_identities.insert(*seg_id, (seg_identities.get(seg_id).copied(), min_len));
    }
    let mut verified_sst_identities: FxHashMap<u64, (Option<(u64, u64)>, u64)> =
        FxHashMap::default();
    for (sst_id, _) in &sst_files {
        let flen = sst_lengths.get(sst_id).copied().unwrap_or(0);
        verified_sst_identities.insert(*sst_id, (sst_identities_raw.get(sst_id).copied(), flen));
    }
    let uncompacted_seg_extents: BTreeMap<u32, u64> = max_live_seg_end.into_iter().collect();
    Ok((
        index,
        RecoveryInfo {
            manifest_version: meta.version,
            min_wal_id,
            active_seg_id,
            active_wal_id,
            next_seq: expected_seq,
            next_sst_id,
            replayed_segments,
            replayed_any_wal_frames,
            needs_recovery_sync_barrier,
            needs_recovery_durable_mark_update,
            max_live_active_seg_end,
            last_replayed_wal_valid_len,
            uncommitted_prepared_wals,
            has_unreferenced_sealed_segments,
            has_unreferenced_ssts,
            active_seg_identity,
            active_wal_identity,
            seg_identities: verified_seg_identities,
            seg_physical_lengths: seg_lengths,
            sst_identities: verified_sst_identities,
            sst_physical_lengths: sst_lengths,
            uncompacted_seg_extents,
            format_id_identity,
            manifest_identity: (manifest_id, manifest_len),
            durable_identity: (durable_id, durable_len),
            durable_mark: durable,
            wal_count: total_wals,
            wal_bytes: wal_bytes_total,
            superseded_wal_count,
            superseded_wal_bytes,
        },
    ))
}

/// Stream-verifies every live indexed cold-segment record in `index` against `SEGMENT_MAGIC`,
/// exact byte length, and CRC32C checksum using `history_dir` (strictly read-only, no-follow,
/// inode-verified).
///
/// When `max_total_bytes` is `Some(cap)` and the sum of live record bytes exceeds `cap`, skips
/// full payload streaming and returns `Ok(false)` (structural extent verification only).
/// Otherwise verifies 100% of live records and returns `Ok(true)`.
fn verify_indexed_segment_records(
    history_dir: &HistoryDirHandle,
    index: &IndexState,
    info: &RecoveryInfo,
    max_total_bytes: Option<u64>,
    context: &str,
) -> Result<bool, StoreError> {
    let sst_pool = Arc::new(SstReaderPool::new(
        history_dir.clone(),
        MIN_VALUE_CACHE_BYTES,
    ));
    // Verified in parts, each in the order of the segments, as Mainnet has tens of millions.
    let mut refs: Vec<ValueLoc> = Vec::new();
    let verify_full_part = |refs: &mut Vec<ValueLoc>| {
        if refs.len() < SCRUB_PART_RECORDS {
            return Ok(());
        }
        verify_segment_records(history_dir, info, refs, context)
    };
    let mut archives = HashSet::new();
    let mut total_live_bytes: u64 = 0;
    // Collect & validate every live cold segment reference from BOTH `mem` AND every
    // referenced immutable SST (which simultaneously verifies every SST's Bloom filter,
    // sparse index, and every data block's CRC32C checksum!).
    for tbl in &index.tables {
        for entry in tbl.mem.values() {
            if let SstEntry::Segment(loc) = entry {
                total_live_bytes = total_live_bytes
                    .saturating_add(SEGMENT_RECORD_HEADER_LEN as u64)
                    .saturating_add(loc.len as u64);
                if max_total_bytes.is_some_and(|cap| total_live_bytes > cap) {
                    return Ok(false);
                }
                refs.push(*loc);
                verify_full_part(&mut refs)?;
            }
        }
        for sst in tbl.ssts() {
            if sst.is_archive {
                if archives.insert(sst.sst_id) {
                    total_live_bytes = total_live_bytes.saturating_add(sst.file_len);
                    if max_total_bytes.is_some_and(|cap| total_live_bytes > cap) {
                        return Ok(false);
                    }
                    sst_pool.archive(sst)?.verify()?;
                }
                continue;
            }
            let mut it = sst_pool.iter_all(sst)?;
            while let Some((_k, entry)) = it.next_entry()? {
                if let SstEntry::Segment(loc) = entry {
                    total_live_bytes = total_live_bytes
                        .saturating_add(SEGMENT_RECORD_HEADER_LEN as u64)
                        .saturating_add(loc.len as u64);
                    if max_total_bytes.is_some_and(|cap| total_live_bytes > cap) {
                        return Ok(false);
                    }
                    refs.push(loc);
                    verify_full_part(&mut refs)?;
                }
            }
        }
    }
    verify_segment_records(history_dir, info, &mut refs, context)?;
    Ok(true)
}

/// Records whose locations [`verify_indexed_segment_records`] holds at once, 24 bytes each.
const SCRUB_PART_RECORDS: usize = if cfg!(test) { 300 } else { 8 << 20 };

/// Reads and checks these records, and empties the list.
fn verify_segment_records(
    history_dir: &HistoryDirHandle,
    info: &RecoveryInfo,
    refs: &mut Vec<ValueLoc>,
    context: &str,
) -> Result<(), StoreError> {
    refs.sort_unstable_by_key(|loc| (loc.seg_id, loc.offset));
    refs.dedup();

    let mut cur_seg: Option<(u32, File)> = None;
    let mut rec_buf: Vec<u8> = Vec::new();
    for loc in refs.drain(..) {
        let seg_file = match cur_seg {
            Some((sid, ref mut f)) if sid == loc.seg_id => f,
            _ => {
                let sname = segment_filename(loc.seg_id);
                let expected_seg_id = info.seg_identities.get(&loc.seg_id).and_then(|(id, _)| *id);
                let expected_exact_len = info
                    .seg_physical_lengths
                    .get(&loc.seg_id)
                    .copied()
                    .ok_or_else(|| {
                        StoreError::Custom(format!(
                            "{context}: missing inventoried physical length for {sname}"
                        ))
                    })?;
                let f = history_dir.open_ro_nofollow_regular(&sname, false, expected_seg_id)?;
                let actual_len = f
                    .metadata()
                    .map_err(|e| {
                        StoreError::Custom(format!("{context}: failed fstat segment {sname}: {e}"))
                    })?
                    .len();
                if actual_len != expected_exact_len {
                    return Err(StoreError::Custom(format!(
                        "{context}: segment {sname} changed physical length ({actual_len} != {expected_exact_len})"
                    )));
                }
                cur_seg = Some((loc.seg_id, f));
                match cur_seg {
                    Some((_, ref mut f)) => f,
                    None => unreachable!(),
                }
            }
        };
        let total = SEGMENT_RECORD_HEADER_LEN
            .checked_add(loc.len as usize)
            .ok_or_else(|| {
                StoreError::Custom(format!("{context}: segment record size overflow"))
            })?;
        rec_buf.resize(total, 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            seg_file
                .read_exact_at(&mut rec_buf, loc.offset)
                .map_err(|e| {
                    StoreError::Custom(format!(
                        "{context}: corrupt/truncated segment seg-{:06}.dat at {}: {e}",
                        loc.seg_id, loc.offset
                    ))
                })?;
        }
        #[cfg(not(unix))]
        {
            seg_file.seek(SeekFrom::Start(loc.offset)).map_err(|e| {
                StoreError::Custom(format!(
                    "{context}: seek seg-{:06}.dat at {}: {e}",
                    loc.seg_id, loc.offset
                ))
            })?;
            seg_file.read_exact(&mut rec_buf).map_err(|e| {
                StoreError::Custom(format!(
                    "{context}: corrupt/truncated segment seg-{:06}.dat at {}: {e}",
                    loc.seg_id, loc.offset
                ))
            })?;
        }
        if rec_buf[0..4] != SEGMENT_MAGIC {
            return Err(StoreError::Custom(format!(
                "{context}: corrupt segment seg-{:06}.dat at {}: bad record magic",
                loc.seg_id, loc.offset
            )));
        }
        let disk_len = u32::from_le_bytes([rec_buf[4], rec_buf[5], rec_buf[6], rec_buf[7]]);
        let disk_crc = u32::from_le_bytes([rec_buf[8], rec_buf[9], rec_buf[10], rec_buf[11]]);
        if disk_len != loc.len || disk_crc != loc.crc32c {
            return Err(StoreError::Custom(format!(
                "{context}: segment seg-{:06}.dat at {} header mismatch (disk len={disk_len}, crc={disk_crc:#010x}; index len={}, crc={:#010x})",
                loc.seg_id, loc.offset, loc.len, loc.crc32c
            )));
        }
        let actual_crc = crc32c(&rec_buf[SEGMENT_RECORD_HEADER_LEN..]);
        if actual_crc != loc.crc32c {
            return Err(StoreError::Custom(format!(
                "{context}: segment seg-{:06}.dat at {} payload CRC32C mismatch (expected {:#010x}, got {actual_crc:#010x})",
                loc.seg_id, loc.offset, loc.crc32c
            )));
        }
    }
    Ok(())
}

/// Validates complete staged checkpoint integrity BEFORE atomic publication:
/// 1. Runs full read-only `load_and_recover_state` over pinned `staging_history`.
/// 2. Verifies the recovered manifest metadata and all 17 table maps match `expected_index`.
/// 3. Reads EVERY indexed cold segment record via `staging_history` and validates magic, length,
///    and CRC32C against `loc`.
fn verify_staged_checkpoint_integrity(
    staging_history: &HistoryDirHandle,
    expected_index: &IndexState,
    expected_wal_id: u64,
    expected_next_seq: u64,
    expected_active_seg_id: u32,
) -> Result<RecoveryInfo, StoreError> {
    let (staged_index, info) = load_and_recover_state(staging_history, false)?;
    if info.min_wal_id != expected_wal_id
        || info.active_wal_id != expected_wal_id
        || info.next_seq != expected_next_seq
        || info.active_seg_id != expected_active_seg_id
    {
        return Err(StoreError::Custom(format!(
            "staged checkpoint metadata mismatch: expected (wal={expected_wal_id}, seq={expected_next_seq}, seg={expected_active_seg_id}), got (wal={}, seq={}, seg={})",
            info.active_wal_id, info.next_seq, info.active_seg_id
        )));
    }
    for tid in 0..NUM_STORED_TABLES {
        if expected_index.tables[tid] != staged_index.tables[tid] {
            return Err(StoreError::Custom(format!(
                "staged checkpoint table {tid} content mismatch against live compacted index"
            )));
        }
    }

    let _ = verify_indexed_segment_records(
        staging_history,
        &staged_index,
        &info,
        None,
        "staged checkpoint",
    )?;
    Ok(info)
}

fn verify_wal_segment_refs(
    history_dir: &HistoryDirHandle,
    ops: &[WalOp],
    open_segs: &mut LruCache<u32, (File, u64)>,
    #[cfg(unix)] seg_identities: &FxHashMap<u32, (u64, u64)>,
) -> Result<SegmentCheck, StoreError> {
    for op in ops {
        let WalOp::PutSegment { loc, .. } = op else {
            continue;
        };
        if loc.len > MAX_RECORD_VALUE_BYTES {
            return Ok(SegmentCheck::Corrupt(format!(
                "segment record length {} exceeds limit",
                loc.len
            )));
        }
        if open_segs.get(&loc.seg_id).is_none() {
            let sname = segment_filename(loc.seg_id);
            if !history_dir.entry_exists(&sname)? {
                return Ok(SegmentCheck::Truncated);
            }
            #[cfg(unix)]
            let expected_seg_id =
                Some(seg_identities.get(&loc.seg_id).copied().ok_or_else(|| {
                    StoreError::Custom(format!(
                        "segment {sname} appeared after recovery inventory during WAL replay"
                    ))
                })?);
            #[cfg(not(unix))]
            let expected_seg_id = None;
            let f = history_dir.open_ro_nofollow_regular(&sname, false, expected_seg_id)?;
            let len = f
                .metadata()
                .map_err(|err| {
                    StoreError::Custom(format!(
                        "failed stating segment {} during WAL recovery: {err}",
                        history_dir.entry_display(&sname).display()
                    ))
                })?
                .len();
            open_segs.put(loc.seg_id, (f, len));
        }

        let Some((file, file_len)) = open_segs.get_mut(&loc.seg_id) else {
            return Err(StoreError::Custom(
                "internal error: recovery segment cache missing inserted entry".to_string(),
            ));
        };
        let Some(end) = loc.record_end() else {
            return Ok(SegmentCheck::Corrupt(
                "segment record extent overflow".to_string(),
            ));
        };
        if end > *file_len {
            return Ok(SegmentCheck::Truncated);
        }

        // Validate 12-byte header before allocating payload buffer.
        let mut hdr = [0u8; SEGMENT_RECORD_HEADER_LEN];
        file.seek(SeekFrom::Start(loc.offset)).map_err(|err| {
            StoreError::Custom(format!("failed seeking segment during WAL recovery: {err}"))
        })?;
        match file.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                return Ok(SegmentCheck::Truncated);
            }
            Err(err) => {
                return Err(StoreError::Custom(format!(
                    "I/O error reading segment header during WAL recovery: {err}"
                )));
            }
        }
        if hdr == [0u8; SEGMENT_RECORD_HEADER_LEN] {
            // All-zero un-flushed tail block from crash reordering.
            return Ok(SegmentCheck::Truncated);
        }
        if hdr[0..4] != SEGMENT_MAGIC {
            return Ok(SegmentCheck::Corrupt(format!(
                "bad segment magic in seg-{:06}.dat at offset {}",
                loc.seg_id, loc.offset
            )));
        }
        let stored_len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
        let stored_crc = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
        if stored_len != loc.len || stored_crc != loc.crc32c {
            return Ok(SegmentCheck::Corrupt(format!(
                "segment header mismatch in seg-{:06}.dat at offset {}",
                loc.seg_id, loc.offset
            )));
        }

        let len_usize = usize::try_from(loc.len)
            .map_err(|_| StoreError::Custom("segment payload length exceeds usize".to_string()))?;
        let mut payload = vec![0u8; len_usize];
        match file.read_exact(&mut payload) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                return Ok(SegmentCheck::Truncated);
            }
            Err(err) => {
                return Err(StoreError::Custom(format!(
                    "I/O error reading segment payload during WAL recovery: {err}"
                )));
            }
        }
        if crc32c(&payload) != loc.crc32c {
            return Ok(SegmentCheck::Corrupt(format!(
                "segment payload CRC32C mismatch in seg-{:06}.dat at offset {}",
                loc.seg_id, loc.offset
            )));
        }
    }
    Ok(SegmentCheck::Valid)
}

struct ByteCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ByteCursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn is_empty(&self) -> bool {
        self.pos >= self.data.len()
    }

    fn remaining(&self) -> &'a [u8] {
        &self.data[self.pos..]
    }

    fn read_bytes(&mut self, n: usize) -> Result<&'a [u8], StoreError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| StoreError::Custom("cursor length overflow".to_string()))?;
        if end > self.data.len() {
            return Err(StoreError::Custom(
                "unexpected EOF decoding binary record".to_string(),
            ));
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, StoreError> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_u32(&mut self) -> Result<u32, StoreError> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, StoreError> {
        let b = self.read_bytes(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }
}

fn segment_filename(seg_id: u32) -> String {
    format!("seg-{seg_id:06}.dat")
}

fn wal_filename(wal_id: u64) -> String {
    format!("wal-{wal_id:06}.log")
}

fn is_canonical_u32_name(name: &str, prefix: &str, suffix: &str) -> Option<u32> {
    let stem = name.strip_prefix(prefix)?.strip_suffix(suffix)?;
    let id = stem.parse::<u32>().ok()?;
    if name == format!("{prefix}{id:06}{suffix}") {
        Some(id)
    } else {
        None
    }
}

fn is_canonical_u64_name(name: &str, prefix: &str, suffix: &str) -> Option<u64> {
    let stem = name.strip_prefix(prefix)?.strip_suffix(suffix)?;
    let id = stem.parse::<u64>().ok()?;
    if name == format!("{prefix}{id:06}{suffix}") {
        Some(id)
    } else {
        None
    }
}

#[cfg(unix)]
fn dir_has_rocksdb_remnants_at(
    datadir_fd: &rustix::fd::OwnedFd,
    datadir: &Path,
) -> Result<bool, StoreError> {
    use rustix::fs::{AtFlags, Dir, Mode, OFlags, openat, statat};
    match statat(datadir_fd, "CURRENT", AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => return Ok(true),
        Err(rustix::io::Errno::NOENT) => {}
        Err(e) => {
            return Err(StoreError::Custom(format!(
                "failed to statat {}/CURRENT: {e}",
                datadir.display()
            )));
        }
    }
    let scan_fd = openat(
        datadir_fd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| {
        StoreError::Custom(format!("failed reading datadir {}: {e}", datadir.display()))
    })?;
    let mut iter = Dir::read_from(&scan_fd).map_err(|e| {
        StoreError::Custom(format!("failed reading datadir {}: {e}", datadir.display()))
    })?;
    while let Some(entry_res) = iter.read() {
        let entry =
            entry_res.map_err(|e| StoreError::Custom(format!("datadir entry error: {e}")))?;
        if let Ok(s) = std::str::from_utf8(entry.file_name().to_bytes())
            && crate::is_rocksdb_artifact_filename(s)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(not(unix))]
fn dir_has_rocksdb_remnants(datadir: &Path) -> Result<bool, StoreError> {
    if datadir.join("CURRENT").try_exists().map_err(|e| {
        StoreError::Custom(format!("failed to stat {}/CURRENT: {e}", datadir.display()))
    })? {
        return Ok(true);
    }
    let entries = match fs::read_dir(datadir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(StoreError::Custom(format!(
                "failed reading datadir {}: {e}",
                datadir.display()
            )));
        }
    };
    for entry in entries {
        let entry = entry.map_err(|e| StoreError::Custom(format!("datadir entry error: {e}")))?;
        let name = entry.file_name();
        if let Some(s) = name.to_str()
            && crate::is_rocksdb_artifact_filename(s)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(unix)]
fn dir_has_existing_ethrexdb_state_at(
    datadir_fd: &rustix::fd::OwnedFd,
    datadir: &Path,
) -> Result<bool, StoreError> {
    use rustix::fs::{AtFlags, statat};
    for name in [
        "ethrexdb.dat",
        "ethrexdb.dat.prev",
        "ethrexdb.pivot_manifest",
    ] {
        match statat(datadir_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => return Ok(true),
            Err(rustix::io::Errno::NOENT) => {}
            Err(e) => {
                return Err(StoreError::Custom(format!(
                    "failed to statat {}/{name}: {e}",
                    datadir.display()
                )));
            }
        }
    }
    Ok(false)
}

#[cfg(not(unix))]
fn dir_has_existing_ethrexdb_state(datadir: &Path) -> Result<bool, StoreError> {
    for name in [
        "ethrexdb.dat",
        "ethrexdb.dat.prev",
        "ethrexdb.pivot_manifest",
    ] {
        let p = datadir.join(name);
        if p.try_exists()
            .map_err(|e| StoreError::Custom(format!("failed to stat {}: {e}", p.display())))?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_bounded_from_file(
    f: &mut File,
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, StoreError> {
    let len = f
        .metadata()
        .map_err(|e| StoreError::Custom(format!("failed fstat {}: {e}", path.display())))?
        .len();
    if len > max_bytes {
        return Err(StoreError::Custom(format!(
            "file {} length {len} exceeds safety limit {max_bytes}",
            path.display()
        )));
    }
    let cap = usize::try_from(len)
        .map_err(|_| StoreError::Custom("file length exceeds usize".to_string()))?;
    let mut buf = Vec::with_capacity(cap);
    f.seek(SeekFrom::Start(0))
        .map_err(|e| StoreError::Custom(format!("failed seeking {}: {e}", path.display())))?;
    let mut reader = BufReader::new(f.take(max_bytes + 1));
    reader
        .read_to_end(&mut buf)
        .map_err(|e| StoreError::Custom(format!("failed reading {}: {e}", path.display())))?;
    if (buf.len() as u64) > max_bytes {
        return Err(StoreError::Custom(format!(
            "file {} grew beyond safety limit {max_bytes} during read",
            path.display()
        )));
    }
    Ok(buf)
}

#[cfg(not(unix))]
fn is_hardlink_fallback_err(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::CrossesDevices
            | io::ErrorKind::PermissionDenied
            | io::ErrorKind::Unsupported
    )
}

#[cfg(not(unix))]
fn fsync_dir(dir: &Path) -> Result<(), StoreError> {
    Err(StoreError::Custom(format!(
        "durable directory fsync on {} requires a Unix platform",
        dir.display()
    )))
}

fn copy_fd_prefix_into_file_and_fsync(
    src_fd: &File,
    label: &str,
    mut writer: File,
    dst_label: &Path,
    len: u64,
) -> Result<(), StoreError> {
    let mut buf = vec![0u8; 256 * 1024];
    let mut off = 0u64;
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        while off < len {
            let want = (len - off).min(buf.len() as u64) as usize;
            let n = src_fd.read_at(&mut buf[..want], off).map_err(|e| {
                StoreError::Custom(format!(
                    "failed read_at {label} offset {off} during checkpoint: {e}"
                ))
            })?;
            if n == 0 {
                return Err(StoreError::Custom(format!(
                    "unexpected EOF copying {label} ({off}/{len} bytes)"
                )));
            }
            writer.write_all(&buf[..n]).map_err(|e| {
                StoreError::Custom(format!(
                    "failed writing {} during checkpoint: {e}",
                    dst_label.display()
                ))
            })?;
            off += n as u64;
        }
    }
    #[cfg(not(unix))]
    {
        let mut reader = src_fd
            .try_clone()
            .map_err(|e| StoreError::Custom(format!("failed cloning {label} fd: {e}")))?;
        reader
            .seek(SeekFrom::Start(0))
            .map_err(|e| StoreError::Custom(format!("failed seeking {label} to 0: {e}")))?;
        while off < len {
            let want = (len - off).min(buf.len() as u64) as usize;
            let n = reader.read(&mut buf[..want]).map_err(|e| {
                StoreError::Custom(format!("failed reading {label} during checkpoint: {e}"))
            })?;
            if n == 0 {
                return Err(StoreError::Custom(format!(
                    "unexpected EOF copying {label} ({off}/{len} bytes)"
                )));
            }
            writer.write_all(&buf[..n]).map_err(|e| {
                StoreError::Custom(format!(
                    "failed writing {} during checkpoint: {e}",
                    dst_label.display()
                ))
            })?;
            off += n as u64;
        }
    }
    writer.sync_all().map_err(|e| {
        StoreError::Custom(format!(
            "failed fsyncing checkpoint file {}: {e}",
            dst_label.display()
        ))
    })
}

#[cfg(all(test, not(unix)))]
mod non_unix_tests {
    use super::*;

    #[test]
    fn pure_rust_history_fails_closed_on_non_unix() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024)
            .expect_err("non-Unix open must fail closed without durable dir fsync / inode checks");
        assert!(err.to_string().contains("Unix"), "unexpected error: {err}");
    }
}

#[cfg(all(test, unix))]
#[path = "pure_rust_history_run_tests.rs"]
mod run_tests;

#[cfg(all(test, unix))]
mod tests {
    use std::fs::OpenOptions;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    use super::*;
    use crate::backend::chain_history::{
        CHAIN_HISTORY_TABLES, CODE_TABLES_WITH_LEGACY_FALLBACK, ETHREXDB_STATE_TABLES,
        LEGACY_JOURNAL_TABLES, SIDECAR_METADATA_TABLES,
    };

    fn segment_path(history_dir: &Path, seg_id: u32) -> PathBuf {
        history_dir.join(segment_filename(seg_id))
    }

    fn wal_path(history_dir: &Path, wal_id: u64) -> PathBuf {
        history_dir.join(wal_filename(wal_id))
    }

    fn list_segment_files(history_dir: &Path) -> Result<Vec<(u32, PathBuf)>, StoreError> {
        let handle = HistoryDirHandle::open_existing(history_dir)?;
        Ok(handle
            .list_segment_files()?
            .into_iter()
            .map(|(id, name)| (id, history_dir.join(name)))
            .collect())
    }

    #[test]
    fn crc32c_slices_match_bytewise_for_offsets_tails_and_incremental_updates() {
        let data: Vec<u8> = (0..=255u8).cycle().take(4104).collect();
        for offset in 0..8 {
            for len in (0..=65).chain([255, 256, 257, 4095, 4096]) {
                let input = &data[offset..offset + len];
                for seed in [0, 0x1357_9bdf, u32::MAX] {
                    let expected = !input.iter().fold(!seed, |crc, &byte| {
                        (crc >> 8) ^ CRC32C_TABLE[usize::from(crc as u8 ^ byte)]
                    });
                    assert_eq!(crc32c_update(seed, input), expected);
                    for split in 0..=len.min(16) {
                        let (a, b) = input.split_at(split);
                        assert_eq!(crc32c_update(crc32c_update(seed, a), b), expected);
                    }
                }
            }
        }
    }

    #[test]
    fn crc32c_rfc3720_known_answer_test() {
        assert_eq!(crc32c(b""), 0);
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
        // Verify streaming update equals single-shot crc32c.
        let c1 = crc32c_update(0, b"1234");
        let c2 = crc32c_update(c1, b"56789");
        assert_eq!(c2, 0xe306_9283);
    }

    #[test]
    fn all_active_tables_roundtrip_across_sync_wal_and_flush_and_noop_state_tables() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("open");
        assert!(!db.has_legacy_state_trie().expect("has_legacy_state_trie"));
        assert!(EthrexDbChainHistory::default_code_slab_enabled());
        assert!(
            dir.path()
                .join(CHAIN_HISTORY_SUBDIR)
                .join(FORMAT_ID_FILENAME)
                .exists()
        );
        assert!(
            dir.path()
                .join(CHAIN_HISTORY_SUBDIR)
                .join("manifest.bin")
                .exists()
        );

        // Write inline (<= 64 B) and cold segment (> 64 B) entries to every persistent table.
        let mut expected: Vec<(&'static str, Vec<u8>, Vec<u8>)> = Vec::new();
        {
            let mut tx = db.begin_write().expect("begin_write");
            for (i, &tbl) in CHAIN_HISTORY_TABLES
                .iter()
                .chain(SIDECAR_METADATA_TABLES.iter())
                .chain(CODE_TABLES_WITH_LEGACY_FALLBACK.iter())
                .enumerate()
            {
                let k_inline = format!("inline-{i:02}").into_bytes();
                let v_inline = format!("small-val-{i:02}").into_bytes();
                let k_cold = format!("cold-{i:02}").into_bytes();
                let v_cold = vec![(i as u8).wrapping_mul(17).wrapping_add(3); 4096 + i * 137];
                tx.put(tbl, &k_inline, &v_inline).expect("put inline");
                tx.put(tbl, &k_cold, &v_cold).expect("put cold");
                expected.push((tbl, k_inline, v_inline));
                expected.push((tbl, k_cold, v_cold));
            }
            // Writes to native EthrexDB state & legacy STATE_HISTORY tables must be clean no-ops.
            for &tbl in ETHREXDB_STATE_TABLES
                .iter()
                .chain(LEGACY_JOURNAL_TABLES.iter())
            {
                tx.put(tbl, b"k", b"v").expect("noop put");
                tx.delete(tbl, b"k").expect("noop delete");
                tx.delete_range(tbl, b"a", b"z").expect("noop delete_range");
            }
            tx.commit().expect("commit");
        }
        // Unknown table must fail closed.
        {
            let mut bad_tx = db.begin_write().expect("begin_write");
            assert!(bad_tx.put("nonexistent_table", b"k", b"v").is_err());
        }

        db.sync_wal().expect("sync_wal");
        drop(db);

        // Phase 1 reopen: WAL replay over initial manifest.
        let db = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("reopen wal");
        {
            let view = db.begin_read().expect("begin_read");
            for (tbl, k, v) in &expected {
                assert_eq!(
                    view.get(tbl, k).expect("get").as_deref(),
                    Some(v.as_slice())
                );
                let mut seen = Vec::new();
                assert!(
                    db.get_pinned_with(tbl, k, &mut |b| seen.extend_from_slice(b))
                        .expect("get_pinned_with")
                );
                assert_eq!(seen, *v);
                seen.clear();
                assert!(
                    db.get_pinned_no_cache_with(tbl, k, &mut |b| seen.extend_from_slice(b))
                        .expect("get_pinned_no_cache_with")
                );
                assert_eq!(seen, *v);
            }
            for &tbl in ETHREXDB_STATE_TABLES
                .iter()
                .chain(LEGACY_JOURNAL_TABLES.iter())
            {
                assert_eq!(view.get(tbl, b"k").expect("noop get"), None);
                assert_eq!(view.first_key(tbl).expect("noop first"), None);
                assert_eq!(view.last_key(tbl).expect("noop last"), None);
                assert_eq!(
                    view.prefix_iterator(tbl, b"").expect("noop iter").count(),
                    0
                );
            }
        }

        // Phase 2 reopen: manifest compaction + WAL rotation via flush().
        db.flush().expect("flush");
        db.flush_cancellable(&AtomicBool::new(false))
            .expect("second flush");
        drop(db);

        let db = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("reopen manifest");
        let view = db.begin_read().expect("begin_read after manifest");
        for (tbl, k, v) in &expected {
            assert_eq!(
                view.get(tbl, k).expect("get").as_deref(),
                Some(v.as_slice())
            );
        }
    }

    #[test]
    fn receipts_v2_prefix_scan_and_composite_40byte_execution_witnesses_range_pruning() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("open");

        let bh_a = [0x11u8; 32];
        let bh_b = [0x22u8; 32];
        let witness_key = |blk: u64, fork_byte: u8| -> Vec<u8> {
            let mut k = Vec::with_capacity(40);
            k.extend_from_slice(&blk.to_be_bytes());
            k.extend_from_slice(&[fork_byte; 32]);
            k
        };

        {
            let mut tx = db.begin_write().expect("begin_write");
            for idx in 0u64..4 {
                let mut ka = Vec::with_capacity(40);
                ka.extend_from_slice(&bh_a);
                ka.extend_from_slice(&idx.to_be_bytes());
                tx.put(RECEIPTS_V2, &ka, &vec![0xA0 + idx as u8; 256])
                    .expect("put receipt a");

                let mut kb = Vec::with_capacity(40);
                kb.extend_from_slice(&bh_b);
                kb.extend_from_slice(&idx.to_be_bytes());
                tx.put(RECEIPTS_V2, &kb, &vec![0xB0 + idx as u8; 256])
                    .expect("put receipt b");
            }
            // Populate real 40-byte composite keys (`block_number_be || block_hash`) with two
            // competing fork hashes per height.
            for blk in 10u64..16 {
                tx.put(
                    EXECUTION_WITNESSES,
                    &witness_key(blk, 0x01),
                    &vec![blk as u8; 512],
                )
                .expect("put witness fork 1");
                tx.put(
                    EXECUTION_WITNESSES,
                    &witness_key(blk, 0x02),
                    &vec![(blk as u8) ^ 0xFF; 512],
                )
                .expect("put witness fork 2");
            }
            tx.commit().expect("commit");
        }

        let view = db.begin_read().expect("begin_read");
        let a_rows: Vec<_> = view
            .prefix_iterator(RECEIPTS_V2, &bh_a)
            .expect("prefix_iterator")
            .map(|r| r.expect("row ok"))
            .take_while(|(k, _)| k.starts_with(&bh_a))
            .collect();
        assert_eq!(a_rows.len(), 4);
        assert_eq!(a_rows[0].1.as_ref(), vec![0xA0u8; 256].as_slice());
        assert_eq!(a_rows[3].1.as_ref(), vec![0xA3u8; 256].as_slice());

        assert_eq!(
            view.first_key(EXECUTION_WITNESSES).expect("first_key"),
            Some(witness_key(10, 0x01))
        );
        assert_eq!(
            view.last_key(EXECUTION_WITNESSES).expect("last_key"),
            Some(witness_key(15, 0x02))
        );

        // Half-open delete_range `[12 || 0x00..00, 14 || 0x00..00)` removes both forks at 12 & 13
        // while keeping 10, 11, 14, 15.
        {
            let mut tx = db.begin_write().expect("begin_write prune");
            tx.delete_range(
                EXECUTION_WITNESSES,
                &witness_key(12, 0x00),
                &witness_key(14, 0x00),
            )
            .expect("delete_range");
            // start >= end is a no-op.
            tx.delete_range(
                EXECUTION_WITNESSES,
                &witness_key(15, 0x00),
                &witness_key(14, 0x00),
            )
            .expect("noop delete_range");
            tx.commit().expect("commit prune");
        }
        db.sync_wal().expect("sync_wal");
        drop(view);
        drop(db);

        let db = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("reopen");
        let view = db.begin_read().expect("begin_read");
        let remaining: Vec<(u64, u8)> = view
            .prefix_iterator(EXECUTION_WITNESSES, &[])
            .expect("iter")
            .map(|r| {
                let (k, _) = r.expect("ok");
                let blk = u64::from_be_bytes(k[0..8].try_into().expect("8 bytes"));
                (blk, k[8])
            })
            .collect();
        assert_eq!(
            remaining,
            vec![
                (10, 0x01),
                (10, 0x02),
                (11, 0x01),
                (11, 0x02),
                (14, 0x01),
                (14, 0x02),
                (15, 0x01),
                (15, 0x02),
            ]
        );
    }

    #[test]
    fn transaction_locations_merge_across_reorgs_inline_and_cold() {
        use ethrex_common::H256;
        use ethrex_rlp::decode::RLPDecode;
        use ethrex_rlp::encode::RLPEncode;

        let dir = tempfile::tempdir().expect("tempdir");
        let db = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("open");

        let tx_hash = [0xABu8; 32];
        let loc1 = (1u64, H256::from([0x01u8; 32]), 0u64);
        let loc1_reorg = (1u64, H256::from([0x01u8; 32]), 7u64);
        let loc2 = (2u64, H256::from([0x02u8; 32]), 1u64);
        let loc3 = (2u64, H256::from([0x03u8; 32]), 2u64);
        let loc4 = (3u64, H256::from([0x04u8; 32]), 3u64);

        // Merge on non-TRANSACTION_LOCATIONS table must fail closed.
        {
            let mut tx = db.begin_write().expect("begin_write");
            assert!(
                tx.merge(HEADERS, &tx_hash, &vec![loc1].encode_to_vec())
                    .is_err()
            );
        }

        // Batch 1: initial merge (inline <= 64 B).
        {
            let mut tx = db.begin_write().expect("b1");
            tx.merge(TRANSACTION_LOCATIONS, &tx_hash, &vec![loc1].encode_to_vec())
                .expect("m1");
            tx.commit().expect("c1");
        }
        // Batch 2: merge duplicate block_hash (replaces index 0 -> 7) + loc2 + loc3 (> 64 B -> cold).
        {
            let mut tx = db.begin_write().expect("b2");
            tx.merge(
                TRANSACTION_LOCATIONS,
                &tx_hash,
                &vec![loc1_reorg].encode_to_vec(),
            )
            .expect("m1 dup");
            tx.merge(TRANSACTION_LOCATIONS, &tx_hash, &vec![loc2].encode_to_vec())
                .expect("m2");
            tx.merge(TRANSACTION_LOCATIONS, &tx_hash, &vec![loc3].encode_to_vec())
                .expect("m3");
            tx.commit().expect("c2");
        }
        // Batch 3: merge against existing cold-segment value.
        {
            let mut tx = db.begin_write().expect("b3");
            tx.merge(TRANSACTION_LOCATIONS, &tx_hash, &vec![loc4].encode_to_vec())
                .expect("m4");
            tx.commit().expect("c3");
        }
        // Corrupt merge operand in a batch must fail atomically without publishing sibling writes.
        {
            let mut tx = db.begin_write().expect("b_bad");
            tx.put(MISC_VALUES, b"should_not_commit", b"nope")
                .expect("put sibling");
            tx.merge(TRANSACTION_LOCATIONS, &tx_hash, b"not-valid-rlp")
                .expect("queue bad merge");
            assert!(
                tx.commit().is_err(),
                "corrupt merge operand must fail closed"
            );
        }
        assert_eq!(
            db.begin_read()
                .expect("read")
                .get(MISC_VALUES, b"should_not_commit")
                .expect("get"),
            None,
            "failed merge batch must not publish sibling writes"
        );
        db.sync_wal().expect("sync_wal");

        let raw = db
            .begin_read()
            .expect("read")
            .get(TRANSACTION_LOCATIONS, &tx_hash)
            .expect("get")
            .expect("some");
        let decoded = <Vec<(u64, H256, u64)>>::decode(&raw).expect("decode merged locs");
        assert_eq!(decoded, vec![loc1_reorg, loc2, loc3, loc4]);

        // Batch 4: delete then merge in the same batch must reset to only loc2.
        {
            let mut tx = db.begin_write().expect("b4");
            tx.delete(TRANSACTION_LOCATIONS, &tx_hash).expect("del");
            tx.merge(TRANSACTION_LOCATIONS, &tx_hash, &vec![loc2].encode_to_vec())
                .expect("m2 after del");
            tx.commit().expect("c4");
        }
        db.flush().expect("flush");
        drop(db);

        let db = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("reopen");
        let raw = db
            .begin_read()
            .expect("read")
            .get(TRANSACTION_LOCATIONS, &tx_hash)
            .expect("get")
            .expect("some");
        assert_eq!(
            <Vec<(u64, H256, u64)>>::decode(&raw).expect("decode after reopen"),
            vec![loc2]
        );
    }

    #[test]
    fn mvcc_snapshot_isolation_and_concurrent_writers_retain_ownership() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Arc::new(EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("open"));

        let cold_v1 = vec![0x5Au8; 512];
        {
            let mut tx = db.begin_write().expect("b1");
            tx.put(MISC_VALUES, b"k1", b"v1").expect("put k1");
            tx.put(HEADERS, b"h1", &cold_v1).expect("put h1");
            tx.commit().expect("c1");
        }

        let snap = db.begin_snapshot_read().expect("snapshot");
        let locked = db.begin_locked(HEADERS).expect("locked");

        // Concurrent writers mutating inline + cold tables across 4 threads.
        let handles: Vec<_> = (0u32..4)
            .map(|t| {
                let db = Arc::clone(&db);
                thread::spawn(move || {
                    for i in 0u32..16 {
                        let mut tx = db.begin_write().expect("bw");
                        let key = format!("t{t}-k{i}").into_bytes();
                        let val = vec![(t as u8) ^ (i as u8); 256];
                        tx.put(BODIES, &key, &val).expect("put");
                        tx.put(MISC_VALUES, b"k1", b"v2").expect("overwrite k1");
                        tx.commit().expect("commit");
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("writer thread");
        }
        db.clear_table(HEADERS).expect("clear headers");

        // Snapshot & locked view still see exact point-in-time state!
        assert_eq!(
            snap.get(MISC_VALUES, b"k1").expect("snap k1"),
            Some(b"v1".to_vec())
        );
        assert_eq!(
            snap.get(HEADERS, b"h1").expect("snap h1"),
            Some(cold_v1.clone())
        );
        assert_eq!(locked.get(b"h1").expect("locked h1"), Some(cold_v1));

        // Dropping `db` while `snap` is still alive MUST retain `<datadir>/LOCK` ownership!
        drop(db);
        assert!(matches!(
            EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024),
            Err(StoreError::LockError)
        ));
        drop(snap);
        drop(locked);

        // Once all views drop, reopen succeeds cleanly and sees all 64 concurrent writes.
        let reopened = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("reopen");
        let view = reopened.begin_read().expect("read");
        assert_eq!(
            view.get(MISC_VALUES, b"k1").expect("k1"),
            Some(b"v2".to_vec())
        );
        for t in 0u32..4 {
            for i in 0u32..16 {
                let key = format!("t{t}-k{i}").into_bytes();
                assert_eq!(
                    view.get(BODIES, &key).expect("get body"),
                    Some(vec![(t as u8) ^ (i as u8); 256])
                );
            }
        }
    }

    #[test]
    fn crash_recovery_tail_truncation_vs_fail_closed_corruption_and_substitution() {
        let dir = tempfile::tempdir().expect("tempdir");
        let durable_val = vec![0x33u8; 512];
        let torn_val = vec![0x44u8; 512];
        {
            let db = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("open");
            let mut tx1 = db.begin_write().expect("tx1");
            tx1.put(HEADERS, b"durable", &durable_val)
                .expect("put durable");
            tx1.commit().expect("c1");
            db.sync_wal().expect("sync durable");

            let mut tx2 = db.begin_write().expect("tx2");
            tx2.put(HEADERS, b"torn", &torn_val).expect("put torn");
            tx2.commit().expect("c2");
        }

        let history_dir = dir.path().join(CHAIN_HISTORY_SUBDIR);
        let wal0 = wal_path(&history_dir, 0);
        let seg0 = segment_path(&history_dir, 0);
        let orig_wal = fs::read(&wal0).expect("read wal0");
        let orig_seg = fs::read(&seg0).expect("read seg0");

        // Case A: Truncated trailing WAL payload -> recovers durable frame cleanly & reclaims torn
        // active-segment tail!
        fs::write(&wal0, &orig_wal[..orig_wal.len() - 10]).expect("truncate wal0");
        {
            let db = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("recover tail");
            let view = db.begin_read().expect("read");
            assert_eq!(
                view.get(HEADERS, b"durable").expect("get"),
                Some(durable_val.clone())
            );
            assert_eq!(view.get(HEADERS, b"torn").expect("get"), None);
        }
        assert_eq!(
            fs::metadata(&seg0).expect("seg0 meta").len(),
            (SEGMENT_RECORD_HEADER_LEN + durable_val.len()) as u64,
            "torn active-segment tail bytes must be reclaimed on recovery"
        );

        // Case B: Un-synced trailing WAL frame referencing physically truncated segment -> drops
        // torn trailing frame cleanly and keeps durable frame!
        fs::write(&wal0, &orig_wal).expect("restore wal0");
        fs::write(&seg0, &orig_seg[..orig_seg.len() - 100]).expect("truncate seg0 tail");
        {
            let db = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024)
                .expect("recover torn segment tail");
            let view = db.begin_read().expect("read");
            assert_eq!(
                view.get(HEADERS, b"durable").expect("get"),
                Some(durable_val.clone())
            );
            assert_eq!(view.get(HEADERS, b"torn").expect("get"), None);
        }

        // Case C1: Unsynced trailing segment payload CRC mismatch (strictly beyond `durable.bin`,
        // as on ext4/NVMe sudden power loss with full inode size + partial data blocks) ->
        // recovers durable frame cleanly & drops torn unsynced tail!
        fs::write(&wal0, &orig_wal).expect("restore wal0");
        let mut torn_unsynced_seg = orig_seg.clone();
        let last = torn_unsynced_seg.len() - 1;
        torn_unsynced_seg[last] ^= 0xFF;
        fs::write(&seg0, &torn_unsynced_seg).expect("corrupt unsynced seg0 tail");
        {
            let db = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024)
                .expect("recover torn unsynced segment payload");
            let view = db.begin_read().expect("read");
            assert_eq!(
                view.get(HEADERS, b"durable").expect("get"),
                Some(durable_val)
            );
            assert_eq!(view.get(HEADERS, b"torn").expect("get"), None);
        }

        // Case C2: Synced/durable segment payload bit-flip (inside `durable.bin` boundary!) MUST
        // fail closed instead of silently losing acknowledged durable history!
        fs::write(&wal0, &orig_wal).expect("restore wal0");
        let mut corrupt_durable_seg = orig_seg.clone();
        corrupt_durable_seg[SEGMENT_RECORD_HEADER_LEN + 2] ^= 0xFF;
        fs::write(&seg0, &corrupt_durable_seg).expect("corrupt durable seg0 payload");
        assert!(
            EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).is_err(),
            "durable segment payload corruption must fail closed"
        );

        // Case D: Full-length WAL payload bit-flip in a synced batch MUST fail closed!
        fs::write(&seg0, &orig_seg).expect("restore seg0");
        let mut corrupt_wal = orig_wal;
        corrupt_wal[WAL_FRAME_HEADER_LEN + 2] ^= 0xFF;
        fs::write(&wal0, &corrupt_wal).expect("corrupt synced frame");
        assert!(
            EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).is_err(),
            "corrupt synced WAL frame must fail closed"
        );

        // Case E: Missing manifest.bin on initialized directory MUST fail closed!
        let m_dir = tempfile::tempdir().expect("m_dir");
        {
            let db = EthrexDbChainHistory::open(m_dir.path(), 4 * 1024 * 1024).expect("open");
            let mut tx = db.begin_write().expect("tx");
            tx.put(HEADERS, b"k", &vec![0x99u8; 512]).expect("put");
            tx.commit().expect("commit");
            db.flush().expect("flush");
        }
        let mpath = m_dir.path().join(CHAIN_HISTORY_SUBDIR).join("manifest.bin");
        fs::remove_file(&mpath).expect("remove manifest");
        assert!(
            EthrexDbChainHistory::open(m_dir.path(), 4 * 1024 * 1024).is_err(),
            "missing manifest.bin must fail closed"
        );

        // Case F: Manifest-referenced missing segment MUST fail closed on open (never recreated!),
        // AND substituting a different valid record of identical length is caught by ValueLoc.crc32c!
        let sub_dir = tempfile::tempdir().expect("sub_dir");
        {
            let db = EthrexDbChainHistory::open(sub_dir.path(), 4 * 1024 * 1024).expect("open");
            let mut tx = db.begin_write().expect("tx");
            tx.put(HEADERS, b"k1", &vec![0x11u8; 256]).expect("put");
            tx.commit().expect("commit");
            db.flush().expect("flush");
        }
        let sub_seg0 = segment_path(&sub_dir.path().join(CHAIN_HISTORY_SUBDIR), 0);
        let orig_sub_seg = fs::read(&sub_seg0).expect("read");
        fs::remove_file(&sub_seg0).expect("remove seg0");
        assert!(
            EthrexDbChainHistory::open(sub_dir.path(), 4 * 1024 * 1024).is_err(),
            "missing manifest-referenced segment must fail closed"
        );
        // Write a different valid CRC32C record of the EXACT SAME length at offset 0.
        let fake_val = vec![0x22u8; 256];
        let mut fake_rec = Vec::with_capacity(SEGMENT_RECORD_HEADER_LEN + fake_val.len());
        fake_rec.extend_from_slice(&SEGMENT_MAGIC);
        fake_rec.extend_from_slice(&(fake_val.len() as u32).to_le_bytes());
        fake_rec.extend_from_slice(&crc32c(&fake_val).to_le_bytes());
        fake_rec.extend_from_slice(&fake_val);
        assert_eq!(fake_rec.len(), orig_sub_seg.len());
        fs::write(&sub_seg0, &fake_rec).expect("write substituted segment");
        let db = EthrexDbChainHistory::open(sub_dir.path(), 4 * 1024 * 1024).expect("open sub");
        assert!(
            db.begin_read().expect("read").get(HEADERS, b"k1").is_err(),
            "substituted record of identical length must fail closed via ValueLoc.crc32c"
        );
    }

    #[test]
    fn wal_sequence_gap_fails_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        {
            let db = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("open");
            for i in 0u8..3 {
                let mut tx = db.begin_write().expect("tx");
                tx.put(MISC_VALUES, &[i], &[i]).expect("put");
                tx.commit().expect("commit");
            }
        }
        // Rewrite wal-000000.log keeping seq=1 and seq=3 (dropping seq=2) -> must fail closed!
        let wal0 = wal_path(&dir.path().join(CHAIN_HISTORY_SUBDIR), 0);
        let f1 = encode_wal_frame(
            1,
            &[WalOp::PutInline {
                table_id: 9,
                key: vec![0],
                value: vec![0],
            }],
        )
        .expect("f1");
        let f3 = encode_wal_frame(
            3,
            &[WalOp::PutInline {
                table_id: 9,
                key: vec![2],
                value: vec![2],
            }],
        )
        .expect("f3");
        let mut combined = f1;
        combined.extend_from_slice(&f3);
        fs::write(&wal0, &combined).expect("write gap wal");
        let err = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024)
            .expect_err("WAL sequence gap must fail closed");
        assert!(err.to_string().contains("sequence gap"), "err={err}");
    }

    #[test]
    fn segment_rotation_sealed_hardlink_checkpoint_and_dead_segment_reclamation() {
        let dir = tempfile::tempdir().expect("live");
        let ckpt_dir = tempfile::tempdir().expect("ckpt");

        // Small 2 KiB segment rotate threshold forces multiple sealed segments quickly.
        let db = EthrexDbChainHistory::open_with_small_segments_for_test(
            dir.path(),
            4 * 1024 * 1024,
            2048,
        )
        .expect("open small segs");

        for i in 0u32..8 {
            let mut tx = db.begin_write().expect("tx");
            tx.put(BODIES, &i.to_be_bytes(), &vec![i as u8; 1024])
                .expect("put");
            tx.commit().expect("commit");
        }
        db.flush().expect("flush");

        let history_dir = dir.path().join(CHAIN_HISTORY_SUBDIR);
        let segs_before = list_segment_files(&history_dir).expect("list segs");
        assert!(
            segs_before.len() >= 3,
            "expected multiple rotated segments, got {}",
            segs_before.len()
        );

        // Checkpoint onto live dir MUST fail closed; fresh child ckpt_path succeeds and
        // hard-links sealed segments; second checkpoint onto same populated ckpt_path MUST fail!
        let ckpt_path = ckpt_dir.path().join("ckpt_out");
        assert!(db.create_checkpoint(dir.path()).is_err());
        db.create_checkpoint(&ckpt_path).expect("checkpoint");
        assert!(db.create_checkpoint(&ckpt_path).is_err());

        // Clear BODIES and flush -> dead sealed segments (seg_id < active_seg_id) are reclaimed
        // on live DB, while checkpoint keeps all 8 records intact!
        db.clear_table(BODIES).expect("clear bodies");
        db.flush().expect("flush reclaim");
        let segs_after = list_segment_files(&history_dir).expect("list segs after");
        assert!(
            segs_after.len() < segs_before.len(),
            "dead sealed segments should be reclaimed (before={}, after={})",
            segs_before.len(),
            segs_after.len()
        );

        let ckpt_db = EthrexDbChainHistory::open(&ckpt_path, 4 * 1024 * 1024).expect("open ckpt");
        let view = ckpt_db.begin_read().expect("read ckpt");
        for i in 0u32..8 {
            assert_eq!(
                view.get(BODIES, &i.to_be_bytes()).expect("get ckpt"),
                Some(vec![i as u8; 1024])
            );
        }
    }

    #[test]
    fn exclusive_lock_legacy_refusal_and_symlink_rejection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db1 = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("open 1");
        let err = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024)
            .expect_err("second concurrent open must fail with LockError");
        assert!(
            matches!(err, StoreError::LockError),
            "unexpected err: {err}"
        );
        drop(db1);
        let _db2 = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024)
            .expect("reopen after drop succeeds");

        // Legacy RocksDB datadir (CURRENT present, EVEN WITH chain_history/ present) must fail!
        let legacy = tempfile::tempdir().expect("legacy");
        fs::write(legacy.path().join("CURRENT"), b"MANIFEST-000001\n").expect("write CURRENT");
        fs::create_dir(legacy.path().join(CHAIN_HISTORY_SUBDIR)).expect("mkdir");
        let err = EthrexDbChainHistory::open(legacy.path(), 4 * 1024 * 1024)
            .expect_err("mixed RocksDB + chain_history datadir must be refused");
        assert!(
            err.to_string()
                .contains("refusing to open legacy RocksDB datadir"),
            "err={err}"
        );

        // Symlinked chain_history/ directory must be refused!
        #[cfg(unix)]
        {
            let target = tempfile::tempdir().expect("target");
            let aliased = tempfile::tempdir().expect("aliased");
            std::os::unix::fs::symlink(target.path(), aliased.path().join(CHAIN_HISTORY_SUBDIR))
                .expect("symlink");
            assert!(
                EthrexDbChainHistory::open(aliased.path(), 4 * 1024 * 1024).is_err(),
                "symlinked chain_history/ must fail closed"
            );
        }
    }

    #[test]
    fn canonical_multi_get_matches_scalar_after_flush_and_overwrite() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = EthrexDbChainHistory::open_with_sst_tuning_for_test(
            dir.path(),
            1 << 20,
            64 << 10,
            16,
            8 << 10,
        )
        .expect("open");
        let mut tx = db.begin_write().expect("write");
        for n in 0..1024_u64 {
            tx.put(CANONICAL_BLOCK_HASHES, &n.to_le_bytes(), &n.to_be_bytes())
                .expect("put");
        }
        tx.commit().expect("commit");
        db.flush().expect("flush to SST");
        let mut tx = db.begin_write().expect("overwrite");
        tx.delete(CANONICAL_BLOCK_HASHES, &2_u64.to_le_bytes())
            .expect("delete");
        tx.put(CANONICAL_BLOCK_HASHES, &3_u64.to_le_bytes(), b"new")
            .expect("new");
        tx.commit().expect("commit");
        let view = db.begin_read().expect("snapshot");
        let keys = [0_u64, 256, 512, 1, 1, 2, 3, 1023, 1100].map(u64::to_le_bytes);
        let refs = keys.each_ref().map(|k| k.as_slice());
        for (result, key) in view
            .multi_get(CANONICAL_BLOCK_HASHES, &refs)
            .into_iter()
            .zip(refs)
        {
            assert_eq!(
                result.expect("batch"),
                view.get(CANONICAL_BLOCK_HASHES, key).expect("scalar")
            );
        }
    }

    #[test]
    fn checkpoint_rebind_readonly_probe_and_speculative_size_cap() {
        let live_dir = tempfile::tempdir().expect("live");
        let ckpt_dir = tempfile::tempdir().expect("ckpt");

        // Probe on empty directory without chain_history/ returns Ok(None) without creating files.
        assert_eq!(
            EthrexDbChainHistory::read_metadata_value_readonly(
                live_dir.path(),
                MISC_VALUES,
                b"code_slab"
            )
            .expect("probe empty"),
            None
        );
        assert!(!live_dir.path().join("LOCK").exists());

        let db = EthrexDbChainHistory::open(live_dir.path(), 4 * 1024 * 1024).expect("open");
        let cold_meta = vec![0x77u8; 256];
        {
            let mut tx = db.begin_write().expect("tx1");
            tx.put(MISC_VALUES, b"code_slab", b"@datadir/code.slab")
                .expect("put inline");
            tx.put(MISC_VALUES, b"cold_meta", &cold_meta)
                .expect("put cold");
            tx.put(HEADERS, b"h1", &vec![0x11u8; 512]).expect("put h1");
            tx.commit().expect("commit");
        }
        db.sync_wal().expect("sync_wal");

        // Speculative read enforces `max_value_bytes` before cold I/O.
        let spec_view = db.begin_read().expect("spec read view");
        let SpeculativeBatchResult::Completed(spec) = spec_view.speculative_multi_get_until(
            HEADERS,
            &[b"h1".as_slice(), b"missing".as_slice()],
            false,
            Some(128),
            &|| false,
        ) else {
            panic!("expected complete speculative batch");
        };
        drop(spec_view);
        assert!(spec[0].is_err(), "512 B value must fail 128 B cap");
        assert_eq!(spec[1].as_ref().expect("missing ok"), &None);

        // Read-only probe works while live writer holds exclusive LOCK.
        assert_eq!(
            EthrexDbChainHistory::read_metadata_value_readonly(
                live_dir.path(),
                MISC_VALUES,
                b"code_slab"
            )
            .expect("probe live inline"),
            Some(b"@datadir/code.slab".to_vec())
        );
        assert_eq!(
            EthrexDbChainHistory::read_metadata_value_readonly(
                live_dir.path(),
                MISC_VALUES,
                b"cold_meta"
            )
            .expect("probe live cold"),
            Some(cold_meta.clone())
        );

        // Create checkpoint into non-existent child path (portable across Unix & non-Unix),
        // then mutate live DB further to prove full isolation.
        let ckpt_path = ckpt_dir.path().join("ckpt_rebind");
        db.create_checkpoint(&ckpt_path).expect("checkpoint");
        {
            let mut tx = db.begin_write().expect("live post-ckpt");
            tx.put(MISC_VALUES, b"post_ckpt", b"only-in-live")
                .expect("put");
            tx.commit().expect("commit");
        }

        // Rebind checkpoint metadata and probe it read-only.
        EthrexDbChainHistory::rebind_checkpoint_metadata(
            &ckpt_path,
            MISC_VALUES,
            b"code_slab",
            b"@checkpoint/code.slab",
        )
        .expect("rebind");
        assert_eq!(
            EthrexDbChainHistory::read_metadata_value_readonly(
                &ckpt_path,
                MISC_VALUES,
                b"code_slab"
            )
            .expect("probe ckpt"),
            Some(b"@checkpoint/code.slab".to_vec())
        );

        let ckpt_db = EthrexDbChainHistory::open(&ckpt_path, 4 * 1024 * 1024).expect("open ckpt");
        let ckpt_view = ckpt_db.begin_read().expect("ckpt read");
        assert_eq!(
            ckpt_view.get(MISC_VALUES, b"code_slab").expect("get"),
            Some(b"@checkpoint/code.slab".to_vec())
        );
        assert_eq!(
            ckpt_view.get(MISC_VALUES, b"cold_meta").expect("get"),
            Some(cold_meta)
        );
        assert_eq!(ckpt_view.get(MISC_VALUES, b"post_ckpt").expect("get"), None);
        assert_eq!(
            ckpt_view.get(HEADERS, b"h1").expect("get"),
            Some(vec![0x11u8; 512])
        );
    }

    #[test]
    fn cold_value_cache_strictly_bounded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = EthrexDbChainHistory::open(dir.path(), MIN_VALUE_CACHE_BYTES).expect("open");
        {
            let mut tx = db.begin_write().expect("tx");
            for i in 0u32..64 {
                tx.put(BODIES, &i.to_be_bytes(), &vec![i as u8; 64 * 1024])
                    .expect("put 64 KiB body");
            }
            tx.commit().expect("commit");
        }
        let view = db.begin_read().expect("read");
        for i in 0u32..64 {
            let v = view
                .get(BODIES, &i.to_be_bytes())
                .expect("get")
                .expect("some");
            assert_eq!(v.len(), 64 * 1024);
            assert_eq!(v[0], i as u8);
        }
        let (used, max) = db.value_cache_stats();
        let (sst_used, sst_max) = db.sst_block_cache_stats();
        let stats = db.db_stats().expect("history cache stats");
        assert_eq!(stats.block_cache_usage_bytes, (used + sst_used) as u64);
        assert_eq!(stats.block_cache_capacity_bytes, (max + sst_max) as u64);
        assert!(
            used <= max && max == MIN_VALUE_CACHE_BYTES,
            "cold value cache exceeded budget: used={used} max={max}"
        );
    }

    #[test]
    fn missing_wal_zeroed_durable_suffix_interrupted_prep_and_alias_hardlink_guards() {
        // 1. Missing active WAL MUST fail closed (never resurrect stale manifest).
        let dir = tempfile::tempdir().expect("dir");
        {
            let db = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("open");
            let mut tx = db.begin_write().expect("tx");
            tx.put(MISC_VALUES, b"k", b"v").expect("put");
            tx.commit().expect("commit");
            db.sync_wal().expect("sync");
        }
        let hdir = dir.path().join(CHAIN_HISTORY_SUBDIR);
        let wal0 = wal_path(&hdir, 0);
        let saved_wal0 = fs::read(&wal0).expect("read wal0");
        fs::remove_file(&wal0).expect("rm wal0");
        assert!(
            EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).is_err(),
            "missing active WAL must fail closed"
        );

        // 2. Zeroing bytes inside proven durable WAL prefix MUST fail closed.
        let mut zeroed = saved_wal0.clone();
        let half = zeroed.len() / 2;
        for b in &mut zeroed[half..] {
            *b = 0;
        }
        fs::write(&wal0, &zeroed).expect("write zeroed durable wal");
        assert!(
            EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).is_err(),
            "all-zero suffix inside durable boundary must fail closed"
        );
        fs::write(&wal0, &saved_wal0).expect("restore wal0");

        // 3. Interrupted WAL preparation (`wal-000001.log` empty alongside populated `wal-000000.log`)
        //    must recover `wal-000000.log` AND force compaction on checkpoint!
        let prep_wal = wal_path(&hdir, 1);
        File::create(&prep_wal).expect("create empty prepared wal-1");
        let ckpt = tempfile::tempdir().expect("ckpt");
        let ckpt_path = ckpt.path().join("ckpt_prep");
        {
            let db = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024)
                .expect("recover interrupted prep wal");
            assert!(
                !prep_wal.exists(),
                "uncommitted empty prepared WAL must be removed on recovery"
            );
            assert_eq!(
                db.begin_read()
                    .expect("read")
                    .get(MISC_VALUES, b"k")
                    .expect("get"),
                Some(b"v".to_vec())
            );
            db.create_checkpoint(&ckpt_path).expect("checkpoint");
        }
        let ckpt_db = EthrexDbChainHistory::open(&ckpt_path, 4 * 1024 * 1024).expect("open ckpt");
        assert_eq!(
            ckpt_db
                .begin_read()
                .expect("read")
                .get(MISC_VALUES, b"k")
                .expect("get"),
            Some(b"v".to_vec())
        );

        // 4. Two unsynced frames past durable boundary whose first frame has a truncated segment
        //    tail must recover cleanly to the durable prefix (P1-05).
        let multi_dir = tempfile::tempdir().expect("multi");
        let v_durable = vec![0xAAu8; 256];
        {
            let db = EthrexDbChainHistory::open(multi_dir.path(), 4 * 1024 * 1024).expect("open");
            let mut tx0 = db.begin_write().expect("tx0");
            tx0.put(HEADERS, b"d0", &v_durable).expect("put d0");
            tx0.commit().expect("c0");
            db.sync_wal().expect("sync d0");

            let mut tx1 = db.begin_write().expect("tx1");
            tx1.put(HEADERS, b"u1", &vec![0xBBu8; 256]).expect("put u1");
            tx1.commit().expect("c1");
            let mut tx2 = db.begin_write().expect("tx2");
            tx2.put(HEADERS, b"u2", &vec![0xCCu8; 256]).expect("put u2");
            tx2.commit().expect("c2");
        }
        let m_seg0 = segment_path(&multi_dir.path().join(CHAIN_HISTORY_SUBDIR), 0);
        let d0_end = (SEGMENT_RECORD_HEADER_LEN + v_durable.len()) as u64;
        OpenOptions::new()
            .write(true)
            .open(&m_seg0)
            .expect("open seg0")
            .set_len(d0_end)
            .expect("truncate unsynced u1+u2 segment tail");
        {
            let db = EthrexDbChainHistory::open(multi_dir.path(), 4 * 1024 * 1024)
                .expect("recover multi-frame uncommitted tail");
            let view = db.begin_read().expect("read");
            assert_eq!(view.get(HEADERS, b"d0").expect("d0"), Some(v_durable));
            assert_eq!(view.get(HEADERS, b"u1").expect("u1"), None);
            assert_eq!(view.get(HEADERS, b"u2").expect("u2"), None);
        }

        // 5. Missing/emptied `chain_history/` alongside existing `ethrexdb.dat` MUST fail closed.
        let orphan_dir = tempfile::tempdir().expect("orphan");
        fs::write(orphan_dir.path().join("ethrexdb.dat"), b"existing-state")
            .expect("write ethrexdb.dat");
        assert!(
            EthrexDbChainHistory::open(orphan_dir.path(), 4 * 1024 * 1024).is_err(),
            "missing chain_history/ alongside existing ethrexdb.dat must fail closed"
        );

        // 6. Hard-linked duplicate segment inode MUST fail closed without damaging seg-000000.dat!
        #[cfg(unix)]
        {
            let hl_dir = tempfile::tempdir().expect("hl");
            let payload = vec![0x55u8; 512];
            {
                let db = EthrexDbChainHistory::open(hl_dir.path(), 4 * 1024 * 1024).expect("open");
                let mut tx = db.begin_write().expect("tx");
                tx.put(HEADERS, b"k", &payload).expect("put");
                tx.commit().expect("commit");
                db.flush().expect("flush");
            }
            let hl_hdir = hl_dir.path().join(CHAIN_HISTORY_SUBDIR);
            let s0 = segment_path(&hl_hdir, 0);
            let s1 = segment_path(&hl_hdir, 1);
            let s0_before = fs::read(&s0).expect("read s0");
            fs::hard_link(&s0, &s1).expect("hard_link s0 -> s1");
            assert!(
                EthrexDbChainHistory::open(hl_dir.path(), 4 * 1024 * 1024).is_err(),
                "duplicate hard-linked segment inode must fail closed"
            );
            assert_eq!(
                fs::read(&s0).expect("read s0 after"),
                s0_before,
                "rejected open must not truncate aliased seg-000000.dat"
            );
        }
    }

    #[test]
    fn deferred_dead_segment_reclamation_retries_on_clean_flush_after_snapshot_drop() {
        let dir = tempfile::tempdir().expect("reclaim");
        let db = EthrexDbChainHistory::open_with_small_segments_for_test(
            dir.path(),
            4 * 1024 * 1024,
            2048,
        )
        .expect("open");
        for i in 0u32..6 {
            let mut tx = db.begin_write().expect("tx");
            tx.put(BODIES, &i.to_be_bytes(), &vec![i as u8; 1024])
                .expect("put");
            tx.commit().expect("commit");
        }
        let snap = db.begin_snapshot_read().expect("hold snapshot");
        db.clear_table(BODIES).expect("clear");
        db.flush().expect("flush while snapshot held");
        let hdir = dir.path().join(CHAIN_HISTORY_SUBDIR);
        let segs_while_held = list_segment_files(&hdir).expect("segs").len();
        assert!(segs_while_held >= 3);

        // Snapshot still reads old data; dropping it and calling clean `flush()` must reclaim!
        assert_eq!(
            snap.get(BODIES, &0u32.to_be_bytes()).expect("snap get"),
            Some(vec![0u8; 1024])
        );
        drop(snap);
        db.flush().expect("clean flush retries reclamation");
        let segs_after = list_segment_files(&hdir).expect("segs after").len();
        assert!(
            segs_after < segs_while_held,
            "deferred reclamation should run on clean flush after snapshot drop (before={segs_while_held}, after={segs_after})"
        );
    }

    #[test]
    fn pass4_hardening_zero_len_durable_seq_atomic_init_checkpoint_safety_and_incremental_manifest()
    {
        // 1. P1-01 + P2-02: Zero-length durable.bin boundary with mismatched durable_seq (valid
        //    CRC) MUST fail closed specifically with durable_seq mismatch (NOT LockError!).
        {
            let dir = tempfile::tempdir().expect("zero-len seq");
            let db = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("open");
            {
                let mut tx = db.begin_write().expect("tx");
                tx.put(MISC_VALUES, b"k", b"v").expect("put");
                tx.commit().expect("commit");
            }
            db.flush().expect("flush");
            drop(db);

            let hdir = dir.path().join(CHAIN_HISTORY_SUBDIR);
            let hdir_handle = HistoryDirHandle::open_existing(&hdir).expect("open hdir");
            let (orig, _, _) = read_durable_mark_with_identity(&hdir_handle).expect("read durable");
            assert_eq!(orig.durable_len, 0);
            write_durable_mark_atomic(
                &hdir_handle,
                DurableMark {
                    wal_id: orig.wal_id,
                    durable_len: 0,
                    durable_seq: orig.durable_seq + 77,
                },
                #[cfg(unix)]
                None,
                None,
                #[cfg(unix)]
                None,
            )
            .expect("rewrite bogus durable_seq");
            let err = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024)
                .expect_err("zero-length durable boundary with mismatched durable_seq must fail");
            assert!(
                err.to_string()
                    .contains("disagrees with durable.bin durable_seq"),
                "expected durable_seq corruption error (not LockError), got: {err}"
            );
        }

        // 2. P1-07 + P0-02: Leftover private `0o700` `.chain_history.init.<pid>.<seq>` staging
        //    dir with ONLY expected initializer files is cleanly removed, while non-matching
        //    `.chain_history.init.backup/` is untouched and unexpected content inside a matched
        //    staging dir refuses deletion and fails closed!
        {
            let dir = tempfile::tempdir().expect("interrupted init");
            let stale = dir.path().join(".chain_history.init.99999.0");
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&stale)
                    .expect("create private stale init");
            }
            #[cfg(not(unix))]
            fs::create_dir(&stale).expect("create stale init");
            fs::create_dir(stale.join(CHAIN_HISTORY_SUBDIR)).expect("create inner");
            fs::write(
                stale.join(CHAIN_HISTORY_SUBDIR).join("format.id"),
                b"partial",
            )
            .expect("write partial");

            // Unrelated operator directory starting with `.chain_history.init.` MUST NOT be touched!
            let operator_dir = dir.path().join(".chain_history.init.backup");
            fs::create_dir(&operator_dir).expect("create operator dir");
            fs::write(operator_dir.join("keep.txt"), b"operator-data").expect("write keep");

            let db = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024)
                .expect("open recovers interrupted init");
            assert!(
                !stale.exists(),
                "valid stale init staging dir must be cleaned up"
            );
            assert_eq!(
                fs::read(operator_dir.join("keep.txt")).expect("operator file preserved"),
                b"operator-data"
            );
            {
                let mut tx = db.begin_write().expect("tx");
                tx.put(MISC_VALUES, b"ok", b"yes").expect("put");
                tx.commit().expect("commit");
            }
            drop(db);
            let reopened = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("reopen");
            assert_eq!(
                reopened
                    .begin_read()
                    .unwrap()
                    .get(MISC_VALUES, b"ok")
                    .unwrap(),
                Some(b"yes".to_vec())
            );
            drop(reopened);

            // Matched `.chain_history.init.<pid>.<seq>` containing unexpected operator file MUST
            // refuse deletion and fail closed!
            let bad_stale = dir.path().join(".chain_history.init.12345.7");
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&bad_stale)
                    .expect("create private bad stale");
            }
            #[cfg(not(unix))]
            fs::create_dir(&bad_stale).expect("create bad stale");
            fs::write(bad_stale.join("precious.txt"), b"do-not-delete").expect("write precious");
            assert!(
                EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).is_err(),
                "stale init dir with unexpected contents must fail closed"
            );
            assert_eq!(
                fs::read(bad_stale.join("precious.txt")).expect("precious preserved"),
                b"do-not-delete"
            );
        }

        // 3. P1-03 + P1-04: Rejected checkpoint inside live datadir (`<live>/CURRENT/checkpoint`)
        //    MUST NOT create `<live>/CURRENT`, and standalone checkpoint refuses populated dirs.
        {
            let dir = tempfile::tempdir().expect("ckpt guards");
            let db = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("open");
            let live_current_ckpt = dir.path().join("CURRENT").join("checkpoint");
            assert!(
                db.create_checkpoint(&live_current_ckpt).is_err(),
                "checkpoint inside live datadir must be rejected"
            );
            assert!(
                !dir.path().join("CURRENT").exists(),
                "rejected checkpoint path must NEVER create directories inside live datadir"
            );

            let rocks_like = tempfile::tempdir().expect("rocks-like dir");
            fs::write(rocks_like.path().join("CURRENT"), b"MANIFEST-000001\n")
                .expect("write CURRENT");
            assert!(
                db.create_checkpoint(rocks_like.path()).is_err(),
                "standalone checkpoint must refuse populated RocksDB-like directory"
            );
            assert!(
                !rocks_like.path().join(CHAIN_HISTORY_SUBDIR).exists(),
                "refused checkpoint must not contaminate populated destination"
            );

            // Unix-only: pre-existing EMPTY destination directory is atomically replaced via
            // `renameat` without a remove-then-rename gap.
            #[cfg(unix)]
            {
                let empty_dst = tempfile::tempdir().expect("empty unix dst");
                db.create_checkpoint(empty_dst.path())
                    .expect("unix empty destination atomic replacement");
                assert!(empty_dst.path().join(CHAIN_HISTORY_SUBDIR).is_dir());
            }

            drop(db);
            // Live datadir remains cleanly reopenable!
            EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("reopen clean live");
        }

        // 4. P1-05: Missing OR same-length corrupt/substituted required sealed segment causes
        //    checkpoint to fail closed BEFORE publishing!
        {
            let dir = tempfile::tempdir().expect("missing seg ckpt");
            let db = EthrexDbChainHistory::open_with_small_segments_for_test(
                dir.path(),
                4 * 1024 * 1024,
                2048,
            )
            .expect("open");
            for i in 0u32..4 {
                let mut tx = db.begin_write().expect("tx");
                tx.put(BODIES, &i.to_be_bytes(), &vec![i as u8; 1024])
                    .expect("put");
                tx.commit().expect("commit");
            }
            db.flush().expect("flush");
            let hdir = dir.path().join(CHAIN_HISTORY_SUBDIR);
            let seg0_path = segment_path(&hdir, 0);
            let seg0_orig = fs::read(&seg0_path).expect("read seg0");
            // 4a. Same-length substituted/corrupted sealed segment MUST fail checkpoint!
            let mut seg0_corrupt = seg0_orig;
            let last = seg0_corrupt.len() - 1;
            seg0_corrupt[last] ^= 0xFF;
            fs::write(&seg0_path, &seg0_corrupt).expect("corrupt seg0 in place");
            let ckpt_dst = tempfile::tempdir().expect("ckpt dst");
            assert!(
                db.create_checkpoint(&ckpt_dst.path().join("corrupt_out"))
                    .is_err(),
                "checkpoint with same-length corrupted sealed segment must fail closed"
            );
            assert!(
                !ckpt_dst.path().join("corrupt_out").exists(),
                "corrupt checkpoint must never publish destination"
            );

            // 4b. Deleted sealed segment MUST also fail checkpoint!
            fs::remove_file(&seg0_path).expect("delete sealed seg 0");
            assert!(
                db.create_checkpoint(&ckpt_dst.path().join("out")).is_err(),
                "checkpoint with missing required sealed segment must fail closed"
            );
            assert!(
                !ckpt_dst.path().join("out").exists(),
                "failed checkpoint must not publish destination"
            );
        }

        // 5. P2-01 & P2-02: Direct `preflight_batch_limits` projection AND incremental
        //    `table_manifest_bytes` both match exact serialized `manifest.bin` size across puts,
        //    overwrites, deletes, overlapping delete_range, tx-location merges, and clear_table.
        {
            let dir = tempfile::tempdir().expect("manifest accounting");
            let db = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("open");
            let hdir = dir.path().join(CHAIN_HISTORY_SUBDIR);
            let tid_of = |table: &'static str| -> usize {
                match route_table(table).expect("route") {
                    TableRoute::Stored(tid) => tid,
                    TableRoute::EmptyNoOp => panic!("unexpected empty route"),
                }
            };
            let assert_preflight_and_manifest_match =
                |db: &EthrexDbChainHistory, ops: Vec<PendingOp>| {
                    let projected = {
                        let idx = db.inner.index.read().expect("read idx");
                        let resolved = resolve_tx_location_merges(
                            &idx,
                            &db.inner.segments,
                            &db.inner.ssts,
                            &ops,
                        )
                        .expect("resolve merges");
                        let (_frame_len, projected_total) =
                            preflight_batch_limits(&idx, &ops, &resolved).expect("preflight");
                        projected_total
                    };
                    db.inner.commit_ops(ops).expect("commit ops");
                    db.flush().expect("flush");
                    let actual_len = fs::metadata(hdir.join("manifest.bin"))
                        .expect("stat manifest")
                        .len();
                    let tracked_len = {
                        let idx = db.inner.index.read().expect("read idx");
                        MANIFEST_BASE_BYTES + idx.table_manifest_bytes.iter().sum::<u64>()
                    };
                    assert_eq!(
                        projected, actual_len,
                        "preflight_batch_limits projection must equal exact flushed manifest.bin length"
                    );
                    assert_eq!(
                        tracked_len, actual_len,
                        "incremental manifest byte tracking must match exact manifest.bin length"
                    );
                };

            let misc_tid = tid_of(MISC_VALUES);
            let body_tid = tid_of(BODIES);
            let hdr_tid = tid_of(HEADERS);
            let tx_tid = tid_of(TRANSACTION_LOCATIONS);
            let loc_a = {
                use ethrex_common::H256;
                use ethrex_rlp::encode::RLPEncode;
                vec![(1u64, H256::from([0x11u8; 32]), 0u64)].encode_to_vec()
            };
            let loc_b = {
                use ethrex_common::H256;
                use ethrex_rlp::encode::RLPEncode;
                vec![(2u64, H256::from([0x22u8; 32]), 1u64)].encode_to_vec()
            };

            assert_preflight_and_manifest_match(
                &db,
                vec![
                    PendingOp::PutBatch(misc_tid, vec![(b"k1".to_vec(), b"inline-val".to_vec())]),
                    PendingOp::PutBatch(body_tid, vec![(b"b1".to_vec(), vec![0xAB; 512])]),
                    PendingOp::PutBatch(
                        hdr_tid,
                        vec![
                            (b"h1".to_vec(), b"small".to_vec()),
                            (b"h2".to_vec(), vec![0xCD; 256]),
                        ],
                    ),
                    PendingOp::Merge(tx_tid, b"tx1".to_vec(), loc_a),
                ],
            );

            // Complex mixed batch: inline->cold, cold->inline, put + overlapping delete_range +
            // re-insert + second overlapping delete_range + merge after delete_range!
            assert_preflight_and_manifest_match(
                &db,
                vec![
                    PendingOp::PutBatch(misc_tid, vec![(b"k1".to_vec(), vec![0xEF; 200])]),
                    PendingOp::PutBatch(body_tid, vec![(b"b1".to_vec(), b"tiny".to_vec())]),
                    PendingOp::PutBatch(
                        hdr_tid,
                        vec![(b"h1".to_vec(), b"updated-before-delrange".to_vec())],
                    ),
                    PendingOp::DeleteRange(hdr_tid, b"h0".to_vec(), b"h2".to_vec()),
                    PendingOp::PutBatch(hdr_tid, vec![(b"h1".to_vec(), b"re-inserted".to_vec())]),
                    PendingOp::DeleteRange(hdr_tid, b"h1".to_vec(), b"h3".to_vec()),
                    PendingOp::DeleteRange(tx_tid, b"tx0".to_vec(), b"tx9".to_vec()),
                    PendingOp::Merge(tx_tid, b"tx1".to_vec(), loc_b),
                ],
            );

            assert_preflight_and_manifest_match(&db, vec![PendingOp::ClearTable(hdr_tid)]);
        }

        // 6. P0-02: Canonical decimal grammar rejects leading-zero `.chain_history.init.0001.0002`
        //    (preserved untouched), AND non-`0o700` mode (e.g. `0o500`) fails closed on Unix.
        {
            assert!(!is_init_staging_dirname(".chain_history.init.0001.0002"));
            assert!(!is_init_staging_dirname(".chain_history.init.12.03"));
            assert!(is_init_staging_dirname(".chain_history.init.0.0"));
            assert!(is_init_staging_dirname(".chain_history.init.12345.67"));

            let dir = tempfile::tempdir().expect("canonical init grammar");
            let leading_zero = dir.path().join(".chain_history.init.0001.0002");
            fs::create_dir(&leading_zero).expect("mkdir leading zero");
            fs::write(leading_zero.join("operator.txt"), b"keep").expect("write marker");
            let db = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024)
                .expect("leading-zero sibling must not be matched or deleted");
            drop(db);
            assert!(
                leading_zero.join("operator.txt").exists(),
                "non-canonical leading-zero init-like dir must remain untouched"
            );

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let dir2 = tempfile::tempdir().expect("mode 0500 reject");
                let bad_mode = dir2.path().join(".chain_history.init.9999.1");
                fs::create_dir(&bad_mode).expect("mkdir bad mode");
                fs::set_permissions(&bad_mode, fs::Permissions::from_mode(0o500))
                    .expect("chmod 0500");
                let res = EthrexDbChainHistory::open(dir2.path(), 4 * 1024 * 1024);
                let _ = fs::set_permissions(&bad_mode, fs::Permissions::from_mode(0o700));
                assert!(
                    res.is_err(),
                    "non-0700 stale init staging dir (0500) must fail closed"
                );
                assert!(
                    bad_mode.exists(),
                    "refused non-0700 stale init staging dir must not be deleted"
                );
            }
        }

        // 7. P1-2: Unlinking or replacing the active WAL or active segment while open MUST fail
        //    closed and poison the writer on `sync_wal()` / `flush()` instead of advancing
        //    `durable.bin` or `manifest.bin` against a detached file descriptor!
        #[cfg(unix)]
        {
            // 7a. Active WAL replaced while open -> `sync_wal()` fails closed & poisons writer.
            let dir = tempfile::tempdir().expect("detached wal");
            let db = EthrexDbChainHistory::open(dir.path(), 4 * 1024 * 1024).expect("open");
            let hdir = dir.path().join(CHAIN_HISTORY_SUBDIR);
            let orig_durable = fs::read(hdir.join(DURABLE_MARK_FILENAME)).expect("orig durable");
            {
                let mut tx = db.begin_write().expect("tx");
                tx.put(MISC_VALUES, b"k", b"v").expect("put");
                tx.commit().expect("commit");
            }
            let wal0 = wal_path(&hdir, 0);
            fs::remove_file(&wal0).expect("unlink active wal0");
            fs::write(&wal0, b"").expect("replace wal0 with new inode");
            assert!(
                db.sync_wal().is_err(),
                "sync_wal must fail closed when active WAL inode was replaced"
            );
            assert_eq!(
                fs::read(hdir.join(DURABLE_MARK_FILENAME)).expect("durable after"),
                orig_durable,
                "failed sync_wal must not advance durable.bin"
            );
            assert!(
                db.flush().is_err(),
                "poisoned writer must refuse subsequent flush"
            );

            // 7b. Active segment unlinked while open -> `flush()` fails closed & poisons writer.
            let dir2 = tempfile::tempdir().expect("detached seg");
            let db2 = EthrexDbChainHistory::open(dir2.path(), 4 * 1024 * 1024).expect("open");
            let hdir2 = dir2.path().join(CHAIN_HISTORY_SUBDIR);
            {
                let mut tx = db2.begin_write().expect("tx");
                tx.put(BODIES, b"b", &[0x55; 256]).expect("put cold");
                tx.commit().expect("commit");
            }
            fs::remove_file(segment_path(&hdir2, 0)).expect("unlink active seg0");
            assert!(
                db2.flush().is_err(),
                "flush must fail closed when active segment was detached"
            );
            assert!(
                db2.sync_wal().is_err(),
                "poisoned writer must refuse subsequent sync_wal"
            );

            // 7c. P1-1: Unlinking a dirty active segment and committing a second large value that
            //     forces segment rotation MUST fail closed & poison instead of rotating past the
            //     missing segment and letting `sync_wal()` acknowledge references to it!
            let dir3 = tempfile::tempdir().expect("detached seg rotate");
            let db3 = EthrexDbChainHistory::open_with_small_segments_for_test(
                dir3.path(),
                4 * 1024 * 1024,
                1024,
            )
            .expect("open small segs");
            let hdir3 = dir3.path().join(CHAIN_HISTORY_SUBDIR);
            {
                let mut tx = db3.begin_write().expect("tx1");
                tx.put(BODIES, b"b1", &[0x11; 700]).expect("put b1");
                tx.commit().expect("commit b1");
            }
            fs::remove_file(segment_path(&hdir3, 0)).expect("unlink dirty seg0 before rotation");
            {
                let mut tx = db3.begin_write().expect("tx2 rotate");
                tx.put(BODIES, b"b2", &[0x22; 700]).expect("put b2");
                assert!(
                    tx.commit().is_err(),
                    "rotating away from an unlinked dirty segment must fail closed"
                );
            }
            assert!(
                db3.sync_wal().is_err(),
                "poisoned writer after detached rotation must refuse sync_wal"
            );

            // 7d. P1-2: Renaming the entire `chain_history/` directory away while open MUST fail
            //     closed & poison on `sync_wal()` / `flush()` instead of advancing durability
            //     markers inside the detached directory!
            let dir4 = tempfile::tempdir().expect("detached history dir");
            let db4 = EthrexDbChainHistory::open(dir4.path(), 4 * 1024 * 1024).expect("open");
            let hdir4 = dir4.path().join(CHAIN_HISTORY_SUBDIR);
            let moved_hdir4 = dir4.path().join("chain_history_moved");
            let orig_durable4 =
                fs::read(hdir4.join(DURABLE_MARK_FILENAME)).expect("orig durable 4");
            {
                let mut tx = db4.begin_write().expect("tx");
                tx.put(MISC_VALUES, b"k", b"v").expect("put");
                tx.commit().expect("commit");
            }
            fs::rename(&hdir4, &moved_hdir4).expect("rename chain_history away");
            assert!(
                db4.sync_wal().is_err(),
                "sync_wal must fail closed when chain_history/ was renamed away"
            );
            assert_eq!(
                fs::read(moved_hdir4.join(DURABLE_MARK_FILENAME)).expect("moved durable"),
                orig_durable4,
                "failed sync_wal must not advance durable.bin inside detached history dir"
            );
            assert!(
                db4.flush().is_err(),
                "poisoned writer after detached history dir must refuse flush"
            );

            // 7e. P1-1: In-place truncation (same inode, same nlink==1, length < active_*_len) of
            //     a dirty active segment OR active WAL MUST fail closed & poison on rotation /
            //     `sync_wal()` instead of advancing `durable.bin` over missing records!
            let dir5 = tempfile::tempdir().expect("inplace truncate seg");
            let db5 = EthrexDbChainHistory::open_with_small_segments_for_test(
                dir5.path(),
                4 * 1024 * 1024,
                1024,
            )
            .expect("open small segs");
            let hdir5 = dir5.path().join(CHAIN_HISTORY_SUBDIR);
            {
                let mut tx = db5.begin_write().expect("tx1");
                tx.put(BODIES, b"b1", &[0x33; 700]).expect("put b1");
                tx.commit().expect("commit b1");
            }
            // Truncate dirty active segment IN PLACE (preserving inode & nlink == 1).
            OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(segment_path(&hdir5, 0))
                .expect("truncate seg0 in place");
            {
                let mut tx = db5.begin_write().expect("tx2 rotate");
                tx.put(BODIES, b"b2", &[0x44; 700]).expect("put b2");
                assert!(
                    tx.commit().is_err(),
                    "rotating away from an in-place-truncated dirty segment must fail closed"
                );
            }
            assert!(
                db5.sync_wal().is_err(),
                "poisoned writer after in-place segment truncation must refuse sync_wal"
            );

            // Also test in-place truncation of the active WAL itself.
            let dir6 = tempfile::tempdir().expect("inplace truncate wal");
            let db6 = EthrexDbChainHistory::open(dir6.path(), 4 * 1024 * 1024).expect("open");
            let hdir6 = dir6.path().join(CHAIN_HISTORY_SUBDIR);
            {
                let mut tx = db6.begin_write().expect("tx1");
                tx.put(MISC_VALUES, b"k", b"v").expect("put");
                tx.commit().expect("commit");
            }
            OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(wal_path(&hdir6, 0))
                .expect("truncate wal0 in place");
            assert!(
                db6.sync_wal().is_err(),
                "sync_wal must fail closed when active WAL was truncated in place"
            );
            assert!(
                db6.flush().is_err(),
                "poisoned writer after in-place WAL truncation must refuse flush"
            );

            // 7f. Pass 10 P1-1: Subsequent append WITHOUT rotation after in-place truncation of
            //     active segment OR active WAL MUST fail closed & poison instead of seeking past
            //     EOF and zero-filling a hole!
            let dir7 = tempfile::tempdir().expect("append after seg truncate");
            let db7 = EthrexDbChainHistory::open(dir7.path(), 4 * 1024 * 1024).expect("open");
            let hdir7 = dir7.path().join(CHAIN_HISTORY_SUBDIR);
            {
                let mut tx = db7.begin_write().expect("txA");
                tx.put(BODIES, b"a", &[0x55; 700]).expect("put a");
                tx.commit().expect("commit a");
            }
            OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(segment_path(&hdir7, 0))
                .expect("truncate seg0 in place");
            {
                let mut tx = db7.begin_write().expect("txB no rotate");
                tx.put(BODIES, b"b", &[0x66; 700]).expect("put b");
                assert!(
                    tx.commit().is_err(),
                    "appending to an in-place-truncated active segment without rotation must fail closed"
                );
            }
            assert_eq!(
                fs::metadata(segment_path(&hdir7, 0))
                    .expect("stat seg0")
                    .len(),
                0,
                "failed append after truncation must not re-extend or zero-fill truncated segment"
            );
            assert!(
                db7.sync_wal().is_err(),
                "poisoned writer after truncated segment append must refuse sync_wal"
            );

            let dir8 = tempfile::tempdir().expect("append after wal truncate");
            let db8 = EthrexDbChainHistory::open(dir8.path(), 4 * 1024 * 1024).expect("open");
            let hdir8 = dir8.path().join(CHAIN_HISTORY_SUBDIR);
            {
                let mut tx = db8.begin_write().expect("txA");
                tx.put(MISC_VALUES, b"k1", b"v1").expect("put k1");
                tx.commit().expect("commit k1");
            }
            OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(wal_path(&hdir8, 0))
                .expect("truncate wal0 in place");
            {
                let mut tx = db8.begin_write().expect("txB");
                tx.put(MISC_VALUES, b"k2", b"v2").expect("put k2");
                assert!(
                    tx.commit().is_err(),
                    "appending to an in-place-truncated active WAL must fail closed"
                );
            }
            assert_eq!(
                fs::metadata(wal_path(&hdir8, 0)).expect("stat wal0").len(),
                0,
                "failed WAL append after truncation must not re-extend or zero-fill truncated WAL"
            );

            // 7g. Pass 10/11 P1-2 & P1-3: Removing a still-referenced sealed segment AFTER
            //     `sync_wal()` MUST cause BOTH direct `sync_wal()` (after a new inline commit) AND
            //     `flush()` to fail closed & poison instead of advancing `durable.bin` or
            //     publishing a broken manifest!
            let dir9 = tempfile::tempdir().expect("missing sealed seg on sync_wal");
            let db9 = EthrexDbChainHistory::open_with_small_segments_for_test(
                dir9.path(),
                4 * 1024 * 1024,
                1024,
            )
            .expect("open small segs");
            let hdir9 = dir9.path().join(CHAIN_HISTORY_SUBDIR);
            {
                let mut tx = db9.begin_write().expect("tx1");
                tx.put(BODIES, b"s0", &[0x77; 700]).expect("put s0");
                tx.commit().expect("commit s0");
            }
            {
                let mut tx = db9.begin_write().expect("tx2 rotate");
                tx.put(BODIES, b"s1", &[0x88; 700]).expect("put s1");
                tx.commit().expect("commit s1");
            }
            db9.sync_wal().expect("sync_wal succeeds while seg0 intact");
            let durable_before = fs::read(hdir9.join(DURABLE_MARK_FILENAME)).expect("durable");
            fs::remove_file(segment_path(&hdir9, 0)).expect("remove referenced sealed seg0");
            {
                let mut tx = db9.begin_write().expect("tx3 inline");
                tx.put(MISC_VALUES, b"inline_after_drop", b"v")
                    .expect("put");
                tx.commit().expect("commit inline");
            }
            assert!(
                db9.sync_wal().is_err(),
                "direct sync_wal must fail closed when a previously synced referenced sealed segment was removed"
            );
            assert_eq!(
                fs::read(hdir9.join(DURABLE_MARK_FILENAME)).expect("durable after"),
                durable_before,
                "failed sync_wal must not advance durable.bin over a missing sealed segment"
            );
            assert!(
                db9.flush().is_err(),
                "poisoned writer after missing sealed segment must refuse subsequent flush"
            );

            // Also verify direct `flush()` (without prior `sync_wal` failure) fails closed on
            // missing sealed segment AND `format.id` removal fails `sync_wal()`!
            let dir10 = tempfile::tempdir().expect("missing sealed seg on flush");
            let db10 = EthrexDbChainHistory::open_with_small_segments_for_test(
                dir10.path(),
                4 * 1024 * 1024,
                1024,
            )
            .expect("open small segs");
            let hdir10 = dir10.path().join(CHAIN_HISTORY_SUBDIR);
            {
                let mut tx = db10.begin_write().expect("tx1");
                tx.put(BODIES, b"s0", &[0x77; 700]).expect("put s0");
                tx.commit().expect("commit s0");
            }
            {
                let mut tx = db10.begin_write().expect("tx2 rotate");
                tx.put(BODIES, b"s1", &[0x88; 700]).expect("put s1");
                tx.commit().expect("commit s1");
            }
            db10.sync_wal().expect("sync_wal");
            fs::remove_file(segment_path(&hdir10, 0)).expect("remove seg0");
            assert!(
                db10.flush().is_err(),
                "flush must fail closed when a still-referenced sealed segment was removed"
            );

            let dir11 = tempfile::tempdir().expect("missing format.id on sync_wal");
            let db11 = EthrexDbChainHistory::open(dir11.path(), 4 * 1024 * 1024).expect("open");
            let hdir11 = dir11.path().join(CHAIN_HISTORY_SUBDIR);
            fs::remove_file(hdir11.join(FORMAT_ID_FILENAME)).expect("remove format.id");
            assert!(
                db11.sync_wal().is_err(),
                "sync_wal must fail closed when format.id was removed"
            );

            // 7h. Pass 12 P1-1: Deleting or overwriting a cold key stored in rotated seg-000000
            //     WITHOUT manifest compaction still leaves an uncompacted WAL frame referencing
            //     seg-000000. Removing seg-000000 MUST cause `sync_wal()` to fail closed!
            for overwrite in [false, true] {
                let dir12 = tempfile::tempdir().expect("uncompacted wal seg ref");
                let db12 = EthrexDbChainHistory::open_with_small_segments_for_test(
                    dir12.path(),
                    4 * 1024 * 1024,
                    1024,
                )
                .expect("open small segs");
                let hdir12 = dir12.path().join(CHAIN_HISTORY_SUBDIR);
                {
                    let mut tx = db12.begin_write().expect("tx1");
                    tx.put(BODIES, b"k_seg0", &[0x55; 700]).expect("put seg0");
                    tx.commit().expect("commit seg0");
                }
                {
                    let mut tx = db12.begin_write().expect("tx2 rotate");
                    tx.put(BODIES, b"k_seg1", &[0x66; 700]).expect("put seg1");
                    tx.commit().expect("commit seg1");
                }
                db12.sync_wal().expect("sync_wal before delete/overwrite");
                {
                    let mut tx = db12.begin_write().expect("tx3 mutate k_seg0");
                    if overwrite {
                        tx.put(BODIES, b"k_seg0", b"small_inline")
                            .expect("overwrite");
                    } else {
                        tx.delete(BODIES, b"k_seg0").expect("delete");
                    }
                    tx.commit().expect("commit mutate");
                }
                fs::remove_file(segment_path(&hdir12, 0)).expect("remove uncompacted seg0");
                assert!(
                    db12.sync_wal().is_err(),
                    "sync_wal must fail closed when a segment referenced by uncompacted WAL was removed (overwrite={overwrite})"
                );
            }

            // 7i. Checkpoint compatibility: hard-linked sealed segments (`nlink > 1` with
            //     `SEGMENT_MAGIC`) MUST pass BOTH preflight validation AND full safe removal
            //     while leaving the checkpoint intact and reopenable!
            {
                let src_dir = tempfile::tempdir().expect("src dir for checkpoint wipe");
                let ckpt_dir = tempfile::tempdir().expect("ckpt dir for checkpoint wipe");
                let db = EthrexDbChainHistory::open_with_small_segments_for_test(
                    src_dir.path(),
                    4 * 1024 * 1024,
                    1024,
                )
                .expect("open small segs for checkpoint");
                let payload0 = vec![0xA5; 700];
                let payload1 = vec![0x5A; 700];
                {
                    let mut tx = db.begin_write().expect("tx1");
                    tx.put(BODIES, b"k0", &payload0).expect("put k0");
                    tx.commit().expect("commit k0");
                }
                {
                    let mut tx = db.begin_write().expect("tx2 rotate seg0");
                    tx.put(BODIES, b"k1", &payload1).expect("put k1");
                    tx.commit().expect("commit k1");
                }
                db.sync_wal().expect("sync_wal before checkpoint");
                db.create_checkpoint(ckpt_dir.path())
                    .expect("create_checkpoint hard-linking sealed seg-000000.dat");
                drop(db);

                // Verify `seg-000000.dat` really is hard-linked (nlink >= 2) before removal.
                use std::os::unix::fs::MetadataExt as _;
                let src_seg0 = segment_path(&src_dir.path().join(CHAIN_HISTORY_SUBDIR), 0);
                let meta = fs::symlink_metadata(&src_seg0).expect("stat src seg0");
                assert!(
                    meta.nlink() >= 2,
                    "expected hard-linked sealed segment (nlink={})",
                    meta.nlink()
                );

                // Remove the source `chain_history/` using the exact production safe-wipe path.
                let lock = crate::store::acquire_history_lock_guard(src_dir.path())
                    .expect("acquire native lock for safe wipe");
                lock.remove_pure_rust_history_dir_safe(src_dir.path(), CHAIN_HISTORY_SUBDIR)
                    .expect("safe removal must succeed with hard-linked checkpointed segment");
                drop(lock);
                assert!(
                    !src_dir.path().join(CHAIN_HISTORY_SUBDIR).exists(),
                    "source chain_history/ must be fully removed"
                );
                assert!(
                    !src_dir
                        .path()
                        .join(TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR)
                        .exists(),
                    "transition trash must be fully cleaned up"
                );

                // Reopen the checkpoint and verify all historical records survived intact.
                let reopened = EthrexDbChainHistory::open(ckpt_dir.path(), 4 * 1024 * 1024)
                    .expect("reopen surviving checkpoint after source wipe");
                let snap = reopened.begin_snapshot_read().expect("snapshot");
                assert_eq!(
                    snap.get(BODIES, b"k0").expect("get k0").as_deref(),
                    Some(payload0.as_slice())
                );
                assert_eq!(
                    snap.get(BODIES, b"k1").expect("get k1").as_deref(),
                    Some(payload1.as_slice())
                );
            }

            // 7j. Export guard fail-closed when BOTH `chain_history/` AND detached
            //     `.ethrex_transition_trash_chain_history/` coexist with distinct persisted
            //     external CodeSlab bindings.
            {
                let dual_dir = tempfile::tempdir().expect("dual dir for export guard trash check");
                let staging_trash =
                    tempfile::tempdir().expect("staging dir for detached transition trash");
                let db_a = EthrexDbChainHistory::open(staging_trash.path(), 4 * 1024 * 1024)
                    .expect("open db_a");
                {
                    let mut tx = db_a.begin_write().expect("tx_a");
                    tx.put(
                        MISC_VALUES,
                        b"ethrexdb_code_slab_path_v1",
                        b"/var/lib/ethrex/slab_a.code",
                    )
                    .expect("put slab_a");
                    tx.commit().expect("commit slab_a");
                }
                db_a.sync_wal().expect("sync slab_a");
                drop(db_a);

                let db_b = EthrexDbChainHistory::open(dual_dir.path(), 4 * 1024 * 1024)
                    .expect("open db_b");
                {
                    let mut tx = db_b.begin_write().expect("tx_b");
                    tx.put(
                        MISC_VALUES,
                        b"ethrexdb_code_slab_path_v1",
                        b"/var/lib/ethrex/slab_b.code",
                    )
                    .expect("put slab_b");
                    tx.commit().expect("commit slab_b");
                }
                db_b.sync_wal().expect("sync slab_b");
                drop(db_b);
                fs::rename(
                    staging_trash.path().join(CHAIN_HISTORY_SUBDIR),
                    dual_dir.path().join(TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR),
                )
                .expect("place detached transition trash alongside committed chain_history");

                let err = crate::external_code_slab_paths_for_export_guard(
                    dual_dir.path(),
                    &crate::EthrexDbConfig::default(),
                )
                .expect_err(
                    "export guard MUST refuse when both chain_history and transition trash coexist",
                );
                assert!(
                    err.to_string().contains("transition trash"),
                    "unexpected error: {err}"
                );
            }
        }
    }

    #[test]
    fn stage3a_sst_flush_l0_to_base_compaction_tombstones_range_deletes_and_reopen() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hdir = dir.path().join(CHAIN_HISTORY_SUBDIR);
        // Low SST flush threshold (16 entries) and small chunk target (8 KiB) to aggressively
        // exercise L0 flushing, multi-chunk streaming k-way compaction, tombstones, and range
        // deletes in milliseconds.
        let db = EthrexDbChainHistory::open_with_sst_tuning_for_test(
            dir.path(),
            2 * 1024 * 1024,
            64 * 1024,
            16,
            8 * 1024,
        )
        .expect("open with small SST tuning");

        let mut expected_headers: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        let mut expected_bodies: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        let mut expected_receipts: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();

        // 1. Write 6 waves of 32 keys each (enough runs for merges to start and span steps)
        for wave in 0u32..6 {
            let mut tx = db.begin_write().expect("begin_write");
            for i in 0u32..32 {
                let idx = wave * 32 + i;
                let hk = format!("hdr-{idx:05}").into_bytes();
                let hv = format!("inline-header-{idx:05}").into_bytes();
                tx.put(HEADERS, &hk, &hv).expect("put header");
                expected_headers.insert(hk, hv);

                let bk = format!("body-{idx:05}").into_bytes();
                let bv = vec![(idx % 251) as u8; 256]; // cold segment value (> 64 B)
                tx.put(BODIES, &bk, &bv).expect("put body");
                expected_bodies.insert(bk, bv);

                let mut rk = vec![0u8; 40];
                rk[0..4].copy_from_slice(&wave.to_be_bytes());
                rk[32..40].copy_from_slice(&(i as u64).to_be_bytes());
                let rv = format!("rcpt-{wave}-{i}").into_bytes();
                tx.put(RECEIPTS_V2, &rk, &rv).expect("put receipt");
                expected_receipts.insert(rk, rv);
            }
            tx.commit().expect("commit wave");
            db.flush().expect("flush wave");
        }

        // Verify immutable SST files exist, manifest.bin is tiny, and byte accounting is exact!
        let sst_files: Vec<String> = fs::read_dir(&hdir)
            .expect("readdir")
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("idx-") && n.ends_with(".sst"))
            .collect();
        assert!(!sst_files.is_empty(), "expected idx-*.sst files on disk");
        let manifest_len = fs::metadata(hdir.join("manifest.bin"))
            .expect("stat manifest")
            .len();
        let tracked_len = {
            let idx = db.inner.index.read().expect("read idx");
            MANIFEST_BASE_BYTES + idx.table_manifest_bytes.iter().sum::<u64>()
        };
        assert_eq!(
            tracked_len, manifest_len,
            "manifest v3 byte counter must match disk length exactly with SSTs"
        );
        assert!(
            manifest_len < 16 * 1024,
            "manifest.bin with SST descriptors must stay tiny (got {manifest_len} B)"
        );

        // 2. Overwrite inline->cold & cold->inline, point-delete SST keys, delete_range SST keys,
        //    AND re-insert a key strictly INSIDE the deleted range (proving mem rank=0 overrides
        //    range_deletes!).
        {
            let mut tx = db.begin_write().expect("begin_write mutations");
            // Overwrite inline header with cold payload (> 64 B)
            let cold_hdr = vec![0xEE; 200];
            tx.put(HEADERS, b"hdr-00010", &cold_hdr)
                .expect("put cold hdr");
            expected_headers.insert(b"hdr-00010".to_vec(), cold_hdr);

            // Overwrite cold body with inline payload (<= 64 B)
            let small_body = b"tiny-body-override".to_vec();
            tx.put(BODIES, b"body-00015", &small_body)
                .expect("put small body");
            expected_bodies.insert(b"body-00015".to_vec(), small_body);

            // Point-delete SST keys (including first & last keys to test tombstone-aware first/last!)
            for k in [b"hdr-00000".as_slice(), b"hdr-00020", b"hdr-00191"] {
                tx.delete(HEADERS, k).expect("delete hdr");
                expected_headers.remove(k);
            }

            // Delete range [hdr-00050, hdr-00090) across SSTs
            tx.delete_range(HEADERS, b"hdr-00050", b"hdr-00090")
                .expect("delete_range");
            expected_headers.retain(|k, _| {
                k.as_slice() < b"hdr-00050".as_slice() || k.as_slice() >= b"hdr-00090".as_slice()
            });

            // Re-insert hdr-00070 INSIDE [hdr-00050, hdr-00090)!
            let revived = b"revived-inside-deleted-range".to_vec();
            tx.put(HEADERS, b"hdr-00070", &revived).expect("re-insert");
            expected_headers.insert(b"hdr-00070".to_vec(), revived);

            // TRANSACTION_LOCATIONS merge on an SST-backed key!
            use ethrex_common::H256;
            use ethrex_rlp::encode::RLPEncode;
            let loc1 = vec![(10u64, H256::from([0x11u8; 32]), 0u64)].encode_to_vec();
            let loc2 = vec![(11u64, H256::from([0x22u8; 32]), 2u64)].encode_to_vec();
            for i in 0u32..24 {
                let tk = format!("tx-{i:04}").into_bytes();
                tx.merge(TRANSACTION_LOCATIONS, &tk, &loc1)
                    .expect("merge loc1");
            }
            tx.commit().expect("commit mutations");
            db.flush().expect("flush mutations (into SSTs)");

            // Merge loc2 onto SST-backed tx-0005
            let mut tx2 = db.begin_write().expect("begin_write merge2");
            tx2.merge(TRANSACTION_LOCATIONS, b"tx-0005", &loc2)
                .expect("merge loc2");
            tx2.commit().expect("commit merge2");
        }

        // Verify live reads BEFORE compaction of range_deletes/tombstones, AFTER compaction, AND AFTER reopen!
        for phase in 0..3 {
            if phase == 1 {
                db.flush()
                    .expect("compact range_deletes & tombstones into base SST");
            }
            let view: Arc<dyn StorageReadView> = if phase < 2 {
                db.begin_read().expect("begin_read")
            } else {
                drop(db);
                let reopened = EthrexDbChainHistory::open_with_sst_tuning_for_test(
                    dir.path(),
                    2 * 1024 * 1024,
                    64 * 1024,
                    16,
                    8 * 1024,
                )
                .expect("reopen after SST compaction");
                let r = reopened.begin_read().expect("begin_read reopened");
                // Verify all expected headers, bodies, receipts, first_key, last_key, prefix_iterator
                for (k, v) in &expected_headers {
                    assert_eq!(
                        r.get(HEADERS, k).expect("get hdr").as_deref(),
                        Some(v.as_slice()),
                        "header mismatch at phase {phase}"
                    );
                }
                assert_eq!(r.get(HEADERS, b"hdr-00000").expect("get del"), None);
                assert_eq!(r.get(HEADERS, b"hdr-00060").expect("get rangedel"), None);
                assert_eq!(r.get(HEADERS, b"hdr-00191").expect("get del last"), None);
                assert_eq!(
                    r.first_key(HEADERS).expect("first_key"),
                    expected_headers.keys().next().cloned()
                );
                assert_eq!(
                    r.last_key(HEADERS).expect("last_key"),
                    expected_headers.keys().next_back().cloned()
                );
                // Full prefix_iterator check over HEADERS
                let scanned: Vec<(Vec<u8>, Vec<u8>)> = r
                    .prefix_iterator(HEADERS, b"hdr-")
                    .expect("prefix_iter")
                    .map(|res| {
                        let (k, v) = res.expect("iter item");
                        (k.to_vec(), v.to_vec())
                    })
                    .collect();
                let exp_vec: Vec<(Vec<u8>, Vec<u8>)> = expected_headers
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                assert_eq!(
                    scanned, exp_vec,
                    "prefix_iterator mismatch at phase {phase}"
                );

                for (k, v) in &expected_bodies {
                    assert_eq!(
                        r.get(BODIES, k).expect("get body").as_deref(),
                        Some(v.as_slice())
                    );
                }
                // Check merged TRANSACTION_LOCATIONS across SST
                let merged_raw = r
                    .get(TRANSACTION_LOCATIONS, b"tx-0005")
                    .expect("get merged tx")
                    .expect("merged tx present");
                use ethrex_rlp::decode::RLPDecode;
                let locs = Vec::<(u64, ethrex_common::H256, u64)>::decode(&merged_raw)
                    .expect("decode merged locs");
                assert_eq!(locs.len(), 2, "expected both merged locations across SST");

                // Test clear_table drops SSTs cleanly
                drop(r);
                reopened.clear_table(HEADERS).expect("clear_table HEADERS");
                reopened.flush().expect("flush after clear_table");
                let r2 = reopened.begin_read().expect("read after clear");
                assert_eq!(r2.first_key(HEADERS).expect("first after clear"), None);
                assert_eq!(r2.last_key(HEADERS).expect("last after clear"), None);
                assert_eq!(
                    r2.get(HEADERS, b"hdr-00070").expect("get after clear"),
                    None
                );
                return;
            };

            assert_eq!(
                view.first_key(HEADERS).expect("first_key"),
                expected_headers.keys().next().cloned(),
                "first_key mismatch at phase {phase}"
            );
            assert_eq!(
                view.last_key(HEADERS).expect("last_key"),
                expected_headers.keys().next_back().cloned(),
                "last_key mismatch at phase {phase}"
            );
            assert_eq!(view.get(HEADERS, b"hdr-00000").expect("get"), None);
            assert_eq!(view.get(HEADERS, b"hdr-00060").expect("get"), None);
            assert_eq!(
                view.get(HEADERS, b"hdr-00070")
                    .expect("get revived")
                    .as_deref(),
                Some(b"revived-inside-deleted-range".as_slice())
            );
            assert_eq!(view.get(HEADERS, b"hdr-00191").expect("get"), None);
            let scanned: Vec<(Vec<u8>, Vec<u8>)> = view
                .prefix_iterator(HEADERS, b"hdr-")
                .expect("prefix_iter")
                .map(|res| {
                    let (k, v) = res.expect("item");
                    (k.to_vec(), v.to_vec())
                })
                .collect();
            let exp_vec: Vec<(Vec<u8>, Vec<u8>)> = expected_headers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            assert_eq!(
                scanned, exp_vec,
                "prefix_iterator mismatch at phase {phase}"
            );
        }
    }

    #[test]
    fn stage3a_sst_mvcc_snapshot_isolation_and_deferred_reclamation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hdir = dir.path().join(CHAIN_HISTORY_SUBDIR);
        let db = EthrexDbChainHistory::open_with_sst_tuning_for_test(
            dir.path(),
            1024 * 1024,
            4096, // rotate segments frequently
            8,    // flush SST every 8 keys
            8 * 1024,
        )
        .expect("open");

        let v1 = vec![0x11u8; 512];
        {
            let mut tx = db.begin_write().expect("tx1");
            for i in 0u32..16 {
                tx.put(BODIES, format!("k-{i:04}").as_bytes(), &v1)
                    .expect("put");
            }
            tx.commit().expect("commit");
        }
        db.flush().expect("flush v1 into SST");
        let old_ssts: HashSet<String> = fs::read_dir(&hdir)
            .expect("readdir")
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("idx-") && n.ends_with(".sst"))
            .collect();
        assert!(!old_ssts.is_empty(), "expected initial SST");

        // Hold an MVCC snapshot referencing `old_ssts` and old segments!
        let snap = db.begin_snapshot_read().expect("snapshot");

        // Trigger 5 overwrites + flushes to force L0->base compaction & segment rotation while
        // `snap` is still alive.
        for round in 2u8..7 {
            let v_new = vec![round; 512];
            let mut tx = db.begin_write().expect("tx overwrite");
            for i in 0u32..16 {
                tx.put(BODIES, format!("k-{i:04}").as_bytes(), &v_new)
                    .expect("put");
            }
            tx.commit().expect("commit");
            db.flush().expect("flush");
        }

        // Old SST files MUST still exist on disk while `snap` is open, and `snap` must read v1
        // even bypassing caches!
        for old in &old_ssts {
            assert!(
                hdir.join(old).exists(),
                "MVCC snapshot must prevent premature reclamation of {old}"
            );
        }
        let mut saw_v1 = false;
        assert!(
            snap.get_pinned_no_cache_with(BODIES, b"k-0005", &mut |bytes| {
                assert_eq!(bytes, v1.as_slice());
                saw_v1 = true;
            })
            .expect("pinned no-cache read on snapshot")
        );
        assert!(saw_v1);

        // Drop snapshot and call clean flush -> obsolete SSTs MUST now be reclaimed!
        drop(snap);
        db.flush().expect("reclaim flush");
        for old in &old_ssts {
            assert!(
                !hdir.join(old).exists(),
                "obsolete SST {old} must be reclaimed after snapshot drop"
            );
        }
    }

    #[test]
    fn stage3a_sst_checkpoint_rebind_and_doctor_corruption_detection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hdir = dir.path().join(CHAIN_HISTORY_SUBDIR);
        let db = EthrexDbChainHistory::open_with_sst_tuning_for_test(
            dir.path(),
            2 * 1024 * 1024,
            16 * 1024,
            10,
            8 * 1024,
        )
        .expect("open");

        {
            let mut tx = db.begin_write().expect("tx");
            for i in 0u32..40 {
                tx.put(
                    HEADERS,
                    format!("h-{i:04}").as_bytes(),
                    format!("v-{i:04}").as_bytes(),
                )
                .expect("put hdr");
                tx.put(
                    BODIES,
                    format!("b-{i:04}").as_bytes(),
                    &vec![(i % 200) as u8; 300],
                )
                .expect("put body");
            }
            tx.put(
                MISC_VALUES,
                b"ethrexdb_code_slab_path_v1",
                b"/old/path.code",
            )
            .expect("put slab path");
            tx.commit().expect("commit");
        }
        db.flush().expect("flush into SSTs");

        // 1. Doctor health check reports SST count, bytes, and full CRC verification!
        let health = inspect_pure_rust_history_readonly(dir.path())
            .expect("doctor ok")
            .expect("health present");
        assert!(health.sst_count > 0, "doctor must report SST count > 0");
        assert!(health.sst_bytes > 0, "doctor must report SST bytes > 0");
        assert!(health.full_segment_crc_verified);

        // 2. Standalone checkpoint + metadata rebind preserves all SST-backed keys!
        let ckpt_parent = tempfile::tempdir().expect("ckpt parent");
        let ckpt_dir = ckpt_parent.path().join("ckpt_out");
        db.create_checkpoint(&ckpt_dir).expect("create_checkpoint");
        EthrexDbChainHistory::rebind_checkpoint_metadata(
            &ckpt_dir,
            MISC_VALUES,
            b"ethrexdb_code_slab_path_v1",
            b"@checkpoint/code.slab",
        )
        .expect("rebind checkpoint");
        let ckpt_db = EthrexDbChainHistory::open(&ckpt_dir, 2 * 1024 * 1024)
            .expect("reopen rebound checkpoint");
        let ckpt_view = ckpt_db.begin_read().expect("read ckpt");
        assert_eq!(
            ckpt_view.get(HEADERS, b"h-0025").expect("get").as_deref(),
            Some(b"v-0025".as_slice())
        );
        assert_eq!(
            ckpt_view.get(BODIES, b"b-0039").expect("get").as_deref(),
            Some(vec![39u8; 300].as_slice())
        );
        assert_eq!(
            ckpt_view
                .get(MISC_VALUES, b"ethrexdb_code_slab_path_v1")
                .expect("get rebound")
                .as_deref(),
            Some(b"@checkpoint/code.slab".as_slice())
        );
        drop(ckpt_view);
        drop(ckpt_db);
        drop(db);

        // Full scans flush bounded batches. Damage in the first and last batch must both surface.
        verify_pure_rust_history_readonly(dir.path()).expect("full scan ok");
        let seg_path = hdir.join(segment_filename(0));
        let segment = fs::read(&seg_path).expect("read segment");
        for offset in [segment.len() / 20, segment.len() - 1] {
            let mut bad = segment.clone();
            bad[offset] ^= 0xFF;
            fs::write(&seg_path, &bad).expect("write corrupt segment");
            assert!(
                verify_pure_rust_history_readonly(dir.path()).is_err(),
                "corruption at {offset} must fail the full scan"
            );
        }
        fs::write(&seg_path, &segment).expect("restore segment");
        verify_pure_rust_history_readonly(dir.path()).expect("restored segment ok");

        // 3. Corrupt 1 byte inside an SST data block -> doctor fails closed!
        let sst_name = fs::read_dir(&hdir)
            .expect("readdir")
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .find(|n| n.starts_with("idx-") && n.ends_with(".sst"))
            .expect("at least one SST");
        let sst_path = hdir.join(&sst_name);
        let original = fs::read(&sst_path).expect("read original sst");

        let mut bad_block = original.clone();
        bad_block[10] ^= 0xFF;
        fs::write(&sst_path, &bad_block).expect("write corrupt data block");
        let err = inspect_pure_rust_history_readonly(dir.path())
            .expect_err("doctor must reject corrupt SST data block");
        assert!(
            err.to_string().contains("CRC32C") || err.to_string().contains("corrupt"),
            "unexpected error: {err}"
        );

        // 4. Corrupt 1 byte in SST footer -> BOTH doctor and open() fail closed!
        let mut bad_footer = original.clone();
        let last = bad_footer.len() - 1;
        bad_footer[last] ^= 0x01;
        fs::write(&sst_path, &bad_footer).expect("write corrupt footer");
        assert!(inspect_pure_rust_history_readonly(dir.path()).is_err());
        assert!(EthrexDbChainHistory::open(dir.path(), 1024 * 1024).is_err());

        // 5. Missing SST referenced by manifest -> open() fails closed!
        fs::remove_file(&sst_path).expect("remove sst");
        assert!(EthrexDbChainHistory::open(dir.path(), 1024 * 1024).is_err());

        // Restore SST and verify clean reopen + orphan SST cleanup on recovery!
        fs::write(&sst_path, &original).expect("restore sst");
        fs::write(hdir.join("idx-000099.sst"), b"abandoned-pre-publish-sst")
            .expect("write orphan sst");
        let recovered =
            EthrexDbChainHistory::open(dir.path(), 1024 * 1024).expect("reopen with orphan sst");
        recovered.flush().expect("flush reclaims orphan sst");
        assert!(
            !hdir.join("idx-000099.sst").exists(),
            "orphan pre-publish SST must be reclaimed on flush"
        );
    }

    /// Damage in any part of an index file or record, however much there is to read.
    #[test]
    fn a_scrub_has_no_size_limit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = EthrexDbChainHistory::open_with_sst_tuning_for_test(
            dir.path(),
            1024 * 1024,
            DEFAULT_SEGMENT_ROTATE_BYTES,
            100,
            64 * 1024,
        )
        .expect("open");
        for batch in 0..10u32 {
            let mut tx = db.begin_write().expect("tx");
            for i in 0..100u32 {
                let key = [batch.to_be_bytes(), i.to_be_bytes()].concat();
                tx.put(HEADERS, &key, &[7; 200]).expect("put");
            }
            tx.commit().expect("commit");
        }
        db.flush().expect("flush");
        drop(db);
        let limited = || inspect_history(dir.path(), Some(1_000));
        let health = scrub_pure_rust_history(dir.path()).expect("clean");
        let health = health.expect("a history");
        assert!(health.full_segment_crc_verified && health.sst_count > 0);
        let health = limited().expect("clean").expect("a history");
        assert!(!health.full_segment_crc_verified);

        let history = dir.path().join(CHAIN_HISTORY_SUBDIR);
        for entry in fs::read_dir(history).expect("history") {
            let path = entry.expect("entry").path();
            let is_sst = path.extension().is_some_and(|ext| ext == "sst");
            let is_segment = path.ends_with("seg-000000.dat");
            if !is_sst && !is_segment {
                continue;
            }
            let clean = fs::read(&path).expect("read");
            // Not the last bytes of the index file, which every start reads.
            for at in [20, clean.len() / 3, clean.len() / 2, clean.len() * 4 / 5] {
                let mut damaged = clean.clone();
                damaged[at] ^= 0x10;
                fs::write(&path, &damaged).expect("write");
                assert!(
                    scrub_pure_rust_history(dir.path()).is_err(),
                    "{} at {at} of {}",
                    path.display(),
                    clean.len()
                );
            }
            fs::write(&path, &clean).expect("write");
        }
        scrub_pure_rust_history(dir.path()).expect("clean again");
    }

    /// A failed sync must also stop the next process, which could read what the disk lost from memory.
    #[test]
    fn a_history_with_a_failed_sync_is_not_opened_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let history = dir.path().join(CHAIN_HISTORY_SUBDIR);
        let put = |db: &EthrexDbChainHistory, key: &[u8]| {
            let mut tx = db.begin_write().expect("tx");
            tx.put(HEADERS, key, &[7; 100]).expect("put");
            tx.commit().expect("commit");
        };
        let db = EthrexDbChainHistory::open(dir.path(), 1024 * 1024).expect("open");
        put(&db, b"synced");
        db.flush().expect("flush");
        put(&db, b"lost");
        let tainted_path = db.inner.history_dir.path.clone();
        FAIL_SYNC_IN.lock().expect("lock").push(tainted_path);
        let inode = db.inner.history_dir.inode().expect("inode");
        assert!(db.sync_wal().is_err());
        assert!(db.sync_wal().is_err(), "the writer goes on");
        drop(db);

        let marker = history.join(TAINT_FILENAME);
        assert_eq!(fs::read(&marker).expect("marker"), TAINT_TEXT);
        let refused = || {
            let open = EthrexDbChainHistory::open(dir.path(), 1024 * 1024).err();
            let inspect = inspect_pure_rust_history_readonly(dir.path()).err();
            for err in [open, inspect] {
                let err = err.expect("it must be refused").to_string();
                assert!(err.contains("may not have reached the disk"), "{err}");
            }
        };
        refused();
        // In another process, and in this one if the marker could not be written.
        assert!(TAINTED_DIRS.lock().expect("lock").remove(&inode));
        refused();
        fs::remove_file(&marker).expect("remove");
        TAINTED_DIRS.lock().expect("lock").insert(inode);
        refused();

        // The operator checked the disk.
        TAINTED_DIRS.lock().expect("lock").remove(&inode);
        let db = EthrexDbChainHistory::open(dir.path(), 1024 * 1024).expect("open");
        let view = db.begin_read().expect("read");
        assert!(view.get(HEADERS, b"synced").expect("get").is_some());
        drop(view);
        drop(db);

        // Or gives the history up.
        fs::write(&marker, TAINT_TEXT).expect("marker");
        validate_pure_rust_history_dir_for_wipe(dir.path(), CHAIN_HISTORY_SUBDIR)
            .expect("a tainted history can be wiped");
    }

    /// Also when nothing was lost yet, as the files of a compaction that failed are thrown away.
    #[test]
    fn no_write_or_copy_goes_on_after_a_failed_directory_sync() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = EthrexDbChainHistory::open(dir.path(), 1024 * 1024).expect("open");
        let put = || {
            let mut tx = db.begin_write()?;
            tx.put(HEADERS, b"key", &[7; 100])?;
            tx.commit()
        };
        put().expect("put");
        // So that the next one is of a compaction.
        db.sync_wal().expect("sync");
        let path = db.inner.history_dir.path.clone();
        let inode = db.inner.history_dir.inode().expect("inode");
        FAIL_DIR_SYNC_IN.lock().expect("lock").push(path);
        assert!(db.flush().is_err());
        assert!(FAIL_DIR_SYNC_IN.lock().expect("lock").is_empty());
        let copy = tempfile::tempdir().expect("tempdir");
        for result in [
            put(),
            db.sync_wal(),
            db.flush(),
            db.create_checkpoint(&copy.path().join("copy")),
        ] {
            let err = result.expect_err("it must be refused").to_string();
            assert!(err.contains("may not have reached the disk"), "{err}");
        }
        // Without the registry this handle still refuses. Another directory can get the inode.
        assert!(TAINTED_DIRS.lock().expect("lock").remove(&inode));
        put().expect_err("it must be refused");
    }

    #[test]
    fn stage3a_manifest_v2_backward_compat_and_20k_key_scale_manifest_stays_tiny() {
        // 1. Verify backward-compatible open of a Stage 2b/2c manifest.bin v2 datadir!
        {
            let dir = tempfile::tempdir().expect("v2 tempdir");
            let db = EthrexDbChainHistory::open(dir.path(), 1024 * 1024).expect("init");
            let cold_val = vec![0xABu8; 256];
            {
                let mut tx = db.begin_write().expect("tx");
                tx.put(HEADERS, b"v2-inline", b"hello-v2").expect("put");
                tx.put(BODIES, b"v2-cold", &cold_val).expect("put cold");
                tx.commit().expect("commit");
            }
            db.flush().expect("flush");
            // Capture the exact cold ValueLoc & metadata from v3, then overwrite manifest.bin
            // with an authentic Stage 2b/2c v2 manifest binary!
            let (body_loc, active_wal_id, next_seq, active_seg_id) = {
                let idx = db.inner.index.read().expect("idx");
                let loc = match idx.tables[1].mem.get(b"v2-cold".as_slice()) {
                    Some(SstEntry::Segment(l)) => *l,
                    other => panic!("expected segment entry, got {other:?}"),
                };
                let w = db.inner.writer.lock().expect("writer");
                (loc, w.active_wal_id, w.next_seq, w.active_seg_id)
            };
            drop(db);

            let mut v2 = Vec::new();
            v2.extend_from_slice(&MANIFEST_MAGIC);
            v2.extend_from_slice(&MANIFEST_VERSION_V2.to_le_bytes());
            v2.extend_from_slice(&active_wal_id.to_le_bytes());
            v2.extend_from_slice(&next_seq.to_le_bytes());
            v2.extend_from_slice(&active_seg_id.to_le_bytes());
            v2.extend_from_slice(&(NUM_STORED_TABLES as u32).to_le_bytes());
            for tid in 0..NUM_STORED_TABLES {
                if tid == 0 {
                    v2.extend_from_slice(&1u64.to_le_bytes());
                    v2.extend_from_slice(&(b"v2-inline".len() as u32).to_le_bytes());
                    v2.extend_from_slice(b"v2-inline");
                    v2.push(ENTRY_TAG_INLINE);
                    v2.extend_from_slice(&(b"hello-v2".len() as u32).to_le_bytes());
                    v2.extend_from_slice(b"hello-v2");
                } else if tid == 1 {
                    v2.extend_from_slice(&1u64.to_le_bytes());
                    v2.extend_from_slice(&(b"v2-cold".len() as u32).to_le_bytes());
                    v2.extend_from_slice(b"v2-cold");
                    v2.push(ENTRY_TAG_SEGMENT);
                    v2.extend_from_slice(&body_loc.seg_id.to_le_bytes());
                    v2.extend_from_slice(&body_loc.offset.to_le_bytes());
                    v2.extend_from_slice(&body_loc.len.to_le_bytes());
                    v2.extend_from_slice(&body_loc.crc32c.to_le_bytes());
                } else {
                    v2.extend_from_slice(&0u64.to_le_bytes());
                }
            }
            let crc = crc32c(&v2);
            v2.extend_from_slice(&crc.to_le_bytes());
            fs::write(
                dir.path().join(CHAIN_HISTORY_SUBDIR).join("manifest.bin"),
                &v2,
            )
            .expect("write v2 manifest");

            let reopened = EthrexDbChainHistory::open(dir.path(), 1024 * 1024)
                .expect("open v2 datadir cleanly");
            // The version is new before anything is written, so that older binaries refuse it.
            let manifest = dir.path().join(CHAIN_HISTORY_SUBDIR).join("manifest.bin");
            let mraw = fs::read(manifest).expect("read manifest after open");
            assert_eq!(mraw[4..8], MANIFEST_VERSION.to_le_bytes());
            let r = reopened.begin_read().expect("read");
            assert_eq!(
                r.get(HEADERS, b"v2-inline").expect("get").as_deref(),
                Some(b"hello-v2".as_slice())
            );
            assert_eq!(
                r.get(BODIES, b"v2-cold").expect("get").as_deref(),
                Some(cold_val.as_slice())
            );
            drop(r);
            // Mutate + flush upgrades seamlessly to v3!
            {
                let mut tx = reopened.begin_write().expect("tx");
                tx.put(HEADERS, b"v3-after-upgrade", b"ok").expect("put");
                tx.commit().expect("commit");
            }
            reopened.flush().expect("upgrade flush");
            let mraw = fs::read(dir.path().join(CHAIN_HISTORY_SUBDIR).join("manifest.bin"))
                .expect("read upgraded manifest");
            assert_eq!(
                u32::from_le_bytes([mraw[4], mraw[5], mraw[6], mraw[7]]),
                MANIFEST_VERSION
            );
        }

        // 2. Scale proof: 20,000 keys with default 4,096 flush threshold -> manifest.bin stays
        //    tiny (< 8 KiB instead of > 1.2 MiB!), bounded SST block cache, 100% accurate reads!
        {
            let dir = tempfile::tempdir().expect("scale tempdir");
            let hdir = dir.path().join(CHAIN_HISTORY_SUBDIR);
            let db = EthrexDbChainHistory::open(dir.path(), 2 * 1024 * 1024).expect("open");
            let total_keys = 20_000u32;
            for chunk in 0..(total_keys / 2_000) {
                let mut tx = db.begin_write().expect("tx");
                for i in 0..2_000u32 {
                    let k = chunk * 2_000 + i;
                    let key = format!("block-hash-{k:08}-padding-bytes").into_bytes();
                    let val = format!("hdr-val-{k:08}").into_bytes();
                    tx.put(HEADERS, &key, &val).expect("put");
                }
                tx.commit().expect("commit");
            }
            db.flush().expect("final flush");

            let manifest_len = fs::metadata(hdir.join("manifest.bin"))
                .expect("stat manifest")
                .len();
            assert!(
                manifest_len < 8 * 1024,
                "20k-key SST-backed manifest.bin must stay < 8 KiB (got {manifest_len} B)"
            );
            drop(db);

            // Reopen from disk and spot-check + verify block cache stays strictly bounded!
            let reopened = EthrexDbChainHistory::open(dir.path(), 1024 * 1024).expect("reopen");
            let view = reopened.begin_read().expect("read");
            for k in (0..total_keys).step_by(37) {
                let key = format!("block-hash-{k:08}-padding-bytes").into_bytes();
                let exp = format!("hdr-val-{k:08}").into_bytes();
                assert_eq!(
                    view.get(HEADERS, &key).expect("get").as_deref(),
                    Some(exp.as_slice())
                );
            }
            let (used, max) = reopened.sst_block_cache_stats();
            assert!(
                used <= max,
                "SST block cache must stay strictly bounded ({used} <= {max})"
            );
            assert_eq!(
                view.first_key(HEADERS).expect("first_key"),
                Some(b"block-hash-00000000-padding-bytes".to_vec())
            );
            assert_eq!(
                view.last_key(HEADERS).expect("last_key"),
                Some(format!("block-hash-{:08}-padding-bytes", total_keys - 1).into_bytes())
            );
        }
    }
}

/// Immutable history used by replica mounts. The enclosing backend holds the shared datadir lock.
#[cfg(feature = "ethrexdb")]
pub struct HistorySnapshot(Arc<dyn StorageReadView>);
#[cfg(feature = "ethrexdb")]
impl fmt::Debug for HistorySnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HistorySnapshot")
    }
}
#[cfg(feature = "ethrexdb")]
impl HistorySnapshot {
    pub fn open(dir: &Path) -> Result<Self, StoreError> {
        if crate::inspect_datadir_layout(dir)?.has_rocksdb_files {
            return Err(StoreError::Custom(
                "legacy RocksDB history is unsupported".into(),
            ));
        }
        open_pure_rust_history_read_only_view(dir)?
            .map(Self)
            .ok_or_else(|| StoreError::Custom("missing chain_history/".into()))
    }
    fn denied() -> StoreError {
        StoreError::Custom("read-only chain history".into())
    }
}
#[cfg(feature = "ethrexdb")]
impl StorageBackend for HistorySnapshot {
    fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        Ok(self.0.clone())
    }
    fn clear_table(&self, _: &'static str) -> Result<(), StoreError> {
        Err(Self::denied())
    }
    fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch>, StoreError> {
        Err(Self::denied())
    }
    fn begin_locked(&self, table: &'static str) -> Result<Box<dyn StorageLockedView>, StoreError> {
        struct LockedSnapshot(Arc<dyn StorageReadView>, &'static str);
        impl StorageLockedView for LockedSnapshot {
            fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
                self.0.get(self.1, key)
            }
        }
        route_table(table)?;
        Ok(Box::new(LockedSnapshot(self.0.clone(), table)))
    }
    fn create_checkpoint(&self, _: &Path) -> Result<(), StoreError> {
        Err(Self::denied())
    }
}
#[cfg(feature = "ethrexdb")]
impl ChainHistoryStore for HistorySnapshot {
    fn open_archival_sidecar(_: &Path, _: usize) -> Result<Self, StoreError> {
        Err(Self::denied())
    }
    fn rebind_checkpoint_metadata(
        _: &Path,
        _: &'static str,
        _: &[u8],
        _: &[u8],
    ) -> Result<(), StoreError> {
        Err(Self::denied())
    }
    fn read_metadata_value_readonly(
        dir: &Path,
        table: &'static str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, StoreError> {
        EthrexDbChainHistory::read_metadata_value_readonly(dir, table, key)
    }
}
