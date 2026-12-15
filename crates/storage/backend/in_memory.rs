use crate::api::{
    PrefixResult, StorageBackend, StorageLockedView, StorageReadView, StorageWriteBatch,
};
use crate::error::StoreError;
use rustc_hash::FxHashMap;
use std::path::Path;
use std::sync::{Arc, RwLock};

type Table = FxHashMap<Vec<u8>, Vec<u8>>;
type Database = FxHashMap<&'static str, Table>;

#[derive(Debug)]
pub struct InMemoryBackend {
    // RCU-style snapshot store: readers clone the inner Arc and then read lock-free.
    // Writes run under the outer write lock and use Arc::make_mut for copy-on-write.
    // If read snapshots are still alive, writes may clone the full Database.
    inner: Arc<RwLock<Arc<Database>>>,
}

impl InMemoryBackend {
    pub fn open() -> Result<Self, StoreError> {
        Ok(Self {
            inner: Arc::new(RwLock::new(Arc::new(Database::default()))),
        })
    }
}

impl StorageBackend for InMemoryBackend {
    fn clear_table(&self, table: &str) -> Result<(), StoreError> {
        let mut db = self
            .inner
            .write()
            .map_err(|_| StoreError::Custom("Failed to acquire write lock".to_string()))?;

        let db_mut = Arc::make_mut(&mut *db);
        if let Some(table_ref) = db_mut.get_mut(table) {
            table_ref.clear();
        }
        Ok(())
    }

    fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        let snapshot = self
            .inner
            .read()
            .map_err(|_| StoreError::Custom("Failed to acquire read lock".to_string()))?
            .clone();
        Ok(Arc::new(InMemoryReadTx { snapshot }))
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
        let snapshot = self
            .inner
            .read()
            .map_err(|_| StoreError::Custom("Failed to acquire read lock".to_string()))?
            .clone();
        Ok(Box::new(InMemoryLocked {
            snapshot,
            table_name,
        }))
    }

    fn create_checkpoint(&self, _path: &Path) -> Result<(), StoreError> {
        // Checkpoints are not supported for the InMemory DB
        // Silently ignoring the request to create a checkpoint is harmless
        Ok(())
    }
}

pub struct InMemoryLocked {
    snapshot: Arc<Database>,
    table_name: &'static str,
}

impl StorageLockedView for InMemoryLocked {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self
            .snapshot
            .get(&self.table_name)
            .and_then(|table_ref| table_ref.get(key))
            .cloned())
    }
}

pub struct InMemoryReadTx {
    snapshot: Arc<Database>,
}

impl StorageReadView for InMemoryReadTx {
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
        let table_data = self.snapshot.get(table).cloned().unwrap_or_default();

        // Seek and walk forward, as RocksDB does: callers seek past the start of a prefix
        // (`block_hash || start_index` for receipts) or across several prefixes (witness
        // pruning) and stop on their own.
        let mut entries: Vec<(Vec<u8>, Vec<u8>)> = table_data
            .into_iter()
            .filter(|(key, _)| key.as_slice() >= prefix)
            .collect();
        entries.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));

        let results: Vec<PrefixResult> = entries
            .into_iter()
            .map(|(k, v)| Ok((k.into_boxed_slice(), v.into_boxed_slice())))
            .collect();

        Ok(Box::new(results.into_iter()))
    }

    fn first_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(table_data) = self.snapshot.get(table) else {
            return Ok(None);
        };
        Ok(table_data.keys().min().cloned())
    }

    fn last_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(table_data) = self.snapshot.get(table) else {
            return Ok(None);
        };
        Ok(table_data.keys().max().cloned())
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
        // Copy-on-write update of the current snapshot, once for the whole batch.
        let db_mut = Arc::make_mut(&mut *db);
        let mut resolved = resolved.into_iter();
        for op in ops {
            match op {
                WriteOp::Put(table, batch) => {
                    db_mut.entry(table).or_default().extend(batch);
                }
                WriteOp::Delete(table, key) => {
                    if let Some(table_ref) = db_mut.get_mut(table.as_str()) {
                        table_ref.remove(&key);
                    }
                }
                WriteOp::DeleteRange(table, start, end) => {
                    if let Some(table_ref) = db_mut.get_mut(table) {
                        table_ref.retain(|k, _| !in_range(k, &start, &end));
                    }
                }
                WriteOp::Merge(key, _) => {
                    let merged = resolved
                        .next()
                        .expect("resolve_merges yields one value per merge");
                    db_mut
                        .entry(crate::api::tables::TRANSACTION_LOCATIONS)
                        .or_default()
                        .insert(key, merged);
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
