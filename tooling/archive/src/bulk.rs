//! Bulk archive writes: a large commit's history entries and index records written as
//! sorted SST files and ingested into the archive, instead of going through its WAL and
//! memtables.
//!
//! ## Protocol
//!
//! 1. The commit's entries are staged per column family in byte arenas ([`BulkWrite`]),
//!    then sorted (the last one staged of a key wins) and written as SST files under
//!    `<archive>/.ingest_tmp/`, every column family in parallel, with the options its column
//!    family was opened with.
//! 2. A pending marker naming the commit's first block is written durably to the metadata.
//! 3. The block index's files are ingested, then every history column family's. A history
//!    entry is thus never on disk before the changed-keys record that lets a rollback find it.
//!    A commit whose changed-keys records go to the rollback file, synced before 2, stages
//!    its index records in the write of 4 instead ([`BulkHistorySink`]), so it ingests no
//!    index files.
//! 4. One durable write moves the archive's bounds over the commit and deletes the marker.
//!
//! A crash or error between 2 and 4 leaves the marker. The next write, reconcile or open
//! rolls back from the block it names, through the changed-keys records ingested in 3 (or
//! the rollback file's), and deletes it; nothing the commit wrote outlives it, and readers
//! never see it, since its blocks are above the disk edge until the main database commits
//! them.

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use ethrex_storage::error::StoreError;
use rayon::prelude::*;
use rocksdb::{ColumnFamily, IngestExternalFileOptions, Options, SstFileWriter, WriteBatch};
use tracing::warn;

use crate::{index::HistoryCf, metrics::history_index, store::rocksdb_error};

/// Fewest entries a commit must stage to be written as SST files. Smaller commits go
/// through the WAL, where an ingestion's fixed costs (a memtable flush per column family it
/// overlaps, a new file per column family) would outweigh what it saves. Keeping this at
/// 32,768 avoids alternating between WAL writes and SST ingestions on medium-density archive
/// checkpoints, which otherwise triggers repeated synchronous memtable flushes on the next
/// `IngestExternalFile` call.
pub(crate) const BULK_INGEST_MIN_ENTRIES: usize = 32_768;

/// Size at which an SST file being written is finished and the next one started: the trie
/// history's target file size, so its largest commits ingest as few files as its compactions
/// write. A bulk commit's files of the other column families rarely reach it; an era merge,
/// which writes whole column families, writes files of this size for every one of them.
pub(crate) const MAX_SST_FILE_SIZE: u64 = 512 * 1024 * 1024;

/// Directory, inside the archive's, where bulk writes stage their SST files.
const INGEST_DIR: &str = ".ingest_tmp";

/// Position of the block index's arena in [`BulkWrite`], after the four history ones.
const INDEX_ARENA: usize = 4;

/// Fewest entries an arena sorts in buckets on threads of its own (see [`Arena::sort`]):
/// fewer sort faster on the calling thread than threads start.
const PARALLEL_SORT_MIN_ENTRIES: usize = 150_000;

/// Buckets of a parallel arena sort, one per value of four bits of the key prefix.
const SORT_BUCKETS: usize = 16;

/// Most threads one parallel arena sort runs on, the calling one included. Its own threads,
/// not a pool's: the sort runs on a thread of the bulk write pool, beside block execution.
const SORT_THREADS: usize = 4;

/// Where an archive write's entries go while it is staged.
pub(crate) trait LayerSink {
    /// Stages a history entry of column family `cf`.
    fn put_history(&mut self, cf: HistoryCf, key: &[u8], value: &[u8]) -> Result<(), StoreError>;
    /// Stages a block index record.
    fn put_index(&mut self, key: &[u8], value: &[u8]) -> Result<(), StoreError>;
}

/// Stages into a [`WriteBatch`], written through the WAL.
pub(crate) struct BatchSink<'a> {
    pub batch: &'a mut WriteBatch,
    /// The history column families, in [`history_index`] order.
    pub history: [&'a ColumnFamily; 4],
    pub index: &'a ColumnFamily,
}

impl LayerSink for BatchSink<'_> {
    fn put_history(&mut self, cf: HistoryCf, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        self.batch
            .put_cf(self.history[history_index(cf)], key, value);
        Ok(())
    }

    fn put_index(&mut self, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        self.batch.put_cf(self.index, key, value);
        Ok(())
    }
}

