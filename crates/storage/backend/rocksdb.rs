use crate::api::tables::{
    ACCOUNT_CODE_METADATA, ACCOUNT_CODES, ACCOUNT_FLATKEYVALUE, ACCOUNT_TRIE_NODES, BLOCK_NUMBERS,
    BODIES, CANONICAL_BLOCK_HASHES, FULLSYNC_HEADERS, HEADERS, RECEIPTS_V2, STORAGE_FLATKEYVALUE,
    STORAGE_TRIE_NODES, TRANSACTION_LOCATIONS,
};
use crate::api::{
    PinnedSliceResult, PrefixResult, StorageBackend, StorageLockedView, StorageReadView,
    StorageWriteBatch, tables::TABLES,
};
use crate::error::StoreError;
use rocksdb::DBWithThreadMode;
use rocksdb::checkpoint::Checkpoint;
use rocksdb::{
    BlockBasedOptions, Cache, ColumnFamilyDescriptor, MergeOperands, MultiThreaded, Options,
    ReadOptions, SnapshotWithThreadMode, WriteBatch,
};
use std::collections::HashSet;
use std::mem::ManuallyDrop;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use tracing::{info, warn};

use crate::store::tx_locations_merge;

/// Number of LSM levels to poll for per-level file counts. RocksDB's default
/// `num_levels` is 7 and we don't override it; a larger configured value would
/// otherwise be silently undercounted.
const ROCKSDB_NUM_LEVELS: usize = 7;

/// Committed range deletes a column family may accumulate before it is flushed.
///
/// RocksDB keeps a memtable's range tombstones in their original form and fragments
/// them against each other on reads, on flush and on WAL replay; overlapping ones
/// fragment in quadratic time and memory. A column family that receives range deletes
/// but few other writes never fills its write buffer, so nothing else flushes it, and
/// the tombstones pile up until one of those passes runs out of memory. Replaying
/// 2 000 overlapping range deletes from the WAL takes ~0.8 s and peaks at ~240 MB,
/// quadrupling with every doubling; this many disjoint ones cost nothing noticeable.
///
/// RocksDB's own `memtable_max_range_deletions` would do this, but the Rust bindings
/// cannot set it before open, and a memtable reads it only when it is created, so
/// setting it afterwards never reaches a memtable that never fills.
const MAX_RANGE_DELETES_BEFORE_FLUSH: u32 = 1_000;

/// Adapter wrapping `tx_locations_merge` to match RocksDB's expected signature.
fn tx_locations_merge_op(
    _new_key: &[u8],
    existing: Option<&[u8]>,
    operands: &MergeOperands,
) -> Option<Vec<u8>> {
    tx_locations_merge(existing, operands)
}

/// How urgently a RocksDB batched read is needed. Speculative reads, which only warm the
/// block cache, may hold at most half of the batched-read queue's capacity and threads, so a
/// read something is waiting on always finds room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadLane {
    /// A read whose caller needs the values.
    Foreground,
    /// A read that only warms the block cache.
    Speculative,
}

/// Runs a RocksDB batched read (`batched_multi_get_cf_opt`) of `keys` keys without leaving an
/// `io_uring` ring behind.
///
/// With `io_uring` enabled, RocksDB serves the file reads of a batched read through an
/// `io_uring` instance it creates for the calling thread, on that thread's first batched read
/// that misses the block cache. When the thread exits, the bundled RocksDB frees the instance's
/// memory but never tears the ring down, so the ring's file descriptor and its locked kernel
/// memory stay allocated until the process exits: every short-lived thread that issues a
/// batched read leaks one ring. Point reads and iterators read with `pread` and create none.
///
/// So `batched` runs on the calling thread only when that thread is a batched-read thread or
/// one of the bounded set of registered threads that live as long as the process (see
/// [`batched_reads::reads_inline`]). On any other thread, a read of at most
/// [`batched_reads::POINT_READ_KEYS`] keys is read with `point_reads`, which reads the keys one
/// by one at a single point in time, without handing the read to another thread. A larger read
/// is handed to the batched-read threads, and read with `point_reads` if none of them can be
/// started.
#[cfg(feature = "rocksdb-io-uring")]
fn run_batched_read<R: Send>(
    keys: usize,
    lane: ReadLane,
    batched: impl FnOnce() -> R + Send + Copy,
    point_reads: impl FnOnce() -> R,
) -> R {
    match batched_read_route(keys) {
        BatchedReadRoute::Inline => batched(),
        BatchedReadRoute::PointReads => point_reads(),
        BatchedReadRoute::Pool => batched_reads::POOL
            .run(keys, lane, batched)
            .unwrap_or_else(point_reads),
    }
}

/// Where a batched read of `keys` keys runs; see [`run_batched_read`].
#[cfg(feature = "rocksdb-io-uring")]
enum BatchedReadRoute {
    /// As one batch on the calling thread, which may keep an `io_uring` ring.
    Inline,
    /// With point reads on the calling thread.
    PointReads,
    /// As one batch on a batched-read thread, or with point reads if none can be started.
    Pool,
}

#[cfg(feature = "rocksdb-io-uring")]
fn batched_read_route(keys: usize) -> BatchedReadRoute {
    #[cfg(test)]
    if batched_reads::point_reads_forced() {
        return BatchedReadRoute::PointReads;
    }
    if batched_reads::reads_inline() {
        BatchedReadRoute::Inline
    } else if keys <= batched_reads::POINT_READ_KEYS {
        BatchedReadRoute::PointReads
    } else {
        BatchedReadRoute::Pool
    }
}

