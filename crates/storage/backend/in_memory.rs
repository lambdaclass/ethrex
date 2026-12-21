use crate::api::{
    PrefixResult, StorageBackend, StorageLockedView, StorageReadView, StorageWriteBatch,
};
use crate::error::StoreError;
use crate::history_router::{MountedHistory, MountedHistoryHandle};
use arc_swap::ArcSwapOption;
use rustc_hash::FxHashMap;
use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::Path;
use std::sync::{Arc, RwLock};

type Table = BTreeMap<Vec<u8>, Vec<u8>>;
type Database = FxHashMap<&'static str, Arc<Table>>;

#[derive(Debug)]
pub struct InMemoryBackend {
    // RCU-style snapshot store: readers clone the inner Arc and then read lock-free.
    // Writes run under the outer write lock and use Arc::make_mut for copy-on-write, of the
    // map of tables and of each table: if read snapshots are still alive, a write clones the
    // tables it changes, and shares the others with them.
    inner: Arc<RwLock<Arc<Database>>>,
    mounted_history: Arc<ArcSwapOption<MountedHistoryHandle>>,
}

impl InMemoryBackend {
    pub fn open() -> Result<Self, StoreError> {
        Ok(Self {
            inner: Arc::new(RwLock::new(Arc::new(Database::default()))),
            mounted_history: Arc::new(ArcSwapOption::empty()),
        })
    }
}

impl StorageBackend for InMemoryBackend {
    fn clear_table(&self, table: &str) -> Result<(), StoreError> {
        let mut db = self
            .inner
            .write()
            .map_err(|_| StoreError::Custom("Failed to acquire write lock".to_string()))?;

        if db.get(table).is_none_or(|rows| rows.is_empty()) {
            return Ok(());
        }
        let db_mut = Arc::make_mut(&mut *db);
        if let Some(table_ref) = db_mut.get_mut(table) {
            *table_ref = Arc::default();
        }
        Ok(())
    }

    fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        let snapshot = self
            .inner
            .read()
            .map_err(|_| StoreError::Custom("Failed to acquire read lock".to_string()))?
            .clone();
        let mounted_history = self.mounted_history.load_full().map(|h| Arc::clone(&h.0));
        Ok(Arc::new(InMemoryReadTx {
            snapshot,
            mounted_history,
        }))
    }

    fn mounted_history(&self) -> Option<Arc<dyn MountedHistory>> {
        self.mounted_history.load_full().map(|h| Arc::clone(&h.0))
    }

    fn set_mounted_history(
        &self,
        mounted: Option<Arc<dyn MountedHistory>>,
    ) -> Result<(), StoreError> {
        self.mounted_history
            .store(mounted.map(|m| Arc::new(MountedHistoryHandle(m))));
        Ok(())
    }

    fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch + 'static>, StoreError> {
        Ok(Box::new(InMemoryWriteTx {
            backend: self.inner.clone(),
            ops: Vec::new(),
        }))
    }

    fn begin_locked(
        &self,
        table_name: &'static str,
    ) -> Result<Box<dyn StorageLockedView>, StoreError> {
        let table = self
            .inner
            .read()
            .map_err(|_| StoreError::Custom("Failed to acquire read lock".to_string()))?
            .get(table_name)
            .cloned()
            .unwrap_or_default();
        Ok(Box::new(InMemoryLocked { table }))
    }

    fn create_checkpoint(&self, path: &Path) -> Result<(), StoreError> {
        // Nothing here is ever written to disk. Whoever opens the checkpoint would find an
        // empty database and start again from genesis, so don't report success.
        Err(StoreError::Custom(format!(
            "can't create a checkpoint at {}: in-memory databases don't support them",
            path.display()
        )))
    }
}

pub struct InMemoryLocked {
    table: Arc<Table>,
}

impl StorageLockedView for InMemoryLocked {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self.table.get(key).cloned())
    }
}

pub struct InMemoryReadTx {
    snapshot: Arc<Database>,
    mounted_history: Option<Arc<dyn MountedHistory>>,
}

impl StorageReadView for InMemoryReadTx {
    fn is_pinned_snapshot(&self) -> bool {
        true
    }

    fn mounted_history(&self) -> Option<Arc<dyn MountedHistory>> {
        self.mounted_history.clone()
    }

