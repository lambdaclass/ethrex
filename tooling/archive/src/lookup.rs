//! Reading a key's value as of an archived block.

use std::{
    sync::{Arc, Mutex, TryLockError},
    time::Instant,
};

use ethrex_common::{H256, types::BlockNumber};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::decode::RLPDecode;
use ethrex_storage::{
    api::{
        StorageReadView,
        tables::{
            ACCOUNT_FLATKEYVALUE, ACCOUNT_TRIE_NODES, STORAGE_FLATKEYVALUE, STORAGE_TRIE_NODES,
        },
    },
    error::StoreError,
};
use ethrex_trie::{EMPTY_TRIE_HASH, Node};
use rocksdb::{DBRawIterator, ReadOptions};

use crate::{
    index::HistoryCf,
    keys::{HistorySchema, MAX_HISTORY_KEY_LEN, decode_history_value_for},
    metrics,
    snapshot::{ArchiveSnapshot, SnapshotIterator},
    sparse::sparse_io_pool,
    store::{history_cf_name, rocksdb_error},
};

/// Fewest keys a thread outside every Rayon pool reads from the snapshot in one batch, on
/// [`sparse_io_pool`]; fewer are read one at a time on the thread itself (see
/// [`HistoryReader::read_live_many`]).
const LIVE_BATCH_MIN_KEYS: usize = 4;

/// The main store's column family a history column family records.
pub fn live_table(cf: HistoryCf) -> &'static str {
    match cf {
        HistoryCf::AccountFlat => ACCOUNT_FLATKEYVALUE,
        HistoryCf::StorageFlat => STORAGE_FLATKEYVALUE,
        HistoryCf::AccountTrie => ACCOUNT_TRIE_NODES,
        HistoryCf::StorageTrie => STORAGE_TRIE_NODES,
    }
}

/// Read options of every history read: each seek confined to the prefix of its key (see
/// [`HistoryReader::lookup`]).
fn history_read_options() -> ReadOptions {
    let mut options = ReadOptions::default();
    options.set_prefix_same_as_start(true);
    options
}

/// Iterators over the history column families, kept across the reads of one trie (see
/// [`HistoryReader::lookup_cached`]), each opened on the first read of its column family: a
/// trie reads one node per call, and would otherwise create an iterator per node. A kept
/// iterator pins the files it reads, so whatever keeps these must not outlive the request it
/// serves.
#[derive(Default)]
pub(crate) struct HistoryCursors {
    account_flat: Mutex<Option<SnapshotIterator>>,
    storage_flat: Mutex<Option<SnapshotIterator>>,
    account_trie: Mutex<Option<SnapshotIterator>>,
    storage_trie: Mutex<Option<SnapshotIterator>>,
}

impl HistoryCursors {
    fn of(&self, cf: HistoryCf) -> &Mutex<Option<SnapshotIterator>> {
        match cf {
            HistoryCf::AccountFlat => &self.account_flat,
            HistoryCf::StorageFlat => &self.storage_flat,
            HistoryCf::AccountTrie => &self.account_trie,
            HistoryCf::StorageTrie => &self.storage_trie,
        }
    }

    /// How many iterators are kept.
    #[cfg(test)]
    pub(crate) fn kept(&self) -> usize {
        [
            &self.account_flat,
            &self.storage_flat,
            &self.account_trie,
            &self.storage_trie,
        ]
        .into_iter()
        .filter(|cursor| {
            cursor
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
        })
        .count()
    }
}

/// The position of a key among those asked for, and its value, `None` when it holds none.
pub type ChangedKey = (usize, Option<Vec<u8>>);

/// Everything a read of one archived block needs: a pinned version of the archive, the
/// block, and a snapshot of the main database with the disk edge read through it.
#[derive(Clone)]
pub struct HistoryReader {
    pub(crate) archive: Arc<ArchiveSnapshot>,
    /// How the archive lays its history keys out.
    pub(crate) schema: HistorySchema,
    pub(crate) target_block: BlockNumber,
    pub(crate) disk_edge_block: BlockNumber,
    pub(crate) live_snapshot: Arc<dyn StorageReadView>,
}

impl HistoryReader {
    /// The value `on_disk_key` held in `cf` as of the end of the target block, or `None` if
    /// it did not exist then.
    ///
    /// The first change to the key after the target block, if any up to the disk edge,
    /// recorded the value the key held before it, which is the value as of the target block.
    /// Without such a change the key has kept its value since, so the snapshot (the state at
    /// the disk edge) holds it.
    ///
    /// One seek, confined to the key's own entries by the column family's prefix extractor
    /// (whose Bloom filter skips keys that never changed without touching their data
    /// blocks): history keys order a key's entries by block, so seeking to the key's entry
    /// at `target + 1` lands on that first change. A change found above the disk edge
    /// belongs to a commit the main database has not made, and is ignored. In a layout that
    /// keys no block past the target (see [`HistorySchema::max_block`]), no change follows
    /// it, and the snapshot holds the key's value.
    pub fn lookup(&self, cf: HistoryCf, on_disk_key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let started = Instant::now();
        let value = self.find(cf, on_disk_key);
        metrics::record_read(cf, started.elapsed());
        value
    }