/// Hands `f` the values of a batched read of `keys` keys, one call per key in input order,
/// routed as [`run_batched_read`] routes a read: `pinned` reads them as one batch on the calling
/// thread and passes `f` slices pinned in RocksDB, `point_reads` reads them one by one at a single
/// point in time on the calling thread and passes `f` pinned slices too, and `owned` reads them
/// as one batch on a batched-read thread, whose values are copied back for `f`, which always runs
/// on the calling thread.
#[cfg(feature = "rocksdb-io-uring")]
fn deliver_batched_read(
    keys: usize,
    f: &mut dyn FnMut(usize, PinnedSliceResult<'_>),
    pinned: impl FnOnce(&mut dyn FnMut(usize, PinnedSliceResult<'_>)),
    owned: impl FnOnce() -> Vec<Result<Option<Vec<u8>>, StoreError>> + Send + Copy,
    point_reads: impl FnOnce(&mut dyn FnMut(usize, PinnedSliceResult<'_>)),
) {
    match batched_read_route(keys) {
        BatchedReadRoute::Inline => pinned(f),
        BatchedReadRoute::PointReads => point_reads(f),
        BatchedReadRoute::Pool => {
            match batched_reads::POOL.run(keys, ReadLane::Foreground, owned) {
                Some(values) => {
                    for (idx, value) in values.into_iter().enumerate() {
                        match value {
                            Ok(value) => f(idx, Ok(value.as_deref())),
                            Err(e) => f(idx, Err(e)),
                        }
                    }
                }
                None => point_reads(f),
            }
        }
    }
}

/// Without `io_uring`, the batch is read on the calling thread with pinned slices.
#[cfg(not(feature = "rocksdb-io-uring"))]
fn deliver_batched_read(
    _keys: usize,
    f: &mut dyn FnMut(usize, PinnedSliceResult<'_>),
    pinned: impl FnOnce(&mut dyn FnMut(usize, PinnedSliceResult<'_>)),
    _owned: impl FnOnce() -> Vec<Result<Option<Vec<u8>>, StoreError>>,
    _point_reads: impl FnOnce(&mut dyn FnMut(usize, PinnedSliceResult<'_>)),
) {
    pinned(f)
}

/// Without `io_uring`, batched reads hold no per-thread resources, so they run on the calling
/// thread.
#[cfg(not(feature = "rocksdb-io-uring"))]
fn run_batched_read<R>(
    _keys: usize,
    _lane: ReadLane,
    batched: impl FnOnce() -> R,
    _point_reads: impl FnOnce() -> R,
) -> R {
    batched()
}

/// Lets the calling thread run RocksDB batched reads itself instead of handing them to the
/// batched-read threads. Only a thread that lives as long as the process may ask, since each
/// one may keep an `io_uring` ring. At most `REGISTERED_THREADS` threads get the permission;
/// returns whether this one has it.
pub(crate) fn read_batches_on_this_thread() -> bool {
    #[cfg(feature = "rocksdb-io-uring")]
    {
        batched_reads::register_this_thread()
    }
    #[cfg(not(feature = "rocksdb-io-uring"))]
    {
        true
    }
}

/// The threads that run RocksDB batched reads for threads that may not keep an `io_uring`
/// ring, and the bounded sets of threads that may run them themselves.
#[cfg(any(test, feature = "rocksdb-io-uring"))]
#[cfg_attr(not(feature = "rocksdb-io-uring"), allow(dead_code))]
pub(crate) mod batched_reads {
    use super::ReadLane;
    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::sync_channel;
    use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
    use std::time::{Duration, Instant};

    /// Threads of the batched-read pool.
    pub(crate) const READ_THREADS: usize = 32;

    /// Threads that live as long as the process and register to run batched reads themselves:
    /// the store's up to 32 persistent `shard-read` threads (shared by flat-KV batch reads and
    /// speculative trie-node warming).
    pub(crate) const REGISTERED_THREADS: usize = 32;

    /// Most keys a batched read on any other thread reads with point reads, on that thread.
    /// Point reads read uncached keys one after another, while a batched read reads the blocks
    /// it needs from one file at once: from a rayon worker with the page cache dropped, 2 keys
    /// took about as long either way, but 4 to 16 keys took 1.7 to 3.3 times as long as handing
    /// a batched read to the batched-read threads, which costs about 10 µs more for keys
    /// already cached. Merkleization reads a single key per trie level for most accounts.
    pub(crate) const POINT_READ_KEYS: usize = 2;

    /// Most `io_uring` rings the process can hold for batched reads: one per thread that may
    /// run them, plus the ring RocksDB's default file system leaks once per process when it
    /// checks at start-up whether `io_uring` works.
    #[cfg(test)]
    pub(crate) const MAX_RINGS: usize = READ_THREADS + REGISTERED_THREADS + 1;

    /// Most reads waiting for or running on the pool. Speculative reads get half.
    const MAX_READS: usize = 4 * READ_THREADS;

    /// Most keys among the reads waiting for or running on the pool. Speculative reads get
    /// half. A larger read still runs once nothing else is outstanding.
    const MAX_KEYS: usize = 1 << 16;

    /// How long after failing to start any pool thread the next read tries again.
    const START_RETRY: Duration = Duration::from_secs(1);

    type Job = Box<dyn FnOnce() + Send + 'static>;

    struct Queued {
        job: Job,
        keys: usize,
        lane: ReadLane,
    }

    /// A running read's share of its pool's limits, given back when dropped, also when the read
    /// panics.
    struct Held {
        pool: &'static ReadPool,
        keys: usize,
        lane: ReadLane,
    }

    impl Drop for Held {
        fn drop(&mut self) {
            self.pool.release(self.keys, self.lane);
        }
    }

    struct State {
        foreground: VecDeque<Queued>,
        speculative: VecDeque<Queued>,
        /// Reads waiting or running.
        reads: usize,
        /// Keys among the reads waiting or running.
        keys: usize,
        speculative_running: usize,
    }

    /// A fixed set of threads running batched reads from a bounded queue. Submitting a read
    /// waits for room rather than running it on the caller, which could leave a ring behind.
    pub(crate) struct ReadPool {
        name: &'static str,
        threads: usize,
        max_reads: usize,
        max_keys: usize,
        state: Mutex<State>,
        /// Signalled when a read is queued or a speculative read finishes.
        work: Condvar,
        /// Signalled when a read finishes.
        room: Condvar,
        started: AtomicUsize,
        last_start: Mutex<Option<Instant>>,
    }

    pub(crate) static POOL: ReadPool =
        ReadPool::new("rocksdb-read", READ_THREADS, MAX_READS, MAX_KEYS);

    thread_local! {
        /// Whether this thread runs batched reads itself: set on pool threads and on threads
        /// that registered.
        static READS_INLINE: Cell<Option<bool>> = const { Cell::new(None) };
    }

    static REGISTERED: AtomicUsize = AtomicUsize::new(0);

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn claim(slots: &AtomicUsize, max: usize) -> bool {
        slots
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |taken| {
                (taken < max).then_some(taken + 1)
            })
            .is_ok()
    }

    /// Whether the calling thread runs batched reads itself: a pool thread or a registered
    /// thread.
    pub(crate) fn reads_inline() -> bool {
        READS_INLINE.get() == Some(true)
    }

    pub(crate) fn register_this_thread() -> bool {
        if READS_INLINE.get() == Some(true) {
            return true;
        }
        let registered = claim(&REGISTERED, REGISTERED_THREADS);
        if registered {
            READS_INLINE.set(Some(true));
        }
        registered
    }

    impl ReadPool {
        pub(crate) const fn new(
            name: &'static str,
            threads: usize,
            max_reads: usize,
            max_keys: usize,
        ) -> Self {
            Self {
                name,
                threads,
                max_reads,
                max_keys,
                state: Mutex::new(State {
                    foreground: VecDeque::new(),
                    speculative: VecDeque::new(),
                    reads: 0,
                    keys: 0,
                    speculative_running: 0,
                }),
                work: Condvar::new(),
                room: Condvar::new(),
                started: AtomicUsize::new(0),
                last_start: Mutex::new(None),
            }
        }

        /// Runs `read` of `keys` keys on one of the pool's threads and waits for its result.
        /// A panic in `read` resumes on the caller. Returns `None`, without running `read`,
        /// when no pool thread could be started.
        pub(crate) fn run<R: Send>(
            &'static self,
            keys: usize,
            lane: ReadLane,
            read: impl FnOnce() -> R + Send + Copy,
        ) -> Option<R> {
            if !self.start() {
                return None;
            }
            let (done, result) = sync_channel(1);
            let job: Box<dyn FnOnce() + Send + '_> = Box::new(move || {
                let held = Held {
                    pool: self,
                    keys,
                    lane,
                };
                let outcome = catch_unwind(AssertUnwindSafe(read));
                // Give back the read's share of the pool's limits before the caller sees the
                // outcome, so that once `run` returns, the read no longer counts against them.
                drop(held);
                let _ = done.send(outcome);
            });
            // SAFETY: `job` may borrow from the caller's frame. This function returns only
            // after `result.recv()` does, which happens once `job` has run `read` to completion
            // and sent its outcome, or once `job` was dropped without running. In the second
            // case nothing borrowed is touched either, because `read` is `Copy` and so owns
            // nothing that runs code on drop. Either way `job` never uses a borrow after this
            // function returns.
            let job = unsafe { std::mem::transmute::<Box<dyn FnOnce() + Send + '_>, Job>(job) };
            self.submit(Queued { job, keys, lane });
            match result.recv() {
                Ok(Ok(value)) => Some(value),
                Ok(Err(panic)) => resume_unwind(panic),
                Err(_) => None,
            }
        }

        /// Starts the pool's threads on first use. Returns whether at least one is running;
        /// after a start that got none, the next attempt waits `START_RETRY`.
        fn start(&'static self) -> bool {
            if self.started.load(Ordering::Acquire) > 0 {
                return true;
            }
            let mut last_start = lock(&self.last_start);
            if self.started.load(Ordering::Acquire) > 0 {
                return true;
            }
            if last_start.is_some_and(|at| at.elapsed() < START_RETRY) {
                return false;
            }
            *last_start = Some(Instant::now());
            for i in 0..self.threads {
                let spawned = std::thread::Builder::new()
                    .name(format!("{}-{i}", self.name))
                    .spawn(move || self.serve());
                if spawned.is_err() {
                    break;
                }
                self.started.fetch_add(1, Ordering::Release);
            }
            self.started.load(Ordering::Acquire) > 0
        }

        /// Queues `queued`, first waiting until it fits within the pool's limits.
        fn submit(&self, queued: Queued) {
            let mut state = lock(&self.state);
            while !self.admits(&state, queued.keys, queued.lane) {
                state = self
                    .room
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            state.reads += 1;
            state.keys = state.keys.saturating_add(queued.keys);
            match queued.lane {
                ReadLane::Foreground => state.foreground.push_back(queued),
                ReadLane::Speculative => state.speculative.push_back(queued),
            }
            drop(state);
            self.work.notify_one();
        }

        /// Whether a read of `keys` keys in `lane` fits now: speculative reads may use half of
        /// the read and key limits, and a read over the key limit fits once nothing else is
        /// outstanding.
        fn admits(&self, state: &State, keys: usize, lane: ReadLane) -> bool {
            let share = match lane {
                ReadLane::Foreground => 1,
                ReadLane::Speculative => 2,
            };
            state.reads < (self.max_reads / share).max(1)
                && (state.keys == 0 || state.keys.saturating_add(keys) <= self.max_keys / share)
        }

        /// A pool thread: runs foreground reads first, and speculative ones on at most half of
        /// the pool's threads at a time.
        fn serve(&'static self) {
            READS_INLINE.set(Some(true));
            let speculative_limit = (self.threads / 2).max(1);
            let mut state = lock(&self.state);
            loop {
                let queued = if let Some(queued) = state.foreground.pop_front() {
                    queued
                } else if state.speculative_running < speculative_limit
                    && let Some(queued) = state.speculative.pop_front()
                {
                    state.speculative_running += 1;
                    queued
                } else {
                    state = self
                        .work
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner);
                    continue;
                };
                drop(state);
                // `job` catches a panic in its read and gives back its share of the limits;
                // this keeps the thread serving even if a panic escaped it.
                let _ = catch_unwind(AssertUnwindSafe(queued.job));
                state = lock(&self.state);
            }
        }

        /// Gives back the share of the pool's limits a read of `keys` keys in `lane` held.
        fn release(&self, keys: usize, lane: ReadLane) {
            let mut state = lock(&self.state);
            state.reads -= 1;
            state.keys = state.keys.saturating_sub(keys);
            if lane == ReadLane::Speculative {
                state.speculative_running -= 1;
                self.work.notify_one();
            }
            drop(state);
            self.room.notify_all();
        }

        #[cfg(test)]
        pub(crate) fn outstanding_reads(&self) -> usize {
            lock(&self.state).reads
        }

        /// The pool's threads, starting them if none runs yet.
        #[cfg(test)]
        pub(crate) fn started_threads(&'static self) -> usize {
            self.start();
            self.started.load(Ordering::Acquire)
        }
    }

    #[cfg(test)]
    thread_local! {
        static POINT_READS_FORCED: Cell<bool> = const { Cell::new(false) };
    }

    /// Whether this test thread reads batches with point reads, as if no pool thread could be
    /// started.
    #[cfg(test)]
    pub(crate) fn point_reads_forced() -> bool {
        POINT_READS_FORCED.get()
    }

    #[cfg(test)]
    pub(crate) fn force_point_reads(forced: bool) {
        POINT_READS_FORCED.set(forced);
    }
}

/// RocksDB backend
pub struct RocksDBBackend {
    /// Optimistric transaction database
    db: Arc<DBWithThreadMode<MultiThreaded>>,
    /// Retained DB `Options` when RocksDB statistics are enabled, so block-cache
    /// hit/miss tickers can be read for observability. `None` when disabled.
    db_opts: Option<std::sync::Mutex<Options>>,
    /// Range deletes committed per table since that table was last flushed by
    /// [`MAX_RANGE_DELETES_BEFORE_FLUSH`].
    range_deletes: Arc<RangeDeleteCounts>,
}

/// Committed range deletes per table, keyed by table name.
type RangeDeleteCounts = std::collections::HashMap<&'static str, AtomicU32>;

// `rocksdb::Options` does not implement `Debug`, so we derive it manually and
// skip that field.
impl std::fmt::Debug for RocksDBBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RocksDBBackend")
            .field("statistics_enabled", &self.db_opts.is_some())
            .finish_non_exhaustive()
    }
}

/// Extracts a RocksDB statistics ticker value from a `get_statistics()` dump.
/// Ticker lines look like `rocksdb.block.cache.hit COUNT : 12345`.
fn parse_stats_ticker(stats: &str, ticker: &str) -> u64 {
    stats
        .lines()
        .find(|l| l.split_whitespace().next() == Some(ticker))
        .and_then(|l| l.rsplit("COUNT :").next())
        .and_then(|tail| tail.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

impl RocksDBBackend {
    pub fn open(path: impl AsRef<Path>, block_cache_size: usize) -> Result<Self, StoreError> {
        // Rocksdb optimizations options
        let mut opts = Options::default();
        opts.create_if_missing(true);
        opts.create_missing_column_families(true);

        let cpus = ethrex_common::utils::effective_fast_cpus();
        opts.set_max_open_files(-1);
        opts.set_max_file_opening_threads(cpus.clamp(4, 16) as i32);

        // Scale background compaction/flush threads with available fast CPUs so low-core and
        // hybrid P/E-core hosts (e.g. Intel i7 NUCs) do not stall block execution behind 8 jobs.
        opts.set_max_background_jobs((cpus / 2).clamp(2, 8) as i32);

        opts.set_level_zero_file_num_compaction_trigger(2);
        opts.set_level_zero_slowdown_writes_trigger(10);
        opts.set_level_zero_stop_writes_trigger(16);
        opts.set_target_file_size_base(512 * 1024 * 1024); // 512MB
        opts.set_max_bytes_for_level_base(2 * 1024 * 1024 * 1024); // 2GB L1
        opts.set_max_bytes_for_level_multiplier(10.0);
        opts.set_level_compaction_dynamic_level_bytes(true);

        opts.set_db_write_buffer_size(1024 * 1024 * 1024); // 1GB
        opts.set_write_buffer_size(128 * 1024 * 1024); // 128MB
        opts.set_max_write_buffer_number(4);
        opts.set_min_write_buffer_number_to_merge(2);

        opts.set_wal_recovery_mode(rocksdb::DBRecoveryMode::PointInTime);
        opts.set_max_total_wal_size(2 * 1024 * 1024 * 1024); // 2GB
        opts.set_wal_bytes_per_sync(32 * 1024 * 1024); // 32MB
        opts.set_bytes_per_sync(32 * 1024 * 1024); // 32MB
        opts.set_use_fsync(false); // fdatasync

        opts.set_enable_pipelined_write(true);
        opts.set_allow_concurrent_memtable_write(true);
        opts.set_enable_write_thread_adaptive_yield(true);
        opts.set_compaction_readahead_size(4 * 1024 * 1024); // 4MB
        // Hint the kernel that SST files are read at random (`FADV_RANDOM`, RocksDB's
        // default), so a point lookup's block read (4-32 KB here) does not pull in the
        // kernel's sequential readahead window along with it. Compaction reads remain buffered
        // like foreground reads (`use_direct_reads = false` below) and get the same hint, but
        // they do not rely on the kernel's own readahead: when a compaction read falls outside
        // the current window, RocksDB explicitly requests `compaction_readahead_size` (4 MiB,
        // above), subject to the OS's caps. The hint does not apply to flush and compaction
        // writes, which use direct I/O when `use_direct_io_for_flush_and_compaction` is
        // enabled below.
        opts.set_advise_random_on_open(true);
        opts.set_compression_type(rocksdb::DBCompressionType::None);

        // Keep foreground reads in the OS page cache (`use_direct_reads = false`) while
        // bypassing the OS page cache for background flushes and compactions when supported
        // by the filesystem (`use_direct_io_for_flush_and_compaction = true`), so multi-GB
        // compactions do not evict hot Ethereum state from RAM (especially on 32-64 GiB NUCs).
        let direct_compaction = match std::env::var("ETHREX_ROCKSDB_DIRECT_COMPACTION") {
            Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                value => {
                    warn!(
                        value,
                        "Ignoring unparseable ETHREX_ROCKSDB_DIRECT_COMPACTION; expected 1/0, true/false, yes/no, or on/off"
                    );
                    ethrex_common::utils::supports_direct_io(path.as_ref())
                }
            },
            Err(_) => ethrex_common::utils::supports_direct_io(path.as_ref()),
        };
        opts.set_use_direct_reads(false);
        opts.set_use_direct_io_for_flush_and_compaction(direct_compaction);

        // Opt-in RocksDB statistics (block-cache hit/miss tickers) for DB
        // observability. Off by default to avoid the per-operation counter
        // overhead; enable with ETHREX_ROCKSDB_STATISTICS=1 on observability
        // nodes. Per-CF size/key/file properties below need no statistics.
        // Parse the value rather than testing presence, so `=0` disables instead of
        // enabling. Accepts a number (`1`/`0`) or a bool (`true`/`false`), since both
        // are what an operator reaches for; anything else warns instead of silently
        // choosing a behaviour.
        let stats_enabled = match std::env::var("ETHREX_ROCKSDB_STATISTICS") {
            Err(_) => false,
            Ok(raw) => {
                let value = raw.trim();
                match value.parse::<u64>().map(|n| n != 0) {
                    Ok(enabled) => enabled,
                    Err(_) => value.parse::<bool>().unwrap_or_else(|_| {
                        warn!(
                            value,
                            "Ignoring unparseable ETHREX_ROCKSDB_STATISTICS; expected 1/0 or true/false"
                        );
                        false
                    }),
                }
            }
        };
        if stats_enabled {
            opts.enable_statistics();
        }

        let compressible_tables = [
            BLOCK_NUMBERS,
            HEADERS,
            BODIES,
            RECEIPTS_V2,
            TRANSACTION_LOCATIONS,
            FULLSYNC_HEADERS,
        ];

        // Open all column families
        let existing_cfs = DBWithThreadMode::<MultiThreaded>::list_cf(&opts, path.as_ref())
            .unwrap_or_else(|_| vec!["default".to_string()]);

        let mut all_cfs_to_open = HashSet::new();
        all_cfs_to_open.extend(existing_cfs.iter().cloned());
        all_cfs_to_open.extend(TABLES.iter().map(|table| table.to_string()));

        // Shared block cache for all column families. With
        // `cache_index_and_filter_blocks(true)` below, this cache holds both data blocks
        // and the index/bloom-filter blocks needed to look them up, so its size is the
        // effective ceiling on RocksDB's resident memory footprint. The caller chooses
        // the size (see the `--rocksdb.block-cache-size` CLI flag); a value that is too
        // small relative to the filter + working-set size will degrade block-import
        // throughput (filter blocks displace data blocks, EVM reads spill to disk).
        //
        // A HyperClockCache rather than an LRU cache: a hit takes no shard mutex, so block
        // execution and the threads warming its reads ahead of it, which look up the same
        // hot blocks at the same time, do not queue behind each other on a shard lock. An
        // estimated entry charge of 0 lets RocksDB size its table as the cache fills.
        let block_cache = Cache::new_hyper_clock_cache(block_cache_size, 0);

        // Configures a CF's block-based table to keep its index and bloom-filter blocks
        // inside the shared (bounded) block cache rather than pinning them per open file.
        //
        // With `max_open_files(-1)` every SST stays open, and RocksDB's default
        // (`cache_index_and_filter_blocks = false`) pins each file's index + filter blocks
        // in heap for the lifetime of the reader. On a large state DB this grows without
        // bound with the number of SST files (on a 490 GB mainnet DB the pinned filters
        // alone reached ~6 GB). Caching them instead bounds total table memory to the block
        // cache size; pinning L0 keeps the hottest level resident to avoid a read-latency cliff.
        let configure_block_cache = |block_opts: &mut BlockBasedOptions| {
            block_opts.set_block_cache(&block_cache);
            block_opts.set_cache_index_and_filter_blocks(true);
            block_opts.set_pin_l0_filter_and_index_blocks_in_cache(true);
        };

        let mut cf_descriptors = Vec::new();
        for cf_name in &all_cfs_to_open {
            let mut cf_opts = Options::default();

            cf_opts.set_level_zero_file_num_compaction_trigger(4);
            cf_opts.set_level_zero_slowdown_writes_trigger(20);
            cf_opts.set_level_zero_stop_writes_trigger(36);

            if compressible_tables.contains(&cf_name.as_str()) {
                cf_opts.set_compression_type(rocksdb::DBCompressionType::Lz4);
            } else {
                cf_opts.set_compression_type(rocksdb::DBCompressionType::None);
            }

            match cf_name.as_str() {
                HEADERS => {
                    cf_opts.set_write_buffer_size(128 * 1024 * 1024); // 128MB
                    cf_opts.set_max_write_buffer_number(4);
                    cf_opts.set_target_file_size_base(256 * 1024 * 1024); // 256MB

                    let mut block_opts = BlockBasedOptions::default();
                    block_opts.set_block_size(32 * 1024); // 32KB blocks
                    // `engine_newPayload` looks a payload's block up by hash before the
                    // block is stored, so for every new block the lookup misses. Without
                    // a filter a miss reads an index and a data block in each level that
                    // could hold the hash; the filter rules those levels out from memory.
                    // About 10 bits per header (some 30 MB on mainnet), kept in the shared
                    // block cache. Only SST files written after this setting carry a
                    // filter, so an existing database gains it as compaction rewrites them.
                    block_opts.set_bloom_filter(10.0, false); // 10 bits per key
                    configure_block_cache(&mut block_opts);
                    cf_opts.set_block_based_table_factory(&block_opts);
                }
                BODIES => {
                    cf_opts.set_write_buffer_size(128 * 1024 * 1024); // 128MB
                    cf_opts.set_max_write_buffer_number(4);
                    cf_opts.set_target_file_size_base(256 * 1024 * 1024); // 256MB

                    let mut block_opts = BlockBasedOptions::default();
                    block_opts.set_block_size(32 * 1024); // 32KB blocks
                    configure_block_cache(&mut block_opts);
                    cf_opts.set_block_based_table_factory(&block_opts);
                }
                CANONICAL_BLOCK_HASHES | BLOCK_NUMBERS => {
                    cf_opts.set_write_buffer_size(64 * 1024 * 1024); // 64MB
                    cf_opts.set_max_write_buffer_number(3);
                    cf_opts.set_target_file_size_base(128 * 1024 * 1024); // 128MB

                    let mut block_opts = BlockBasedOptions::default();
                    block_opts.set_block_size(16 * 1024); // 16KB
                    block_opts.set_bloom_filter(10.0, false);
                    configure_block_cache(&mut block_opts);
                    cf_opts.set_block_based_table_factory(&block_opts);
                }
                TRANSACTION_LOCATIONS => {
                    cf_opts.set_write_buffer_size(64 * 1024 * 1024); // 64MB
                    cf_opts.set_max_write_buffer_number(3);
                    cf_opts.set_target_file_size_base(128 * 1024 * 1024); // 128MB

                    // The write path uses merge_cf instead of read-modify-write,
                    // so the per-tx negative get is gone. The merge operator
                    // folds (block_number, block_hash, index) operands into the
                    // Vec value on read/compaction.
                    cf_opts.set_merge_operator_associative(
                        "tx_locations_merge",
                        tx_locations_merge_op,
                    );

                    // No bloom filter, intentionally. Bloom only accelerates
                    // negative point lookups, and with the merge operator the
                    // hot write path no longer does per-tx gets. The only
                    // remaining negative reads are user `eth_getTransactionByHash`
                    // on missing hashes — rare and not worth the filter's memory
                    // + the implicit "perf depends on this config" coupling.
                    // (Benchmarked: bloom didn't help the RMW variant either,
                    // since deep-level coverage lags and the memtable traversal
                    // floor is unaffected — see PR #6737.)
                    let mut block_opts = BlockBasedOptions::default();
                    block_opts.set_block_size(16 * 1024); // 16KB
                    // Bound this CF's index blocks in the shared cache too (no bloom
                    // here, but index still grows with SST count if pinned in heap).
                    configure_block_cache(&mut block_opts);
                    cf_opts.set_block_based_table_factory(&block_opts);
                }
                ACCOUNT_TRIE_NODES | STORAGE_TRIE_NODES => {
                    cf_opts.set_write_buffer_size(512 * 1024 * 1024); // 512MB
                    cf_opts.set_max_write_buffer_number(6);
                    cf_opts.set_min_write_buffer_number_to_merge(2);
                    cf_opts.set_target_file_size_base(256 * 1024 * 1024); // 256MB
                    // Memtable bloom over whole keys (2% of the write buffer): a point lookup
                    // for a key the memtable does not hold skips its skip-list search. Without
                    // whole-key filtering or a prefix extractor no memtable bloom is built.
                    cf_opts.set_memtable_prefix_bloom_ratio(0.02);
                    cf_opts.set_memtable_whole_key_filtering(true);

                    let mut block_opts = BlockBasedOptions::default();
                    block_opts.set_block_size(16 * 1024); // 16KB
                    block_opts.set_bloom_filter(10.0, false); // 10 bits per key
                    configure_block_cache(&mut block_opts);
                    cf_opts.set_block_based_table_factory(&block_opts);
                }
                ACCOUNT_FLATKEYVALUE | STORAGE_FLATKEYVALUE => {
                    cf_opts.set_write_buffer_size(512 * 1024 * 1024); // 512MB
                    cf_opts.set_max_write_buffer_number(6);
                    cf_opts.set_min_write_buffer_number_to_merge(2);
                    cf_opts.set_target_file_size_base(256 * 1024 * 1024); // 256MB
                    // Memtable bloom over whole keys (2% of the write buffer): a point lookup
                    // for a key the memtable does not hold skips its skip-list search. Without
                    // whole-key filtering or a prefix extractor no memtable bloom is built.
                    cf_opts.set_memtable_prefix_bloom_ratio(0.02);
                    cf_opts.set_memtable_whole_key_filtering(true);

                    let mut block_opts = BlockBasedOptions::default();
                    block_opts.set_block_size(16 * 1024); // 16KB
                    block_opts.set_bloom_filter(10.0, false); // 10 bits per key
                    configure_block_cache(&mut block_opts);
                    cf_opts.set_block_based_table_factory(&block_opts);
                }
                ACCOUNT_CODES | ACCOUNT_CODE_METADATA => {
                    cf_opts.set_write_buffer_size(128 * 1024 * 1024); // 128MB
                    cf_opts.set_max_write_buffer_number(3);
                    cf_opts.set_target_file_size_base(256 * 1024 * 1024); // 256MB

                    if cf_name == ACCOUNT_CODES {
                        cf_opts.set_enable_blob_files(true);
                        // Small bytecodes should go inline (mainly for delegation indicators)
                        cf_opts.set_min_blob_size(32);
                        cf_opts.set_blob_compression_type(rocksdb::DBCompressionType::Lz4);
                    }

                    let mut block_opts = BlockBasedOptions::default();
                    // Both CFs answer exact-key point lookups on the execution read path:
                    // EXT*/CALL* resolve a code hash to its bytecode or its length. The
                    // filter is what pays here, pruning the levels that cannot hold the
                    // hash instead of reading a data block per level to find out.
                    block_opts.set_bloom_filter(10.0, false); // 10 bits per key
                    if cf_name == ACCOUNT_CODES {
                        // With blob files the SST value is only a blob reference, so a
                        // large block buys nothing; page-sized keeps per-get read
                        // amplification down.
                        block_opts.set_block_size(4 * 1024); // 4KB
                        // Lookups here are almost always positive, since the hash comes
                        // from an account that references it. Dropping the last level's
                        // filter is most of the filter memory for no hit-rate loss.
                        cf_opts.set_optimize_filters_for_hits(true);
                    } else {
                        // Metadata rows are 32-byte key + 8-byte length with no blob
                        // indirection, so ~100 of them share a 4KB block and shrinking
                        // the block only multiplies index entries. Keep the 16KB this CF
                        // used before it had an arm of its own.
                        block_opts.set_block_size(16 * 1024); // 16KB
                    }
                    configure_block_cache(&mut block_opts);
                    cf_opts.set_block_based_table_factory(&block_opts);
                }
                RECEIPTS_V2 => {
                    cf_opts.set_write_buffer_size(128 * 1024 * 1024); // 128MB
                    cf_opts.set_max_write_buffer_number(3);
                    cf_opts.set_target_file_size_base(256 * 1024 * 1024); // 256MB

                    let mut block_opts = BlockBasedOptions::default();
                    block_opts.set_block_size(32 * 1024); // 32KB
                    configure_block_cache(&mut block_opts);
                    cf_opts.set_block_based_table_factory(&block_opts);
                }
                _ => {
                    // Default for other CFs
                    cf_opts.set_write_buffer_size(64 * 1024 * 1024); // 64MB
                    cf_opts.set_max_write_buffer_number(3);
                    cf_opts.set_target_file_size_base(128 * 1024 * 1024); // 128MB

                    let mut block_opts = BlockBasedOptions::default();
                    block_opts.set_block_size(16 * 1024);
                    configure_block_cache(&mut block_opts);
                    cf_opts.set_block_based_table_factory(&block_opts);
                }
            }

            cf_descriptors.push(ColumnFamilyDescriptor::new(cf_name, cf_opts));
        }

        let db = DBWithThreadMode::<MultiThreaded>::open_cf_descriptors(
            &opts,
            path.as_ref(),
            cf_descriptors,
        )
        .map_err(|e| StoreError::Custom(format!("Failed to open RocksDB with all CFs: {}", e)))?;

        // Opening replays the WAL into fresh SST files, so every memtable starts empty
        // and every count starts at zero.
        let range_deletes = TABLES
            .iter()
            .map(|&table| (table, AtomicU32::new(0)))
            .collect();

        Ok(Self {
            db: Arc::new(db),
            db_opts: stats_enabled.then(|| std::sync::Mutex::new(opts)),
            range_deletes: Arc::new(range_deletes),
        })
    }

    /// Opens an existing database read-only, for offline inspection.
    ///
    /// Unlike [`Self::open`] it never writes: no file or column family is created or
    /// dropped, the WAL is replayed into memory only, and no flush, compaction or
    /// migration runs. Every column family on disk is opened, so the caller sees what
    /// is there rather than what this binary's [`TABLES`] expects. The view is the
    /// database as of the open: writes a running node makes afterwards are not seen.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let opts = Options::default();
        let existing_cfs = DBWithThreadMode::<MultiThreaded>::list_cf(&opts, path.as_ref())
            .map_err(|e| StoreError::Custom(format!("Failed to list RocksDB CFs: {e}")))?;
        let cf_descriptors = existing_cfs.iter().map(|cf_name| {
            let mut cf_opts = Options::default();
            // Reads of merge operands need the operator that wrote them.
            if cf_name == TRANSACTION_LOCATIONS {
                cf_opts.set_merge_operator_associative("tx_locations_merge", tx_locations_merge_op);
            }
            ColumnFamilyDescriptor::new(cf_name, cf_opts)
        });
        let db = DBWithThreadMode::<MultiThreaded>::open_cf_descriptors_read_only(
            &opts,
            path.as_ref(),
            cf_descriptors,
            false,
        )
        .map_err(|e| StoreError::Custom(format!("Failed to open RocksDB read-only: {e}")))?;
        Ok(Self {
            db: Arc::new(db),
            db_opts: None,
            range_deletes: Arc::new(Default::default()),
        })
    }

    /// Drops column families that exist on disk but are no longer listed in
    /// `TABLES`. Must be called **after** migrations so that migration code
    /// can still read from legacy CFs (e.g. `receipts` during v1→v2).
    pub fn drop_obsolete_cfs(&self, path: impl AsRef<Path>) {
        let opts = Options::default();
        // Best-effort: if we can't list CFs (e.g. fresh DB), skip cleanup silently.
        let existing_cfs =
            DBWithThreadMode::<MultiThreaded>::list_cf(&opts, path.as_ref()).unwrap_or_default();

        for cf_name in &existing_cfs {
            if cf_name != "default" && !TABLES.contains(&cf_name.as_str()) {
                let _ = self
                    .db
                    .drop_cf(cf_name)
                    .inspect(|_| info!("Dropped obsolete column family '{}'", cf_name))
                    .inspect_err(|e|
                        // Log error but don't fail — the database is still usable
                        warn!("Failed to drop obsolete column family '{}': {}", cf_name, e));
            }
        }
    }
}

impl Drop for RocksDBBackend {
    fn drop(&mut self) {
        // When the last reference to the db is dropped, stop background threads
        // See https://github.com/facebook/rocksdb/issues/11349
        if let Some(db) = Arc::get_mut(&mut self.db) {
            db.cancel_all_background_work(true);
        }
    }
}

impl StorageBackend for RocksDBBackend {
    fn clear_table(&self, table: &'static str) -> Result<(), StoreError> {
        let cf = self
            .db
            .cf_handle(table)
            .ok_or_else(|| StoreError::Custom("Column family not found".to_string()))?;

        // One range tombstone up to the last key, which a range end excludes, and a point
        // delete for that key: no per-key buffering, whatever the table holds.
        let last = match self.db.iterator_cf(&cf, rocksdb::IteratorMode::End).next() {
            None => return Ok(()),
            Some(entry) => {
                entry
                    .map_err(|e| StoreError::Custom(format!("RocksDB iterator error: {e}")))?
                    .0
            }
        };
        let mut batch = WriteBatch::default();
        batch.delete_range_cf(&cf, [].as_slice(), &*last);
        batch.delete_cf(&cf, &*last);
        self.db
            .write(batch)
            .map_err(|e| StoreError::Custom(format!("RocksDB batch write error: {}", e)))
    }

    fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        Ok(Arc::new(RocksDBReadTx {
            db: self.db.clone(),
        }))
    }

    fn db_stats(&self) -> Option<crate::api::RocksDbStats> {
        use crate::api::{CfStats, RocksDbStats, tables::TABLES};

        let db_int =
            |name: &str| -> u64 { self.db.property_int_value(name).ok().flatten().unwrap_or(0) };

        let mut cfs = Vec::with_capacity(TABLES.len());
        for &name in TABLES.iter() {
            let Some(cf) = self.db.cf_handle(name) else {
                continue;
            };
            let cf_int = |prop: &str| -> u64 {
                self.db
                    .property_int_value_cf(&cf, prop)
                    .ok()
                    .flatten()
                    .unwrap_or(0)
            };
            let num_files = (0..ROCKSDB_NUM_LEVELS)
                .map(|lvl| cf_int(&format!("rocksdb.num-files-at-level{lvl}")))
                .sum();
            cfs.push(CfStats {
                name: name.to_string(),
                live_sst_bytes: cf_int("rocksdb.live-sst-files-size"),
                total_sst_bytes: cf_int("rocksdb.total-sst-files-size"),
                live_data_bytes: cf_int("rocksdb.estimate-live-data-size"),
                num_keys: cf_int("rocksdb.estimate-num-keys"),
                num_files,
                blob_bytes: cf_int("rocksdb.live-blob-file-size"),
                pending_compaction_bytes: cf_int("rocksdb.estimate-pending-compaction-bytes"),
                memtable_bytes: cf_int("rocksdb.size-all-mem-tables"),
            });
        }

        // Block-cache hit/miss come from RocksDB statistics, only populated when
        // enabled (ETHREX_ROCKSDB_STATISTICS); zero otherwise.
        let (block_cache_hits, block_cache_misses) = self
            .db_opts
            .as_ref()
            .and_then(|o| o.lock().ok().and_then(|o| o.get_statistics()))
            .map(|s| {
                (
                    parse_stats_ticker(&s, "rocksdb.block.cache.hit"),
                    parse_stats_ticker(&s, "rocksdb.block.cache.miss"),
                )
            })
            .unwrap_or((0, 0));

        Some(RocksDbStats {
            cfs,
            block_cache_usage_bytes: db_int("rocksdb.block-cache-usage"),
            block_cache_capacity_bytes: db_int("rocksdb.block-cache-capacity"),
            block_cache_pinned_bytes: db_int("rocksdb.block-cache-pinned-usage"),
            running_compactions: db_int("rocksdb.num-running-compactions"),
            block_cache_hits,
            block_cache_misses,
        })
    }

    fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch + 'static>, StoreError> {
        let batch = WriteBatch::default();

        Ok(Box::new(RocksDBWriteTx {
            db: self.db.clone(),
            batch,
            range_deletes: self.range_deletes.clone(),
            range_deleted_tables: Vec::new(),
        }))
    }

    fn begin_snapshot_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        let db = Box::into_raw(Box::new(self.db.clone()));
        // SAFETY: `db` stays alive at this stable heap address until `RocksDBSnapshotReadTx::drop`
        // drops `snapshot` first and then reclaims `db` via `Box::from_raw`.
        let snapshot = ManuallyDrop::new(unsafe { &*db }.snapshot());
        Ok(Arc::new(RocksDBSnapshotReadTx { db, snapshot }))
    }

    fn get_pinned_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        let cf = self
            .db
            .cf_handle(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {} not found", table)))?;
        match self
            .db
            .get_pinned_cf(&cf, key)
            .map_err(|e| StoreError::Custom(format!("Failed to get from {}: {}", table, e)))?
        {
            Some(slice) => {
                f(slice.as_ref());
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn begin_locked(
        &self,
        table_name: &'static str,
    ) -> Result<Box<dyn StorageLockedView>, StoreError> {
        if self.db.cf_handle(table_name).is_none() {
            return Err(StoreError::Custom(format!(
                "Table {} not found",
                table_name
            )));
        }
        let db = Box::into_raw(Box::new(self.db.clone()));
        // SAFETY: `db` stays alive at this stable heap address until `RocksDBLocked::drop`
        // drops `lock` and `cf` first and then reclaims `db` via `Box::from_raw`.
        let db_ref: &'static Arc<DBWithThreadMode<MultiThreaded>> = unsafe { &*db };
        let Some(cf) = db_ref.cf_handle(table_name) else {
            unsafe {
                drop(Box::from_raw(db));
            }
            return Err(StoreError::Custom(format!(
                "Table {} not found",
                table_name
            )));
        };
        let lock = ManuallyDrop::new(db_ref.snapshot());
        let cf = ManuallyDrop::new(cf);

        Ok(Box::new(RocksDBLocked { db, lock, cf }))
    }

    fn create_checkpoint(&self, path: &Path) -> Result<(), StoreError> {
        let checkpoint = Checkpoint::new(&self.db)
            .map_err(|e| StoreError::Custom(format!("Failed to create checkpoint: {e}")))?;

        checkpoint.create_checkpoint(path).map_err(|e| {
            StoreError::Custom(format!(
                "Failed to create RocksDB checkpoint at {path:?}: {e}"
            ))
        })?;

        Ok(())
    }

    fn flush(&self) -> Result<(), StoreError> {
        // Flush every column family's memtable to an SST file, then sync the WAL.
        // Together these make the next open a clean start: the memtables are
        // durable as SST and the WAL tail (anything still in the log) is fsynced,
        // so RocksDB does not have to replay the WAL on recovery.
        for table in TABLES {
            if let Some(cf) = self.db.cf_handle(table) {
                self.db.flush_cf(&cf).map_err(|e| {
                    StoreError::Custom(format!("RocksDB flush_cf({table}) failed: {e}"))
                })?;
            }
        }
        self.db
            .flush_wal(true)
            .map_err(|e| StoreError::Custom(format!("RocksDB flush_wal failed: {e}")))
    }
}

/// Read-only view for RocksDB
pub struct RocksDBReadTx {
    db: Arc<DBWithThreadMode<MultiThreaded>>,
}

impl StorageReadView for RocksDBReadTx {
    fn get(&self, table: &'static str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let cf = self
            .db
            .cf_handle(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {} not found", table)))?;

        self.db
            .get_cf(&cf, key)
            .map_err(|e| StoreError::Custom(format!("Failed to get from {}: {}", table, e)))
    }

    fn get_pinned_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        let cf = self
            .db
            .cf_handle(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {} not found", table)))?;
        match self
            .db
            .get_pinned_cf(&cf, key)
            .map_err(|e| StoreError::Custom(format!("Failed to get from {}: {}", table, e)))?
        {
            Some(slice) => {
                f(slice.as_ref());
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn warm_multi_get(&self, table: &'static str, keys: &[&[u8]]) -> usize {
        if keys.is_empty() {
            return 0;
        }
        let Some(cf) = self.db.cf_handle(table) else {
            return 0;
        };
        let sorted_input = keys.windows(2).all(|w| w[0] <= w[1]);
        #[cfg_attr(not(feature = "rocksdb-io-uring"), expect(unused_mut))]
        let mut read_opts = ReadOptions::default();
        // The warm path is the only batched read that asks for async I/O.
        #[cfg(feature = "rocksdb-io-uring")]
        read_opts.set_async_io(true);
        run_batched_read(
            keys.len(),
            ReadLane::Speculative,
            || {
                self.db
                    .batched_multi_get_cf_opt(&cf, keys.iter().copied(), sorted_input, &read_opts)
                    .into_iter()
                    .filter(|res| matches!(res, Ok(Some(_))))
                    .count()
            },
            || {
                keys.iter()
                    .filter(|key| matches!(self.db.get_pinned_cf(&cf, key), Ok(Some(_))))
                    .count()
            },
        )
    }

    fn multi_get(
        &self,
        table: &'static str,
        keys: &[&[u8]],
    ) -> Vec<Result<Option<Vec<u8>>, StoreError>> {
        if keys.is_empty() {
            return Vec::new();
        }
        let Some(cf) = self.db.cf_handle(table) else {
            let err_msg = format!("Table {} not found", table);
            return (0..keys.len())
                .map(|_| Err(StoreError::Custom(err_msg.clone())))
                .collect();
        };
        let sorted_input = keys.windows(2).all(|w| w[0] <= w[1]);
        // General reads keep synchronous I/O; only `warm_multi_get` asks for async I/O.
        let read_opts = ReadOptions::default();
        let error = |e: rocksdb::Error| StoreError::Custom(format!("multi_get {}: {}", table, e));
        run_batched_read(
            keys.len(),
            ReadLane::Foreground,
            || {
                self.db
                    .batched_multi_get_cf_opt(&cf, keys.iter().copied(), sorted_input, &read_opts)
                    .into_iter()
                    .map(|res| {
                        res.map(|opt| opt.map(|slice| slice.to_vec()))
                            .map_err(error)
                    })
                    .collect()
            },
            // One batched read sees every key at the same point in time; so do these.
            || {
                let snapshot = self.db.snapshot();
                keys.iter()
                    .map(|key| snapshot.get_cf(&cf, key).map_err(error))
                    .collect()
            },
        )
    }

    fn multi_get_pinned_with(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        f: &mut dyn FnMut(usize, crate::api::PinnedSliceResult<'_>),
    ) {
        if keys.is_empty() {
            return;
        }
        let Some(cf) = self.db.cf_handle(table) else {
            let err_msg = format!("Table {} not found", table);
            for idx in 0..keys.len() {
                f(idx, Err(StoreError::Custom(err_msg.clone())));
            }
            return;
        };
        let sorted_input = keys.windows(2).all(|w| w[0] <= w[1]);
        let read_opts = ReadOptions::default();
        let error = |e: rocksdb::Error| StoreError::Custom(format!("multi_get {}: {}", table, e));
        deliver_batched_read(
            keys.len(),
            f,
            |f| {
                for (idx, res) in self
                    .db
                    .batched_multi_get_cf_opt(&cf, keys.iter().copied(), sorted_input, &read_opts)
                    .into_iter()
                    .enumerate()
                {
                    match res {
                        Ok(value) => f(idx, Ok(value.as_deref())),
                        Err(e) => f(idx, Err(error(e))),
                    }
                }
            },
            || {
                self.db
                    .batched_multi_get_cf_opt(&cf, keys.iter().copied(), sorted_input, &read_opts)
                    .into_iter()
                    .map(|res| {
                        res.map(|opt| opt.map(|slice| slice.to_vec()))
                            .map_err(error)
                    })
                    .collect()
            },
            // One batched read sees every key at the same point in time; so do these.
            |f| {
                let snapshot = self.db.snapshot();
                let mut snapshot_opts = ReadOptions::default();
                snapshot_opts.set_snapshot(&snapshot);
                for (idx, key) in keys.iter().enumerate() {
                    match self.db.get_pinned_cf_opt(&cf, key, &snapshot_opts) {
                        Ok(value) => f(idx, Ok(value.as_deref())),
                        Err(e) => f(idx, Err(error(e))),
                    }
                }
            },
        );
    }

    fn prefix_iterator(
        &self,
        table: &'static str,
        prefix: &[u8],
    ) -> Result<Box<dyn Iterator<Item = PrefixResult> + '_>, StoreError> {
        let cf = self
            .db
            .cf_handle(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {} not found", table)))?;

        let iter = self.db.prefix_iterator_cf(&cf, prefix).map(|result| {
            result.map_err(|e| StoreError::Custom(format!("Failed to iterate: {e}")))
        });
        Ok(Box::new(iter))
    }

    fn first_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        let cf = self
            .db
            .cf_handle(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {table} not found")))?;
        let mut iter = self.db.iterator_cf(&cf, rocksdb::IteratorMode::Start);
        match iter.next() {
            Some(Ok((k, _))) => Ok(Some(k.to_vec())),
            Some(Err(e)) => Err(StoreError::Custom(e.to_string())),
            None => Ok(None),
        }
    }

    fn last_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        let cf = self
            .db
            .cf_handle(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {table} not found")))?;
        let mut iter = self.db.iterator_cf(&cf, rocksdb::IteratorMode::End);
        match iter.next() {
            Some(Ok((k, _))) => Ok(Some(k.to_vec())),
            Some(Err(e)) => Err(StoreError::Custom(e.to_string())),
            None => Ok(None),
        }
    }
}

/// Write batch for RocksDB
pub struct RocksDBWriteTx {
    /// Database reference for writing
    db: Arc<DBWithThreadMode<MultiThreaded>>,
    /// Write batch for accumulating changes
    batch: WriteBatch,
    /// The backend's per-table range-delete counts.
    range_deletes: Arc<RangeDeleteCounts>,
    /// Tables of the range deletes staged in `batch`, one element per delete.
    range_deleted_tables: Vec<&'static str>,
}

impl RocksDBWriteTx {
    /// Adds the batch's range deletes to the per-table counts and starts a flush of
    /// every table that reached [`MAX_RANGE_DELETES_BEFORE_FLUSH`]. The flush does not
    /// wait: the batch is already durable in the WAL, and a failed or late flush is
    /// retried on the next range delete to that table.
    fn count_range_deletes(&mut self) {
        for table in self.range_deleted_tables.drain(..) {
            let Some(count) = self.range_deletes.get(table) else {
                continue;
            };
            if count.fetch_add(1, Ordering::Relaxed) + 1 < MAX_RANGE_DELETES_BEFORE_FLUSH {
                continue;
            }
            let Some(cf) = self.db.cf_handle(table) else {
                continue;
            };
            let mut flush_opts = rocksdb::FlushOptions::default();
            flush_opts.set_wait(false);
            match self.db.flush_cf_opt(&cf, &flush_opts) {
                Ok(()) => count.store(0, Ordering::Relaxed),
                Err(e) => warn!("Failed to flush {table} after range deletes: {e}"),
            }
        }
    }
}

impl StorageWriteBatch for RocksDBWriteTx {
    fn put(&mut self, table: &'static str, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        let cf = self
            .db
            .cf_handle(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {table:?} not found")))?;
        self.batch.put_cf(&cf, key, value);
        Ok(())
    }

    /// Stores multiple key-value pairs in a single table.
    /// Changes are accumulated in the batch and written atomically on commit.
    fn put_batch(
        &mut self,
        table: &'static str,
        batch: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<(), StoreError> {
        let cf = self
            .db
            .cf_handle(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {table:?} not found")))?;

        for (key, value) in batch {
            self.batch.put_cf(&cf, key, value);
        }
        Ok(())
    }

    fn delete(&mut self, table: &'static str, key: &[u8]) -> Result<(), StoreError> {
        let cf = self
            .db
            .cf_handle(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {} not found", table)))?;

        self.batch.delete_cf(&cf, key);
        Ok(())
    }

    fn delete_range(
        &mut self,
        table: &'static str,
        start: &[u8],
        end: &[u8],
    ) -> Result<(), StoreError> {
        let cf = self
            .db
            .cf_handle(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {table:?} not found")))?;
        self.batch.delete_range_cf(&cf, start, end);
        self.range_deleted_tables.push(table);
        Ok(())
    }

    fn merge(&mut self, table: &'static str, key: &[u8], operand: &[u8]) -> Result<(), StoreError> {
        // Only TRANSACTION_LOCATIONS has a merge operator registered. Merging on
        // any other CF would enqueue an operand RocksDB can't resolve, deferring
        // the failure to read/compaction time where it's hard to diagnose — so
        // fail fast here instead.
        if table != TRANSACTION_LOCATIONS {
            return Err(StoreError::Custom(format!(
                "merge not supported for table {table} (no merge operator registered)"
            )));
        }
        let cf = self
            .db
            .cf_handle(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {} not found", table)))?;

        self.batch.merge_cf(&cf, key, operand);
        Ok(())
    }

    fn commit(&mut self) -> Result<(), StoreError> {
        // Take ownership of the batch (replaces it with an empty one) since db.write() consumes it
        let batch = std::mem::take(&mut self.batch);
        self.db
            .write(batch)
            .map_err(|e| StoreError::Custom(format!("Failed to commit batch: {}", e)))?;
        self.count_range_deletes();
        Ok(())
    }
}

/// Read view over a RocksDB snapshot: every read sees the database as it was
/// when the view was opened, across all tables.
pub struct RocksDBSnapshotReadTx {
    /// Owning raw pointer from `Box::into_raw` so `snapshot` can borrow it for `'static`
    /// while preserving deallocation provenance for `Box::from_raw` in `Drop`.
    db: *mut Arc<DBWithThreadMode<MultiThreaded>>,
    /// Released in `Drop` before `db` is reclaimed.
    snapshot: ManuallyDrop<SnapshotWithThreadMode<'static, DBWithThreadMode<MultiThreaded>>>,
}

// SAFETY: `db` uniquely owns a heap-allocated `Arc<DBWithThreadMode<MultiThreaded>>` (which is
// `Send + Sync`) and is only deallocated in `Drop` after `snapshot` is dropped.
unsafe impl Send for RocksDBSnapshotReadTx {}
unsafe impl Sync for RocksDBSnapshotReadTx {}

impl RocksDBSnapshotReadTx {
    fn db_ref(&self) -> &Arc<DBWithThreadMode<MultiThreaded>> {
        // SAFETY: `self.db` remains valid until `Drop`.
        unsafe { &*self.db }
    }

    fn cf(&self, table: &'static str) -> Result<Arc<rocksdb::BoundColumnFamily<'_>>, StoreError> {
        self.db_ref()
            .cf_handle(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {table} not found")))
    }

    fn first_key_in(
        &self,
        table: &'static str,
        mode: rocksdb::IteratorMode,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let cf = self.cf(table)?;
        match self.snapshot.iterator_cf(&cf, mode).next() {
            Some(Ok((k, _))) => Ok(Some(k.to_vec())),
            Some(Err(e)) => Err(StoreError::Custom(e.to_string())),
            None => Ok(None),
        }
    }
}

impl StorageReadView for RocksDBSnapshotReadTx {
    fn get(&self, table: &'static str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let cf = self.cf(table)?;
        self.snapshot
            .get_cf(&cf, key)
            .map_err(|e| StoreError::Custom(format!("Failed to get from {table}: {e}")))
    }

    fn get_pinned_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        let cf = self.cf(table)?;
        let mut read_opts = ReadOptions::default();
        read_opts.set_snapshot(&self.snapshot);
        match self
            .db_ref()
            .get_pinned_cf_opt(&cf, key, &read_opts)
            .map_err(|e| StoreError::Custom(format!("Failed to get from {table}: {e}")))?
        {
            Some(slice) => {
                f(slice.as_ref());
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn multi_get(
        &self,
        table: &'static str,
        keys: &[&[u8]],
    ) -> Vec<Result<Option<Vec<u8>>, StoreError>> {
        if keys.is_empty() {
            return Vec::new();
        }
        let cf = match self.cf(table) {
            Ok(cf) => cf,
            Err(e) => {
                let err_msg = e.to_string();
                return (0..keys.len())
                    .map(|_| Err(StoreError::Custom(err_msg.clone())))
                    .collect();
            }
        };
        let sorted_input = keys.windows(2).all(|w| w[0] <= w[1]);
        let mut read_opts = ReadOptions::default();
        read_opts.set_snapshot(&self.snapshot);
        let error = |e: rocksdb::Error| StoreError::Custom(format!("multi_get {table}: {e}"));
        run_batched_read(
            keys.len(),
            ReadLane::Foreground,
            || {
                self.db_ref()
                    .batched_multi_get_cf_opt(&cf, keys.iter().copied(), sorted_input, &read_opts)
                    .into_iter()
                    .map(|res| {
                        res.map(|opt| opt.map(|slice| slice.to_vec()))
                            .map_err(error)
                    })
                    .collect()
            },
            || {
                keys.iter()
                    .map(|key| self.snapshot.get_cf(&cf, key).map_err(error))
                    .collect()
            },
        )
    }

    fn multi_get_pinned_with(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        f: &mut dyn FnMut(usize, crate::api::PinnedSliceResult<'_>),
    ) {
        if keys.is_empty() {
            return;
        }
        let cf = match self.cf(table) {
            Ok(cf) => cf,
            Err(e) => {
                let err_msg = e.to_string();
                for idx in 0..keys.len() {
                    f(idx, Err(StoreError::Custom(err_msg.clone())));
                }
                return;
            }
        };
        let sorted_input = keys.windows(2).all(|w| w[0] <= w[1]);
        let mut read_opts = ReadOptions::default();
        read_opts.set_snapshot(&self.snapshot);
        let error = |e: rocksdb::Error| StoreError::Custom(format!("multi_get {table}: {e}"));
        deliver_batched_read(
            keys.len(),
            f,
            |f| {
                for (idx, res) in self
                    .db_ref()
                    .batched_multi_get_cf_opt(&cf, keys.iter().copied(), sorted_input, &read_opts)
                    .into_iter()
                    .enumerate()
                {
                    match res {
                        Ok(value) => f(idx, Ok(value.as_deref())),
                        Err(e) => f(idx, Err(error(e))),
                    }
                }
            },
            || {
                self.db_ref()
                    .batched_multi_get_cf_opt(&cf, keys.iter().copied(), sorted_input, &read_opts)
                    .into_iter()
                    .map(|res| {
                        res.map(|opt| opt.map(|slice| slice.to_vec()))
                            .map_err(error)
                    })
                    .collect()
            },
            |f| {
                for (idx, key) in keys.iter().enumerate() {
                    match self.db_ref().get_pinned_cf_opt(&cf, key, &read_opts) {
                        Ok(value) => f(idx, Ok(value.as_deref())),
                        Err(e) => f(idx, Err(error(e))),
                    }
                }
            },
        );
    }

    fn prefix_iterator(
        &self,
        table: &'static str,
        prefix: &[u8],
    ) -> Result<Box<dyn Iterator<Item = PrefixResult> + '_>, StoreError> {
        let cf = self.cf(table)?;
        // A plain seek, as `RocksDBReadTx::prefix_iterator` (no prefix extractor).
        let iter = self
            .snapshot
            .iterator_cf(
                &cf,
                rocksdb::IteratorMode::From(prefix, rocksdb::Direction::Forward),
            )
            .map(|result| {
                result.map_err(|e| StoreError::Custom(format!("Failed to iterate: {e}")))
            });
        Ok(Box::new(iter))
    }

    fn first_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        self.first_key_in(table, rocksdb::IteratorMode::Start)
    }

    fn last_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        self.first_key_in(table, rocksdb::IteratorMode::End)
    }
}

impl Drop for RocksDBSnapshotReadTx {
    fn drop(&mut self) {
        // SAFETY: the snapshot borrows `db`, so it is released first; `db` was
        // allocated via `Box::into_raw` in `begin_snapshot_read` and is reclaimed only here.
        unsafe {
            ManuallyDrop::drop(&mut self.snapshot);
            drop(Box::from_raw(self.db));
        }
    }
}

/// Locked snapshot for RocksDB
/// This is used for batch read operations in snap sync
pub struct RocksDBLocked {
    /// Owning raw pointer from `Box::into_raw` so `lock` and `cf` can borrow it for `'static`
    /// while preserving deallocation provenance for `Box::from_raw` in `Drop`.
    db: *mut Arc<DBWithThreadMode<MultiThreaded>>,
    /// Snapshot/locked transaction; released in `Drop` before `db` is reclaimed.
    lock: ManuallyDrop<SnapshotWithThreadMode<'static, DBWithThreadMode<MultiThreaded>>>,
    /// Column family handle; released in `Drop` before `db` is reclaimed.
    cf: ManuallyDrop<Arc<rocksdb::BoundColumnFamily<'static>>>,
}

// SAFETY: `db` uniquely owns a heap-allocated `Arc<DBWithThreadMode<MultiThreaded>>` (which is
// `Send + Sync`), and `lock`/`cf` are dropped before `db` in `Drop`.
unsafe impl Send for RocksDBLocked {}
unsafe impl Sync for RocksDBLocked {}

impl StorageLockedView for RocksDBLocked {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.lock
            .get_cf(&*self.cf, key)
            .map_err(|e| StoreError::Custom(format!("Failed to get:{e:?}")))
    }
}

impl Drop for RocksDBLocked {
    fn drop(&mut self) {
        // SAFETY: `lock` and `cf` borrow `db`, so they must be dropped before `db` is reclaimed.
        unsafe {
            ManuallyDrop::drop(&mut self.lock);
            ManuallyDrop::drop(&mut self.cf);
            drop(Box::from_raw(self.db));
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::store::encode_tx_location_operand;
    use ethrex_common::H256;
    use ethrex_common::types::{BlockHash, BlockNumber, Index};
    use ethrex_rlp::decode::RLPDecode;

    /// A column family that receives only range deletes SHALL be flushed once its
    /// memtable holds `MAX_RANGE_DELETES_BEFORE_FLUSH` of them. Without the limit
    /// nothing else would flush it: the deletes are far too small to fill the
    /// write buffer, so they would pile up in the memtable and the WAL.
    #[test]
    fn range_deletes_alone_trigger_a_flush() {
        use crate::api::tables::STATE_HISTORY;

        let dir = tempfile::tempdir().unwrap();
        let backend =
            RocksDBBackend::open(dir.path(), crate::store::MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES)
                .unwrap();
        let cf = backend.db.cf_handle(STATE_HISTORY).unwrap();
        let sst_bytes = || {
            backend
                .db
                .property_int_value_cf(&cf, "rocksdb.live-sst-files-size")
                .unwrap()
                .unwrap_or(0)
        };
        assert_eq!(sst_bytes(), 0);

        for end in 1..=u64::from(MAX_RANGE_DELETES_BEFORE_FLUSH) {
            let mut tx = backend.begin_write().unwrap();
            tx.delete_range(STATE_HISTORY, &0u64.to_be_bytes(), &end.to_be_bytes())
                .unwrap();
            tx.commit().unwrap();
        }

        // The flush runs in the background once the memtable is marked for it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while sst_bytes() == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "range deletes never triggered a flush"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// The `HEADERS` SST files carry a bloom filter, so looking up the hash of a block
    /// that is not stored is answered without reading their data blocks. `BODIES`,
    /// read only for stored blocks, stays without one.
    #[test]
    fn headers_sst_files_carry_a_bloom_filter() {
        let dir = tempfile::tempdir().unwrap();
        let backend =
            RocksDBBackend::open(dir.path(), crate::store::MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES)
                .unwrap();
        let filtered_keys = |table: &'static str| {
            let cf = backend.db.cf_handle(table).unwrap();
            let mut tx = backend.begin_write().unwrap();
            tx.put(table, H256::repeat_byte(1).as_bytes(), b"value")
                .unwrap();
            tx.commit().unwrap();
            backend.db.flush_cf(&cf).unwrap();
            backend
                .db
                .property_value_cf(&cf, "rocksdb.aggregated-table-properties")
                .unwrap()
                .unwrap_or_default()
        };

        // The aggregated properties do not name the policy, but count the keys
        // each table's filter holds.
        let headers = filtered_keys(HEADERS);
        assert!(headers.contains("# entries for filter=1;"), "{headers}");
        let bodies = filtered_keys(BODIES);
        assert!(bodies.contains("# entries for filter=0;"), "{bodies}");

        // A hash that was never stored is still a clean miss.
        let read = backend.begin_read().unwrap();
        assert!(
            read.get(HEADERS, H256::repeat_byte(2).as_bytes())
                .unwrap()
                .is_none()
        );
    }

    /// HEADERS files written without a filter, as before this change, SHALL read back
    /// under the current options and gain a filter when compacted; HEADERS files written
    /// with one SHALL read back under the previous options, as after a rollback.
    #[test]
    fn headers_read_back_across_the_filter_change_in_both_directions() {
        // The previous HEADERS options: BODIES's 32 KB blocks, no filter.
        fn open_with_previous_options(path: &Path) -> DBWithThreadMode<MultiThreaded> {
            let mut db_opts = Options::default();
            db_opts.create_if_missing(true);
            db_opts.create_missing_column_families(true);
            let descriptors = TABLES.iter().copied().chain(["default"]).map(|table| {
                let mut cf_opts = Options::default();
                if table == TRANSACTION_LOCATIONS {
                    cf_opts.set_merge_operator_associative(
                        "tx_locations_merge",
                        tx_locations_merge_op,
                    );
                }
                if table == ACCOUNT_CODES {
                    cf_opts.set_enable_blob_files(true);
                    cf_opts.set_min_blob_size(32);
                }
                if table == HEADERS {
                    let mut block_opts = BlockBasedOptions::default();
                    block_opts.set_block_size(32 * 1024);
                    cf_opts.set_block_based_table_factory(&block_opts);
                }
                ColumnFamilyDescriptor::new(table, cf_opts)
            });
            DBWithThreadMode::<MultiThreaded>::open_cf_descriptors(&db_opts, path, descriptors)
                .unwrap()
        }
        fn header(n: u64) -> (Vec<u8>, Vec<u8>) {
            (
                H256::from_low_u64_be(n).as_bytes().to_vec(),
                vec![n as u8; 512],
            )
        }
        // How many keys the HEADERS files' filters hold, over all of them.
        fn filtered_keys(db: &DBWithThreadMode<MultiThreaded>) -> u64 {
            let cf = db.cf_handle(HEADERS).unwrap();
            db.property_value_cf(&cf, "rocksdb.aggregated-table-properties")
                .unwrap()
                .unwrap_or_default()
                .split(';')
                .find_map(|field| field.trim().strip_prefix("# entries for filter="))
                .map_or(0, |count| count.parse().unwrap())
        }
        let absent = H256::from_low_u64_be(1_000);

        let dir = tempfile::tempdir().unwrap();
        {
            let db = open_with_previous_options(dir.path());
            let cf = db.cf_handle(HEADERS).unwrap();
            for n in 0..100 {
                let (key, value) = header(n);
                db.put_cf(&cf, key, value).unwrap();
            }
            db.flush_cf(&cf).unwrap();
            assert_eq!(filtered_keys(&db), 0);
        }
        {
            let backend =
                RocksDBBackend::open(dir.path(), crate::store::MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES)
                    .unwrap();
            let read_all = |count: u64| {
                let read = backend.begin_read().unwrap();
                for n in 0..count {
                    let (key, value) = header(n);
                    assert_eq!(read.get(HEADERS, &key).unwrap(), Some(value), "header {n}");
                }
                assert!(read.get(HEADERS, absent.as_bytes()).unwrap().is_none());
            };
            read_all(100);
            let mut tx = backend.begin_write().unwrap();
            for n in 100..200 {
                let (key, value) = header(n);
                tx.put(HEADERS, &key, &value).unwrap();
            }
            tx.commit().unwrap();
            let cf = backend.db.cf_handle(HEADERS).unwrap();
            backend.db.flush_cf(&cf).unwrap();
            assert_eq!(filtered_keys(&backend.db), 100);
            // Rewrite every file, as compaction eventually does; a plain full compaction
            // would only move the files down and keep their filters as they were.
            let mut compact = rocksdb::CompactOptions::default();
            compact.set_bottommost_level_compaction(rocksdb::BottommostLevelCompaction::Force);
            backend
                .db
                .compact_range_cf_opt(&cf, None::<&[u8]>, None::<&[u8]>, &compact);
            assert_eq!(filtered_keys(&backend.db), 200);
            read_all(200);
        }
        {
            let db = open_with_previous_options(dir.path());
            let cf = db.cf_handle(HEADERS).unwrap();
            for n in 0..200 {
                let (key, value) = header(n);
                assert_eq!(db.get_cf(&cf, key).unwrap(), Some(value), "header {n}");
            }
            assert!(db.get_cf(&cf, absent.as_bytes()).unwrap().is_none());
        }
    }

    /// End-to-end guard for the associative merge operator at the real RocksDB
    /// layer: write many operands for the same key, each flushed into its own
    /// SST file, then force a compaction (which exercises the merge operator,
    /// including PartialMerge). Before the operand/value format fix this dropped
    /// entries during compaction (observed as 1664 silent drops on mainnet).
    #[test]
    fn merge_operator_survives_flush_and_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let backend =
            RocksDBBackend::open(dir.path(), crate::store::MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES)
                .unwrap();
        let cf = backend.db.cf_handle(TRANSACTION_LOCATIONS).unwrap();

        let tx_hash = H256::from_low_u64_be(0xabcd);
        let entries: Vec<(BlockNumber, BlockHash, Index)> = (0..6u64)
            .map(|i| (100 + i, H256::from_low_u64_be(0x10 + i), i))
            .collect();

        // Each operand in its own committed batch + flush → separate SST files.
        for (bn, bh, idx) in &entries {
            let mut tx = backend.begin_write().unwrap();
            tx.merge(
                TRANSACTION_LOCATIONS,
                tx_hash.as_bytes(),
                &encode_tx_location_operand(*bn, *bh, *idx),
            )
            .unwrap();
            tx.commit().unwrap();
            backend.db.flush_cf(&cf).unwrap();
        }

        // Force compaction — consolidates operands across the SST files.
        backend
            .db
            .compact_range_cf(&cf, None::<&[u8]>, None::<&[u8]>);

        let read = backend.begin_read().unwrap();
        let bytes = read
            .get(TRANSACTION_LOCATIONS, tx_hash.as_bytes())
            .unwrap()
            .expect("key must exist after merge + compaction");
        let mut got = <Vec<(BlockNumber, BlockHash, Index)>>::decode(&bytes).unwrap();
        got.sort();
        let mut want = entries;
        want.sort();
        assert_eq!(got, want, "no entries may be dropped through compaction");
    }

    /// Same-block_hash operands must dedupe to the latest, even across a
    /// flush+compaction boundary.
    #[test]
    fn merge_operator_dedupes_across_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let backend =
            RocksDBBackend::open(dir.path(), crate::store::MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES)
                .unwrap();
        let cf = backend.db.cf_handle(TRANSACTION_LOCATIONS).unwrap();

        let tx_hash = H256::from_low_u64_be(0x1234);
        let bh = H256::from_low_u64_be(0xaa);
        // Same block_hash written twice (e.g. re-import); later index must win.
        for idx in [3u64, 7u64] {
            let mut tx = backend.begin_write().unwrap();
            tx.merge(
                TRANSACTION_LOCATIONS,
                tx_hash.as_bytes(),
                &encode_tx_location_operand(200, bh, idx),
            )
            .unwrap();
            tx.commit().unwrap();
            backend.db.flush_cf(&cf).unwrap();
        }
        backend
            .db
            .compact_range_cf(&cf, None::<&[u8]>, None::<&[u8]>);

        let read = backend.begin_read().unwrap();
        let bytes = read
            .get(TRANSACTION_LOCATIONS, tx_hash.as_bytes())
            .unwrap()
            .unwrap();
        let got = <Vec<(BlockNumber, BlockHash, Index)>>::decode(&bytes).unwrap();
        assert_eq!(
            got,
            vec![(200, bh, 7)],
            "later write for same block_hash wins"
        );
    }

    /// The database SHALL tell the kernel that its SST files are read at random.
    #[test]
    fn sst_files_are_opened_for_random_reads() {
        let dir = tempfile::tempdir().unwrap();
        drop(
            RocksDBBackend::open(dir.path(), crate::store::MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES)
                .unwrap(),
        );
        // RocksDB writes an OPTIONS file on every open from the options it applied.
        let options_file = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("OPTIONS-"))
            })
            .max()
            .expect("an OPTIONS file");
        let options = std::fs::read_to_string(options_file).unwrap();
        assert!(
            options
                .lines()
                .any(|line| line.trim() == "advise_random_on_open=true"),
            "{options}"
        );
    }

    /// Key `index` of reader `reader`'s range. Ranges of different readers are disjoint,
    /// and every range sorts after the previous reader's.
    pub(crate) fn reader_key(reader: usize, index: usize) -> [u8; 16] {
        let mut key = [0u8; 16];
        key[..8].copy_from_slice(&(reader as u64).to_be_bytes());
        key[8..].copy_from_slice(&(index as u64).to_be_bytes());
        key
    }

    /// A 512-byte value that does not compress, so a data block holds only a few values and
    /// each reader's range spans data blocks of its own.
    pub(crate) fn reader_value(reader: usize, index: usize) -> Vec<u8> {
        let mut state = ((reader as u64) << 32) | index as u64 | 1;
        (0..512)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect()
    }

    /// Opens a backend whose `table` holds `readers` disjoint ranges of `keys_per_reader`
    /// keys, flushed to SST files so reads go to disk.
    fn backend_with_reader_ranges(
        dir: &Path,
        table: &'static str,
        readers: usize,
        keys_per_reader: usize,
    ) -> RocksDBBackend {
        let backend =
            RocksDBBackend::open(dir, crate::store::MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES).unwrap();
        let mut tx = backend.begin_write().unwrap();
        for reader in 0..readers {
            for index in 0..keys_per_reader {
                tx.put(
                    table,
                    &reader_key(reader, index),
                    &reader_value(reader, index),
                )
                .unwrap();
            }
        }
        tx.commit().unwrap();
        backend.flush().unwrap();
        backend
    }

    fn values(results: Vec<Result<Option<Vec<u8>>, StoreError>>) -> Vec<Option<Vec<u8>>> {
        results.into_iter().map(Result::unwrap).collect()
    }

    /// Every batched read SHALL return each key's value in input order, and `None` for a key
    /// that is absent, whether it reads the latest state or a snapshot.
    #[test]
    fn batched_reads_return_each_value_in_input_order() {
        use crate::api::tables::STORAGE_FLATKEYVALUE;

        let _serial = RING_COUNT.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_with_reader_ranges(dir.path(), STORAGE_FLATKEYVALUE, 4, 32);
        let mut keys: Vec<[u8; 16]> = (0..4)
            .flat_map(|reader| (0..32).map(move |index| reader_key(reader, index)))
            .collect();
        keys.push(reader_key(9, 0));
        keys.reverse();
        let keys: Vec<&[u8]> = keys.iter().map(|key| key.as_slice()).collect();

        let latest = backend.begin_read().unwrap();
        let expected: Vec<Option<Vec<u8>>> = keys
            .iter()
            .map(|key| latest.get(STORAGE_FLATKEYVALUE, key).unwrap())
            .collect();
        assert_eq!(expected.iter().filter(|value| value.is_some()).count(), 128);

        assert_eq!(
            values(latest.multi_get(STORAGE_FLATKEYVALUE, &keys)),
            expected
        );
        let snapshot = backend.begin_snapshot_read().unwrap();
        assert_eq!(
            values(snapshot.multi_get(STORAGE_FLATKEYVALUE, &keys)),
            expected
        );
        assert_eq!(latest.warm_multi_get(STORAGE_FLATKEYVALUE, &keys), 128);
    }

    /// A batched read that falls back to point reads SHALL return what the batched read
    /// returns, and its latest-state variant SHALL read every key at one point in time.
    #[cfg(feature = "rocksdb-io-uring")]
    #[test]
    fn point_read_fallback_returns_what_the_batched_read_returns() {
        use crate::api::tables::STORAGE_FLATKEYVALUE;

        let _serial = RING_COUNT.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_with_reader_ranges(dir.path(), STORAGE_FLATKEYVALUE, 4, 32);
        let mut keys: Vec<[u8; 16]> = (0..4)
            .flat_map(|reader| (0..32).map(move |index| reader_key(reader, index)))
            .collect();
        keys.push(reader_key(9, 0));
        let keys: Vec<&[u8]> = keys.iter().map(|key| key.as_slice()).collect();
        let latest = backend.begin_read().unwrap();
        let snapshot = backend.begin_snapshot_read().unwrap();
        let batched = values(latest.multi_get(STORAGE_FLATKEYVALUE, &keys));

        batched_reads::force_point_reads(true);
        let from_latest = values(latest.multi_get(STORAGE_FLATKEYVALUE, &keys));
        let from_snapshot = values(snapshot.multi_get(STORAGE_FLATKEYVALUE, &keys));
        let warmed = latest.warm_multi_get(STORAGE_FLATKEYVALUE, &keys);
        batched_reads::force_point_reads(false);

        assert_eq!(from_latest, batched);
        assert_eq!(from_snapshot, batched);
        assert_eq!(warmed, 128);
    }

    mod read_pool {
        use super::super::ReadLane;
        use super::super::batched_reads::{ReadPool, reads_inline};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc::channel;
        use std::time::{Duration, Instant};

        fn pool(threads: usize, max_reads: usize, max_keys: usize) -> &'static ReadPool {
            Box::leak(Box::new(ReadPool::new(
                "test-read",
                threads,
                max_reads,
                max_keys,
            )))
        }

        /// Polls `condition` for up to five seconds.
        fn eventually(condition: impl Fn() -> bool) -> bool {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if condition() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            condition()
        }

        /// Foreground reads SHALL run before queued speculative reads, which may occupy at
        /// most half of the pool's threads.
        #[test]
        fn foreground_reads_overtake_queued_speculative_reads() {
            let pool = pool(2, 16, 1 << 16);
            let (started, speculative_started) = channel();
            let (release, released) = channel::<()>();
            let released = std::sync::Mutex::new(released);
            let second_ran = AtomicBool::new(false);
            std::thread::scope(|scope| {
                let (started, released) = (&started, &released);
                let first = scope.spawn(move || {
                    pool.run(1, ReadLane::Speculative, || {
                        started.send(()).unwrap();
                        released.lock().unwrap().recv().unwrap();
                    })
                });
                speculative_started.recv().unwrap();
                let second_ran = &second_ran;
                let second = scope.spawn(move || {
                    pool.run(1, ReadLane::Speculative, || {
                        second_ran.store(true, Ordering::SeqCst)
                    })
                });
                assert!(eventually(|| pool.outstanding_reads() == 2));

                assert_eq!(pool.run(1, ReadLane::Foreground, || 7), Some(7));
                assert!(
                    !second_ran.load(Ordering::SeqCst),
                    "a speculative read took the thread kept for foreground reads"
                );

                release.send(()).unwrap();
                first.join().unwrap().unwrap();
                second.join().unwrap().unwrap();
            });
            assert!(second_ran.load(Ordering::SeqCst));
        }

        /// The pool SHALL hold at most its read limit of reads, speculative reads at most half
        /// of it; a read over the limit waits until one finishes.
        #[test]
        fn reads_over_the_limit_wait_for_room() {
            let pool = pool(1, 4, 1 << 16);
            let (started, running) = channel();
            let (release, released) = channel::<()>();
            let released = std::sync::Mutex::new(released);
            std::thread::scope(|scope| {
                let (started, released) = (&started, &released);
                let blocking = scope.spawn(move || {
                    pool.run(1, ReadLane::Foreground, || {
                        started.send(()).unwrap();
                        released.lock().unwrap().recv().unwrap();
                    })
                });
                running.recv().unwrap();
                let first_speculative =
                    scope.spawn(move || pool.run(1, ReadLane::Speculative, || ()));
                assert!(eventually(|| pool.outstanding_reads() == 2));
                let second_speculative =
                    scope.spawn(move || pool.run(1, ReadLane::Speculative, || ()));
                let foreground = scope.spawn(move || pool.run(1, ReadLane::Foreground, || ()));
                assert!(eventually(|| pool.outstanding_reads() == 3));
                std::thread::sleep(Duration::from_millis(100));
                assert_eq!(
                    pool.outstanding_reads(),
                    3,
                    "a speculative read was admitted past half of the read limit"
                );

                release.send(()).unwrap();
                for read in [blocking, first_speculative, second_speculative, foreground] {
                    read.join().unwrap().unwrap();
                }
            });
            assert_eq!(pool.outstanding_reads(), 0);
        }

        /// A read SHALL give back its share of the pool's limits before its caller has the
        /// result: once `run` returns the read no longer counts, so the next read is admitted at
        /// once even at the limit.
        #[test]
        fn a_read_no_longer_counts_once_its_caller_has_the_result() {
            let pool = pool(1, 1, 1 << 16);
            for _ in 0..2_000 {
                assert_eq!(pool.run(1, ReadLane::Foreground, || 7), Some(7));
                assert_eq!(pool.outstanding_reads(), 0);
            }
            // A read that panics gives its share back too.
            let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                pool.run(1, ReadLane::Speculative, || -> u8 { panic!("read failed") })
            }));
            assert!(panicked.is_err());
            assert_eq!(pool.outstanding_reads(), 0);
        }

        /// The keys of the reads in the pool SHALL stay within its key limit, except for a
        /// single read larger than the limit, which runs once nothing else is outstanding.
        #[test]
        fn reads_over_the_key_limit_wait_for_room() {
            let pool = pool(2, 16, 10);
            let (started, running) = channel();
            let (release, released) = channel::<()>();
            let released = std::sync::Mutex::new(released);
            std::thread::scope(|scope| {
                let (started, released) = (&started, &released);
                let blocking = scope.spawn(move || {
                    pool.run(8, ReadLane::Foreground, || {
                        started.send(()).unwrap();
                        released.lock().unwrap().recv().unwrap();
                    })
                });
                running.recv().unwrap();
                let waiting = scope.spawn(move || pool.run(5, ReadLane::Foreground, || ()));
                std::thread::sleep(Duration::from_millis(100));
                assert_eq!(
                    pool.outstanding_reads(),
                    1,
                    "a read was admitted past the key limit"
                );
                release.send(()).unwrap();
                blocking.join().unwrap().unwrap();
                waiting.join().unwrap().unwrap();
            });
            assert_eq!(pool.run(50, ReadLane::Foreground, || 1), Some(1));
        }

        /// A panic in a read SHALL resume on its caller, and the pool SHALL keep serving.
        #[test]
        fn a_panicking_read_resumes_on_the_caller() {
            let pool = pool(1, 4, 1 << 16);
            let panicked = std::panic::catch_unwind(|| {
                pool.run(1, ReadLane::Foreground, || -> u8 { panic!("read failed") })
            });
            assert!(panicked.is_err());
            assert_eq!(pool.run(1, ReadLane::Foreground, || 3), Some(3));
        }

        /// A batched read issued on a pool thread SHALL run on that thread, so a read nested
        /// in another never waits for the pool it occupies.
        #[test]
        fn pool_threads_run_batched_reads_themselves() {
            let pool = pool(1, 4, 1 << 16);
            assert_eq!(pool.run(1, ReadLane::Foreground, reads_inline), Some(true));
        }
    }

    /// The `io_uring` instances open in this process.
    #[cfg(all(target_os = "linux", feature = "rocksdb-io-uring"))]
    pub(crate) fn io_uring_rings() -> usize {
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(Result::ok)
            .filter(|fd| {
                std::fs::read_link(fd.path())
                    .is_ok_and(|target| target.to_string_lossy().contains("io_uring"))
            })
            .count()
    }

    /// A pinned batched read SHALL hand its callback every key once, with the value a copying
    /// batched read returns for it, whether the batch is read on a thread that may keep a ring,
    /// handed to the batched-read threads, or read with point reads, through a live and a
    /// snapshot view.
    #[test]
    fn pinned_batched_reads_deliver_every_key_once_on_every_route() {
        let _serial = RING_COUNT.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_with_reader_ranges(dir.path(), STORAGE_FLATKEYVALUE, 1, 6);
        // Keys found and keys missing, unsorted.
        let keys: Vec<[u8; 16]> = [(0, 4), (1, 0), (0, 1), (0, 5), (1, 3), (0, 0)]
            .map(|(reader, index)| reader_key(reader, index))
            .to_vec();
        let keys: Vec<&[u8]> = keys.iter().map(|key| key.as_slice()).collect();
        let pinned = |view: &dyn StorageReadView, keys: &[&[u8]]| -> Vec<Option<Vec<u8>>> {
            let mut got: Vec<Option<Option<Vec<u8>>>> = vec![None; keys.len()];
            view.multi_get_pinned_with(STORAGE_FLATKEYVALUE, keys, &mut |idx, value| {
                assert!(got[idx].is_none(), "index {idx} delivered twice");
                got[idx] = Some(value.unwrap().map(<[u8]>::to_vec));
            });
            got.into_iter()
                .map(|value| value.expect("an index was not delivered"))
                .collect()
        };
        let views = [
            backend.begin_read().unwrap(),
            backend.begin_snapshot_read().unwrap(),
        ];
        for view in &views {
            let view = view.as_ref();
            for count in [keys.len(), 2] {
                let keys = &keys[..count];
                let expected: Vec<Option<Vec<u8>>> = view
                    .multi_get(STORAGE_FLATKEYVALUE, keys)
                    .into_iter()
                    .map(Result::unwrap)
                    .collect();
                assert!(expected.iter().any(Option::is_some));
                // A thread that may not keep a ring hands larger batches to the batched-read
                // threads and reads small ones, or all when told to, with point reads.
                for point_reads in [false, true] {
                    let got = std::thread::scope(|scope| {
                        scope
                            .spawn(|| {
                                batched_reads::force_point_reads(point_reads);
                                pinned(view, keys)
                            })
                            .join()
                            .unwrap()
                    });
                    assert_eq!(got, expected, "{count} keys, point reads {point_reads}");
                }
                // A batched-read thread reads the batch itself.
                assert_eq!(
                    batched_reads::POOL.run(count, ReadLane::Foreground, || pinned(view, keys)),
                    Some(expected.clone())
                );
            }
        }
    }

    /// Serializes the tests that count `io_uring` rings, which are process-wide, with the tests
    /// whose reads may give the threads that hold rings their first one.
    pub(crate) static RING_COUNT: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Holds each thread that arrives until `expected` have, or until it is cancelled or a
    /// minute has passed, which cancels it too, so a thread that never arrives cannot hold the
    /// others forever.
    #[cfg(all(target_os = "linux", feature = "rocksdb-io-uring"))]
    struct Rendezvous {
        expected: usize,
        /// Threads arrived so far, and whether the rendezvous was cancelled.
        state: std::sync::Mutex<(usize, bool)>,
        changed: std::sync::Condvar,
    }

    #[cfg(all(target_os = "linux", feature = "rocksdb-io-uring"))]
    impl Rendezvous {
        fn new(expected: usize) -> Self {
            Self {
                expected,
                state: std::sync::Mutex::new((0, false)),
                changed: std::sync::Condvar::new(),
            }
        }

        fn wait(&self) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            let mut state = self.state.lock().unwrap();
            state.0 += 1;
            self.changed.notify_all();
            while state.0 < self.expected && !state.1 {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    state.1 = true;
                    self.changed.notify_all();
                    break;
                }
                state = self.changed.wait_timeout(state, left).unwrap().0;
            }
        }

        fn cancel(&self) {
            self.state.lock().unwrap().1 = true;
            self.changed.notify_all();
        }

        fn cancelled(&self) -> bool {
            self.state.lock().unwrap().1
        }
    }

    /// Batched reads from any number of short-lived threads and short-lived rayon workers,
    /// through every entry point, under saturation, read with point reads when small, and
    /// through the point-read fallback, including from a table that keeps its values in blob
    /// files, SHALL open no `io_uring` ring beyond the one each batched-read thread holds.
    /// Fails when the kernel refuses `io_uring`, because then it could not tell a leak from no
    /// leak.
    #[cfg(all(target_os = "linux", feature = "rocksdb-io-uring"))]
    #[test]
    fn batched_reads_open_no_io_uring_rings_beyond_their_threads() {
        use crate::api::tables::{ACCOUNT_CODES, STORAGE_FLATKEYVALUE};
        use batched_reads::{MAX_RINGS, POINT_READ_KEYS, POOL, READ_THREADS};

        const KEYS: usize = 64;
        const READERS_PER_ENTRY_POINT: usize = 2 * MAX_RINGS;
        const POSITIVE_CONTROL: usize = 16;
        const CONCURRENT: usize = 64;
        const SATURATION_ROUNDS: usize = 4;
        const FALLBACK_READERS: usize = 64;
        const SMALL_READERS: usize = 64;
        const CODE_READERS: usize = 64;
        const RAYON_POOL: usize = 8;
        const RAYON_WORKERS: usize = 256;

        type Read = fn(&RocksDBBackend, &[&[u8]]) -> usize;
        fn found(results: Vec<Result<Option<Vec<u8>>, StoreError>>) -> usize {
            results
                .into_iter()
                .filter(|value| matches!(value, Ok(Some(_))))
                .count()
        }
        fn pinned_found(view: Arc<dyn StorageReadView>, keys: &[&[u8]]) -> usize {
            let mut delivered = vec![false; keys.len()];
            let mut found = 0;
            view.multi_get_pinned_with(STORAGE_FLATKEYVALUE, keys, &mut |idx, value| {
                assert!(!std::mem::replace(&mut delivered[idx], true));
                found += usize::from(matches!(value, Ok(Some(_))));
            });
            assert!(delivered.into_iter().all(|delivered| delivered));
            found
        }
        let entry_points: [(&str, Read); 5] = [
            ("multi_get", |backend, keys| {
                found(
                    backend
                        .begin_read()
                        .unwrap()
                        .multi_get(STORAGE_FLATKEYVALUE, keys),
                )
            }),
            ("warm_multi_get", |backend, keys| {
                backend
                    .begin_read()
                    .unwrap()
                    .warm_multi_get(STORAGE_FLATKEYVALUE, keys)
            }),
            ("snapshot multi_get", |backend, keys| {
                found(
                    backend
                        .begin_snapshot_read()
                        .unwrap()
                        .multi_get(STORAGE_FLATKEYVALUE, keys),
                )
            }),
            ("pinned multi_get", |backend, keys| {
                pinned_found(backend.begin_read().unwrap(), keys)
            }),
            ("snapshot pinned multi_get", |backend, keys| {
                pinned_found(backend.begin_snapshot_read().unwrap(), keys)
            }),
        ];

        let _serial = RING_COUNT.lock().unwrap_or_else(|e| e.into_inner());
        let ranges = READ_THREADS
            + POSITIVE_CONTROL
            + entry_points.len() * READERS_PER_ENTRY_POINT
            + CONCURRENT * SATURATION_ROUNDS
            + entry_points.len() * FALLBACK_READERS
            + entry_points.len() * SMALL_READERS
            + RAYON_WORKERS;
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_with_reader_ranges(dir.path(), STORAGE_FLATKEYVALUE, ranges, KEYS);
        // Values of 512 bytes, which this table keeps in blob files.
        let mut tx = backend.begin_write().unwrap();
        for reader in 0..2 * CODE_READERS {
            for index in 0..KEYS {
                tx.put(
                    ACCOUNT_CODES,
                    &reader_key(reader, index),
                    &reader_value(reader, index),
                )
                .unwrap();
            }
        }
        tx.commit().unwrap();
        backend.flush().unwrap();
        let cf = backend.db.cf_handle(STORAGE_FLATKEYVALUE).unwrap();
        let mut next_range = 0;
        let mut take_ranges = |count: usize| {
            let first = next_range;
            next_range += count;
            assert!(next_range <= ranges);
            first..next_range
        };
        let range_keys =
            |range: usize| -> Vec<[u8; 16]> { (0..KEYS).map(|i| reader_key(range, i)).collect() };
        // A batched read straight through RocksDB, bypassing the backend's routing.
        let raw_read = |range: usize| {
            let keys = range_keys(range);
            let read = backend.db.batched_multi_get_cf(&cf, keys.iter(), true);
            assert_eq!(
                read.iter()
                    .filter(|value| matches!(value, Ok(Some(_))))
                    .count(),
                KEYS
            );
        };
        let read_on_new_thread = |read: Read, range: usize| {
            let keys = range_keys(range);
            let found = std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let keys: Vec<&[u8]> = keys.iter().map(|key| key.as_slice()).collect();
                        read(&backend, &keys)
                    })
                    .join()
                    .unwrap()
            });
            assert_eq!(found, KEYS);
        };

        // Give every batched-read thread its ring: one cold read on each at the same time. The
        // rendezvous counts the threads that started, which may be fewer than asked for.
        let pool_threads = POOL.started_threads();
        assert!(pool_threads > 0, "no batched-read thread started");
        let rendezvous = Rendezvous::new(pool_threads);
        let before_pool = io_uring_rings();
        std::thread::scope(|scope| {
            for range in take_ranges(pool_threads) {
                let (rendezvous, raw_read) = (&rendezvous, &raw_read);
                let caller = std::thread::Builder::new().spawn_scoped(scope, move || {
                    let read = POOL.run(KEYS, ReadLane::Foreground, || {
                        rendezvous.wait();
                        raw_read(range);
                    });
                    if read.is_none() {
                        rendezvous.cancel();
                    }
                });
                if caller.is_err() {
                    rendezvous.cancel();
                }
            }
        });
        assert!(
            !rendezvous.cancelled(),
            "the reads did not all reach the batched-read threads at once"
        );
        let pool_rings = io_uring_rings() - before_pool;
        assert!(
            pool_rings <= pool_threads,
            "{pool_rings} rings for {pool_threads} threads"
        );

        // Positive control: batched reads run straight on short-lived threads leave rings.
        let before = io_uring_rings();
        for range in take_ranges(POSITIVE_CONTROL) {
            std::thread::scope(|scope| {
                scope.spawn(|| raw_read(range));
            });
        }
        let leaked = io_uring_rings() - before;
        assert!(
            leaked >= POSITIVE_CONTROL / 2,
            "{leaked} rings left by {POSITIVE_CONTROL} short-lived readers: io_uring is \
             unavailable on this kernel, so this test cannot tell a leak from no leak"
        );

        let rings = io_uring_rings();
        for (name, read) in entry_points {
            for range in take_ranges(READERS_PER_ENTRY_POINT) {
                read_on_new_thread(read, range);
            }
            assert_eq!(
                io_uring_rings(),
                rings,
                "{name}: {READERS_PER_ENTRY_POINT} short-lived readers opened rings"
            );
        }

        for _ in 0..SATURATION_ROUNDS {
            let readers = take_ranges(CONCURRENT);
            std::thread::scope(|scope| {
                for (reader, range) in readers.enumerate() {
                    let read = entry_points[reader % entry_points.len()].1;
                    let read_on_new_thread = &read_on_new_thread;
                    scope.spawn(move || read_on_new_thread(read, range));
                }
            });
        }
        assert_eq!(
            io_uring_rings(),
            rings,
            "concurrent short-lived readers opened rings"
        );

        for (name, read) in entry_points {
            for range in take_ranges(FALLBACK_READERS) {
                let keys = range_keys(range);
                let found = std::thread::scope(|scope| {
                    scope
                        .spawn(|| {
                            batched_reads::force_point_reads(true);
                            let keys: Vec<&[u8]> = keys.iter().map(|key| key.as_slice()).collect();
                            read(&backend, &keys)
                        })
                        .join()
                        .unwrap()
                });
                assert_eq!(found, KEYS);
            }
            assert_eq!(
                io_uring_rings(),
                rings,
                "{name}: the point-read fallback opened rings"
            );
        }

        // Reads of a few keys from short-lived threads are read with point reads there.
        for (name, read) in entry_points {
            for range in take_ranges(SMALL_READERS) {
                let keys: Vec<[u8; 16]> =
                    (0..POINT_READ_KEYS).map(|i| reader_key(range, i)).collect();
                let found = std::thread::scope(|scope| {
                    scope
                        .spawn(|| {
                            let keys: Vec<&[u8]> = keys.iter().map(|key| key.as_slice()).collect();
                            read(&backend, &keys)
                        })
                        .join()
                        .unwrap()
                });
                assert_eq!(found, POINT_READ_KEYS);
            }
            assert_eq!(
                io_uring_rings(),
                rings,
                "{name}: small reads on short-lived threads opened rings"
            );
        }

        // Values kept in blob files: point reads, small and forced, and batched reads.
        for (reader, forced) in (0..2 * CODE_READERS).map(|reader| (reader, reader % 2 == 0)) {
            let count = if reader % 4 == 1 {
                POINT_READ_KEYS
            } else {
                KEYS
            };
            let keys: Vec<[u8; 16]> = (0..count).map(|i| reader_key(reader, i)).collect();
            let found = std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        batched_reads::force_point_reads(forced);
                        let keys: Vec<&[u8]> = keys.iter().map(|key| key.as_slice()).collect();
                        found(
                            backend
                                .begin_read()
                                .unwrap()
                                .multi_get(ACCOUNT_CODES, &keys),
                        )
                    })
                    .join()
                    .unwrap()
            });
            assert_eq!(found, count);
        }
        assert_eq!(
            io_uring_rings(),
            rings,
            "reads of values kept in blob files opened rings"
        );

        // Short-lived rayon workers hand their batched reads to the pool like any other
        // short-lived thread.
        let rayon_read = |ranges: std::ops::Range<usize>| {
            for first in ranges.step_by(RAYON_POOL) {
                let workers = rayon::ThreadPoolBuilder::new()
                    .num_threads(RAYON_POOL)
                    .build()
                    .unwrap();
                workers.broadcast(|worker| {
                    let keys = range_keys(first + worker.index());
                    let keys: Vec<&[u8]> = keys.iter().map(|key| key.as_slice()).collect();
                    assert_eq!(entry_points[0].1(&backend, &keys), KEYS);
                });
            }
        };
        rayon_read(take_ranges(RAYON_WORKERS));
        assert_eq!(
            io_uring_rings(),
            rings,
            "{RAYON_WORKERS} short-lived rayon workers opened rings"
        );
    }
}
