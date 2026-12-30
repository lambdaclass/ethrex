use crate::api::tables::{
    ACCOUNT_CODE_METADATA, ACCOUNT_CODES, ACCOUNT_FLATKEYVALUE, ACCOUNT_TRIE_NODES, BAD_BLOCKS,
    BLOCK_ACCESS_LISTS, BLOCK_NUMBERS, BODIES, CANONICAL_BLOCK_HASHES, CHAIN_DATA,
    EXECUTION_WITNESSES, FULLSYNC_HEADERS, HEADERS, INVALID_CHAINS, MISC_VALUES, PENDING_BLOCKS,
    RECEIPTS_V2, SNAP_STATE, STATE_HISTORY, STORAGE_FLATKEYVALUE, STORAGE_TRIE_NODES,
    TRANSACTION_LOCATIONS,
};
use crate::api::{
    PinnedSliceResult, PrefixResult, SpeculativeBatchResult, SstFilterProbe, StorageBackend,
    StorageLockedView, StorageReadView, StorageWriteBatch, tables::TABLES,
};
use crate::error::StoreError;
use rocksdb::DBWithThreadMode;
use rocksdb::{
    BlockBasedOptions, BoundColumnFamily, Cache, ColumnFamilyDescriptor, Env, MergeOperands,
    MultiThreaded, Options, ReadOptions, SnapshotWithThreadMode, WriteBatch, WriteOptions,
};
use std::collections::HashSet;
use std::mem::ManuallyDrop;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock};
use tracing::{info, warn};

use crate::store::{detected_memory_limit_bytes, is_constrained, tx_locations_merge};

/// Number of LSM levels to poll for per-level file counts. RocksDB's default
/// `num_levels` is 7 and we don't override it; a larger configured value would
/// otherwise be silently undercounted.
const ROCKSDB_NUM_LEVELS: usize = 7;

/// Static property names for per-level SST file counts. These are string-only
/// properties in RocksDB (`property_int_value_cf` returns `None`/0), so we query
/// them via `property_value_cf` and parse as `u64`.
const ROCKSDB_NUM_FILES_AT_LEVEL_PROPS: [&str; ROCKSDB_NUM_LEVELS] = [
    "rocksdb.num-files-at-level0",
    "rocksdb.num-files-at-level1",
    "rocksdb.num-files-at-level2",
    "rocksdb.num-files-at-level3",
    "rocksdb.num-files-at-level4",
    "rocksdb.num-files-at-level5",
    "rocksdb.num-files-at-level6",
];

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

/// Decides the runtime `io_uring` state from a `/proc/self/fd` scan:
/// - `Some(true)` if an `anon_inode:[io_uring]` descriptor was observed,
/// - `Some(false)` if the scan completed without errors and inspected at least one descriptor
///   without finding a ring (e.g. seccomp/kernel blocked `io_uring_setup`),
/// - `None` if the scan was incomplete/empty (stay conservative and keep bounded pool routing).
#[cfg(any(test, all(target_os = "linux", feature = "rocksdb-io-uring")))]
fn decide_io_uring_probe_state(
    has_ring: bool,
    inspected_any: bool,
    scan_complete: bool,
) -> Option<bool> {
    if has_ring {
        Some(true)
    } else if !inspected_any || !scan_complete {
        None
    } else {
        Some(false)
    }
}

/// Checks once after the first RocksDB open whether RocksDB's start-up `io_uring` probe
/// succeeded, without opening a ring or using `unsafe`.
///
/// When the kernel or a container seccomp profile blocks `io_uring_setup` (`EPERM`/`ENOSYS`),
/// RocksDB's `PosixFileSystem` leaves `thread_local_io_urings_` null and falls back silently
/// to synchronous `pread` for every read. Detecting that case lets `batched_read_route` route
/// batched reads inline (zero-copy pinned slices) instead of bouncing unregistered callers
/// through `batched_reads::POOL`. If `/proc/self/fd` cannot be inspected, we stay conservative
/// and keep bounded pool routing active.
#[cfg(all(target_os = "linux", feature = "rocksdb-io-uring"))]
fn probe_io_uring_runtime() {
    static PROBED: std::sync::Once = std::sync::Once::new();
    PROBED.call_once(|| {
        let Ok(dir) = std::fs::read_dir("/proc/self/fd") else {
            info!(
                "Could not read /proc/self/fd to probe RocksDB io_uring; \
                 keeping bounded batched-read pool routing"
            );
            return;
        };
        let mut inspected_any = false;
        let mut scan_complete = true;
        let mut has_ring = false;
        for entry in dir {
            let Ok(entry) = entry else {
                scan_complete = false;
                continue;
            };
            match std::fs::read_link(entry.path()) {
                Ok(target) => {
                    inspected_any = true;
                    if target.as_os_str() == "anon_inode:[io_uring]" {
                        has_ring = true;
                        break;
                    }
                }
                Err(_) => {
                    scan_complete = false;
                }
            }
        }
        match decide_io_uring_probe_state(has_ring, inspected_any, scan_complete) {
            Some(true) => {
                batched_reads::set_io_uring_runtime_state(true);
                info!("RocksDB io_uring enabled (async_io active)");
            }
            None => {
                info!(
                    "Incomplete /proc/self/fd scan while probing RocksDB io_uring; \
                     keeping bounded batched-read pool routing"
                );
            }
            Some(false) => {
                batched_reads::set_io_uring_runtime_state(false);
                warn!(
                    "RocksDB io_uring unavailable at runtime (kernel or seccomp blocked \
                     io_uring_setup); routing batched reads inline via synchronous pread"
                );
            }
        }
    });
}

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
#[cfg_attr(not(feature = "rocksdb-io-uring"), allow(dead_code))]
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
/// that misses the block cache. Unpatched upstream RocksDB frees the instance's memory on thread
/// exit without calling `io_uring_queue_exit`, leaking the ring's file descriptor and locked
/// kernel memory until process exit. Our pinned `librocksdb-sys` fork tears down per-thread rings
/// cleanly on thread exit, while routing batched reads onto a bounded pool of persistent threads
/// still bounds concurrent live rings and avoids per-thread `io_uring_setup` / teardown churn.
/// Point reads and iterators read with `pread` and create none.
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
    use_async_io: bool,
    lane: ReadLane,
    batched: impl FnOnce() -> R + Send + Copy,
    point_reads: impl FnOnce() -> R,
) -> R {
    match batched_read_route_for(keys, use_async_io) {
        BatchedReadRoute::Inline => {
            #[cfg(test)]
            batched_reads::record_read_route(batched_reads::ObservedRoute::Inline(lane));
            batched()
        }
        BatchedReadRoute::PointReads => {
            #[cfg(test)]
            batched_reads::record_read_route(batched_reads::ObservedRoute::PointReads(lane));
            point_reads()
        }
        BatchedReadRoute::Pool => {
            batched_reads::POOL
                .run(keys, lane, batched)
                .unwrap_or_else(|| {
                    #[cfg(test)]
                    batched_reads::record_read_route(batched_reads::ObservedRoute::PointReads(
                        lane,
                    ));
                    point_reads()
                })
        }
    }
}

/// Where a batched read of `keys` keys runs; see [`run_batched_read`].
#[cfg(feature = "rocksdb-io-uring")]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
enum BatchedReadRoute {
    /// As one batch on the calling thread, which may keep an `io_uring` ring.
    Inline,
    /// With point reads on the calling thread.
    PointReads,
    /// As one batch on a batched-read thread, or with point reads if none can be started.
    Pool,
}

#[cfg(feature = "rocksdb-io-uring")]
fn batched_read_route_for(keys: usize, use_async_io: bool) -> BatchedReadRoute {
    // Archival sidecar under EthrexDB (`use_async_io == false`) MUST NOT call RocksDB's
    // `batched_multi_get_cf_opt`: `librocksdb-sys`'s `PosixRandomAccessFile::MultiRead`
    // lazily allocates a per-thread `io_uring` ring even when `ReadOptions::async_io` is
    // false. Route through snapshot-consistent `PointReads` (`get_pinned_cf_opt`) instead so
    // archival metadata reads open zero RocksDB `io_uring` rings and never spawn `rocksdb-read`.
    if !use_async_io {
        return BatchedReadRoute::PointReads;
    }
    batched_read_route(keys)
}

#[cfg(feature = "rocksdb-io-uring")]
fn batched_read_route(keys: usize) -> BatchedReadRoute {
    #[cfg(test)]
    if batched_reads::point_reads_forced() {
        return BatchedReadRoute::PointReads;
    }
    if !batched_reads::io_uring_active() {
        return BatchedReadRoute::Inline;
    }
    if keys <= 1 {
        BatchedReadRoute::PointReads
    } else if batched_reads::reads_inline() {
        BatchedReadRoute::Inline
    } else if keys <= batched_reads::POINT_READ_KEYS {
        BatchedReadRoute::PointReads
    } else {
        BatchedReadRoute::Pool
    }
}

/// Hands `f` the values of a batched read of `keys` keys, one call per input index (delivery
/// order across indices is unspecified and depends on the route), routed as [`run_batched_read`]
/// routes a read: `pinned` reads them as one batch on the calling thread and passes `f` slices
/// pinned in RocksDB, `point_reads` reads them one by one at a single point in time on the
/// calling thread and passes `f` pinned slices too, and `owned` reads them as one batch on a
/// batched-read thread, whose values are copied back for `f`, which always runs on the calling
/// thread.
#[cfg(feature = "rocksdb-io-uring")]
fn deliver_batched_read(
    keys: usize,
    use_async_io: bool,
    f: &mut dyn FnMut(usize, PinnedSliceResult<'_>),
    pinned: impl FnOnce(&mut dyn FnMut(usize, PinnedSliceResult<'_>)),
    owned: impl FnOnce() -> Vec<Result<Option<Vec<u8>>, StoreError>> + Send + Copy,
    point_reads: impl FnOnce(&mut dyn FnMut(usize, PinnedSliceResult<'_>)),
) {
    match batched_read_route_for(keys, use_async_io) {
        BatchedReadRoute::Inline => {
            #[cfg(test)]
            batched_reads::record_read_route(batched_reads::ObservedRoute::Inline(
                ReadLane::Foreground,
            ));
            pinned(f)
        }
        BatchedReadRoute::PointReads => {
            #[cfg(test)]
            batched_reads::record_read_route(batched_reads::ObservedRoute::PointReads(
                ReadLane::Foreground,
            ));
            point_reads(f)
        }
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
                None => {
                    #[cfg(test)]
                    batched_reads::record_read_route(batched_reads::ObservedRoute::PointReads(
                        ReadLane::Foreground,
                    ));
                    point_reads(f)
                }
            }
        }
    }
}

/// Without `io_uring`, the batch is read on the calling thread with pinned slices.
#[cfg(not(feature = "rocksdb-io-uring"))]
fn deliver_batched_read(
    _keys: usize,
    _use_async_io: bool,
    f: &mut dyn FnMut(usize, PinnedSliceResult<'_>),
    pinned: impl FnOnce(&mut dyn FnMut(usize, PinnedSliceResult<'_>)),
    _owned: impl FnOnce() -> Vec<Result<Option<Vec<u8>>, StoreError>>,
    point_reads: impl FnOnce(&mut dyn FnMut(usize, PinnedSliceResult<'_>)),
) {
    #[cfg(test)]
    if batched_reads::point_reads_forced() {
        batched_reads::record_read_route(batched_reads::ObservedRoute::PointReads(
            ReadLane::Foreground,
        ));
        return point_reads(f);
    }
    #[cfg(test)]
    batched_reads::record_read_route(batched_reads::ObservedRoute::Inline(ReadLane::Foreground));
    let _ = point_reads;
    pinned(f)
}

/// Without `io_uring`, batched reads hold no per-thread resources, so they run on the calling
/// thread.
#[cfg(not(feature = "rocksdb-io-uring"))]
fn run_batched_read<R>(
    _keys: usize,
    _use_async_io: bool,
    lane: ReadLane,
    batched: impl FnOnce() -> R,
    point_reads: impl FnOnce() -> R,
) -> R {
    #[cfg(test)]
    if batched_reads::point_reads_forced() {
        batched_reads::record_read_route(batched_reads::ObservedRoute::PointReads(lane));
        return point_reads();
    }
    #[cfg(test)]
    batched_reads::record_read_route(batched_reads::ObservedRoute::Inline(lane));
    let _ = lane;
    let _ = point_reads;
    batched()
}

/// Outcome of routing a cancellable speculative batched read.
#[cfg_attr(not(feature = "rocksdb-io-uring"), allow(dead_code))]
enum SpeculativeReadOutcome<R> {
    Completed(R),
    Cancelled,
    Deferred,
}

#[cfg(feature = "rocksdb-io-uring")]
fn run_speculative_batched_read<R: Send>(
    keys: usize,
    use_async_io: bool,
    should_stop: &(dyn Fn() -> bool + Sync),
    batched: impl FnOnce() -> R + Send + Copy,
    point_reads: impl FnOnce() -> Option<R>,
) -> SpeculativeReadOutcome<R> {
    if should_stop() {
        return SpeculativeReadOutcome::Cancelled;
    }
    match batched_read_route_for(keys, use_async_io) {
        BatchedReadRoute::Inline => {
            #[cfg(test)]
            batched_reads::record_read_route(batched_reads::ObservedRoute::Inline(
                ReadLane::Speculative,
            ));
            if should_stop() {
                SpeculativeReadOutcome::Cancelled
            } else {
                SpeculativeReadOutcome::Completed(batched())
            }
        }
        BatchedReadRoute::PointReads => {
            #[cfg(test)]
            batched_reads::record_read_route(batched_reads::ObservedRoute::PointReads(
                ReadLane::Speculative,
            ));
            match point_reads() {
                Some(v) => SpeculativeReadOutcome::Completed(v),
                None => SpeculativeReadOutcome::Cancelled,
            }
        }
        BatchedReadRoute::Pool => {
            match batched_reads::POOL.try_run_speculative(keys, should_stop, batched) {
                batched_reads::PoolRunOutcome::Completed(v) => SpeculativeReadOutcome::Completed(v),
                batched_reads::PoolRunOutcome::Cancelled => SpeculativeReadOutcome::Cancelled,
                batched_reads::PoolRunOutcome::Deferred => SpeculativeReadOutcome::Deferred,
                batched_reads::PoolRunOutcome::Unavailable => {
                    #[cfg(test)]
                    batched_reads::record_read_route(batched_reads::ObservedRoute::PointReads(
                        ReadLane::Speculative,
                    ));
                    match point_reads() {
                        Some(v) => SpeculativeReadOutcome::Completed(v),
                        None => SpeculativeReadOutcome::Cancelled,
                    }
                }
            }
        }
    }
}

#[cfg(not(feature = "rocksdb-io-uring"))]
fn run_speculative_batched_read<R>(
    _keys: usize,
    _use_async_io: bool,
    should_stop: &(dyn Fn() -> bool + Sync),
    batched: impl FnOnce() -> R,
    point_reads: impl FnOnce() -> Option<R>,
) -> SpeculativeReadOutcome<R> {
    if should_stop() {
        return SpeculativeReadOutcome::Cancelled;
    }
    #[cfg(test)]
    if batched_reads::point_reads_forced() {
        batched_reads::record_read_route(batched_reads::ObservedRoute::PointReads(
            ReadLane::Speculative,
        ));
        return match point_reads() {
            Some(v) => SpeculativeReadOutcome::Completed(v),
            None => SpeculativeReadOutcome::Cancelled,
        };
    }
    #[cfg(test)]
    batched_reads::record_read_route(batched_reads::ObservedRoute::Inline(ReadLane::Speculative));
    let _ = point_reads;
    SpeculativeReadOutcome::Completed(batched())
}

/// Set once any primary `RocksDBBackend` opens (`batched_async_io = true`), so persistent
/// `shard-read-*` workers skip opening unused RocksDB `io_uring` rings on EthrexDB nodes
/// (which only open RocksDB as an archival `PointReads` sidecar or read-only metadata probe).
static ROCKSDB_BATCHED_READS_NEEDED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(crate) fn is_rocksdb_batched_reads_needed() -> bool {
    ROCKSDB_BATCHED_READS_NEEDED.load(std::sync::atomic::Ordering::Acquire)
}

/// Lets the calling thread run RocksDB batched reads itself instead of handing them to the
/// batched-read threads. Only a thread that lives as long as the process may ask, since each
/// one may keep an `io_uring` ring. At most `REGISTERED_THREADS` threads get the permission;
/// returns whether this one has it.
pub fn read_batches_on_this_thread() -> bool {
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
    use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
    use std::sync::mpsc::sync_channel;
    use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
    use std::time::{Duration, Instant};

    /// Maximum threads of the batched-read pool (used on 16+ fast-CPU hosts, and as the fixed
    /// sizing base for `MAX_READS` and `MAX_RINGS`).
    pub(crate) const READ_THREADS: usize = 32;

    /// Fast-CPU threshold at or below which hosts (e.g. 6-core SIGMA nodes) cap the fallback
    /// batched-read pool at `CONSTRAINED_READ_THREADS_MAX` (`8`) to avoid oversubscription.
    const CONSTRAINED_CPU_THRESHOLD: usize = 6;
    const CONSTRAINED_READ_THREADS_MAX: usize = 8;

    /// Host-sized thread count for the fallback batched-read pool: capped at `8` on `<= 6`-CPU
    /// hosts (down from `12` on 6 CPUs) while keeping `16..=32` on `8+`-CPU hosts (`32` on 16+
    /// fast-CPU hosts) and keeping queue admission (`MAX_READS`, `MAX_KEYS`) fixed.
    pub(crate) fn batched_read_threads(fast_cpus: usize) -> usize {
        if fast_cpus <= CONSTRAINED_CPU_THRESHOLD {
            fast_cpus
                .saturating_mul(2)
                .clamp(4, CONSTRAINED_READ_THREADS_MAX)
        } else {
            fast_cpus.saturating_mul(2).clamp(4, READ_THREADS)
        }
    }

    /// Threads that live as long as the process and register to run batched reads themselves:
    /// - up to 32 persistent `shard-read` threads (flat-KV batch reads and speculative trie warming)
    /// - up to 32 persistent `merkle-worker` threads (up to 2 pools of 16, covering `ethrex l2 --dev`
    ///   which runs L1 and L2 in the same process; capped by `MAX_REGISTERED_MERKLE_POOLS`)
    /// - up to 16 persistent global `rayon-worker` threads (`cmd/ethrex/ethrex.rs`)
    /// - up to 2 persistent `read-ahead` threads (`crates/vm/backends/levm/mod.rs`)
    /// - up to 3 persistent `warm-rewarm` threads (`crates/vm/backends/levm/mod.rs`)
    pub(crate) const REGISTERED_THREADS: usize = 85;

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
        id: u64,
        job: Job,
        keys: usize,
        lane: ReadLane,
    }

    static NEXT_JOB_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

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
        threads: Option<usize>,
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
        ReadPool::new_host_sized("rocksdb-read", MAX_READS, MAX_KEYS);

    thread_local! {
        /// Whether this thread runs batched reads itself: set on pool threads and on threads
        /// that registered.
        static READS_INLINE: Cell<Option<bool>> = const { Cell::new(None) };
    }

    static REGISTERED: AtomicUsize = AtomicUsize::new(0);

    const IO_URING_UNKNOWN: u8 = 0;
    #[cfg(all(target_os = "linux", feature = "rocksdb-io-uring"))]
    const IO_URING_ACTIVE: u8 = 1;
    const IO_URING_DISABLED: u8 = 2;

    /// Process-wide runtime `io_uring` probe state. Starts as `IO_URING_UNKNOWN` (treated as
    /// active so ring bounds are enforced until a successful `/proc/self/fd` inspection proves
    /// RocksDB opened no start-up `io_uring` ring).
    static IO_URING_RUNTIME_STATE: AtomicU8 = AtomicU8::new(IO_URING_UNKNOWN);

    #[cfg(all(target_os = "linux", feature = "rocksdb-io-uring"))]
    pub(crate) fn set_io_uring_runtime_state(active: bool) {
        IO_URING_RUNTIME_STATE.store(
            if active {
                IO_URING_ACTIVE
            } else {
                IO_URING_DISABLED
            },
            Ordering::Release,
        );
    }

    /// Whether RocksDB may open per-thread `io_uring` rings at runtime. Returns `true`
    /// conservatively unless the start-up probe proved `io_uring` is unavailable.
    pub(crate) fn io_uring_active() -> bool {
        #[cfg(test)]
        if let Some(forced) = IO_URING_OVERRIDE_FOR_TEST.get() {
            return forced;
        }
        IO_URING_RUNTIME_STATE.load(Ordering::Acquire) != IO_URING_DISABLED
    }

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn claim(slots: &AtomicUsize, max: usize) -> bool {
        // `AtomicUsize::try_update` is not yet stabilized on older toolchains.
        #[allow(deprecated)]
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

    /// Outcome of [`ReadPool::try_run_speculative`] / [`ReadPool::run_with_admission`].
    pub(crate) enum PoolRunOutcome<R> {
        Completed(R),
        Cancelled,
        Deferred,
        Unavailable,
    }

    enum StartOutcome {
        Running,
        Contended,
        Unavailable,
    }

    impl ReadPool {
        pub(crate) const fn new_host_sized(
            name: &'static str,
            max_reads: usize,
            max_keys: usize,
        ) -> Self {
            Self::new_inner(name, None, max_reads, max_keys)
        }

        #[cfg(test)]
        pub(crate) const fn new(
            name: &'static str,
            threads: usize,
            max_reads: usize,
            max_keys: usize,
        ) -> Self {
            Self::new_inner(name, Some(threads), max_reads, max_keys)
        }

        const fn new_inner(
            name: &'static str,
            threads: Option<usize>,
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

        fn configured_threads(&self) -> usize {
            self.threads.unwrap_or_else(|| {
                batched_read_threads(ethrex_common::utils::effective_fast_cpus())
            })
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
            match self.run_with_admission(keys, lane, false, None, read) {
                PoolRunOutcome::Completed(value) => Some(value),
                PoolRunOutcome::Cancelled
                | PoolRunOutcome::Deferred
                | PoolRunOutcome::Unavailable => None,
            }
        }

        /// Non-blocking, cancellable speculative submission onto the pool's speculative lane.
        ///
        /// Never waits behind foreground work when speculative admission is full (`Deferred`),
        /// checks `should_stop` before admission and again when a worker dequeues the job
        /// (`Cancelled`), and STILL waits for completion once admitted so the borrowed-job
        /// lifetime contract remains 100% sound.
        pub(crate) fn try_run_speculative<R: Send>(
            &'static self,
            keys: usize,
            should_stop: &(dyn Fn() -> bool + Sync),
            read: impl FnOnce() -> R + Send + Copy,
        ) -> PoolRunOutcome<R> {
            self.run_with_admission(keys, ReadLane::Speculative, true, Some(should_stop), read)
        }

        fn run_with_admission<R: Send>(
            &'static self,
            keys: usize,
            lane: ReadLane,
            nonblocking: bool,
            should_stop: Option<&(dyn Fn() -> bool + Sync)>,
            read: impl FnOnce() -> R + Send + Copy,
        ) -> PoolRunOutcome<R> {
            if should_stop.is_some_and(|stop| stop()) {
                return PoolRunOutcome::Cancelled;
            }
            if nonblocking {
                match self.start_nonblocking() {
                    StartOutcome::Running => {}
                    StartOutcome::Contended => return PoolRunOutcome::Deferred,
                    StartOutcome::Unavailable => return PoolRunOutcome::Unavailable,
                }
            } else if !self.start() {
                return PoolRunOutcome::Unavailable;
            }
            // Under partial startup of a multi-worker pool where only a single thread started,
            // fall back to caller point reads for speculative work so the sole worker stays
            // available for foreground reads.
            if lane == ReadLane::Speculative
                && self.configured_threads() > 1
                && self.started.load(Ordering::Acquire) <= 1
            {
                return PoolRunOutcome::Unavailable;
            }
            if should_stop.is_some_and(|stop| stop()) {
                return PoolRunOutcome::Cancelled;
            }
            let (done, result) = sync_channel(1);
            let job: Box<dyn FnOnce() + Send + '_> = Box::new(move || {
                let held = Held {
                    pool: self,
                    keys,
                    lane,
                };
                let outcome = if should_stop.is_some_and(|stop| stop()) {
                    Ok(None)
                } else {
                    catch_unwind(AssertUnwindSafe(read)).map(Some)
                };
                // Give back the read's share of the pool's limits before the caller sees the
                // outcome, so that once `run` returns, the read no longer counts against them.
                drop(held);
                let _ = done.send(outcome);
            });
            // SAFETY: `job` may borrow from the caller's frame. This function returns or unwinds
            // ONLY after `result.recv()` completes (when a worker ran the job) or after `queued`
            // is dropped locally without ever being dequeued by a worker (when nonblocking
            // admission returns `Deferred`, when a cancelled job is reclaimed from
            // `state.speculative`, or when `AdmittedJobGuard::drop` reclaims/joins on unwind).
            // In every path (normal or unwinding), `job` never uses a borrow after this frame ends.
            let job = unsafe { std::mem::transmute::<Box<dyn FnOnce() + Send + '_>, Job>(job) };
            let job_id = NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed);
            let queued = Queued {
                id: job_id,
                job,
                keys,
                lane,
            };
            if nonblocking {
                // Non-blocking try_lock guarantees speculative admission NEVER blocks foreground
                // submitters or workers on the shared pool queue mutex; `should_stop` is never
                // evaluated while holding `self.state`.
                let mut state = match self.state.try_lock() {
                    Ok(guard) => guard,
                    Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => {
                        drop(queued);
                        return PoolRunOutcome::Deferred;
                    }
                };
                if !self.admits(&state, queued.keys, queued.lane) {
                    drop(state);
                    drop(queued);
                    return PoolRunOutcome::Deferred;
                }
                state.reads += 1;
                state.keys = state.keys.saturating_add(queued.keys);
                #[cfg(test)]
                record_read_route(ObservedRoute::Pooled(queued.lane));
                match queued.lane {
                    ReadLane::Foreground => state.foreground.push_back(queued),
                    ReadLane::Speculative => state.speculative.push_back(queued),
                }
                drop(state);
                self.work.notify_one();

                // Unwind-safe guard: if `should_stop()` panics while waiting, `Drop` reclaims the
                // still-queued job or blocks on `result.recv()` so a worker can never observe
                // dangling references from this unwinding stack frame.
                struct AdmittedJobGuard<'a, R> {
                    pool: &'static ReadPool,
                    job_id: u64,
                    keys: usize,
                    result: &'a std::sync::mpsc::Receiver<std::thread::Result<Option<R>>>,
                    active: bool,
                }
                impl<R> Drop for AdmittedJobGuard<'_, R> {
                    fn drop(&mut self) {
                        if !self.active {
                            return;
                        }
                        let mut state = lock(&self.pool.state);
                        if let Some(pos) =
                            state.speculative.iter().position(|q| q.id == self.job_id)
                        {
                            let removed = state.speculative.remove(pos);
                            state.reads -= 1;
                            state.keys = state.keys.saturating_sub(self.keys);
                            drop(state);
                            self.pool.room.notify_all();
                            drop(removed);
                        } else {
                            drop(state);
                            let _ = self.result.recv();
                        }
                    }
                }
                let mut guard = AdmittedJobGuard {
                    pool: self,
                    job_id,
                    keys,
                    result: &result,
                    active: true,
                };

                // Poll with a short 5ms timeout so that if foreground bursts starve the
                // speculative queue while `should_stop` fires, we reclaim our still-queued job
                // directly from `state.speculative` and release our snapshot immediately without
                // waiting for foreground queues to drain.
                loop {
                    match result.recv_timeout(Duration::from_millis(5)) {
                        Ok(Ok(Some(value))) => {
                            guard.active = false;
                            return PoolRunOutcome::Completed(value);
                        }
                        Ok(Ok(None)) => {
                            guard.active = false;
                            return PoolRunOutcome::Cancelled;
                        }
                        Ok(Err(panic)) => {
                            guard.active = false;
                            resume_unwind(panic);
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            guard.active = false;
                            return PoolRunOutcome::Unavailable;
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            if should_stop.is_some_and(|stop| stop()) {
                                let reclaimed = match self.state.try_lock() {
                                    Ok(mut state) => {
                                        if let Some(pos) =
                                            state.speculative.iter().position(|q| q.id == job_id)
                                        {
                                            let removed = state.speculative.remove(pos);
                                            state.reads -= 1;
                                            state.keys = state.keys.saturating_sub(keys);
                                            drop(state);
                                            self.room.notify_all();
                                            Some(removed)
                                        } else {
                                            None
                                        }
                                    }
                                    Err(std::sync::TryLockError::Poisoned(e)) => {
                                        let mut state = e.into_inner();
                                        if let Some(pos) =
                                            state.speculative.iter().position(|q| q.id == job_id)
                                        {
                                            let removed = state.speculative.remove(pos);
                                            state.reads -= 1;
                                            state.keys = state.keys.saturating_sub(keys);
                                            drop(state);
                                            self.room.notify_all();
                                            Some(removed)
                                        } else {
                                            None
                                        }
                                    }
                                    Err(std::sync::TryLockError::WouldBlock) => continue,
                                };
                                if let Some(removed) = reclaimed {
                                    guard.active = false;
                                    drop(removed);
                                    return PoolRunOutcome::Cancelled;
                                }
                                let outcome = result.recv();
                                guard.active = false;
                                return match outcome {
                                    Ok(Ok(Some(value))) => PoolRunOutcome::Completed(value),
                                    Ok(Ok(None)) => PoolRunOutcome::Cancelled,
                                    Ok(Err(panic)) => resume_unwind(panic),
                                    Err(_) => PoolRunOutcome::Unavailable,
                                };
                            }
                        }
                    }
                }
            } else {
                self.submit(queued);
            }
            match result.recv() {
                Ok(Ok(Some(value))) => PoolRunOutcome::Completed(value),
                Ok(Ok(None)) => PoolRunOutcome::Cancelled,
                Ok(Err(panic)) => resume_unwind(panic),
                Err(_) => PoolRunOutcome::Unavailable,
            }
        }

        /// Starts the pool's threads on first use. Returns whether at least one is running;
        /// after a start that got none, the next attempt waits `START_RETRY`.
        fn start(&'static self) -> bool {
            self.start_up_to(self.configured_threads())
        }

        /// Non-blocking pool-start check for speculative callers: never blocks on `last_start`
        /// if a foreground caller is starting the pool concurrently.
        fn start_nonblocking(&'static self) -> StartOutcome {
            if self.started.load(Ordering::Acquire) > 0 {
                return StartOutcome::Running;
            }
            let mut last_start = match self.last_start.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return StartOutcome::Contended,
            };
            if self.started.load(Ordering::Acquire) > 0 {
                return StartOutcome::Running;
            }
            if last_start.is_some_and(|at| at.elapsed() < START_RETRY) {
                return StartOutcome::Unavailable;
            }
            *last_start = Some(Instant::now());
            let target = self.configured_threads();
            let mut spawned_count = 0usize;
            for i in 0..target {
                let spawned = std::thread::Builder::new()
                    .name(format!("{}-{i}", self.name))
                    .spawn(move || self.serve());
                if spawned.is_err() {
                    break;
                }
                spawned_count += 1;
            }
            self.started.store(spawned_count, Ordering::Release);
            if spawned_count > 0 {
                StartOutcome::Running
            } else {
                StartOutcome::Unavailable
            }
        }

        /// Starts up to `limit.min(configured_threads)` pool threads on first use. Publishes
        /// `started` only after the spawn loop completes so concurrent callers and `serve()`
        /// always observe the final started worker count (including under partial startup).
        fn start_up_to(&'static self, limit: usize) -> bool {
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
            let target = limit.min(self.configured_threads());
            let mut spawned_count = 0usize;
            let _ = ethrex_common::utils::try_with_unpinned_thread_affinity(|| {
                for i in 0..target {
                    let spawned = std::thread::Builder::new()
                        .name(format!("{}-{i}", self.name))
                        .spawn(move || self.serve());
                    if spawned.is_err() {
                        break;
                    }
                    spawned_count += 1;
                }
            });
            self.started.store(spawned_count, Ordering::Release);
            spawned_count > 0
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
            #[cfg(test)]
            record_read_route(ObservedRoute::Pooled(queued.lane));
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
        /// the actually-started pool threads at a time so partial pool startup still reserves
        /// worker capacity for foreground reads.
        fn serve(&'static self) {
            READS_INLINE.set(Some(true));
            let mut state = lock(&self.state);
            loop {
                let speculative_limit = (self.started.load(Ordering::Acquire) / 2).max(1);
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

        /// Starts at most `limit` threads on a fresh test pool to simulate partial pool startup.
        #[cfg(test)]
        pub(crate) fn start_partial_for_test(&'static self, limit: usize) -> bool {
            self.start_up_to(limit)
        }
    }

    #[cfg(test)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum ObservedRoute {
        Inline(ReadLane),
        PointReads(ReadLane),
        Pooled(ReadLane),
    }

    #[cfg(test)]
    thread_local! {
        static POINT_READS_FORCED: Cell<bool> = const { Cell::new(false) };
        static IO_URING_OVERRIDE_FOR_TEST: Cell<Option<bool>> = const { Cell::new(None) };
        static BETWEEN_POINT_READS_HOOK: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
        static OBSERVE_ROUTE: Cell<bool> = const { Cell::new(false) };
        static LAST_OBSERVED_ROUTE: Cell<Option<ObservedRoute>> = const { Cell::new(None) };
    }

    /// Scoped test guard that forces `io_uring_active()` to `active` on the current thread
    /// without mutating process-wide state.
    #[cfg(test)]
    pub(crate) struct IoUringActiveOverrideGuard {
        prev: Option<bool>,
        _not_send: std::marker::PhantomData<*const ()>,
    }

    #[cfg(test)]
    impl IoUringActiveOverrideGuard {
        pub(crate) fn enter(active: bool) -> Self {
            Self {
                prev: IO_URING_OVERRIDE_FOR_TEST.replace(Some(active)),
                _not_send: std::marker::PhantomData,
            }
        }
    }

    #[cfg(test)]
    impl Drop for IoUringActiveOverrideGuard {
        fn drop(&mut self) {
            IO_URING_OVERRIDE_FOR_TEST.set(self.prev);
        }
    }

    /// Releases a registration slot claimed by a test thread that performed no cold SST reads
    /// (zero `io_uring` rings opened), keeping the process-wide `REGISTERED` counter clean across
    /// tests.
    #[cfg(test)]
    pub(crate) fn unregister_this_thread_for_test() {
        if READS_INLINE.replace(None) == Some(true) {
            REGISTERED.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Scoped, thread-bound (`!Send`) opt-in guard for observing batch dispatch routes/lanes
    /// on the current thread. Restores the prior observation state on drop so nested guards
    /// preserve outer state and non-observing threads never accumulate stale values.
    #[cfg(test)]
    pub(crate) struct ObserveRouteGuard {
        prev_observe: bool,
        prev_route: Option<ObservedRoute>,
        _not_send: std::marker::PhantomData<*const ()>,
    }

    #[cfg(test)]
    impl ObserveRouteGuard {
        pub(crate) fn enter() -> Self {
            let prev_observe = OBSERVE_ROUTE.replace(true);
            let prev_route = LAST_OBSERVED_ROUTE.replace(None);
            Self {
                prev_observe,
                prev_route,
                _not_send: std::marker::PhantomData,
            }
        }
    }

    #[cfg(test)]
    impl Drop for ObserveRouteGuard {
        fn drop(&mut self) {
            OBSERVE_ROUTE.set(self.prev_observe);
            LAST_OBSERVED_ROUTE.set(self.prev_route);
        }
    }

    #[cfg(test)]
    pub(crate) fn record_read_route(route: ObservedRoute) {
        if OBSERVE_ROUTE.get() {
            LAST_OBSERVED_ROUTE.set(Some(route));
        }
    }

    #[cfg(test)]
    pub(crate) fn take_observed_route() -> Option<ObservedRoute> {
        LAST_OBSERVED_ROUTE.take()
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

    /// Installs (or clears) a one-shot hook that runs immediately before the second key of a
    /// multi-key point-read fallback, letting tests inject a deterministic mid-batch commit
    /// across `multi_get`, `multi_get_pinned_with`, and `warm_multi_get`.
    #[cfg(test)]
    pub(crate) fn set_between_point_reads_hook(hook: Option<Box<dyn FnOnce()>>) {
        BETWEEN_POINT_READS_HOOK.set(hook);
    }

    #[cfg(test)]
    pub(crate) fn run_between_point_reads_hook() {
        if let Some(hook) = BETWEEN_POINT_READS_HOOK.take() {
            hook();
        }
    }
}

/// Process-wide default `ReadOptions` reused across all non-snapshot point reads
/// (`async_io = false`), avoiding a C++ `rocksdb_readoptions_t` heap allocation + free per read.
static DEFAULT_READ_OPTS: LazyLock<ReadOptions> = LazyLock::new(ReadOptions::default);

/// Process-wide non-caching `ReadOptions` (`fill_cache = false`, `async_io = false`) for
/// speculative point reads that populate application-level caches without polluting the shared
/// RocksDB block cache.
static DEFAULT_READ_OPTS_NO_CACHE: LazyLock<ReadOptions> = LazyLock::new(|| {
    let mut read_opts = ReadOptions::default();
    read_opts.fill_cache(false);
    read_opts
});

/// Process-wide `ReadOptions` for batched `MultiGet` reads (`async_io = true` under
/// `rocksdb-io-uring` so RocksDB's C++20 coroutine `MultiGetAsync` submits cross-SST reads
/// concurrently over `io_uring`).
#[cfg(feature = "rocksdb-io-uring")]
static BATCHED_READ_OPTS: LazyLock<ReadOptions> = LazyLock::new(|| {
    let mut read_opts = ReadOptions::default();
    read_opts.set_async_io(true);
    read_opts
});

/// Process-wide non-caching `ReadOptions` (`fill_cache = false`, `async_io = true` under
/// `rocksdb-io-uring`) for speculative batched `MultiGet` reads.
#[cfg(feature = "rocksdb-io-uring")]
static BATCHED_READ_OPTS_NO_CACHE: LazyLock<ReadOptions> = LazyLock::new(|| {
    let mut read_opts = ReadOptions::default();
    read_opts.fill_cache(false);
    read_opts.set_async_io(true);
    read_opts
});

#[inline]
fn batched_read_opts() -> &'static ReadOptions {
    #[cfg(feature = "rocksdb-io-uring")]
    {
        &BATCHED_READ_OPTS
    }
    #[cfg(not(feature = "rocksdb-io-uring"))]
    {
        &DEFAULT_READ_OPTS
    }
}

#[inline]
fn batched_read_opts_no_cache() -> &'static ReadOptions {
    #[cfg(feature = "rocksdb-io-uring")]
    {
        &BATCHED_READ_OPTS_NO_CACHE
    }
    #[cfg(not(feature = "rocksdb-io-uring"))]
    {
        &DEFAULT_READ_OPTS_NO_CACHE
    }
}

/// Process-wide default `WriteOptions` reused across commits, avoiding per-commit C++
/// `rocksdb_writeoptions_t` allocation + free.
static DEFAULT_WRITE_OPTS: LazyLock<WriteOptions> = LazyLock::new(WriteOptions::default);

/// Eagerly initializes process-wide RocksDB `ReadOptions`/`WriteOptions` statics so the first
/// `engine_newPayload` incurs zero lazy option allocation stalls without eagerly spawning the
/// fallback `rocksdb-read` pool (registered persistent pools run batched reads inline).
pub(crate) fn warm_up_runtime() {
    std::hint::black_box(&*DEFAULT_READ_OPTS);
    std::hint::black_box(&*DEFAULT_READ_OPTS_NO_CACHE);
    std::hint::black_box(&*DEFAULT_WRITE_OPTS);
    #[cfg(feature = "rocksdb-io-uring")]
    {
        std::hint::black_box(&*BATCHED_READ_OPTS);
        std::hint::black_box(&*BATCHED_READ_OPTS_NO_CACHE);
    }
}

/// Column families pre-resolved at DB open time, ordered with the hottest state/trie tables first.
const CACHED_TABLES: [&str; 22] = [
    STORAGE_FLATKEYVALUE,
    ACCOUNT_FLATKEYVALUE,
    STORAGE_TRIE_NODES,
    ACCOUNT_TRIE_NODES,
    ACCOUNT_CODES,
    ACCOUNT_CODE_METADATA,
    HEADERS,
    CANONICAL_BLOCK_HASHES,
    BODIES,
    BLOCK_NUMBERS,
    RECEIPTS_V2,
    TRANSACTION_LOCATIONS,
    STATE_HISTORY,
    MISC_VALUES,
    CHAIN_DATA,
    BLOCK_ACCESS_LISTS,
    EXECUTION_WITNESSES,
    PENDING_BLOCKS,
    SNAP_STATE,
    INVALID_CHAINS,
    FULLSYNC_HEADERS,
    BAD_BLOCKS,
];

#[inline]
fn cached_table_index(table: &str) -> Option<usize> {
    match table {
        STORAGE_FLATKEYVALUE => Some(0),
        ACCOUNT_FLATKEYVALUE => Some(1),
        STORAGE_TRIE_NODES => Some(2),
        ACCOUNT_TRIE_NODES => Some(3),
        ACCOUNT_CODES => Some(4),
        ACCOUNT_CODE_METADATA => Some(5),
        HEADERS => Some(6),
        CANONICAL_BLOCK_HASHES => Some(7),
        BODIES => Some(8),
        BLOCK_NUMBERS => Some(9),
        RECEIPTS_V2 => Some(10),
        TRANSACTION_LOCATIONS => Some(11),
        STATE_HISTORY => Some(12),
        MISC_VALUES => Some(13),
        CHAIN_DATA => Some(14),
        BLOCK_ACCESS_LISTS => Some(15),
        EXECUTION_WITNESSES => Some(16),
        PENDING_BLOCKS => Some(17),
        SNAP_STATE => Some(18),
        INVALID_CHAINS => Some(19),
        FULLSYNC_HEADERS => Some(20),
        BAD_BLOCKS => Some(21),
        _ => None,
    }
}

mod db_handle {
    use super::{CACHED_TABLES, cached_table_index};
    use rocksdb::checkpoint::Checkpoint;
    use rocksdb::{
        AsColumnFamilyRef, BoundColumnFamily, DBIteratorWithThreadMode, DBPinnableSlice,
        DBWithThreadMode, FlushOptions, IteratorMode, MultiThreaded, ReadOptions,
        SnapshotWithThreadMode, WriteBatch, WriteOptions,
    };
    use std::mem::ManuallyDrop;
    use std::sync::Arc;

    /// Borrowed or dynamically looked-up column family handle, lifetime-bound to `&'a RocksDBHandle`.
    ///
    /// All standard `TABLES` hit `Cached`, avoiding RocksDB's internal `RwLock::read()`,
    /// map lookup, and `Arc<BoundColumnFamily>` refcount bounces on every read and write.
    /// Shortening the inner `BoundColumnFamily` lifetime to `'a` prevents callers from cloning
    /// a handle that could outlive the borrowed DB.
    pub(super) enum CfHandle<'a> {
        Cached(&'a Arc<BoundColumnFamily<'a>>),
        Dynamic(Arc<BoundColumnFamily<'a>>),
    }

    impl<'a> CfHandle<'a> {
        #[inline]
        pub(super) fn as_cf(&self) -> &Arc<BoundColumnFamily<'a>> {
            match self {
                Self::Cached(cf) => cf,
                Self::Dynamic(cf) => cf,
            }
        }
    }

    /// Owns the RocksDB instance together with pre-resolved column family handles for all
    /// `CACHED_TABLES`, guaranteeing handles are dropped before the underlying DB and
    /// cancelling background work when the last `Arc<RocksDBHandle>` is dropped.
    ///
    /// Encapsulated in its own module with narrow methods so callers cannot invoke `create_cf`
    /// or raw `drop_cf` on cached column families and leave stale handles or cached misses.
    pub(super) struct RocksDBHandle {
        /// Owning raw pointer from `Box::into_raw` so `cfs` can borrow it for `'static`
        /// while preserving deallocation provenance for `Box::from_raw` in `Drop`.
        db: *mut DBWithThreadMode<MultiThreaded>,
        /// Pre-resolved handles for `CACHED_TABLES`; dropped before `db` in `Drop`.
        cfs: ManuallyDrop<[Option<Arc<BoundColumnFamily<'static>>>; CACHED_TABLES.len()]>,
        /// Per-DB test counters tracking actual RocksDB copying point reads (`get_cf_opt`),
        /// zero-copy pinned point reads (`get_pinned_cf_opt`), and native
        /// `batched_multi_get_cf_opt` calls.
        #[cfg(test)]
        copying_point_read_calls: std::sync::atomic::AtomicUsize,
        #[cfg(test)]
        pinned_point_read_calls: std::sync::atomic::AtomicUsize,
        #[cfg(test)]
        native_multi_get_calls: std::sync::atomic::AtomicUsize,
        /// Process-wide datadir ownership guard dropped AFTER `RocksDBHandle::drop` closes the
        /// underlying C++ `DB` (`LOCK` fd), coordinating same-process exclusion with
        /// `EthrexDbChainHistory` without ever opening/closing a duplicate POSIX `fcntl` fd.
        _process_lock: Option<crate::store::ProcessDatadirLockGuard>,
        /// Optional exclusive datadir lock guard retained on writable RocksDB instances.
        /// Declared LAST so `RocksDBHandle::drop` finishes `cancel_all_background_work(true)` and
        /// closes the underlying `DB` BEFORE Rust drops this field and releases `LOCK_EX`.
        /// Because `RocksDBBackend`, `RocksDBReadTx`, and escaping tries all hold
        /// `Arc<RocksDBHandle>`, `LOCK_EX` cannot be released until the final handle drops.
        exclusive_datadir_lock: std::sync::OnceLock<Arc<dyn std::any::Any + Send + Sync>>,
    }

    // SAFETY: `db` uniquely owns a heap-allocated `DBWithThreadMode<MultiThreaded>` (which is
    // `Send + Sync`) and `cfs` only holds `Arc<BoundColumnFamily>` handles (`Send + Sync`)
    // dropped before `db` in `Drop`.
    unsafe impl Send for RocksDBHandle {}
    unsafe impl Sync for RocksDBHandle {}

    impl RocksDBHandle {
        pub(super) fn new(
            db: DBWithThreadMode<MultiThreaded>,
            process_lock: Option<crate::store::ProcessDatadirLockGuard>,
        ) -> Self {
            let db = Box::into_raw(Box::new(db));
            // SAFETY: `db` stays alive at this stable heap address until `RocksDBHandle::drop`
            // drops `cfs` first and then reclaims `db` via `Box::from_raw`.
            let db_ref: &'static DBWithThreadMode<MultiThreaded> = unsafe { &*db };
            let cfs =
                ManuallyDrop::new(std::array::from_fn(|i| db_ref.cf_handle(CACHED_TABLES[i])));
            Self {
                db,
                cfs,
                #[cfg(test)]
                copying_point_read_calls: std::sync::atomic::AtomicUsize::new(0),
                #[cfg(test)]
                pinned_point_read_calls: std::sync::atomic::AtomicUsize::new(0),
                #[cfg(test)]
                native_multi_get_calls: std::sync::atomic::AtomicUsize::new(0),
                _process_lock: process_lock,
                exclusive_datadir_lock: std::sync::OnceLock::new(),
            }
        }

        pub(super) fn set_exclusive_datadir_lock(
            &self,
            lock: Arc<dyn std::any::Any + Send + Sync>,
        ) {
            let _ = self.exclusive_datadir_lock.set(lock);
        }

        /// Returns and resets `(copying_point_reads, pinned_point_reads, native_multi_gets)`.
        #[cfg(test)]
        pub(super) fn take_read_counts(&self) -> (usize, usize, usize) {
            (
                self.copying_point_read_calls
                    .swap(0, std::sync::atomic::Ordering::AcqRel),
                self.pinned_point_read_calls
                    .swap(0, std::sync::atomic::Ordering::AcqRel),
                self.native_multi_get_calls
                    .swap(0, std::sync::atomic::Ordering::AcqRel),
            )
        }

        #[cfg(unix)]
        pub(super) fn pinned_datadir_fd(&self) -> Option<&rustix::fd::OwnedFd> {
            self._process_lock.as_ref().map(|g| g.dir_fd())
        }

        pub(super) fn verify_lock_attached(&self) -> Result<(), crate::error::StoreError> {
            if let Some(ref lock) = self._process_lock {
                lock.verify_lock_attached()?;
            }
            Ok(())
        }

        #[inline]
        fn db(&self) -> &DBWithThreadMode<MultiThreaded> {
            // SAFETY: `self.db` remains valid until `Drop`.
            unsafe { &*self.db }
        }

        #[cfg(test)]
        #[inline]
        pub(super) fn raw_db(&self) -> &DBWithThreadMode<MultiThreaded> {
            self.db()
        }

        #[inline]
        pub(super) fn cf_handle_fast(&self, table: &str) -> Option<CfHandle<'_>> {
            if let Some(idx) = cached_table_index(table) {
                return self.cfs[idx].as_ref().map(CfHandle::Cached);
            }
            self.db().cf_handle(table).map(CfHandle::Dynamic)
        }

        #[inline]
        pub(super) fn cf_handle_owned(&self, table: &str) -> Option<Arc<BoundColumnFamily<'_>>> {
            self.db().cf_handle(table)
        }

        /// Drops a non-cached obsolete column family. Refuses any table in `CACHED_TABLES`
        /// so the pre-resolved handle cache can never become stale.
        pub(super) fn drop_obsolete_cf(&self, cf_name: &str) -> Result<(), super::StoreError> {
            if cached_table_index(cf_name).is_some() {
                return Err(super::StoreError::Custom(format!(
                    "refusing to drop cached column family '{cf_name}'"
                )));
            }
            self.db()
                .drop_cf(cf_name)
                .map_err(|e| super::StoreError::Custom(e.to_string()))
        }

        #[inline]
        pub(super) fn snapshot(
            &self,
        ) -> SnapshotWithThreadMode<'_, DBWithThreadMode<MultiThreaded>> {
            self.db().snapshot()
        }

        #[inline]
        pub(super) fn get_cf_opt<K: AsRef<[u8]>>(
            &self,
            cf: &impl AsColumnFamilyRef,
            key: K,
            readopts: &ReadOptions,
        ) -> Result<Option<Vec<u8>>, rocksdb::Error> {
            #[cfg(test)]
            self.copying_point_read_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.db().get_cf_opt(cf, key, readopts)
        }

        #[inline]
        pub(super) fn get_pinned_cf_opt<K: AsRef<[u8]>>(
            &self,
            cf: &impl AsColumnFamilyRef,
            key: K,
            readopts: &ReadOptions,
        ) -> Result<Option<DBPinnableSlice<'_>>, rocksdb::Error> {
            #[cfg(test)]
            self.pinned_point_read_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.db().get_pinned_cf_opt(cf, key, readopts)
        }

        #[inline]
        pub(super) fn batched_multi_get_cf_opt<'a, K, I>(
            &'a self,
            cf: &impl AsColumnFamilyRef,
            keys: I,
            sorted_input: bool,
            readopts: &ReadOptions,
        ) -> Vec<Result<Option<DBPinnableSlice<'a>>, rocksdb::Error>>
        where
            K: AsRef<[u8]> + 'a + ?Sized,
            I: IntoIterator<Item = &'a K>,
        {
            #[cfg(test)]
            self.native_multi_get_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.db()
                .batched_multi_get_cf_opt(cf, keys, sorted_input, readopts)
        }

        #[inline]
        pub(super) fn iterator_cf<'a>(
            &'a self,
            cf: &impl AsColumnFamilyRef,
            mode: IteratorMode,
        ) -> DBIteratorWithThreadMode<'a, DBWithThreadMode<MultiThreaded>> {
            self.db().iterator_cf(cf, mode)
        }

        #[inline]
        pub(super) fn prefix_iterator_cf<'a, P: AsRef<[u8]>>(
            &'a self,
            cf: &impl AsColumnFamilyRef,
            prefix: P,
        ) -> DBIteratorWithThreadMode<'a, DBWithThreadMode<MultiThreaded>> {
            self.db().prefix_iterator_cf(cf, prefix)
        }

        #[inline]
        pub(super) fn write_opt(
            &self,
            batch: WriteBatch,
            writeopts: &WriteOptions,
        ) -> Result<(), rocksdb::Error> {
            self.db().write_opt(batch, writeopts)
        }

        #[inline]
        pub(super) fn flush_cf(&self, cf: &impl AsColumnFamilyRef) -> Result<(), rocksdb::Error> {
            self.db().flush_cf(cf)
        }

        #[inline]
        pub(super) fn compact_range_cf(&self, cf: &impl AsColumnFamilyRef) {
            let mut compact = rocksdb::CompactOptions::default();
            compact.set_bottommost_level_compaction(rocksdb::BottommostLevelCompaction::Force);
            self.db()
                .compact_range_cf_opt(cf, None::<&[u8]>, None::<&[u8]>, &compact);
        }

        #[inline]
        pub(super) fn flush_cf_opt(
            &self,
            cf: &impl AsColumnFamilyRef,
            flushopts: &FlushOptions,
        ) -> Result<(), rocksdb::Error> {
            self.db().flush_cf_opt(cf, flushopts)
        }

        #[inline]
        pub(super) fn flush_wal(&self, sync: bool) -> Result<(), rocksdb::Error> {
            self.db().flush_wal(sync)
        }

        #[inline]
        pub(super) fn property_int_value(&self, name: &str) -> Result<Option<u64>, rocksdb::Error> {
            self.db().property_int_value(name)
        }

        #[inline]
        pub(super) fn property_int_value_cf(
            &self,
            cf: &impl AsColumnFamilyRef,
            name: &str,
        ) -> Result<Option<u64>, rocksdb::Error> {
            self.db().property_int_value_cf(cf, name)
        }

        #[inline]
        pub(super) fn property_value_cf(
            &self,
            cf: &impl AsColumnFamilyRef,
            name: &str,
        ) -> Result<Option<String>, rocksdb::Error> {
            self.db().property_value_cf(cf, name)
        }

        #[inline]
        pub(super) fn checkpoint(&self) -> Result<Checkpoint<'_>, rocksdb::Error> {
            Checkpoint::new(self.db())
        }
    }

    impl Drop for RocksDBHandle {
        fn drop(&mut self) {
            // SAFETY: `cfs` borrow `db`, so they are dropped first; `db` was allocated via
            // `Box::into_raw` in `RocksDBHandle::new` and is reclaimed only here. Stop background
            // threads before closing the DB (see https://github.com/facebook/rocksdb/issues/11349).
            unsafe {
                ManuallyDrop::drop(&mut self.cfs);
                let db = Box::from_raw(self.db);
                db.cancel_all_background_work(true);
                drop(db);
            }
        }
    }
}

use db_handle::{CfHandle, RocksDBHandle};

/// Result of scanning a non-empty key slice for lexicographic order and uniqueness.
#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyOrder {
    /// Every element equals `keys[0]` (including `keys.len() == 1`): resolve with a single point
    /// read and fan out to `0..keys.len()`, avoiding MultiGet FFI arrays and sort/scatter buffers.
    SingleDistinct,
    /// Strictly increasing with `keys.len() >= 2`: already sorted and duplicate-free
    /// (`sorted_input = true` directly).
    SortedUnique,
    /// Unsorted and/or contains duplicates across `>= 2` distinct keys: sort & deduplicate before
    /// calling RocksDB.
    NeedsSortOrDedup,
}

#[inline]
fn classify_key_order(keys: &[&[u8]]) -> KeyOrder {
    let Some((&first, rest)) = keys.split_first() else {
        return KeyOrder::SortedUnique;
    };
    if rest.is_empty() {
        return KeyOrder::SingleDistinct;
    }
    let mut prev = first;
    let mut strictly_increasing = true;
    let mut all_equal = true;
    for &key in rest {
        if key != first {
            all_equal = false;
        }
        if prev >= key {
            strictly_increasing = false;
        }
        if !all_equal && !strictly_increasing {
            return KeyOrder::NeedsSortOrDedup;
        }
        prev = key;
    }
    if all_equal {
        KeyOrder::SingleDistinct
    } else {
        KeyOrder::SortedUnique
    }
}

/// Resolves a batch whose keys are all identical (`count >= 1`) with a single point read,
/// bypassing native MultiGet FFI arrays and sort/scatter allocations.
fn multi_get_single_distinct(
    db: &RocksDBHandle,
    cf: &Arc<BoundColumnFamily<'_>>,
    table: &'static str,
    key: &[u8],
    count: usize,
    read_opts: &ReadOptions,
) -> Vec<Result<Option<Vec<u8>>, StoreError>> {
    if count == 0 {
        return Vec::new();
    }
    match db.get_cf_opt(cf, key, read_opts) {
        Ok(val) => {
            let mut out = Vec::with_capacity(count);
            for _ in 1..count {
                out.push(Ok(val.clone()));
            }
            out.push(Ok(val));
            out
        }
        Err(e) => {
            let msg = format!("multi_get {table}: {e}");
            let mut out = Vec::with_capacity(count);
            for _ in 1..count {
                out.push(Err(StoreError::Custom(msg.clone())));
            }
            out.push(Err(StoreError::Custom(msg)));
            out
        }
    }
}

/// Resolves a pinned batch whose keys are all identical (`count >= 1`) with a single pinned
/// point read, delivering the borrowed slice to every index `0..count`.
fn multi_get_pinned_single_distinct(
    db: &RocksDBHandle,
    cf: &Arc<BoundColumnFamily<'_>>,
    table: &'static str,
    key: &[u8],
    count: usize,
    read_opts: &ReadOptions,
    f: &mut dyn FnMut(usize, PinnedSliceResult<'_>),
) {
    if count == 0 {
        return;
    }
    match db.get_pinned_cf_opt(cf, key, read_opts) {
        Ok(value) => {
            let slice = value.as_deref();
            for idx in 0..count {
                f(idx, Ok(slice));
            }
        }
        Err(e) => {
            let msg = format!("multi_get {table}: {e}");
            for idx in 1..count {
                f(idx - 1, Err(StoreError::Custom(msg.clone())));
            }
            f(count - 1, Err(StoreError::Custom(msg)));
        }
    }
}

/// Sorted, deduplicated view of an unsorted or duplicate-containing key slice.
///
/// Built inside the admitted read worker so callers waiting on the read pool hold zero scratch
/// buffers. When every key in `keys` is distinct, only `order` is allocated (`run_ends` remains
/// empty and no separate unique-key buffer is allocated). When duplicates exist, `run_ends`
/// stores the exclusive end offset in `order` for each unique key run so `unique_keys_iter()`
/// yields each distinct key once in sorted order and maps it back to every original index in
/// `order[run_start..run_ends[u]]`.
struct SortedBatchKeys<'a> {
    keys: &'a [&'a [u8]],
    order: Vec<usize>,
    run_ends: Vec<usize>,
}

impl<'a> SortedBatchKeys<'a> {
    fn from_keys(keys: &'a [&'a [u8]]) -> Self {
        let mut order: Vec<usize> = (0..keys.len()).collect();
        order.sort_unstable_by(|&a, &b| keys[a].cmp(keys[b]));

        let has_dups = order.windows(2).any(|w| keys[w[0]] == keys[w[1]]);
        let run_ends = if !has_dups {
            Vec::new()
        } else {
            let mut ends: Vec<usize> = Vec::with_capacity(order.len());
            for pos in 0..order.len() {
                if pos > 0 && keys[order[pos]] == keys[order[pos - 1]] {
                    if let Some(end) = ends.last_mut() {
                        *end = pos + 1;
                    }
                } else {
                    ends.push(pos + 1);
                }
            }
            ends
        };
        Self {
            keys,
            order,
            run_ends,
        }
    }

    #[inline]
    fn unique_len(&self) -> usize {
        if self.run_ends.is_empty() {
            self.order.len()
        } else {
            self.run_ends.len()
        }
    }

    #[inline]
    fn unique_keys_iter(&self) -> impl ExactSizeIterator<Item = &'a [u8]> + '_ {
        let keys = self.keys;
        let order = &self.order;
        let run_ends = &self.run_ends;
        (0..self.unique_len()).map(move |u_idx| {
            let order_pos = if run_ends.is_empty() {
                u_idx
            } else if u_idx == 0 {
                0
            } else {
                run_ends[u_idx - 1]
            };
            keys[order[order_pos]]
        })
    }

    #[inline]
    fn for_each_original_index(&self, unique_idx: usize, mut f: impl FnMut(usize)) {
        if self.run_ends.is_empty() {
            f(self.order[unique_idx]);
            return;
        }
        let start = if unique_idx == 0 {
            0
        } else {
            self.run_ends[unique_idx - 1]
        };
        let end = self.run_ends[unique_idx];
        for &orig_idx in &self.order[start..end] {
            f(orig_idx);
        }
    }

    #[inline]
    fn multiplicity(&self, unique_idx: usize) -> usize {
        if self.run_ends.is_empty() {
            return 1;
        }
        let start = if unique_idx == 0 {
            0
        } else {
            self.run_ends[unique_idx - 1]
        };
        self.run_ends[unique_idx] - start
    }

    #[inline]
    fn new_owned_output(&self) -> Vec<Result<Option<Vec<u8>>, StoreError>> {
        (0..self.keys.len()).map(|_| Ok(None)).collect()
    }

    #[inline]
    fn scatter_one(
        &self,
        out: &mut [Result<Option<Vec<u8>>, StoreError>],
        u_idx: usize,
        res: Result<Option<Vec<u8>>, StoreError>,
    ) {
        if self.run_ends.is_empty() {
            out[self.order[u_idx]] = res;
            return;
        }
        let start = if u_idx == 0 {
            0
        } else {
            self.run_ends[u_idx - 1]
        };
        let indices = &self.order[start..self.run_ends[u_idx]];
        if let Some((&last, rest)) = indices.split_last() {
            match res {
                Ok(val) => {
                    for &idx in rest {
                        out[idx] = Ok(val.clone());
                    }
                    out[last] = Ok(val);
                }
                Err(err) => {
                    let msg = err.to_string();
                    for &idx in rest {
                        out[idx] = Err(StoreError::Custom(msg.clone()));
                    }
                    out[last] = Err(err);
                }
            }
        }
    }

    fn scatter_owned_iter(
        &self,
        unique_results: impl IntoIterator<Item = Result<Option<Vec<u8>>, StoreError>>,
    ) -> Vec<Result<Option<Vec<u8>>, StoreError>> {
        let mut out = self.new_owned_output();
        let mut delivered = 0usize;
        for (u_idx, res) in unique_results.into_iter().enumerate() {
            self.scatter_one(&mut out, u_idx, res);
            delivered += 1;
        }
        debug_assert_eq!(delivered, self.unique_len());
        if delivered < self.unique_len() {
            for u_idx in delivered..self.unique_len() {
                self.scatter_one(
                    &mut out,
                    u_idx,
                    Err(StoreError::Custom(
                        "missing deduplicated multi_get result".to_string(),
                    )),
                );
            }
        }
        out
    }
}

/// Shared point-read fallback across `warm_multi_get`, `multi_get`, and `multi_get_pinned_with`.
///
/// Binds a single RocksDB snapshot when `snapshot_for_point_reads && keys.len() > 1` so live
/// multi-key fallbacks cannot straddle a concurrent commit; snapshot views already bind
/// `read_opts` to their snapshot.
fn point_read_keys_pinned_with<'k>(
    db: &RocksDBHandle,
    cf: &Arc<BoundColumnFamily<'_>>,
    keys: impl ExactSizeIterator<Item = &'k [u8]>,
    read_opts: &ReadOptions,
    snapshot_for_point_reads: bool,
    mut on_result: impl FnMut(usize, Result<Option<rocksdb::DBPinnableSlice<'_>>, rocksdb::Error>),
) {
    if snapshot_for_point_reads && keys.len() > 1 {
        let snapshot = db.snapshot();
        let mut snapshot_opts = ReadOptions::default();
        snapshot_opts.set_snapshot(&snapshot);
        for (idx, key) in keys.enumerate() {
            #[cfg(test)]
            if idx == 1 {
                batched_reads::run_between_point_reads_hook();
            }
            on_result(idx, db.get_pinned_cf_opt(cf, key, &snapshot_opts));
        }
    } else {
        for (idx, key) in keys.enumerate() {
            #[cfg(test)]
            if idx == 1 {
                batched_reads::run_between_point_reads_hook();
            }
            on_result(idx, db.get_pinned_cf_opt(cf, key, read_opts));
        }
    }
}

/// Like [`point_read_keys_pinned_with`], polling `should_stop` before each point read and
/// returning `false` if stopped early. Preserves `fill_cache` on fresh point-read snapshots.
#[allow(clippy::too_many_arguments)]
fn point_read_keys_pinned_until<'k>(
    db: &RocksDBHandle,
    cf: &Arc<BoundColumnFamily<'_>>,
    keys: impl ExactSizeIterator<Item = &'k [u8]>,
    read_opts: &ReadOptions,
    fill_cache: bool,
    snapshot_for_point_reads: bool,
    should_stop: &(dyn Fn() -> bool + Sync),
    mut on_result: impl FnMut(usize, Result<Option<rocksdb::DBPinnableSlice<'_>>, rocksdb::Error>),
) -> bool {
    if snapshot_for_point_reads && keys.len() > 1 {
        let snapshot = db.snapshot();
        let mut snapshot_opts = ReadOptions::default();
        snapshot_opts.set_snapshot(&snapshot);
        snapshot_opts.fill_cache(fill_cache);
        for (idx, key) in keys.enumerate() {
            if should_stop() {
                return false;
            }
            #[cfg(test)]
            if idx == 1 {
                batched_reads::run_between_point_reads_hook();
            }
            on_result(idx, db.get_pinned_cf_opt(cf, key, &snapshot_opts));
        }
    } else {
        for (idx, key) in keys.enumerate() {
            if should_stop() {
                return false;
            }
            #[cfg(test)]
            if idx == 1 {
                batched_reads::run_between_point_reads_hook();
            }
            on_result(idx, db.get_pinned_cf_opt(cf, key, read_opts));
        }
    }
    !should_stop()
}

/// Shared implementation for `StorageReadView::warm_multi_get` on both live and snapshot views.
///
/// Always uses pinned reads on the speculative lane (or a single pinned point read for
/// `KeyOrder::SingleDistinct`), avoiding `Vec<u8>` value copies and duplicate clones, and polls
/// `should_stop` before starting and between point reads in fallback mode.
#[allow(clippy::too_many_arguments)]
fn warm_multi_get_impl(
    db: &RocksDBHandle,
    cf: &Arc<BoundColumnFamily<'_>>,
    keys: &[&[u8]],
    batched_read_opts: &ReadOptions,
    use_async_io: bool,
    point_reads: (&ReadOptions, bool),
    should_stop: &(dyn Fn() -> bool + Sync),
    attempted_counter: Option<&std::sync::atomic::AtomicUsize>,
) -> (usize, usize, bool) {
    if should_stop() {
        return (0, 0, false);
    }
    let (point_read_opts, snapshot_for_point_reads) = point_reads;
    let record_attempt = |n: usize| {
        if let Some(c) = attempted_counter {
            c.fetch_add(n, Ordering::Release);
        }
    };
    match classify_key_order(keys) {
        KeyOrder::SingleDistinct => {
            record_attempt(keys.len());
            match db.get_pinned_cf_opt(cf, keys[0], point_read_opts) {
                Ok(Some(_)) => (keys.len(), keys.len(), true),
                Ok(None) => (0, keys.len(), true),
                Err(_) => (0, keys.len(), false),
            }
        }
        KeyOrder::SortedUnique => run_batched_read(
            keys.len(),
            use_async_io,
            ReadLane::Speculative,
            || {
                if should_stop() {
                    return (0, 0, false);
                }
                record_attempt(keys.len());
                let mut hits = 0usize;
                let mut all_ok = true;
                for res in
                    db.batched_multi_get_cf_opt(cf, keys.iter().copied(), true, batched_read_opts)
                {
                    match res {
                        Ok(Some(_)) => hits += 1,
                        Ok(None) => {}
                        Err(_) => all_ok = false,
                    }
                }
                (hits, keys.len(), all_ok)
            },
            || {
                let mut hits = 0usize;
                let mut attempted = 0usize;
                let mut all_ok = true;
                let finished = point_read_keys_pinned_until(
                    db,
                    cf,
                    keys.iter().copied(),
                    point_read_opts,
                    true,
                    snapshot_for_point_reads,
                    should_stop,
                    |_, res| {
                        attempted += 1;
                        record_attempt(1);
                        match res {
                            Ok(Some(_)) => hits += 1,
                            Ok(None) => {}
                            Err(_) => all_ok = false,
                        }
                    },
                );
                (hits, attempted, all_ok && finished)
            },
        ),
        KeyOrder::NeedsSortOrDedup => run_batched_read(
            keys.len(),
            use_async_io,
            ReadLane::Speculative,
            || {
                if should_stop() {
                    return (0, 0, false);
                }
                let sorted = SortedBatchKeys::from_keys(keys);
                record_attempt(keys.len());
                let mut hits = 0usize;
                let mut all_ok = true;
                for (u_idx, res) in db
                    .batched_multi_get_cf_opt(
                        cf,
                        sorted.unique_keys_iter(),
                        true,
                        batched_read_opts,
                    )
                    .into_iter()
                    .enumerate()
                {
                    match res {
                        Ok(Some(_)) => hits += sorted.multiplicity(u_idx),
                        Ok(None) => {}
                        Err(_) => all_ok = false,
                    }
                }
                (hits, keys.len(), all_ok)
            },
            || {
                let sorted = SortedBatchKeys::from_keys(keys);
                let mut hits = 0usize;
                let mut attempted = 0usize;
                let mut all_ok = true;
                let finished = point_read_keys_pinned_until(
                    db,
                    cf,
                    sorted.unique_keys_iter(),
                    point_read_opts,
                    true,
                    snapshot_for_point_reads,
                    should_stop,
                    |u_idx, res| {
                        let mult = sorted.multiplicity(u_idx);
                        attempted += mult;
                        record_attempt(mult);
                        match res {
                            Ok(Some(_)) => hits += mult,
                            Ok(None) => {}
                            Err(_) => all_ok = false,
                        }
                    },
                );
                (hits, attempted, all_ok && finished)
            },
        ),
    }
}

/// Non-blocking, live-only (no RocksDB snapshot) SST filter probe batch on `ReadLane::Speculative`.
/// Defers immediately without blocking foreground work if the speculative pool is busy.
fn warm_sst_probe_batch_impl(
    db: &RocksDBHandle,
    cf: &Arc<BoundColumnFamily<'_>>,
    keys: &[&[u8]],
    batched_read_opts: &ReadOptions,
    use_async_io: bool,
    should_stop: &(dyn Fn() -> bool + Sync),
) -> (usize, usize, bool) {
    if should_stop() {
        return (0, 0, false);
    }
    if keys.is_empty() {
        return (0, 0, true);
    }
    match classify_key_order(keys) {
        KeyOrder::SingleDistinct => match db.get_pinned_cf_opt(cf, keys[0], &DEFAULT_READ_OPTS) {
            Ok(Some(_)) => (keys.len(), keys.len(), true),
            Ok(None) => (0, keys.len(), true),
            Err(_) => (0, keys.len(), false),
        },
        KeyOrder::SortedUnique => match run_speculative_batched_read(
            keys.len(),
            use_async_io,
            should_stop,
            || {
                if should_stop() {
                    return (0, 0, false);
                }
                let mut hits = 0usize;
                let mut all_ok = true;
                for res in
                    db.batched_multi_get_cf_opt(cf, keys.iter().copied(), true, batched_read_opts)
                {
                    match res {
                        Ok(Some(_)) => hits += 1,
                        Ok(None) => {}
                        Err(_) => all_ok = false,
                    }
                }
                (hits, keys.len(), all_ok)
            },
            || {
                let mut hits = 0usize;
                let mut attempted = 0usize;
                let mut all_ok = true;
                let finished = point_read_keys_pinned_until(
                    db,
                    cf,
                    keys.iter().copied(),
                    &DEFAULT_READ_OPTS,
                    true,
                    false,
                    should_stop,
                    |_, res| {
                        attempted += 1;
                        match res {
                            Ok(Some(_)) => hits += 1,
                            Ok(None) => {}
                            Err(_) => all_ok = false,
                        }
                    },
                );
                Some((hits, attempted, all_ok && finished))
            },
        ) {
            SpeculativeReadOutcome::Completed(res) => res,
            SpeculativeReadOutcome::Cancelled | SpeculativeReadOutcome::Deferred => (0, 0, false),
        },
        KeyOrder::NeedsSortOrDedup => match run_speculative_batched_read(
            keys.len(),
            use_async_io,
            should_stop,
            || {
                if should_stop() {
                    return (0, 0, false);
                }
                let sorted = SortedBatchKeys::from_keys(keys);
                let mut hits = 0usize;
                let mut all_ok = true;
                for (u_idx, res) in db
                    .batched_multi_get_cf_opt(
                        cf,
                        sorted.unique_keys_iter(),
                        true,
                        batched_read_opts,
                    )
                    .into_iter()
                    .enumerate()
                {
                    match res {
                        Ok(Some(_)) => hits += sorted.multiplicity(u_idx),
                        Ok(None) => {}
                        Err(_) => all_ok = false,
                    }
                }
                (hits, keys.len(), all_ok)
            },
            || {
                let sorted = SortedBatchKeys::from_keys(keys);
                let mut hits = 0usize;
                let mut attempted = 0usize;
                let mut all_ok = true;
                let finished = point_read_keys_pinned_until(
                    db,
                    cf,
                    sorted.unique_keys_iter(),
                    &DEFAULT_READ_OPTS,
                    true,
                    false,
                    should_stop,
                    |u_idx, res| {
                        let mult = sorted.multiplicity(u_idx);
                        attempted += mult;
                        match res {
                            Ok(Some(_)) => hits += mult,
                            Ok(None) => {}
                            Err(_) => all_ok = false,
                        }
                    },
                );
                Some((hits, attempted, all_ok && finished))
            },
        ) {
            SpeculativeReadOutcome::Completed(res) => res,
            SpeculativeReadOutcome::Cancelled | SpeculativeReadOutcome::Deferred => (0, 0, false),
        },
    }
}

/// Copies a pinned slice into `Vec<u8>`, rejecting values larger than `max_value_bytes` BEFORE
/// allocating heap memory.
#[inline]
fn copy_pinned_bounded(
    table: &'static str,
    res: Result<Option<rocksdb::DBPinnableSlice<'_>>, rocksdb::Error>,
    max_value_bytes: Option<usize>,
) -> Result<Option<Vec<u8>>, StoreError> {
    match res {
        Ok(Some(slice)) => {
            if max_value_bytes.is_some_and(|max| slice.len() > max) {
                Err(StoreError::Custom(format!(
                    "speculative multi_get {table}: value exceeds max size ({} bytes)",
                    slice.len()
                )))
            } else {
                Ok(Some(slice.to_vec()))
            }
        }
        Ok(None) => Ok(None),
        Err(e) => Err(StoreError::Custom(format!(
            "speculative multi_get {table}: {e}"
        ))),
    }
}

/// Shared implementation for [`StorageReadView::speculative_multi_get_until`] on both live and
/// snapshot RocksDB read views. Routes strictly on `ReadLane::Speculative` with non-blocking
/// admission, preserving `fill_cache` across native batched and point-read fallback paths.
#[allow(clippy::too_many_arguments)]
fn speculative_multi_get_impl(
    db: &RocksDBHandle,
    cf: &Arc<BoundColumnFamily<'_>>,
    table: &'static str,
    keys: &[&[u8]],
    batched_read_opts: &ReadOptions,
    use_async_io: bool,
    point_read_opts: &ReadOptions,
    fill_cache: bool,
    max_value_bytes: Option<usize>,
    snapshot_for_point_reads: bool,
    should_stop: &(dyn Fn() -> bool + Sync),
) -> SpeculativeBatchResult {
    if should_stop() {
        return SpeculativeBatchResult::Cancelled;
    }
    if keys.is_empty() {
        return SpeculativeBatchResult::Completed(Vec::new());
    }
    match classify_key_order(keys) {
        KeyOrder::SingleDistinct => {
            let single = copy_pinned_bounded(
                table,
                db.get_pinned_cf_opt(cf, keys[0], point_read_opts),
                max_value_bytes,
            );
            if should_stop() {
                return SpeculativeBatchResult::Cancelled;
            }
            let out = match single {
                Ok(val) => {
                    let mut v = Vec::with_capacity(keys.len());
                    for _ in 1..keys.len() {
                        v.push(Ok(val.clone()));
                    }
                    v.push(Ok(val));
                    v
                }
                Err(err) => {
                    let msg = err.to_string();
                    let mut v = Vec::with_capacity(keys.len());
                    for _ in 1..keys.len() {
                        v.push(Err(StoreError::Custom(msg.clone())));
                    }
                    v.push(Err(err));
                    v
                }
            };
            SpeculativeBatchResult::Completed(out)
        }
        KeyOrder::SortedUnique => match run_speculative_batched_read(
            keys.len(),
            use_async_io,
            should_stop,
            || {
                if should_stop() {
                    return None;
                }
                let out: Vec<Result<Option<Vec<u8>>, StoreError>> = db
                    .batched_multi_get_cf_opt(cf, keys.iter().copied(), true, batched_read_opts)
                    .into_iter()
                    .map(|res| copy_pinned_bounded(table, res, max_value_bytes))
                    .collect();
                Some(out)
            },
            || {
                let mut out = Vec::with_capacity(keys.len());
                let finished = point_read_keys_pinned_until(
                    db,
                    cf,
                    keys.iter().copied(),
                    point_read_opts,
                    fill_cache,
                    snapshot_for_point_reads,
                    should_stop,
                    |_, res| out.push(copy_pinned_bounded(table, res, max_value_bytes)),
                );
                finished.then_some(Some(out))
            },
        ) {
            SpeculativeReadOutcome::Completed(Some(out)) => {
                if should_stop() {
                    SpeculativeBatchResult::Cancelled
                } else {
                    SpeculativeBatchResult::Completed(out)
                }
            }
            SpeculativeReadOutcome::Completed(None) | SpeculativeReadOutcome::Cancelled => {
                SpeculativeBatchResult::Cancelled
            }
            SpeculativeReadOutcome::Deferred => SpeculativeBatchResult::Deferred,
        },
        KeyOrder::NeedsSortOrDedup => match run_speculative_batched_read(
            keys.len(),
            use_async_io,
            should_stop,
            || {
                if should_stop() {
                    return None;
                }
                let sorted = SortedBatchKeys::from_keys(keys);
                let out = sorted.scatter_owned_iter(
                    db.batched_multi_get_cf_opt(
                        cf,
                        sorted.unique_keys_iter(),
                        true,
                        batched_read_opts,
                    )
                    .into_iter()
                    .map(|res| copy_pinned_bounded(table, res, max_value_bytes)),
                );
                Some(out)
            },
            || {
                let sorted = SortedBatchKeys::from_keys(keys);
                let mut out = sorted.new_owned_output();
                let finished = point_read_keys_pinned_until(
                    db,
                    cf,
                    sorted.unique_keys_iter(),
                    point_read_opts,
                    fill_cache,
                    snapshot_for_point_reads,
                    should_stop,
                    |u_idx, res| {
                        sorted.scatter_one(
                            &mut out,
                            u_idx,
                            copy_pinned_bounded(table, res, max_value_bytes),
                        );
                    },
                );
                finished.then_some(Some(out))
            },
        ) {
            SpeculativeReadOutcome::Completed(Some(out)) => {
                if should_stop() {
                    SpeculativeBatchResult::Cancelled
                } else {
                    SpeculativeBatchResult::Completed(out)
                }
            }
            SpeculativeReadOutcome::Completed(None) | SpeculativeReadOutcome::Cancelled => {
                SpeculativeBatchResult::Cancelled
            }
            SpeculativeReadOutcome::Deferred => SpeculativeBatchResult::Deferred,
        },
    }
}

/// Runs a foreground copying `multi_get` over `keys` (assumed strictly sorted and unique).
#[allow(clippy::too_many_arguments)]
fn multi_get_sorted_unique(
    db: &RocksDBHandle,
    cf: &Arc<BoundColumnFamily<'_>>,
    table: &'static str,
    keys: &[&[u8]],
    batched_read_opts: &ReadOptions,
    use_async_io: bool,
    point_read_opts: &ReadOptions,
    snapshot_for_point_reads: bool,
) -> Vec<Result<Option<Vec<u8>>, StoreError>> {
    let error = |e: rocksdb::Error| StoreError::Custom(format!("multi_get {table}: {e}"));
    run_batched_read(
        keys.len(),
        use_async_io,
        ReadLane::Foreground,
        || {
            db.batched_multi_get_cf_opt(cf, keys.iter().copied(), true, batched_read_opts)
                .into_iter()
                .map(|res| {
                    res.map(|opt| opt.map(|slice| slice.to_vec()))
                        .map_err(error)
                })
                .collect()
        },
        || {
            let mut out = Vec::with_capacity(keys.len());
            point_read_keys_pinned_with(
                db,
                cf,
                keys.iter().copied(),
                point_read_opts,
                snapshot_for_point_reads,
                |_, res| {
                    out.push(
                        res.map(|opt| opt.map(|slice| slice.to_vec()))
                            .map_err(error),
                    );
                },
            );
            out
        },
    )
}

/// Runs a foreground copying `multi_get` over unsorted or duplicate-containing `keys`.
/// Sorting and deduplication run inside the admitted read worker so callers waiting on the
/// read pool hold no scratch buffers.
#[allow(clippy::too_many_arguments)]
fn multi_get_unsorted_or_dup(
    db: &RocksDBHandle,
    cf: &Arc<BoundColumnFamily<'_>>,
    table: &'static str,
    keys: &[&[u8]],
    batched_read_opts: &ReadOptions,
    use_async_io: bool,
    point_read_opts: &ReadOptions,
    snapshot_for_point_reads: bool,
) -> Vec<Result<Option<Vec<u8>>, StoreError>> {
    let error = |e: rocksdb::Error| StoreError::Custom(format!("multi_get {table}: {e}"));
    run_batched_read(
        keys.len(),
        use_async_io,
        ReadLane::Foreground,
        || {
            let sorted = SortedBatchKeys::from_keys(keys);
            let iter = db
                .batched_multi_get_cf_opt(cf, sorted.unique_keys_iter(), true, batched_read_opts)
                .into_iter()
                .map(|res| {
                    res.map(|opt| opt.map(|slice| slice.to_vec()))
                        .map_err(error)
                });
            sorted.scatter_owned_iter(iter)
        },
        || {
            let sorted = SortedBatchKeys::from_keys(keys);
            let mut out = sorted.new_owned_output();
            point_read_keys_pinned_with(
                db,
                cf,
                sorted.unique_keys_iter(),
                point_read_opts,
                snapshot_for_point_reads,
                |u_idx, res| {
                    sorted.scatter_one(
                        &mut out,
                        u_idx,
                        res.map(|opt| opt.map(|slice| slice.to_vec()))
                            .map_err(error),
                    );
                },
            );
            out
        },
    )
}

/// Runs a foreground pinned `multi_get` over `keys` (assumed strictly sorted and unique).
#[allow(clippy::too_many_arguments)]
fn multi_get_pinned_sorted_unique(
    db: &RocksDBHandle,
    cf: &Arc<BoundColumnFamily<'_>>,
    table: &'static str,
    keys: &[&[u8]],
    batched_read_opts: &ReadOptions,
    use_async_io: bool,
    point_read_opts: &ReadOptions,
    snapshot_for_point_reads: bool,
    f: &mut dyn FnMut(usize, PinnedSliceResult<'_>),
) {
    let error = |e: rocksdb::Error| StoreError::Custom(format!("multi_get {table}: {e}"));
    deliver_batched_read(
        keys.len(),
        use_async_io,
        f,
        |f| {
            for (idx, res) in db
                .batched_multi_get_cf_opt(cf, keys.iter().copied(), true, batched_read_opts)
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
            db.batched_multi_get_cf_opt(cf, keys.iter().copied(), true, batched_read_opts)
                .into_iter()
                .map(|res| {
                    res.map(|opt| opt.map(|slice| slice.to_vec()))
                        .map_err(error)
                })
                .collect()
        },
        |f| {
            point_read_keys_pinned_with(
                db,
                cf,
                keys.iter().copied(),
                point_read_opts,
                snapshot_for_point_reads,
                |idx, res| match res {
                    Ok(value) => f(idx, Ok(value.as_deref())),
                    Err(e) => f(idx, Err(error(e))),
                },
            );
        },
    );
}

/// Runs a foreground pinned `multi_get` over unsorted or duplicate-containing `keys`.
/// Sorting and deduplication run inside the admitted read worker so callers waiting on the
/// read pool hold no scratch buffers.
#[allow(clippy::too_many_arguments)]
fn multi_get_pinned_unsorted_or_dup(
    db: &RocksDBHandle,
    cf: &Arc<BoundColumnFamily<'_>>,
    table: &'static str,
    keys: &[&[u8]],
    batched_read_opts: &ReadOptions,
    use_async_io: bool,
    point_read_opts: &ReadOptions,
    snapshot_for_point_reads: bool,
    f: &mut dyn FnMut(usize, PinnedSliceResult<'_>),
) {
    let error = |e: rocksdb::Error| StoreError::Custom(format!("multi_get {table}: {e}"));
    deliver_batched_read(
        keys.len(),
        use_async_io,
        f,
        |f| {
            let sorted = SortedBatchKeys::from_keys(keys);
            for (u_idx, res) in db
                .batched_multi_get_cf_opt(cf, sorted.unique_keys_iter(), true, batched_read_opts)
                .into_iter()
                .enumerate()
            {
                match res {
                    Ok(value) => {
                        let slice = value.as_deref();
                        sorted.for_each_original_index(u_idx, |orig_idx| f(orig_idx, Ok(slice)));
                    }
                    Err(e) => {
                        let msg = error(e).to_string();
                        sorted.for_each_original_index(u_idx, |orig_idx| {
                            f(orig_idx, Err(StoreError::Custom(msg.clone())));
                        });
                    }
                }
            }
        },
        || {
            let sorted = SortedBatchKeys::from_keys(keys);
            let iter = db
                .batched_multi_get_cf_opt(cf, sorted.unique_keys_iter(), true, batched_read_opts)
                .into_iter()
                .map(|res| {
                    res.map(|opt| opt.map(|slice| slice.to_vec()))
                        .map_err(error)
                });
            sorted.scatter_owned_iter(iter)
        },
        |f| {
            let sorted = SortedBatchKeys::from_keys(keys);
            point_read_keys_pinned_with(
                db,
                cf,
                sorted.unique_keys_iter(),
                point_read_opts,
                snapshot_for_point_reads,
                |u_idx, res| match res {
                    Ok(value) => {
                        let slice = value.as_deref();
                        sorted.for_each_original_index(u_idx, |orig_idx| f(orig_idx, Ok(slice)));
                    }
                    Err(e) => {
                        let msg = error(e).to_string();
                        sorted.for_each_original_index(u_idx, |orig_idx| {
                            f(orig_idx, Err(StoreError::Custom(msg.clone())));
                        });
                    }
                },
            );
        },
    );
}

/// RocksDB backend
pub struct RocksDBBackend {
    /// RocksDB instance paired with pre-resolved column family handles.
    db: Arc<RocksDBHandle>,
    /// Reusable stateless read view so `begin_read()` avoids a per-call heap allocation.
    read_view: Arc<dyn StorageReadView>,
    /// Retained DB `Options` when RocksDB statistics are enabled, so block-cache
    /// hit/miss tickers can be read for observability. `None` when disabled.
    db_opts: Option<std::sync::Mutex<Options>>,
    /// Retained hot and cold HyperClock block cache handles and their combined byte budget,
    /// so warm-start headroom checks and stats read `Cache::get_usage()` directly without
    /// acquiring RocksDB's global DB mutex. `None` on read-only opens.
    block_caches: Option<RocksDBBlockCaches>,
    /// Range deletes committed per table since that table was last flushed by
    /// [`MAX_RANGE_DELETES_BEFORE_FLUSH`].
    range_deletes: Arc<RangeDeleteCounts>,
    /// Whether batched `MultiGet` reads use RocksDB `async_io` (`io_uring`). Disabled on
    /// `EthrexDbHybridBackend`'s archival metadata sidecar so RocksDB never allocates per-thread
    /// `io_uring` rings or spawns the `rocksdb-read` ring pool alongside EthrexDB.
    batched_async_io: bool,
}

struct RocksDBBlockCaches {
    hot: Cache,
    cold: Cache,
    /// RocksDB cannot build an empty HyperClockCache, so a budget too small to give the
    /// cold column families any bytes leaves them on the hot cache, and `cold` is `hot`.
    cold_is_hot: bool,
    capacity: usize,
}

impl RocksDBBlockCaches {
    fn usage(&self) -> usize {
        let cold = if self.cold_is_hot {
            0
        } else {
            self.cold.get_usage()
        };
        self.hot.get_usage() + cold
    }

    fn pinned_usage(&self) -> usize {
        let cold = if self.cold_is_hot {
            0
        } else {
            self.cold.get_pinned_usage()
        };
        self.hot.get_pinned_usage() + cold
    }
}

const MIB: usize = 1024 * 1024;

/// Default RocksDB DB-wide write-buffer budget across all column families (`1 GiB`).
const DEFAULT_DB_WRITE_BUFFER_SIZE_BYTES: usize = 1024 * MIB;

/// Lower RocksDB DB-wide write-buffer budget on memory-constrained hosts (`8..=32 GiB`):
/// `512 MiB`, reclaiming 0.5 GiB of RSS for the Linux OS page cache and shrinking flush bursts.
const CONSTRAINED_DB_WRITE_BUFFER_SIZE_BYTES: usize = 512 * MIB;

/// DB-wide RocksDB write-buffer budget sized from the detected host memory limit.
pub(crate) fn db_write_buffer_size_for(memory_limit: Option<usize>) -> usize {
    if memory_limit.is_some_and(is_constrained) {
        CONSTRAINED_DB_WRITE_BUFFER_SIZE_BYTES
    } else {
        DEFAULT_DB_WRITE_BUFFER_SIZE_BYTES
    }
}

/// Bytes of the block cache budget given to the cold column families. They come out of
/// the budget rather than on top of it, so the total block cache memory stays the same.
/// Never more than an eighth of the budget, so the share grows with the budget and the
/// hot column families always keep at least seven eighths of it.
fn cold_block_cache_bytes(block_cache_size: usize, memory_limit: Option<usize>) -> usize {
    let target = if memory_limit.is_some_and(is_constrained) {
        64 * MIB
    } else {
        128 * MIB
    };
    target.min(block_cache_size / 8)
}

/// Smallest memory limit for which the archival sidecar gets the larger block caches of
/// [`archival_sidecar_block_cache_bytes`].
const ARCHIVAL_SIDECAR_LARGE_HOST_MIN_MEMORY_BYTES: usize = 48 * 1024 * MIB;

/// Hot and cold block cache bytes of the archival sidecar under `EthrexDbHybridBackend`,
/// which holds the chain history and none of the execution state. The hot cache serves the
/// header, block number, canonical hash and transaction location lookups, the cold one the
/// bodies and receipts that log scans and block reads go through, so a scan over many
/// blocks cannot evict the lookups.
///
/// A host with at least 48 GiB gets 64 MiB hot and 128 MiB cold. Any other host, and one
/// whose memory is unknown, gets 56 MiB hot and 64 MiB cold. The two never exceed
/// `block_cache_size` together: a smaller budget is split in the same proportion.
pub(crate) fn archival_sidecar_block_cache_bytes(
    block_cache_size: usize,
    memory_limit: Option<usize>,
) -> (usize, usize) {
    let (hot, cold) = if memory_limit
        .is_some_and(|limit| limit >= ARCHIVAL_SIDECAR_LARGE_HOST_MIN_MEMORY_BYTES)
    {
        (64 * MIB, 128 * MIB)
    } else {
        (56 * MIB, 64 * MIB)
    };
    let total = hot + cold;
    if block_cache_size >= total {
        return (hot, cold);
    }
    // `block_cache_size < total`, so the product fits in a `u128` and the share in a `usize`.
    let cold = (block_cache_size as u128 * cold as u128 / total as u128) as usize;
    (block_cache_size - cold, cold)
}

/// Whether a column family uses the hot block cache. Execution state and the header
/// lookups that block import and `BLOCKHASH` run on every block stay here, so scans of
/// historical data in the cold cache can never evict their blocks, indexes or filters.
fn uses_hot_block_cache(cf_name: &str) -> bool {
    matches!(
        cf_name,
        ACCOUNT_TRIE_NODES
            | STORAGE_TRIE_NODES
            | ACCOUNT_FLATKEYVALUE
            | STORAGE_FLATKEYVALUE
            | ACCOUNT_CODES
            | ACCOUNT_CODE_METADATA
            | HEADERS
            | BLOCK_NUMBERS
            | CANONICAL_BLOCK_HASHES
    )
}

/// [`uses_hot_block_cache`] for the archival sidecar. It holds no execution state, so the
/// transaction location index joins the header lookups in the hot cache, where the bodies
/// and receipts that log scans read cannot evict it.
fn archival_sidecar_uses_hot_block_cache(cf_name: &str) -> bool {
    uses_hot_block_cache(cf_name) || cf_name == TRANSACTION_LOCATIONS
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

/// Parses `ETHREX_ROCKSDB_LOW_COMPACTION_PRIORITY` (default `true`).
fn parse_low_compaction_priority(raw: Option<&str>) -> bool {
    match raw {
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            value => {
                warn!(
                    value,
                    "Ignoring unparseable ETHREX_ROCKSDB_LOW_COMPACTION_PRIORITY; expected 1/0, true/false, yes/no, or on/off"
                );
                true
            }
        },
        None => true,
    }
}

/// Parses `ETHREX_ROCKSDB_RIBBON_FILTER` (default `true`).
fn parse_ribbon_filter(raw: Option<&str>) -> bool {
    match raw {
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            value => {
                warn!(
                    value,
                    "Ignoring unparseable ETHREX_ROCKSDB_RIBBON_FILTER; expected 1/0, true/false, yes/no, or on/off"
                );
                true
            }
        },
        None => true,
    }
}

/// Default `estimated_entry_charge` passed to RocksDB's `HyperClockCache` (8 KiB).
///
/// Passing a non-zero estimate selects RocksDB's `FixedHyperClockTable` (flat open-addressed
/// probing without `AutoHyperClockTable`'s chained buckets, `SplitForGrow` resize locks, or
/// ~1.92 GiB virtual mmap reservation). Matching the 8 KiB data block size of the 4 state/trie
/// CFs keeps `SIGMA` 8.5 GiB constrained-host hot caches (`8,640 MiB`, 64 shards) at
/// `hash_bits = 15` (32,768 slots/shard, 128 MiB metadata = 1.48% of hot capacity, ~52%
/// pure-8 KiB load, zero metadata tax on uncompacted 16 KiB DBs; operators with unusually
/// code-heavy 4 KiB workloads can override via `ETHREX_ROCKSDB_BLOCK_CACHE_ENTRY_CHARGE=6144`)
/// while stepping `UTILITY` 12 GiB default mainnet hot caches (`12,160 MiB`) to `hash_bits = 16`
/// (65,536 slots/shard, 256 MiB metadata = 2.11% of hot capacity, ~37% pure-8 KiB load) and
/// stepping 512 MiB / 6.4 GiB / 24 GiB (CLI override) caches up by one hash bit so 8 KiB blocks
/// stay strictly below RocksDB's `kStrictLoadFactor = 0.84` slot eviction ceiling across all
/// production cache sizes.
const DEFAULT_HYPER_CLOCK_ESTIMATED_ENTRY_CHARGE: usize = 8 * 1024;

/// Minimum non-zero `ETHREX_ROCKSDB_BLOCK_CACHE_ENTRY_CHARGE` accepted for `FixedHyperClockTable`
/// (4 KiB, matching the smallest block size configured across ethrex column families).
///
/// Smaller positive estimates cause RocksDB's `CalcHashBits` to allocate excessive empty slot
/// metadata and push `hash_bits` toward RocksDB's 31-bit eviction shift limit on large caches.
const MIN_HYPER_CLOCK_ESTIMATED_ENTRY_CHARGE: usize = 4 * 1024;

/// Maximum `ETHREX_ROCKSDB_BLOCK_CACHE_ENTRY_CHARGE` accepted for `FixedHyperClockTable`
/// (64 KiB, 2× the largest 32 KiB block size configured across ethrex column families).
///
/// Prevents overly large overrides from under-allocating hash slots and starving cache fill.
const MAX_HYPER_CLOCK_ESTIMATED_ENTRY_CHARGE: usize = 64 * 1024;

/// Minimum `block_cache_size` for which `FixedHyperClockTable` is enabled.
///
/// Smaller positive caches fall back to `0` (`AutoHyperClockTable`) so tiny test/custom caches
/// never degenerate to 1–2 slots per shard or risk `CalcHashBits` zero-slot underflow.
const MIN_FIXED_HYPER_CLOCK_CACHE_SIZE: usize = 1024 * 1024;

/// Upper bound on `block_cache_size` passed to RocksDB FFI (512 GiB on 64-bit).
///
/// Prevents overflow in RocksDB's `(capacity + num_shards - 1)` shard sizing, prevents fatal
/// multi-tens-of-GiB eager metadata allocations or failed `mmap` reservations on misconfigured
/// inputs, and keeps `FixedHyperClockTable::CalcHashBits` well below RocksDB's 31-bit shift
/// ceiling (at 512 GiB and 4 KiB minimum entry charge, `hash_bits` is at most 22).
#[cfg(target_pointer_width = "64")]
const MAX_VALID_ROCKSDB_BLOCK_CACHE_SIZE: usize = 512 * 1024 * 1024 * 1024;
#[cfg(not(target_pointer_width = "64"))]
const MAX_VALID_ROCKSDB_BLOCK_CACHE_SIZE: usize = (isize::MAX as usize) / 2;

/// Minimum number of estimated entries required per HyperClockCache shard before selecting
/// `FixedHyperClockTable`.
const MIN_HYPER_CLOCK_ENTRIES_PER_SHARD: usize = 64;

/// RocksDB's `HyperClockCacheOptions::MakeSharedCache` minimum shard size (32 MiB) and
/// maximum default shard bits (6 -> 64 shards).
const HYPER_CLOCK_MIN_SHARD_SIZE: usize = 32 * 1024 * 1024;
const HYPER_CLOCK_MAX_DEFAULT_SHARD_BITS: u32 = 6;

/// Parses `ETHREX_ROCKSDB_BLOCK_CACHE_ENTRY_CHARGE` (default 8 KiB; `0` selects
/// `AutoHyperClockTable`; non-zero overrides must be within `4 KiB..=64 KiB`) and enforces
/// per-shard safety bounds for `block_cache_size`.
fn parse_hyper_clock_entry_charge(raw: Option<&str>, block_cache_size: usize) -> usize {
    let requested = match raw {
        Some(raw) => match raw.trim().parse::<usize>() {
            Ok(0) => return 0,
            Ok(v)
                if (MIN_HYPER_CLOCK_ESTIMATED_ENTRY_CHARGE
                    ..=MAX_HYPER_CLOCK_ESTIMATED_ENTRY_CHARGE)
                    .contains(&v) =>
            {
                v
            }
            Ok(v) => {
                warn!(
                    value = v,
                    min = MIN_HYPER_CLOCK_ESTIMATED_ENTRY_CHARGE,
                    max = MAX_HYPER_CLOCK_ESTIMATED_ENTRY_CHARGE,
                    default = DEFAULT_HYPER_CLOCK_ESTIMATED_ENTRY_CHARGE,
                    "Ignoring out-of-range ETHREX_ROCKSDB_BLOCK_CACHE_ENTRY_CHARGE; expected 0 or 4096..=65536"
                );
                DEFAULT_HYPER_CLOCK_ESTIMATED_ENTRY_CHARGE
            }
            Err(_) => {
                warn!(
                    value = raw,
                    default = DEFAULT_HYPER_CLOCK_ESTIMATED_ENTRY_CHARGE,
                    "Ignoring unparseable ETHREX_ROCKSDB_BLOCK_CACHE_ENTRY_CHARGE; expected non-negative integer bytes (0 for auto)"
                );
                DEFAULT_HYPER_CLOCK_ESTIMATED_ENTRY_CHARGE
            }
        },
        None => DEFAULT_HYPER_CLOCK_ESTIMATED_ENTRY_CHARGE,
    };

    if block_cache_size < MIN_FIXED_HYPER_CLOCK_CACHE_SIZE {
        return 0;
    }

    // Mirror RocksDB's `GetDefaultCacheShardBits(capacity, 32 MiB)` and
    // `ShardedCacheBase::ComputePerShardCapacity` (ceiling division) so we verify per-shard
    // headroom before selecting `FixedHyperClockTable`.
    let mut shard_bits = 0u32;
    let mut q = block_cache_size / HYPER_CLOCK_MIN_SHARD_SIZE;
    while q > 1 && shard_bits < HYPER_CLOCK_MAX_DEFAULT_SHARD_BITS {
        q >>= 1;
        shard_bits += 1;
    }
    let per_shard_capacity = block_cache_size.div_ceil(1usize << shard_bits);

    if per_shard_capacity < requested.saturating_mul(MIN_HYPER_CLOCK_ENTRIES_PER_SHARD) {
        if raw.is_some() {
            warn!(
                requested,
                block_cache_size,
                per_shard_capacity,
                "ETHREX_ROCKSDB_BLOCK_CACHE_ENTRY_CHARGE too large for per-shard cache capacity; falling back to AutoHyperClockTable (0)"
            );
        }
        return 0;
    }

    requested
}

impl RocksDBBackend {
    pub fn open(path: impl AsRef<Path>, block_cache_size: usize) -> Result<Self, StoreError> {
        Self::open_inner(path, block_cache_size, false, false)
    }

    /// Opens RocksDB as the archival metadata sidecar for `EthrexDbHybridBackend` (headers,
    /// bodies, receipts, block numbers — no live state/trie), capping background compaction
    /// threads and write bandwidth so `rocksdb:low` compactions never steal foreground CPU
    /// or L3 cache from live block execution. Its block caches are sized by
    /// [`archival_sidecar_block_cache_bytes`], within `block_cache_size`.
    pub(crate) fn open_archival_sidecar(
        path: impl AsRef<Path>,
        block_cache_size: usize,
    ) -> Result<Self, StoreError> {
        Self::open_inner(path, block_cache_size, false, true)
    }

    pub(crate) fn sync_wal(&self) -> Result<(), StoreError> {
        self.db.verify_lock_attached()?;
        self.db
            .flush_wal(true)
            .map_err(|e| StoreError::Custom(format!("RocksDB flush_wal failed: {e}")))?;
        self.db.verify_lock_attached()
    }

    #[cfg(unix)]
    pub(crate) fn pinned_datadir_fd(&self) -> Option<&rustix::fd::OwnedFd> {
        self.db.pinned_datadir_fd()
    }

    #[cfg(test)]
    pub(crate) fn open_with_stats_for_test(
        path: impl AsRef<Path>,
        block_cache_size: usize,
    ) -> Result<Self, StoreError> {
        Self::open_inner(path, block_cache_size, true, false)
    }

    pub(crate) fn validate_block_cache_size(block_cache_size: usize) -> Result<(), StoreError> {
        if block_cache_size == 0 {
            return Err(StoreError::Custom(
                "RocksDB block_cache_size must be greater than 0".to_string(),
            ));
        }
        if block_cache_size > MAX_VALID_ROCKSDB_BLOCK_CACHE_SIZE {
            return Err(StoreError::Custom(format!(
                "RocksDB block_cache_size ({block_cache_size}) exceeds maximum supported size ({MAX_VALID_ROCKSDB_BLOCK_CACHE_SIZE})"
            )));
        }
        Ok(())
    }

    fn open_inner(
        path: impl AsRef<Path>,
        block_cache_size: usize,
        force_statistics: bool,
        archival_sidecar: bool,
    ) -> Result<Self, StoreError> {
        Self::validate_block_cache_size(block_cache_size)?;
        let path_ref = path.as_ref();
        // Claim the process-wide datadir writer slot and pin the kernel directory descriptor FIRST
        // before acquiring the cross-process native `LOCK`, checking format markers, or invoking
        // C++ `DB::open`.
        let mut process_lock = crate::store::acquire_process_datadir_lock(path_ref)?;
        // Acquire the cross-process POSIX `fcntl(F_SETLK)` (+ Linux `flock`) lock on
        // `<datadir>/LOCK` via `process_lock.dir_fd()` BEFORE checking format markers or invoking
        // C++ `DB::open`. Under POSIX semantics, same-process `DB::open` re-locking the same inode
        // succeeds while cross-process `EthrexDbChainHistory` and `RocksDBBackend` writers are
        // completely excluded across the entire check + open sequence, preventing RocksDB from ever
        // initializing files inside a concurrently created pure-Rust datadir!
        #[cfg(unix)]
        process_lock.acquire_native_lock(path_ref)?;
        // Refuse opening RocksDB over a pure-Rust `EthrexDbChainHistory` datadir (fail closed
        // under the pinned directory descriptor and active exclusive writer lock!).
        let pure_rust_dir = path_ref.join(crate::backend::pure_rust_history::CHAIN_HISTORY_SUBDIR);
        let entry_exists_at = |name: &str| -> Result<bool, StoreError> {
            #[cfg(unix)]
            {
                use rustix::fs::{AtFlags, statat};
                match statat(process_lock.dir_fd(), name, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(_) => Ok(true),
                    Err(rustix::io::Errno::NOENT) => Ok(false),
                    Err(e) => Err(StoreError::Custom(format!(
                        "failed to statat {}/{name} while opening RocksDB: {e}",
                        path_ref.display()
                    ))),
                }
            }
            #[cfg(not(unix))]
            {
                let p = path_ref.join(name);
                p.try_exists().map_err(|e| {
                    StoreError::Custom(format!(
                        "failed to stat {} while opening RocksDB: {e}",
                        p.display()
                    ))
                })
            }
        };
        if entry_exists_at(crate::backend::pure_rust_history::CHAIN_HISTORY_SUBDIR)?
            || entry_exists_at(
                crate::backend::pure_rust_history::TRANSITION_TRASH_CHAIN_HISTORY_SUBDIR,
            )?
        {
            return Err(StoreError::Custom(format!(
                "refusing to open RocksDB on pure-Rust EthrexDbChainHistory datadir {}",
                path_ref.display()
            )));
        }
        let had_rocksdb_current = entry_exists_at("CURRENT")?;
        // For archival sidecar opens, refuse initializing a brand-new empty RocksDB sidecar
        // alongside existing EthrexDB state files (`ethrexdb.dat` / `.prev` / `pivot_manifest`).
        if archival_sidecar && !had_rocksdb_current {
            for state_name in [
                "ethrexdb.dat",
                "ethrexdb.dat.prev",
                "ethrexdb.pivot_manifest",
            ] {
                if entry_exists_at(state_name)? {
                    return Err(StoreError::Custom(format!(
                        "refusing to initialize empty RocksDB archival sidecar in {} alongside existing {}",
                        path_ref.display(),
                        state_name
                    )));
                }
            }
        }
        // On Linux, pass `/proc/self/fd/<dirfd>` (verified against `process_lock.dir_key()`) to
        // C++ `DB::open` while keeping `process_lock`'s `pinned_dir_fd` open for the entire
        // `RocksDBHandle` lifetime, so even a concurrent directory rename/swap cannot cause C++
        // `DB::open` to open or initialize a different directory. If `/proc/self/fd` exists but
        // fails identity verification, fail closed immediately; if `/proc/self/fd` is absent
        // (e.g. non-Linux or `/proc`-less container), enforce pre- and post-open pathname identity
        // verification against `process_lock.dir_key()`.
        #[cfg(target_os = "linux")]
        let (db_open_path, used_proc_fd): (std::path::PathBuf, bool) = {
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::MetadataExt;
            let proc_path = std::path::PathBuf::from(format!(
                "/proc/self/fd/{}",
                process_lock.dir_fd().as_raw_fd()
            ));
            match std::fs::metadata(&proc_path) {
                Ok(m) => {
                    if (m.dev(), m.ino()) != process_lock.dir_key() {
                        return Err(StoreError::Custom(format!(
                            "pinned datadir descriptor {} failed identity check before C++ DB::open",
                            proc_path.display()
                        )));
                    }
                    (proc_path, true)
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    (path_ref.to_path_buf(), false)
                }
                Err(e) => {
                    return Err(StoreError::Custom(format!(
                        "failed verifying pinned datadir descriptor {} before C++ DB::open: {e}",
                        proc_path.display()
                    )));
                }
            }
        };
        #[cfg(all(unix, not(target_os = "linux")))]
        let (db_open_path, used_proc_fd): (std::path::PathBuf, bool) =
            (path_ref.to_path_buf(), false);
        #[cfg(not(unix))]
        let db_open_path: std::path::PathBuf = path_ref.to_path_buf();
        #[cfg(unix)]
        if !used_proc_fd {
            use std::os::unix::fs::MetadataExt;
            let cur_meta = std::fs::metadata(path_ref).map_err(|e| {
                StoreError::Custom(format!(
                    "failed to re-stat datadir {} before C++ DB::open: {e}",
                    path_ref.display()
                ))
            })?;
            if (cur_meta.dev(), cur_meta.ino()) != process_lock.dir_key() {
                return Err(StoreError::Custom(format!(
                    "datadir {} changed identity right before C++ DB::open",
                    path_ref.display()
                )));
            }
        }
        let memory_limit = detected_memory_limit_bytes();
        let (hot_cache_bytes, cold_cache_bytes) = if archival_sidecar {
            archival_sidecar_block_cache_bytes(block_cache_size, memory_limit)
        } else {
            let cold = cold_block_cache_bytes(block_cache_size, memory_limit);
            (block_cache_size - cold, cold)
        };
        // Rocksdb optimizations options
        let mut opts = Options::default();
        opts.create_if_missing(true);
        opts.create_missing_column_families(true);

        let cpus = ethrex_common::utils::effective_fast_cpus();
        opts.set_max_open_files(-1);
        opts.set_max_file_opening_threads(cpus.clamp(4, 16) as i32);

        if archival_sidecar {
            // Archival metadata sidecar under EthrexDB: cap background jobs to 2 (1 flush +
            // 1 compaction max) and pace background flush/compaction writes to 32 MiB/s (~80x
            // live mainnet header/body/receipt archival rate) so LZ4 compactions do not steal
            // 6c/16c execution cores during block import.
            //
            // Snap sync writes tens of GB of headers and bytecodes through here, and at a fixed
            // 32 MiB/s bytecodes hold it up. The auto-tuned limiter allows for that: after 10 s
            // without demand it falls to 1/20 of its maximum, i.e. 32 MiB/s, and only sustained
            // demand raises it from there, by 5% every 10 s.
            opts.set_max_background_jobs(2);
            opts.set_auto_tuned_ratelimiter(20 * 32 * 1024 * 1024, 100_000, 10);
        } else {
            // Scale background compaction/flush threads with available fast CPUs so low-core and
            // hybrid P/E-core hosts (e.g. Intel i7 NUCs) do not stall block execution behind 8 jobs.
            opts.set_max_background_jobs((cpus / 2).clamp(2, 8) as i32);
        }

        // Lower CPU (`nice +19`) priority on RocksDB's `LOW` background compaction thread pool
        // once the DB opens successfully, so multi-second compactions yield CPU quanta to
        // foreground `newPayload` bursts while still using idle cycles between bursts.
        // We intentionally do NOT set `IOPRIO_CLASS_IDLE` (`lower_thread_pool_io_priority`):
        // automatic L0→base compaction also runs on `LOW`, and on hosts where `MempoolPrewarmer`
        // issues continuous normal-priority I/O across the 12s slot (`stop_before = 0`), Linux's
        // I/O scheduler starves `IOPRIO_CLASS_IDLE`, allowing overlapping L0 SSTs to pile up over
        // multi-hour uptime. The `HIGH` memtable-flush pool keeps normal priority so flushes stay
        // responsive. Operators can opt out at process startup via
        // `ETHREX_ROCKSDB_LOW_COMPACTION_PRIORITY=0`. `Env::new()` wraps RocksDB's process-wide
        // default `Env` singleton (`Env::Default()`); deferring the priority setter until after
        // `open_cf_descriptors` succeeds ensures a failed open never lowers the shared `LOW`
        // pool's priority settings.
        let low_compaction_priority = parse_low_compaction_priority(
            std::env::var("ETHREX_ROCKSDB_LOW_COMPACTION_PRIORITY")
                .ok()
                .as_deref(),
        );
        let low_priority_env = if low_compaction_priority {
            let env = Env::new().map_err(|e| {
                StoreError::Custom(format!("Failed to initialize RocksDB Env: {e}"))
            })?;
            opts.set_env(&env);
            Some(env)
        } else {
            None
        };

        // Offload obsolete SST file deletion (`unlink`) and memtable teardown from foreground
        // reader/writer threads onto RocksDB's background thread pool to prevent P95/P99 stalls.
        opts.set_avoid_unnecessary_blocking_io(true);

        // DB-wide write-buffer budget across all column families (512 MiB on constrained 8..=32 GiB
        // hosts, 1 GiB otherwise). Per-CF memtable, L0 trigger, and dynamic base-level
        // sizing are configured on each CF's own `Options` below because `open_cf_descriptors`
        // reads only `DBOptions` from `&opts`.
        opts.set_db_write_buffer_size(db_write_buffer_size_for(memory_limit));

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
                    ethrex_common::utils::supports_direct_io(&db_open_path)
                }
            },
            Err(_) => ethrex_common::utils::supports_direct_io(&db_open_path),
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
        let stats_enabled = force_statistics
            || match std::env::var("ETHREX_ROCKSDB_STATISTICS") {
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
        let existing_cfs = DBWithThreadMode::<MultiThreaded>::list_cf(&opts, &db_open_path)
            .unwrap_or_else(|_| vec!["default".to_string()]);

        let mut all_cfs_to_open = HashSet::new();
        all_cfs_to_open.extend(existing_cfs.iter().cloned());
        all_cfs_to_open.extend(TABLES.iter().map(|table| table.to_string()));

        // Two block caches split one budget: the hot one serves the execution state and the
        // header lookups block import runs on every block, and the cold one serves historical
        // data, so scans of history cannot evict execution data. With
        // `cache_index_and_filter_blocks(true)` below, each cache holds both data blocks and
        // the index/filter blocks needed to look them up, bounding RocksDB's cached table
        // memory (non-strict capacity: table metadata is charged to the cache, while pinned
        // blocks, memtables, and other process memory can sit outside the limit). The caller
        // chooses the total size (see the `--rocksdb.block-cache-size` CLI flag); a value that
        // is too small relative to the filter + working-set size will degrade block-import
        // throughput (filter blocks displace data blocks, EVM reads spill to disk).
        //
        // HyperClockCaches rather than LRU caches: a hit takes no shard mutex, so block
        // execution and the threads warming its reads ahead of it, which look up the same
        // hot blocks at the same time, do not queue behind each other on a shard lock.
        // Passing a non-zero `estimated_entry_charge` (default 8 KiB for caches >= 1 MiB)
        // selects RocksDB's `FixedHyperClockTable` (flat open-addressed probing without
        // `AutoHyperClockTable`'s chained buckets, `SplitForGrow` resize locks, or ~1.92 GiB
        // virtual mmap reservation). Opt out back to `AutoHyperClockTable` via
        // `ETHREX_ROCKSDB_BLOCK_CACHE_ENTRY_CHARGE=0`. The charge is checked against each
        // cache's own capacity.
        let entry_charge_override = std::env::var("ETHREX_ROCKSDB_BLOCK_CACHE_ENTRY_CHARGE").ok();
        let new_block_cache = |capacity: usize| {
            let entry_charge =
                parse_hyper_clock_entry_charge(entry_charge_override.as_deref(), capacity);
            Cache::new_hyper_clock_cache(capacity, entry_charge)
        };
        let hot = new_block_cache(hot_cache_bytes);
        let cold_is_hot = cold_cache_bytes == 0;
        let block_caches = RocksDBBlockCaches {
            cold: if cold_is_hot {
                hot.clone()
            } else {
                new_block_cache(cold_cache_bytes)
            },
            hot,
            cold_is_hot,
            capacity: hot_cache_bytes + cold_cache_bytes,
        };

        // Hybrid Ribbon filter policy for the 4 large account/storage trie and flat-KV CFs:
        // fast Bloom on all non-bottommost levels (L0..L5, covering memtable flushes, L0→base
        // dynamic-level drain compactions whenever the dynamic base level is above L6, and hot
        // upper levels) and Standard128 Ribbon on the bottommost level L6
        // (`(ROCKSDB_NUM_LEVELS - 1) as i32`, which holds ~90–94% of mainnet state/trie bytes
        // under `level_compaction_dynamic_level_bytes = true`). Whenever L6 is the current
        // dynamic base level (e.g. a fresh or shrunken CF with L6 <= 2 GiB and no upper levels),
        // L0 drain compacts directly to L6 and builds Ribbon; once L6 exceeds 2 GiB and upper
        // levels open, L0 drain runs exclusively on Bloom. Ribbon trims L6 filter memory by ~28%
        // for the same 10-bit Bloom FP rate, freeing space in the bounded HyperClockCache without
        // slowing steady-state L0 drain. Only newly compacted L6 SSTs use Ribbon; mixed
        // Bloom/Ribbon reads and rollback to Bloom-configured binaries (within the existing
        // RocksDB >= 8.6.0 `format_version = 6` and `STORE_SCHEMA_VERSION` floor) work seamlessly
        // via `BuiltinFilterPolicy` (`CompatibilityName() == "rocksdb.BuiltinBloomFilter"`).
        // Opt out back to plain 10-bit Bloom on all levels via `ETHREX_ROCKSDB_RIBBON_FILTER=0`.
        let use_ribbon_filter = parse_ribbon_filter(
            std::env::var("ETHREX_ROCKSDB_RIBBON_FILTER")
                .ok()
                .as_deref(),
        );
        let configure_state_filter = |block_opts: &mut BlockBasedOptions| {
            if use_ribbon_filter {
                block_opts.set_hybrid_ribbon_filter(10.0, (ROCKSDB_NUM_LEVELS - 1) as i32);
                block_opts.set_optimize_filters_for_memory(true);
            } else {
                block_opts.set_bloom_filter(10.0, false); // 10 bits per key
            }
        };

        let mut cf_descriptors = Vec::new();
        for cf_name in &all_cfs_to_open {
            let mut cf_opts = Options::default();
            let uses_hot = if archival_sidecar {
                archival_sidecar_uses_hot_block_cache(cf_name)
            } else {
                uses_hot_block_cache(cf_name)
            };
            let cache = if uses_hot {
                &block_caches.hot
            } else {
                &block_caches.cold
            };

            let mut block_opts = BlockBasedOptions::default();
            block_opts.set_block_cache(cache);
            // Bound SST metadata in the cache while keeping the newest level's metadata pinned.
            block_opts.set_cache_index_and_filter_blocks(true);
            block_opts.set_pin_l0_filter_and_index_blocks_in_cache(true);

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

                    block_opts.set_block_size(32 * 1024); // 32KB blocks
                    // `engine_newPayload` looks a payload's block up by hash before the
                    // block is stored, so for every new block the lookup misses. Without
                    // a filter a miss reads an index and a data block in each level that
                    // could hold the hash; the filter rules those levels out from memory.
                    // About 10 bits per header (some 30 MB on mainnet), kept in the hot
                    // block cache. Only SST files written after this setting carry a
                    // filter, so an existing database gains it as compaction rewrites them.
                    block_opts.set_bloom_filter(10.0, false); // 10 bits per key
                }
                BODIES => {
                    cf_opts.set_write_buffer_size(128 * 1024 * 1024); // 128MB
                    cf_opts.set_max_write_buffer_number(4);
                    cf_opts.set_target_file_size_base(256 * 1024 * 1024); // 256MB

                    block_opts.set_block_size(32 * 1024); // 32KB blocks
                }
                CANONICAL_BLOCK_HASHES | BLOCK_NUMBERS => {
                    cf_opts.set_write_buffer_size(64 * 1024 * 1024); // 64MB
                    cf_opts.set_max_write_buffer_number(3);
                    cf_opts.set_target_file_size_base(128 * 1024 * 1024); // 128MB

                    block_opts.set_block_size(16 * 1024); // 16KB
                    block_opts.set_bloom_filter(10.0, false);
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
                    block_opts.set_block_size(16 * 1024); // 16KB
                }
                ACCOUNT_TRIE_NODES | STORAGE_TRIE_NODES => {
                    // Keep active SkipList memtables compact (128 MiB, flush immediately at 1
                    // immutable memtable) and compact L0 eagerly at 2 overlapping files into a
                    // 2 GiB dynamic base level, while preserving generous slowdown/stop headroom
                    // (20/36 L0 files, 6 write buffers) for bulk import and upgrades from older
                    // datadirs. Previously 512 MiB × merge=2 + L0 trigger=4 + default 256 MiB
                    // base level let 4 overlapping full-keyspace L0 SSTs pile up over 4–6 hours
                    // of live mainnet uptime and immediately overflow the 256 MiB base level on
                    // every L0→base compaction, triggering cascading L3→L4→L5 storms.
                    cf_opts.set_write_buffer_size(128 * 1024 * 1024); // 128MB
                    cf_opts.set_max_write_buffer_number(6);
                    cf_opts.set_min_write_buffer_number_to_merge(1);
                    cf_opts.set_level_zero_file_num_compaction_trigger(2);
                    cf_opts.set_max_bytes_for_level_base(2 * 1024 * 1024 * 1024); // 2GB
                    cf_opts.set_max_bytes_for_level_multiplier(10.0);
                    cf_opts.set_level_compaction_dynamic_level_bytes(true);
                    cf_opts.set_target_file_size_base(256 * 1024 * 1024); // 256MB
                    // Memtable bloom over whole keys (2% of the write buffer): a point lookup
                    // for a key the memtable does not hold skips its skip-list search. Without
                    // whole-key filtering or a prefix extractor no memtable bloom is built.
                    cf_opts.set_memtable_prefix_bloom_ratio(0.02);
                    cf_opts.set_memtable_whole_key_filtering(true);

                    // 8 KiB data blocks halve cold-miss read amplification and roughly double
                    // distinct cached blocks in bounded caches; `index_block_restart_interval = 8`
                    // delta-encodes index keys so SST index size shrinks below the legacy 16 KiB
                    // `r=1` baseline while keeping binary search fast. Forward/backward compatible:
                    // RocksDB reads restart metadata from each SST footer, so mixed 16 KiB L6 and
                    // 8 KiB `r=8` L0..L5 SSTs and binary downgrade work seamlessly.
                    block_opts.set_block_size(8 * 1024); // 8KB
                    block_opts.set_index_block_restart_interval(8);
                    configure_state_filter(&mut block_opts);
                    // Live validation, prewarming, and `eth_getProof` trie walks follow
                    // parent-authenticated `NodeRef::Hash` pointers, so lookups against
                    // `ACCOUNT_TRIE_NODES` and `STORAGE_TRIE_NODES` are positive hits. Dropping
                    // the bottommost level's filter reclaims ~90% of trie filter RAM inside
                    // `HyperClockCache` (~0.85-1.70 GiB on mainnet) without hurting hit rate,
                    // matching `ACCOUNT_CODES`.
                    cf_opts.set_optimize_filters_for_hits(true);
                }
                ACCOUNT_FLATKEYVALUE | STORAGE_FLATKEYVALUE => {
                    // Match the compact memtable, eager L0 trigger=2, and 2 GiB dynamic base level
                    // used for state trie CFs above so multi-hour live uptime stays flat.
                    cf_opts.set_write_buffer_size(128 * 1024 * 1024); // 128MB
                    cf_opts.set_max_write_buffer_number(6);
                    cf_opts.set_min_write_buffer_number_to_merge(1);
                    cf_opts.set_level_zero_file_num_compaction_trigger(2);
                    cf_opts.set_max_bytes_for_level_base(2 * 1024 * 1024 * 1024); // 2GB
                    cf_opts.set_max_bytes_for_level_multiplier(10.0);
                    cf_opts.set_level_compaction_dynamic_level_bytes(true);
                    cf_opts.set_target_file_size_base(256 * 1024 * 1024); // 256MB
                    // Memtable bloom over whole keys (2% of the write buffer): a point lookup
                    // for a key the memtable does not hold skips its skip-list search. Without
                    // whole-key filtering or a prefix extractor no memtable bloom is built.
                    cf_opts.set_memtable_prefix_bloom_ratio(0.02);
                    cf_opts.set_memtable_whole_key_filtering(true);

                    // Match the 8 KiB `r=8` SST layout used for state trie CFs above.
                    block_opts.set_block_size(8 * 1024); // 8KB
                    block_opts.set_index_block_restart_interval(8);
                    configure_state_filter(&mut block_opts);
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
                }
                RECEIPTS_V2 => {
                    cf_opts.set_write_buffer_size(128 * 1024 * 1024); // 128MB
                    cf_opts.set_max_write_buffer_number(3);
                    cf_opts.set_target_file_size_base(256 * 1024 * 1024); // 256MB

                    block_opts.set_block_size(32 * 1024); // 32KB
                }
                _ => {
                    // Default for other CFs
                    cf_opts.set_write_buffer_size(64 * 1024 * 1024); // 64MB
                    cf_opts.set_max_write_buffer_number(3);
                    cf_opts.set_target_file_size_base(128 * 1024 * 1024); // 128MB

                    block_opts.set_block_size(16 * 1024);
                }
            }

            cf_opts.set_block_based_table_factory(&block_opts);
            cf_descriptors.push(ColumnFamilyDescriptor::new(cf_name, cf_opts));
        }

        // When opening via pathname fallback (`!used_proc_fd`), re-verify `path_ref` still matches
        // `process_lock.dir_key()` immediately adjacent to C++ `DB::open`.
        #[cfg(unix)]
        if !used_proc_fd {
            use std::os::unix::fs::MetadataExt;
            let cur_meta = std::fs::metadata(path_ref).map_err(|e| {
                StoreError::Custom(format!(
                    "failed to re-stat datadir {} right before C++ DB::open: {e}",
                    path_ref.display()
                ))
            })?;
            if (cur_meta.dev(), cur_meta.ino()) != process_lock.dir_key() {
                return Err(StoreError::Custom(format!(
                    "datadir {} changed identity right before C++ DB::open",
                    path_ref.display()
                )));
            }
        }

        let db = DBWithThreadMode::<MultiThreaded>::open_cf_descriptors(
            &opts,
            &db_open_path,
            cf_descriptors,
        )
        .map_err(|e| StoreError::Custom(format!("Failed to open RocksDB with all CFs: {}", e)))?;

        // Record the `<datadir>/LOCK` inode via `statat(process_lock.dir_fd(), "LOCK")` under the
        // process-wide lock registry now that C++ RocksDB holds the cross-process `fcntl(F_SETLK)`
        // lock. If a concurrent hard-link race caused C++ RocksDB to open a `LOCK` inode already
        // owned by another live guard in THIS process, park `db` inside `HELD_PROCESS_LOCKS` until
        // that owner drops so `DB::~DB()` NEVER drops the original owner's POSIX `fcntl` lock!
        let db = process_lock.register_lock_file_or_park(path_ref, db, |d| {
            d.cancel_all_background_work(true);
        })?;
        // Whenever C++ `DB::open` opened by pathname (`!used_proc_fd`), re-verify `path_ref`
        // still matches `process_lock.dir_key()` after `DB::open`, and on all platforms re-check
        // `chain_history/` as defense-in-depth!
        #[cfg(unix)]
        if !used_proc_fd {
            use std::os::unix::fs::MetadataExt;
            let cur_meta = std::fs::metadata(path_ref).map_err(|e| {
                StoreError::Custom(format!(
                    "failed to re-stat datadir {} after C++ DB::open: {e}",
                    path_ref.display()
                ))
            })?;
            if (cur_meta.dev(), cur_meta.ino()) != process_lock.dir_key() {
                db.cancel_all_background_work(true);
                drop(db);
                return Err(StoreError::Custom(format!(
                    "datadir {} changed identity during C++ DB::open",
                    path_ref.display()
                )));
            }
        }
        let pure_rust_present = {
            #[cfg(unix)]
            {
                use rustix::fs::{AtFlags, statat};
                match statat(
                    process_lock.dir_fd(),
                    crate::backend::pure_rust_history::CHAIN_HISTORY_SUBDIR,
                    AtFlags::SYMLINK_NOFOLLOW,
                ) {
                    Ok(_) => true,
                    Err(rustix::io::Errno::NOENT) => false,
                    Err(e) => {
                        return Err(StoreError::Custom(format!(
                            "failed to re-stat {} under RocksDB lock: {e}",
                            pure_rust_dir.display()
                        )));
                    }
                }
            }
            #[cfg(not(unix))]
            {
                pure_rust_dir.try_exists().map_err(|e| {
                    StoreError::Custom(format!(
                        "failed to re-stat {} under RocksDB lock: {e}",
                        pure_rust_dir.display()
                    ))
                })?
            }
        };
        if pure_rust_present {
            db.cancel_all_background_work(true);
            drop(db);
            return Err(StoreError::Custom(format!(
                "refusing to open RocksDB on pure-Rust EthrexDbChainHistory datadir {}",
                path_ref.display()
            )));
        }

        #[cfg(all(target_os = "linux", feature = "rocksdb-io-uring"))]
        probe_io_uring_runtime();

        // When `use_direct_io_for_flush_and_compaction = true`, memtable flushes bypass the OS
        // page cache and leave newly flushed hot L0 SSTs completely cold. Enable
        // `prepopulate_block_cache = kFlushOnly` on the 4 hot execution-state CFs in direct-I/O
        // mode so freshly flushed hot trie nodes and flat state stay warm in `HyperClockCache`
        // without polluting the OS page cache during multi-GB background compactions. On buffered
        // filesystems (`direct_compaction == false`), flushed L0 blocks already land in the OS
        // page cache, so we avoid redundant hot-cache churn.
        if direct_compaction {
            for cf_name in [
                ACCOUNT_TRIE_NODES,
                STORAGE_TRIE_NODES,
                ACCOUNT_FLATKEYVALUE,
                STORAGE_FLATKEYVALUE,
            ] {
                if let Some(cf) = db.cf_handle(cf_name)
                    && let Err(e) = db.set_options_cf(
                        &cf,
                        &[(
                            "block_based_table_factory",
                            "{prepopulate_block_cache=kFlushOnly;}",
                        )],
                    )
                {
                    warn!(
                        cf = cf_name,
                        error = %e,
                        "Failed to enable prepopulate_block_cache=kFlushOnly on state CF"
                    );
                }
            }
        }

        if let Some(mut env) = low_priority_env {
            env.lower_thread_pool_cpu_priority();
        }

        let batched_async_io = !archival_sidecar;
        if batched_async_io {
            ROCKSDB_BATCHED_READS_NEEDED.store(true, std::sync::atomic::Ordering::Release);
        }
        let db = Arc::new(RocksDBHandle::new(db, Some(process_lock)));
        let read_view: Arc<dyn StorageReadView> = Arc::new(RocksDBReadTx {
            db: Arc::clone(&db),
            batched_async_io,
        });

        // Opening replays the WAL into fresh SST files, so every memtable starts empty
        // and every count starts at zero.
        let range_deletes = TABLES
            .iter()
            .map(|&table| (table, AtomicU32::new(0)))
            .collect();

        Ok(Self {
            db,
            read_view,
            db_opts: stats_enabled.then(|| std::sync::Mutex::new(opts)),
            block_caches: Some(block_caches),
            range_deletes: Arc::new(range_deletes),
            batched_async_io,
        })
    }

    /// Attaches a lifetime-scoped exclusive datadir lock guard directly to the underlying
    /// `RocksDBHandle` so `LOCK_EX` stays held until the last `Arc<RocksDBHandle>` (including
    /// escaping `RocksDBReadTx` / `BackendTrieDB` handles) finishes closing RocksDB.
    pub(crate) fn set_exclusive_datadir_lock(&self, lock: Arc<dyn std::any::Any + Send + Sync>) {
        self.db.set_exclusive_datadir_lock(lock);
    }

    /// Opens an existing database read-only, for offline inspection.
    ///
    /// Unlike [`Self::open`] it never writes: no file or column family is created or
    /// dropped, the WAL is replayed into memory only, and no flush, compaction or
    /// migration runs. Every column family on disk is opened, so the caller sees what
    /// is there rather than what this binary's [`TABLES`] expects. The view is the
    /// database as of the open: writes a running node makes afterwards are not seen.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let mut opts = Options::default();
        // Pin opened SST file descriptors so concurrent compactions cannot unlink files underneath us.
        opts.set_max_open_files(-1);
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

        #[cfg(all(target_os = "linux", feature = "rocksdb-io-uring"))]
        probe_io_uring_runtime();

        let db = Arc::new(RocksDBHandle::new(db, None));
        let read_view: Arc<dyn StorageReadView> = Arc::new(RocksDBReadTx {
            db: Arc::clone(&db),
            batched_async_io: true,
        });
        Ok(Self {
            db,
            read_view,
            db_opts: None,
            block_caches: None,
            range_deletes: Arc::new(Default::default()),
            batched_async_io: true,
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
                    .drop_obsolete_cf(cf_name)
                    .inspect(|_| info!("Dropped obsolete column family '{}'", cf_name))
                    .inspect_err(|e|
                        // Log error but don't fail — the database is still usable
                        warn!("Failed to drop obsolete column family '{}': {}", cf_name, e));
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn compact_table_for_test(&self, table: &'static str) {
        if let Some(cf) = self.db.cf_handle_fast(table) {
            self.db
                .raw_db()
                .compact_range_cf(cf.as_cf(), None::<&[u8]>, None::<&[u8]>);
        }
    }

    #[cfg(test)]
    pub(crate) fn block_cache_filter_and_data_adds_for_test(&self) -> Option<(u64, u64)> {
        let stats = self.db_opts.as_ref()?.lock().ok()?.get_statistics()?;
        Some((
            parse_stats_ticker(&stats, "rocksdb.block.cache.filter.add"),
            parse_stats_ticker(&stats, "rocksdb.block.cache.data.add"),
        ))
    }
}

/// Generates deterministic, uniformly spaced synthetic non-existent probe keys spanning the
/// uniform Keccak-256 keyspace of `table` without acquiring RocksDB's DB mutex (`live_files()`).
///
/// - For nibble-keyed state/trie CFs (`ACCOUNT_TRIE_NODES`, `STORAGE_TRIE_NODES`,
///   `ACCOUNT_FLATKEYVALUE`, `STORAGE_FLATKEYVALUE`), real keys contain only bytes `0..=17`, so
///   synthetic probes ending in `[0xFF, 0xFF]` can NEVER match a live key in a memtable or upper
///   level, forcing RocksDB to descend through every overlapping L1..L6 SST and load its filter
///   block into `HyperClockCache` with zero cold data-block decompression.
/// - For `HEADERS` (32-byte block hashes), synthetic 33-byte keys `[b0, 0xFF, ...]` have an
///   impossible length and likewise descend to the covering SST filter without reading data blocks.
///
/// Returns stratified rounds (coarse 16 -> medium 64 -> fine 256 -> full 1,024 for storage CFs)
/// where each round's keys are strictly sorted in ascending byte order so batching requires zero
/// re-sorting.
fn build_uniform_synthetic_sst_probes(table: &'static str) -> Vec<Vec<Vec<u8>>> {
    match table {
        STORAGE_TRIE_NODES | STORAGE_FLATKEYVALUE => {
            // Round 0 (16 keys): `[n0, 0x08, 0x00, 0xFF, 0xFF]` spanning every first nibble.
            let r0: Vec<Vec<u8>> = (0u8..16).map(|n0| vec![n0, 8, 0, 0xFF, 0xFF]).collect();
            // Round 1 (48 keys): remaining quartile second nibbles `n1 in {0, 4, 12}`.
            let mut r1 = Vec::with_capacity(48);
            for n0 in 0u8..16 {
                for n1 in [0u8, 4, 12] {
                    r1.push(vec![n0, n1, 0, 0xFF, 0xFF]);
                }
            }
            // Round 2 (192 keys): remaining `n1 in 0..16` not in `{0, 4, 8, 12}`.
            let mut r2 = Vec::with_capacity(192);
            for n0 in 0u8..16 {
                for n1 in 0u8..16 {
                    if !matches!(n1, 0 | 4 | 8 | 12) {
                        r2.push(vec![n0, n1, 0, 0xFF, 0xFF]);
                    }
                }
            }
            // Round 3 (768 keys): finer third-nibble subdivision `n2 in {4, 8, 12}` across all
            // 256 `(n0, n1)` buckets (total 1,024 probes covering ~600-1,000 L6 storage SSTs).
            let mut r3 = Vec::with_capacity(768);
            for n0 in 0u8..16 {
                for n1 in 0u8..16 {
                    for n2 in [4u8, 8, 12] {
                        r3.push(vec![n0, n1, n2, 0xFF, 0xFF]);
                    }
                }
            }
            vec![r0, r1, r2, r3]
        }
        ACCOUNT_TRIE_NODES | ACCOUNT_FLATKEYVALUE => {
            // Round 0 (16 keys): `[n0, 0x08, 0xFF, 0xFF]`.
            let r0: Vec<Vec<u8>> = (0u8..16).map(|n0| vec![n0, 8, 0xFF, 0xFF]).collect();
            // Round 1 (48 keys): `n1 in {0, 4, 12}`.
            let mut r1 = Vec::with_capacity(48);
            for n0 in 0u8..16 {
                for n1 in [0u8, 4, 12] {
                    r1.push(vec![n0, n1, 0xFF, 0xFF]);
                }
            }
            // Round 2 (192 keys): remaining `n1` (total 256 probes covering ~100-200 account SSTs).
            let mut r2 = Vec::with_capacity(192);
            for n0 in 0u8..16 {
                for n1 in 0u8..16 {
                    if !matches!(n1, 0 | 4 | 8 | 12) {
                        r2.push(vec![n0, n1, 0xFF, 0xFF]);
                    }
                }
            }
            vec![r0, r1, r2]
        }
        HEADERS | ACCOUNT_CODE_METADATA => {
            // Round 0 (16 keys) + Round 1 (48 keys) = 64 synthetic 33-byte keys across `0..=252`
            // (real `HEADERS` and `ACCOUNT_CODE_METADATA` keys are 32-byte hashes).
            let r0: Vec<Vec<u8>> = (0u8..16)
                .map(|i| {
                    let mut k = vec![0xFFu8; 33];
                    k[0] = i.wrapping_mul(16).wrapping_add(8);
                    k
                })
                .collect();
            let mut r1 = Vec::with_capacity(48);
            for i in 0u8..16 {
                for off in [0u8, 4, 12] {
                    let mut k = vec![0xFFu8; 33];
                    k[0] = i.wrapping_mul(16).wrapping_add(off);
                    r1.push(k);
                }
            }
            vec![r0, r1]
        }
        _ => Vec::new(),
    }
}

impl StorageBackend for RocksDBBackend {
    fn clear_table(&self, table: &'static str) -> Result<(), StoreError> {
        let cf = self
            .db
            .cf_handle_fast(table)
            .ok_or_else(|| StoreError::Custom("Column family not found".to_string()))?;

        // Propagate iterator errors (never silently treat an error as end-of-table) and flush
        // deletes in bounded chunks so clearing a large table never builds an unbounded batch.
        const CLEAR_BATCH_KEYS: usize = 4_096;
        let iter = self
            .db
            .iterator_cf(cf.as_cf(), rocksdb::IteratorMode::Start);
        let mut batch = WriteBatch::default();
        let mut pending = 0usize;

        for item in iter {
            let (key, _) = item.map_err(|e| {
                StoreError::Custom(format!("RocksDB clear_table({table}) iterator error: {e}"))
            })?;
            batch.delete_cf(cf.as_cf(), key);
            pending += 1;
            if pending >= CLEAR_BATCH_KEYS {
                self.db
                    .write_opt(std::mem::take(&mut batch), &DEFAULT_WRITE_OPTS)
                    .map_err(|e| StoreError::Custom(format!("RocksDB batch write error: {e}")))?;
                pending = 0;
            }
        }
        if pending > 0 {
            self.db
                .write_opt(batch, &DEFAULT_WRITE_OPTS)
                .map_err(|e| StoreError::Custom(format!("RocksDB batch write error: {e}")))?;
        }
        Ok(())
    }

    fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        Ok(Arc::clone(&self.read_view))
    }

    fn has_read_cache(&self) -> bool {
        true
    }

    #[inline]
    fn contains_raw_code_typed(&self, code_hash: &[u8; 32]) -> Option<bool> {
        self.get_pinned_with(ACCOUNT_CODES, code_hash, &mut |_| ())
            .ok()
    }

    fn db_stats(&self) -> Option<crate::api::RocksDbStats> {
        use crate::api::{CfStats, RocksDbStats, tables::TABLES};

        let db_int =
            |name: &str| -> u64 { self.db.property_int_value(name).ok().flatten().unwrap_or(0) };

        let mut cfs = Vec::with_capacity(TABLES.len());
        for &name in TABLES.iter() {
            let Some(cf) = self.db.cf_handle_fast(name) else {
                continue;
            };
            let cf_int = |prop: &str| -> u64 {
                self.db
                    .property_int_value_cf(cf.as_cf(), prop)
                    .ok()
                    .flatten()
                    .unwrap_or(0)
            };
            let mut l0_files = 0u64;
            let mut num_files = 0u64;
            for (lvl, prop) in ROCKSDB_NUM_FILES_AT_LEVEL_PROPS.iter().enumerate() {
                let count = self
                    .db
                    .property_value_cf(cf.as_cf(), prop)
                    .ok()
                    .flatten()
                    .and_then(|val| val.parse::<u64>().ok())
                    .unwrap_or(0);
                if lvl == 0 {
                    l0_files = count;
                }
                num_files = num_files.saturating_add(count);
            }
            cfs.push(CfStats {
                name: name.to_string(),
                live_sst_bytes: cf_int("rocksdb.live-sst-files-size"),
                total_sst_bytes: cf_int("rocksdb.total-sst-files-size"),
                live_data_bytes: cf_int("rocksdb.estimate-live-data-size"),
                num_keys: cf_int("rocksdb.estimate-num-keys"),
                num_files,
                l0_files,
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

        let (block_cache_usage_bytes, block_cache_capacity_bytes, block_cache_pinned_bytes) =
            match &self.block_caches {
                Some(caches) => (
                    caches.usage() as u64,
                    caches.capacity as u64,
                    caches.pinned_usage() as u64,
                ),
                None => (
                    db_int("rocksdb.block-cache-usage"),
                    db_int("rocksdb.block-cache-capacity"),
                    db_int("rocksdb.block-cache-pinned-usage"),
                ),
            };

        Some(RocksDbStats {
            cfs,
            block_cache_usage_bytes,
            block_cache_capacity_bytes,
            block_cache_pinned_bytes,
            running_compactions: db_int("rocksdb.num-running-compactions"),
            block_cache_hits,
            block_cache_misses,
        })
    }

    fn block_cache_usage_and_capacity(&self) -> Option<(u64, u64)> {
        let caches = self.block_caches.as_ref()?;
        if caches.capacity == 0 {
            return None;
        }
        Some((caches.usage() as u64, caches.capacity as u64))
    }

    fn hot_sst_filter_probe_keys(
        &self,
        tables: &[&'static str],
        max_keys: usize,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<Vec<SstFilterProbe>, StoreError> {
        if tables.is_empty() || max_keys == 0 || should_stop() {
            return Ok(Vec::new());
        }
        // Lock-free O(1) deterministic keyspace-uniform synthetic probe schedule: never calls
        // `DB::live_files()` (avoiding RocksDB's DB mutex and unbounded metadata allocation),
        // spans all L1..L6 SSTs evenly from coarse to fine rounds, and keeps every consecutive
        // same-CF chunk strictly sorted in ascending byte order.
        const CHUNK: usize = 8;
        let per_cf_rounds: Vec<(&'static str, Vec<Vec<Vec<u8>>>)> = tables
            .iter()
            .filter(|&&t| self.db.cf_handle_fast(t).is_some())
            .map(|&t| (t, build_uniform_synthetic_sst_probes(t)))
            .collect();
        let max_rounds = per_cf_rounds
            .iter()
            .map(|(_, rounds)| rounds.len())
            .max()
            .unwrap_or(0);
        let mut out = Vec::with_capacity(max_keys.min(4_096));

        for round_idx in 0..max_rounds {
            if should_stop() || out.len() >= max_keys {
                break;
            }
            let level_hint = (round_idx as i32 + 1).min(ROCKSDB_NUM_LEVELS as i32 - 1);
            let mut cursors = vec![0usize; per_cf_rounds.len()];
            loop {
                if should_stop() || out.len() >= max_keys {
                    break;
                }
                let mut progressed = false;
                for (cf_i, &(table, ref rounds)) in per_cf_rounds.iter().enumerate() {
                    if out.len() >= max_keys {
                        break;
                    }
                    let Some(keys) = rounds.get(round_idx) else {
                        continue;
                    };
                    let start = cursors[cf_i];
                    if start >= keys.len() {
                        continue;
                    }
                    let take = CHUNK.min(keys.len() - start).min(max_keys - out.len());
                    for k in &keys[start..start + take] {
                        out.push(SstFilterProbe {
                            table,
                            level: level_hint,
                            key: k.clone(),
                        });
                    }
                    cursors[cf_i] += take;
                    progressed = true;
                }
                if !progressed {
                    break;
                }
            }
        }
        if should_stop() {
            return Ok(Vec::new());
        }
        Ok(out)
    }

    fn warm_sst_probe_batch_until(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<(usize, usize, bool), StoreError> {
        if should_stop() || keys.is_empty() {
            return Ok((0, 0, !should_stop()));
        }
        let Some(cf) = self.db.cf_handle_fast(table) else {
            return Ok((0, 0, false));
        };
        let batched_opts = if self.batched_async_io {
            batched_read_opts()
        } else {
            &DEFAULT_READ_OPTS
        };
        Ok(warm_sst_probe_batch_impl(
            &self.db,
            cf.as_cf(),
            keys,
            batched_opts,
            self.batched_async_io,
            should_stop,
        ))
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
        // drops all `ReadOptions` fields and `snapshot` first and then reclaims `db` via
        // `Box::from_raw`.
        let snapshot = ManuallyDrop::new(unsafe { &*db }.snapshot());
        let mut read_opts = ReadOptions::default();
        read_opts.set_snapshot(&snapshot);
        let mut read_opts_no_cache = ReadOptions::default();
        read_opts_no_cache.set_snapshot(&snapshot);
        read_opts_no_cache.fill_cache(false);
        #[cfg(feature = "rocksdb-io-uring")]
        let read_opts_batched = self.batched_async_io.then(|| {
            let mut opts = ReadOptions::default();
            opts.set_snapshot(&snapshot);
            opts.set_async_io(true);
            opts
        });
        #[cfg(feature = "rocksdb-io-uring")]
        let read_opts_batched_no_cache = self.batched_async_io.then(|| {
            let mut opts = ReadOptions::default();
            opts.set_snapshot(&snapshot);
            opts.fill_cache(false);
            opts.set_async_io(true);
            opts
        });
        Ok(Arc::new(RocksDBSnapshotReadTx {
            db,
            snapshot,
            read_opts: ManuallyDrop::new(read_opts),
            read_opts_no_cache: Some(read_opts_no_cache),
            #[cfg(feature = "rocksdb-io-uring")]
            read_opts_batched,
            #[cfg(feature = "rocksdb-io-uring")]
            read_opts_batched_no_cache,
        }))
    }

    fn get_pinned_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        let cf = self
            .db
            .cf_handle_fast(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {} not found", table)))?;
        match self
            .db
            .get_pinned_cf_opt(cf.as_cf(), key, &DEFAULT_READ_OPTS)
            .map_err(|e| StoreError::Custom(format!("Failed to get from {}: {}", table, e)))?
        {
            Some(slice) => {
                f(slice.as_ref());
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
        let cf = self
            .db
            .cf_handle_fast(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {} not found", table)))?;
        match self
            .db
            .get_pinned_cf_opt(cf.as_cf(), key, &DEFAULT_READ_OPTS_NO_CACHE)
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
        if self.db.cf_handle_fast(table_name).is_none() {
            return Err(StoreError::Custom(format!(
                "Table {} not found",
                table_name
            )));
        }
        let db = Box::into_raw(Box::new(self.db.clone()));
        // SAFETY: `db` stays alive at this stable heap address until `RocksDBLocked::drop`
        // drops `read_opts`, `lock`, and `cf` first and then reclaims `db` via `Box::from_raw`.
        let db_ref: &'static Arc<RocksDBHandle> = unsafe { &*db };
        let Some(cf) = db_ref.cf_handle_owned(table_name) else {
            unsafe {
                drop(Box::from_raw(db));
            }
            return Err(StoreError::Custom(format!(
                "Table {} not found",
                table_name
            )));
        };
        let lock = ManuallyDrop::new(db_ref.snapshot());
        let mut read_opts = ReadOptions::default();
        read_opts.set_snapshot(&lock);
        let cf = ManuallyDrop::new(cf);

        Ok(Box::new(RocksDBLocked {
            db,
            lock,
            read_opts: ManuallyDrop::new(read_opts),
            cf,
        }))
    }

    fn create_checkpoint(&self, path: &Path) -> Result<(), StoreError> {
        self.db.verify_lock_attached()?;
        let checkpoint = self
            .db
            .checkpoint()
            .map_err(|e| StoreError::Custom(format!("Failed to create checkpoint: {e}")))?;

        checkpoint.create_checkpoint(path).map_err(|e| {
            StoreError::Custom(format!(
                "Failed to create RocksDB checkpoint at {path:?}: {e}"
            ))
        })?;

        self.db.verify_lock_attached()
    }

    fn flush(&self) -> Result<(), StoreError> {
        self.db.verify_lock_attached()?;
        // Flush every column family's memtable to an SST file, then sync the WAL.
        // Together these make the next open a clean start: the memtables are
        // durable as SST and the WAL tail (anything still in the log) is fsynced,
        // so RocksDB does not have to replay the WAL on recovery.
        for table in TABLES {
            if let Some(cf) = self.db.cf_handle_fast(table) {
                self.db.flush_cf(cf.as_cf()).map_err(|e| {
                    StoreError::Custom(format!("RocksDB flush_cf({table}) failed: {e}"))
                })?;
            }
        }
        self.db
            .flush_wal(true)
            .map_err(|e| StoreError::Custom(format!("RocksDB flush_wal failed: {e}")))?;
        self.db.verify_lock_attached()
    }

    fn sync_wal(&self) -> Result<(), StoreError> {
        Self::sync_wal(self)
    }

    fn flush_cancellable(&self, cancel: &std::sync::atomic::AtomicBool) -> Result<(), StoreError> {
        self.db.verify_lock_attached()?;
        for table in TABLES {
            if cancel.load(std::sync::atomic::Ordering::Acquire) {
                return Ok(());
            }
            if let Some(cf) = self.db.cf_handle_fast(table) {
                self.db.flush_cf(cf.as_cf()).map_err(|e| {
                    StoreError::Custom(format!("RocksDB flush_cf({table}) failed: {e}"))
                })?;
            }
        }
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(());
        }
        self.db
            .flush_wal(true)
            .map_err(|e| StoreError::Custom(format!("RocksDB flush_wal failed: {e}")))?;
        self.db.verify_lock_attached()
    }

    fn compact_all_cfs(&self) -> Result<(), StoreError> {
        self.flush()?;
        for table in TABLES {
            if let Some(cf) = self.db.cf_handle_fast(table) {
                self.db.compact_range_cf(cf.as_cf());
            }
        }
        Ok(())
    }
}

/// Read-only view for RocksDB
pub struct RocksDBReadTx {
    db: Arc<RocksDBHandle>,
    batched_async_io: bool,
}

impl RocksDBReadTx {
    #[inline]
    fn batched_read_opts(&self) -> &'static ReadOptions {
        if self.batched_async_io {
            batched_read_opts()
        } else {
            &DEFAULT_READ_OPTS
        }
    }

    #[inline]
    fn batched_read_opts_no_cache(&self) -> &'static ReadOptions {
        if self.batched_async_io {
            batched_read_opts_no_cache()
        } else {
            &DEFAULT_READ_OPTS_NO_CACHE
        }
    }
}

impl StorageReadView for RocksDBReadTx {
    fn get(&self, table: &'static str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let cf = self
            .db
            .cf_handle_fast(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {} not found", table)))?;

        self.db
            .get_cf_opt(cf.as_cf(), key, &DEFAULT_READ_OPTS)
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
            .cf_handle_fast(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {} not found", table)))?;
        match self
            .db
            .get_pinned_cf_opt(cf.as_cf(), key, &DEFAULT_READ_OPTS)
            .map_err(|e| StoreError::Custom(format!("Failed to get from {}: {}", table, e)))?
        {
            Some(slice) => {
                f(slice.as_ref());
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
        let cf = self
            .db
            .cf_handle_fast(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {} not found", table)))?;
        match self
            .db
            .get_pinned_cf_opt(cf.as_cf(), key, &DEFAULT_READ_OPTS_NO_CACHE)
            .map_err(|e| StoreError::Custom(format!("Failed to get from {}: {}", table, e)))?
        {
            Some(slice) => {
                f(slice.as_ref());
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn warm_multi_get_until(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        should_stop: &(dyn Fn() -> bool + Sync),
        attempted_counter: Option<&std::sync::atomic::AtomicUsize>,
    ) -> (usize, usize, bool) {
        if keys.is_empty() {
            return (0, 0, !should_stop());
        }
        let Some(cf) = self.db.cf_handle_fast(table) else {
            return (0, 0, false);
        };
        warm_multi_get_impl(
            &self.db,
            cf.as_cf(),
            keys,
            self.batched_read_opts(),
            self.batched_async_io,
            (&DEFAULT_READ_OPTS, true),
            should_stop,
            attempted_counter,
        )
    }

    fn warm_multi_get_checked(&self, table: &'static str, keys: &[&[u8]]) -> (usize, bool) {
        let (hits, _, ok) = self.warm_multi_get_until(table, keys, &|| false, None);
        (hits, ok)
    }

    fn warm_multi_get(&self, table: &'static str, keys: &[&[u8]]) -> usize {
        self.warm_multi_get_checked(table, keys).0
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
        if keys.is_empty() {
            return SpeculativeBatchResult::Completed(Vec::new());
        }
        let Some(cf) = self.db.cf_handle_fast(table) else {
            let err_msg = format!("Table {} not found", table);
            return SpeculativeBatchResult::Completed(
                (0..keys.len())
                    .map(|_| Err(StoreError::Custom(err_msg.clone())))
                    .collect(),
            );
        };
        let (batched_opts, point_opts) = if fill_cache {
            (self.batched_read_opts(), &*DEFAULT_READ_OPTS)
        } else {
            (
                self.batched_read_opts_no_cache(),
                &*DEFAULT_READ_OPTS_NO_CACHE,
            )
        };
        speculative_multi_get_impl(
            &self.db,
            cf.as_cf(),
            table,
            keys,
            batched_opts,
            self.batched_async_io,
            point_opts,
            fill_cache,
            max_value_bytes,
            true,
            should_stop,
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
        let Some(cf) = self.db.cf_handle_fast(table) else {
            let err_msg = format!("Table {} not found", table);
            return (0..keys.len())
                .map(|_| Err(StoreError::Custom(err_msg.clone())))
                .collect();
        };
        let cf = cf.as_cf();
        match classify_key_order(keys) {
            KeyOrder::SingleDistinct => multi_get_single_distinct(
                &self.db,
                cf,
                table,
                keys[0],
                keys.len(),
                &DEFAULT_READ_OPTS,
            ),
            KeyOrder::SortedUnique => multi_get_sorted_unique(
                &self.db,
                cf,
                table,
                keys,
                self.batched_read_opts(),
                self.batched_async_io,
                &DEFAULT_READ_OPTS,
                true,
            ),
            KeyOrder::NeedsSortOrDedup => multi_get_unsorted_or_dup(
                &self.db,
                cf,
                table,
                keys,
                self.batched_read_opts(),
                self.batched_async_io,
                &DEFAULT_READ_OPTS,
                true,
            ),
        }
    }

    /// Callback invocation order across indices is unspecified: unsorted/duplicate batches
    /// are sorted and deduplicated before calling RocksDB; the inline and point-read routes
    /// deliver callbacks by original index in sorted-key order, while the pooled
    /// `rocksdb-io-uring` route scatters owned results back into input order before invoking `f`.
    fn multi_get_pinned_with(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        f: &mut dyn FnMut(usize, crate::api::PinnedSliceResult<'_>),
    ) {
        if keys.is_empty() {
            return;
        }
        let Some(cf) = self.db.cf_handle_fast(table) else {
            let err_msg = format!("Table {} not found", table);
            for idx in 0..keys.len() {
                f(idx, Err(StoreError::Custom(err_msg.clone())));
            }
            return;
        };
        let cf = cf.as_cf();
        match classify_key_order(keys) {
            KeyOrder::SingleDistinct => {
                multi_get_pinned_single_distinct(
                    &self.db,
                    cf,
                    table,
                    keys[0],
                    keys.len(),
                    &DEFAULT_READ_OPTS,
                    f,
                );
            }
            KeyOrder::SortedUnique => {
                multi_get_pinned_sorted_unique(
                    &self.db,
                    cf,
                    table,
                    keys,
                    self.batched_read_opts(),
                    self.batched_async_io,
                    &DEFAULT_READ_OPTS,
                    true,
                    f,
                );
            }
            KeyOrder::NeedsSortOrDedup => {
                multi_get_pinned_unsorted_or_dup(
                    &self.db,
                    cf,
                    table,
                    keys,
                    self.batched_read_opts(),
                    self.batched_async_io,
                    &DEFAULT_READ_OPTS,
                    true,
                    f,
                );
            }
        }
    }

    fn prefix_iterator(
        &self,
        table: &'static str,
        prefix: &[u8],
    ) -> Result<Box<dyn Iterator<Item = PrefixResult> + '_>, StoreError> {
        let cf = self
            .db
            .cf_handle_fast(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {} not found", table)))?;

        let iter = self
            .db
            .prefix_iterator_cf(cf.as_cf(), prefix)
            .map(|result| {
                result.map_err(|e| StoreError::Custom(format!("Failed to iterate: {e}")))
            });
        Ok(Box::new(iter))
    }

    fn first_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        let cf = self
            .db
            .cf_handle_fast(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {table} not found")))?;
        let mut iter = self
            .db
            .iterator_cf(cf.as_cf(), rocksdb::IteratorMode::Start);
        match iter.next() {
            Some(Ok((k, _))) => Ok(Some(k.to_vec())),
            Some(Err(e)) => Err(StoreError::Custom(e.to_string())),
            None => Ok(None),
        }
    }

    fn last_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        let cf = self
            .db
            .cf_handle_fast(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {table} not found")))?;
        let mut iter = self.db.iterator_cf(cf.as_cf(), rocksdb::IteratorMode::End);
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
    db: Arc<RocksDBHandle>,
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
            let Some(cf) = self.db.cf_handle_fast(table) else {
                continue;
            };
            let mut flush_opts = rocksdb::FlushOptions::default();
            flush_opts.set_wait(false);
            match self.db.flush_cf_opt(cf.as_cf(), &flush_opts) {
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
            .cf_handle_fast(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {table:?} not found")))?;
        self.batch.put_cf(cf.as_cf(), key, value);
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
            .cf_handle_fast(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {table:?} not found")))?;
        let cf = cf.as_cf();

        for (key, value) in batch {
            self.batch.put_cf(cf, key, value);
        }
        Ok(())
    }

    fn delete(&mut self, table: &'static str, key: &[u8]) -> Result<(), StoreError> {
        let cf = self
            .db
            .cf_handle_fast(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {} not found", table)))?;

        self.batch.delete_cf(cf.as_cf(), key);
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
            .cf_handle_fast(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {table:?} not found")))?;
        self.batch.delete_range_cf(cf.as_cf(), start, end);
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
            .cf_handle_fast(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {} not found", table)))?;

        self.batch.merge_cf(cf.as_cf(), key, operand);
        Ok(())
    }

    fn commit(&mut self) -> Result<(), StoreError> {
        // Take ownership of the batch (replaces it with an empty one) since db.write_opt() consumes it
        let batch = std::mem::take(&mut self.batch);
        self.db
            .write_opt(batch, &DEFAULT_WRITE_OPTS)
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
    db: *mut Arc<RocksDBHandle>,
    /// Released in `Drop` before `db` is reclaimed.
    snapshot: ManuallyDrop<SnapshotWithThreadMode<'static, DBWithThreadMode<MultiThreaded>>>,
    /// Pre-configured `ReadOptions` bound to `snapshot`, avoiding per-read C++ heap allocations.
    /// Reused across point reads (`async_io = false`). Dropped before `snapshot` in `Drop`.
    read_opts: ManuallyDrop<ReadOptions>,
    /// Pre-configured `ReadOptions` bound to `snapshot` with `fill_cache = false` (`async_io =
    /// false`) for speculative warm-start point reads. Taken and dropped safely before `snapshot`
    /// in `Drop`.
    read_opts_no_cache: Option<ReadOptions>,
    /// Pre-configured `ReadOptions` bound to `snapshot` with `async_io = true` for batched
    /// `MultiGet` reads (foreground and warming). Taken and dropped safely before `snapshot` in
    /// `Drop`.
    #[cfg(feature = "rocksdb-io-uring")]
    read_opts_batched: Option<ReadOptions>,
    /// Pre-configured `ReadOptions` bound to `snapshot` with `fill_cache = false` and
    /// `async_io = true` for speculative batched `MultiGet` reads. Taken and dropped safely
    /// before `snapshot` in `Drop`.
    #[cfg(feature = "rocksdb-io-uring")]
    read_opts_batched_no_cache: Option<ReadOptions>,
}

// SAFETY: `db` uniquely owns a heap-allocated `Arc<RocksDBHandle>` (which is `Send + Sync`)
// and is only deallocated in `Drop` after `read_opts` and `snapshot` are dropped.
unsafe impl Send for RocksDBSnapshotReadTx {}
unsafe impl Sync for RocksDBSnapshotReadTx {}

impl RocksDBSnapshotReadTx {
    #[inline]
    fn db_ref(&self) -> &Arc<RocksDBHandle> {
        // SAFETY: `self.db` remains valid until `Drop`.
        unsafe { &*self.db }
    }

    #[inline]
    fn uses_batched_async_io(&self) -> bool {
        #[cfg(feature = "rocksdb-io-uring")]
        {
            self.read_opts_batched.is_some()
        }
        #[cfg(not(feature = "rocksdb-io-uring"))]
        {
            false
        }
    }

    #[inline]
    fn batched_read_opts(&self) -> &ReadOptions {
        #[cfg(feature = "rocksdb-io-uring")]
        if let Some(opts) = self.read_opts_batched.as_ref() {
            return opts;
        }
        &self.read_opts
    }

    #[inline]
    fn batched_read_opts_no_cache(&self) -> Option<&ReadOptions> {
        #[cfg(feature = "rocksdb-io-uring")]
        if let Some(opts) = self.read_opts_batched_no_cache.as_ref() {
            return Some(opts);
        }
        self.read_opts_no_cache.as_ref()
    }

    #[inline]
    fn cf(&self, table: &'static str) -> Result<CfHandle<'_>, StoreError> {
        self.db_ref()
            .cf_handle_fast(table)
            .ok_or_else(|| StoreError::Custom(format!("Table {table} not found")))
    }

    fn first_key_in(
        &self,
        table: &'static str,
        mode: rocksdb::IteratorMode,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let cf = self.cf(table)?;
        match self.snapshot.iterator_cf(cf.as_cf(), mode).next() {
            Some(Ok((k, _))) => Ok(Some(k.to_vec())),
            Some(Err(e)) => Err(StoreError::Custom(e.to_string())),
            None => Ok(None),
        }
    }
}

impl StorageReadView for RocksDBSnapshotReadTx {
    fn get(&self, table: &'static str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let cf = self.cf(table)?;
        self.db_ref()
            .get_cf_opt(cf.as_cf(), key, &self.read_opts)
            .map_err(|e| StoreError::Custom(format!("Failed to get from {table}: {e}")))
    }

    fn get_pinned_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        let cf = self.cf(table)?;
        match self
            .db_ref()
            .get_pinned_cf_opt(cf.as_cf(), key, &self.read_opts)
            .map_err(|e| StoreError::Custom(format!("Failed to get from {table}: {e}")))?
        {
            Some(slice) => {
                f(slice.as_ref());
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
        let cf = self.cf(table)?;
        let opts = self
            .read_opts_no_cache
            .as_ref()
            .ok_or_else(|| StoreError::Custom("snapshot read options unavailable".to_string()))?;
        match self
            .db_ref()
            .get_pinned_cf_opt(cf.as_cf(), key, opts)
            .map_err(|e| StoreError::Custom(format!("Failed to get from {table}: {e}")))?
        {
            Some(slice) => {
                f(slice.as_ref());
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn warm_multi_get_until(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        should_stop: &(dyn Fn() -> bool + Sync),
        attempted_counter: Option<&std::sync::atomic::AtomicUsize>,
    ) -> (usize, usize, bool) {
        if keys.is_empty() {
            return (0, 0, !should_stop());
        }
        let Ok(cf) = self.cf(table) else {
            return (0, 0, false);
        };
        warm_multi_get_impl(
            self.db_ref(),
            cf.as_cf(),
            keys,
            self.batched_read_opts(),
            self.uses_batched_async_io(),
            (&self.read_opts, false),
            should_stop,
            attempted_counter,
        )
    }

    fn warm_multi_get_checked(&self, table: &'static str, keys: &[&[u8]]) -> (usize, bool) {
        let (hits, _, ok) = self.warm_multi_get_until(table, keys, &|| false, None);
        (hits, ok)
    }

    fn warm_multi_get(&self, table: &'static str, keys: &[&[u8]]) -> usize {
        self.warm_multi_get_checked(table, keys).0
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
        if keys.is_empty() {
            return SpeculativeBatchResult::Completed(Vec::new());
        }
        let cf = match self.cf(table) {
            Ok(cf) => cf,
            Err(e) => {
                let err_msg = e.to_string();
                return SpeculativeBatchResult::Completed(
                    (0..keys.len())
                        .map(|_| Err(StoreError::Custom(err_msg.clone())))
                        .collect(),
                );
            }
        };
        let (batched_opts, point_opts) = if fill_cache {
            (self.batched_read_opts(), &*self.read_opts)
        } else if let (Some(batched_no_cache), Some(point_no_cache)) = (
            self.batched_read_opts_no_cache(),
            self.read_opts_no_cache.as_ref(),
        ) {
            (batched_no_cache, point_no_cache)
        } else {
            return SpeculativeBatchResult::Completed(
                (0..keys.len())
                    .map(|_| {
                        Err(StoreError::Custom(
                            "snapshot read options unavailable".to_string(),
                        ))
                    })
                    .collect(),
            );
        };
        speculative_multi_get_impl(
            self.db_ref(),
            cf.as_cf(),
            table,
            keys,
            batched_opts,
            self.uses_batched_async_io(),
            point_opts,
            fill_cache,
            max_value_bytes,
            false,
            should_stop,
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
        let cf = match self.cf(table) {
            Ok(cf) => cf,
            Err(e) => {
                let err_msg = e.to_string();
                return (0..keys.len())
                    .map(|_| Err(StoreError::Custom(err_msg.clone())))
                    .collect();
            }
        };
        let cf = cf.as_cf();
        match classify_key_order(keys) {
            KeyOrder::SingleDistinct => multi_get_single_distinct(
                self.db_ref(),
                cf,
                table,
                keys[0],
                keys.len(),
                &self.read_opts,
            ),
            KeyOrder::SortedUnique => multi_get_sorted_unique(
                self.db_ref(),
                cf,
                table,
                keys,
                self.batched_read_opts(),
                self.uses_batched_async_io(),
                &self.read_opts,
                false,
            ),
            KeyOrder::NeedsSortOrDedup => multi_get_unsorted_or_dup(
                self.db_ref(),
                cf,
                table,
                keys,
                self.batched_read_opts(),
                self.uses_batched_async_io(),
                &self.read_opts,
                false,
            ),
        }
    }

    /// Callback invocation order across indices is unspecified: unsorted/duplicate batches
    /// are sorted and deduplicated before calling RocksDB; the inline and point-read routes
    /// deliver callbacks by original index in sorted-key order, while the pooled
    /// `rocksdb-io-uring` route scatters owned results back into input order before invoking `f`.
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
        let cf = cf.as_cf();
        match classify_key_order(keys) {
            KeyOrder::SingleDistinct => {
                multi_get_pinned_single_distinct(
                    self.db_ref(),
                    cf,
                    table,
                    keys[0],
                    keys.len(),
                    &self.read_opts,
                    f,
                );
            }
            KeyOrder::SortedUnique => {
                multi_get_pinned_sorted_unique(
                    self.db_ref(),
                    cf,
                    table,
                    keys,
                    self.batched_read_opts(),
                    self.uses_batched_async_io(),
                    &self.read_opts,
                    false,
                    f,
                );
            }
            KeyOrder::NeedsSortOrDedup => {
                multi_get_pinned_unsorted_or_dup(
                    self.db_ref(),
                    cf,
                    table,
                    keys,
                    self.batched_read_opts(),
                    self.uses_batched_async_io(),
                    &self.read_opts,
                    false,
                    f,
                );
            }
        }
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
                cf.as_cf(),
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
        // Release optional snapshot `ReadOptions` safely before dropping `snapshot` and `db`.
        #[cfg(feature = "rocksdb-io-uring")]
        {
            drop(self.read_opts_batched_no_cache.take());
            drop(self.read_opts_batched.take());
        }
        drop(self.read_opts_no_cache.take());
        // SAFETY: `read_opts` references `snapshot`, and `snapshot` borrows `db`, so they are
        // released in reverse order before `db` (from `Box::into_raw`) is reclaimed.
        unsafe {
            ManuallyDrop::drop(&mut self.read_opts);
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
    db: *mut Arc<RocksDBHandle>,
    /// Snapshot/locked transaction; released in `Drop` before `db` is reclaimed.
    lock: ManuallyDrop<SnapshotWithThreadMode<'static, DBWithThreadMode<MultiThreaded>>>,
    /// Pre-configured `ReadOptions` bound to `lock`; released before `lock` in `Drop`.
    read_opts: ManuallyDrop<ReadOptions>,
    /// Column family handle; released in `Drop` before `db` is reclaimed.
    cf: ManuallyDrop<Arc<rocksdb::BoundColumnFamily<'static>>>,
}

// SAFETY: `db` uniquely owns a heap-allocated `Arc<RocksDBHandle>` (which is `Send + Sync`),
// and `read_opts`/`lock`/`cf` are dropped before `db` in `Drop`.
unsafe impl Send for RocksDBLocked {}
unsafe impl Sync for RocksDBLocked {}

impl StorageLockedView for RocksDBLocked {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        // SAFETY: `self.db` remains valid until `Drop`.
        let db = unsafe { &*self.db };
        db.get_cf_opt(&*self.cf, key, &self.read_opts)
            .map_err(|e| StoreError::Custom(format!("Failed to get:{e:?}")))
    }
}

impl Drop for RocksDBLocked {
    fn drop(&mut self) {
        // SAFETY: `read_opts` references `lock`, and `lock`/`cf` borrow `db`, so they must
        // be dropped in reverse order before `db` is reclaimed.
        unsafe {
            ManuallyDrop::drop(&mut self.read_opts);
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

    /// Modest block-cache size for unit tests where production 12 GiB sizing is incidental,
    /// avoiding 128–256 MiB of eager `FixedHyperClockTable` metadata per parallel test DB.
    const TEST_ROCKSDB_BLOCK_CACHE_SIZE: usize = 8 * 1024 * 1024;

    #[test]
    fn cold_cache_is_carved_out_of_the_unchanged_block_cache_budget() {
        use crate::store::rocksdb_block_cache_size_beside_flat_state_for;

        const GIB: usize = 1024 * MIB;
        for (limit, total, cold) in [
            (31 * GIB, 8 * GIB + GIB / 2, 64 * MIB),
            (32 * GIB, 8 * GIB + GIB / 2, 64 * MIB),
            (32 * GIB + 1, 12 * GIB, 128 * MIB),
            (64 * GIB, 12 * GIB, 128 * MIB),
        ] {
            let size = rocksdb_block_cache_size_beside_flat_state_for(Some(limit));
            assert_eq!(size, total);
            assert_eq!(cold_block_cache_bytes(size, Some(limit)), cold);
        }
        // Unknown memory limit: the 12 GiB ceiling, sized as an unconstrained host.
        let size = rocksdb_block_cache_size_beside_flat_state_for(None);
        assert_eq!(size, 12 * GIB);
        assert_eq!(cold_block_cache_bytes(size, None), 128 * MIB);
    }

    #[test]
    fn small_block_cache_budgets_give_an_eighth_to_the_cold_cache() {
        const GIB: usize = 1024 * MIB;
        for (total, constrained, unconstrained) in [
            (0, 0, 0),
            (7, 0, 0),
            (MIB / 2, MIB / 16, MIB / 16),
            (2 * MIB, MIB / 4, MIB / 4),
            (8 * MIB, MIB, MIB),
            (16 * MIB, 2 * MIB, 2 * MIB),
            (256 * MIB, 32 * MIB, 32 * MIB),
            (256 * MIB + 8, 32 * MIB + 1, 32 * MIB + 1),
            (512 * MIB, 64 * MIB, 64 * MIB),
            (GIB, 64 * MIB, 128 * MIB),
            (2 * GIB, 64 * MIB, 128 * MIB),
        ] {
            assert_eq!(cold_block_cache_bytes(total, Some(31 * GIB)), constrained);
            assert_eq!(cold_block_cache_bytes(total, None), unconstrained);
        }
    }

    #[test]
    fn cold_cache_share_never_shrinks_as_the_budget_grows() {
        const GIB: usize = 1024 * MIB;
        for limit in [Some(31 * GIB), Some(64 * GIB), None] {
            let mut previous = 0;
            // Steps of 1 MiB - 1 byte cross every MiB boundary off its alignment,
            // including 256 MiB, 512 MiB and 1 GiB.
            for total in (0..=2 * GIB).step_by(MIB - 1) {
                let cold = cold_block_cache_bytes(total, limit);
                assert!(cold >= previous, "{total} bytes: {cold} < {previous}");
                assert!(cold <= total / 8, "{total} bytes: {cold} > an eighth");
                previous = cold;
            }
        }
    }

    #[test]
    fn archival_sidecar_caches_follow_the_host_memory_tier() {
        const GIB: usize = 1024 * MIB;
        // The default block cache budgets of a constrained and of an unconstrained host.
        for budget in [8 * GIB + GIB / 2, 12 * GIB] {
            for (limit, hot, cold) in [
                (None, 56 * MIB, 64 * MIB),
                (Some(4 * GIB), 56 * MIB, 64 * MIB),
                (Some(31 * GIB), 56 * MIB, 64 * MIB),
                (Some(32 * GIB), 56 * MIB, 64 * MIB),
                (Some(40 * GIB), 56 * MIB, 64 * MIB),
                (Some(48 * GIB), 64 * MIB, 128 * MIB),
                (Some(62 * GIB), 64 * MIB, 128 * MIB),
                (Some(128 * GIB), 64 * MIB, 128 * MIB),
            ] {
                assert_eq!(
                    archival_sidecar_block_cache_bytes(budget, limit),
                    (hot, cold),
                    "{budget} bytes, limit {limit:?}"
                );
            }
        }
    }

    #[test]
    fn archival_sidecar_caches_never_exceed_a_smaller_budget() {
        const GIB: usize = 1024 * MIB;
        for limit in [None, Some(32 * GIB), Some(62 * GIB)] {
            let (full_hot, full_cold) = archival_sidecar_block_cache_bytes(usize::MAX, limit);
            let mut previous = (0, 0);
            // Steps of 1 MiB - 1 byte cross every MiB boundary off its alignment, up to past
            // the tier's total.
            for budget in (1..=256 * MIB).step_by(MIB - 1) {
                let (hot, cold) = archival_sidecar_block_cache_bytes(budget, limit);
                assert_eq!(
                    hot + cold,
                    budget.min(full_hot + full_cold),
                    "{budget} bytes"
                );
                assert!(hot <= full_hot && cold <= full_cold, "{budget} bytes");
                assert!(
                    hot >= previous.0 && cold >= previous.1,
                    "{budget} bytes: {hot}/{cold} after {previous:?}"
                );
                previous = (hot, cold);
            }
            // The unit tests' 8 MiB budget gives both caches some of it.
            let (hot, cold) = archival_sidecar_block_cache_bytes(8 * MIB, limit);
            assert_eq!(hot + cold, 8 * MIB);
            assert!(hot > MIB && cold > MIB, "{hot}/{cold}");
            // A budget too small to split leaves the cold cache empty, and the open falls
            // back to one cache for every column family.
            assert_eq!(archival_sidecar_block_cache_bytes(1, limit), (1, 0));
        }
    }

    #[test]
    fn archival_sidecar_keeps_the_transaction_index_in_the_hot_block_cache() {
        for table in TABLES {
            assert_eq!(
                archival_sidecar_uses_hot_block_cache(table),
                uses_hot_block_cache(table) || table == TRANSACTION_LOCATIONS,
                "{table}"
            );
        }
        assert!(!archival_sidecar_uses_hot_block_cache(BODIES));
        assert!(!archival_sidecar_uses_hot_block_cache(RECEIPTS_V2));
    }

    /// The archival sidecar's cold cache SHALL hold the bodies and receipts a scan reads well
    /// past 8 MiB, and its transaction index SHALL be read into the hot cache.
    #[test]
    fn archival_sidecar_cold_cache_holds_bodies_and_receipts_past_8_mib() {
        const GIB: usize = 1024 * MIB;
        let dir = tempfile::tempdir().unwrap();
        let budget = 12 * GIB;
        let value = vec![7; 16 * 1024];
        // 12 MiB of bodies and 12 MiB of receipts.
        let keys: Vec<[u8; 8]> = (0u64..768).map(|n| n.to_be_bytes()).collect();
        {
            let backend = RocksDBBackend::open_archival_sidecar(dir.path(), budget).unwrap();
            let mut tx = backend.begin_write().unwrap();
            for key in &keys {
                tx.put(BODIES, key, &value).unwrap();
                tx.put(RECEIPTS_V2, key, &value).unwrap();
            }
            tx.put(TRANSACTION_LOCATIONS, b"key", &value).unwrap();
            tx.commit().unwrap();
            backend.flush().unwrap();
        }
        // Reopen so every read below is served from an SST file, not the memtable.
        let backend = RocksDBBackend::open_archival_sidecar(dir.path(), budget).unwrap();
        let caches = backend.block_caches.as_ref().unwrap();
        let (hot, cold) = archival_sidecar_block_cache_bytes(budget, detected_memory_limit_bytes());
        assert_eq!(caches.capacity, hot + cold);
        assert!(cold >= 64 * MIB, "{cold}");
        assert!(!caches.cold_is_hot);

        let live = backend.begin_read().unwrap();
        let hot_before = caches.hot.get_usage();
        for key in &keys {
            for table in [BODIES, RECEIPTS_V2] {
                assert_eq!(
                    live.get(table, key).unwrap().as_deref(),
                    Some(value.as_slice())
                );
            }
        }
        assert!(
            caches.cold.get_usage() >= 20 * MIB,
            "{}",
            caches.cold.get_usage()
        );
        assert_eq!(caches.hot.get_usage(), hot_before);

        let cold_before = caches.cold.get_usage();
        assert_eq!(
            live.get(TRANSACTION_LOCATIONS, b"key").unwrap().as_deref(),
            Some(value.as_slice())
        );
        assert!(caches.hot.get_usage() > hot_before);
        assert_eq!(caches.cold.get_usage(), cold_before);
    }

    #[test]
    fn header_lookups_and_execution_state_use_the_hot_block_cache() {
        let hot = [
            ACCOUNT_TRIE_NODES,
            STORAGE_TRIE_NODES,
            ACCOUNT_FLATKEYVALUE,
            STORAGE_FLATKEYVALUE,
            ACCOUNT_CODES,
            ACCOUNT_CODE_METADATA,
            HEADERS,
            BLOCK_NUMBERS,
            CANONICAL_BLOCK_HASHES,
        ];
        for table in TABLES {
            assert_eq!(uses_hot_block_cache(table), hot.contains(&table), "{table}");
        }
    }

    #[test]
    fn disk_reads_fill_only_the_cache_their_column_family_uses() {
        let dir = tempfile::tempdir().unwrap();
        let value = vec![7; 16 * 1024];
        let capacity = 16 * MIB;
        let hot = [HEADERS, BLOCK_NUMBERS, CANONICAL_BLOCK_HASHES];
        let cold = [
            BODIES,
            RECEIPTS_V2,
            STATE_HISTORY,
            TRANSACTION_LOCATIONS,
            BLOCK_ACCESS_LISTS,
        ];
        {
            let backend = RocksDBBackend::open(dir.path(), capacity).unwrap();
            let mut tx = backend.begin_write().unwrap();
            for &table in hot.iter().chain(&cold) {
                tx.put(table, b"key", &value).unwrap();
            }
            tx.commit().unwrap();
            backend.flush().unwrap();
        }
        // Reopen so every read below is served from an SST file, not the memtable.
        let backend = RocksDBBackend::open(dir.path(), capacity).unwrap();
        let caches = backend.block_caches.as_ref().unwrap();
        let live = backend.begin_read().unwrap();
        for &table in hot.iter().chain(&cold) {
            let hot_before = caches.hot.get_usage();
            let cold_before = caches.cold.get_usage();
            assert_eq!(
                live.get(table, b"key").unwrap().as_deref(),
                Some(value.as_slice())
            );
            if hot.contains(&table) {
                assert!(caches.hot.get_usage() > hot_before, "{table}");
                assert_eq!(caches.cold.get_usage(), cold_before, "{table}");
            } else {
                assert!(caches.cold.get_usage() > cold_before, "{table}");
                assert_eq!(caches.hot.get_usage(), hot_before, "{table}");
            }
        }
    }

    #[test]
    fn block_access_list_no_cache_reads_leave_the_cold_cache_untouched() {
        use crate::store::Store;
        use ethrex_common::Address;
        use ethrex_common::types::block_access_list::{AccountChanges, BlockAccessList};
        use ethrex_rlp::encode::RLPEncode;

        let dir = tempfile::tempdir().unwrap();
        let capacity = 16 * MIB;
        let hash = H256::repeat_byte(0xba);
        let bal = BlockAccessList::from_accounts(
            (1..=64)
                .map(|n| AccountChanges::new(Address::from_low_u64_be(n)))
                .collect(),
        );
        {
            let backend = RocksDBBackend::open(dir.path(), capacity).unwrap();
            let mut tx = backend.begin_write().unwrap();
            tx.put(BLOCK_ACCESS_LISTS, hash.as_bytes(), &bal.encode_to_vec())
                .unwrap();
            tx.commit().unwrap();
            backend.flush().unwrap();
        }
        // Reopen so the list is read from an SST file, not the memtable.
        let backend = Arc::new(RocksDBBackend::open(dir.path(), capacity).unwrap());
        let store = Store::from_backend_for_test(backend.clone(), dir.path()).unwrap();
        let caches = backend.block_caches.as_ref().unwrap();

        let cold_before = caches.cold.get_usage();
        let uncached = store.get_block_access_list_no_cache(hash).unwrap();
        assert_eq!(uncached.as_ref(), Some(&bal));
        assert_eq!(caches.cold.get_usage(), cold_before);
        assert_eq!(
            store.get_block_access_list_no_cache(H256::zero()).unwrap(),
            None
        );

        // The canonical read of the same row does fill the cold cache, so the read above
        // went to disk and returned what the canonical read returns.
        assert_eq!(store.get_block_access_list(hash).unwrap(), uncached);
        assert!(caches.cold.get_usage() > cold_before);
    }

    #[test]
    fn cold_reads_and_non_filling_snapshot_reads_leave_the_hot_cache_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let old_value = vec![1; 16 * 1024];
        let new_value = vec![2; 16 * 1024];
        let capacity = 16 * MIB;
        {
            let backend = RocksDBBackend::open(dir.path(), capacity).unwrap();
            let mut tx = backend.begin_write().unwrap();
            tx.put(ACCOUNT_TRIE_NODES, b"key", &old_value).unwrap();
            tx.put(BODIES, b"key", &old_value).unwrap();
            tx.commit().unwrap();
            backend.flush().unwrap();
        }
        let backend = RocksDBBackend::open(dir.path(), capacity).unwrap();
        let snapshot = backend.begin_snapshot_read().unwrap();
        let mut tx = backend.begin_write().unwrap();
        tx.put(ACCOUNT_TRIE_NODES, b"key", &new_value).unwrap();
        tx.commit().unwrap();
        let caches = backend.block_caches.as_ref().unwrap();
        let hot_before = caches.hot.get_usage();
        let cold_before = caches.cold.get_usage();
        let live = backend.begin_read().unwrap();
        assert_eq!(
            live.get(BODIES, b"key").unwrap().as_deref(),
            Some(old_value.as_slice())
        );
        assert!(caches.cold.get_usage() > cold_before);
        assert_eq!(caches.hot.get_usage(), hot_before);

        assert_eq!(
            live.get(ACCOUNT_TRIE_NODES, b"key").unwrap(),
            Some(new_value)
        );
        assert!(
            snapshot
                .get_pinned_no_cache_with(ACCOUNT_TRIE_NODES, b"key", &mut |value| {
                    assert_eq!(value, old_value);
                })
                .unwrap()
        );
        assert_eq!(caches.hot.get_usage(), hot_before);
        assert_eq!(
            snapshot.get(ACCOUNT_TRIE_NODES, b"key").unwrap(),
            Some(old_value)
        );
        assert!(caches.hot.get_usage() > hot_before);

        let stats = backend.db_stats().unwrap();
        assert_eq!(stats.block_cache_capacity_bytes, capacity as u64);
        assert_eq!(
            stats.block_cache_usage_bytes,
            (caches.hot.get_usage() + caches.cold.get_usage()) as u64
        );
        assert_eq!(
            stats.block_cache_pinned_bytes,
            (caches.hot.get_pinned_usage() + caches.cold.get_pinned_usage()) as u64
        );
    }

    /// A column family that receives only range deletes SHALL be flushed once its
    /// memtable holds `MAX_RANGE_DELETES_BEFORE_FLUSH` of them. Without the limit
    /// nothing else would flush it: the deletes are far too small to fill the
    /// write buffer, so they would pile up in the memtable and the WAL.
    #[test]
    fn range_deletes_alone_trigger_a_flush() {
        use crate::api::tables::STATE_HISTORY;

        let dir = tempfile::tempdir().unwrap();
        let backend = RocksDBBackend::open(dir.path(), TEST_ROCKSDB_BLOCK_CACHE_SIZE).unwrap();
        let cf = backend.db.raw_db().cf_handle(STATE_HISTORY).unwrap();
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
        let backend = RocksDBBackend::open(dir.path(), TEST_ROCKSDB_BLOCK_CACHE_SIZE).unwrap();
        let filtered_keys = |table: &'static str| {
            let cf = backend.db.raw_db().cf_handle(table).unwrap();
            let mut tx = backend.begin_write().unwrap();
            tx.put(table, H256::repeat_byte(1).as_bytes(), b"value")
                .unwrap();
            tx.commit().unwrap();
            backend.db.flush_cf(&cf).unwrap();
            backend
                .db
                .raw_db()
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
            let backend = RocksDBBackend::open(dir.path(), TEST_ROCKSDB_BLOCK_CACHE_SIZE).unwrap();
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
            let cf = backend.db.raw_db().cf_handle(HEADERS).unwrap();
            backend.db.flush_cf(&cf).unwrap();
            assert_eq!(filtered_keys(backend.db.raw_db()), 100);
            // Rewrite every file, as compaction eventually does; a plain full compaction
            // would only move the files down and keep their filters as they were.
            let mut compact = rocksdb::CompactOptions::default();
            compact.set_bottommost_level_compaction(rocksdb::BottommostLevelCompaction::Force);
            backend
                .db
                .raw_db()
                .compact_range_cf_opt(&cf, None::<&[u8]>, None::<&[u8]>, &compact);
            assert_eq!(filtered_keys(backend.db.raw_db()), 200);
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
        let backend = RocksDBBackend::open(dir.path(), TEST_ROCKSDB_BLOCK_CACHE_SIZE).unwrap();
        let cf = backend
            .db
            .raw_db()
            .cf_handle(TRANSACTION_LOCATIONS)
            .unwrap();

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
            .raw_db()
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
        let backend = RocksDBBackend::open(dir.path(), TEST_ROCKSDB_BLOCK_CACHE_SIZE).unwrap();
        let cf = backend
            .db
            .raw_db()
            .cf_handle(TRANSACTION_LOCATIONS)
            .unwrap();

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
            .raw_db()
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
        drop(RocksDBBackend::open(dir.path(), TEST_ROCKSDB_BLOCK_CACHE_SIZE).unwrap());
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
        let backend = RocksDBBackend::open(dir, TEST_ROCKSDB_BLOCK_CACHE_SIZE).unwrap();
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

        /// When zero pool threads can be started, `ReadPool::run` SHALL return `None` without
        /// executing the job so the caller falls back cleanly to point reads.
        #[test]
        fn partial_startup_zero_threads_returns_none() {
            let pool = pool(0, 4, 1 << 16);
            assert_eq!(pool.run(1, ReadLane::Foreground, || 42), None);
            assert_eq!(pool.outstanding_reads(), 0);
        }

        /// Under partial startup of a multi-worker pool where only 1 worker started, speculative
        /// reads SHALL return `None` (falling back to caller point reads) so the sole worker stays
        /// free for foreground reads.
        #[test]
        fn partial_startup_one_of_many_workers_falls_back_speculative_reads() {
            let pool = pool(8, 16, 1 << 16);
            assert!(pool.start_partial_for_test(1));
            assert_eq!(pool.started_threads(), 1);

            assert_eq!(
                pool.run(1, ReadLane::Speculative, || 123),
                None,
                "speculative read must fall back when a multi-worker pool started only 1 worker"
            );
            assert_eq!(pool.run(1, ReadLane::Foreground, || 77), Some(77));
            assert_eq!(pool.outstanding_reads(), 0);
        }

        /// Under partial pool startup (fewer threads started than configured), speculative reads
        /// SHALL be capped to half of the actually-started threads so foreground reads retain
        /// immediate worker capacity rather than starving behind queued speculative work.
        #[test]
        fn partial_startup_reserves_foreground_capacity_from_started_threads() {
            struct ReleaseGuard(Option<std::sync::mpsc::Sender<()>>);
            impl Drop for ReleaseGuard {
                fn drop(&mut self) {
                    if let Some(tx) = self.0.take() {
                        let _ = tx.send(());
                    }
                }
            }

            let pool = pool(8, 16, 1 << 16);
            assert!(pool.start_partial_for_test(2));
            assert_eq!(pool.started_threads(), 2);

            let (started, speculative_started) = channel();
            let (release, released) = channel::<()>();
            let released = std::sync::Mutex::new(released);
            let second_ran = AtomicBool::new(false);
            std::thread::scope(|scope| {
                let release_guard = ReleaseGuard(Some(release));
                let (started, released) = (&started, &released);
                let first = scope.spawn(move || {
                    pool.run(1, ReadLane::Speculative, || {
                        let _ = started.send(());
                        let _ = released.lock().unwrap().recv();
                    })
                });
                speculative_started
                    .recv_timeout(Duration::from_secs(5))
                    .expect("first speculative job did not start");
                let second_ran = &second_ran;
                let second = scope.spawn(move || {
                    pool.run(1, ReadLane::Speculative, || {
                        second_ran.store(true, Ordering::SeqCst)
                    })
                });
                assert!(eventually(
                    || pool.outstanding_reads() == 2 || second_ran.load(Ordering::SeqCst)
                ));
                // Give the idle 2nd worker time to pick up `second` if the cap regressed to
                // `configured_threads / 2 == 4`; it must stay parked under `started / 2 == 1`.
                std::thread::sleep(Duration::from_millis(50));
                assert!(
                    !second_ran.load(Ordering::SeqCst),
                    "speculative read exceeded started/2 cap under partial pool startup"
                );

                // With only 2 started threads (configured 8), speculative cap must be 2 / 2 == 1,
                // keeping the 2nd thread free for foreground reads.
                let (fg_tx, fg_rx) = channel();
                let fg = scope.spawn(move || {
                    let res = pool.run(1, ReadLane::Foreground, || 99);
                    let _ = fg_tx.send(res);
                });
                let fg_res = fg_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("foreground read stalled behind speculative work");
                assert_eq!(fg_res, Some(99));
                assert!(
                    !second_ran.load(Ordering::SeqCst),
                    "speculative read exceeded started/2 cap under partial pool startup"
                );

                drop(release_guard);
                fg.join().unwrap();
                first.join().unwrap().unwrap();
                second.join().unwrap().unwrap();
            });
            assert!(second_ran.load(Ordering::SeqCst));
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
                    Some(expected)
                );
            }
        }
    }

    #[cfg(feature = "ethrexdb")]
    #[test]
    fn archival_sidecar_batched_reads_open_zero_io_uring_rings() {
        let _ring_guard = RING_COUNT.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();

        // Write 8 distinct 24 KiB incompressible values into non-blob `HEADERS` (> 16 KiB SST
        // block size) and reopen cold so every key requires a real SST block read if MultiRead
        // were invoked.
        let keys: Vec<[u8; 8]> = (0u64..8).map(|i| i.to_be_bytes()).collect();
        let expected_vals: Vec<Vec<u8>> = (0u64..8)
            .map(|i| {
                let mut state = (i + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0xa076_1d64_78bd_642f;
                let mut buf = Vec::with_capacity(24 * 1024);
                while buf.len() < 24 * 1024 {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    buf.extend_from_slice(&state.to_le_bytes());
                }
                buf
            })
            .collect();
        {
            let backend =
                RocksDBBackend::open_archival_sidecar(dir.path(), 8 * 1024 * 1024).unwrap();
            let mut tx = backend.begin_write().unwrap();
            for (key, val) in keys.iter().zip(&expected_vals) {
                tx.put_batch(HEADERS, vec![(key.to_vec(), val.clone())])
                    .unwrap();
            }
            tx.commit().unwrap();
            backend.flush().unwrap();
        }

        let backend = RocksDBBackend::open_archival_sidecar(dir.path(), 8 * 1024 * 1024).unwrap();
        let key_refs: Vec<&[u8]> = keys.iter().map(|k| k.as_slice()).collect();
        let views = [
            backend.begin_read().unwrap(),
            backend.begin_snapshot_read().unwrap(),
        ];

        #[cfg(feature = "rocksdb-io-uring")]
        let expected_route = batched_reads::ObservedRoute::PointReads(ReadLane::Foreground);
        #[cfg(not(feature = "rocksdb-io-uring"))]
        let expected_route = batched_reads::ObservedRoute::Inline(ReadLane::Foreground);

        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let _observe = batched_reads::ObserveRouteGuard::enter();
                    #[cfg(all(target_os = "linux", feature = "rocksdb-io-uring"))]
                    let rings_before = io_uring_rings();

                    for view in &views {
                        let _ = batched_reads::take_observed_route();
                        let values: Vec<Option<Vec<u8>>> = view
                            .multi_get(HEADERS, &key_refs)
                            .into_iter()
                            .map(Result::unwrap)
                            .collect();
                        assert_eq!(values.len(), keys.len());
                        for (i, val) in values.iter().enumerate() {
                            assert_eq!(val.as_deref(), Some(expected_vals[i].as_slice()));
                        }
                        assert_eq!(
                            batched_reads::take_observed_route(),
                            Some(expected_route),
                            "archival sidecar multi_get must use PointReads under rocksdb-io-uring"
                        );

                        let _ = batched_reads::take_observed_route();
                        let mut seen = vec![false; keys.len()];
                        view.multi_get_pinned_with(HEADERS, &key_refs, &mut |idx, res| {
                            let val = res.unwrap().unwrap();
                            assert_eq!(val, expected_vals[idx].as_slice());
                            seen[idx] = true;
                        });
                        assert!(seen.into_iter().all(|v| v));
                        assert_eq!(
                            batched_reads::take_observed_route(),
                            Some(expected_route),
                            "archival sidecar multi_get_pinned_with must use PointReads under rocksdb-io-uring"
                        );
                    }

                    // Measure ring count WHILE this worker thread is still alive (before thread
                    // exit runs `DeletePosixIOUring`), proving zero per-thread rings were opened.
                    #[cfg(all(target_os = "linux", feature = "rocksdb-io-uring"))]
                    assert_eq!(
                        io_uring_rings(),
                        rings_before,
                        "archival sidecar cold batched reads must open zero RocksDB io_uring rings"
                    );
                })
                .join()
                .unwrap();
        });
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
        let entry_points: [(&str, Read); 6] = [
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
            ("snapshot warm_multi_get", |backend, keys| {
                backend
                    .begin_snapshot_read()
                    .unwrap()
                    .warm_multi_get(STORAGE_FLATKEYVALUE, keys)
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
        let cf = backend.db.raw_db().cf_handle(STORAGE_FLATKEYVALUE).unwrap();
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
            let read = backend
                .db
                .raw_db()
                .batched_multi_get_cf(&cf, keys.iter(), true);
            assert_eq!(
                read.iter()
                    .filter(|value| matches!(value, Ok(Some(_))))
                    .count(),
                KEYS
            );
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

        struct CancelOnDrop<'a>(&'a Rendezvous, &'a Rendezvous);
        impl Drop for CancelOnDrop<'_> {
            fn drop(&mut self) {
                self.0.cancel();
                self.1.cancel();
            }
        }

        // Positive control: batched reads run straight on threads open per-thread io_uring rings
        // while those threads are alive, and patched RocksDB tears them down cleanly on exit.
        let before = io_uring_rings();
        let opened_rv = Rendezvous::new(POSITIVE_CONTROL + 1);
        let release_rv = Rendezvous::new(POSITIVE_CONTROL + 1);
        let opened_while_alive = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(POSITIVE_CONTROL);
            for range in take_ranges(POSITIVE_CONTROL) {
                let (opened_rv, release_rv, raw_read) = (&opened_rv, &release_rv, &raw_read);
                match std::thread::Builder::new().spawn_scoped(scope, move || {
                    let guard = CancelOnDrop(opened_rv, release_rv);
                    raw_read(range);
                    opened_rv.wait();
                    release_rv.wait();
                    std::mem::forget(guard);
                }) {
                    Ok(handle) => handles.push(handle),
                    Err(_) => {
                        opened_rv.cancel();
                        release_rv.cancel();
                    }
                }
            }
            opened_rv.wait();
            let active = io_uring_rings().saturating_sub(before);
            release_rv.wait();
            // Explicitly join every ScopedJoinHandle so pthread_join waits for RocksDB's
            // pthread_key TLS destructors (DeletePosixIOUring -> io_uring_queue_exit) to finish
            // closing the ring fds before checking io_uring_rings() below.
            for handle in handles {
                handle.join().unwrap();
            }
            active
        });
        assert!(
            !opened_rv.cancelled() && !release_rv.cancelled(),
            "positive-control readers did not all reach the live-ring rendezvous"
        );
        assert!(
            opened_while_alive >= POSITIVE_CONTROL / 2,
            "{opened_while_alive} rings opened by {POSITIVE_CONTROL} live readers: io_uring is \
             unavailable on this kernel, so this test cannot tell a leak from no leak"
        );
        assert_eq!(
            io_uring_rings(),
            before,
            "short-lived raw readers leaked io_uring rings after thread exit"
        );

        let rings = io_uring_rings();
        for (name, read) in entry_points {
            let all_ranges: Vec<usize> = take_ranges(READERS_PER_ENTRY_POINT).collect();
            for wave in all_ranges.chunks(POSITIVE_CONTROL) {
                let wave_opened = Rendezvous::new(wave.len() + 1);
                let wave_release = Rendezvous::new(wave.len() + 1);
                let live_rings = std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(wave.len());
                    for &range in wave {
                        let (wave_opened, wave_release, backend) =
                            (&wave_opened, &wave_release, &backend);
                        let keys = range_keys(range);
                        match std::thread::Builder::new().spawn_scoped(scope, move || {
                            let guard = CancelOnDrop(wave_opened, wave_release);
                            let key_slices: Vec<&[u8]> =
                                keys.iter().map(|key| key.as_slice()).collect();
                            let found = read(backend, &key_slices);
                            assert_eq!(found, KEYS);
                            wave_opened.wait();
                            wave_release.wait();
                            std::mem::forget(guard);
                        }) {
                            Ok(handle) => handles.push(handle),
                            Err(_) => {
                                wave_opened.cancel();
                                wave_release.cancel();
                            }
                        }
                    }
                    wave_opened.wait();
                    let during = io_uring_rings();
                    wave_release.wait();
                    for handle in handles {
                        handle.join().unwrap();
                    }
                    during
                });
                assert!(
                    !wave_opened.cancelled() && !wave_release.cancelled(),
                    "{name}: short-lived readers did not reach the live-ring rendezvous"
                );
                assert_eq!(
                    live_rings, rings,
                    "{name}: live short-lived readers opened rings on caller threads"
                );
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
                    let (backend, range_keys) = (&backend, &range_keys);
                    scope.spawn(move || {
                        let keys = range_keys(range);
                        let key_slices: Vec<&[u8]> =
                            keys.iter().map(|key| key.as_slice()).collect();
                        assert_eq!(read(backend, &key_slices), KEYS);
                        assert_eq!(
                            io_uring_rings(),
                            rings,
                            "concurrent live short-lived reader opened rings"
                        );
                    });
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
                            let count = read(&backend, &keys);
                            assert_eq!(
                                io_uring_rings(),
                                rings,
                                "{name}: live point-read fallback thread opened rings"
                            );
                            count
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
                            let count = read(&backend, &keys);
                            assert_eq!(
                                io_uring_rings(),
                                rings,
                                "{name}: live small-read thread opened rings"
                            );
                            count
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
                        let hits = found(
                            backend
                                .begin_read()
                                .unwrap()
                                .multi_get(ACCOUNT_CODES, &keys),
                        );
                        assert_eq!(
                            io_uring_rings(),
                            rings,
                            "live blob-file reader thread opened rings"
                        );
                        hits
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
                    assert_eq!(
                        io_uring_rings(),
                        rings,
                        "live short-lived rayon worker opened rings"
                    );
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

    /// Every table listed in `TABLES` SHALL map to a cached column family handle index,
    /// avoiding per-operation `RwLock` + map lookups on the hot path, while non-standard
    /// column families fall back cleanly.
    #[test]
    fn cached_table_index_covers_every_table() {
        assert_eq!(CACHED_TABLES.len(), TABLES.len());
        let mut seen = HashSet::new();
        for &table in &TABLES {
            let idx = cached_table_index(table)
                .unwrap_or_else(|| panic!("table {table} missing from cached_table_index"));
            assert_eq!(CACHED_TABLES[idx], table);
            assert!(seen.insert(idx), "duplicate index {idx} for table {table}");
        }
        assert_eq!(cached_table_index("default"), None);
        assert_eq!(cached_table_index("nonexistent_cf"), None);

        let dir = tempfile::tempdir().unwrap();
        let backend = RocksDBBackend::open(dir.path(), TEST_ROCKSDB_BLOCK_CACHE_SIZE).unwrap();
        for &table in &TABLES {
            assert!(
                matches!(backend.db.cf_handle_fast(table), Some(CfHandle::Cached(_))),
                "table {table} did not hit cached fast path"
            );
        }
        assert!(matches!(
            backend.db.cf_handle_fast("default"),
            Some(CfHandle::Dynamic(_))
        ));
        assert!(backend.db.cf_handle_fast("nonexistent_cf").is_none());
        // `drop_obsolete_cf` must refuse any cached table so the CF handle cache stays valid.
        assert!(backend.db.drop_obsolete_cf(STORAGE_FLATKEYVALUE).is_err());
        assert!(matches!(
            backend.db.cf_handle_fast(STORAGE_FLATKEYVALUE),
            Some(CfHandle::Cached(_))
        ));
        drop(backend);

        // Real disk-backed obsolete column-family lifecycle: seed a DB containing legacy
        // `"receipts"` + cached `HEADERS`, read `"receipts"` via `CfHandle::Dynamic`, drop it
        // via `drop_obsolete_cfs`, and verify `"receipts"` is removed while cached CFs stay
        // readable and writable.
        let legacy_dir = tempfile::tempdir().unwrap();
        {
            let mut db_opts = Options::default();
            db_opts.create_if_missing(true);
            db_opts.create_missing_column_families(true);
            let descriptors = ["default", "receipts", HEADERS]
                .into_iter()
                .map(|name| ColumnFamilyDescriptor::new(name, Options::default()));
            let raw_db = DBWithThreadMode::<MultiThreaded>::open_cf_descriptors(
                &db_opts,
                legacy_dir.path(),
                descriptors,
            )
            .unwrap();
            let cf_receipts = raw_db.cf_handle("receipts").unwrap();
            let cf_headers = raw_db.cf_handle(HEADERS).unwrap();
            raw_db
                .put_cf(&cf_receipts, b"legacy-rcpt-key", b"legacy-rcpt-val")
                .unwrap();
            raw_db.put_cf(&cf_headers, b"hdr-key", b"hdr-val").unwrap();
        }
        {
            let legacy_backend =
                RocksDBBackend::open(legacy_dir.path(), TEST_ROCKSDB_BLOCK_CACHE_SIZE).unwrap();
            assert!(matches!(
                legacy_backend.db.cf_handle_fast("receipts"),
                Some(CfHandle::Dynamic(_))
            ));
            let view = legacy_backend.begin_read().unwrap();
            assert_eq!(
                view.get("receipts", b"legacy-rcpt-key").unwrap(),
                Some(b"legacy-rcpt-val".to_vec())
            );
            assert_eq!(
                view.get(HEADERS, b"hdr-key").unwrap(),
                Some(b"hdr-val".to_vec())
            );

            legacy_backend.drop_obsolete_cfs(legacy_dir.path());
            assert!(legacy_backend.db.cf_handle_fast("receipts").is_none());
            assert!(view.get("receipts", b"legacy-rcpt-key").is_err());
            let remaining_cfs =
                DBWithThreadMode::<MultiThreaded>::list_cf(&Options::default(), legacy_dir.path())
                    .unwrap();
            assert!(!remaining_cfs.iter().any(|cf| cf == "receipts"));

            // Cached tables remain usable after dropping the obsolete CF.
            assert_eq!(
                view.get(HEADERS, b"hdr-key").unwrap(),
                Some(b"hdr-val".to_vec())
            );
            let mut tx = legacy_backend.begin_write().unwrap();
            tx.put(STORAGE_FLATKEYVALUE, b"post-drop-k", b"post-drop-v")
                .unwrap();
            tx.commit().unwrap();
            assert_eq!(
                view.get(STORAGE_FLATKEYVALUE, b"post-drop-k").unwrap(),
                Some(b"post-drop-v".to_vec())
            );
        }
    }

    /// Dropping `RocksDBBackend` while live, snapshot, and locked views still exist SHALL
    /// keep every view readable until the last view is dropped (even on another thread),
    /// releasing snapshots, CF handles, and the DB lock cleanly so the DB can reopen.
    #[test]
    fn surviving_views_outlive_backend_and_release_db_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let k1 = reader_key(0, 1);
        let k2 = reader_key(0, 2);
        let v1_orig = b"orig-v1".to_vec();
        let v2_orig = b"orig-v2".to_vec();
        let v1_updated = b"updated-v1".to_vec();

        let (live, snapshot, locked) = {
            let backend = RocksDBBackend::open(dir.path(), TEST_ROCKSDB_BLOCK_CACHE_SIZE).unwrap();
            let mut tx = backend.begin_write().unwrap();
            tx.put(STORAGE_FLATKEYVALUE, &k1, &v1_orig).unwrap();
            tx.put(STORAGE_FLATKEYVALUE, &k2, &v2_orig).unwrap();
            tx.commit().unwrap();
            backend.flush().unwrap();

            let live = backend.begin_read().unwrap();
            let snapshot = backend.begin_snapshot_read().unwrap();
            let locked = backend.begin_locked(STORAGE_FLATKEYVALUE).unwrap();

            // Mutate k1 after taking snapshot and locked views.
            let mut tx2 = backend.begin_write().unwrap();
            tx2.put(STORAGE_FLATKEYVALUE, &k1, &v1_updated).unwrap();
            tx2.commit().unwrap();
            // Drop `backend` here while all three views remain alive.
            (live, snapshot, locked)
        };

        // Views remain valid after backend drop.
        assert_eq!(
            live.get(STORAGE_FLATKEYVALUE, &k1).unwrap(),
            Some(v1_updated.clone())
        );
        assert_eq!(
            snapshot.get(STORAGE_FLATKEYVALUE, &k1).unwrap(),
            Some(v1_orig.clone())
        );
        assert_eq!(locked.get(&k1).unwrap(), Some(v1_orig.clone()));

        // 1. Live view as the sole final DB owner (after snapshot and locked views are dropped).
        let v1_updated_clone = v1_updated.clone();
        let v2_orig_clone = v2_orig.clone();
        let v1_orig_clone = v1_orig;
        std::thread::spawn(move || {
            assert_eq!(
                live.get(STORAGE_FLATKEYVALUE, &k1).unwrap(),
                Some(v1_updated_clone)
            );
            assert_eq!(
                snapshot.get(STORAGE_FLATKEYVALUE, &k2).unwrap(),
                Some(v2_orig_clone)
            );
            assert_eq!(locked.get(&k1).unwrap(), Some(v1_orig_clone));
            drop(locked);
            drop(snapshot);
            drop(live);
        })
        .join()
        .unwrap();

        // 2. Snapshot view as the sole final DB owner: drop backend while only `snapshot` lives,
        // read from it off-thread, drop it as the last DB owner, and confirm reopen succeeds.
        {
            let backend = RocksDBBackend::open(dir.path(), TEST_ROCKSDB_BLOCK_CACHE_SIZE).unwrap();
            let snapshot = backend.begin_snapshot_read().unwrap();
            drop(backend);
            let expected_k1 = v1_updated.clone();
            let expected_k2 = v2_orig.clone();
            std::thread::spawn(move || {
                assert_eq!(
                    snapshot.get(STORAGE_FLATKEYVALUE, &k1).unwrap(),
                    Some(expected_k1)
                );
                assert_eq!(
                    snapshot.get(STORAGE_FLATKEYVALUE, &k2).unwrap(),
                    Some(expected_k2)
                );
                assert_eq!(
                    snapshot.warm_multi_get(STORAGE_FLATKEYVALUE, &[k1.as_slice(), k2.as_slice()]),
                    2
                );
                drop(snapshot);
            })
            .join()
            .unwrap();
        }

        // 3. Locked view as the sole final DB owner: drop backend while only `locked` lives,
        // read from it off-thread, drop it as the last DB owner, and confirm reopen succeeds.
        {
            let backend = RocksDBBackend::open(dir.path(), TEST_ROCKSDB_BLOCK_CACHE_SIZE).unwrap();
            let locked = backend.begin_locked(STORAGE_FLATKEYVALUE).unwrap();
            drop(backend);
            let expected_k1 = v1_updated.clone();
            let expected_k2 = v2_orig.clone();
            std::thread::spawn(move || {
                assert_eq!(locked.get(&k1).unwrap(), Some(expected_k1));
                assert_eq!(locked.get(&k2).unwrap(), Some(expected_k2));
                drop(locked);
            })
            .join()
            .unwrap();
        }

        // DB lock and background threads were cleanly released after every final-owner drop;
        // reopen must succeed and see k1/k2.
        let reopened = RocksDBBackend::open(dir.path(), TEST_ROCKSDB_BLOCK_CACHE_SIZE).unwrap();
        let view = reopened.begin_read().unwrap();
        assert_eq!(
            view.get(STORAGE_FLATKEYVALUE, &k1).unwrap(),
            Some(v1_updated)
        );
        assert_eq!(view.get(STORAGE_FLATKEYVALUE, &k2).unwrap(), Some(v2_orig));
    }

    /// Unsorted batches and batches containing duplicate hit/miss keys SHALL preserve per-index
    /// results across `multi_get` (in original input order) and `multi_get_pinned_with` (delivered
    /// once per original input index in unspecified order), preserve hit multiplicity in
    /// `warm_multi_get`, and keep snapshot views isolated from subsequent writes.
    #[test]
    fn sorted_dedup_batched_reads_preserve_order_duplicates_and_snapshots() {
        use crate::api::tables::STORAGE_FLATKEYVALUE;

        let _serial = RING_COUNT.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_with_reader_ranges(dir.path(), STORAGE_FLATKEYVALUE, 2, 8);

        let k_hit_a = reader_key(1, 5);
        let k_hit_b = reader_key(0, 2);
        let k_hit_c = reader_key(1, 0);
        let k_miss_a = reader_key(9, 1);
        let k_miss_b = reader_key(8, 3);

        // Unsorted with repeated hits and repeated misses.
        let mixed: Vec<&[u8]> = vec![
            k_hit_a.as_slice(),
            k_miss_a.as_slice(),
            k_hit_b.as_slice(),
            k_hit_a.as_slice(),
            k_miss_b.as_slice(),
            k_hit_c.as_slice(),
            k_miss_a.as_slice(),
            k_hit_b.as_slice(),
            k_hit_a.as_slice(),
        ];
        // All-identical duplicate batch on `k_hit_a` (which is mutated after taking `snapshot`),
        // testing both `KeyOrder::SingleDistinct` and snapshot isolation against live writes.
        let all_same: Vec<&[u8]> = vec![k_hit_a.as_slice(); 6];

        let live = backend.begin_read().unwrap();
        let snapshot = backend.begin_snapshot_read().unwrap();

        let expected_mixed: Vec<Option<Vec<u8>>> = mixed
            .iter()
            .map(|k| live.get(STORAGE_FLATKEYVALUE, k).unwrap())
            .collect();
        let expected_same: Vec<Option<Vec<u8>>> = all_same
            .iter()
            .map(|k| live.get(STORAGE_FLATKEYVALUE, k).unwrap())
            .collect();
        assert_eq!(expected_mixed.iter().filter(|v| v.is_some()).count(), 6);

        // Mutate `k_hit_a` and insert `k_miss_a` AFTER opening the snapshot so every snapshot
        // `SingleDistinct` fast path (`multi_get`, `multi_get_pinned_with`, `warm_multi_get`)
        // differs observably from live reads.
        {
            let mut tx = backend.begin_write().unwrap();
            tx.put(STORAGE_FLATKEYVALUE, &k_hit_a, b"updated-value")
                .unwrap();
            tx.put(STORAGE_FLATKEYVALUE, &k_miss_a, b"newly-inserted")
                .unwrap();
            tx.commit().unwrap();
        }
        assert_ne!(
            expected_same[0].as_deref(),
            Some(b"updated-value".as_slice()),
            "pre-mutation value of k_hit_a must differ from updated value"
        );

        let pinned = |view: &dyn StorageReadView, keys: &[&[u8]]| -> Vec<Option<Vec<u8>>> {
            let mut got: Vec<Option<Option<Vec<u8>>>> = vec![None; keys.len()];
            view.multi_get_pinned_with(STORAGE_FLATKEYVALUE, keys, &mut |idx, res| {
                assert!(got[idx].is_none(), "index {idx} delivered twice");
                got[idx] = Some(res.unwrap().map(<[u8]>::to_vec));
            });
            got.into_iter()
                .map(|v| v.expect("missing index callback"))
                .collect()
        };

        struct ForcePointReadsGuard;
        impl Drop for ForcePointReadsGuard {
            fn drop(&mut self) {
                batched_reads::force_point_reads(false);
            }
        }

        // Snapshot MUST still see the pre-mutation values across all routes (including
        // single-key and all-identical `KeyOrder::SingleDistinct` fast paths on the mutated
        // hit `k_hit_a` and post-snapshot-inserted miss `k_miss_a`).
        let single_hit: Vec<&[u8]> = vec![k_hit_a.as_slice()];
        let single_miss: Vec<&[u8]> = vec![k_miss_a.as_slice()];
        let dup_miss: Vec<&[u8]> = vec![k_miss_a.as_slice(); 3];
        let expected_single_hit = vec![expected_same[0].clone()];
        let expected_single_miss = vec![None];
        let expected_dup_miss = vec![None; 3];
        for (label, keys, expected, is_single_distinct) in [
            ("mixed", mixed.as_slice(), &expected_mixed, false),
            ("all_same", all_same.as_slice(), &expected_same, true),
            (
                "single_hit",
                single_hit.as_slice(),
                &expected_single_hit,
                true,
            ),
            (
                "single_miss",
                single_miss.as_slice(),
                &expected_single_miss,
                true,
            ),
            ("dup_miss", dup_miss.as_slice(), &expected_dup_miss, true),
        ] {
            let expected_native_route = |lane: ReadLane| -> batched_reads::ObservedRoute {
                #[cfg(feature = "rocksdb-io-uring")]
                {
                    if batched_reads::io_uring_active() {
                        batched_reads::ObservedRoute::Pooled(lane)
                    } else {
                        batched_reads::ObservedRoute::Inline(lane)
                    }
                }
                #[cfg(not(feature = "rocksdb-io-uring"))]
                {
                    batched_reads::ObservedRoute::Inline(lane)
                }
            };
            for point_reads in [false, true] {
                let (
                    copied,
                    c_counts,
                    c_route,
                    via_pinned,
                    p_counts,
                    p_route,
                    warmed,
                    w_counts,
                    w_route,
                ) = std::thread::scope(|scope| {
                    scope
                        .spawn(|| {
                            batched_reads::force_point_reads(point_reads);
                            let _guard = ForcePointReadsGuard;
                            let _observe = batched_reads::ObserveRouteGuard::enter();
                            let _ = backend.db.take_read_counts();
                            let c = values(snapshot.multi_get(STORAGE_FLATKEYVALUE, keys));
                            let c_counts = backend.db.take_read_counts();
                            let c_route = batched_reads::take_observed_route();
                            let p = pinned(snapshot.as_ref(), keys);
                            let p_counts = backend.db.take_read_counts();
                            let p_route = batched_reads::take_observed_route();
                            let w = snapshot.warm_multi_get(STORAGE_FLATKEYVALUE, keys);
                            let w_counts = backend.db.take_read_counts();
                            let w_route = batched_reads::take_observed_route();
                            (
                                c, c_counts, c_route, p, p_counts, p_route, w, w_counts, w_route,
                            )
                        })
                        .join()
                        .unwrap()
                });
                assert_eq!(
                    &copied, expected,
                    "snapshot multi_get {label} pr={point_reads}"
                );
                assert_eq!(
                    &via_pinned, expected,
                    "snapshot pinned {label} pr={point_reads}"
                );
                assert_eq!(
                    warmed,
                    expected.iter().filter(|v| v.is_some()).count(),
                    "snapshot warm_multi_get {label} pr={point_reads}"
                );
                if is_single_distinct {
                    assert_eq!(c_route, None);
                    assert_eq!(p_route, None);
                    assert_eq!(w_route, None);
                    assert_eq!(
                        c_counts,
                        (1, 0, 0),
                        "snapshot multi_get {label} pr={point_reads} must use 1 copying point read and 0 MultiGets"
                    );
                    assert_eq!(
                        p_counts,
                        (0, 1, 0),
                        "snapshot pinned {label} pr={point_reads} must use 1 zero-copy pinned point read"
                    );
                    assert_eq!(
                        w_counts,
                        (0, 1, 0),
                        "snapshot warm_multi_get {label} pr={point_reads} must use 1 zero-copy pinned point read"
                    );
                } else if point_reads {
                    assert_eq!(
                        c_route,
                        Some(batched_reads::ObservedRoute::PointReads(
                            ReadLane::Foreground
                        ))
                    );
                    assert_eq!(
                        p_route,
                        Some(batched_reads::ObservedRoute::PointReads(
                            ReadLane::Foreground
                        ))
                    );
                    assert_eq!(
                        w_route,
                        Some(batched_reads::ObservedRoute::PointReads(
                            ReadLane::Speculative
                        ))
                    );
                    assert_eq!(c_counts, (0, 5, 0), "snapshot multi_get {label} pr=true");
                    assert_eq!(p_counts, (0, 5, 0), "snapshot pinned {label} pr=true");
                    assert_eq!(
                        w_counts,
                        (0, 5, 0),
                        "snapshot warm_multi_get {label} pr=true"
                    );
                } else {
                    assert_eq!(
                        c_route,
                        Some(expected_native_route(ReadLane::Foreground)),
                        "snapshot multi_get {label} pr=false must admit on Foreground lane"
                    );
                    assert_eq!(
                        p_route,
                        Some(expected_native_route(ReadLane::Foreground)),
                        "snapshot pinned {label} pr=false must admit on Foreground lane"
                    );
                    assert_eq!(
                        w_route,
                        Some(expected_native_route(ReadLane::Speculative)),
                        "snapshot warm_multi_get {label} pr=false must admit on Speculative lane"
                    );
                    assert_eq!(c_counts, (0, 0, 1), "snapshot multi_get {label} pr=false");
                    assert_eq!(p_counts, (0, 0, 1), "snapshot pinned {label} pr=false");
                    assert_eq!(
                        w_counts,
                        (0, 0, 1),
                        "snapshot warm_multi_get {label} pr=false"
                    );
                }
            }
            let _ = backend.db.take_read_counts();
            assert_eq!(
                batched_reads::POOL.run(keys.len(), ReadLane::Foreground, || pinned(
                    snapshot.as_ref(),
                    keys
                )),
                Some(expected.clone())
            );
            let pool_counts = backend.db.take_read_counts();
            if is_single_distinct {
                assert_eq!(
                    pool_counts,
                    (0, 1, 0),
                    "pool-thread snapshot pinned {label} must still take zero-copy SingleDistinct pinned read"
                );
            } else {
                assert_eq!(pool_counts, (0, 0, 1));
            }
        }

        // Live view MUST see the updated values, count duplicate multiplicity in warm_multi_get,
        // and execute zero-copy pinned point reads on `SingleDistinct` pinned/warm paths.
        let expected_live: Vec<Option<Vec<u8>>> = mixed
            .iter()
            .map(|k| live.get(STORAGE_FLATKEYVALUE, k).unwrap())
            .collect();
        assert_eq!(expected_live.iter().filter(|v| v.is_some()).count(), 8);
        let expected_live_route = |lane: ReadLane| -> batched_reads::ObservedRoute {
            #[cfg(feature = "rocksdb-io-uring")]
            {
                if batched_reads::io_uring_active() {
                    batched_reads::ObservedRoute::Pooled(lane)
                } else {
                    batched_reads::ObservedRoute::Inline(lane)
                }
            }
            #[cfg(not(feature = "rocksdb-io-uring"))]
            {
                batched_reads::ObservedRoute::Inline(lane)
            }
        };
        {
            let _observe = batched_reads::ObserveRouteGuard::enter();
            let _ = backend.db.take_read_counts();
            assert_eq!(
                values(live.multi_get(STORAGE_FLATKEYVALUE, &mixed)),
                expected_live
            );
            assert_eq!(backend.db.take_read_counts(), (0, 0, 1));
            assert_eq!(
                batched_reads::take_observed_route(),
                Some(expected_live_route(ReadLane::Foreground))
            );
            assert_eq!(pinned(live.as_ref(), &mixed), expected_live);
            assert_eq!(backend.db.take_read_counts(), (0, 0, 1));
            assert_eq!(
                batched_reads::take_observed_route(),
                Some(expected_live_route(ReadLane::Foreground))
            );
            assert_eq!(live.warm_multi_get(STORAGE_FLATKEYVALUE, &mixed), 8);
            assert_eq!(backend.db.take_read_counts(), (0, 0, 1));
            assert_eq!(
                batched_reads::take_observed_route(),
                Some(expected_live_route(ReadLane::Speculative))
            );
            // Also verify `KeyOrder::SortedUnique` copying, pinned, and warming admit on the
            // expected lanes across both live and snapshot views.
            let mut sorted_unique =
                vec![k_hit_b.as_slice(), k_hit_c.as_slice(), k_hit_a.as_slice()];
            sorted_unique.sort_unstable();
            for view in [live.as_ref(), snapshot.as_ref()] {
                assert_eq!(
                    view.multi_get(STORAGE_FLATKEYVALUE, &sorted_unique).len(),
                    3
                );
                assert_eq!(
                    batched_reads::take_observed_route(),
                    Some(expected_live_route(ReadLane::Foreground))
                );
                assert_eq!(pinned(view, &sorted_unique).len(), 3);
                assert_eq!(
                    batched_reads::take_observed_route(),
                    Some(expected_live_route(ReadLane::Foreground))
                );
                assert_eq!(view.warm_multi_get(STORAGE_FLATKEYVALUE, &sorted_unique), 3);
                assert_eq!(
                    batched_reads::take_observed_route(),
                    Some(expected_live_route(ReadLane::Speculative))
                );
            }
        }

        type SingleDistinctCase<'a> = (&'static str, &'a [&'a [u8]], Vec<Option<Vec<u8>>>, usize);
        let live_single_cases: [SingleDistinctCase<'_>; 6] = [
            (
                "all_same",
                all_same.as_slice(),
                vec![Some(b"updated-value".to_vec()); 6],
                6,
            ),
            (
                "single_hit",
                single_hit.as_slice(),
                vec![Some(b"updated-value".to_vec())],
                1,
            ),
            (
                "single_inserted",
                single_miss.as_slice(),
                vec![Some(b"newly-inserted".to_vec())],
                1,
            ),
            (
                "dup_inserted",
                dup_miss.as_slice(),
                vec![Some(b"newly-inserted".to_vec()); 3],
                3,
            ),
            ("still_miss_single", &[k_miss_b.as_slice()], vec![None], 0),
            (
                "still_miss_dup",
                &[k_miss_b.as_slice(); 3],
                vec![None; 3],
                0,
            ),
        ];
        for (label, keys, expected_vals, expected_warm) in live_single_cases {
            let _ = backend.db.take_read_counts();
            assert_eq!(
                values(live.multi_get(STORAGE_FLATKEYVALUE, keys)),
                expected_vals,
                "live multi_get {label}"
            );
            assert_eq!(
                backend.db.take_read_counts(),
                (1, 0, 0),
                "live multi_get {label} must use 1 copying point read and 0 MultiGets"
            );
            assert_eq!(
                pinned(live.as_ref(), keys),
                expected_vals,
                "live pinned {label}"
            );
            assert_eq!(
                backend.db.take_read_counts(),
                (0, 1, 0),
                "live pinned {label} must use 1 zero-copy pinned point read"
            );
            assert_eq!(
                live.warm_multi_get(STORAGE_FLATKEYVALUE, keys),
                expected_warm,
                "live warm_multi_get {label}"
            );
            assert_eq!(
                backend.db.take_read_counts(),
                (0, 1, 0),
                "live warm_multi_get {label} must use 1 zero-copy pinned point read"
            );
        }

        // Verify per-key error scattering through deduplication and `SingleDistinct` on a VALID
        // column family: place `k_bad` (0x100) BEFORE `k_good` (0x200) in sorted order so an
        // early-abort regression after the first error cannot still return the full hit count.
        // Commit `k_good`, take a pre-error snapshot (`tx_snap_before_bad`), then commit a
        // malformed merge operand (`k_bad`, which makes `tx_locations_merge` return `None` ->
        // RocksDB `Status::Corruption` for that key only). Verify:
        // - `tx_snap_before_bad` still sees `k_bad` as `Ok(None)` across all APIs/routes,
        // - post-error live and snapshot views scatter errors to `k_bad` positions while
        //   continuing past the error to preserve `k_good`, `k_miss`, and best-effort
        //   `warm_multi_get` hit multiplicity (2).
        {
            let k_bad = H256::from_low_u64_be(0x100);
            let k_good = H256::from_low_u64_be(0x200);
            let k_miss = H256::from_low_u64_be(0x300);
            assert!(k_bad < k_good, "malformed key must sort before valid key");
            let good_op = encode_tx_location_operand(42, H256::from_low_u64_be(0x42), 1);
            {
                let mut tx = backend.begin_write().unwrap();
                tx.merge(TRANSACTION_LOCATIONS, k_good.as_bytes(), &good_op)
                    .unwrap();
                tx.commit().unwrap();
            }
            let tx_snap_before_bad = backend.begin_snapshot_read().unwrap();
            {
                let mut tx = backend.begin_write().unwrap();
                tx.merge(TRANSACTION_LOCATIONS, k_bad.as_bytes(), b"not-valid-rlp")
                    .unwrap();
                tx.commit().unwrap();
            }

            let tx_live = backend.begin_read().unwrap();
            let tx_snap = backend.begin_snapshot_read().unwrap();
            let expected_good = tx_live
                .get(TRANSACTION_LOCATIONS, k_good.as_bytes())
                .unwrap()
                .expect("valid merge key must decode");

            let batch: Vec<&[u8]> = vec![
                k_bad.as_bytes(),
                k_miss.as_bytes(),
                k_good.as_bytes(),
                k_bad.as_bytes(),
                k_good.as_bytes(),
                k_miss.as_bytes(),
            ];
            let single_err: Vec<&[u8]> = vec![k_bad.as_bytes()];
            let dup_err: Vec<&[u8]> = vec![k_bad.as_bytes(); 3];

            // Pre-error snapshot MUST NOT see the later malformed merge operand on `k_bad`.
            for point_reads in [false, true] {
                batched_reads::force_point_reads(point_reads);
                let _guard = ForcePointReadsGuard;
                let expected_before_bad = vec![
                    None,
                    None,
                    Some(expected_good.clone()),
                    None,
                    Some(expected_good.clone()),
                    None,
                ];
                let owned_before: Vec<Option<Vec<u8>>> = tx_snap_before_bad
                    .multi_get(TRANSACTION_LOCATIONS, &batch)
                    .into_iter()
                    .map(Result::unwrap)
                    .collect();
                assert_eq!(owned_before, expected_before_bad);

                let mut seen_before: Vec<Option<Option<Vec<u8>>>> = vec![None; batch.len()];
                tx_snap_before_bad.multi_get_pinned_with(
                    TRANSACTION_LOCATIONS,
                    &batch,
                    &mut |idx, res| {
                        assert!(seen_before[idx].is_none(), "index {idx} delivered twice");
                        seen_before[idx] = Some(res.unwrap().map(<[u8]>::to_vec));
                    },
                );
                assert_eq!(
                    seen_before
                        .into_iter()
                        .map(Option::unwrap)
                        .collect::<Vec<_>>(),
                    expected_before_bad
                );
                assert_eq!(
                    tx_snap_before_bad.warm_multi_get(TRANSACTION_LOCATIONS, &batch),
                    2
                );

                for err_batch in [&single_err, &dup_err] {
                    let _ = backend.db.take_read_counts();
                    let owned_miss: Vec<Option<Vec<u8>>> = tx_snap_before_bad
                        .multi_get(TRANSACTION_LOCATIONS, err_batch)
                        .into_iter()
                        .map(Result::unwrap)
                        .collect();
                    assert_eq!(backend.db.take_read_counts(), (1, 0, 0));
                    assert_eq!(owned_miss, vec![None; err_batch.len()]);

                    let mut delivered = vec![false; err_batch.len()];
                    tx_snap_before_bad.multi_get_pinned_with(
                        TRANSACTION_LOCATIONS,
                        err_batch,
                        &mut |idx, res| {
                            assert!(!std::mem::replace(&mut delivered[idx], true));
                            assert_eq!(res.unwrap(), None);
                        },
                    );
                    assert_eq!(backend.db.take_read_counts(), (0, 1, 0));
                    assert!(delivered.into_iter().all(std::convert::identity));

                    assert_eq!(
                        tx_snap_before_bad.warm_multi_get(TRANSACTION_LOCATIONS, err_batch),
                        0
                    );
                    assert_eq!(backend.db.take_read_counts(), (0, 1, 0));
                }
            }

            // Post-error live and snapshot views MUST report errors for `k_bad` while still
            // returning `k_good`, `k_miss`, and best-effort `warm_multi_get` hit count (2).
            for view in [tx_live.as_ref(), tx_snap.as_ref()] {
                for point_reads in [false, true] {
                    batched_reads::force_point_reads(point_reads);
                    let _guard = ForcePointReadsGuard;
                    let owned = view.multi_get(TRANSACTION_LOCATIONS, &batch);
                    assert_eq!(owned.len(), batch.len());
                    assert!(owned[0].is_err(), "idx 0 (k_bad) must error");
                    assert_eq!(owned[1].as_ref().unwrap(), &None);
                    assert_eq!(
                        owned[2].as_ref().unwrap().as_deref(),
                        Some(expected_good.as_slice())
                    );
                    assert!(owned[3].is_err(), "idx 3 (duplicate k_bad) must error");
                    assert_eq!(
                        owned[4].as_ref().unwrap().as_deref(),
                        Some(expected_good.as_slice())
                    );
                    assert_eq!(owned[5].as_ref().unwrap(), &None);

                    let mut seen: Vec<Option<Result<Option<Vec<u8>>, ()>>> =
                        vec![None; batch.len()];
                    view.multi_get_pinned_with(TRANSACTION_LOCATIONS, &batch, &mut |idx, res| {
                        assert!(seen[idx].is_none(), "index {idx} delivered twice");
                        seen[idx] = Some(res.map(|s| s.map(<[u8]>::to_vec)).map_err(|_| ()));
                    });
                    assert!(seen[0].as_ref().unwrap().is_err());
                    assert_eq!(seen[1].as_ref().unwrap(), &Ok(None));
                    assert_eq!(seen[2].as_ref().unwrap(), &Ok(Some(expected_good.clone())));
                    assert!(seen[3].as_ref().unwrap().is_err());
                    assert_eq!(seen[4].as_ref().unwrap(), &Ok(Some(expected_good.clone())));
                    assert_eq!(seen[5].as_ref().unwrap(), &Ok(None));

                    // Best-effort warming still counts `k_good` + its duplicate (2 hits) even
                    // when `k_bad` errors in the same batch.
                    assert_eq!(view.warm_multi_get(TRANSACTION_LOCATIONS, &batch), 2);

                    // SingleDistinct error paths (count == 1 and count > 1).
                    for err_batch in [&single_err, &dup_err] {
                        let _ = backend.db.take_read_counts();
                        let owned_err = view.multi_get(TRANSACTION_LOCATIONS, err_batch);
                        assert_eq!(backend.db.take_read_counts(), (1, 0, 0));
                        assert_eq!(owned_err.len(), err_batch.len());
                        assert!(owned_err.iter().all(Result::is_err));
                        let mut delivered = vec![false; err_batch.len()];
                        view.multi_get_pinned_with(
                            TRANSACTION_LOCATIONS,
                            err_batch,
                            &mut |idx, res| {
                                assert!(!std::mem::replace(&mut delivered[idx], true));
                                assert!(res.is_err());
                            },
                        );
                        assert_eq!(backend.db.take_read_counts(), (0, 1, 0));
                        assert!(delivered.into_iter().all(std::convert::identity));
                        assert_eq!(view.warm_multi_get(TRANSACTION_LOCATIONS, err_batch), 0);
                        assert_eq!(backend.db.take_read_counts(), (0, 1, 0));
                    }
                }
            }
        }

        // Verify locked view snapshot isolation with pre-built ReadOptions.
        let locked = backend.begin_locked(STORAGE_FLATKEYVALUE).unwrap();
        let before_locked = locked.get(&k_hit_b).unwrap();
        {
            let mut tx = backend.begin_write().unwrap();
            tx.put(STORAGE_FLATKEYVALUE, &k_hit_b, b"post-lock-write")
                .unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(locked.get(&k_hit_b).unwrap(), before_locked);
        assert_eq!(
            live.get(STORAGE_FLATKEYVALUE, &k_hit_b).unwrap(),
            Some(b"post-lock-write".to_vec())
        );
    }

    /// The live point-read fallback SHALL pin all distinct keys in a batch to one RocksDB
    /// snapshot across `multi_get_pinned_with`, `multi_get`, and `warm_multi_get`: committing a
    /// write between the first and second key MUST NOT be visible to the second key in the same
    /// batch.
    #[test]
    fn live_point_read_fallback_pins_single_snapshot_across_keys() {
        let _serial = RING_COUNT.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(RocksDBBackend::open(dir.path(), 8 * 1024 * 1024).unwrap());

        let k1 = reader_key(0, 1);
        let k2 = reader_key(0, 2);
        assert!(k1 < k2);

        struct PointReadTestGuard;
        impl Drop for PointReadTestGuard {
            fn drop(&mut self) {
                batched_reads::set_between_point_reads_hook(None);
                batched_reads::force_point_reads(false);
            }
        }

        for (label, batch) in [
            ("sorted_unique", vec![k1.as_slice(), k2.as_slice()]),
            (
                "unsorted_dedup",
                vec![k2.as_slice(), k1.as_slice(), k2.as_slice()],
            ),
        ] {
            // 1. Pinned fallback (`multi_get_pinned_with`): inject atomic commit to `k2` between
            // point reads via `set_between_point_reads_hook` so the test also proves the point-read
            // fallback route actually executed rather than native MultiGet.
            {
                let mut tx = backend.begin_write().unwrap();
                tx.put(STORAGE_FLATKEYVALUE, &k1, b"k1-before").unwrap();
                tx.put(STORAGE_FLATKEYVALUE, &k2, b"k2-before").unwrap();
                tx.commit().unwrap();
            }

            let live = backend.begin_read().unwrap();
            let pinned_hook_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut got: Vec<Option<Option<Vec<u8>>>> = vec![None; batch.len()];

            {
                let backend_hook = Arc::clone(&backend);
                let pinned_hook_ran_clone = Arc::clone(&pinned_hook_ran);
                batched_reads::force_point_reads(true);
                batched_reads::set_between_point_reads_hook(Some(Box::new(move || {
                    let mut tx = backend_hook.begin_write().unwrap();
                    tx.put(STORAGE_FLATKEYVALUE, &k2, b"k2-after").unwrap();
                    tx.commit().unwrap();
                    pinned_hook_ran_clone.store(true, Ordering::Release);
                })));
                let _guard = PointReadTestGuard;
                live.multi_get_pinned_with(STORAGE_FLATKEYVALUE, &batch, &mut |idx, res| {
                    assert!(got[idx].is_none(), "{label}: idx {idx} delivered twice");
                    got[idx] = Some(res.unwrap().map(<[u8]>::to_vec));
                });
            }

            assert!(
                pinned_hook_ran.load(Ordering::Acquire),
                "{label}: multi_get_pinned_with did not execute point-read fallback hook"
            );
            let expected_before: Vec<Option<Vec<u8>>> = batch
                .iter()
                .map(|key| {
                    if *key == k1.as_slice() {
                        Some(b"k1-before".to_vec())
                    } else {
                        Some(b"k2-before".to_vec())
                    }
                })
                .collect();
            let pinned_vals: Vec<Option<Vec<u8>>> = got
                .into_iter()
                .map(|v| v.expect("missing callback"))
                .collect();
            assert_eq!(
                pinned_vals, expected_before,
                "{label}: multi_get_pinned_with saw post-commit write across live point-read fallback"
            );
            assert_eq!(
                live.get(STORAGE_FLATKEYVALUE, &k2).unwrap(),
                Some(b"k2-after".to_vec()),
                "{label}: live read after pinned batch should see committed value"
            );

            // 2. Owned fallback (`multi_get`): inject atomic commit to `k2` between point reads.
            {
                let mut tx = backend.begin_write().unwrap();
                tx.put(STORAGE_FLATKEYVALUE, &k1, b"k1-before").unwrap();
                tx.put(STORAGE_FLATKEYVALUE, &k2, b"k2-before").unwrap();
                tx.commit().unwrap();
            }
            let hook_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
            {
                let backend_hook = Arc::clone(&backend);
                let hook_ran_clone = Arc::clone(&hook_ran);
                batched_reads::force_point_reads(true);
                batched_reads::set_between_point_reads_hook(Some(Box::new(move || {
                    let mut tx = backend_hook.begin_write().unwrap();
                    tx.put(STORAGE_FLATKEYVALUE, &k2, b"k2-owned-after")
                        .unwrap();
                    tx.commit().unwrap();
                    hook_ran_clone.store(true, Ordering::Release);
                })));
                let _guard = PointReadTestGuard;
                let owned_vals: Vec<Option<Vec<u8>>> = live
                    .multi_get(STORAGE_FLATKEYVALUE, &batch)
                    .into_iter()
                    .map(Result::unwrap)
                    .collect();
                assert_eq!(
                    owned_vals, expected_before,
                    "{label}: multi_get saw post-commit write across live point-read fallback"
                );
            }
            assert!(
                hook_ran.load(Ordering::Acquire),
                "{label}: multi_get mid-batch hook did not run"
            );
            assert_eq!(
                live.get(STORAGE_FLATKEYVALUE, &k2).unwrap(),
                Some(b"k2-owned-after".to_vec()),
                "{label}: live read after owned batch should see committed value"
            );

            // 3. Warming fallback (`warm_multi_get`): start with only `k1` present and `k2`
            // absent, then atomically swap (`delete(k1) + put(k2)`) between point reads.
            // Without a single snapshot, `warm_multi_get` would see BOTH `k1` and `k2` present
            // (2 hits on `[k1, k2]` or 3 hits on `[k2, k1, k2]`); with a snapshot it MUST see
            // only `k1` (exactly 1 hit).
            {
                let mut tx = backend.begin_write().unwrap();
                tx.put(STORAGE_FLATKEYVALUE, &k1, b"k1-only").unwrap();
                tx.delete(STORAGE_FLATKEYVALUE, &k2).unwrap();
                tx.commit().unwrap();
            }
            let warm_hook_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
            {
                let backend_hook = Arc::clone(&backend);
                let warm_hook_ran_clone = Arc::clone(&warm_hook_ran);
                batched_reads::force_point_reads(true);
                batched_reads::set_between_point_reads_hook(Some(Box::new(move || {
                    let mut tx = backend_hook.begin_write().unwrap();
                    tx.delete(STORAGE_FLATKEYVALUE, &k1).unwrap();
                    tx.put(STORAGE_FLATKEYVALUE, &k2, b"k2-only").unwrap();
                    tx.commit().unwrap();
                    warm_hook_ran_clone.store(true, Ordering::Release);
                })));
                let _guard = PointReadTestGuard;
                let warmed = live.warm_multi_get(STORAGE_FLATKEYVALUE, &batch);
                assert_eq!(
                    warmed, 1,
                    "{label}: warm_multi_get saw swapped post-commit key across live point-read fallback"
                );
            }
            assert!(
                warm_hook_ran.load(Ordering::Acquire),
                "{label}: warm_multi_get mid-batch hook did not run"
            );
            // After the swap, `k1` is gone and `k2` is present (1 hit for sorted_unique, 2 for unsorted_dedup).
            let expected_after_swap = batch.iter().filter(|k| **k == k2.as_slice()).count();
            assert_eq!(
                live.warm_multi_get(STORAGE_FLATKEYVALUE, &batch),
                expected_after_swap,
                "{label}: post-swap live warm_multi_get should see swapped keys"
            );
        }
    }

    /// Toggling `avoid_unnecessary_blocking_io` (the sole DB option changed in `open`) SHALL
    /// apply cleanly in `OPTIONS-*` and remain 100% reopen-compatible in both directions across
    /// the full production `RocksDBBackend` DB & CF configuration (LZ4 SSTs, LZ4 `ACCOUNT_CODES`
    /// blob files, `TRANSACTION_LOCATIONS` merge operator, bloom filters, read-only pending-WAL
    /// replay, and writable reverse cross-CF WAL recovery).
    #[test]
    fn p95_options_and_existing_db_reopen_compatibility() {
        let dir = tempfile::tempdir().unwrap();
        let key_acc_sst = [0x11u8; 65];
        let val_acc_sst = b"legacy-account-sst".to_vec();
        let key_acc_wal = [0x12u8; 65];
        let val_acc_wal = b"legacy-account-wal-only".to_vec();
        let key_slot_sst = [0x22u8; 131];
        let val_slot_sst = b"legacy-slot-sst".to_vec();
        let key_slot_wal = [0x23u8; 131];
        let val_slot_wal = b"legacy-slot-wal-only".to_vec();
        let code_hash = H256::repeat_byte(0x44);
        let code_blob = vec![0x60u8; 256]; // > min_blob_size (32), stored in blob file
        let header_hash = H256::repeat_byte(0x55);
        let header_val = vec![0xab; 128];
        let tx_hash = H256::repeat_byte(0x66);
        let tx_op_1 = encode_tx_location_operand(10, H256::from_low_u64_be(10), 0);
        let tx_op_2 = encode_tx_location_operand(11, H256::from_low_u64_be(11), 2);

        let wal_contains_marker = |dir_path: &Path, marker: &[u8]| -> bool {
            std::fs::read_dir(dir_path)
                .unwrap()
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "log"))
                .any(|path| {
                    let bytes = std::fs::read(path).unwrap();
                    bytes.windows(marker.len()).any(|w| w == marker)
                })
        };

        let latest_options_text = |dir_path: &Path| -> String {
            let options_file = std::fs::read_dir(dir_path)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("OPTIONS-"))
                })
                .max()
                .expect("an OPTIONS file");
            std::fs::read_to_string(options_file).unwrap()
        };

        // Independent `a45b332` baseline opener built directly on raw `rocksdb::DBWithThreadMode`
        // without calling `RocksDBBackend::open` so an accidental format or CF-option change in
        // `RocksDBBackend` cannot be masked by both sides sharing the same option builder.
        let open_a45b332_baseline_db = |path: &Path| -> DBWithThreadMode<MultiThreaded> {
            let mut opts = Options::default();
            opts.create_if_missing(true);
            opts.create_missing_column_families(true);
            opts.set_max_open_files(-1);
            opts.set_wal_recovery_mode(rocksdb::DBRecoveryMode::PointInTime);
            opts.set_compression_type(rocksdb::DBCompressionType::None);
            opts.set_avoid_unnecessary_blocking_io(false);

            let block_cache = Cache::new_hyper_clock_cache(8 * 1024 * 1024, 0);
            let configure_cache = |block_opts: &mut BlockBasedOptions| {
                block_opts.set_block_cache(&block_cache);
                block_opts.set_cache_index_and_filter_blocks(true);
                block_opts.set_pin_l0_filter_and_index_blocks_in_cache(true);
            };
            let compressible = [
                BLOCK_NUMBERS,
                HEADERS,
                BODIES,
                RECEIPTS_V2,
                TRANSACTION_LOCATIONS,
                FULLSYNC_HEADERS,
            ];
            let existing = DBWithThreadMode::<MultiThreaded>::list_cf(&opts, path)
                .unwrap_or_else(|_| vec!["default".to_string()]);
            let mut cf_names: HashSet<String> = existing.into_iter().collect();
            cf_names.extend(TABLES.iter().map(|t| (*t).to_string()));
            let descriptors: Vec<ColumnFamilyDescriptor> = cf_names
                .into_iter()
                .map(|name| {
                    let mut cf_opts = Options::default();
                    if compressible.contains(&name.as_str()) {
                        cf_opts.set_compression_type(rocksdb::DBCompressionType::Lz4);
                    } else {
                        cf_opts.set_compression_type(rocksdb::DBCompressionType::None);
                    }
                    let mut block_opts = BlockBasedOptions::default();
                    match name.as_str() {
                        HEADERS => {
                            block_opts.set_block_size(32 * 1024);
                            block_opts.set_bloom_filter(10.0, false);
                        }
                        BODIES | RECEIPTS_V2 => {
                            block_opts.set_block_size(32 * 1024);
                        }
                        CANONICAL_BLOCK_HASHES | BLOCK_NUMBERS => {
                            block_opts.set_block_size(16 * 1024);
                            block_opts.set_bloom_filter(10.0, false);
                        }
                        TRANSACTION_LOCATIONS => {
                            cf_opts.set_merge_operator_associative(
                                "tx_locations_merge",
                                tx_locations_merge_op,
                            );
                            block_opts.set_block_size(16 * 1024);
                        }
                        ACCOUNT_TRIE_NODES | STORAGE_TRIE_NODES | ACCOUNT_FLATKEYVALUE
                        | STORAGE_FLATKEYVALUE => {
                            cf_opts.set_memtable_prefix_bloom_ratio(0.02);
                            cf_opts.set_memtable_whole_key_filtering(true);
                            block_opts.set_block_size(16 * 1024);
                            block_opts.set_bloom_filter(10.0, false);
                        }
                        ACCOUNT_CODES => {
                            cf_opts.set_enable_blob_files(true);
                            cf_opts.set_min_blob_size(32);
                            cf_opts.set_blob_compression_type(rocksdb::DBCompressionType::Lz4);
                            cf_opts.set_optimize_filters_for_hits(true);
                            block_opts.set_block_size(4 * 1024);
                            block_opts.set_bloom_filter(10.0, false);
                        }
                        ACCOUNT_CODE_METADATA => {
                            block_opts.set_block_size(16 * 1024);
                            block_opts.set_bloom_filter(10.0, false);
                        }
                        _ => {
                            block_opts.set_block_size(16 * 1024);
                        }
                    }
                    configure_cache(&mut block_opts);
                    cf_opts.set_block_based_table_factory(&block_opts);
                    ColumnFamilyDescriptor::new(name, cf_opts)
                })
                .collect();
            DBWithThreadMode::<MultiThreaded>::open_cf_descriptors(&opts, path, descriptors)
                .unwrap()
        };

        // 1. Create a DB using the independent `a45b332` baseline options (`avoid_unnecessary_blocking_io = false`)
        //    directly via raw `rocksdb::DB`, mixing flushed SSTs + blob files AND a single
        //    cross-CF WriteBatch where only one CF is flushed before close so the other CFs must
        //    recover from the WAL on reopen.
        {
            let raw = open_a45b332_baseline_db(dir.path());
            let cf_acc = raw.cf_handle(ACCOUNT_FLATKEYVALUE).unwrap();
            let cf_slot = raw.cf_handle(STORAGE_FLATKEYVALUE).unwrap();
            let cf_code = raw.cf_handle(ACCOUNT_CODES).unwrap();
            let cf_hdr = raw.cf_handle(HEADERS).unwrap();
            let cf_tx = raw.cf_handle(TRANSACTION_LOCATIONS).unwrap();

            raw.put_cf(&cf_acc, key_acc_sst, &val_acc_sst).unwrap();
            raw.put_cf(&cf_slot, key_slot_sst, &val_slot_sst).unwrap();
            raw.put_cf(&cf_code, code_hash.as_bytes(), &code_blob)
                .unwrap();
            raw.put_cf(&cf_hdr, header_hash.as_bytes(), &header_val)
                .unwrap();
            raw.merge_cf(&cf_tx, tx_hash.as_bytes(), &tx_op_1).unwrap();
            raw.flush_cf(&cf_acc).unwrap();
            raw.flush_cf(&cf_slot).unwrap();
            raw.flush_cf(&cf_code).unwrap();
            raw.flush_cf(&cf_hdr).unwrap();
            raw.flush_cf(&cf_tx).unwrap();

            // Atomic cross-CF WriteBatch: flush only ACCOUNT_FLATKEYVALUE, leaving
            // STORAGE_FLATKEYVALUE and TRANSACTION_LOCATIONS in the WAL only.
            let mut batch = WriteBatch::default();
            batch.put_cf(&cf_acc, key_acc_wal, &val_acc_wal);
            batch.put_cf(&cf_slot, key_slot_wal, &val_slot_wal);
            batch.merge_cf(&cf_tx, tx_hash.as_bytes(), &tx_op_2);
            raw.write(batch).unwrap();
            raw.flush_cf(&cf_acc).unwrap();
            raw.flush_wal(true).unwrap();
        }
        let baseline_opts = latest_options_text(dir.path());
        assert!(
            baseline_opts
                .lines()
                .any(|line| line.trim() == "avoid_unnecessary_blocking_io=false"),
            "baseline DB should record avoid_unnecessary_blocking_io=false:\n{baseline_opts}"
        );
        // Prove the baseline's un-flushed cross-CF storage write sits in a pending `.log` WAL file
        // (and was NOT flushed into an SST on close) before the candidate opens it.
        assert!(
            wal_contains_marker(dir.path(), &val_slot_wal),
            "expected baseline pending WAL file to contain un-flushed STORAGE_FLATKEYVALUE record"
        );
        {
            let ro_baseline = RocksDBBackend::open_read_only(dir.path()).unwrap();
            let ro_slot_cf = ro_baseline.db.cf_handle_fast(STORAGE_FLATKEYVALUE).unwrap();
            let baseline_replayed = ro_baseline
                .db
                .property_int_value_cf(ro_slot_cf.as_cf(), "rocksdb.num-entries-active-mem-table")
                .unwrap()
                .unwrap_or(0);
            assert!(
                baseline_replayed >= 1,
                "baseline pending WAL should replay into STORAGE_FLATKEYVALUE memtable before candidate open, got {baseline_replayed}"
            );
            assert_eq!(
                ro_baseline
                    .begin_read()
                    .unwrap()
                    .get(STORAGE_FLATKEYVALUE, &key_slot_wal)
                    .unwrap(),
                Some(val_slot_wal.clone())
            );
        }
        assert!(
            wal_contains_marker(dir.path(), &val_slot_wal),
            "baseline pending WAL must remain intact for candidate forward recovery"
        );

        let key_new_sst = [0x33u8; 65];
        let val_new_sst = b"new-account-sst".to_vec();
        let key_new_wal_acc = [0x34u8; 65];
        let val_new_wal_acc = b"new-account-wal-only".to_vec();
        let key_new_wal_slot = [0x35u8; 131];
        let val_new_wal_slot = b"new-slot-wal-only-marker-7870".to_vec();
        let new_code_hash = H256::repeat_byte(0x77);
        let new_code_blob = vec![0x5bu8; 4096]; // > min_blob_size (32), written to LZ4-compressed blob file by candidate
        let new_header_hash = H256::repeat_byte(0x88);
        let new_header_val = vec![0xcd; 16 * 1024]; // 16 KiB highly compressible LZ4 SST row written by candidate
        let tx_op_3 = encode_tx_location_operand(12, H256::from_low_u64_be(12), 5);

        let files_with_ext =
            |dir_path: &Path, ext: &str| -> std::collections::BTreeSet<std::path::PathBuf> {
                std::fs::read_dir(dir_path)
                    .unwrap()
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .filter(|path| path.extension().is_some_and(|e| e == ext))
                    .collect()
            };

        // Reads the `rocksdb.properties` block from a BlockBasedTable SST (format_version >= 1).
        fn read_sst_properties(sst: &[u8]) -> std::collections::BTreeMap<Vec<u8>, Vec<u8>> {
            let metaindex = read_sst_metaindex(sst);
            let props_handle = metaindex
                .get(b"rocksdb.properties".as_slice())
                .expect("missing rocksdb.properties entry in SST metaindex");
            let mut hpos = 0usize;
            let props_offset = read_varint64(props_handle, &mut hpos) as usize;
            let props_size = read_varint64(props_handle, &mut hpos) as usize;
            decode_uncompressed_block(&sst[props_offset..props_offset + props_size])
        }

        // 2. Reopen with RocksDBBackend::open, verify flushed + cross-CF WAL-recovered data,
        //    write SSTs across flat-KV, blob (`ACCOUNT_CODES`), compressed (`HEADERS`), and
        //    merge (`TRANSACTION_LOCATIONS`), then write a cross-CF StorageWriteBatch where
        //    only one CF is flushed before close.
        {
            let backend = RocksDBBackend::open(dir.path(), TEST_ROCKSDB_BLOCK_CACHE_SIZE).unwrap();
            let view = backend.begin_read().unwrap();
            assert_eq!(
                view.get(ACCOUNT_FLATKEYVALUE, &key_acc_sst).unwrap(),
                Some(val_acc_sst.clone())
            );
            assert_eq!(
                view.get(ACCOUNT_FLATKEYVALUE, &key_acc_wal).unwrap(),
                Some(val_acc_wal.clone())
            );
            assert_eq!(
                view.get(STORAGE_FLATKEYVALUE, &key_slot_sst).unwrap(),
                Some(val_slot_sst.clone())
            );
            assert_eq!(
                view.get(STORAGE_FLATKEYVALUE, &key_slot_wal).unwrap(),
                Some(val_slot_wal.clone())
            );
            assert_eq!(
                view.get(ACCOUNT_CODES, code_hash.as_bytes()).unwrap(),
                Some(code_blob.clone())
            );
            assert_eq!(
                view.get(HEADERS, header_hash.as_bytes()).unwrap(),
                Some(header_val.clone())
            );
            let merged_raw = view
                .get(TRANSACTION_LOCATIONS, tx_hash.as_bytes())
                .unwrap()
                .unwrap();
            let mut merged = <Vec<(BlockNumber, BlockHash, Index)>>::decode(&merged_raw).unwrap();
            merged.sort();
            assert_eq!(
                merged,
                vec![
                    (10, H256::from_low_u64_be(10), 0),
                    (11, H256::from_low_u64_be(11), 2),
                ]
            );

            let cf_code = backend.db.cf_handle_fast(ACCOUNT_CODES).unwrap();
            let cf_hdr = backend.db.cf_handle_fast(HEADERS).unwrap();
            let blob_files_before = files_with_ext(dir.path(), "blob");
            let blob_bytes_before = backend
                .db
                .property_int_value_cf(cf_code.as_cf(), "rocksdb.total-blob-file-size")
                .unwrap()
                .unwrap_or(0);
            let hdr_sst_bytes_before = backend
                .db
                .property_int_value_cf(cf_hdr.as_cf(), "rocksdb.total-sst-files-size")
                .unwrap()
                .unwrap_or(0);

            let mut tx = backend.begin_write().unwrap();
            tx.put(ACCOUNT_FLATKEYVALUE, &key_new_sst, &val_new_sst)
                .unwrap();
            tx.put(ACCOUNT_CODES, new_code_hash.as_bytes(), &new_code_blob)
                .unwrap();
            tx.put(HEADERS, new_header_hash.as_bytes(), &new_header_val)
                .unwrap();
            tx.merge(TRANSACTION_LOCATIONS, tx_hash.as_bytes(), &tx_op_3)
                .unwrap();
            tx.commit().unwrap();

            // Flush HEADERS individually first so we isolate the exact SST file written by the
            // candidate for HEADERS and directly inspect its TableProperties + block trailer codec.
            let sst_files_before_hdr = files_with_ext(dir.path(), "sst");
            backend.db.flush_cf(cf_hdr.as_cf()).unwrap();
            let sst_files_after_hdr = files_with_ext(dir.path(), "sst");
            let new_hdr_ssts: Vec<_> = sst_files_after_hdr
                .difference(&sst_files_before_hdr)
                .collect();
            assert_eq!(
                new_hdr_ssts.len(),
                1,
                "flushing HEADERS should produce exactly one new .sst file"
            );
            let hdr_sst_bytes = std::fs::read(new_hdr_ssts[0]).unwrap();
            let hdr_props = read_sst_properties(&hdr_sst_bytes);
            assert_eq!(
                hdr_props
                    .get(b"rocksdb.column.family.name".as_slice())
                    .map(Vec::as_slice),
                Some(HEADERS.as_bytes()),
                "new SST must belong to HEADERS CF"
            );
            assert_eq!(
                hdr_props
                    .get(b"rocksdb.compression".as_slice())
                    .map(Vec::as_slice),
                Some(b"LZ4".as_slice()),
                "candidate HEADERS SST TableProperties must record LZ4 codec"
            );
            let mut pos = 0usize;
            let num_data_blocks = read_varint64(
                hdr_props
                    .get(b"rocksdb.num.data.blocks".as_slice())
                    .unwrap(),
                &mut pos,
            );
            assert_eq!(num_data_blocks, 1);
            let mut pos = 0usize;
            let data_size = read_varint64(
                hdr_props.get(b"rocksdb.data.size".as_slice()).unwrap(),
                &mut pos,
            ) as usize;
            // In RocksDB BlockBasedTable, each block ends with a 5-byte trailer whose first byte
            // is the physical CompressionType (0x04 == kLZ4Compression).
            assert_eq!(
                hdr_sst_bytes[data_size - 5],
                0x04,
                "candidate HEADERS SST data block trailer must carry kLZ4Compression (0x04)"
            );

            // Flush remaining CFs (including ACCOUNT_CODES) and directly inspect the new `.blob`
            // file's 30-byte BlobLogHeader for magic number, version, and LZ4 compression byte.
            backend.flush().unwrap();

            let blob_files_after = files_with_ext(dir.path(), "blob");
            let new_blobs: Vec<_> = blob_files_after.difference(&blob_files_before).collect();
            assert_eq!(
                new_blobs.len(),
                1,
                "candidate flush should have written exactly one new .blob file for ACCOUNT_CODES"
            );
            let blob_raw = std::fs::read(new_blobs[0]).unwrap();
            assert!(blob_raw.len() >= 30, "blob file shorter than BlobLogHeader");
            // BlobLogHeader layout (rocksdb/db/blob/blob_log_format.{h,cc}):
            // [0..4] kMagicNumber (0x00248f37 LE), [4..8] version (1 LE),
            // [8..12] column_family_id, [12] flags, [13] compression (0x04 == kLZ4Compression).
            assert_eq!(
                u32::from_le_bytes(blob_raw[0..4].try_into().unwrap()),
                0x0024_8f37,
                "candidate .blob file must carry RocksDB BlobLogHeader magic number"
            );
            assert_eq!(
                u32::from_le_bytes(blob_raw[4..8].try_into().unwrap()),
                1,
                "candidate .blob file must carry BlobLogHeader version 1"
            );
            assert_eq!(
                blob_raw[13], 0x04,
                "candidate .blob file header must record kLZ4Compression (0x04)"
            );

            let blob_bytes_after = backend
                .db
                .property_int_value_cf(cf_code.as_cf(), "rocksdb.total-blob-file-size")
                .unwrap()
                .unwrap_or(0);
            let blob_bytes_delta = blob_bytes_after.saturating_sub(blob_bytes_before);
            assert!(
                blob_bytes_delta > 0 && blob_bytes_delta < (new_code_blob.len() / 2) as u64,
                "ACCOUNT_CODES blob size delta ({blob_bytes_delta} bytes) should be non-zero and LZ4-compressed (< {} bytes)",
                new_code_blob.len() / 2
            );

            let hdr_sst_bytes_after = backend
                .db
                .property_int_value_cf(cf_hdr.as_cf(), "rocksdb.total-sst-files-size")
                .unwrap()
                .unwrap_or(0);
            let hdr_sst_delta = hdr_sst_bytes_after.saturating_sub(hdr_sst_bytes_before);
            assert!(
                hdr_sst_delta > 0 && hdr_sst_delta < (new_header_val.len() / 2) as u64,
                "candidate HEADERS SST delta ({hdr_sst_delta} bytes) should be non-zero and LZ4-compressed (< {} bytes)",
                new_header_val.len() / 2
            );

            // Single cross-CF StorageWriteBatch spanning ACCOUNT_FLATKEYVALUE + STORAGE_FLATKEYVALUE:
            // flush only ACCOUNT_FLATKEYVALUE so STORAGE_FLATKEYVALUE recovers via WAL on reopen.
            let mut tx2 = backend.begin_write().unwrap();
            tx2.put(ACCOUNT_FLATKEYVALUE, &key_new_wal_acc, &val_new_wal_acc)
                .unwrap();
            tx2.put(STORAGE_FLATKEYVALUE, &key_new_wal_slot, &val_new_wal_slot)
                .unwrap();
            tx2.commit().unwrap();
            let cf_acc = backend.db.cf_handle_fast(ACCOUNT_FLATKEYVALUE).unwrap();
            backend.db.flush_cf(cf_acc.as_cf()).unwrap();
            backend.db.flush_wal(true).unwrap();
        }

        // Prove the un-flushed cross-CF storage write actually sits in a pending `.log` WAL file
        // on disk before any reopen runs (so close did not flush it to an SST).
        assert!(
            wal_contains_marker(dir.path(), &val_new_wal_slot),
            "expected pending WAL file to contain un-flushed STORAGE_FLATKEYVALUE record"
        );

        // 3. Verify applied options in RocksDB's OPTIONS-* file.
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
        for expected_opt in [
            "avoid_unnecessary_blocking_io=true",
            "advise_random_on_open=true",
        ] {
            assert!(
                options.lines().any(|line| line.trim() == expected_opt),
                "missing `{expected_opt}` in OPTIONS:\n{options}"
            );
        }
        // Verify HEADERS CF is physically configured with LZ4 compression in OPTIONS.
        let headers_section = options
            .split("[CFOptions \"")
            .find(|s| s.starts_with("headers\"]"))
            .expect("missing [CFOptions \"headers\"] section in OPTIONS");
        assert!(
            headers_section
                .lines()
                .any(|line| line.trim() == "compression=kLZ4Compression"),
            "missing `compression=kLZ4Compression` in [CFOptions \"headers\"]:\n{headers_section}"
        );

        // 4. Open read-only BEFORE the reverse writable reopen so read-only recovery itself
        // exercises replaying the candidate's pending un-flushed cross-CF WAL (`key_new_wal_slot`).
        {
            let ro = RocksDBBackend::open_read_only(dir.path()).unwrap();
            let ro_slot_cf = ro.db.cf_handle_fast(STORAGE_FLATKEYVALUE).unwrap();
            let replayed_memtable_entries = ro
                .db
                .property_int_value_cf(ro_slot_cf.as_cf(), "rocksdb.num-entries-active-mem-table")
                .unwrap()
                .unwrap_or(0);
            assert!(
                replayed_memtable_entries >= 1,
                "read-only reopen should have replayed pending WAL into STORAGE_FLATKEYVALUE memtable, got {replayed_memtable_entries}"
            );

            let ro_view = ro.begin_read().unwrap();
            assert_eq!(
                ro_view.get(ACCOUNT_FLATKEYVALUE, &key_acc_sst).unwrap(),
                Some(val_acc_sst.clone())
            );
            assert_eq!(
                ro_view.get(ACCOUNT_FLATKEYVALUE, &key_acc_wal).unwrap(),
                Some(val_acc_wal.clone())
            );
            assert_eq!(
                ro_view.get(ACCOUNT_FLATKEYVALUE, &key_new_sst).unwrap(),
                Some(val_new_sst.clone())
            );
            assert_eq!(
                ro_view.get(ACCOUNT_FLATKEYVALUE, &key_new_wal_acc).unwrap(),
                Some(val_new_wal_acc.clone())
            );
            assert_eq!(
                ro_view.get(STORAGE_FLATKEYVALUE, &key_slot_sst).unwrap(),
                Some(val_slot_sst.clone())
            );
            assert_eq!(
                ro_view.get(STORAGE_FLATKEYVALUE, &key_slot_wal).unwrap(),
                Some(val_slot_wal.clone())
            );
            assert_eq!(
                ro_view
                    .get(STORAGE_FLATKEYVALUE, &key_new_wal_slot)
                    .unwrap(),
                Some(val_new_wal_slot.clone())
            );
            assert_eq!(
                ro_view.get(ACCOUNT_CODES, code_hash.as_bytes()).unwrap(),
                Some(code_blob.clone())
            );
            assert_eq!(
                ro_view
                    .get(ACCOUNT_CODES, new_code_hash.as_bytes())
                    .unwrap(),
                Some(new_code_blob.clone())
            );
            assert_eq!(
                ro_view.get(HEADERS, header_hash.as_bytes()).unwrap(),
                Some(header_val.clone())
            );
            assert_eq!(
                ro_view.get(HEADERS, new_header_hash.as_bytes()).unwrap(),
                Some(new_header_val.clone())
            );
            let ro_merged_raw = ro_view
                .get(TRANSACTION_LOCATIONS, tx_hash.as_bytes())
                .unwrap()
                .unwrap();
            let mut ro_merged =
                <Vec<(BlockNumber, BlockHash, Index)>>::decode(&ro_merged_raw).unwrap();
            ro_merged.sort();
            assert_eq!(
                ro_merged,
                vec![
                    (10, H256::from_low_u64_be(10), 0),
                    (11, H256::from_low_u64_be(11), 2),
                    (12, H256::from_low_u64_be(12), 5),
                ]
            );
        }

        // Confirm the read-only reopen left the pending WAL untouched for reverse writable recovery.
        assert!(
            wal_contains_marker(dir.path(), &val_new_wal_slot),
            "read-only reopen must leave pending WAL intact for reverse writable recovery"
        );

        // 5. Reopen in the reverse direction with the independent `a45b332` baseline opener
        // (`avoid_unnecessary_blocking_io = false`) while the pending cross-CF WAL is still
        // untouched, reading directly via raw `rocksdb::DB::get_cf` (bypassing the candidate's
        // read wrappers and option builder) to verify writable WAL recovery of every legacy +
        // candidate SST, blob, compressed header, merged tx-location, and WAL entry.
        {
            let raw = open_a45b332_baseline_db(dir.path());
            let cf_acc = raw.cf_handle(ACCOUNT_FLATKEYVALUE).unwrap();
            let cf_slot = raw.cf_handle(STORAGE_FLATKEYVALUE).unwrap();
            let cf_code = raw.cf_handle(ACCOUNT_CODES).unwrap();
            let cf_hdr = raw.cf_handle(HEADERS).unwrap();
            let cf_tx = raw.cf_handle(TRANSACTION_LOCATIONS).unwrap();

            assert_eq!(raw.get_cf(&cf_acc, key_acc_sst).unwrap(), Some(val_acc_sst));
            assert_eq!(raw.get_cf(&cf_acc, key_acc_wal).unwrap(), Some(val_acc_wal));
            assert_eq!(raw.get_cf(&cf_acc, key_new_sst).unwrap(), Some(val_new_sst));
            assert_eq!(
                raw.get_cf(&cf_acc, key_new_wal_acc).unwrap(),
                Some(val_new_wal_acc)
            );
            assert_eq!(
                raw.get_cf(&cf_slot, key_slot_sst).unwrap(),
                Some(val_slot_sst)
            );
            assert_eq!(
                raw.get_cf(&cf_slot, key_slot_wal).unwrap(),
                Some(val_slot_wal)
            );
            assert_eq!(
                raw.get_cf(&cf_slot, key_new_wal_slot).unwrap(),
                Some(val_new_wal_slot)
            );
            assert_eq!(
                raw.get_cf(&cf_code, code_hash.as_bytes()).unwrap(),
                Some(code_blob)
            );
            assert_eq!(
                raw.get_cf(&cf_code, new_code_hash.as_bytes()).unwrap(),
                Some(new_code_blob)
            );
            assert_eq!(
                raw.get_cf(&cf_hdr, header_hash.as_bytes()).unwrap(),
                Some(header_val)
            );
            assert_eq!(
                raw.get_cf(&cf_hdr, new_header_hash.as_bytes()).unwrap(),
                Some(new_header_val)
            );
            let merged_raw = raw.get_cf(&cf_tx, tx_hash.as_bytes()).unwrap().unwrap();
            let mut merged = <Vec<(BlockNumber, BlockHash, Index)>>::decode(&merged_raw).unwrap();
            merged.sort();
            assert_eq!(
                merged,
                vec![
                    (10, H256::from_low_u64_be(10), 0),
                    (11, H256::from_low_u64_be(11), 2),
                    (12, H256::from_low_u64_be(12), 5),
                ]
            );
        }
    }

    /// A registered persistent thread (such as `merkle-worker` or global `rayon-worker`) SHALL
    /// execute `> POINT_READ_KEYS` `multi_get_pinned_with` batches inline with zero-copy pinned
    /// slices rather than bouncing through `batched_reads::POOL`, and an unregistered caller
    /// SHALL also execute inline when runtime `io_uring` is disabled (e.g. seccomp-blocked
    /// containers).
    #[cfg(feature = "rocksdb-io-uring")]
    #[test]
    fn registered_thread_runs_pinned_batched_read_inline() {
        use batched_reads::{
            IoUringActiveOverrideGuard, ObserveRouteGuard, ObservedRoute, POINT_READ_KEYS,
        };

        struct UnregisterGuard;
        impl Drop for UnregisterGuard {
            fn drop(&mut self) {
                batched_reads::unregister_this_thread_for_test();
            }
        }

        let _serial = RING_COUNT.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let backend = RocksDBBackend::open(dir.path(), 8 * 1024 * 1024).unwrap();
        let count = POINT_READ_KEYS + 4;
        let keys: Vec<[u8; 8]> = (0..count as u64).map(u64::to_be_bytes).collect();
        // Keep entries in memtable (unflushed) so this test verifies routing without opening
        // a per-thread SST `io_uring` ring on the short-lived test thread.
        let mut tx = backend.begin_write().unwrap();
        for k in &keys {
            tx.put(STORAGE_FLATKEYVALUE, k, b"val").unwrap();
        }
        tx.commit().unwrap();

        let run_pinned = || {
            let key_refs: Vec<&[u8]> = keys.iter().map(|k| k.as_slice()).collect();
            let mut hits = 0usize;
            backend.begin_read().unwrap().multi_get_pinned_with(
                STORAGE_FLATKEYVALUE,
                &key_refs,
                &mut |_idx, res| {
                    if matches!(res, Ok(Some(v)) if v == b"val") {
                        hits += 1;
                    }
                },
            );
            assert_eq!(hits, count);
        };

        // Positive control: with io_uring active, an unregistered thread bounces to `POOL`.
        let unregistered_active_route = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let _active = IoUringActiveOverrideGuard::enter(true);
                    let _observe = ObserveRouteGuard::enter();
                    run_pinned();
                    batched_reads::take_observed_route()
                })
                .join()
                .unwrap()
        });
        assert_eq!(
            unregistered_active_route,
            Some(ObservedRoute::Pooled(ReadLane::Foreground))
        );

        // Registered thread: with io_uring active, runs zero-copy pinned reads inline.
        let registered_route = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let _active = IoUringActiveOverrideGuard::enter(true);
                    assert!(read_batches_on_this_thread());
                    let _unregister = UnregisterGuard;
                    let _observe = ObserveRouteGuard::enter();
                    run_pinned();
                    batched_reads::take_observed_route()
                })
                .join()
                .unwrap()
        });
        assert_eq!(
            registered_route,
            Some(ObservedRoute::Inline(ReadLane::Foreground))
        );

        // Runtime io_uring disabled (e.g. seccomp-blocked container): unregistered callers also
        // run inline without pool handoff or value copying.
        let seccomp_disabled_route = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let _disabled = IoUringActiveOverrideGuard::enter(false);
                    let _observe = ObserveRouteGuard::enter();
                    run_pinned();
                    batched_reads::take_observed_route()
                })
                .join()
                .unwrap()
        });
        assert_eq!(
            seccomp_disabled_route,
            Some(ObservedRoute::Inline(ReadLane::Foreground))
        );
    }

    /// `/proc/self/fd` start-up probe classification SHALL distinguish active `io_uring`,
    /// seccomp/kernel-blocked `io_uring`, and incomplete scans.
    #[test]
    fn io_uring_probe_decision_handles_active_seccomp_blocked_and_incomplete_scans() {
        assert_eq!(decide_io_uring_probe_state(true, true, true), Some(true));
        assert_eq!(decide_io_uring_probe_state(true, true, false), Some(true));
        assert_eq!(decide_io_uring_probe_state(false, true, true), Some(false));
        assert_eq!(decide_io_uring_probe_state(false, false, true), None);
        assert_eq!(decide_io_uring_probe_state(false, true, false), None);
    }

    /// Persistent worker registration budget SHALL match the exact sum of persistent worker pools
    /// (`32 shard-read + 32 [2x16] merkle + 16 global rayon + 2 read-ahead + 3 warm-rewarm = 85`),
    /// `MAX_RINGS` SHALL derive from `READ_THREADS + REGISTERED_THREADS + 1`, and slot claiming
    /// SHALL reject registrations beyond the ceiling.
    #[test]
    fn registered_threads_and_max_rings_match_persistent_worker_budget() {
        use batched_reads::{MAX_RINGS, READ_THREADS, REGISTERED_THREADS, claim};
        use std::sync::atomic::AtomicUsize;

        const EXPECTED_PERSISTENT_WORKERS: usize = 32 + (2 * 16) + 16 + 2 + 3;
        assert_eq!(REGISTERED_THREADS, EXPECTED_PERSISTENT_WORKERS);
        assert_eq!(MAX_RINGS, READ_THREADS + REGISTERED_THREADS + 1);

        assert_eq!(batched_reads::batched_read_threads(0), 4);
        assert_eq!(batched_reads::batched_read_threads(1), 4);
        assert_eq!(batched_reads::batched_read_threads(2), 4);
        assert_eq!(batched_reads::batched_read_threads(3), 6);
        assert_eq!(batched_reads::batched_read_threads(4), 8);
        assert_eq!(batched_reads::batched_read_threads(5), 8);
        assert_eq!(batched_reads::batched_read_threads(6), 8);
        assert_eq!(batched_reads::batched_read_threads(7), 14);
        assert_eq!(batched_reads::batched_read_threads(8), 16);
        assert_eq!(batched_reads::batched_read_threads(12), 24);
        assert_eq!(batched_reads::batched_read_threads(16), 32);
        assert_eq!(batched_reads::batched_read_threads(32), 32);
        assert_eq!(batched_reads::batched_read_threads(usize::MAX), 32);

        const GIB: usize = 1024 * MIB;
        assert_eq!(db_write_buffer_size_for(None), 1024 * MIB);
        assert_eq!(db_write_buffer_size_for(Some(4 * GIB)), 1024 * MIB);
        assert_eq!(db_write_buffer_size_for(Some(8 * GIB)), 512 * MIB);
        assert_eq!(db_write_buffer_size_for(Some(31 * GIB)), 512 * MIB);
        assert_eq!(db_write_buffer_size_for(Some(32 * GIB)), 512 * MIB);
        assert_eq!(db_write_buffer_size_for(Some(32 * GIB + 1)), 1024 * MIB);
        assert_eq!(db_write_buffer_size_for(Some(64 * GIB)), 1024 * MIB);

        let slots = AtomicUsize::new(0);
        for _ in 0..REGISTERED_THREADS {
            assert!(claim(&slots, REGISTERED_THREADS));
        }
        assert!(
            !claim(&slots, REGISTERED_THREADS),
            "slot claim beyond REGISTERED_THREADS ({REGISTERED_THREADS}) must fail"
        );
    }

    /// `batched_read_route` SHALL keep 1-key reads on point reads even for registered threads,
    /// run `>= 2`-key reads inline for registered threads (avoiding point reads on 2-key batches
    /// and pool handoff on `> 2`-key batches), keep unregistered callers on point reads / pool
    /// when `io_uring` is active, and route all callers inline when `io_uring` is disabled
    /// (e.g. seccomp-blocked container).
    #[cfg(feature = "rocksdb-io-uring")]
    #[test]
    fn batched_read_route_covers_registered_unregistered_and_seccomp_blocked_cases() {
        use batched_reads::{IoUringActiveOverrideGuard, POINT_READ_KEYS};

        struct UnregisterGuard;
        impl Drop for UnregisterGuard {
            fn drop(&mut self) {
                batched_reads::unregister_this_thread_for_test();
            }
        }

        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    // Unregistered thread with io_uring active.
                    {
                        let _active = IoUringActiveOverrideGuard::enter(true);
                        assert_eq!(batched_read_route(1), BatchedReadRoute::PointReads);
                        assert_eq!(
                            batched_read_route(POINT_READ_KEYS),
                            BatchedReadRoute::PointReads
                        );
                        assert_eq!(
                            batched_read_route(POINT_READ_KEYS + 1),
                            BatchedReadRoute::Pool
                        );
                    }

                    // Registered thread with io_uring active: 1-key stays point read; 2-key and
                    // larger batches run inline (zero-copy pinned slices / MultiRead).
                    {
                        let _active = IoUringActiveOverrideGuard::enter(true);
                        assert!(read_batches_on_this_thread());
                        let _unregister = UnregisterGuard;
                        // Re-registering an already-registered thread is idempotent.
                        assert!(read_batches_on_this_thread());
                        assert_eq!(batched_read_route(1), BatchedReadRoute::PointReads);
                        assert_eq!(
                            batched_read_route(POINT_READ_KEYS),
                            BatchedReadRoute::Inline
                        );
                        assert_eq!(
                            batched_read_route(POINT_READ_KEYS + 1),
                            BatchedReadRoute::Inline
                        );
                    }

                    // Blocked seccomp / runtime io_uring disabled: unregistered callers run inline.
                    {
                        let _disabled = IoUringActiveOverrideGuard::enter(false);
                        assert_eq!(batched_read_route(1), BatchedReadRoute::Inline);
                        assert_eq!(
                            batched_read_route(POINT_READ_KEYS),
                            BatchedReadRoute::Inline
                        );
                        assert_eq!(
                            batched_read_route(POINT_READ_KEYS + 1),
                            BatchedReadRoute::Inline
                        );
                    }
                })
                .join()
                .unwrap();
        });
    }

    /// When runtime `io_uring` is disabled (e.g. seccomp-blocked container), unregistered callers
    /// SHALL read flushed SST blocks inline through `multi_get`, `multi_get_pinned_with`, and
    /// `warm_multi_get` without bouncing through `batched_reads::POOL`, returning exact values.
    #[cfg(feature = "rocksdb-io-uring")]
    #[test]
    fn blocked_seccomp_fallback_reads_flushed_sst_blocks_inline_without_pool() {
        use batched_reads::{IoUringActiveOverrideGuard, ObserveRouteGuard, ObservedRoute};

        let _serial = RING_COUNT.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        // Give each API (`multi_get`, `multi_get_pinned_with`, `warm_multi_get`) its own distinct
        // 4-key cold SST block range so earlier reads never warm blocks for later calls.
        let keys: Vec<[u8; 8]> = (0u64..12).map(u64::to_be_bytes).collect();
        let values: Vec<Vec<u8>> = (0u64..12)
            .map(|i| vec![(i as u8).wrapping_add(0x31); 20 * 1024])
            .collect();
        {
            let backend = RocksDBBackend::open(dir.path(), 8 * 1024 * 1024).unwrap();
            let mut tx = backend.begin_write().unwrap();
            for (k, v) in keys.iter().zip(&values) {
                tx.put(STORAGE_FLATKEYVALUE, k, v).unwrap();
            }
            tx.commit().unwrap();
            backend.flush().unwrap();
        }
        let backend = RocksDBBackend::open(dir.path(), 8 * 1024 * 1024).unwrap();
        let range_refs = |r: std::ops::Range<usize>| -> Vec<&[u8]> {
            keys[r].iter().map(|k| k.as_slice()).collect()
        };

        let _disabled = IoUringActiveOverrideGuard::enter(false);

        {
            let refs = range_refs(0..4);
            let _observe = ObserveRouteGuard::enter();
            let got = backend
                .begin_read()
                .unwrap()
                .multi_get(STORAGE_FLATKEYVALUE, &refs);
            assert_eq!(
                batched_reads::take_observed_route(),
                Some(ObservedRoute::Inline(ReadLane::Foreground))
            );
            for (res, expected) in got.into_iter().zip(&values[0..4]) {
                assert_eq!(res.unwrap().as_deref(), Some(expected.as_slice()));
            }
        }

        {
            let refs = range_refs(4..8);
            let _observe = ObserveRouteGuard::enter();
            let mut seen = vec![false; 4];
            backend.begin_read().unwrap().multi_get_pinned_with(
                STORAGE_FLATKEYVALUE,
                &refs,
                &mut |idx, res| {
                    assert!(!std::mem::replace(&mut seen[idx], true));
                    assert_eq!(res.unwrap(), Some(values[4 + idx].as_slice()));
                },
            );
            assert!(seen.into_iter().all(|s| s));
            assert_eq!(
                batched_reads::take_observed_route(),
                Some(ObservedRoute::Inline(ReadLane::Foreground))
            );
        }

        {
            let refs = range_refs(8..12);
            let _observe = ObserveRouteGuard::enter();
            let hits = backend
                .begin_read()
                .unwrap()
                .warm_multi_get(STORAGE_FLATKEYVALUE, &refs);
            assert_eq!(hits, 4);
            assert_eq!(
                batched_reads::take_observed_route(),
                Some(ObservedRoute::Inline(ReadLane::Speculative))
            );
        }
    }

    /// `ETHREX_ROCKSDB_LOW_COMPACTION_PRIORITY` defaults to `true` and parses standard bool forms.
    #[test]
    fn low_compaction_priority_env_parser_handles_defaults_and_overrides() {
        assert!(parse_low_compaction_priority(None));
        for truthy in ["1", "true", "TRUE", " yes ", "on"] {
            assert!(parse_low_compaction_priority(Some(truthy)), "{truthy}");
        }
        for falsy in ["0", "false", "FALSE", " no ", "off"] {
            assert!(!parse_low_compaction_priority(Some(falsy)), "{falsy}");
        }
        assert!(parse_low_compaction_priority(Some("maybe")));
    }

    /// Background compaction (`rocksdb:low`) threads run at low CPU priority (`nice +19`) by
    /// default while background memtable-flush (`rocksdb:high`) threads keep the caller's normal
    /// CPU priority, and setting `ETHREX_ROCKSDB_LOW_COMPACTION_PRIORITY=0` keeps both pools at
    /// normal priority.
    ///
    /// Runs both modes in isolated child processes so RocksDB's process-wide default `Env`
    /// singleton cannot leak state across modes or parallel tests, and so an outer environment
    /// setting of `ETHREX_ROCKSDB_LOW_COMPACTION_PRIORITY` cannot break the test.
    ///
    /// On glibc Linux, RocksDB names its thread pools `rocksdb:low` and `rocksdb:high` via
    /// `pthread_setname_np` (`util/threadpool_imp.cc`), letting us inspect CPU `nice` directly
    /// through `/proc` without raw syscalls (`IOPRIO_CLASS_IDLE` has no `/proc` readback).
    #[test]
    fn background_compaction_pool_runs_at_low_priority_while_flush_pool_stays_normal() {
        const CHILD_MODE_ENV: &str = "ETHREX_TEST_ROCKSDB_LOW_PRIO_CHILD";

        let Some(mode) = std::env::var(CHILD_MODE_ENV).ok() else {
            let exe = std::env::current_exe().unwrap();
            for (mode, env_val) in [("enabled", "1"), ("disabled", "0")] {
                let output = std::process::Command::new(&exe)
                    .args([
                        "--exact",
                        "backend::rocksdb::tests::background_compaction_pool_runs_at_low_priority_while_flush_pool_stays_normal",
                        "--nocapture",
                    ])
                    .env(CHILD_MODE_ENV, mode)
                    .env("ETHREX_ROCKSDB_LOW_COMPACTION_PRIORITY", env_val)
                    .output()
                    .unwrap();
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    output.status.success(),
                    "child process ({mode}) failed:\nstdout:\n{stdout}\nstderr:\n{stderr}",
                );
                let marker = format!("ROCKSDB_LOW_PRIO_CHILD_OK:{mode}");
                assert!(
                    stdout.contains(&marker),
                    "child process ({mode}) did not execute test body (missing {marker}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                );
            }
            return;
        };

        let expect_low_demoted = match mode.as_str() {
            "enabled" => true,
            "disabled" => false,
            other => panic!("unexpected {CHILD_MODE_ENV}={other}"),
        };

        let dir = tempfile::tempdir().unwrap();
        let backend = RocksDBBackend::open(dir.path(), TEST_ROCKSDB_BLOCK_CACHE_SIZE).unwrap();

        let key = [0x5au8; 64];
        let val = b"compaction-priority-check".to_vec();
        let mut tx = backend.begin_write().unwrap();
        tx.put(STORAGE_FLATKEYVALUE, &key, &val).unwrap();
        tx.commit().unwrap();

        let cf = backend.db.raw_db().cf_handle(STORAGE_FLATKEYVALUE).unwrap();
        // Flush uses `Env::HIGH` (`rocksdb:high`), compaction uses `Env::LOW` (`rocksdb:low`).
        backend.db.flush_cf(&cf).unwrap();
        backend
            .db
            .raw_db()
            .compact_range_cf(&cf, None::<&[u8]>, None::<&[u8]>);

        assert_eq!(
            backend
                .begin_read()
                .unwrap()
                .get(STORAGE_FLATKEYVALUE, &key)
                .unwrap(),
            Some(val)
        );

        #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
        let _ = expect_low_demoted;

        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        {
            fn parse_proc_stat_nice(stat: &str) -> Option<i32> {
                // Fields after `") "` start at field 3 (`state`); field 19 (`nice`) is index 16.
                stat.rsplit_once(") ")?
                    .1
                    .split_whitespace()
                    .nth(16)?
                    .parse()
                    .ok()
            }

            let caller_nice = std::fs::read_to_string("/proc/thread-self/stat")
                .or_else(|_| std::fs::read_to_string("/proc/self/stat"))
                .ok()
                .and_then(|s| parse_proc_stat_nice(&s));
            let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
                return;
            };

            let mut low_nices = Vec::new();
            let mut high_nices = Vec::new();
            for entry in tasks.flatten() {
                let path = entry.path();
                let Ok(comm) = std::fs::read_to_string(path.join("comm")) else {
                    continue;
                };
                let Ok(stat) = std::fs::read_to_string(path.join("stat")) else {
                    continue;
                };
                let Some(nice) = parse_proc_stat_nice(&stat) else {
                    continue;
                };
                match comm.trim() {
                    "rocksdb:low" => low_nices.push(nice),
                    "rocksdb:high" => high_nices.push(nice),
                    _ => {}
                }
            }

            assert!(
                !low_nices.is_empty(),
                "expected at least one `rocksdb:low` compaction thread after compact_range_cf"
            );
            assert!(
                !high_nices.is_empty(),
                "expected at least one `rocksdb:high` flush thread after flush_cf"
            );

            if let Some(caller_nice) = caller_nice.filter(|&n| n < 19) {
                assert!(
                    high_nices.iter().all(|&n| n == caller_nice),
                    "expected `rocksdb:high` flush threads to keep normal nice ({caller_nice}), got {high_nices:?}"
                );
                if expect_low_demoted {
                    // `ThreadPoolImpl::BGThread` applies `SetCpuPriority(0, kLow)` lazily on each
                    // worker's first queued job, so after a single compaction at least one
                    // `rocksdb:low` thread has lowered its nice value to 19 (remaining idle
                    // threads lower theirs upon waking for their first job).
                    assert!(
                        low_nices.contains(&19),
                        "expected at least one `rocksdb:low` compaction thread at nice 19, got {low_nices:?}"
                    );
                } else {
                    assert!(
                        low_nices.iter().all(|&n| n == caller_nice),
                        "expected `rocksdb:low` compaction threads to keep normal nice ({caller_nice}) when disabled, got {low_nices:?}"
                    );
                }
            }
        }

        println!("ROCKSDB_LOW_PRIO_CHILD_OK:{mode}");
    }

    /// `ETHREX_ROCKSDB_RIBBON_FILTER` defaults to `true` and parses standard bool forms.
    #[test]
    fn ribbon_filter_env_parser_handles_defaults_and_overrides() {
        assert!(parse_ribbon_filter(None));
        for truthy in ["1", "true", "TRUE", " yes ", "on"] {
            assert!(parse_ribbon_filter(Some(truthy)), "{truthy}");
        }
        for falsy in ["0", "false", "FALSE", " no ", "off"] {
            assert!(!parse_ribbon_filter(Some(falsy)), "{falsy}");
        }
        assert!(parse_ribbon_filter(Some("maybe")));
    }

    /// Account/storage trie and flat-KV CFs use hybrid Ribbon filters on the bottommost level L6
    /// (Bloom on L0–L5, Standard128 Ribbon on L6) with `optimize_filters_for_memory=true` by
    /// default, while `ETHREX_ROCKSDB_RIBBON_FILTER=0` falls back to plain Bloom on all levels.
    ///
    /// Verifies physical on-disk SST filter trailers (`0xff` = FastLocalBloom on legacy/L0/opt-out,
    /// `0xfe` = Standard128Ribbon on L6), mixed Bloom + Ribbon SST reads, `open_read_only`, and
    /// rollback to an independent Bloom-only RocksDB opener that actively prunes in-range misses
    /// via the Ribbon filter (`rocksdb.bloom.filter.useful`).
    #[test]
    fn state_and_trie_cfs_use_hybrid_ribbon_filter_with_mixed_sst_and_bloom_rollback() {
        const CHILD_MODE_ENV: &str = "ETHREX_TEST_ROCKSDB_RIBBON_CHILD";
        const BLOOM_TRAILER_MARKER: u8 = 0xff; // char{-1}: FastLocalBloom
        const RIBBON_TRAILER_MARKER: u8 = 0xfe; // char{-2}: Standard128Ribbon

        let Some(mode) = std::env::var(CHILD_MODE_ENV).ok() else {
            let exe = std::env::current_exe().unwrap();
            for (mode, env_val) in [("enabled", "1"), ("disabled", "0")] {
                let output = std::process::Command::new(&exe)
                    .args([
                        "--exact",
                        "backend::rocksdb::tests::state_and_trie_cfs_use_hybrid_ribbon_filter_with_mixed_sst_and_bloom_rollback",
                        "--nocapture",
                    ])
                    .env(CHILD_MODE_ENV, mode)
                    .env("ETHREX_ROCKSDB_RIBBON_FILTER", env_val)
                    .output()
                    .unwrap();
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    output.status.success(),
                    "child process ({mode}) failed:\nstdout:\n{stdout}\nstderr:\n{stderr}",
                );
                let marker = format!("ROCKSDB_RIBBON_CHILD_OK:{mode}");
                assert!(
                    stdout.contains(&marker),
                    "child process ({mode}) did not execute test body (missing {marker}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                );
            }
            return;
        };

        let expect_ribbon = match mode.as_str() {
            "enabled" => true,
            "disabled" => false,
            other => panic!("unexpected {CHILD_MODE_ENV}={other}"),
        };

        /// Reads the physical `(filter_size, filter_type_marker)` from an uncompressed SST's
        /// `fullfilter.rocksdb.BuiltinBloomFilter` block (`0xff` = FastLocalBloom, `0xfe` =
        /// Standard128Ribbon).
        fn read_sst_filter_marker(sst: &[u8]) -> (usize, u8) {
            let metaindex = read_sst_metaindex(sst);
            let filter_handle = metaindex
                .get(b"fullfilter.rocksdb.BuiltinBloomFilter".as_slice())
                .expect("missing fullfilter.rocksdb.BuiltinBloomFilter in SST metaindex");
            let mut hpos = 0usize;
            let filter_offset = read_varint64(filter_handle, &mut hpos) as usize;
            let filter_size = read_varint64(filter_handle, &mut hpos) as usize;
            assert!(filter_size > 5, "filter block too short: {filter_size}");
            (filter_size, sst[filter_offset + filter_size - 5])
        }

        let sst_files = |dir_path: &Path| -> std::collections::BTreeSet<std::path::PathBuf> {
            std::fs::read_dir(dir_path)
                .unwrap()
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "sst"))
                .collect()
        };

        let make_key = |prefix: u8, i: u32| -> [u8; 64] {
            let mut key = [prefix; 64];
            key[60..64].copy_from_slice(&i.to_be_bytes());
            key
        };

        let open_bloom_only_db = |path: &Path,
                                  enable_stats: bool|
         -> (DBWithThreadMode<MultiThreaded>, Options) {
            let mut opts = Options::default();
            opts.create_if_missing(true);
            opts.create_missing_column_families(true);
            if enable_stats {
                opts.enable_statistics();
            }
            let existing = DBWithThreadMode::<MultiThreaded>::list_cf(&opts, path)
                .unwrap_or_else(|_| vec!["default".to_string()]);
            let mut cf_names: HashSet<String> = existing.into_iter().collect();
            cf_names.extend(TABLES.iter().map(|t| (*t).to_string()));
            let descriptors: Vec<ColumnFamilyDescriptor> = cf_names
                .into_iter()
                .map(|name| {
                    let mut cf_opts = Options::default();
                    cf_opts.set_compression_type(rocksdb::DBCompressionType::None);
                    if name == TRANSACTION_LOCATIONS {
                        cf_opts.set_merge_operator_associative(
                            "tx_locations_merge",
                            tx_locations_merge_op,
                        );
                    }
                    let mut block_opts = BlockBasedOptions::default();
                    block_opts.set_bloom_filter(10.0, false);
                    cf_opts.set_block_based_table_factory(&block_opts);
                    ColumnFamilyDescriptor::new(name, cf_opts)
                })
                .collect();
            let db =
                DBWithThreadMode::<MultiThreaded>::open_cf_descriptors(&opts, path, descriptors)
                    .unwrap();
            (db, opts)
        };

        let dir = tempfile::tempdir().unwrap();
        let legacy_count = 512u32;
        let new_count = 512u32;

        // 1. Seed a legacy Bloom-only DB with an L6 SST in STORAGE_FLATKEYVALUE (keys 0x10..).
        {
            let (raw, _opts) = open_bloom_only_db(dir.path(), false);
            let cf = raw.cf_handle(STORAGE_FLATKEYVALUE).unwrap();
            for i in 0..legacy_count {
                raw.put_cf(&cf, make_key(0x10, i * 2), format!("legacy-{i}").as_bytes())
                    .unwrap();
            }
            raw.flush_cf(&cf).unwrap();
            raw.compact_range_cf(&cf, None::<&[u8]>, None::<&[u8]>);
        }
        let legacy_ssts = sst_files(dir.path());
        assert_eq!(legacy_ssts.len(), 1);
        let legacy_bytes = std::fs::read(legacy_ssts.iter().next().unwrap()).unwrap();
        let (legacy_bloom_size, legacy_marker) = read_sst_filter_marker(&legacy_bytes);
        assert_eq!(
            legacy_marker, BLOOM_TRAILER_MARKER,
            "legacy Bloom SST must carry FastLocalBloom trailer (0xff)"
        );

        // 2. Reopen with RocksDBBackend::open: verify legacy Bloom SST reads cleanly, flush new
        //    even-numbered keys (0x80.., leaving odd keys as in-range gaps) to L0 (Bloom even
        //    when hybrid Ribbon is enabled because bloom_before_level=6), then compact only the
        //    new key range to bottommost level L6 to keep BOTH legacy Bloom and new L6 SSTs live
        //    side-by-side.
        let new_compacted_sst: std::path::PathBuf;
        {
            let backend = RocksDBBackend::open(dir.path(), TEST_ROCKSDB_BLOCK_CACHE_SIZE).unwrap();

            // Mixed-mode read of untouched legacy Bloom SST.
            let view = backend.begin_read().unwrap();
            for i in [0u32, 17, 255, legacy_count - 1] {
                assert_eq!(
                    view.get(STORAGE_FLATKEYVALUE, &make_key(0x10, i * 2))
                        .unwrap(),
                    Some(format!("legacy-{i}").into_bytes())
                );
            }
            assert_eq!(
                view.get(STORAGE_FLATKEYVALUE, &make_key(0x10, 3)).unwrap(),
                None
            );

            // Write disjoint even keys (0x80.., leaving odd keys as in-range absent gaps) across
            // two overlapping L0 flushes so compaction must physically rewrite them into an L6 SST
            // (preventing a trivial move of the L0 file), while leaving the legacy 0x10.. Bloom
            // SST untouched in the same CF.
            let mut tx = backend.begin_write().unwrap();
            for i in (0..new_count).step_by(2) {
                tx.put(
                    STORAGE_FLATKEYVALUE,
                    &make_key(0x80, i * 2),
                    format!("new-{i}").as_bytes(),
                )
                .unwrap();
            }
            tx.commit().unwrap();

            let ssts_before_flush = sst_files(dir.path());
            let cf = backend.db.raw_db().cf_handle(STORAGE_FLATKEYVALUE).unwrap();
            backend.db.flush_cf(&cf).unwrap();
            let ssts_after_first_flush = sst_files(dir.path());
            let l0_ssts: Vec<_> = ssts_after_first_flush
                .difference(&ssts_before_flush)
                .collect();
            assert_eq!(l0_ssts.len(), 1, "expected one flushed L0 SST");
            let (_, l0_marker) = read_sst_filter_marker(&std::fs::read(l0_ssts[0]).unwrap());
            assert_eq!(
                l0_marker, BLOOM_TRAILER_MARKER,
                "L0 flush must keep FastLocalBloom (bloom_before_level=6)"
            );

            // Disable automatic L0 compaction while this fixture creates a second L0 flush and
            // then manually compacts only the 0x80.. range to L6 (avoiding a race against
            // `level0_file_num_compaction_trigger = 2`).
            backend
                .db
                .raw_db()
                .set_options_cf(&cf, &[("disable_auto_compactions", "true")])
                .unwrap();

            let mut tx2 = backend.begin_write().unwrap();
            for i in (1..new_count).step_by(2) {
                tx2.put(
                    STORAGE_FLATKEYVALUE,
                    &make_key(0x80, i * 2),
                    format!("new-{i}").as_bytes(),
                )
                .unwrap();
            }
            tx2.commit().unwrap();
            backend.db.flush_cf(&cf).unwrap();
            let ssts_after_flush = sst_files(dir.path());

            // Compact only the 0x80.. range to L6 (bottommost), leaving the 0x10.. legacy Bloom
            // SST intact in the same CF for true mixed Bloom + Ribbon reads.
            let range_start = make_key(0x80, 0);
            let range_end = [0x81u8; 64];
            backend.db.raw_db().compact_range_cf(
                &cf,
                Some(range_start.as_slice()),
                Some(range_end.as_slice()),
            );

            let ssts_after_compact = sst_files(dir.path());
            let new_l6: Vec<_> = ssts_after_compact.difference(&ssts_after_flush).collect();
            assert_eq!(new_l6.len(), 1, "expected one compacted bottommost SST");
            new_compacted_sst = new_l6[0].clone();

            let (new_filter_size, new_marker) =
                read_sst_filter_marker(&std::fs::read(&new_compacted_sst).unwrap());
            if expect_ribbon {
                assert_eq!(
                    new_marker, RIBBON_TRAILER_MARKER,
                    "L6 compacted SST must carry Standard128Ribbon trailer (0xfe)"
                );
                assert!(
                    new_filter_size < legacy_bloom_size,
                    "Ribbon filter ({new_filter_size} B) should be smaller than equal-count Bloom ({legacy_bloom_size} B)"
                );
            } else {
                assert_eq!(
                    new_marker, BLOOM_TRAILER_MARKER,
                    "ETHREX_ROCKSDB_RIBBON_FILTER=0 must keep FastLocalBloom trailer (0xff)"
                );
            }

            // Mixed reads across BOTH legacy Bloom SST (0x10..) and new L6 SST (0x80..).
            for i in [0u32, 123, legacy_count - 1] {
                assert_eq!(
                    view.get(STORAGE_FLATKEYVALUE, &make_key(0x10, i * 2))
                        .unwrap(),
                    Some(format!("legacy-{i}").into_bytes())
                );
                assert_eq!(
                    view.get(STORAGE_FLATKEYVALUE, &make_key(0x80, i * 2))
                        .unwrap(),
                    Some(format!("new-{i}").into_bytes())
                );
            }
            assert_eq!(
                view.get(STORAGE_FLATKEYVALUE, &make_key(0x80, 7)).unwrap(),
                None
            );
        }

        // Verify OPTIONS-* records expected C-API wrapper policy name (`ribbonfilter` or
        // `bloomfilter`) on all 4 state/trie CFs and keeps TRANSACTION_LOCATIONS / BODIES
        // unfiltered.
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
        let expected_policy = if expect_ribbon {
            "filter_policy=ribbonfilter"
        } else {
            "filter_policy=bloomfilter"
        };
        for cf in [
            ACCOUNT_TRIE_NODES,
            STORAGE_TRIE_NODES,
            ACCOUNT_FLATKEYVALUE,
            STORAGE_FLATKEYVALUE,
        ] {
            let header = format!("[TableOptions/BlockBasedTable \"{cf}\"]");
            let section = options
                .split(&header)
                .nth(1)
                .and_then(|rest| rest.split("\n[").next())
                .unwrap_or_else(|| panic!("missing {header} in OPTIONS:\n{options}"));
            assert!(
                section.lines().any(|line| line.trim() == expected_policy),
                "expected `{expected_policy}` in {header}:\n{section}"
            );
            if expect_ribbon {
                assert!(
                    section
                        .lines()
                        .any(|line| line.trim() == "optimize_filters_for_memory=true"),
                    "expected optimize_filters_for_memory=true in {header}:\n{section}"
                );
            }
        }
        for cf in [TRANSACTION_LOCATIONS, BODIES] {
            let header = format!("[TableOptions/BlockBasedTable \"{cf}\"]");
            let section = options
                .split(&header)
                .nth(1)
                .and_then(|rest| rest.split("\n[").next())
                .unwrap_or_else(|| panic!("missing {header} in OPTIONS:\n{options}"));
            assert!(
                section
                    .lines()
                    .any(|line| line.trim() == "filter_policy=nullptr"),
                "expected `{cf}` to stay unfiltered:\n{section}"
            );
        }

        // 3. Read-only reopen (no filter_policy configured) must read both Bloom and Ribbon SSTs.
        {
            let ro = RocksDBBackend::open_read_only(dir.path()).unwrap();
            let ro_view = ro.begin_read().unwrap();
            for i in [0u32, 200, legacy_count - 1] {
                assert_eq!(
                    ro_view
                        .get(STORAGE_FLATKEYVALUE, &make_key(0x10, i * 2))
                        .unwrap(),
                    Some(format!("legacy-{i}").into_bytes())
                );
                assert_eq!(
                    ro_view
                        .get(STORAGE_FLATKEYVALUE, &make_key(0x80, i * 2))
                        .unwrap(),
                    Some(format!("new-{i}").into_bytes())
                );
            }
            assert_eq!(
                ro_view
                    .get(STORAGE_FLATKEYVALUE, &make_key(0x80, 9))
                    .unwrap(),
                None
            );
        }

        // 4. Downgrade/rollback check: an independent Bloom-only RocksDB opener must read BOTH
        //    the legacy Bloom SST and the new Ribbon L6 SST cleanly AND actively prune in-range
        //    misses using the on-disk Ribbon filter (verified via `rocksdb.bloom.filter.useful`).
        {
            let (raw, raw_opts) = open_bloom_only_db(dir.path(), true);
            let cf = raw.cf_handle(STORAGE_FLATKEYVALUE).unwrap();
            for i in [0u32, 200, legacy_count - 1] {
                assert_eq!(
                    raw.get_cf(&cf, make_key(0x10, i * 2)).unwrap(),
                    Some(format!("legacy-{i}").into_bytes())
                );
                assert_eq!(
                    raw.get_cf(&cf, make_key(0x80, i * 2)).unwrap(),
                    Some(format!("new-{i}").into_bytes())
                );
            }
            // Query 256 in-range odd gap keys strictly inside [0x80..0, 0x80..(2*(new_count-1))]
            // so RocksDB cannot rule out the Ribbon SST by file bounds and must query its filter.
            for i in 0..256u32 {
                assert_eq!(raw.get_cf(&cf, make_key(0x80, i * 2 + 1)).unwrap(), None);
            }
            let stats = raw_opts.get_statistics().expect("statistics enabled");
            let filter_useful = parse_stats_ticker(&stats, "rocksdb.bloom.filter.useful");
            assert!(
                filter_useful >= 240,
                "expected Bloom-only rollback opener to actively prune in-range misses via Ribbon filter (>= 240/256), got {filter_useful}"
            );
        }

        println!("ROCKSDB_RIBBON_CHILD_OK:{mode}");
    }

    /// Decodes a RocksDB varint64 from `buf[*pos..]`.
    fn read_varint64(buf: &[u8], pos: &mut usize) -> u64 {
        let mut result = 0u64;
        let mut shift = 0u32;
        loop {
            let b = buf[*pos];
            *pos += 1;
            result |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return result;
            }
            shift += 7;
            assert!(shift < 64, "malformed varint64");
        }
    }

    /// Decodes key-value entries from an uncompressed RocksDB BlockBasedTable block
    /// (metaindex or properties block).
    fn decode_uncompressed_block(block: &[u8]) -> std::collections::BTreeMap<Vec<u8>, Vec<u8>> {
        let num_restarts =
            u32::from_le_bytes(block[block.len() - 4..].try_into().unwrap()) as usize;
        let entries_end = block.len() - 4 - 4 * num_restarts;
        let mut pos = 0usize;
        let mut key = Vec::new();
        let mut map = std::collections::BTreeMap::new();
        while pos < entries_end {
            let shared = read_varint64(block, &mut pos) as usize;
            let non_shared = read_varint64(block, &mut pos) as usize;
            let val_len = read_varint64(block, &mut pos) as usize;
            key.truncate(shared);
            key.extend_from_slice(&block[pos..pos + non_shared]);
            pos += non_shared;
            let val = block[pos..pos + val_len].to_vec();
            pos += val_len;
            map.insert(key.clone(), val);
        }
        map
    }

    /// Reads the metaindex block from a BlockBasedTable SST (format_version >= 1).
    fn read_sst_metaindex(sst: &[u8]) -> std::collections::BTreeMap<Vec<u8>, Vec<u8>> {
        const FOOTER_SIZE: usize = 53;
        const BLOCK_TRAILER_SIZE: usize = 5;
        const BLOCK_BASED_TABLE_MAGIC: u64 = 0x88e2_41b7_85f4_cff7;
        let footer = &sst[sst.len() - FOOTER_SIZE..];
        assert_eq!(
            u64::from_le_bytes(footer[45..53].try_into().unwrap()),
            BLOCK_BASED_TABLE_MAGIC,
            "expected BlockBasedTable SST magic number"
        );
        let format_version = u32::from_le_bytes(footer[41..45].try_into().unwrap());
        let (meta_offset, meta_size) = if format_version >= 6 {
            let size = u32::from_le_bytes(footer[13..17].try_into().unwrap()) as usize;
            let offset = sst.len() - FOOTER_SIZE - BLOCK_TRAILER_SIZE - size;
            (offset, size)
        } else {
            let mut pos = 1usize;
            let offset = read_varint64(footer, &mut pos) as usize;
            let size = read_varint64(footer, &mut pos) as usize;
            (offset, size)
        };
        decode_uncompressed_block(&sst[meta_offset..meta_offset + meta_size])
    }

    #[test]
    fn db_stats_reports_real_sst_file_counts_across_flushed_cfs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend = RocksDBBackend::open(dir.path(), 16 * 1024 * 1024).expect("open rocksdb");

        // Write and flush keys into two distinct CFs (multiple flushes to create >1 SST).
        for &(table, prefix) in &[(HEADERS, b"hdr"), (STORAGE_FLATKEYVALUE, b"sto")] {
            let cf = backend.db.cf_handle_fast(table).expect("cf handle");
            for batch in 0..2u8 {
                let mut wb = backend.begin_write().expect("begin_write");
                for i in 0..8u8 {
                    let mut k = [0u8; 32];
                    k[..3].copy_from_slice(prefix);
                    k[30] = batch;
                    k[31] = i;
                    wb.put_batch(table, vec![(k.to_vec(), vec![batch; 64])])
                        .expect("put_batch");
                }
                wb.commit().expect("commit");
                backend.db.flush_cf(cf.as_cf()).expect("flush_cf");
            }
        }

        let stats = backend.db_stats().expect("db_stats");
        for table in [HEADERS, STORAGE_FLATKEYVALUE] {
            let cf_stat = stats
                .cfs
                .iter()
                .find(|c| c.name == table)
                .expect("cf present in stats");
            let cf = backend.db.cf_handle_fast(table).expect("cf handle");
            let expected: u64 = (0..ROCKSDB_NUM_LEVELS)
                .map(|lvl| {
                    backend
                        .db
                        .property_value_cf(cf.as_cf(), &format!("rocksdb.num-files-at-level{lvl}"))
                        .expect("property_value_cf")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0)
                })
                .sum();
            assert!(
                expected >= 1,
                "expected at least 1 flushed SST in {table}, got {expected}"
            );
            assert_eq!(
                cf_stat.num_files, expected,
                "db_stats().num_files for {table} must match per-level string property sum"
            );
        }
    }

    #[test]
    fn parse_hyper_clock_entry_charge_defaults_and_bounds() {
        const KIB: usize = 1024;
        const MIB: usize = 1024 * KIB;
        const GIB: usize = 1024 * MIB;

        // Default 8 KiB across test (8/16 MiB) and production (512 MiB, 10 GiB, 12 GiB) caches.
        for cap in [8 * MIB, 16 * MIB, 512 * MIB, 10 * GIB, 12 * GIB] {
            assert_eq!(
                parse_hyper_clock_entry_charge(None, cap),
                DEFAULT_HYPER_CLOCK_ESTIMATED_ENTRY_CHARGE,
                "expected 8 KiB fixed table for capacity {cap}"
            );
            assert_eq!(
                parse_hyper_clock_entry_charge(Some("0"), cap),
                0,
                "expected 0 opt-out to select AutoHyperClockTable for capacity {cap}"
            );
            assert_eq!(parse_hyper_clock_entry_charge(Some(" 0 "), cap), 0);
        }

        // Tiny positive caches fall back to AutoHyperClockTable (0).
        for cap in [1, 64, 16 * KIB - 1, 16 * KIB, MIB - 1] {
            assert_eq!(
                parse_hyper_clock_entry_charge(None, cap),
                0,
                "tiny capacity {cap} must fall back to AutoHyperClockTable"
            );
            assert_eq!(
                parse_hyper_clock_entry_charge(Some("8192"), cap),
                0,
                "tiny capacity {cap} must fall back to AutoHyperClockTable even with override"
            );
        }
        assert_eq!(
            parse_hyper_clock_entry_charge(None, MIB),
            DEFAULT_HYPER_CLOCK_ESTIMATED_ENTRY_CHARGE
        );

        // Exact inclusive override bounds: 4 KiB..=64 KiB.
        assert_eq!(
            parse_hyper_clock_entry_charge(Some("4096"), 10 * GIB),
            4 * KIB
        );
        assert_eq!(
            parse_hyper_clock_entry_charge(Some("16384"), 10 * GIB),
            16 * KIB
        );
        assert_eq!(
            parse_hyper_clock_entry_charge(Some(" 8192 "), 512 * MIB),
            8 * KIB
        );
        assert_eq!(
            parse_hyper_clock_entry_charge(Some("65536"), 12 * GIB),
            64 * KIB
        );

        // Unparseable or out-of-range (< 4 KiB or > 64 KiB) overrides fall back to default (8 KiB).
        for bad in [
            "abc",
            "-1",
            "",
            "1",
            "1024",
            "4095",
            "65537",
            "1048576",
            &usize::MAX.to_string(),
        ] {
            assert_eq!(
                parse_hyper_clock_entry_charge(Some(bad), 10 * GIB),
                DEFAULT_HYPER_CLOCK_ESTIMATED_ENTRY_CHARGE,
                "invalid/out-of-range override {bad:?} should fall back to default"
            );
        }

        // Exact per-shard 64-entry guard boundary: at 4 MiB - 1 (1 shard), 64 KiB * 64 = 4 MiB
        // exceeds per_shard_capacity -> falls back to Auto (0); at 4 MiB exact -> accepted.
        assert_eq!(
            parse_hyper_clock_entry_charge(Some("65536"), 4 * MIB - 1),
            0
        );
        assert_eq!(
            parse_hyper_clock_entry_charge(Some("65536"), 4 * MIB),
            64 * KIB
        );

        // Odd-capacity shard transitions: 64 MiB - 1 has 1 shard (64 MiB - 1/shard),
        // 64 MiB has 2 shards (32 MiB/shard), 512 MiB + 1009 has 16 shards (ceil division).
        for cap in [64 * MIB - 1, 64 * MIB, 512 * MIB + 1009] {
            assert_eq!(
                parse_hyper_clock_entry_charge(Some("65536"), cap),
                64 * KIB,
                "expected 64 KiB override accepted at shard transition capacity {cap}"
            );
        }
    }

    #[test]
    fn open_rejects_zero_and_overflowing_block_cache_size() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err_zero = RocksDBBackend::open(dir.path(), 0)
            .expect_err("block_cache_size == 0 must return Err instead of crashing C++");
        assert!(
            err_zero.to_string().contains("must be greater than 0"),
            "unexpected error for zero block_cache_size: {err_zero}"
        );

        for invalid in [MAX_VALID_ROCKSDB_BLOCK_CACHE_SIZE + 1, usize::MAX] {
            let err_huge = RocksDBBackend::open(dir.path(), invalid)
                .expect_err("oversized block_cache_size must be rejected before FFI");
            assert!(
                err_huge
                    .to_string()
                    .contains("exceeds maximum supported size"),
                "unexpected error for block_cache_size={invalid}: {err_huge}"
            );
        }
    }

    #[test]
    fn open_handles_tiny_test_and_production_block_cache_sizes() {
        // Exercise tiny positive capacities (Auto fallback), test sizes (8/16 MiB Fixed),
        // and the 512 MiB production floor (Fixed with 9 MiB upfront metadata across the hot
        // and cold caches).
        for cap in [
            1,
            16 * 1024 - 1,
            16 * 1024,
            8 * 1024 * 1024,
            16 * 1024 * 1024,
            crate::store::MIN_ROCKSDB_BLOCK_CACHE_SIZE_BYTES,
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let backend = RocksDBBackend::open(dir.path(), cap)
                .unwrap_or_else(|e| panic!("open with block_cache_size={cap} failed: {e}"));

            let initial_stats = backend.db_stats().expect("initial db_stats");
            if cap == crate::store::MIN_ROCKSDB_BLOCK_CACHE_SIZE_BYTES {
                // 512 MiB = 448 MiB hot (8 shards × 16,384 slots × 64 B = 8 MiB) + 64 MiB cold
                // (2 shards × 8,192 slots × 64 B = 1 MiB) = exactly 9 MiB upfront Fixed metadata.
                assert_eq!(
                    initial_stats.block_cache_usage_bytes,
                    9 * 1024 * 1024,
                    "expected 9 MiB FixedHyperClockTable upfront metadata at 512 MiB"
                );
            }

            // Write and flush across both 4 KiB (`ACCOUNT_CODES`) and 8 KiB (`ACCOUNT_TRIE_NODES`)
            // CFs, then read back twice to exercise block cache admission and lookup.
            let mut wb = backend.begin_write().expect("begin_write");
            wb.put_batch(ACCOUNT_CODES, vec![(vec![0x11; 32], vec![0xaa; 512])])
                .expect("put code");
            wb.put_batch(ACCOUNT_TRIE_NODES, vec![(vec![0x22; 16], vec![0xbb; 1024])])
                .expect("put trie");
            wb.commit().expect("commit");

            for table in [ACCOUNT_CODES, ACCOUNT_TRIE_NODES] {
                let cf = backend.db.cf_handle_fast(table).expect("cf");
                backend.db.flush_cf(cf.as_cf()).expect("flush_cf");
            }

            let view = backend.begin_read().expect("begin_read");
            for _ in 0..2 {
                assert_eq!(
                    view.get(ACCOUNT_CODES, &[0x11; 32]).expect("get code"),
                    Some(vec![0xaa; 512])
                );
                assert_eq!(
                    view.get(ACCOUNT_TRIE_NODES, &[0x22; 16]).expect("get trie"),
                    Some(vec![0xbb; 1024])
                );
            }

            let stats = backend.db_stats().expect("db_stats");
            if cap >= MIN_FIXED_HYPER_CLOCK_CACHE_SIZE {
                assert!(
                    stats.block_cache_usage_bytes > initial_stats.block_cache_usage_bytes
                        && stats.block_cache_usage_bytes <= cap as u64,
                    "expected cached block admission to grow usage above initial {} for cap={cap}, got {}",
                    initial_stats.block_cache_usage_bytes,
                    stats.block_cache_usage_bytes
                );
            }

            // Reopen read-only and verify both CFs remain readable.
            drop(view);
            drop(backend);
            let ro = RocksDBBackend::open_read_only(dir.path()).expect("open_read_only");
            let ro_view = ro.begin_read().expect("ro begin_read");
            assert_eq!(
                ro_view
                    .get(ACCOUNT_CODES, &[0x11; 32])
                    .expect("ro get code"),
                Some(vec![0xaa; 512])
            );
            assert_eq!(
                ro_view
                    .get(ACCOUNT_TRIE_NODES, &[0x22; 16])
                    .expect("ro get trie"),
                Some(vec![0xbb; 1024])
            );
        }
    }

    #[test]
    fn hyper_clock_cache_fixed_default_and_auto_opt_out() {
        const CHILD_MODE_ENV: &str = "ETHREX_TEST_ROCKSDB_HCC_CHILD";
        const TEST_CACHE_SIZE: usize = 16 * 1024 * 1024;

        let Some(mode) = std::env::var(CHILD_MODE_ENV).ok() else {
            let exe = std::env::current_exe().unwrap();
            for (mode, env_val) in [("fixed", None), ("auto", Some("0"))] {
                let mut cmd = std::process::Command::new(&exe);
                cmd.args([
                    "--exact",
                    "backend::rocksdb::tests::hyper_clock_cache_fixed_default_and_auto_opt_out",
                    "--nocapture",
                ])
                .env(CHILD_MODE_ENV, mode)
                .env("ETHREX_ROCKSDB_STATISTICS", "1");
                match env_val {
                    Some(v) => {
                        cmd.env("ETHREX_ROCKSDB_BLOCK_CACHE_ENTRY_CHARGE", v);
                    }
                    None => {
                        cmd.env_remove("ETHREX_ROCKSDB_BLOCK_CACHE_ENTRY_CHARGE");
                    }
                }
                let output = cmd.output().unwrap();
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    output.status.success(),
                    "child process ({mode}) failed:\nstdout:\n{stdout}\nstderr:\n{stderr}",
                );
                let marker = format!("ROCKSDB_HCC_CHILD_OK:{mode}");
                assert!(
                    stdout.contains(&marker),
                    "child process ({mode}) missing {marker}:\nstdout:\n{stdout}\nstderr:\n{stderr}",
                );
            }
            return;
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let backend = RocksDBBackend::open(dir.path(), TEST_CACHE_SIZE).expect("open rocksdb");
        let stats = backend.db_stats().expect("db_stats");

        match mode.as_str() {
            "fixed" => {
                // At 16 MiB and 8 KiB estimated entry charge, FixedHyperClockTable allocates
                // 4,096 slots * 64 B = 256 KiB for the 14 MiB hot cache plus 512 slots * 64 B =
                // 32 KiB for the 2 MiB cold cache (1 shard each) = 288 KiB upfront metadata on
                // an empty DB.
                assert_eq!(
                    stats.block_cache_usage_bytes,
                    288 * 1024,
                    "expected FixedHyperClockTable 288 KiB upfront metadata at 16 MiB, got {}",
                    stats.block_cache_usage_bytes
                );
            }
            "auto" => {
                // AutoHyperClockTable starts with a single memory page per cache (4 KiB on
                // x86_64, up to 64 KiB on 64 KiB page systems), so the hot and cold caches hold
                // at most 128 KiB, below FixedHyperClockTable's 288 KiB.
                assert!(
                    stats.block_cache_usage_bytes > 0
                        && stats.block_cache_usage_bytes <= 2 * 64 * 1024,
                    "expected AutoHyperClockTable single-page initial metadata per cache (<= 128 KiB), got {}",
                    stats.block_cache_usage_bytes
                );
            }
            other => panic!("unexpected {CHILD_MODE_ENV}={other}"),
        }

        // Flush SST data and read twice to prove real block-cache hits under both modes.
        let mut wb = backend.begin_write().expect("begin_write");
        wb.put_batch(ACCOUNT_TRIE_NODES, vec![(vec![0x33; 16], vec![0xcc; 1024])])
            .expect("put trie");
        wb.commit().expect("commit");
        let cf = backend.db.cf_handle_fast(ACCOUNT_TRIE_NODES).expect("cf");
        backend.db.flush_cf(cf.as_cf()).expect("flush_cf");

        let view = backend.begin_read().expect("begin_read");
        for _ in 0..2 {
            assert_eq!(
                view.get(ACCOUNT_TRIE_NODES, &[0x33; 16]).expect("get trie"),
                Some(vec![0xcc; 1024])
            );
        }
        let after = backend.db_stats().expect("db_stats after reads");
        assert!(
            after.block_cache_hits > 0,
            "expected block-cache hits > 0 in {mode} mode, got hits={} misses={}",
            after.block_cache_hits,
            after.block_cache_misses
        );

        println!("ROCKSDB_HCC_CHILD_OK:{mode}");
    }

    #[test]
    fn state_and_trie_8kb_r8_mixed_sst_and_rollback_compatibility() {
        const STATE_TRIE_CFS: [&str; 4] = [
            ACCOUNT_TRIE_NODES,
            STORAGE_TRIE_NODES,
            ACCOUNT_FLATKEYVALUE,
            STORAGE_FLATKEYVALUE,
        ];
        // Write enough multi-block data per CF (> 90 KiB) so both the legacy 16 KiB r=1 L6
        // SSTs (> 5 data blocks) and the new 8 KiB r=8 L0 SSTs (> 14 data blocks, spanning
        // multiple restart groups of 8) exercise multi-block index binary search and restart
        // intervals.
        const INITIAL_KEYS: usize = 320;
        const OVERWRITE_KEYS: usize = 120;
        const NEW_KEYS: usize = 320;
        const ACCOUNTS: usize = 8;

        fn open_legacy_16kb_r1_db(path: &Path) -> DBWithThreadMode<MultiThreaded> {
            let mut db_opts = Options::default();
            db_opts.create_if_missing(true);
            db_opts.create_missing_column_families(true);
            db_opts.set_num_levels(ROCKSDB_NUM_LEVELS as i32);
            db_opts.set_level_compaction_dynamic_level_bytes(true);
            let existing = DBWithThreadMode::<MultiThreaded>::list_cf(&db_opts, path)
                .unwrap_or_else(|_| vec!["default".to_string()]);
            let mut cf_names: HashSet<String> = existing.into_iter().collect();
            cf_names.extend(TABLES.iter().map(|t| (*t).to_string()));
            let descriptors: Vec<ColumnFamilyDescriptor> = cf_names
                .into_iter()
                .map(|name| {
                    let mut cf_opts = Options::default();
                    cf_opts.set_compression_type(rocksdb::DBCompressionType::None);
                    let mut block_opts = BlockBasedOptions::default();
                    match name.as_str() {
                        ACCOUNT_TRIE_NODES | STORAGE_TRIE_NODES | ACCOUNT_FLATKEYVALUE
                        | STORAGE_FLATKEYVALUE => {
                            block_opts.set_block_size(16 * 1024);
                            block_opts.set_index_block_restart_interval(1);
                            block_opts
                                .set_hybrid_ribbon_filter(10.0, (ROCKSDB_NUM_LEVELS - 1) as i32);
                            block_opts.set_optimize_filters_for_memory(true);
                        }
                        TRANSACTION_LOCATIONS => {
                            cf_opts.set_merge_operator_associative(
                                "tx_locations_merge",
                                tx_locations_merge_op,
                            );
                            block_opts.set_block_size(16 * 1024);
                        }
                        ACCOUNT_CODES => {
                            cf_opts.set_enable_blob_files(true);
                            cf_opts.set_min_blob_size(32);
                            block_opts.set_block_size(4 * 1024);
                        }
                        _ => {
                            block_opts.set_block_size(16 * 1024);
                        }
                    }
                    cf_opts.set_block_based_table_factory(&block_opts);
                    ColumnFamilyDescriptor::new(name, cf_opts)
                })
                .collect();
            DBWithThreadMode::<MultiThreaded>::open_cf_descriptors(&db_opts, path, descriptors)
                .expect("open legacy 16 KiB r=1 RocksDB")
        }

        fn make_key(table: &str, idx: usize) -> Vec<u8> {
            if table == STORAGE_FLATKEYVALUE {
                // Realistic 64-byte (account_hash || slot_hash) layout so prefix_iterator
                // over the 32-byte account prefix exercises multi-block seeks.
                let mut key = vec![0u8; 64];
                let acc = (idx % ACCOUNTS) as u64;
                let slot = (idx / ACCOUNTS) as u64;
                key[0..8].copy_from_slice(&acc.to_be_bytes());
                key[32..40].copy_from_slice(&slot.to_be_bytes());
                key
            } else {
                let mut key = vec![0u8; 32];
                key[0..8].copy_from_slice(&(idx as u64).to_be_bytes());
                key[8] = table.as_bytes()[0];
                key
            }
        }

        fn make_val(tag: u8, idx: usize) -> Vec<u8> {
            let mut val = vec![tag ^ (idx as u8); 280];
            val[0..8].copy_from_slice(&(idx as u64).to_be_bytes());
            val[8] = tag;
            val
        }

        fn parse_table_prop(props: &str, key: &str) -> u64 {
            props
                .split(';')
                .find_map(|field| field.trim().strip_prefix(key))
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(0)
        }

        let dir = tempfile::tempdir().expect("tempdir");

        // 1. Seed legacy L6 SSTs with 16 KiB block_size and index_block_restart_interval = 1.
        {
            let raw = open_legacy_16kb_r1_db(dir.path());
            for table in STATE_TRIE_CFS {
                let cf = raw.cf_handle(table).expect("cf");
                for idx in 0..INITIAL_KEYS {
                    raw.put_cf(&cf, make_key(table, idx), make_val(0x10, idx))
                        .expect("put legacy");
                }
                raw.flush_cf(&cf).expect("flush legacy");
                raw.compact_range_cf(&cf, None::<&[u8]>, None::<&[u8]>);
                let l6_files: u64 = raw
                    .property_value_cf(&cf, "rocksdb.num-files-at-level6")
                    .expect("prop l6")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                assert!(
                    l6_files >= 1,
                    "expected compacted legacy 16 KiB r=1 SST at L6 for {table}, got {l6_files}"
                );
            }
        }

        // 2. Reopen with RocksDBBackend (8 KiB + index_block_restart_interval = 8), verify
        //    legacy L6 reads, then write overwrites + new keys into L0 8 KiB r=8 SSTs.
        {
            let backend = RocksDBBackend::open(dir.path(), TEST_ROCKSDB_BLOCK_CACHE_SIZE)
                .expect("open RocksDBBackend over legacy 16 KiB r=1 DB");

            let view = backend.begin_read().expect("begin_read");
            for table in STATE_TRIE_CFS {
                let sample_keys: Vec<Vec<u8>> = (0..INITIAL_KEYS)
                    .step_by(17)
                    .map(|i| make_key(table, i))
                    .collect();
                let key_refs: Vec<&[u8]> = sample_keys.iter().map(Vec::as_slice).collect();
                let results = view.multi_get(table, &key_refs);
                for (i, res) in (0..INITIAL_KEYS).step_by(17).zip(results) {
                    assert_eq!(
                        res.expect("multi_get legacy L6"),
                        Some(make_val(0x10, i)),
                        "legacy L6 mismatch in {table} idx={i}"
                    );
                }
            }
            drop(view);

            let mut wb = backend.begin_write().expect("begin_write");
            for table in STATE_TRIE_CFS {
                let mut batch = Vec::with_capacity(OVERWRITE_KEYS + NEW_KEYS);
                for idx in 0..OVERWRITE_KEYS {
                    batch.push((make_key(table, idx), make_val(0x20, idx)));
                }
                for idx in INITIAL_KEYS..(INITIAL_KEYS + NEW_KEYS) {
                    batch.push((make_key(table, idx), make_val(0x30, idx)));
                }
                wb.put_batch(table, batch).expect("put_batch 8KB r=8");
            }
            wb.commit().expect("commit 8KB r=8");

            for table in STATE_TRIE_CFS {
                let cf = backend.db.cf_handle_fast(table).expect("cf");
                backend.db.flush_cf(cf.as_cf()).expect("flush L0 8KB r=8");
                let l0_files: u64 = backend
                    .db
                    .property_value_cf(cf.as_cf(), "rocksdb.num-files-at-level0")
                    .expect("prop l0")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let l6_files: u64 = backend
                    .db
                    .property_value_cf(cf.as_cf(), "rocksdb.num-files-at-level6")
                    .expect("prop l6")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                assert!(
                    l0_files >= 1 && l6_files >= 1,
                    "expected mixed L0 (8 KiB r=8) + L6 (16 KiB r=1) files in {table}, got L0={l0_files} L6={l6_files}"
                );
            }

            // Verify bit-exact reads across overwritten L0, untouched L6, new L0, and absent keys
            // on the normal read-write backend (point get, multi_get, and prefix_iterator).
            let view = backend.begin_read().expect("begin_read mixed");
            for table in STATE_TRIE_CFS {
                let mut all_keys = Vec::with_capacity(INITIAL_KEYS + NEW_KEYS + 1);
                for idx in 0..(INITIAL_KEYS + NEW_KEYS) {
                    all_keys.push(make_key(table, idx));
                }
                all_keys.push(make_key(table, INITIAL_KEYS + NEW_KEYS + 99));
                let key_refs: Vec<&[u8]> = all_keys.iter().map(Vec::as_slice).collect();
                let mg = view.multi_get(table, &key_refs);
                for idx in 0..(INITIAL_KEYS + NEW_KEYS) {
                    let expected = if idx < OVERWRITE_KEYS {
                        make_val(0x20, idx)
                    } else if idx < INITIAL_KEYS {
                        make_val(0x10, idx)
                    } else {
                        make_val(0x30, idx)
                    };
                    assert_eq!(
                        view.get(table, &all_keys[idx]).expect("get mixed"),
                        Some(expected.clone()),
                        "mixed point-get mismatch in {table} idx={idx}"
                    );
                    assert_eq!(
                        mg[idx].as_ref().expect("multi_get mixed"),
                        &Some(expected),
                        "mixed multi_get mismatch in {table} idx={idx}"
                    );
                }
                assert_eq!(
                    mg[INITIAL_KEYS + NEW_KEYS]
                        .as_ref()
                        .expect("multi_get absent"),
                    &None,
                    "expected None for absent key in {table}"
                );
            }

            // Exercise prefix_iterator over STORAGE_FLATKEYVALUE across mixed L0 (8KB r=8) + L6 (16KB r=1).
            for acc in 0..ACCOUNTS {
                let mut prefix = vec![0u8; 32];
                prefix[0..8].copy_from_slice(&(acc as u64).to_be_bytes());
                let seen: Vec<(Vec<u8>, Vec<u8>)> = view
                    .prefix_iterator(STORAGE_FLATKEYVALUE, &prefix)
                    .expect("prefix_iterator mixed")
                    .map(|r| {
                        let (k, v) = r.expect("iter item");
                        (k.to_vec(), v.to_vec())
                    })
                    .take_while(|(k, _)| k.starts_with(&prefix))
                    .collect();
                let expected_count = (0..(INITIAL_KEYS + NEW_KEYS))
                    .filter(|i| i % ACCOUNTS == acc)
                    .count();
                assert_eq!(
                    seen.len(),
                    expected_count,
                    "prefix_iterator count mismatch for account {acc}"
                );
                for (k, v) in seen {
                    let slot = u64::from_be_bytes(k[32..40].try_into().unwrap()) as usize;
                    let idx = slot * ACCOUNTS + acc;
                    let expected = if idx < OVERWRITE_KEYS {
                        make_val(0x20, idx)
                    } else if idx < INITIAL_KEYS {
                        make_val(0x10, idx)
                    } else {
                        make_val(0x30, idx)
                    };
                    assert_eq!(v, expected, "prefix_iterator value mismatch idx={idx}");
                }
            }
        }

        // 3. Reopen read-only (`open_read_only`) and verify mixed L0 (8KB r=8) + L6 (16KB r=1)
        //    reads remain 100% bit-exact.
        {
            let ro = RocksDBBackend::open_read_only(dir.path()).expect("open_read_only mixed");
            let ro_view = ro.begin_read().expect("ro begin_read");
            for table in STATE_TRIE_CFS {
                for idx in [
                    0,
                    OVERWRITE_KEYS - 1,
                    OVERWRITE_KEYS,
                    INITIAL_KEYS - 1,
                    INITIAL_KEYS,
                    INITIAL_KEYS + NEW_KEYS - 1,
                ] {
                    let expected = if idx < OVERWRITE_KEYS {
                        make_val(0x20, idx)
                    } else if idx < INITIAL_KEYS {
                        make_val(0x10, idx)
                    } else {
                        make_val(0x30, idx)
                    };
                    assert_eq!(
                        ro_view.get(table, &make_key(table, idx)).expect("ro get"),
                        Some(expected),
                        "open_read_only mismatch in {table} idx={idx}"
                    );
                }
            }
            let mut prefix = vec![0u8; 32];
            prefix[0..8].copy_from_slice(&3u64.to_be_bytes());
            let ro_count = ro_view
                .prefix_iterator(STORAGE_FLATKEYVALUE, &prefix)
                .expect("ro prefix_iterator")
                .map(|r| r.expect("ro iter item"))
                .take_while(|(k, _)| k.starts_with(&prefix))
                .count();
            assert_eq!(
                ro_count,
                (0..(INITIAL_KEYS + NEW_KEYS))
                    .filter(|i| i % ACCOUNTS == 3)
                    .count()
            );
        }

        // 4. Simulate binary downgrade/rollback: reopen mixed DB with legacy 16 KiB r=1 config,
        //    verify reads before AND after full compaction rewriting 8 KiB r=8 L0 into 16 KiB r=1.
        {
            let legacy = open_legacy_16kb_r1_db(dir.path());
            for pass in ["pre-compaction", "post-compaction"] {
                if pass == "post-compaction" {
                    for table in STATE_TRIE_CFS {
                        let cf = legacy.cf_handle(table).expect("cf");
                        legacy.compact_range_cf(&cf, None::<&[u8]>, None::<&[u8]>);
                    }
                }
                for table in STATE_TRIE_CFS {
                    let cf = legacy.cf_handle(table).expect("cf");
                    for idx in 0..(INITIAL_KEYS + NEW_KEYS) {
                        let expected = if idx < OVERWRITE_KEYS {
                            make_val(0x20, idx)
                        } else if idx < INITIAL_KEYS {
                            make_val(0x10, idx)
                        } else {
                            make_val(0x30, idx)
                        };
                        assert_eq!(
                            legacy
                                .get_cf(&cf, make_key(table, idx))
                                .expect("rollback get"),
                            Some(expected),
                            "rollback ({pass}) mismatch in {table} idx={idx}"
                        );
                    }
                }
            }
        }

        // 5. Verify on fresh DBs that newly flushed state/trie CFs write ~8 KiB data blocks with
        //    smaller delta-encoded index blocks (`index_block_restart_interval = 8`) than legacy
        //    16 KiB `r=1`, while untouched CFs (e.g. CANONICAL_BLOCK_HASHES) remain ~16 KiB.
        let fresh_dir = tempfile::tempdir().expect("fresh tempdir");
        let fresh_legacy_dir = tempfile::tempdir().expect("fresh legacy tempdir");
        let fresh = RocksDBBackend::open(fresh_dir.path(), TEST_ROCKSDB_BLOCK_CACHE_SIZE)
            .expect("open fresh RocksDBBackend");
        let fresh_legacy = open_legacy_16kb_r1_db(fresh_legacy_dir.path());
        let mut wb = fresh.begin_write().expect("begin_write fresh");
        for table in [
            ACCOUNT_TRIE_NODES,
            STORAGE_TRIE_NODES,
            ACCOUNT_FLATKEYVALUE,
            STORAGE_FLATKEYVALUE,
            CANONICAL_BLOCK_HASHES,
        ] {
            let batch: Vec<(Vec<u8>, Vec<u8>)> = (0..512)
                .map(|i| (make_key(table, i), make_val(0x44, i)))
                .collect();
            if STATE_TRIE_CFS.contains(&table) {
                let legacy_cf = fresh_legacy.cf_handle(table).expect("legacy cf");
                for (k, v) in &batch {
                    fresh_legacy
                        .put_cf(&legacy_cf, k, v)
                        .expect("put fresh legacy");
                }
                fresh_legacy
                    .flush_cf(&legacy_cf)
                    .expect("flush fresh legacy");
            }
            wb.put_batch(table, batch).expect("put_batch fresh");
        }
        wb.commit().expect("commit fresh");

        fn parse_index_block_size(props: &str) -> u64 {
            props
                .split(';')
                .find_map(|field| {
                    let trimmed = field.trim();
                    if trimmed.starts_with("index block size") {
                        trimmed
                            .split_once('=')
                            .and_then(|(_, v)| v.trim().parse().ok())
                    } else {
                        None
                    }
                })
                .unwrap_or(0)
        }

        for table in STATE_TRIE_CFS {
            let cf = fresh.db.cf_handle_fast(table).expect("cf");
            fresh.db.flush_cf(cf.as_cf()).expect("flush fresh state cf");
            let props = fresh
                .db
                .property_value_cf(cf.as_cf(), "rocksdb.aggregated-table-properties")
                .expect("props")
                .expect("props string");
            let data_size = parse_table_prop(&props, "data block size=");
            let num_blocks = parse_table_prop(&props, "# data blocks=");
            let new_idx_size = parse_index_block_size(&props);
            assert!(
                num_blocks >= 16,
                "expected >= 16 data blocks for 8 KiB {table}, got {num_blocks} ({props})"
            );
            let avg_block = data_size / num_blocks;
            assert!(
                (6 * 1024..=10 * 1024).contains(&avg_block),
                "expected ~8 KiB avg data block size for {table}, got {avg_block} B"
            );

            let legacy_cf = fresh_legacy.cf_handle(table).expect("legacy cf");
            let legacy_props = fresh_legacy
                .property_value_cf(&legacy_cf, "rocksdb.aggregated-table-properties")
                .expect("legacy props")
                .expect("legacy props string");
            let legacy_idx_size = parse_index_block_size(&legacy_props);
            assert!(
                new_idx_size > 0 && new_idx_size < legacy_idx_size,
                "expected 8 KiB r=8 index block ({new_idx_size} B) to shrink below legacy 16 KiB r=1 ({legacy_idx_size} B) for {table}"
            );
        }
        let canon_cf = fresh.db.cf_handle_fast(CANONICAL_BLOCK_HASHES).expect("cf");
        fresh
            .db
            .flush_cf(canon_cf.as_cf())
            .expect("flush fresh canonical");
        let canon_props = fresh
            .db
            .property_value_cf(canon_cf.as_cf(), "rocksdb.aggregated-table-properties")
            .expect("canon props")
            .expect("canon props string");
        let canon_avg = parse_table_prop(&canon_props, "data block size=")
            / parse_table_prop(&canon_props, "# data blocks=");
        assert!(
            (12 * 1024..=20 * 1024).contains(&canon_avg),
            "expected untouched CANONICAL_BLOCK_HASHES to remain ~16 KiB blocks, got {canon_avg} B"
        );
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn hyper_clock_cache_sizing_invariants_across_production_tiers() {
        use crate::store::{
            MIN_ROCKSDB_BLOCK_CACHE_SIZE_BYTES, rocksdb_block_cache_size_beside_flat_state_for,
        };

        const KIB: usize = 1024;
        const GIB: usize = 1024 * MIB;
        const HANDLE_SIZE_BYTES: usize = 64;

        // Mirror RocksDB's GetDefaultCacheShardBits(capacity, 32 MiB) capped at 64 shards.
        fn default_num_shards(capacity: usize) -> usize {
            let mut shard_bits = 0u32;
            let mut q = capacity / HYPER_CLOCK_MIN_SHARD_SIZE;
            while q > 1 && shard_bits < HYPER_CLOCK_MAX_DEFAULT_SHARD_BITS {
                q >>= 1;
                shard_bits += 1;
            }
            1usize << shard_bits
        }

        // Verify exact FixedHyperClockTable hash_bits, metadata footprint, and slot-load headroom
        // directly against RocksDB's C++ allocator across all production cache tiers:
        // - 512 MiB floor
        // - 16 GiB host (~6.4 GiB)
        // - SIGMA 32 GiB constrained host (8.5 GiB: 8,640 MiB hot + 64 MiB cold)
        // - UTILITY 64 GiB unconstrained host (12 GiB: 12,160 MiB hot + 128 MiB cold)
        let tiers: [(&str, usize, usize, u32, usize, u32, usize); 4] = [
            (
                "512 MiB floor",
                MIN_ROCKSDB_BLOCK_CACHE_SIZE_BYTES,
                cold_block_cache_bytes(MIN_ROCKSDB_BLOCK_CACHE_SIZE_BYTES, Some(8 * GIB)),
                14,
                8 * MIB,
                13,
                MIB,
            ),
            (
                "16 GiB host (6.4 GiB)",
                rocksdb_block_cache_size_beside_flat_state_for(Some(16 * GIB)),
                cold_block_cache_bytes(
                    rocksdb_block_cache_size_beside_flat_state_for(Some(16 * GIB)),
                    Some(16 * GIB),
                ),
                15,
                128 * MIB,
                13,
                MIB,
            ),
            (
                "SIGMA 32 GiB (8.5 GiB)",
                rocksdb_block_cache_size_beside_flat_state_for(Some(32 * GIB)),
                cold_block_cache_bytes(
                    rocksdb_block_cache_size_beside_flat_state_for(Some(32 * GIB)),
                    Some(32 * GIB),
                ),
                15,
                128 * MIB,
                13,
                MIB,
            ),
            (
                "UTILITY 64 GiB (12 GiB)",
                rocksdb_block_cache_size_beside_flat_state_for(Some(64 * GIB)),
                cold_block_cache_bytes(
                    rocksdb_block_cache_size_beside_flat_state_for(Some(64 * GIB)),
                    Some(64 * GIB),
                ),
                16,
                256 * MIB,
                13,
                2 * MIB,
            ),
        ];

        for (
            label,
            total_cap,
            cold_cap,
            expected_hot_hb,
            expected_hot_meta,
            expected_cold_hb,
            expected_cold_meta,
        ) in tiers
        {
            let hot_cap = total_cap - cold_cap;
            for (kind, cap, expected_hb, expected_meta) in [
                ("hot", hot_cap, expected_hot_hb, expected_hot_meta),
                ("cold", cold_cap, expected_cold_hb, expected_cold_meta),
            ] {
                let entry_charge = parse_hyper_clock_entry_charge(None, cap);
                assert_eq!(
                    entry_charge,
                    8 * KIB,
                    "{label} {kind} cache must select 8 KiB default entry charge"
                );
                let cache = Cache::new_hyper_clock_cache(cap, entry_charge);
                let usage = cache.get_usage();
                // Drop immediately so peak RSS stays bounded to a single cache's slot table.
                drop(cache);

                assert_eq!(
                    usage, expected_meta,
                    "{label} {kind} FixedHyperClockTable upfront metadata mismatch"
                );
                let shards = default_num_shards(cap);
                let total_slots = usage / HANDLE_SIZE_BYTES;
                let slots_per_shard = total_slots / shards;
                assert!(slots_per_shard.is_power_of_two());
                assert_eq!(
                    slots_per_shard.trailing_zeros(),
                    expected_hb,
                    "{label} {kind} expected hash_bits={expected_hb}"
                );

                // Even if the entire net cache capacity is filled with pure 8 KiB blocks or a
                // 7 KiB mixed state+code workload, slot occupancy must stay strictly below
                // RocksDB's FixedHyperClockTable::kStrictLoadFactor (0.84) eviction ceiling.
                let net_data_cap = cap - usage;
                let strict_slot_limit = (total_slots * 84) / 100;
                for avg_block in [8 * KIB, 7 * KIB] {
                    let max_entries = net_data_cap / avg_block;
                    assert!(
                        max_entries < strict_slot_limit,
                        "{label} {kind} overflows 84% strict load factor at avg_block={avg_block} B: \
                         max_entries={max_entries} >= strict_slot_limit={strict_slot_limit}"
                    );
                }
            }
        }
    }

    /// Guards the 4 hot execution-state CFs against multi-hour L0 pileup and cold O_DIRECT flush
    /// cliffs:
    /// 1. `prepopulate_block_cache=kFlushOnly` warms `HyperClockCache` inline during `flush_cf`
    ///    while preserving 8 KiB blocks, `index_block_restart_interval=8`, and the filter policy.
    /// 2. `db_stats()` reports `l0_files` matching `rocksdb.num-files-at-level0`.
    /// 3. `level_zero_file_num_compaction_trigger = 2` drains 2 overlapping L0 SSTs automatically
    ///    into the `2 GiB` dynamic base level (`max_bytes_for_level_base = 2147483648`).
    #[test]
    fn state_cfs_apply_eager_l0_trigger_2gb_base_and_flush_prepopulate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend = RocksDBBackend::open_with_stats_for_test(dir.path(), 64 * 1024 * 1024)
            .expect("open with statistics");

        // Verify persisted OPTIONS file records our per-CF overrides (not dead DB-level defaults).
        let options_file = std::fs::read_dir(dir.path())
            .expect("read_dir")
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("OPTIONS-"))
            })
            .max()
            .expect("RocksDB OPTIONS file present");
        let options_text = std::fs::read_to_string(&options_file).expect("read OPTIONS");
        let direct_io = ethrex_common::utils::supports_direct_io(dir.path());
        for cf_name in [
            ACCOUNT_TRIE_NODES,
            STORAGE_TRIE_NODES,
            ACCOUNT_FLATKEYVALUE,
            STORAGE_FLATKEYVALUE,
        ] {
            let header = format!("[CFOptions \"{cf_name}\"]");
            let section_start = options_text
                .find(&header)
                .unwrap_or_else(|| panic!("missing {header} in {}", options_file.display()));
            let section = &options_text[section_start..];
            let section_end = section[header.len()..]
                .find("\n[CFOptions ")
                .map_or(section.len(), |idx| header.len() + idx);
            let cf_block = &section[..section_end];
            assert!(
                cf_block.contains("write_buffer_size=134217728"),
                "{cf_name}: expected 128 MiB write_buffer_size\n{cf_block}"
            );
            assert!(
                cf_block.contains("min_write_buffer_number_to_merge=1"),
                "{cf_name}: expected min_write_buffer_number_to_merge=1\n{cf_block}"
            );
            assert!(
                cf_block.contains("level0_file_num_compaction_trigger=2"),
                "{cf_name}: expected level0_file_num_compaction_trigger=2\n{cf_block}"
            );
            assert!(
                cf_block.contains("max_bytes_for_level_base=2147483648"),
                "{cf_name}: expected 2 GiB max_bytes_for_level_base\n{cf_block}"
            );
            if direct_io {
                assert!(
                    cf_block.contains("prepopulate_block_cache=kFlushOnly"),
                    "{cf_name}: expected prepopulate_block_cache=kFlushOnly\n{cf_block}"
                );
            }
            assert!(
                cf_block.contains("block_size=8192"),
                "{cf_name}: expected 8 KiB block_size preserved after set_options_cf\n{cf_block}"
            );
            assert!(
                cf_block.contains("index_block_restart_interval=8"),
                "{cf_name}: expected index_block_restart_interval=8 preserved\n{cf_block}"
            );
        }

        // 1. Flush a first batch into STORAGE_FLATKEYVALUE: block cache usage must grow during
        //    flush (prepopulate_block_cache=kFlushOnly), subsequent reads must hit cache with zero
        //    block-cache misses, and db_stats().l0_files must equal 1.
        let usage_before = backend
            .db_stats()
            .expect("stats before")
            .block_cache_usage_bytes;
        let make_key = |i: u32| {
            let mut k = [0u8; 64];
            k[..4].copy_from_slice(&i.to_be_bytes());
            k
        };
        {
            let mut wb = backend.begin_write().expect("begin_write 1");
            let batch: Vec<(Vec<u8>, Vec<u8>)> = (0u32..512)
                .map(|i| (make_key(i).to_vec(), vec![0xAA; 128]))
                .collect();
            wb.put_batch(STORAGE_FLATKEYVALUE, batch)
                .expect("put_batch 1");
            wb.commit().expect("commit 1");
        }
        let cf = backend
            .db
            .cf_handle_fast(STORAGE_FLATKEYVALUE)
            .expect("cf handle");
        backend.db.flush_cf(cf.as_cf()).expect("flush 1");

        let stats_after_flush1 = backend.db_stats().expect("stats after flush 1");
        if direct_io {
            assert!(
                stats_after_flush1.block_cache_usage_bytes > usage_before,
                "kFlushOnly must prepopulate HyperClockCache during flush (before={usage_before}, after={})",
                stats_after_flush1.block_cache_usage_bytes
            );
        }
        let sfkv_stats = stats_after_flush1
            .cfs
            .iter()
            .find(|c| c.name == STORAGE_FLATKEYVALUE)
            .expect("sfkv stats");
        assert_eq!(
            sfkv_stats.l0_files, 1,
            "expected 1 L0 file after first flush"
        );

        let misses_before_reads = stats_after_flush1.block_cache_misses;
        let hits_before_reads = stats_after_flush1.block_cache_hits;
        let view = backend.begin_read().expect("begin_read");
        for i in (0u32..512).step_by(8) {
            assert_eq!(
                view.get(STORAGE_FLATKEYVALUE, &make_key(i)).expect("get"),
                Some(vec![0xAA; 128])
            );
        }
        let stats_after_reads = backend.db_stats().expect("stats after reads");
        if direct_io {
            assert!(
                stats_after_reads.block_cache_hits > hits_before_reads,
                "reads after kFlushOnly flush must hit prepopulated HyperClockCache"
            );
            assert_eq!(
                stats_after_reads.block_cache_misses, misses_before_reads,
                "reads after kFlushOnly flush must incur zero block-cache misses"
            );
        }

        // 2. Flush a second overlapping batch: L0 reaches trigger=2 and auto-compacts back to 0.
        {
            let mut wb = backend.begin_write().expect("begin_write 2");
            let batch: Vec<(Vec<u8>, Vec<u8>)> = (0u32..512)
                .map(|i| (make_key(i).to_vec(), vec![0xBB; 128]))
                .collect();
            wb.put_batch(STORAGE_FLATKEYVALUE, batch)
                .expect("put_batch 2");
            wb.commit().expect("commit 2");
        }
        backend.db.flush_cf(cf.as_cf()).expect("flush 2");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let l0 = backend
                .db_stats()
                .expect("stats poll")
                .cfs
                .into_iter()
                .find(|c| c.name == STORAGE_FLATKEYVALUE)
                .expect("sfkv")
                .l0_files;
            if l0 == 0 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "L0 did not auto-compact at level0_file_num_compaction_trigger=2 (still l0_files={l0})"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }

        // Verify post-compaction reads return the latest overwritten values.
        let view2 = backend.begin_read().expect("begin_read 2");
        assert_eq!(
            view2
                .get(STORAGE_FLATKEYVALUE, &make_key(0))
                .expect("get 0"),
            Some(vec![0xBB; 128])
        );
        assert_eq!(
            view2
                .get(STORAGE_FLATKEYVALUE, &make_key(511))
                .expect("get 511"),
            Some(vec![0xBB; 128])
        );
    }
}