/// Stages history entries into a [`BulkWrite`] and block index records into a
/// [`WriteBatch`]: for a bulk write whose changed-keys records go to the rollback file, which
/// leaves the index a few small records per block.
pub(crate) struct BulkHistorySink<'a> {
    pub bulk: &'a mut BulkWrite,
    pub batch: &'a mut WriteBatch,
    pub index: &'a ColumnFamily,
}

impl LayerSink for BulkHistorySink<'_> {
    fn put_history(&mut self, cf: HistoryCf, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        self.bulk.put_history(cf, key, value)
    }

    fn put_index(&mut self, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        self.batch.put_cf(self.index, key, value);
        Ok(())
    }
}

/// Where one staged entry's key and value sit in its arena, and its key's first bytes.
#[derive(Debug, Clone, Copy)]
struct Entry {
    start: usize,
    key_len: u32,
    value_len: u32,
    /// [`key_prefix`] of the key, which orders most pairs of keys without reading them.
    prefix: u64,
}

/// The first eight bytes of `key` as a big-endian number, zero-padded on the right when the
/// key is shorter. Keys with a smaller prefix are smaller keys: they differ at a byte before
/// the ninth, which the prefixes compare alike, or one is a prefix of the other and the
/// longer one's padding byte compares at least as large. Equal prefixes say nothing, so the
/// keys themselves are compared then.
fn key_prefix(key: &[u8]) -> u64 {
    let mut buffer = [0u8; 8];
    for (byte, key_byte) in buffer.iter_mut().zip(key) {
        *byte = *key_byte;
    }
    u64::from_be_bytes(buffer)
}

/// One column family's staged entries: every key and value packed into one buffer, so
/// staging allocates per arena, not per entry.
#[derive(Debug, Default)]
struct Arena {
    bytes: Vec<u8>,
    entries: Vec<Entry>,
}

fn key_of<'a>(bytes: &'a [u8], entry: &Entry) -> &'a [u8] {
    let end = entry.start.saturating_add(entry.key_len as usize);
    bytes.get(entry.start..end).unwrap_or_default()
}

fn value_of<'a>(bytes: &'a [u8], entry: &Entry) -> &'a [u8] {
    let start = entry.start.saturating_add(entry.key_len as usize);
    let end = start.saturating_add(entry.value_len as usize);
    bytes.get(start..end).unwrap_or_default()
}

/// Sorts `entries` by key, keeping only the last one staged of each key.
fn sort_and_dedup(bytes: &[u8], entries: &mut Vec<Entry>) {
    // Entries with equal keys stay in the order they were staged, as a stable sort leaves
    // them: each starts after the ones staged before it.
    entries.sort_unstable_by(|a, b| {
        a.prefix
            .cmp(&b.prefix)
            .then_with(|| key_of(bytes, a).cmp(key_of(bytes, b)))
            .then_with(|| a.start.cmp(&b.start))
    });
    entries.dedup_by(|later, earlier| {
        if key_of(bytes, later) == key_of(bytes, earlier) {
            *earlier = *later;
            true
        } else {
            false
        }
    });
}

/// The shift that brings four bits of an entry's prefix down to its bucket of
/// [`sort_in_buckets`]: the four highest bits at which the prefixes of `entries` differ. The
/// bits above them are the same in every prefix, so the buckets split the entries evenly
/// even when every key starts alike, and each bucket's prefixes are all below the next one's.
/// `None` when every prefix is the same, which no bucketing splits.
fn bucket_shift(entries: &[Entry]) -> Option<u32> {
    let (lowest, highest) = entries
        .iter()
        .fold((u64::MAX, u64::MIN), |(lowest, highest), entry| {
            (lowest.min(entry.prefix), highest.max(entry.prefix))
        });
    let differing = lowest ^ highest;
    if differing == 0 {
        return None;
    }
    let top = 63 - differing.leading_zeros();
    Some(top.saturating_sub(3))
}