    /// [`Self::lookup`] of every key of `keys`, in order, each encoded to its on-disk key by
    /// `encode_key`: the same values, read through one iterator of the archive rather than
    /// one per key, in any order.
    ///
    /// Each seek is confined to its own key's entries, as in [`Self::lookup`]: an iterator
    /// bound to the prefix of its seek takes the prefix of every seek anew. The keys without
    /// a change after the target block up to the disk edge are read from the snapshot once
    /// the iterator is released.
    pub fn lookup_many<K, F>(
        &self,
        cf: HistoryCf,
        keys: &[K],
        encode_key: F,
    ) -> Result<Vec<Option<Vec<u8>>>, StoreError>
    where
        F: Fn(&K) -> Vec<u8>,
    {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let started = Instant::now();
        let values = self.find_many(cf, keys, encode_key);
        // One clock reading per batch: every read of it counts, with the batch's mean time.
        let per_key = started.elapsed() / u32::try_from(keys.len()).unwrap_or(u32::MAX);
        for _ in keys {
            metrics::record_read(cf, per_key);
        }
        values
    }

    /// Of `keys`, each encoded to its on-disk key by `encode_key`, those whose value in `cf`
    /// changed between the target block and block `checkpoint`, each with its value as of the
    /// target block (`None` for a key that did not exist then; an empty value reads as
    /// missing), by position in `keys`, in order. A key left out holds the same value at both
    /// blocks, as [`Self::lookup`] reads them; nothing changed when the two are one block.
    ///
    /// A change between the two is an entry of the key at a block in `(low, high]`, `low` and
    /// `high` the lower and the higher block, up to the disk edge: a change above the edge
    /// belongs to a commit the main database has not made, so reads at both blocks take the
    /// snapshot's value alike. Every key is read through one iterator of the archive:
    ///
    /// - Target block below `checkpoint`: one seek to the key's first entry after the target.
    ///   When there is one up to the higher block, it recorded the value the key held before
    ///   it, which is the value as of the target, and the snapshot is never read.
    /// - Target block above `checkpoint`: one seek to the key's first entry after
    ///   `checkpoint`. When there is one up to the target, a second seek on the same iterator
    ///   finds the value as of the target as [`Self::lookup`] does, and the keys without a
    ///   change after the target up to the disk edge are read from the snapshot in one batch
    ///   once the iterator is released.
    pub fn lookup_changed_between<K, F>(
        &self,
        cf: HistoryCf,
        checkpoint: BlockNumber,
        keys: &[K],
        encode_key: F,
    ) -> Result<Vec<ChangedKey>, StoreError>
    where
        F: Fn(&K) -> Vec<u8>,
    {
        if keys.is_empty() || self.target_block == checkpoint {
            return Ok(Vec::new());
        }
        let started = Instant::now();
        let changed = self.find_changed_between(cf, checkpoint, keys, encode_key);
        // One clock reading per batch, as in `lookup_many`.
        let per_key = started.elapsed() / u32::try_from(keys.len()).unwrap_or(u32::MAX);
        for _ in keys {
            metrics::record_read(cf, per_key);
        }
        changed
    }

    /// [`Self::lookup`] through `cursors`' iterator over `cf`, opened on the first such read
    /// and kept for the next ones, rather than an iterator of its own: the same value. A read
    /// that finds that iterator in use on another thread takes one of its own instead of
    /// waiting, and a read that cannot find a change in the archive opens none.
    pub(crate) fn lookup_cached(
        &self,
        cf: HistoryCf,
        on_disk_key: &[u8],
        cursors: &HistoryCursors,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let started = Instant::now();
        let value = self.find_cached(cf, on_disk_key, cursors);
        metrics::record_read(cf, started.elapsed());
        value
    }

    /// Whether a read can find a change after the target block in the archive: the target
    /// is below the disk edge, and the layout keys blocks past it.
    fn reads_history(&self) -> bool {
        self.target_block < self.disk_edge_block && self.target_block < self.schema.max_block()
    }