    fn get(&self, table: &str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self
            .snapshot
            .get(table)
            .and_then(|table_ref| table_ref.get(key))
            .cloned())
    }

    fn get_pinned_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        if let Some(value) = self.snapshot.get(table).and_then(|t| t.get(key)) {
            f(value.as_slice());
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn prefix_iterator(
        &self,
        table: &str,
        prefix: &[u8],
    ) -> Result<Box<dyn Iterator<Item = PrefixResult> + '_>, StoreError> {
        let Some(table_data) = self.snapshot.get(table) else {
            return Ok(Box::new(std::iter::empty()));
        };

        // Seek and walk forward, as RocksDB does: callers seek past the start of a prefix
        // (`block_hash || start_index` for receipts) or across several prefixes (witness
        // pruning) and stop on their own. A row is copied only when the caller reaches it.
        let rows = table_data.range::<[u8], _>((Bound::Included(prefix), Bound::Unbounded));
        Ok(Box::new(rows.map(|(key, value)| {
            #[cfg(test)]
            tests::ROWS_COPIED.set(tests::ROWS_COPIED.get() + 1);
            Ok((key.as_slice().into(), value.as_slice().into()))
        })))
    }

    fn first_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(table_data) = self.snapshot.get(table) else {
            return Ok(None);
        };
        Ok(table_data.first_key_value().map(|(key, _)| key.clone()))
    }

    fn last_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(table_data) = self.snapshot.get(table) else {
            return Ok(None);
        };
        Ok(table_data.last_key_value().map(|(key, _)| key.clone()))
    }
}

pub struct InMemoryWriteTx {
    backend: Arc<RwLock<Arc<Database>>>,
    /// Operations buffered until `commit`, which applies them all under one write lock,
    /// as RocksDB applies a `WriteBatch`: a reader sees either none of a batch or all
    /// of it, never a forkchoice update half-applied. Dropping the batch uncommitted
    /// discards them, as RocksDB does.
    ops: Vec<WriteOp>,
}