/// [`sort_and_dedup`] in [`SORT_BUCKETS`] buckets by four bits of the key prefix (see
/// [`bucket_shift`]), sorted on up to [`SORT_THREADS`] threads, each taking the next bucket
/// no thread took yet, then put back in bucket order. Every bucket's keys come before the
/// next bucket's, and equal keys have equal prefixes, hence one bucket, so sorting and
/// deduplicating each bucket alone leaves exactly what one sort of them all leaves. A thread
/// that does not start leaves its buckets to the others, the calling one among them.
fn sort_in_buckets(bytes: &[u8], entries: &mut Vec<Entry>) {
    let Some(shift) = bucket_shift(entries) else {
        sort_and_dedup(bytes, entries);
        return;
    };
    let bucket_of = |entry: &Entry| ((entry.prefix >> shift) & 0xF) as usize;
    let mut counts = [0usize; SORT_BUCKETS];
    for entry in entries.iter() {
        counts[bucket_of(entry)] += 1;
    }
    let mut filling: Vec<Vec<Entry>> = counts
        .iter()
        .map(|count| Vec::with_capacity(*count))
        .collect();
    for entry in entries.drain(..) {
        filling[bucket_of(&entry)].push(entry);
    }
    let buckets: Vec<std::sync::Mutex<Vec<Entry>>> =
        filling.into_iter().map(std::sync::Mutex::new).collect();

    let next = std::sync::atomic::AtomicUsize::new(0);
    let work = || {
        loop {
            let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(bucket) = buckets.get(index) else {
                break;
            };
            sort_and_dedup(bytes, &mut lock(bucket));
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..SORT_THREADS {
            if let Err(error) = std::thread::Builder::new()
                .name("archive-sort".to_string())
                .spawn_scoped(scope, work)
            {
                warn!("could not start an archive sort thread, sorting on fewer: {error}");
            }
        }
        work();
    });

    for bucket in buckets {
        entries.extend(
            bucket
                .into_inner()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
    }
}

/// Locks `bucket`, taking it as it is if a thread panicked holding it (the panic reaches the
/// caller anyway when the threads are joined).
fn lock(bucket: &std::sync::Mutex<Vec<Entry>>) -> std::sync::MutexGuard<'_, Vec<Entry>> {
    bucket
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Arena {
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        let too_long = || {
            StoreError::Custom(format!(
                "a bulk archive write stages an entry of {} bytes",
                key.len().saturating_add(value.len())
            ))
        };
        let key_len = u32::try_from(key.len()).map_err(|_| too_long())?;
        let value_len = u32::try_from(value.len()).map_err(|_| too_long())?;
        let start = self.bytes.len();
        self.bytes.extend_from_slice(key);
        self.bytes.extend_from_slice(value);
        self.entries.push(Entry {
            start,
            key_len,
            value_len,
            prefix: key_prefix(key),
        });
        Ok(())
    }

    /// Sorts the entries by key, keeping only the last one staged of each key, as an SST
    /// file needs them. A large arena is sorted in buckets on threads of its own (see
    /// [`sort_in_buckets`]), a small one on the calling thread.
    fn sort(&mut self) {
        let Arena { bytes, entries } = self;
        let bytes = bytes.as_slice();
        if entries.len() < PARALLEL_SORT_MIN_ENTRIES {
            sort_and_dedup(bytes, entries);
        } else {
            sort_in_buckets(bytes, entries);
        }
    }

    /// Writes the entries, sorted, as SST files `<dir>/<batch_id>_<name>_<part>.sst` made
    /// with `options`, starting a new file every [`MAX_SST_FILE_SIZE`] bytes. Returns the
    /// files in key order and their total size.
    fn write_files(
        mut self,
        dir: &Path,
        batch_id: u64,
        name: &str,
        options: &Options,
    ) -> Result<(Vec<PathBuf>, u64), StoreError> {
        self.sort();
        let mut paths = Vec::new();
        let mut writer: Option<SstFileWriter<'_>> = None;
        for entry in &self.entries {
            if writer.is_none() {
                let path = dir.join(format!("{batch_id}_{name}_{}.sst", paths.len()));
                let new_writer = SstFileWriter::create(options);
                new_writer.open(&path).map_err(rocksdb_error)?;
                paths.push(path);
                writer = Some(new_writer);
            }
            let Some(current) = writer.as_mut() else {
                continue;
            };
            current
                .put(key_of(&self.bytes, entry), value_of(&self.bytes, entry))
                .map_err(rocksdb_error)?;
            if current.file_size() >= MAX_SST_FILE_SIZE {
                current.finish().map_err(rocksdb_error)?;
                writer = None;
            }
        }
        if let Some(mut current) = writer.take() {
            current.finish().map_err(rocksdb_error)?;
        }
        let mut bytes = 0u64;
        for path in &paths {
            let metadata = fs::metadata(path).map_err(|error| {
                StoreError::Custom(format!("cannot read {}: {error}", path.display()))
            })?;
            bytes = bytes.saturating_add(metadata.len());
        }
        Ok((paths, bytes))
    }
}

/// One column family's SST files, ready to ingest.
pub(crate) struct StagedFiles {
    pub name: &'static str,
    pub paths: Vec<PathBuf>,
    pub bytes: u64,
}