    /// The value the snapshot holds for `on_disk_key` in `cf`'s table; an empty one reads as
    /// missing.
    fn read_live(&self, cf: HistoryCf, on_disk_key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self
            .live_snapshot
            .get(live_table(cf), on_disk_key)?
            .filter(|value| !value.is_empty()))
    }

    /// What the snapshot holds for each of `keys` in `cf`'s table, in order; an empty value
    /// reads as missing.
    ///
    /// One batched read, whose disk reads overlap, and only from a thread of a fixed pool: a
    /// backend may keep an I/O ring for every thread that reads this way (see
    /// [`StorageReadView::multi_get_async`]), and a caller outside every Rayon pool may be
    /// one of many short-lived threads. Such a caller hands the batch to
    /// [`sparse_io_pool`], or reads fewer than [`LIVE_BATCH_MIN_KEYS`] keys one at a time.
    fn read_live_many(
        &self,
        cf: HistoryCf,
        keys: &[&[u8]],
    ) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let read = || self.live_snapshot.multi_get(live_table(cf), keys);
        let values = if rayon::current_thread_index().is_some() {
            read()
        } else if let Some(pool) = (keys.len() >= LIVE_BATCH_MIN_KEYS)
            .then(sparse_io_pool)
            .flatten()
        {
            pool.install(read)
        } else {
            return keys.iter().map(|key| self.read_live(cf, key)).collect();
        };
        if values.len() != keys.len() {
            return Err(StoreError::Custom(format!(
                "a batched read of {} keys of {cf:?}'s table gave {} values",
                keys.len(),
                values.len()
            )));
        }
        values
            .into_iter()
            .map(|value| Ok(value?.filter(|value| !value.is_empty())))
            .collect()
    }

    /// Sets each value of `values` that `misses` names, by its position and on-disk key in
    /// `cf`, to what the snapshot holds for it, read in one batch (see
    /// [`Self::read_live_many`]).
    fn fill_from_live(
        &self,
        cf: HistoryCf,
        values: &mut [Option<Vec<u8>>],
        misses: &[(usize, Vec<u8>)],
    ) -> Result<(), StoreError> {
        let keys: Vec<&[u8]> = misses.iter().map(|(_, key)| key.as_slice()).collect();
        for ((position, _), value) in misses.iter().zip(self.read_live_many(cf, &keys)?) {
            let slot = values.get_mut(*position).ok_or_else(|| {
                StoreError::Custom(format!(
                    "no value at position {position} of a batched read of {cf:?}"
                ))
            })?;
            *slot = value;
        }
        Ok(())
    }

    /// Seeks `iterator` (over `cf`'s history, bound to the prefix of its seek) to the first
    /// entry of `on_disk_key` after block `after`, which must be below the layout's highest
    /// block, and returns the block that wrote it, the iterator left on it (see
    /// [`entry_value`]). `None` when the key has no entry after `after`.
    fn seek_first_entry_after(
        &self,
        cf: HistoryCf,
        iterator: &mut DBRawIterator<'_>,
        on_disk_key: &[u8],
        after: BlockNumber,
    ) -> Result<Option<BlockNumber>, StoreError> {
        let mut seek = [0u8; MAX_HISTORY_KEY_LEN];
        let len = self
            .schema
            .write_key(cf, &mut seek, on_disk_key, after.saturating_add(1))?;
        let seek = &seek[..len];
        // Every entry of `on_disk_key` starts with this, and no entry of another key does.
        let (identity, _) = self.schema.split_key(cf, seek).ok_or_else(|| {
            StoreError::Custom(format!("archive history key of {cf:?} is malformed"))
        })?;
        iterator.seek(seek);
        if !iterator.valid() {
            // A seek clears the error of the one before it: a failed read is caught here,
            // never taken for a key without history.
            iterator.status().map_err(rocksdb_error)?;
            return Ok(None);
        }
        let Some(key) = iterator.key() else {
            return Ok(None);
        };
        // Within the prefix every key is one of `on_disk_key`'s entries: no entry of another
        // on-disk key starts with its identity (see `crate::keys`). Anything else is
        // corruption, never a reason to fall back to the snapshot.
        match self.schema.split_key(cf, key) {
            Some((found, block)) if found == identity && block > after => Ok(Some(block)),
            _ => Err(StoreError::Custom(format!(
                "archive history key out of place while reading block {after}"
            ))),
        }
    }

    /// The first change of `on_disk_key` in `cf` after the target block, found with
    /// `iterator` (over `cf`'s history, bound to the prefix of its seek): the value it
    /// recorded, `None` inside for a key it created. `None` when no change follows the
    /// target up to the disk edge, so the snapshot holds the key's value.
    fn first_change_after_target(
        &self,
        cf: HistoryCf,
        iterator: &mut DBRawIterator<'_>,
        on_disk_key: &[u8],
    ) -> Result<Option<Option<Vec<u8>>>, StoreError> {
        match self.seek_first_entry_after(cf, iterator, on_disk_key, self.target_block)? {
            Some(block) if block <= self.disk_edge_block => Ok(Some(entry_value(cf, iterator)?)),
            _ => Ok(None),
        }
    }

    /// [`Self::lookup`] without the metrics.
    fn find(&self, cf: HistoryCf, on_disk_key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        if self.reads_history() {
            let mut found: Option<Option<Vec<u8>>> = None;
            let cf_name = history_cf_name(cf);
            self.archive
                .for_each_db_after(self.target_block, self.disk_edge_block, |db| {
                    let hit = db.with_iterator(cf_name, history_read_options(), |iterator| {
                        self.first_change_after_target(cf, iterator, on_disk_key)
                    })?;
                    if let Some(value) = hit {
                        found = Some(value);
                        return Ok(false);
                    }
                    Ok(true)
                })?;
            if let Some(value) = found {
                return Ok(value);
            }
        }
        self.read_live(cf, on_disk_key)
    }

    /// [`Self::lookup_cached`] without the metrics.
    fn find_cached(
        &self,
        cf: HistoryCf,
        on_disk_key: &[u8],
        cursors: &HistoryCursors,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        if !self.reads_history() {
            return self.read_live(cf, on_disk_key);
        }
        if self.archive.has_segments() {
            return self.find(cf, on_disk_key);
        }
        let found = match cursors.of(cf).try_lock() {
            Ok(mut cursor) => self.first_change_through(cf, on_disk_key, &mut cursor)?,
            // Every read seeks anew, so a panic between two reads left nothing half done.
            Err(TryLockError::Poisoned(poisoned)) => {
                self.first_change_through(cf, on_disk_key, &mut poisoned.into_inner())?
            }
            Err(TryLockError::WouldBlock) => return self.find(cf, on_disk_key),
        };
        match found {
            Some(value) => Ok(value),
            None => self.read_live(cf, on_disk_key),
        }
    }

    /// [`Self::first_change_after_target`] through the kept iterator `cursor`, opened first
    /// over `cf`'s history in this reader's version of the archive when there is none, or
    /// when the one kept reads another version. An iterator that failed a read is dropped,
    /// and the next read opens another.
    fn first_change_through(
        &self,
        cf: HistoryCf,
        on_disk_key: &[u8],
        cursor: &mut Option<SnapshotIterator>,
    ) -> Result<Option<Option<Vec<u8>>>, StoreError> {
        let mut iterator = match cursor.take() {
            Some(iterator) if iterator.reads(&self.archive) => iterator,
            _ => SnapshotIterator::new(&self.archive, history_cf_name(cf), history_read_options())?,
        };
        let found =
            iterator.read(|iterator| self.first_change_after_target(cf, iterator, on_disk_key))?;
        *cursor = Some(iterator);
        Ok(found)
    }

    /// [`Self::lookup_many`] without the metrics.
    fn find_many<K>(
        &self,
        cf: HistoryCf,
        keys: &[K],
        encode_key: impl Fn(&K) -> Vec<u8>,
    ) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        let mut values: Vec<Option<Vec<u8>>> = vec![None; keys.len()];
        // The keys without a change after the target block up to the disk edge, by position:
        // the snapshot holds their values. Every key, when no read can find a change (see
        // `reads_history`).
        let mut misses: Vec<(usize, Vec<u8>)> = keys
            .iter()
            .enumerate()
            .map(|(position, key)| (position, encode_key(key)))
            .collect();
        if self.reads_history() {
            let cf_name = history_cf_name(cf);
            self.archive
                .for_each_db_after(self.target_block, self.disk_edge_block, |db| {
                    if misses.is_empty() {
                        return Ok(false);
                    }
                    let mut next_misses = Vec::new();
                    db.with_iterator(cf_name, history_read_options(), |iterator| {
                        for (position, on_disk_key) in misses.drain(..) {
                            match self.first_change_after_target(cf, iterator, &on_disk_key)? {
                                Some(value) => values[position] = value,
                                None => next_misses.push((position, on_disk_key)),
                            }
                        }
                        Ok(())
                    })?;
                    misses = next_misses;
                    Ok(!misses.is_empty())
                })?;
        }
        self.fill_from_live(cf, &mut values, &misses)?;
        Ok(values)
    }

    /// [`Self::lookup_changed_between`] without the metrics.
    fn find_changed_between<K>(
        &self,
        cf: HistoryCf,
        checkpoint: BlockNumber,
        keys: &[K],
        encode_key: impl Fn(&K) -> Vec<u8>,
    ) -> Result<Vec<ChangedKey>, StoreError> {
        let block = self.target_block;
        let low = block.min(checkpoint);
        // No read sees a change above the disk edge, and a layout keys none past its highest
        // block: with nothing after `low` up to there, every read of both blocks agrees.
        let high = block.max(checkpoint).min(self.disk_edge_block);
        if low >= high || low >= self.schema.max_block() {
            return Ok(Vec::new());
        }
        let backward = block < checkpoint;
        let reads_history = self.reads_history();
        let cf_name = history_cf_name(cf);

        let encoded: Vec<(usize, Vec<u8>)> = keys
            .iter()
            .enumerate()
            .map(|(position, key)| (position, encode_key(key)))
            .collect();

        // Find all keys that changed in `(low, high]` across all chronologically ordered segments.
        let mut remaining_check = encoded;
        // Each with its on-disk key and, reading backward, the value its first change holds.
        type FoundChange = (usize, Vec<u8>, Option<Option<Vec<u8>>>);
        let mut changed: Vec<FoundChange> = Vec::new();
        self.archive.for_each_db_after(low, high, |db| {
            if remaining_check.is_empty() {
                return Ok(false);
            }
            let mut next_check = Vec::new();
            db.with_iterator(cf_name, history_read_options(), |iterator| {
                for (position, on_disk_key) in remaining_check.drain(..) {
                    match self.seek_first_entry_after(cf, iterator, &on_disk_key, low)? {
                        Some(changed_at) if changed_at <= high => {
                            let val = if backward {
                                // First change after target block (<= disk_edge): holds target value.
                                Some(entry_value(cf, iterator)?)
                            } else {
                                None
                            };
                            changed.push((position, on_disk_key, val));
                        }
                        _ => next_check.push((position, on_disk_key)),
                    }
                }
                Ok(())
            })?;
            remaining_check = next_check;
            Ok(!remaining_check.is_empty())
        })?;
        // Preserve ascending input-position order regardless of which segment detected the change.
        changed.sort_unstable_by_key(|(position, _, _)| *position);

        let mut positions: Vec<usize> = Vec::with_capacity(changed.len());
        let mut values: Vec<Option<Vec<u8>>> = Vec::with_capacity(changed.len());
        let mut misses: Vec<(usize, Vec<u8>)> = Vec::new();
        for (position, on_disk_key, maybe_val) in changed {
            positions.push(position);
            if let Some(val) = maybe_val {
                values.push(val);
            } else {
                misses.push((values.len(), on_disk_key));
                values.push(None);
            }
        }
        if !backward && reads_history && !misses.is_empty() {
            self.archive
                .for_each_db_after(self.target_block, self.disk_edge_block, |db| {
                    if misses.is_empty() {
                        return Ok(false);
                    }
                    let mut next_misses = Vec::new();
                    db.with_iterator(cf_name, history_read_options(), |iterator| {
                        for (val_idx, on_disk_key) in misses.drain(..) {
                            match self.first_change_after_target(cf, iterator, &on_disk_key)? {
                                Some(val) => values[val_idx] = val,
                                None => next_misses.push((val_idx, on_disk_key)),
                            }
                        }
                        Ok(())
                    })?;
                    misses = next_misses;
                    Ok(!misses.is_empty())
                })?;
        }
        self.fill_from_live(cf, &mut values, &misses)?;
        Ok(positions
            .into_iter()
            .zip(
                values
                    .into_iter()
                    .map(|value| value.filter(|value| !value.is_empty())),
            )
            .collect())
    }
}

