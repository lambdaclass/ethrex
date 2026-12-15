//! # Storage Backend API
//!
//! This module provides a thin, minimal interface for storage backends:
//!
//! - Thin: Minimal set of operations that databases must provide
//! - Simple: Avoids type-system complexity and focuses on core functionality
//!
//! Rather than implementing business logic in each database backend, this API
//! provides low-level primitives that higher-level code can build upon.
//! This eliminates code duplication and makes adding new database backends trivial.
//!
//! The API differentiates between three types of database access:
//!
//! - Read views ([`StorageReadView`]): read-only views of the database,
//!   with no atomicity guarantees between operations.
//! - Write batches ([`StorageWriteBatch`]): write batch functionality, with
//!   atomicity guarantees at commit time.
//! - Locked views ([`StorageLockedView`]): read-only views of a point in time (snapshots), right now it's
//!   only used during snap-sync.

use crate::error::StoreError;
use std::{fmt::Debug, path::Path, sync::Arc};

pub mod tables;

/// Type alias for the result of a prefix iterator.
pub type PrefixResult = Result<(Box<[u8]>, Box<[u8]>), StoreError>;

/// Per-column-family on-disk statistics, for DB observability.
#[derive(Debug, Clone, Default)]
pub struct CfStats {
    pub name: String,
    /// Live SST bytes on disk for this CF.
    pub live_sst_bytes: u64,
    /// Total SST bytes incl. not-yet-compacted/obsolete (for space amplification).
    pub total_sst_bytes: u64,
    /// Estimated live (logical) data size.
    pub live_data_bytes: u64,
    /// Estimated number of keys.
    pub num_keys: u64,
    /// Live SST file count across all levels.
    pub num_files: u64,
    /// Live SST file count at level 0 (overlapping uncompacted SSTs).
    pub l0_files: u64,
    /// Live blob file bytes (only ACCOUNT_CODES uses blobs).
    pub blob_bytes: u64,
    /// Estimated pending compaction bytes (write-debt indicator).
    pub pending_compaction_bytes: u64,
    /// Current memtable bytes for this CF.
    pub memtable_bytes: u64,
}

/// Snapshot of RocksDB observability stats: per-CF sizes plus DB-wide block-cache
/// counters. Read from RocksDB properties (+ statistics, when enabled).
#[derive(Debug, Clone, Default)]
pub struct RocksDbStats {
    pub cfs: Vec<CfStats>,
    pub block_cache_usage_bytes: u64,
    pub block_cache_capacity_bytes: u64,
    pub block_cache_pinned_bytes: u64,
    pub running_compactions: u64,
    /// Cumulative block-cache hits (0 unless RocksDB statistics are enabled).
    pub block_cache_hits: u64,
    /// Cumulative block-cache misses (0 unless RocksDB statistics are enabled).
    pub block_cache_misses: u64,
}

/// This trait provides a minimal set of operations required from a database backend.
/// Implementations should focus on providing efficient access to the underlying storage
/// without implementing business logic.
pub trait StorageBackend: Debug + Send + Sync {
    /// Removes all data from the specified table.
    fn clear_table(&self, table: &'static str) -> Result<(), StoreError>;

    /// Opens a new read view.
    fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError>;

    /// Returns `true` iff this backend is backed by an external read cache (e.g. RocksDB block
    /// cache / OS page cache) that benefits from speculative read-ahead prefetching. In-memory
    /// backends return `false` so speculative sweeps never hold snapshots across overlapping writes.
    fn has_read_cache(&self) -> bool {
        false
    }

    /// Zero-copy point lookup without allocating a `StorageReadView` wrapper or copying the value.
    fn get_pinned_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        self.begin_read()?.get_pinned_with(table, key, f)
    }