/// A bulk write's staged entries, per column family: the four history ones in
/// [`history_index`] order, then the block index.
#[derive(Debug, Default)]
pub(crate) struct BulkWrite {
    arenas: [Arena; 5],
}

impl LayerSink for BulkWrite {
    fn put_history(&mut self, cf: HistoryCf, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        self.arenas[history_index(cf)].put(key, value)
    }

    fn put_index(&mut self, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        self.arenas[INDEX_ARENA].put(key, value)
    }
}

/// One history column family's arena of a [`BulkWrite`], staged into apart from the others.
pub(crate) struct HistoryArena<'a>(&'a mut Arena);

impl HistoryArena<'_> {
    /// Stages a history entry.
    pub(crate) fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        self.0.put(key, value)
    }
}

impl BulkWrite {
    /// The four history column families' arenas, in [`history_index`] order, each to be
    /// staged into on a thread of its own.
    pub(crate) fn history_arenas(&mut self) -> [HistoryArena<'_>; 4] {
        let [
            account_flat,
            storage_flat,
            account_trie,
            storage_trie,
            _index,
        ] = &mut self.arenas;
        [
            HistoryArena(account_flat),
            HistoryArena(storage_flat),
            HistoryArena(account_trie),
            HistoryArena(storage_trie),
        ]
    }

    /// A bulk write with room for `history_entries` entries of `history_bytes` bytes in each
    /// history column family, in [`history_index`] order, and `index_entries` block index
    /// records, so staging does not grow its arenas as it goes.
    pub(crate) fn with_capacities(
        history_entries: [usize; 4],
        history_bytes: [usize; 4],
        index_entries: usize,
    ) -> Self {
        let mut write = Self::default();
        for ((arena, entries), bytes) in write
            .arenas
            .iter_mut()
            .zip(history_entries)
            .zip(history_bytes)
        {
            arena.entries.reserve_exact(entries);
            arena.bytes.reserve_exact(bytes);
        }
        if let Some(index) = write.arenas.get_mut(INDEX_ARENA) {
            index.entries.reserve_exact(index_entries);
        }
        write
    }

    /// Writes the staged entries as SST files in `dir`, every column family's in parallel on
    /// the bulk write pool (see [`bulk_write_pool`]), or one after the other when it could
    /// not be built. `columns` names each arena's column family and gives the options it was
    /// opened with, in arena order. Returns the files of every column family that staged an
    /// entry, the block index's first, so they are ingested before any history entry its
    /// records name.
    pub(crate) fn write_files(
        self,
        dir: &Path,
        batch_id: u64,
        columns: [(&'static str, Options); 5],
    ) -> Result<Vec<StagedFiles>, StoreError> {
        let mut jobs: Vec<BulkJob> = self
            .arenas
            .into_iter()
            .zip(columns)
            .enumerate()
            .filter(|(_, (arena, _))| !arena.entries.is_empty())
            .map(|(position, (arena, (name, options)))| (position, name, options, arena))
            .collect();
        // Stable: the block index first, the history column families after it in order.
        jobs.sort_by_key(|(position, ..)| *position != INDEX_ARENA);
        let write = |(_, name, options, arena): BulkJob| -> Result<StagedFiles, StoreError> {
            let (paths, bytes) = arena.write_files(dir, batch_id, name, &options)?;
            Ok(StagedFiles { name, paths, bytes })
        };
        match bulk_write_pool() {
            Some(pool) => pool.install(|| jobs.into_par_iter().map(write).collect()),
            None => jobs.into_iter().map(write).collect(),
        }
    }
}

/// One column family's staged entries to write: its arena's position, its name, the options
/// it was opened with, and the entries.
type BulkJob = (usize, &'static str, Options, Arena);

/// Threads of the bulk write pool, each sorting and writing one column family at a time.
const BULK_WRITE_THREADS: usize = 4;

/// The pool bulk writes sort and write their column families on, built once and kept for the
/// process: a bulk write runs beside block execution, and on the global pool it would take the
/// threads execution's warmers run on. `None` when it cannot be built, and the column
/// families are written one after the other.
fn bulk_write_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: std::sync::OnceLock<Option<rayon::ThreadPool>> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(BULK_WRITE_THREADS)
            .thread_name(|i| format!("archive-bulk-{i}"))
            .build()
            .inspect_err(|error| {
                warn!("archive bulk write pool not created, writing files in order: {error}")
            })
            .ok()
    })
    .as_ref()
}

