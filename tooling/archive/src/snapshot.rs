//! A pinned, owned snapshot of the archive database.

use std::{mem::ManuallyDrop, sync::Arc};

use ethrex_storage::error::StoreError;
use rocksdb::{DB, DBRawIterator, ReadOptions, Snapshot};

use crate::store::{column_family, rocksdb_error};

/// One version of the archive, pinned when taken: commits, rollbacks and reorgs applied
/// later are invisible through it. Owns its database handle, so it can live inside a view
/// that outlives the call that opened it.
pub struct ArchiveSnapshot {
    /// Owning raw pointer from `Box::into_raw`, so `snapshot` can borrow the database for
    /// `'static` while the box keeps it at a stable address; reclaimed only in `Drop`.
    db: *mut Arc<DB>,
    /// Released in `Drop` before `db` is reclaimed.
    snapshot: ManuallyDrop<Snapshot<'static>>,
}

// SAFETY: `db` uniquely owns a heap-allocated `Arc<DB>` (which is `Send + Sync`), the
// snapshot only reads through it, and both are released together in `Drop`, snapshot first.
unsafe impl Send for ArchiveSnapshot {}
unsafe impl Sync for ArchiveSnapshot {}

impl ArchiveSnapshot {
    pub fn new(db: &Arc<DB>) -> Self {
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

    /// Reads `key` from column family `cf` as of this snapshot.
    pub fn get(&self, cf: &str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let handle = column_family(self.db(), cf)?;
        self.snapshot.get_cf(handle, key).map_err(rocksdb_error)
    }

    /// Runs `read` with a raw iterator over column family `cf` as of this snapshot. The
    /// iterator cannot escape `read`, so it never outlives the snapshot.
    pub fn with_iterator<R>(
        &self,
        cf: &str,
        options: ReadOptions,
        read: impl FnOnce(&mut DBRawIterator<'_>) -> Result<R, StoreError>,
    ) -> Result<R, StoreError> {
        let handle = column_family(self.db(), cf)?;
        let mut iterator = self.snapshot.raw_iterator_cf_opt(handle, options);
        let result = read(&mut iterator)?;
        iterator.status().map_err(rocksdb_error)?;
        Ok(result)
    }
}

impl Drop for ArchiveSnapshot {
    fn drop(&mut self) {
        // SAFETY: the snapshot borrows `db`, so it is released first; `db` was allocated with
        // `Box::into_raw` in `new` and is reclaimed only here.
        unsafe {
            ManuallyDrop::drop(&mut self.snapshot);
            drop(Box::from_raw(self.db));
        }
    }
}

/// A raw iterator over one column family of an [`ArchiveSnapshot`], kept across reads: a
/// reader that seeks many keys creates one iterator instead of one per key. It holds a share
/// of the snapshot, so it lives as long as whatever keeps it, whichever other shares drop
/// first.
pub(crate) struct SnapshotIterator {
    /// Reads through the snapshot `snapshot` keeps alive. Released in `Drop`, before
    /// `snapshot`; declared first, so the fields would drop in that order anyway.
    iterator: ManuallyDrop<DBRawIterator<'static>>,
    /// Keeps the snapshot the iterator reads, and the database under it, alive and in place.
    snapshot: Arc<ArchiveSnapshot>,
}

impl SnapshotIterator {
    /// An iterator over column family `cf` of `snapshot`, reading with `options`.
    pub(crate) fn new(
        snapshot: &Arc<ArchiveSnapshot>,
        cf: &str,
        options: ReadOptions,
    ) -> Result<Self, StoreError> {
        let snapshot = Arc::clone(snapshot);
        // SAFETY: the `ArchiveSnapshot` lives in the `Arc`'s allocation, which `snapshot`
        // keeps alive and in place for as long as this value exists. The reference is only
        // used here, to build the iterator, and `Drop` releases the iterator before the share.
        let archive: &'static ArchiveSnapshot = unsafe { &*Arc::as_ptr(&snapshot) };
        let handle = column_family(archive.db(), cf)?;
        let iterator = ManuallyDrop::new(archive.snapshot.raw_iterator_cf_opt(handle, options));
        Ok(Self { iterator, snapshot })
    }

    /// Whether this iterator reads `snapshot`.
    pub(crate) fn reads(&self, snapshot: &Arc<ArchiveSnapshot>) -> bool {
        Arc::ptr_eq(&self.snapshot, snapshot)
    }

    /// Runs `read` with the iterator. It cannot escape `read`, so it never outlives this value.
    pub(crate) fn read<R>(&mut self, read: impl FnOnce(&mut DBRawIterator<'_>) -> R) -> R {
        read(&mut *self.iterator)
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