/// The value the history entry of `cf` that `iterator` is on recorded: the value its key held
/// before the block that wrote it, `None` for a key that block created.
fn entry_value(cf: HistoryCf, iterator: &DBRawIterator<'_>) -> Result<Option<Vec<u8>>, StoreError> {
    let value = iterator
        .value()
        .ok_or_else(|| StoreError::Custom("archive history entry without a value".to_string()))?;
    decode_history_value_for(cf, value)
}

/// The state root of the on-disk state in `live_snapshot`.
pub fn live_state_root(live_snapshot: &dyn StorageReadView) -> Result<H256, StoreError> {
    if let Some(root) = live_snapshot.state_root() {
        return Ok(root);
    }
    match live_snapshot.get(ACCOUNT_TRIE_NODES, &[])? {
        None => Ok(EMPTY_TRIE_HASH),
        Some(root) => Ok(Node::decode(&root)?
            .compute_hash(&NativeCrypto)
            .finalize(&NativeCrypto)),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use ethrex_storage::{
        api::StorageBackend,
        archive::{ArchiveBackend, ArchiveCommitLayer},
        backend::in_memory::InMemoryBackend,
    };

    use super::*;
    use crate::{
        ArchiveMode,
        store::RocksDbArchiveStore,
        view::{account_leaf_key, hashed_storage_leaf_key},
    };

    /// The changes to one flat key: per block that changed it, the value the key held before
    /// the block, `None` when the block created it.
    pub(crate) type KeyHistory = Vec<(BlockNumber, Option<Vec<u8>>)>;

    /// [`archive_reader_of`] with every change and every value of the main database in `cf`.
    pub(crate) fn archive_reader(
        dir: &tempfile::TempDir,
        schema: HistorySchema,
        cf: HistoryCf,
        highest: BlockNumber,
        history: &[(Vec<u8>, KeyHistory)],
        live: &[(Vec<u8>, Vec<u8>)],
    ) -> (RocksDbArchiveStore, HistoryReader) {
        let history: Vec<(HistoryCf, Vec<u8>, KeyHistory)> = history
            .iter()
            .map(|(key, changes)| (cf, key.clone(), changes.clone()))
            .collect();
        let live: Vec<(HistoryCf, Vec<u8>, Vec<u8>)> = live
            .iter()
            .map(|(key, value)| (cf, key.clone(), value.clone()))
            .collect();
        archive_reader_of(dir, schema, highest, &history, &live)
    }

    /// An archive in layout `schema` of blocks `1..=highest`, each committed on a disk one
    /// block behind it, whose changes are `history` (on-disk keys of a column family, with
    /// their changes), and a reader on it of block `highest` at disk edge `highest`, over a
    /// main database holding `live` (values of on-disk keys, in the tables the column families
    /// record). Neither names the account trie's root, which the reader checks.
    pub(crate) fn archive_reader_of(
        dir: &tempfile::TempDir,
        schema: HistorySchema,
        highest: BlockNumber,
        history: &[(HistoryCf, Vec<u8>, KeyHistory)],
        live: &[(HistoryCf, Vec<u8>, Vec<u8>)],
    ) -> (RocksDbArchiveStore, HistoryReader) {
        let store = RocksDbArchiveStore::open_with_schema(
            dir.path().join("archive"),
            ArchiveMode::Full,
            8 * 1024 * 1024,
            None,
            schema,
        )
        .expect("open archive");
        for n in 1..=highest {
            // Block `n`'s changes in `cf`, in key order.
            let diff = |cf: HistoryCf| {
                let mut diff: Vec<(Vec<u8>, Option<Vec<u8>>)> = history
                    .iter()
                    .filter(|(key_cf, _, _)| *key_cf == cf)
                    .flat_map(|(_, key, changes)| {
                        changes
                            .iter()
                            .filter(move |(block, _)| *block == n)
                            .map(move |(_, before)| (key.clone(), before.clone()))
                    })
                    .collect();
                diff.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
                diff
            };
            let layer = ArchiveCommitLayer {
                block_number: n,
                block_hash: H256::from_low_u64_be(n),
                parent_state_root: H256::from_low_u64_be(0x5000 + n),
                account_trie_diff: diff(HistoryCf::AccountTrie),
                storage_trie_diff: diff(HistoryCf::StorageTrie),
                account_flat_diff: diff(HistoryCf::AccountFlat),
                storage_flat_diff: diff(HistoryCf::StorageFlat),
            };
            store
                .on_before_commit(None, &[layer], Some(n - 1), None)
                .unwrap_or_else(|error| panic!("archive block {n}: {error}"));
        }
        let main = InMemoryBackend::open().expect("in-memory backend");
        let mut write = main.begin_write().expect("write the main database");
        for (cf, key, value) in live {
            write
                .put(live_table(*cf), key, value)
                .expect("write a value to the main database");
        }
        write.commit().expect("commit the main database");
        let live = main.begin_read().expect("read the main database");
        let reader = store
            .open_reader(highest, EMPTY_TRIE_HASH, highest, None, live)
            .expect("open a reader")
            .expect("the archive serves its highest block");
        (store, reader)
    }

    /// The flat key of `cf` that `id` names: an account's, or a slot's of one account.
    fn flat_key(cf: HistoryCf, id: &H256) -> Vec<u8> {
        match cf {
            HistoryCf::AccountFlat => account_leaf_key(*id),
            _ => hashed_storage_leaf_key(H256::repeat_byte(0x5a), *id),
        }
    }

    /// A key of an archive of blocks 1 to 8.
    struct Case {
        id: H256,
        changes: KeyHistory,
        /// Its value in the main database.
        live: Option<Vec<u8>>,
        /// Its value as of block 3, read with the disk edge at block 6.
        at_block_3: Option<Vec<u8>>,
    }

    /// Keys in the order of their ids, each read right after the one before it.
    fn cases() -> Vec<Case> {
        let case = |id, changes, live, at_block_3| Case {
            id: H256::from_low_u64_be(id),
            changes,
            live,
            at_block_3,
        };
        vec![
            // Not changed after block 3: the main database's value.
            case(
                1,
                vec![(2, Some(vec![0xc2]))],
                Some(vec![0xcf]),
                Some(vec![0xcf]),
            ),
            // Changed after block 3: the value its first change there replaced.
            case(
                2,
                vec![
                    (2, Some(vec![0xa2])),
                    (5, Some(vec![0xa5])),
                    (7, Some(vec![0xa7])),
                ],
                Some(vec![0xaf]),
                Some(vec![0xa5]),
            ),
            // Created after block 3, read right after another key's change: absent, whatever
            // the main database holds.
            case(
                3,
                vec![(4, None), (6, Some(vec![0xb6]))],
                Some(vec![0xbf]),
                None,
            ),
            // In neither.
            case(4, Vec::new(), None, None),
            // Changed after block 3, read right after a key in neither.
            case(
                5,
                vec![(6, Some(vec![0xe6]))],
                Some(vec![0xef]),
                Some(vec![0xe6]),
            ),
            // Changed only above the disk edge: the main database's value.
            case(
                6,
                vec![(8, Some(vec![0xd8]))],
                Some(vec![0xdf]),
                Some(vec![0xdf]),
            ),
            // Created after block 3, read right after a read of the main database.
            case(7, vec![(5, None)], Some(vec![0x7f]), None),
            // Empty in the main database: absent.
            case(8, Vec::new(), Some(Vec::new()), None),
        ]
    }

    /// A batched read SHALL give, key by key and in order, exactly what a read of each key
    /// gives, in both layouts, for accounts and slots, before and after compaction, as of
    /// every block with the disk edge at or below the highest one: a change after the block
    /// gives the value it replaced, a creation after it gives nothing (never the main
    /// database's value), a key with no change up to the disk edge gives the main database's
    /// value, and a key in neither gives nothing. Keys in another order SHALL read alike, and
    /// no keys SHALL read as nothing.
    #[test]
    fn batched_reads_match_reads_of_each_key() {
        let at = |reader: &HistoryReader, target_block, disk_edge_block| HistoryReader {
            target_block,
            disk_edge_block,
            ..reader.clone()
        };
        for schema in [HistorySchema::V1, HistorySchema::V2] {
            for cf in [HistoryCf::AccountFlat, HistoryCf::StorageFlat] {
                let cases = cases();
                let history: Vec<(Vec<u8>, KeyHistory)> = cases
                    .iter()
                    .map(|case| (flat_key(cf, &case.id), case.changes.clone()))
                    .collect();
                let live: Vec<(Vec<u8>, Vec<u8>)> = cases
                    .iter()
                    .filter_map(|case| Some((flat_key(cf, &case.id), case.live.clone()?)))
                    .collect();
                let ids: Vec<H256> = cases.iter().map(|case| case.id).collect();
                let expected: Vec<Option<Vec<u8>>> =
                    cases.iter().map(|case| case.at_block_3.clone()).collect();
                let batched = |reader: &HistoryReader, ids: &[H256]| {
                    reader
                        .lookup_many(cf, ids, |id| flat_key(cf, id))
                        .expect("batched read")
                };
                let each = |reader: &HistoryReader, ids: &[H256]| {
                    ids.iter()
                        .map(|id| reader.lookup(cf, &flat_key(cf, id)).expect("read"))
                        .collect::<Vec<_>>()
                };

                let dir = tempfile::tempdir().expect("temp dir");
                let (store, mut reader) = archive_reader(&dir, schema, cf, 8, &history, &live);
                for compacted in [false, true] {
                    if compacted {
                        store.flush_and_compact().expect("flush and compact");
                        reader = store
                            .open_reader(8, EMPTY_TRIE_HASH, 8, None, reader.live_snapshot.clone())
                            .expect("open a reader")
                            .expect("the archive serves its highest block");
                    }
                    let context = format!("{schema:?} {cf:?} compacted {compacted}");
                    let at_block_3 = at(&reader, 3, 6);
                    assert_eq!(batched(&at_block_3, &ids), expected, "{context}");
                    assert_eq!(each(&at_block_3, &ids), expected, "{context}");
                    let reversed: Vec<H256> = ids.iter().rev().copied().collect();
                    let expected_reversed: Vec<Option<Vec<u8>>> =
                        expected.iter().rev().cloned().collect();
                    assert_eq!(
                        batched(&at_block_3, &reversed),
                        expected_reversed,
                        "{context}"
                    );
                    assert!(batched(&at_block_3, &[]).is_empty(), "{context}");
                    for disk_edge_block in [6, 8] {
                        for target_block in 0..=8 {
                            let reader = at(&reader, target_block, disk_edge_block);
                            assert_eq!(
                                batched(&reader, &ids),
                                each(&reader, &ids),
                                "{context} block {target_block} disk edge {disk_edge_block}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// A read through kept iterators SHALL give what a read of its own gives: also while
    /// the iterator's lock is held elsewhere, when it reads through an iterator of its own
    /// and keeps none, and after a panic poisoned that lock, when it keeps the iterator.
    #[test]
    fn kept_iterator_reads_survive_a_held_or_poisoned_lock() {
        let cf = HistoryCf::AccountFlat;
        let cases = cases();
        let history: Vec<(Vec<u8>, KeyHistory)> = cases
            .iter()
            .map(|case| (flat_key(cf, &case.id), case.changes.clone()))
            .collect();
        let live: Vec<(Vec<u8>, Vec<u8>)> = cases
            .iter()
            .filter_map(|case| Some((flat_key(cf, &case.id), case.live.clone()?)))
            .collect();
        let expected: Vec<Option<Vec<u8>>> =
            cases.iter().map(|case| case.at_block_3.clone()).collect();
        let dir = tempfile::tempdir().expect("temp dir");
        let (_store, reader) = archive_reader(&dir, HistorySchema::V2, cf, 8, &history, &live);
        let reader = HistoryReader {
            target_block: 3,
            disk_edge_block: 6,
            ..reader
        };
        let read_all = |cursors: &HistoryCursors| {
            cases
                .iter()
                .map(|case| {
                    reader
                        .lookup_cached(cf, &flat_key(cf, &case.id), cursors)
                        .expect("read")
                })
                .collect::<Vec<_>>()
        };

        let cursors = HistoryCursors::default();
        {
            let _held = cursors.of(cf).lock().expect("an unpoisoned lock");
            assert_eq!(read_all(&cursors), expected);
        }
        assert_eq!(cursors.kept(), 0);

        let poisoner = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let _held = cursors.of(cf).lock();
                    panic!("poison the lock of a kept iterator");
                })
                .join()
        });
        assert!(poisoner.is_err() && cursors.of(cf).is_poisoned());
        assert_eq!(read_all(&cursors), expected);
        assert_eq!(cursors.kept(), 1);
    }

    /// Keys of an archive of blocks 1 to 10: an id, its changes, and its value in the main
    /// database.
    fn changed_between_cases() -> Vec<(u64, KeyHistory, Option<Vec<u8>>)> {
        vec![
            // Changed once, early.
            (1, vec![(1, Some(vec![0x11]))], Some(vec![0x1f])),
            // Changed twice in the middle.
            (
                2,
                vec![(4, Some(vec![0x24])), (7, Some(vec![0x27]))],
                Some(vec![0x2f]),
            ),
            // Created, then changed.
            (3, vec![(3, None), (6, Some(vec![0x36]))], Some(vec![0x3f])),
            // Deleted: absent from the main database.
            (4, vec![(5, Some(vec![0x45]))], None),
            // Changed only at the highest block, above the lower disk edges.
            (5, vec![(10, Some(vec![0x5a]))], Some(vec![0x5f])),
            // Never changed.
            (6, Vec::new(), Some(vec![0x6f])),
            // Changed by every block.
            (
                7,
                (1..=10u8)
                    .map(|block| (u64::from(block), Some(vec![0x70, block])))
                    .collect(),
                Some(vec![0x7f]),
            ),
            // Created and deleted again: absent at both ends of a range around both.
            (8, vec![(4, None), (8, Some(vec![0x88]))], None),
        ]
    }

    /// Reading the keys changed between a block and a checkpoint SHALL give exactly the keys
    /// with an entry at a block between the two, above the lower and up to the higher one and
    /// the disk edge, in order, each with the value a read of it as of the block gives: below
    /// the checkpoint and above it, in both layouts, for accounts and slots, before and after
    /// compaction, on this thread and on a thread of a Rayon pool. Every key it leaves out
    /// SHALL read alike as of both blocks, and one block as both SHALL give no key.
    #[test]
    fn changed_between_reads_only_keys_changed_between_the_blocks() {
        let cases = changed_between_cases();
        let ids: Vec<H256> = cases
            .iter()
            .map(|(id, _, _)| H256::from_low_u64_be(*id))
            .collect();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .expect("start a pool");
        for schema in [HistorySchema::V1, HistorySchema::V2] {
            for cf in [HistoryCf::AccountFlat, HistoryCf::StorageFlat] {
                let history: Vec<(Vec<u8>, KeyHistory)> = cases
                    .iter()
                    .zip(&ids)
                    .map(|((_, changes, _), id)| (flat_key(cf, id), changes.clone()))
                    .collect();
                let live: Vec<(Vec<u8>, Vec<u8>)> = cases
                    .iter()
                    .zip(&ids)
                    .filter_map(|((_, _, live), id)| Some((flat_key(cf, id), live.clone()?)))
                    .collect();
                let dir = tempfile::tempdir().expect("temp dir");
                let (store, mut reader) = archive_reader(&dir, schema, cf, 10, &history, &live);
                for compacted in [false, true] {
                    if compacted {
                        store.flush_and_compact().expect("flush and compact");
                        reader = store
                            .open_reader(
                                10,
                                EMPTY_TRIE_HASH,
                                10,
                                None,
                                reader.live_snapshot.clone(),
                            )
                            .expect("open a reader")
                            .expect("the archive serves its highest block");
                    }
                    for disk_edge_block in [6, 8, 10] {
                        let at = |target_block| HistoryReader {
                            target_block,
                            disk_edge_block,
                            ..reader.clone()
                        };
                        let read = |target_block, id: &H256| {
                            at(target_block)
                                .lookup(cf, &flat_key(cf, id))
                                .expect("read")
                                .filter(|value| !value.is_empty())
                        };
                        for block in 0..=10 {
                            let at_block = at(block);
                            for checkpoint in 0..=10 {
                                let context = format!(
                                    "{schema:?} {cf:?} compacted {compacted} disk edge \
                                     {disk_edge_block} block {block} checkpoint {checkpoint}"
                                );
                                let low = block.min(checkpoint);
                                let high = block.max(checkpoint).min(disk_edge_block);
                                let expected: Vec<(usize, Option<Vec<u8>>)> = cases
                                    .iter()
                                    .zip(&ids)
                                    .enumerate()
                                    .filter(|(_, ((_, changes, _), _))| {
                                        changes.iter().any(|(changed_at, _)| {
                                            low < *changed_at && *changed_at <= high
                                        })
                                    })
                                    .map(|(position, (_, id))| (position, read(block, id)))
                                    .collect();
                                let changed = || {
                                    at_block
                                        .lookup_changed_between(cf, checkpoint, &ids, |id| {
                                            flat_key(cf, id)
                                        })
                                        .expect("read the changed keys")
                                };
                                assert_eq!(changed(), expected, "{context}");
                                assert_eq!(pool.install(changed), expected, "{context} on a pool");
                                if block == checkpoint {
                                    assert!(expected.is_empty(), "{context}");
                                }
                                for (position, id) in ids.iter().enumerate() {
                                    if expected.iter().all(|(kept, _)| *kept != position) {
                                        assert_eq!(
                                            read(block, id),
                                            read(checkpoint, id),
                                            "{context}: key {position} left out"
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
