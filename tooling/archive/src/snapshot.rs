//! A pinned, owned snapshot of the archive database (single-DB or multi-segment).

use std::{mem::ManuallyDrop, sync::Arc};

use ethrex_common::types::BlockNumber;
use ethrex_storage::error::StoreError;
use rocksdb::{DB, DBRawIterator, ReadOptions, Snapshot};

use crate::{
    segments::MountedSegment,
    store::{ARCHIVE_META, LOWEST_BLOCK_KEY, column_family, decode_be8, rocksdb_error},
};

/// One pinned RocksDB snapshot owning its `Arc<DB>` handle so it can live inside views that
/// outlive the call that opened them.
pub(crate) struct SingleDbSnapshot {
    /// Owning raw pointer from `Box::into_raw`, so `snapshot` can borrow the database for
    /// `'static` while the box keeps it at a stable address; reclaimed only in `Drop`.
    db: *mut Arc<DB>,
    /// Released in `Drop` before `db` is reclaimed.
    snapshot: ManuallyDrop<Snapshot<'static>>,
}

// SAFETY: `db` uniquely owns a heap-allocated `Arc<DB>` (which is `Send + Sync`), the
// snapshot only reads through it, and both are released together in `Drop`, snapshot first.
unsafe impl Send for SingleDbSnapshot {}
unsafe impl Sync for SingleDbSnapshot {}

impl SingleDbSnapshot {
    pub(crate) fn new(db: &Arc<DB>) -> Self {
        let db = Box::into_raw(Box::new(db.clone()));
        // SAFETY: `db` stays alive at this stable heap address until `Drop` releases the
        // snapshot first and then reclaims `db` with `Box::from_raw`.
        let snapshot = ManuallyDrop::new(unsafe { &*db }.snapshot());
        Self { db, snapshot }
    }

    fn db(&self) -> &DB {
        // SAFETY: `self.db` stays valid until `Drop`.
        unsafe { &*self.db }
    }

    pub(crate) fn get(&self, cf: &str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let handle = column_family(self.db(), cf)?;
        self.snapshot.get_cf(handle, key).map_err(rocksdb_error)
    }

    pub(crate) fn with_iterator<R>(
        &self,
        cf: &str,
        options: ReadOptions,
        read: impl FnOnce(&mut DBRawIterator<'_>) -> Result<R, StoreError>,
    ) -> Result<R, StoreError> {
        let mut iterator = self.raw_iterator(cf, options)?;
        let result = read(&mut iterator)?;
        iterator.status().map_err(rocksdb_error)?;
        Ok(result)
    }

    /// A raw iterator over column family `cf`. Whoever finds it no longer valid has to check its
    /// status.
    fn raw_iterator(
        &self,
        cf: &str,
        options: ReadOptions,
    ) -> Result<DBRawIterator<'_>, StoreError> {
        let handle = column_family(self.db(), cf)?;
        Ok(self.snapshot.raw_iterator_cf_opt(handle, options))
    }
}

impl Drop for SingleDbSnapshot {
    fn drop(&mut self) {
        // SAFETY: the snapshot borrows `db`, so it is released first; `db` was allocated with
        // `Box::into_raw` in `new` and is reclaimed only here.
        unsafe {
            ManuallyDrop::drop(&mut self.snapshot);
            drop(Box::from_raw(self.db));
        }
    }
}

struct SegmentSnapshotEntry {
    start_block: BlockNumber,
    end_block: BlockNumber,
    snapshot: Arc<SingleDbSnapshot>,
}

/// One version of the archive, pinned when taken: commits, rollbacks and reorgs applied
/// later are invisible through it. Supports both a single monolithic archive DB and N
/// read-only immutable historical segments mounted beneath the writable tip DB.
pub struct ArchiveSnapshot {
    tip: Arc<SingleDbSnapshot>,
    segments: Arc<[SegmentSnapshotEntry]>,
    tip_lowest: Option<BlockNumber>,
}

impl ArchiveSnapshot {
    pub fn new(db: &Arc<DB>) -> Self {
        Self {
            tip: Arc::new(SingleDbSnapshot::new(db)),
            segments: Arc::from([]),
            tip_lowest: None,
        }
    }

    /// Pins a consistent view across mounted read-only historical segments (in ascending block
    /// order) and the writable tip archive database.
    pub fn with_segments(
        tip_db: &Arc<DB>,
        segments: &[MountedSegment],
        tip_lowest: Option<BlockNumber>,
    ) -> Self {
        let tip = Arc::new(SingleDbSnapshot::new(tip_db));
        if segments.is_empty() {
            return Self {
                tip,
                segments: Arc::from([]),
                tip_lowest,
            };
        }
        let entries: Vec<SegmentSnapshotEntry> = segments
            .iter()
            .map(|seg| SegmentSnapshotEntry {
                start_block: seg.start_block,
                end_block: seg.end_block,
                snapshot: Arc::new(SingleDbSnapshot::new(&seg.db)),
            })
            .collect();
        Self {
            tip,
            segments: Arc::from(entries),
            tip_lowest,
        }
    }