    /// Zero-copy point lookup that avoids inserting missed blocks into backend block caches
    /// (e.g. RocksDB `ReadOptions::set_fill_cache(false)`). Used by speculative warm-start
    /// reads that populate application-level caches without polluting shared DB block caches.
    fn get_pinned_no_cache_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        self.get_pinned_with(table, key, f)
    }

    /// Opens a read view pinned to the database as it is now: writes committed
    /// after it opens are not visible through it. For reads that must not see a
    /// commit land partway through, such as checking that a state root is held
    /// and then reading that state. Backends whose `begin_read` already reads a
    /// snapshot keep this default.
    fn begin_snapshot_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        self.begin_read()
    }

    /// Creates a new write batch.
    fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch + 'static>, StoreError>;

    /// Creates a locked snapshot for a specific table.
    ///
    /// This provides a persistent read-only view of a single table, optimized
    /// for batch read operations. The snapshot remains valid until dropped.
    fn begin_locked(
        &self,
        table_name: &'static str,
    ) -> Result<Box<dyn StorageLockedView + 'static>, StoreError>;

    // TODO: remove this and provide historic data via diff-layers
    /// Creates a checkpoint of the current database state at the specified path.
    fn create_checkpoint(&self, path: &Path) -> Result<(), StoreError>;

    /// Durably persists all buffered writes to disk, so a subsequent process
    /// start needs no crash recovery. Called on graceful shutdown. Defaults to a
    /// no-op for backends that are already durable or purely in-memory.
    fn flush(&self) -> Result<(), StoreError> {
        Ok(())
    }

    /// Flushes every column family to SST files and compacts them to the bottommost level.
    /// Used by offline tooling (such as PGO training DB seeding) to materialize real L6 SST
    /// files, Ribbon/Bloom filters, and BlobDB files before reopening the store.
    fn compact_all_cfs(&self) -> Result<(), StoreError> {
        Ok(())
    }

    /// Returns per-column-family and DB-wide RocksDB observability stats, or
    /// `None` for backends that don't expose them (e.g. in-memory).
    fn db_stats(&self) -> Option<RocksDbStats> {
        None
    }

    /// Lock-free sample of the shared block cache `(usage_bytes, capacity_bytes)` without
    /// acquiring the backend's global DB mutex, or `None` for backends without a bounded
    /// block cache.
    fn block_cache_usage_and_capacity(&self) -> Option<(u64, u64)> {
        None
    }

    /// Best-effort enumeration of live L1..L6 SST probe keys for the requested prioritized
    /// column families (capped at `max_keys`), ordered upper levels first (`L1..L5`) and
    /// then bottommost level (`L6`). Returns an empty list on backends without SST files.
    fn hot_sst_filter_probe_keys(
        &self,
        _tables: &[&'static str],
        _max_keys: usize,
        _should_stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<Vec<SstFilterProbe>, StoreError> {
        Ok(Vec::new())
    }

    /// Best-effort non-blocking, cancellable SST filter warmup batch on a live (non-snapshot)
    /// view. Returns `(hits, attempted, completed)`.
    fn warm_sst_probe_batch_until(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<(usize, usize, bool), StoreError> {
        if should_stop() || keys.is_empty() {
            return Ok((0, 0, !should_stop()));
        }
        let read_view = self.begin_read()?;
        Ok(read_view.warm_multi_get_until(table, keys, should_stop, None))
    }
}

/// Best-effort SST filter/index warmup probe key for one live L1..L6 table file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SstFilterProbe {
    pub table: &'static str,
    pub level: i32,
    pub key: Vec<u8>,
}

/// Outcome of a speculative, non-blocking, cancellable batched read.
#[derive(Debug)]
pub enum SpeculativeBatchResult {
    /// Every input key produced a result in input order.
    Completed(Vec<Result<Option<Vec<u8>>, StoreError>>),
    /// Stopped early due to foreground cancellation or deadline.
    Cancelled,
    /// Speculative read pool was busy/full; caller should yield without blocking foreground work.
    Deferred,
}

/// Result slice delivered to [`StorageReadView::multi_get_pinned_with`] callbacks.
pub type PinnedSliceResult<'a> = Result<Option<&'a [u8]>, StoreError>;

/// Read-only transaction interface.
/// Provides methods to read data from the database
pub trait StorageReadView: Send + Sync {
    /// Retrieves a value by key from the specified table.
    fn get(&self, table: &'static str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError>;

    /// Zero-copy point lookup: invokes `f` with the value slice if present, returning whether a
    /// key existed. Backends supporting pinned slices (e.g. RocksDB `get_pinned_cf`) override this
    /// to avoid copying the value into a `Vec<u8>`.
    fn get_pinned_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        match self.get(table, key)? {
            Some(v) => {
                f(&v);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Zero-copy point lookup that avoids inserting missed blocks into backend block caches
    /// (e.g. RocksDB `ReadOptions::set_fill_cache(false)`). Always executes as a single-key
    /// point read and never enters batched foreground read pools.
    fn get_pinned_no_cache_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        self.get_pinned_with(table, key, f)
    }

    /// Batched lookup delivering callback-scoped slices: invokes `f(idx, res)` exactly once
    /// for every index in `0..keys.len()`, borrowing each present value for the duration of
    /// the callback.
    ///
    /// Backends that support pinned slices (e.g. RocksDB inline and point-read routes) avoid
    /// copying hit values into a `Vec<u8>` as an optimization; the default implementation and
    /// RocksDB's pooled `rocksdb-io-uring` route copy values before invoking `f` on the caller
    /// thread.
    ///
    /// Callback invocation order across indices is unspecified (for example, on unsorted or
    /// duplicate inputs, RocksDB's inline and point-read routes deliver callbacks in sorted-key
    /// order passing each key's original input index `idx`, whereas its pooled
    /// `rocksdb-io-uring` route scatters results back into input order before invoking `f`).
    ///
    /// Implementations MUST deliver one callback per input index (no omissions or duplicates);
    /// callers treat missing or duplicate indices as a backend error.
    fn multi_get_pinned_with(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        f: &mut dyn FnMut(usize, PinnedSliceResult<'_>),
    ) {
        for (idx, res) in self.multi_get(table, keys).into_iter().enumerate() {
            match res {
                Ok(Some(v)) => f(idx, Ok(Some(v.as_slice()))),
                Ok(None) => f(idx, Ok(None)),
                Err(e) => f(idx, Err(e)),
            }
        }
    }

    /// Warming-only batched read: populates backend caches and returns
    /// `(hits, attempted, completed)` without copying every value into a `Vec<u8>`. Polls
    /// `should_stop` between point reads when supported by the backend; `attempted` (and
    /// optional live `attempted_counter`) reflects the exact number of keys actually issued to
    /// the backend, and `completed` is `true` iff every lookup completed without a backend error
    /// or early stop.
    fn warm_multi_get_until(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        should_stop: &(dyn Fn() -> bool + Sync),
        attempted_counter: Option<&std::sync::atomic::AtomicUsize>,
    ) -> (usize, usize, bool) {
        let mut hits = 0usize;
        let mut attempted = 0usize;
        let mut all_ok = true;
        for key in keys {
            if should_stop() {
                return (hits, attempted, false);
            }
            attempted += 1;
            if let Some(c) = attempted_counter {
                c.fetch_add(1, std::sync::atomic::Ordering::Release);
            }
            match self.get(table, key) {
                Ok(Some(_)) => hits += 1,
                Ok(None) => {}
                Err(_) => all_ok = false,
            }
        }
        (hits, attempted, all_ok && !should_stop())
    }

    /// Warming-only batched read: populates backend caches and returns `(hits, all_ok)` without
    /// copying every value into a `Vec<u8>`. `all_ok` is `true` iff every lookup completed without
    /// a backend error (distinguishing absent keys from failed reads).
    fn warm_multi_get_checked(&self, table: &'static str, keys: &[&[u8]]) -> (usize, bool) {
        let (hits, _, ok) = self.warm_multi_get_until(table, keys, &|| false, None);
        (hits, ok)
    }

    /// Warming-only batched read: populates backend caches and returns the number of keys found
    /// without copying every value into a `Vec<u8>`.
    fn warm_multi_get(&self, table: &'static str, keys: &[&[u8]]) -> usize {
        self.warm_multi_get_checked(table, keys).0
    }

    /// Speculative, non-blocking, cancellable batched read on the background lane (never enters
    /// foreground read queues). Optionally fills backend block caches when `fill_cache == true`
    /// and rejects values larger than `max_value_bytes` before copying into heap memory.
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
        let mut out = Vec::with_capacity(keys.len());
        for &key in keys {
            if should_stop() {
                return SpeculativeBatchResult::Cancelled;
            }
            let mut val: Option<Result<Vec<u8>, StoreError>> = None;
            let res = if fill_cache {
                self.get_pinned_with(table, key, &mut |bytes| {
                    if max_value_bytes.is_some_and(|max| bytes.len() > max) {
                        val = Some(Err(StoreError::Custom(format!(
                            "speculative read value exceeds max size ({} bytes)",
                            bytes.len()
                        ))));
                    } else {
                        val = Some(Ok(bytes.to_vec()));
                    }
                })
            } else {
                self.get_pinned_no_cache_with(table, key, &mut |bytes| {
                    if max_value_bytes.is_some_and(|max| bytes.len() > max) {
                        val = Some(Err(StoreError::Custom(format!(
                            "speculative read value exceeds max size ({} bytes)",
                            bytes.len()
                        ))));
                    } else {
                        val = Some(Ok(bytes.to_vec()));
                    }
                })
            };
            match res {
                Ok(true) => match val {
                    Some(Ok(v)) => out.push(Ok(Some(v))),
                    Some(Err(e)) => out.push(Err(e)),
                    None => out.push(Ok(None)),
                },
                Ok(false) => out.push(Ok(None)),
                Err(e) => out.push(Err(e)),
            }
        }
        if should_stop() {
            return SpeculativeBatchResult::Cancelled;
        }
        SpeculativeBatchResult::Completed(out)
    }

    /// Retrieves multiple values by key from the specified table.
    /// Returns results in the same order as the input keys.
    /// Backends that support batched reads (e.g. RocksDB `multi_get_cf`)
    /// should override this for better throughput. Callers should not
    /// assume `multi_get` is asymptotically faster than `get`; on backends
    /// without a batched read primitive (e.g. the in-memory backend) the
    /// default impl below is equivalent to N independent `get` calls.
    fn multi_get(
        &self,
        table: &'static str,
        keys: &[&[u8]],
    ) -> Vec<Result<Option<Vec<u8>>, StoreError>> {
        keys.iter().map(|k| self.get(table, k)).collect()
    }

    /// Returns the key-value pairs of `table` from the first key not less than `prefix`
    /// onward, in key order. The iterator does not stop where keys stop starting with
    /// `prefix`: the RocksDB backend configures no prefix extractor, so this is a plain
    /// seek. Callers stop once keys leave the range they want, and may seek into the
    /// middle of a prefix.
    fn prefix_iterator(
        &self,
        table: &'static str,
        prefix: &[u8],
    ) -> Result<Box<dyn Iterator<Item = PrefixResult> + '_>, StoreError>;

    /// Returns the lowest key in `table` by lexicographic order, or `None` if the table is
    /// empty. Backends that support forward iteration (e.g. RocksDB `IteratorMode::Start`)
    /// should implement this in O(1).
    fn first_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError>;

    /// Returns the highest key in `table` by lexicographic order, or `None` if the table is
    /// empty. Backends that support reverse iteration (e.g. RocksDB `IteratorMode::End`) should
    /// implement this in O(1).
    fn last_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError>;
}

/// Write transaction interface.
///
/// Note that this does not provide read access, since we don't currently use that functionality.
///
/// Changes are not persisted until [`commit()`](StorageWriteBatch::commit) is called.
pub trait StorageWriteBatch: Send {
    /// Stores a key-value pair in the specified table.
    fn put(&mut self, table: &'static str, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        self.put_batch(table, vec![(key.to_vec(), value.to_vec())])
    }

    /// Stores multiple key-value pairs in the specified table within the transaction.
    fn put_batch(
        &mut self,
        table: &'static str,
        batch: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<(), StoreError>;

    /// Removes a key-value pair from the specified table.
    fn delete(&mut self, table: &'static str, key: &[u8]) -> Result<(), StoreError>;

    /// Removes every key in `[start, end)` from the specified table.
    ///
    /// Half-open range; `end` is exclusive. Equivalent to enumerating each key
    /// in the range and calling [`delete`], but backends with native range-delete
    /// support (e.g. RocksDB's `delete_range_cf`) can implement it more efficiently.
    ///
    /// Lexicographic byte order is used for the range bounds — callers using
    /// numeric keys must encode them in a representation whose lex order matches
    /// numeric order (e.g. `u64::to_be_bytes()`).
    fn delete_range(
        &mut self,
        table: &'static str,
        start: &[u8],
        end: &[u8],
    ) -> Result<(), StoreError>;

    /// Appends a merge operand for the given key in the specified table.
    ///
    /// The actual combine step is deferred — backends with a registered merge
    /// operator (RocksDB) apply it at read or compaction time; backends without
    /// (InMemory) dispatch by table and resolve the operand when the batch commits.
    ///
    /// Currently used for `TRANSACTION_LOCATIONS`. Calling on a table without
    /// a registered merge function is an error.
    fn merge(&mut self, table: &'static str, key: &[u8], operand: &[u8]) -> Result<(), StoreError>;

    /// Commits all changes made in this transaction.
    fn commit(&mut self) -> Result<(), StoreError>;
}

/// Locked snapshot interface for batch read operations.
/// Provides read-only access to a specific table with a persistent snapshot.
/// This is optimized for scenarios where many reads are performed on the same
/// table, such as trie traversal operations.
/// This is currently only used in snapsync stage.
// TODO: Check if we can remove this trait and use [`StorageReadView`] instead.
pub trait StorageLockedView: Send + Sync {
    /// Retrieves a value by key from the locked table.
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError>;
}