/// The directory bulk writes of the archive at `archive_dir` stage their SST files in.
pub(crate) fn ingest_dir(archive_dir: &Path) -> PathBuf {
    archive_dir.join(INGEST_DIR)
}

/// Removes `dir` and everything in it, if it exists.
pub(crate) fn remove_dir(dir: &Path) -> Result<(), StoreError> {
    match fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(StoreError::Custom(format!(
            "cannot remove {}: {error}",
            dir.display()
        ))),
    }
}

/// Empties `dir`, creating it when missing.
pub(crate) fn reset_dir(dir: &Path) -> Result<(), StoreError> {
    remove_dir(dir)?;
    fs::create_dir_all(dir)
        .map_err(|error| StoreError::Custom(format!("cannot create {}: {error}", dir.display())))
}

/// How bulk writes ingest their files: moved into the archive rather than copied, under a
/// sequence number newer than every write before, flushing whatever memtable they overlap,
/// and invisible to snapshots taken before.
pub(crate) fn ingest_options() -> IngestExternalFileOptions {
    let mut options = IngestExternalFileOptions::default();
    options.set_move_files(true);
    options.set_snapshot_consistency(true);
    options.set_allow_global_seqno(true);
    options.set_allow_blocking_flush(true);
    options
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An arena of `entries` entries over `distinct` keys of 40 bytes, starting with
    /// `common`, each key staged several times with a value naming when it was staged.
    fn arena(entries: usize, distinct: u64, common: &[u8]) -> Arena {
        let mut arena = Arena::default();
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        for staged in 0..entries {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let id = state % distinct;
            let mut key = common.to_vec();
            key.extend_from_slice(&id.wrapping_mul(0xD6E8_FEB8_6659_FD93).to_be_bytes());
            key.resize(40, 0x5A);
            arena
                .put(&key, &u64::try_from(staged).unwrap().to_be_bytes())
                .unwrap();
        }
        arena
    }

    /// The entries of `arena` as (key, value, position staged) in their order.
    fn contents(arena: &Arena) -> Vec<(Vec<u8>, Vec<u8>, usize)> {
        arena
            .entries
            .iter()
            .map(|entry| {
                (
                    key_of(&arena.bytes, entry).to_vec(),
                    value_of(&arena.bytes, entry).to_vec(),
                    entry.start,
                )
            })
            .collect()
    }

    #[test]
    fn bucket_sort_matches_one_sort_and_keeps_the_last_entry_of_each_key() {
        // Keys spread over every prefix, and keys sharing their first three bytes, which
        // only the lower bits of the prefix tell apart.
        for common in [&[][..], &[0x00, 0x00, 0x01][..]] {
            let mut one = arena(160_000, 60_000, common);
            let mut buckets = arena(160_000, 60_000, common);
            assert!(bucket_shift(&buckets.entries).is_some());
            sort_and_dedup(&one.bytes, &mut one.entries);
            sort_in_buckets(&buckets.bytes, &mut buckets.entries);
            let sorted = contents(&one);
            assert_eq!(contents(&buckets), sorted, "keys after {common:?}");

            // Sorted, each key once, with the value staged last for it.
            assert!(sorted.windows(2).all(|pair| pair[0].0 < pair[1].0));
            let mut last: std::collections::HashMap<Vec<u8>, Vec<u8>> =
                std::collections::HashMap::new();
            let unsorted = arena(160_000, 60_000, common);
            for entry in &unsorted.entries {
                last.insert(
                    key_of(&unsorted.bytes, entry).to_vec(),
                    value_of(&unsorted.bytes, entry).to_vec(),
                );
            }
            assert_eq!(sorted.len(), last.len());
            assert!(
                sorted.len() < 160_000,
                "the arena staged keys more than once"
            );
            for (key, value, _) in &sorted {
                assert_eq!(last.get(key), Some(value));
            }
        }

        // Every prefix the same: one sort, as without buckets.
        let mut same = Arena::default();
        for staged in 0..200u64 {
            let mut key = vec![0x11; 8];
            key.extend_from_slice(&(staged % 50).to_be_bytes());
            same.put(&key, &staged.to_be_bytes()).unwrap();
        }
        assert!(bucket_shift(&same.entries).is_none());
        let mut reference = Arena {
            bytes: same.bytes.clone(),
            entries: same.entries.clone(),
        };
        sort_in_buckets(&same.bytes, &mut same.entries);
        sort_and_dedup(&reference.bytes, &mut reference.entries);
        assert_eq!(contents(&same), contents(&reference));
        assert_eq!(same.entries.len(), 50);
    }
}