    /// Whether read-only historical segments are mounted beneath the writable tip DB.
    #[inline]
    pub fn has_segments(&self) -> bool {
        !self.segments.is_empty()
    }

    /// The lowest archived block covered by this pinned view (across mounted segments + tip).
    pub fn effective_lowest_block(&self) -> Result<Option<BlockNumber>, StoreError> {
        if let Some(first) = self.segments.first() {
            return Ok(Some(first.start_block));
        }
        self.tip
            .get(ARCHIVE_META, LOWEST_BLOCK_KEY)?
            .map(|bytes| decode_be8(&bytes, "lowest block"))
            .transpose()
    }

    /// Reads `key` strictly from the writable tip database.
    pub fn get_tip(&self, cf: &str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.tip.get(cf, key)
    }

    /// Reads `key` from column family `cf` as of this snapshot (tip first, then immutable
    /// segments in reverse chronological order).
    pub fn get(&self, cf: &str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some(v) = self.tip.get(cf, key)? {
            return Ok(Some(v));
        }
        for seg in self.segments.iter().rev() {
            if let Some(v) = seg.snapshot.get(cf, key)? {
                return Ok(Some(v));
            }
        }
        Ok(None)
    }

    /// Reads a block-keyed record for `block` from column family `cf`, routing directly to the
    /// segment(s) covering `block` (preferring the newer segment at an interior seam).
    pub fn get_for_block(
        &self,
        cf: &str,
        block: BlockNumber,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, StoreError> {
        if self.segments.is_empty() {
            return self.tip.get(cf, key);
        }
        if self.tip_lowest.is_none_or(|low| block >= low)
            && let Some(v) = self.tip.get(cf, key)?
        {
            return Ok(Some(v));
        }
        for seg in self.segments.iter().rev() {
            if block >= seg.start_block
                && block <= seg.end_block
                && let Some(v) = seg.snapshot.get(cf, key)?
            {
                return Ok(Some(v));
            }
        }
        Ok(None)
    }

    /// Runs `read` with a raw iterator over column family `cf` of the writable tip snapshot.
    pub fn with_iterator<R>(
        &self,
        cf: &str,
        options: ReadOptions,
        read: impl FnOnce(&mut DBRawIterator<'_>) -> Result<R, StoreError>,
    ) -> Result<R, StoreError> {
        self.tip.with_iterator(cf, options, read)
    }

    /// Every DB snapshot whose block range can contain changes in `(after_block,
    /// disk_edge_block]`, in **strict ascending chronological order** (oldest relevant immutable
    /// segment first, writable tip last).
    fn dbs_after(
        &self,
        after_block: BlockNumber,
        disk_edge_block: BlockNumber,
    ) -> impl Iterator<Item = &SingleDbSnapshot> {
        let segments = self
            .segments
            .iter()
            .filter(move |seg| seg.end_block > after_block && seg.start_block <= disk_edge_block)
            .map(|seg| seg.snapshot.as_ref());
        let tip = self
            .tip_lowest
            .is_none_or(|low| low <= disk_edge_block)
            .then_some(self.tip.as_ref());
        segments.chain(tip)
    }

    /// Visits the DB snapshots [`Self::dbs_after`] gives. Stops early if `visit` returns
    /// `Ok(false)`.
    pub(crate) fn for_each_db_after<F>(
        &self,
        after_block: BlockNumber,
        disk_edge_block: BlockNumber,
        mut visit: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(&SingleDbSnapshot) -> Result<bool, StoreError>,
    {
        for db in self.dbs_after(after_block, disk_edge_block) {
            if !visit(db)? {
                break;
            }
        }
        Ok(())
    }

    /// Raw iterators over column family `cf` of the DB snapshots [`Self::dbs_after`] gives, in
    /// that order. Whoever finds one no longer valid has to check its status.
    pub(crate) fn iterators_after(
        &self,
        after_block: BlockNumber,
        disk_edge_block: BlockNumber,
        cf: &str,
        options: impl Fn() -> ReadOptions,
    ) -> Result<Vec<DBRawIterator<'_>>, StoreError> {
        self.dbs_after(after_block, disk_edge_block)
            .map(|db| db.raw_iterator(cf, options()))
            .collect()
    }

    /// Visits every DB snapshot (all immutable segments in ascending order, then writable tip).
    pub(crate) fn for_each_db_in_order<F>(&self, mut visit: F) -> Result<(), StoreError>
    where
        F: FnMut(&SingleDbSnapshot, Option<(BlockNumber, BlockNumber)>) -> Result<(), StoreError>,
    {
        for seg in self.segments.iter() {
            visit(&seg.snapshot, Some((seg.start_block, seg.end_block)))?;
        }
        visit(&self.tip, None)
    }
}

/// A raw iterator over one column family of a single-DB [`ArchiveSnapshot`], kept across reads:
/// a reader that seeks many keys creates one iterator instead of one per key. It holds a share
/// of the underlying snapshot, so it lives as long as whatever keeps it, whichever other shares
/// drop first.
pub(crate) struct SnapshotIterator {
    /// Reads through the snapshot `snapshot` keeps alive. Released in `Drop`, before
    /// `snapshot`; declared first, so the fields would drop in that order anyway.
    iterator: ManuallyDrop<DBRawIterator<'static>>,
    /// Keeps the snapshot the iterator reads, and the database under it, alive and in place.
    snapshot: Arc<SingleDbSnapshot>,
}

impl SnapshotIterator {
    /// An iterator over column family `cf` of a single-DB `snapshot`, reading with `options`.
    pub(crate) fn new(
        snapshot: &Arc<ArchiveSnapshot>,
        cf: &str,
        options: ReadOptions,
    ) -> Result<Self, StoreError> {
        let single = Arc::clone(&snapshot.tip);
        // SAFETY: the `SingleDbSnapshot` lives in the `Arc`'s allocation, which `single`
        // keeps alive and in place for as long as this value exists. The reference is only
        // used here, to build the iterator, and `Drop` releases the iterator before the share.
        let archive: &'static SingleDbSnapshot = unsafe { &*Arc::as_ptr(&single) };
        let handle = column_family(archive.db(), cf)?;
        let iterator = ManuallyDrop::new(archive.snapshot.raw_iterator_cf_opt(handle, options));
        Ok(Self {
            iterator,
            snapshot: single,
        })
    }

    /// Whether this iterator reads `snapshot` (only valid for single-DB snapshots).
    pub(crate) fn reads(&self, snapshot: &Arc<ArchiveSnapshot>) -> bool {
        !snapshot.has_segments() && Arc::ptr_eq(&self.snapshot, &snapshot.tip)
    }

    /// Runs `read` with the iterator. It cannot escape `read`, so it never outlives this value.
    pub(crate) fn read<R>(&mut self, read: impl FnOnce(&mut DBRawIterator<'_>) -> R) -> R {
        read(&mut self.iterator)
    }
}

impl Drop for SnapshotIterator {
    fn drop(&mut self) {
        // SAFETY: released once, here, while `self.snapshot` (dropped after this, with the
        // other fields) still keeps alive the snapshot and the database the iterator reads.
        unsafe { ManuallyDrop::drop(&mut self.iterator) };
    }
}

#[cfg(test)]
mod tests {
    use ethrex_common::H256;

    use super::*;
    use crate::{
        index::HistoryCf,
        keys::{HistorySchema, encode_history_value},
        lookup::tests::archive_reader,
        store::history_cf_name,
        view::account_leaf_key,
    };

    /// A kept iterator SHALL hold the snapshot it reads and the database under it: with every
    /// other handle on the archive dropped, the store's included, it still seeks and reads
    /// what the snapshot holds, and releases it all when dropped itself. Releasing the
    /// iterator after them would be undefined behavior rather than a clean failure, so the
    /// order is kept by `SnapshotIterator`'s `Drop` and its fields' order, which this test
    /// exercises but cannot prove.
    #[test]
    fn kept_iterator_outlives_every_other_handle_on_the_archive() {
        for schema in [HistorySchema::V1, HistorySchema::V2] {
            let key = account_leaf_key(H256::repeat_byte(0x11));
            let dir = tempfile::tempdir().expect("temp dir");
            let (store, reader) = archive_reader(
                &dir,
                schema,
                HistoryCf::AccountFlat,
                3,
                &[(key.clone(), vec![(2, Some(vec![0xa2]))])],
                &[],
            );
            let mut iterator = SnapshotIterator::new(
                &reader.archive,
                history_cf_name(HistoryCf::AccountFlat),
                ReadOptions::default(),
            )
            .expect("open an iterator");
            assert!(iterator.reads(&reader.archive), "{schema:?}");
            drop(reader);
            drop(store);

            let entry = schema
                .encode_key(HistoryCf::AccountFlat, &key, 2)
                .expect("a history key");
            let found = iterator.read(|iterator| {
                iterator.seek(&entry);
                (
                    iterator.key().map(<[u8]>::to_vec),
                    iterator.value().map(<[u8]>::to_vec),
                )
            });
            assert_eq!(
                found,
                (Some(entry), Some(encode_history_value(Some(&[0xa2])))),
                "{schema:?}"
            );
            drop(iterator);
        }
    }
}