enum WriteOp {
    Put(&'static str, Vec<(Vec<u8>, Vec<u8>)>),
    Delete(String, Vec<u8>),
    DeleteRange(&'static str, Vec<u8>, Vec<u8>),
    Merge(Vec<u8>, Vec<u8>),
}

impl WriteOp {
    /// Whether applying the operation to `db` writes or removes any row.
    fn touches_a_row(&self, db: &Database) -> bool {
        match self {
            WriteOp::Put(_, batch) => !batch.is_empty(),
            WriteOp::Delete(table, key) => db
                .get(table.as_str())
                .is_some_and(|rows| rows.contains_key(key)),
            // The first key from `start` onward is in the range if any key is. A range that
            // ends before it starts holds no key, and `BTreeMap::range` would panic on it.
            WriteOp::DeleteRange(table, start, end) => db.get(table).is_some_and(|rows| {
                rows.range::<[u8], _>((Bound::Included(start.as_slice()), Bound::Unbounded))
                    .next()
                    .is_some_and(|(key, _)| in_range(key, start, end))
            }),
            WriteOp::Merge(..) => true,
        }
    }
}

impl StorageWriteBatch for InMemoryWriteTx {
    fn put_batch(
        &mut self,
        table: &'static str,
        batch: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<(), StoreError> {
        self.ops.push(WriteOp::Put(table, batch));
        Ok(())
    }

    fn delete(&mut self, table: &str, key: &[u8]) -> Result<(), StoreError> {
        self.ops
            .push(WriteOp::Delete(table.to_owned(), key.to_vec()));
        Ok(())
    }

    fn delete_range(
        &mut self,
        table: &'static str,
        start: &[u8],
        end: &[u8],
    ) -> Result<(), StoreError> {
        self.ops
            .push(WriteOp::DeleteRange(table, start.to_vec(), end.to_vec()));
        Ok(())
    }

    fn merge(&mut self, table: &'static str, key: &[u8], operand: &[u8]) -> Result<(), StoreError> {
        // InMemory has no native merge operator, so the merge is applied at commit.
        // Only TRANSACTION_LOCATIONS uses merge today; dispatch by table.
        if table != crate::api::tables::TRANSACTION_LOCATIONS {
            return Err(StoreError::Custom(format!(
                "merge not supported for table {table}"
            )));
        }
        self.ops
            .push(WriteOp::Merge(key.to_vec(), operand.to_vec()));
        Ok(())
    }

    fn commit(&mut self) -> Result<(), StoreError> {
        if self.ops.is_empty() {
            return Ok(());
        }
        let mut db = self
            .backend
            .write()
            .map_err(|_| StoreError::Custom("Failed to acquire write lock".to_string()))?;
        // The only fallible operation is a merge. Resolve every merge into a put first,
        // against the database plus the batch's earlier writes, so a failing merge
        // leaves the database untouched and the batch still pending.
        let resolved = resolve_merges(&db, &self.ops)?;
        let ops = std::mem::take(&mut self.ops);
        let mut resolved = resolved.into_iter();
        for op in ops {
            // Copy-on-write clones what an open view shares even if nothing is then changed.
            if !op.touches_a_row(&db) {
                continue;
            }
            // Clones at most once per batch: the clone is not shared until the lock is released.
            let db_mut = Arc::make_mut(&mut *db);
            match op {
                WriteOp::Put(table, batch) => {
                    Arc::make_mut(db_mut.entry(table).or_default()).extend(batch);
                }
                WriteOp::Delete(table, key) => {
                    if let Some(table_ref) = db_mut.get_mut(table.as_str()) {
                        Arc::make_mut(table_ref).remove(&key);
                    }
                }
                WriteOp::DeleteRange(table, start, end) => {
                    if let Some(table_ref) = db_mut.get_mut(table) {
                        Arc::make_mut(table_ref).retain(|k, _| !in_range(k, &start, &end));
                    }
                }
                WriteOp::Merge(key, _) => {
                    let merged = resolved
                        .next()
                        .expect("resolve_merges yields one value per merge");
                    let table_ref = db_mut
                        .entry(crate::api::tables::TRANSACTION_LOCATIONS)
                        .or_default();
                    Arc::make_mut(table_ref).insert(key, merged);
                }
            }
        }
        Ok(())
    }
}

fn in_range(key: &[u8], start: &[u8], end: &[u8]) -> bool {
    key >= start && key < end
}

/// The value each merge in `ops` writes, in order: the merge of its operand into the
/// value its key holds at that point of the batch.
fn resolve_merges(db: &Database, ops: &[WriteOp]) -> Result<Vec<Vec<u8>>, StoreError> {
    use crate::api::tables::TRANSACTION_LOCATIONS;

    /// A TRANSACTION_LOCATIONS key's value as the batch has left it so far.
    #[derive(Clone, Copy)]
    enum Slot<'a> {
        Put(&'a [u8]),
        Merged(usize),
        Deleted,
    }

    let merge_count = ops
        .iter()
        .filter(|op| matches!(op, WriteOp::Merge(..)))
        .count();
    let mut merged: Vec<Vec<u8>> = Vec::with_capacity(merge_count);
    if merge_count == 0 {
        return Ok(merged);
    }
    // Keys the batch wrote, merged into or deleted, and the ranges it deleted since. A
    // key written after a range deletion is in `written`, which a lookup checks first.
    let mut written: FxHashMap<&[u8], Slot> =
        FxHashMap::with_capacity_and_hasher(merge_count, Default::default());
    let mut deleted_ranges: Vec<(&[u8], &[u8])> = Vec::new();
    let table = db.get(TRANSACTION_LOCATIONS);
    for op in ops {
        match op {
            WriteOp::Put(t, batch) if *t == TRANSACTION_LOCATIONS => {
                for (key, value) in batch {
                    written.insert(key, Slot::Put(value));
                }
            }
            WriteOp::Delete(t, key) if t == TRANSACTION_LOCATIONS => {
                written.insert(key, Slot::Deleted);
            }
            WriteOp::DeleteRange(t, start, end) if *t == TRANSACTION_LOCATIONS => {
                written.retain(|k, _| !in_range(k, start, end));
                deleted_ranges.push((start, end));
            }
            WriteOp::Merge(key, operand) => {
                let existing = match written.get(key.as_slice()) {
                    Some(Slot::Put(value)) => Some(*value),
                    Some(Slot::Merged(index)) => Some(merged[*index].as_slice()),
                    Some(Slot::Deleted) => None,
                    None if deleted_ranges
                        .iter()
                        .any(|(start, end)| in_range(key, start, end)) =>
                    {
                        None
                    }
                    None => table.and_then(|t| t.get(key)).map(Vec::as_slice),
                };
                let value =
                    crate::store::tx_locations_merge(existing, std::iter::once(operand.as_slice()))
                        .ok_or_else(|| {
                            StoreError::Custom("tx_locations_merge returned None".to_string())
                        })?;
                written.insert(key, Slot::Merged(merged.len()));
                merged.push(value);
            }
            _ => {}
        }
    }
    Ok(merged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        /// Rows `prefix_iterator` has copied out of a table on this thread.
        pub(super) static ROWS_COPIED: Cell<usize> = const { Cell::new(0) };
    }

    /// Like the RocksDB backend, which configures no prefix extractor, the iterator starts
    /// at the first key not less than the one given and runs through the rest of the
    /// table in key order.
    #[test]
    fn prefix_iterator_seeks_and_walks_forward() {
        let backend = InMemoryBackend::open().unwrap();
        let mut write = backend.begin_write().unwrap();
        let keys = ["b1", "a2", "c", "a1"].map(|key| (key.as_bytes().to_vec(), vec![]));
        write.put_batch("table", keys.to_vec()).unwrap();
        write.commit().unwrap();

        let read = backend.begin_read().unwrap();
        let keys_from = |start: &[u8]| {
            read.prefix_iterator("table", start)
                .unwrap()
                .map(|item| String::from_utf8(item.unwrap().0.to_vec()).unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(keys_from(b""), ["a1", "a2", "b1", "c"]);
        assert_eq!(keys_from(b"a2"), ["a2", "b1", "c"]);
        assert_eq!(keys_from(b"a3"), ["b1", "c"]);
        assert_eq!(keys_from(b"d"), Vec::<String>::new());
        assert_eq!(
            read.prefix_iterator("no table", b"").unwrap().count(),
            0,
            "a table never written to"
        );
    }

    /// A caller that stops early, as every caller that wants one prefix does, pays for the
    /// rows it read and not for the rest of the table.
    #[test]
    fn prefix_iterator_copies_a_row_only_when_the_caller_reaches_it() {
        let backend = InMemoryBackend::open().unwrap();
        let mut write = backend.begin_write().unwrap();
        let rows = ["a", "b", "c", "d"].map(|key| (key.as_bytes().to_vec(), b"row".to_vec()));
        write.put_batch("table", rows.to_vec()).unwrap();
        write.commit().unwrap();

        let read = backend.begin_read().unwrap();
        let copied_before = ROWS_COPIED.get();
        let copied = || ROWS_COPIED.get() - copied_before;
        let mut rows = read.prefix_iterator("table", b"").unwrap();
        assert_eq!(copied(), 0, "opening the iterator");
        assert_eq!(*rows.next().unwrap().unwrap().0, *b"a");
        assert_eq!(copied(), 1, "the first row");
        assert_eq!(*rows.next().unwrap().unwrap().0, *b"b");
        assert_eq!(copied(), 2, "the second row");
        drop(rows);
        assert_eq!(copied(), 2, "dropping the iterator with two rows left");
    }

    /// A write under an open view copies the tables it changes, which the view still reads as
    /// they were, and shares the others with it. A view of one table shares only that table.
    #[test]
    fn a_write_under_an_open_view_copies_only_the_tables_it_changes() {
        const CHANGED: [&str; 4] = ["put", "deleted", "range-deleted", "cleared"];
        let backend = InMemoryBackend::open().unwrap();
        let database = || backend.inner.read().unwrap().clone();
        let mut write = backend.begin_write().unwrap();
        for table in CHANGED.into_iter().chain(["untouched"]) {
            write.put(table, b"key", b"old").unwrap();
        }
        write.commit().unwrap();

        let view = backend.begin_read().unwrap();
        let before = database();
        let mut write = backend.begin_write().unwrap();
        write.put("put", b"key", b"new").unwrap();
        write.delete("deleted", b"key").unwrap();
        write.delete_range("range-deleted", b"k", b"l").unwrap();
        write.commit().unwrap();
        backend.clear_table("cleared").unwrap();
        let after = database();

        assert!(Arc::ptr_eq(&before["untouched"], &after["untouched"]));
        for table in CHANGED {
            assert_eq!(view.get(table, b"key").unwrap(), Some(b"old".to_vec()));
            let expected = (table == "put").then(|| b"new".to_vec());
            assert_eq!(after[table].get(&b"key"[..]).cloned(), expected, "{table}");
        }

        drop((view, before, after));
        let _untouched = backend.begin_locked("untouched").unwrap();
        let address = Arc::as_ptr(&database()["put"]);
        let mut write = backend.begin_write().unwrap();
        write.put("put", b"key", b"newer").unwrap();
        write.commit().unwrap();
        assert_eq!(Arc::as_ptr(&database()["put"]), address);
    }

    /// A write that changes no row copies nothing under an open view: neither the table it
    /// names nor the map of tables. The end of a deleted range is exclusive, and a range that
    /// ends before it starts is empty.
    #[test]
    fn a_write_that_changes_no_row_copies_nothing_under_an_open_view() {
        use crate::api::tables::RECEIPTS_V2;

        let backend = InMemoryBackend::open().unwrap();
        let mut write = backend.begin_write().unwrap();
        write.put(RECEIPTS_V2, b"b", b"row").unwrap();
        write.put(RECEIPTS_V2, b"d", b"row").unwrap();
        write.put("emptied", b"key", b"row").unwrap();
        write.commit().unwrap();
        backend.clear_table("emptied").unwrap();

        let _view = backend.begin_read().unwrap();
        let before = backend.inner.read().unwrap().clone();
        let assert_nothing_copied = |write: &str| {
            let after = backend.inner.read().unwrap().clone();
            assert!(
                Arc::ptr_eq(&before[RECEIPTS_V2], &after[RECEIPTS_V2]),
                "{write} copied the table"
            );
            assert!(
                Arc::ptr_eq(&before, &after),
                "{write} copied the map of tables"
            );
        };

        for table in [RECEIPTS_V2, "no table"] {
            let mut write = backend.begin_write().unwrap();
            write.put_batch(table, vec![]).unwrap();
            write.commit().unwrap();
            assert_nothing_copied(&format!("an empty put to {table}"));

            let mut write = backend.begin_write().unwrap();
            write.delete(table, b"c").unwrap();
            write.commit().unwrap();
            assert_nothing_copied(&format!("deleting a missing key of {table}"));

            for (start, end) in [("a", "b"), ("c", "d"), ("e", "f"), ("b", "b"), ("d", "b")] {
                let mut write = backend.begin_write().unwrap();
                write
                    .delete_range(table, start.as_bytes(), end.as_bytes())
                    .unwrap();
                write.commit().unwrap();
                assert_nothing_copied(&format!("deleting {start}..{end} of {table}"));
            }
        }
        for table in ["emptied", "no table"] {
            backend.clear_table(table).unwrap();
            assert_nothing_copied(&format!("clearing {table}"));
        }
    }

    /// Whether a deletion has a row to remove depends on the batch's earlier writes, not only
    /// on what the table held before the batch.
    #[test]
    fn a_deletion_removes_rows_written_earlier_in_its_batch() {
        let backend = InMemoryBackend::open().unwrap();
        let mut write = backend.begin_write().unwrap();
        for key in [b"a", b"b", b"c"] {
            write.put("table", key, b"row").unwrap();
        }
        write.delete("table", b"a").unwrap();
        write.delete_range("table", b"b", b"c").unwrap();
        write.commit().unwrap();

        let read = backend.begin_read().unwrap();
        assert_eq!(read.get("table", b"a").unwrap(), None);
        assert_eq!(read.get("table", b"b").unwrap(), None);
        assert_eq!(read.get("table", b"c").unwrap(), Some(b"row".to_vec()));
    }

    /// Undoing a replay puts back the receipts its block had, with the gaps between them,
    /// from the view opened before the replay. The receipts are the only table copied, once,
    /// by the replay's write; no other block's receipts change, and the row the replay added for
    /// all of the block's is gone.
    #[tokio::test]
    async fn undoing_a_replay_restores_sparse_receipts_and_copies_no_other_table() {
        use crate::Store;
        use crate::api::tables::{HEADERS, RECEIPTS_V2, RECEIPTS_V3};
        use ethrex_common::types::{Block, BlockBody, BlockHeader, Receipt, TxType};

        let receipt = |gas: u64| Receipt::new(TxType::Legacy, true, gas, vec![]);
        let backend = Arc::new(InMemoryBackend::open().unwrap());
        let database = || backend.inner.read().unwrap().clone();
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend_for_test(backend.clone(), dir.path()).unwrap();
        let blocks = [1, 2].map(|number| {
            let header = BlockHeader {
                number,
                ..Default::default()
            };
            Block::new(header, BlockBody::default())
        });
        let [replayed, other] = [blocks[0].hash(), blocks[1].hash()];
        store.add_blocks(blocks.to_vec()).await.unwrap();
        for (block, index) in [(replayed, 1), (replayed, 4), (other, 0), (other, 3)] {
            store
                .add_receipt(block, index, receipt(index))
                .await
                .unwrap();
        }

        let before = database();
        assert!(before.contains_key(HEADERS));
        let records = store.execution_records([replayed]).unwrap();
        store
            .add_receipts(replayed, (0..6).map(|index| receipt(100 + index)).collect())
            .await
            .unwrap();
        let after_replay = Arc::as_ptr(&database()[RECEIPTS_V2]);
        assert_ne!(after_replay, Arc::as_ptr(&before[RECEIPTS_V2]));
        store.restore_execution_records(&records).unwrap();

        let after = database();
        assert_eq!(after[RECEIPTS_V2], before[RECEIPTS_V2]);
        assert_eq!(after_replay, Arc::as_ptr(&after[RECEIPTS_V2]));
        assert!(after[RECEIPTS_V3].is_empty());
        assert_eq!(after.len(), before.len() + 1);
        for (table, rows) in before.iter().filter(|(table, _)| **table != RECEIPTS_V2) {
            assert!(Arc::ptr_eq(rows, &after[table]), "{table} was copied");
        }
    }

    /// An in-memory database can't be reopened from a path, so checkpointing one fails and
    /// leaves nothing at the path that could be taken for a checkpoint.
    #[test]
    fn creating_a_checkpoint_fails_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("checkpoint");
        let store = crate::Store::new("", crate::EngineType::InMemory).unwrap();

        assert!(store.create_checkpoint(&path).is_err());
        assert!(!path.exists());
    }

    /// A batch is applied at commit and all at once, as a RocksDB `WriteBatch` is: a
    /// read view opened before the commit, even after some of the batch's operations
    /// were issued, sees none of it, and a batch dropped uncommitted changes nothing.
    /// A forkchoice update writes the canonical hashes and the head number in one
    /// batch, so no reader may see the hashes moved and the number not.
    #[test]
    fn a_batch_is_applied_atomically_at_commit() {
        let backend = InMemoryBackend::open().unwrap();
        let mut write = backend.begin_write().unwrap();
        write.put("table", b"hash5", b"a5").unwrap();
        write.put("table", b"number", b"5").unwrap();
        write.commit().unwrap();

        let mut write = backend.begin_write().unwrap();
        write.put("table", b"hash5", b"b5").unwrap();
        let between = backend.begin_read().unwrap();
        write.put("table", b"hash6", b"b6").unwrap();
        write.put("table", b"number", b"6").unwrap();
        let before_commit = backend.begin_read().unwrap();
        write.commit().unwrap();
        let after = backend.begin_read().unwrap();

        for view in [&between, &before_commit] {
            assert_eq!(view.get("table", b"hash5").unwrap(), Some(b"a5".to_vec()));
            assert_eq!(view.get("table", b"hash6").unwrap(), None);
            assert_eq!(view.get("table", b"number").unwrap(), Some(b"5".to_vec()));
        }
        assert_eq!(after.get("table", b"hash5").unwrap(), Some(b"b5".to_vec()));
        assert_eq!(after.get("table", b"hash6").unwrap(), Some(b"b6".to_vec()));
        assert_eq!(after.get("table", b"number").unwrap(), Some(b"6".to_vec()));

        let mut dropped = backend.begin_write().unwrap();
        dropped.put("table", b"number", b"7").unwrap();
        dropped.delete("table", b"hash6").unwrap();
        drop(dropped);
        let read = backend.begin_read().unwrap();
        assert_eq!(read.get("table", b"number").unwrap(), Some(b"6".to_vec()));
        assert_eq!(read.get("table", b"hash6").unwrap(), Some(b"b6".to_vec()));
    }

    /// A commit that fails publishes nothing: a malformed merge after a put leaves both
    /// out of the database.
    #[test]
    fn a_failed_commit_publishes_nothing() {
        use crate::api::tables::TRANSACTION_LOCATIONS;
        let backend = InMemoryBackend::open().unwrap();
        let mut write = backend.begin_write().unwrap();
        write.put("table", b"number", b"6").unwrap();
        write
            .merge(TRANSACTION_LOCATIONS, b"tx", b"not a location list")
            .unwrap();
        assert!(write.commit().is_err());
        let read = backend.begin_read().unwrap();
        assert_eq!(read.get("table", b"number").unwrap(), None);
        assert_eq!(read.get(TRANSACTION_LOCATIONS, b"tx").unwrap(), None);
    }

    /// Merges see the batch's earlier writes in order: the last value a bulk put gives a
    /// key, a point delete, a range delete (whose end is exclusive), and the result of an
    /// earlier merge of the same key.
    #[test]
    fn merges_resolve_against_the_batch_in_order() {
        use crate::api::tables::TRANSACTION_LOCATIONS;
        use ethrex_common::H256;
        use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};

        let location = |n: u64| (n, H256::repeat_byte(n as u8), 0u64);
        let encoded = |ns: &[u64]| {
            ns.iter()
                .map(|n| location(*n))
                .collect::<Vec<_>>()
                .encode_to_vec()
        };
        let backend = InMemoryBackend::open().unwrap();
        let mut write = backend.begin_write().unwrap();
        write
            .put_batch(
                TRANSACTION_LOCATIONS,
                ["k2", "k3", "k4", "k5"]
                    .iter()
                    .map(|key| (key.as_bytes().to_vec(), encoded(&[9])))
                    .collect(),
            )
            .unwrap();
        write.commit().unwrap();

        let mut write = backend.begin_write().unwrap();
        write
            .put_batch(
                TRANSACTION_LOCATIONS,
                vec![
                    (b"k1".to_vec(), encoded(&[1])),
                    (b"k1".to_vec(), encoded(&[2])),
                ],
            )
            .unwrap();
        write
            .merge(TRANSACTION_LOCATIONS, b"k1", &encoded(&[3]))
            .unwrap();
        write.delete(TRANSACTION_LOCATIONS, b"k2").unwrap();
        write
            .merge(TRANSACTION_LOCATIONS, b"k2", &encoded(&[4]))
            .unwrap();
        write
            .delete_range(TRANSACTION_LOCATIONS, b"k3", b"k5")
            .unwrap();
        write
            .merge(TRANSACTION_LOCATIONS, b"k4", &encoded(&[5]))
            .unwrap();
        write
            .merge(TRANSACTION_LOCATIONS, b"k5", &encoded(&[6]))
            .unwrap();
        write
            .merge(TRANSACTION_LOCATIONS, b"k6", &encoded(&[7]))
            .unwrap();
        write
            .merge(TRANSACTION_LOCATIONS, b"k6", &encoded(&[8]))
            .unwrap();
        write.commit().unwrap();

        let read = backend.begin_read().unwrap();
        let numbers = |key: &[u8]| {
            read.get(TRANSACTION_LOCATIONS, key).unwrap().map(|bytes| {
                <Vec<(u64, H256, u64)>>::decode(&bytes)
                    .unwrap()
                    .into_iter()
                    .map(|(n, _, _)| n)
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(
            numbers(b"k1"),
            Some(vec![2, 3]),
            "the bulk put's last value, then the merge"
        );
        assert_eq!(numbers(b"k2"), Some(vec![4]), "merged after a point delete");
        assert_eq!(numbers(b"k3"), None, "range-deleted");
        assert_eq!(numbers(b"k4"), Some(vec![5]), "merged after a range delete");
        assert_eq!(
            numbers(b"k5"),
            Some(vec![9, 6]),
            "the range's end is exclusive"
        );
        assert_eq!(
            numbers(b"k6"),
            Some(vec![7, 8]),
            "a merge sees the batch's earlier merge"
        );
    }
}
