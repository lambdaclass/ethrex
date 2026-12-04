#[cfg(feature = "rocksdb")]
use crate::backend::rocksdb::RocksDBBackend;
use crate::{
    STORE_METADATA_FILENAME, STORE_SCHEMA_VERSION,
    api::{
        StorageBackend, StorageReadView, StorageWriteBatch,
        tables::{
            ACCOUNT_CODE_METADATA, ACCOUNT_CODES, ACCOUNT_FLATKEYVALUE, ACCOUNT_TRIE_NODES,
            BAD_BLOCKS, BLOCK_ACCESS_LISTS, BLOCK_NUMBERS, BODIES, CANONICAL_BLOCK_HASHES,
            CHAIN_DATA, EXECUTION_WITNESSES, FULLSYNC_HEADERS, HEADERS, INVALID_CHAINS,
            MISC_VALUES, PENDING_BLOCKS, RECEIPTS_V2, SNAP_STATE, STATE_HISTORY,
            STORAGE_FLATKEYVALUE, STORAGE_TRIE_NODES, TRANSACTION_LOCATIONS,
        },
    },
    apply_prefix,
    backend::in_memory::InMemoryBackend,
    block_data_buffer::BlockDataBuffer,
    error::StoreError,
    journal::{FlatDiff, JournalEntry},
    layering::{
        Overlay, OverlayCf, TrieLayerCache, TrieWrapper, account_leaf_key,
        prefixed_storage_leaf_key, storage_flat_range, storage_leaf_account, storage_wipe_marker,
    },
    rlp::{BlockBodyRLP, BlockHeaderRLP, BlockRLP},
    trie::{BackendTrieDB, BackendTrieDBLocked, classify_trie_key},
    utils::{ChainDataIndex, SnapStateIndex},
};

use ethrex_common::{
    Address, H256, U256,
    seeded_hash::{SeededHashSet, SeededState},
    types::{
        AccountInfo, AccountState, AccountUpdate, Block, BlockBody, BlockHash, BlockHeader,
        BlockNumber, ChainConfig, Code, CodeMetadata, ForkId, Genesis, GenesisAccount, Index,
        Receipt, Transaction,
        block_access_list::BlockAccessList,
        block_execution_witness::{ExecutionWitness, RpcExecutionWitness},
    },
    utils::keccak,
};
use ethrex_crypto::{NativeCrypto, keccak::keccak_hash};
use ethrex_rlp::{
    constants::RLP_NULL,
    decode::{RLPDecode, decode_bytes, decode_rlp_item},
    encode::RLPEncode,
    error::RLPDecodeError,
};
use ethrex_trie::{EMPTY_TRIE_HASH, Nibbles, Trie, TrieLogger, TrieNode, TrieWitness};
use ethrex_trie::{Node, NodeRLP};
use indexmap::IndexMap;
use lru::LruCache;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet, hash_map::Entry},
    fmt::Debug,
    hash::BuildHasher,
    io::Write,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, RwLock,
        atomic::{AtomicUsize, Ordering},
        mpsc::{SyncSender, TryRecvError, sync_channel},
    },
    thread::JoinHandle,
};
use tracing::{debug, error, info, warn};

/// Maximum number of execution witnesses to keep in the database
pub const MAX_WITNESSES: u64 = 128;

// We use one constant for in-memory and another for on-disk backends.
// This is due to tests requiring state older than 128 blocks.
// TODO: unify these
pub const DB_COMMIT_THRESHOLD: usize = 128;
const IN_MEMORY_COMMIT_THRESHOLD: usize = 10000;

/// Depth-only commit threshold for batch execution (full sync / block import). Each batch
/// layer holds ~1024 blocks of trie diffs (~1 GB), so we flush after a few layers to bound
/// memory. The canonical `head - DB_COMMIT_THRESHOLD` safe-commit root never lands on a batch
/// layer boundary, so batch mode commits by depth instead; this is sound because full sync and
/// import only ever extend a single canonical chain (no competing forks to mis-commit).
pub const BATCH_COMMIT_THRESHOLD: usize = 4;

/// Sorted, sharded `multi_get` tuning, shared by the account, storage, and
/// trie-node batch read paths. A single `multi_get` runs at queue depth 1
/// (async_io is off), so cold batches are split into contiguous sorted shards
/// read on separate blocking threads. `KEYS_PER_SHARD` targets shard size,
/// `MAX_SHARDS` caps concurrency; scattered keys make 64 the sweet spot (128
/// over-fragments; coldbench).
const KEYS_PER_SHARD: usize = 256;
const MAX_SHARDS: usize = 64;

#[cfg(test)]
thread_local! {
    /// Runs on this thread once a batched flat-table read has bound its view, before any
    /// shard reads through it.
    static FLAT_READ_VIEW_BOUND: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn flat_read_view_bound() {
    if let Some(bound) = FLAT_READ_VIEW_BOUND.take() {
        bound();
    }
}

#[cfg(test)]
thread_local! {
    /// Runs on this thread once a fast-path flat read has seen the tables complete, before
    /// it reads disk.
    static FLAT_FAST_READ_TRUSTED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Runs on this thread once a batched flat-table read has cloned the layer cache, before
    /// it takes its disk snapshot.
    static FLAT_READ_CACHE_CLONED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Makes batched flat-table reads on this thread skip the checks that the view they bind
    /// describes the state they read.
    static FLAT_READ_CHECKS_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Runs on this thread once a commit to disk has made its first write.
    static COMMIT_WROTE_A_KEY: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn commit_wrote_a_key() {
    if let Some(wrote) = COMMIT_WROTE_A_KEY.take() {
        wrote();
    }
}

#[cfg(test)]
thread_local! {
    /// Makes the flat-to-trie fallback chunks of this thread's batches fail to spawn their
    /// threads, so they are walked on this thread.
    static TRIE_WALK_SPAWN_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Makes the account walks of those chunks panic.
    static TRIE_WALK_PANICS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The state root whose flat-to-trie fallback walks fail on purpose: the chunk holding index
/// 0 returns an error, the chunk holding index 1 panics.
#[cfg(test)]
static TRIE_WALK_FAULT_ROOT: Mutex<Option<H256>> = Mutex::new(None);

#[cfg(test)]
fn trie_walk_fault(state_root: H256, chunk: &[usize]) -> Result<(), StoreError> {
    let faulty = *TRIE_WALK_FAULT_ROOT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if faulty != Some(state_root) {
        return Ok(());
    }
    assert!(!chunk.contains(&1), "trie walk failed");
    if chunk.contains(&0) {
        return Err(StoreError::Custom("trie walk failed".to_string()));
    }
    Ok(())
}

#[cfg(test)]
fn flat_fast_read_trusted() {
    if let Some(trusted) = FLAT_FAST_READ_TRUSTED.take() {
        trusted();
    }
}

#[cfg(test)]
fn flat_read_cache_cloned() {
    if let Some(cloned) = FLAT_READ_CACHE_CLONED.take() {
        cloned();
    }
}

/// What a batched flat-table read reads through: the flat key-value frontier, the layer cache
/// and a disk snapshot, describing one state.
struct FlatReadView {
    last_written: Vec<u8>,
    trie_cache: Arc<TrieLayerCache>,
    disk: Arc<dyn StorageReadView>,
}

/// Most threads that warm trie nodes.
const TRIE_WARM_THREADS: usize = 16;

#[cfg(test)]
thread_local! {
    /// Makes this test thread find no trie-warming pool, as if it could not be started.
    static TRIE_WARM_POOL_UNAVAILABLE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// A rayon pool started on first use. After a start that failed, the next is tried at most a
/// second later.
struct LazyThreadPool {
    pool: std::sync::OnceLock<rayon::ThreadPool>,
    last_start: Mutex<Option<std::time::Instant>>,
}

impl LazyThreadPool {
    const fn new() -> Self {
        Self {
            pool: std::sync::OnceLock::new(),
            last_start: Mutex::new(None),
        }
    }

    /// The pool, built with `build` if it has not started yet. Building only spawns the pool's
    /// threads, so the lock held meanwhile is never held while rayon waits for a job.
    fn get(&self, build: impl FnOnce() -> Option<rayon::ThreadPool>) -> Option<&rayon::ThreadPool> {
        if let Some(pool) = self.pool.get() {
            return Some(pool);
        }
        let mut last_start = self
            .last_start
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pool) = self.pool.get() {
            return Some(pool);
        }
        if last_start.is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(1)) {
            return None;
        }
        *last_start = Some(std::time::Instant::now());
        let pool = build()?;
        Some(self.pool.get_or_init(|| pool))
    }
}

fn build_trie_warm_pool() -> Option<rayon::ThreadPool> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(ethrex_common::utils::effective_fast_cpus().clamp(2, TRIE_WARM_THREADS))
        .thread_name(|i| format!("trie-warm-{i}"))
        .start_handler(|_| ethrex_common::utils::pin_current_thread_to_hybrid_workers())
        .build()
        .ok()
}

/// The trie-warming threads, started on first use. `None` while the pool could not be started.
fn trie_warm_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: LazyThreadPool = LazyThreadPool::new();
    #[cfg(test)]
    if TRIE_WARM_POOL_UNAVAILABLE.get() {
        return None;
    }
    POOL.get(build_trie_warm_pool)
}

/// Lets a trie-warming thread run its RocksDB batched reads itself: the threads live as long as
/// the process. Each one registers from its own first warming job, so no lock is held while
/// rayon waits for them, and a pool that failed to start holds no slot.
fn register_trie_warming_thread() {
    #[cfg(feature = "rocksdb")]
    crate::backend::rocksdb::read_batches_on_this_thread();
}

/// Decodes a stored bytecode entry for `hash`. This is the bulk prefetch warm path; a legacy
/// row is recomputed here and self-healed later when `get_account_code` reads it on the hot
/// path.
fn decode_code_slice(hash: &H256, bytes: &[u8]) -> Result<Code, StoreError> {
    let (bytecode_slice, jumpdests) = decode_bytes(bytes)?;
    let (jumpdests, _was_legacy) = decode_jumpdests(bytecode_slice, jumpdests)?;
    Ok(Code::from_parts_unchecked(*hash, bytecode_slice, jumpdests))
}

/// Decodes a stored bytecode entry for `hash`, if there is one.
fn decode_code(hash: &H256, value: Option<Vec<u8>>) -> Result<Option<Code>, StoreError> {
    let Some(bytes) = value else { return Ok(None) };
    decode_code_slice(hash, &bytes).map(Some)
}

/// Shard count for a sorted, sharded `multi_get` over `n` keys.
fn shard_count(n: usize) -> usize {
    n.div_ceil(KEYS_PER_SHARD).clamp(1, MAX_SHARDS)
}

/// Keys per shard of a batched flat-table read (accounts and storage slots). Every shard of a
/// batch is read at once on the shard-read threads, so smaller shards put more reads in flight:
/// on a cold NVMe disk, 64 to 1 000 scattered keys read 1.3x to 3x faster in 16-key shards than
/// in 256-key ones, and no slower once the disk is saturated.
const FLAT_KEYS_PER_SHARD: usize = 16;

/// Threads that read the shards of batched reads, kept for the life of the process.
const SHARD_READ_THREADS: usize = MAX_SHARDS;

/// Shards waiting for a shard-read thread, across all batches. A batch that finds no room
/// waits for it before it copies the keys of its next shard, so at most
/// `SHARD_READ_THREADS + QUEUED_SHARDS` shards are waiting or being read at any time, however
/// many callers there are.
const QUEUED_SHARDS: usize = MAX_SHARDS;

/// Shards of one batch waiting or being read at a time. The batch hands over its next shard
/// each time one of its shards comes back, so the shard-read threads are shared among the
/// batches in flight and no batch can hold all of them.
const SHARDS_IN_FLIGHT_PER_BATCH: usize = 16;

/// A shard of a batched read, run on a shard-read thread.
type ShardRead = Box<dyn FnOnce() + Send>;

/// What a `multi_get` returns for each of its keys.
type MultiGetResults = Vec<Result<Option<Vec<u8>>, StoreError>>;

/// Read counts of a batched read, scored per shard.
type ReadCounts = ethrex_common::utils::backend_read_metrics::BatchReadCounts;

/// A shard of a batched read and its own read counts.
type ShardOutput<T> = (Vec<Result<T, StoreError>>, ReadCounts);

/// A shard of a batched read, to be run on a shard-read thread.
type Shard<T> = Box<dyn FnOnce() -> ShardOutput<T> + Send>;

thread_local! {
    static ON_SHARD_READ_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
thread_local! {
    /// Makes this test thread run its shards itself, as if no shard-read thread could start.
    static SHARD_READ_THREADS_UNAVAILABLE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// The shards waiting for a shard-read thread, and the room held for shards being built.
struct ShardQueue {
    slots: Mutex<ShardSlots>,
    /// Signalled when a shard is queued.
    queued: Condvar,
    /// Signalled when a shard-read thread takes a shard, or a held room is given back.
    room: Condvar,
}

struct ShardSlots {
    reads: std::collections::VecDeque<ShardRead>,
    /// Room held by batches building their next shard.
    held: usize,
}

static SHARD_QUEUE: ShardQueue = ShardQueue {
    slots: Mutex::new(ShardSlots {
        reads: std::collections::VecDeque::new(),
        held: 0,
    }),
    queued: Condvar::new(),
    room: Condvar::new(),
};

/// Room for one shard in the queue, held until the shard is queued or the room given back.
struct ShardRoom(&'static ShardQueue);

impl ShardQueue {
    fn slots(&self) -> std::sync::MutexGuard<'_, ShardSlots> {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Waits until the queue has room for one more shard, and holds it.
    fn hold_room(&'static self) -> ShardRoom {
        let mut slots = self.slots();
        while slots.reads.len() + slots.held >= QUEUED_SHARDS {
            slots = self
                .room
                .wait(slots)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        slots.held += 1;
        ShardRoom(self)
    }
}

impl ShardRoom {
    /// Queues `read` in the held room.
    fn queue(self, read: ShardRead) {
        let queue = self.0;
        std::mem::forget(self);
        let mut slots = queue.slots();
        slots.held -= 1;
        slots.reads.push_back(read);
        drop(slots);
        queue.queued.notify_one();
    }
}

impl Drop for ShardRoom {
    fn drop(&mut self) {
        self.0.slots().held -= 1;
        self.0.room.notify_one();
    }
}

/// The shard-read threads' queue, once at least one of them runs. They are started on first
/// use; after a start that got none, the next is tried at most a second later.
fn shard_queue() -> Option<&'static ShardQueue> {
    static STARTED: AtomicUsize = AtomicUsize::new(0);
    static LAST_START: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    if STARTED.load(Ordering::Acquire) > 0 {
        return Some(&SHARD_QUEUE);
    }
    let mut last_start = LAST_START
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if STARTED.load(Ordering::Acquire) > 0 {
        return Some(&SHARD_QUEUE);
    }
    if last_start.is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(1)) {
        return None;
    }
    *last_start = Some(std::time::Instant::now());
    for i in 0..SHARD_READ_THREADS {
        let spawned = std::thread::Builder::new()
            .name(format!("shard-read-{i}"))
            .spawn(|| serve_shard_reads(&SHARD_QUEUE));
        if spawned.is_err() {
            break;
        }
        STARTED.fetch_add(1, Ordering::Release);
    }
    (STARTED.load(Ordering::Acquire) > 0).then_some(&SHARD_QUEUE)
}

/// A shard-read thread. It lives as long as the process, so it runs its RocksDB batched reads
/// itself.
fn serve_shard_reads(queue: &'static ShardQueue) {
    ethrex_common::utils::pin_current_thread_to_hybrid_workers();
    ON_SHARD_READ_THREAD.set(true);
    #[cfg(feature = "rocksdb")]
    crate::backend::rocksdb::read_batches_on_this_thread();
    let mut slots = queue.slots();
    loop {
        let Some(read) = slots.reads.pop_front() else {
            slots = queue
                .queued
                .wait(slots)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            continue;
        };
        drop(slots);
        queue.room.notify_one();
        // A shard catches its own panic; this keeps the thread serving even if one escaped.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(read));
        slots = queue.slots();
    }
}

/// Runs `count` shards on the shard-read threads, building shard `i` with `shard(i)` only once
/// there is room to queue it, and returns their outputs in order, `None` for a shard that
/// panicked. At most `SHARDS_IN_FLIGHT_PER_BATCH` of them wait or run at a time. The shards run
/// on this thread instead when it is a shard-read thread itself, so a batch nested in a shard
/// never waits on the threads it occupies, or when no shard-read thread can be started.
fn run_shards<T: Send + 'static>(
    count: usize,
    mut shard: impl FnMut(usize) -> Box<dyn FnOnce() -> T + Send>,
) -> Vec<Option<T>> {
    let mut run_here = || -> Vec<Option<T>> {
        (0..count)
            .map(|i| std::panic::catch_unwind(std::panic::AssertUnwindSafe(shard(i))).ok())
            .collect()
    };
    #[cfg(test)]
    if SHARD_READ_THREADS_UNAVAILABLE.get() {
        return run_here();
    }
    if count <= 1 || ON_SHARD_READ_THREAD.get() {
        return run_here();
    }
    let Some(queue) = shard_queue() else {
        return run_here();
    };
    let (done, outputs) = std::sync::mpsc::channel();
    let mut ordered: Vec<Option<T>> = (0..count).map(|_| None).collect();
    let mut next = 0;
    let mut in_flight = 0;
    while next < count || in_flight > 0 {
        while next < count && in_flight < SHARDS_IN_FLIGHT_PER_BATCH {
            let room = queue.hold_room();
            let read = shard(next);
            let (done, index) = (done.clone(), next);
            room.queue(Box::new(move || {
                let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)).ok();
                let _ = done.send((index, output));
            }));
            next += 1;
            in_flight += 1;
        }
        // Every queued shard sends its output, and `done` lives until this loop ends.
        let Ok((index, output)) = outputs.recv() else {
            break;
        };
        if let Some(slot) = ordered.get_mut(index) {
            *slot = output;
        }
        in_flight -= 1;
    }
    ordered
}

/// Puts the outputs of the shards `keys` was split into back in key order; each key of a
/// shard that panicked gets an error naming `what`.
fn ordered_shard_outputs<T>(
    shard_keys: impl Iterator<Item = usize>,
    outputs: Vec<Option<ShardOutput<T>>>,
    what: &'static str,
) -> ShardOutput<T> {
    let mut all = Vec::new();
    let mut counts = ReadCounts::ZERO;
    for (keys, output) in shard_keys.zip(outputs) {
        match output {
            Some((part, shard_counts)) => {
                counts = counts.merge(shard_counts);
                all.extend(part);
            }
            None => all.extend(
                (0..keys).map(|_| Err(StoreError::Custom(format!("{what} shard panicked")))),
            ),
        }
    }
    (all, counts)
}

/// `multi_get` of the sorted `keys` in `table`, with its read counts when `measure_io` is set.
fn timed_multi_get(
    read_view: &dyn StorageReadView,
    table: &'static str,
    keys: &[&[u8]],
    measure_io: bool,
) -> (MultiGetResults, ReadCounts) {
    let start = measure_io.then(std::time::Instant::now);
    let values = read_view.multi_get(table, keys);
    let counts = start.map_or(ReadCounts::ZERO, |start| {
        ReadCounts::from_batch(start.elapsed(), keys.len())
    });
    (values, counts)
}

/// `multi_get` of the sorted `keys` in `table`, in contiguous `FLAT_KEYS_PER_SHARD`-key shards
/// read at once on the shard-read threads. Adjacent keys stay in one shard and share RocksDB
/// blocks. The results are in key order, and each shard's read counts are scored on their own.
/// Callers treat a failed batch read as best-effort.
fn sharded_flat_multi_get(
    read_view: &Arc<dyn StorageReadView>,
    table: &'static str,
    keys: &[&[u8]],
    measure_io: bool,
    what: &'static str,
) -> (MultiGetResults, ReadCounts) {
    if keys.len() <= FLAT_KEYS_PER_SHARD {
        return timed_multi_get(read_view.as_ref(), table, keys, measure_io);
    }
    let shards: Vec<&[&[u8]]> = keys.chunks(FLAT_KEYS_PER_SHARD).collect();
    let outputs = run_shards(shards.len(), |i| {
        let shard: Vec<Vec<u8>> = shards[i].iter().map(|key| key.to_vec()).collect();
        let read_view = Arc::clone(read_view);
        Box::new(move || {
            let keys: Vec<&[u8]> = shard.iter().map(Vec::as_slice).collect();
            timed_multi_get(read_view.as_ref(), table, &keys, measure_io)
        }) as Shard<Option<Vec<u8>>>
    });
    ordered_shard_outputs(shards.iter().map(|shard| shard.len()), outputs, what)
}

/// Ceiling on the RocksDB shared block cache: 12 GiB.
///
/// This cache holds both data blocks AND the index/bloom-filter blocks for every
/// open SST file (because we enable `cache_index_and_filter_blocks`), so its size
/// is the effective upper bound on RocksDB's resident memory footprint. 12 GiB
/// keeps the filter/index working set resident plus hot EVM state; a sweep on a
/// synced mainnet node (32 GiB cap) found 8-16 GiB all keep up with head-following,
/// with larger giving no gain (the OS page cache backstops the uncompressed state
/// CFs) and ~8 GiB the floor where the filter set starts to thrash.
pub const MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES: usize = 12 * 1024 * 1024 * 1024;

/// Floor on the RocksDB shared block cache: 512 MiB. Below this the per-SST
/// index and filter blocks no longer stay resident and every trie read pays an
/// extra disk seek, which is worse than the memory it saves. Applied even when
/// it exceeds [`ROCKSDB_BLOCK_CACHE_MEMORY_PERCENT`] of a very small host, and
/// even when it exceeds the detected limit outright: a node given less than this
/// much memory cannot follow the chain anyway, so the floor is the more useful
/// failure mode than a cache too small to hold the filters.
pub const MIN_ROCKSDB_BLOCK_CACHE_SIZE_BYTES: usize = 512 * 1024 * 1024;

/// Share of the host's (or cgroup's) memory the block cache may claim by default.
///
/// The rest has to cover the in-memory trie-layer backlog, block execution, the
/// mempool, peer buffers and allocator slack, so the cache cannot have most of the
/// machine. At 40% a 32 GiB host lands on the 12 GiB ceiling and a 16 GiB host gets
/// ~6.4 GiB — under the ~8 GiB thrash floor, but that is the memory-constrained
/// tradeoff the ceiling's docs describe, and it leaves the node room not to be
/// OOM-killed.
pub const ROCKSDB_BLOCK_CACHE_MEMORY_PERCENT: usize = 40;

/// Default RocksDB shared block cache size, derived from the memory this process
/// is actually allowed to use.
///
/// A fixed default cannot serve both a 64 GiB validator and a 16 GiB CI runner: the
/// ceiling alone is 71% of a 16 GiB host, which leaves no headroom for the rest of
/// the node. Sizes to [`ROCKSDB_BLOCK_CACHE_MEMORY_PERCENT`] of the detected limit —
/// the smaller of physical memory and the cgroup limit, so a container is sized
/// against its own allowance rather than the machine it lands on — clamped to
/// [`MIN_ROCKSDB_BLOCK_CACHE_SIZE_BYTES`] ..=
/// [`MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES`]. Falls back to the ceiling when the limit
/// cannot be detected, preserving the previous behavior.
pub fn default_rocksdb_block_cache_size() -> usize {
    let physical = physical_memory_bytes();
    let cgroup = cgroup_memory_limit_bytes();
    let limit = [physical, cgroup].into_iter().flatten().min();
    let size = rocksdb_block_cache_size_for(limit);
    // The cache size used to be a knowable constant; now it depends on the
    // environment, on a code path that exists because a mis-sized cache was
    // only ever discovered via an OOM kill. Leave the whole derivation in the
    // log: which detector won, what it read, and what that resolved to.
    let source = match (physical, cgroup) {
        (None, None) => "undetected, falling back to the ceiling",
        (Some(_), None) => "physical memory",
        (None, Some(_)) => "cgroup limit",
        (Some(p), Some(c)) => {
            if c <= p {
                "cgroup limit"
            } else {
                "physical memory"
            }
        }
    };
    info!(
        detected_limit_bytes = ?limit,
        source,
        cache_bytes = size,
        "sized RocksDB block cache"
    );
    size
}

/// Pure part of [`default_rocksdb_block_cache_size`]: the clamp, with the detected
/// memory limit supplied by the caller. `None` means detection failed.
pub fn rocksdb_block_cache_size_for(memory_limit: Option<usize>) -> usize {
    let Some(limit) = memory_limit else {
        return MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES;
    };
    (limit.saturating_mul(ROCKSDB_BLOCK_CACHE_MEMORY_PERCENT) / 100).clamp(
        MIN_ROCKSDB_BLOCK_CACHE_SIZE_BYTES,
        MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES,
    )
}

/// `MemTotal` from `/proc/meminfo`, in bytes.
fn physical_memory_bytes() -> Option<usize> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kib: usize = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    kib.checked_mul(1024)
}

/// The cgroup memory limit that applies to this process, in bytes: `memory.max`
/// under cgroup v2, falling back to `memory.limit_in_bytes` under v1. Both report
/// "no limit" out of band — v2 with the literal `max`, v1 with a sentinel near
/// `u64::MAX` — which yields `None` here (v1's sentinel simply exceeds any real
/// `MemTotal`, so the `min` above discards it).
///
/// The limit may sit on any cgroup between the one the process belongs to and the
/// mount root — a systemd slice, a Kubernetes pod's parent, an outer container — and
/// the mount root itself is usually unlimited, so reading the root alone would miss
/// it. The process's own cgroup comes from `/proc/self/cgroup` and every level up to
/// the root is read, with the smallest limit winning.
fn cgroup_memory_limit_bytes() -> Option<usize> {
    let cgroups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let v2 = cgroups
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .and_then(|relative| {
            cgroup_limit_up_to_root(Path::new("/sys/fs/cgroup"), relative, "memory.max")
        });
    v2.or_else(|| {
        let relative = cgroups.lines().find_map(|line| {
            // `hierarchy-ID:controller-list:cgroup-path`
            let mut fields = line.splitn(3, ':');
            let controllers = fields.nth(1)?;
            let path = fields.next()?;
            controllers
                .split(',')
                .any(|controller| controller == "memory")
                .then_some(path)
        })?;
        cgroup_limit_up_to_root(
            Path::new("/sys/fs/cgroup/memory"),
            relative,
            "memory.limit_in_bytes",
        )
    })
}

/// Smallest value of `file` across `<mount>/<relative>` and each of its ancestors up
/// to `mount`, skipping levels whose file is absent or reports no limit.
fn cgroup_limit_up_to_root(mount: &Path, relative: &str, file: &str) -> Option<usize> {
    let mut dir = mount.join(relative.trim_start_matches('/'));
    let mut limit: Option<usize> = None;
    loop {
        if let Some(value) = std::fs::read_to_string(dir.join(file))
            .ok()
            .and_then(|contents| contents.trim().parse::<usize>().ok())
        {
            limit = Some(limit.map_or(value, |current| current.min(value)));
        }
        if dir == mount || !dir.pop() {
            return limit;
        }
    }
}

/// Tunable configuration for [`Store::new_with_config`] and related constructors.
///
/// Use [`StoreConfig::default()`] for production-tuned defaults; callers that
/// don't need to override anything should keep calling [`Store::new`] directly.
#[derive(Debug, Clone, Copy)]
pub struct StoreConfig {
    /// Size in bytes of the RocksDB shared block cache. With
    /// `cache_index_and_filter_blocks` enabled (the ethrex default), this is
    /// the effective ceiling on RocksDB's resident memory. Ignored for
    /// in-memory backends.
    pub rocksdb_block_cache_size: usize,
    /// Byte budget of the bytecode cache. `None` keeps [`CODE_CACHE_MAX_SIZE`].
    pub code_cache_size: Option<u64>,
    /// Bound on the persist worker's channel: number of staged (acked) live
    /// messages whose flush may still be in flight. Once full, the next send
    /// blocks — that is the backpressure that throttles `newPayload`.
    /// Clamped to `max(1)` at construction (0 would make a rendezvous channel).
    pub persist_channel_capacity: usize,
}

impl StoreConfig {
    /// Every tuned default except the block cache, which the caller supplies.
    /// An explicit cache size must come through here rather than overwriting a
    /// [`StoreConfig::default()`], which would run (and log) the memory
    /// detection only to discard its result.
    pub fn with_rocksdb_block_cache_size(rocksdb_block_cache_size: usize) -> Self {
        Self {
            rocksdb_block_cache_size,
            code_cache_size: None,
            persist_channel_capacity: DEFAULT_PERSIST_CHANNEL_CAPACITY,
        }
    }
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self::with_rocksdb_block_cache_size(default_rocksdb_block_cache_size())
    }
}

/// Control messages for the FlatKeyValue generator
#[derive(Debug)]
enum FKVGeneratorControlMessage {
    /// Pause generation. The generator answers on the channel once it holds no batch it
    /// could still commit, so the sender's next read of the frontier and of the flat tables
    /// sees everything the generator will write before the next `Continue`.
    Stop(std::sync::mpsc::SyncSender<()>),
    Continue,
}

/// The flat-key-value generator's control channel, with the in-memory frontier and
/// completion flag that readers use, which commits may lower.
#[derive(Clone, Debug)]
struct FlatKeyValueControl {
    tx: SyncSender<FKVGeneratorControlMessage>,
    /// [`Store::last_computed_flatkeyvalue`].
    frontier: Arc<RwLock<Vec<u8>>>,
    /// [`Store::fkv_complete`].
    complete: Arc<std::sync::atomic::AtomicBool>,
    /// Moves whenever flat rows a reader may already trust can go away: when the frontier
    /// is lowered or reloaded, and after a commit that deleted flat rows has landed. A read
    /// that trusts the flat tables without binding a snapshot loads it before it looks at
    /// the completion flag or the frontier and again after its last disk read, and is taken
    /// again if it moved (`Store::retry_on_flat_change`): a second look at the flag could
    /// miss a lowering and the rebuild that followed.
    epoch: Arc<std::sync::atomic::AtomicU64>,
}

impl FlatKeyValueControl {
    fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    fn bump_epoch(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// Pauses the generator and waits until it has parked (see
    /// [`FKVGeneratorControlMessage::Stop`]). Returns at once when no generator runs.
    fn stop(&self) {
        let (parked_tx, parked_rx) = sync_channel(1);
        if self
            .tx
            .send(FKVGeneratorControlMessage::Stop(parked_tx))
            .is_ok()
        {
            // An error means the generator dropped the message unanswered as it exited,
            // which it does only after its last commit.
            let _ = parked_rx.recv();
        }
    }

    /// Lets a stopped generator go on, or start.
    fn resume(&self) {
        let _ = self.tx.send(FKVGeneratorControlMessage::Continue);
    }

    /// Stops the generator until the returned guard drops, which resumes it, whatever path
    /// the caller leaves by.
    fn pause(&self) -> PausedGenerator<'_> {
        self.stop();
        PausedGenerator(self)
    }

    /// Lowers the frontier readers trust the flat tables up to, to `to`, so keys past it are
    /// read off the trie. Never raises it: only the generator does, as it writes the keys.
    fn lower_frontier(&self, to: &[u8]) -> Result<(), StoreError> {
        let mut frontier = self.frontier.write().map_err(|_| StoreError::LockError)?;
        if to < frontier.as_slice() {
            // The flag first: a reader that still sees it set loaded the epoch before this.
            self.complete.store(false, Ordering::SeqCst);
            *frontier = to.to_vec();
            self.bump_epoch();
        }
        Ok(())
    }

    /// Sets the frontier readers trust to the one on disk, undoing a lowering that no
    /// commit carried to disk.
    fn reload_frontier(&self, backend: &dyn StorageBackend) -> Result<(), StoreError> {
        let on_disk = backend
            .begin_read()?
            .get(MISC_VALUES, "last_written".as_bytes())?;
        let complete = on_disk.as_deref() == Some([0xff].as_slice());
        let mut frontier = self.frontier.write().map_err(|_| StoreError::LockError)?;
        *frontier = match on_disk {
            _ if complete => vec![0xff; 64],
            Some(key) => key,
            None => vec![0u8; 64],
        };
        self.complete.store(complete, Ordering::SeqCst);
        self.bump_epoch();
        Ok(())
    }
}

/// A paused flat-key-value generator; resumes it when dropped.
struct PausedGenerator<'a>(&'a FlatKeyValueControl);

impl Drop for PausedGenerator<'_> {
    fn drop(&mut self) {
        self.0.resume();
    }
}

/// The flat-key-value key that a key read off the journal or an overlay as the point to
/// regenerate the flat tables from stands for: any key shorter than an account path stands
/// for none generated, as an absent frontier does.
fn flat_regeneration_frontier(key: &[u8]) -> Vec<u8> {
    if key.len() < 64 {
        vec![0u8; 64]
    } else {
        key.to_vec()
    }
}

/// Byte budget for the in-memory bytecode cache.
///
/// Bytecode is a small fraction of the working set next to trie nodes and flat
/// key-values (which the RocksDB block cache serves), but a cold code read costs a
/// blob-file fetch plus decompression, so caching contracts pays for itself.
///
/// 2 GiB holds ~29k max-size contracts: a 64 KiB contract (EIP-7954) is accounted
/// at ~72 KiB, its padded bytecode plus the 8 KiB jumpdest bitmap. Entries never
/// expire and every read that misses inserts (block execution, snap `GetByteCodes`
/// serving, `eth_getCode`, `eth_call`), so a long-running node fills the budget.
/// Each entry is also charged [`CODE_CACHE_ENTRY_OVERHEAD`] for its map slot and
/// buffer headers, so small contracts cannot hold the cache far over its budget.
const CODE_CACHE_MAX_SIZE: u64 = 2 * 1024 * 1024 * 1024;

/// Entry bound for [`Store::code_metadata_cache`], derived from a 16 MiB ceiling at the
/// ~64 B an `LruCache` entry costs (32 B key + 8 B value + list/table overhead). The
/// ~262k lengths it keeps cover every code the 2 GiB code cache can hold while cached
/// contracts average at least 8 KiB (~10.5 KiB on mainnet). A cache of smaller ones,
/// such as EIP-7702 delegations, holds more codes than that, and `EXTCODESIZE` on
/// those falls through to `ACCOUNT_CODE_METADATA`. The bound caps what an
/// `EXTCODESIZE` sweep over unique contracts can pin.
const CODE_METADATA_CACHE_MAX_ENTRIES: usize = (16 * 1024 * 1024) / 64;

/// Key used to persist the `flushed_upto` block number in `MISC_VALUES`.
const FLUSHED_UPTO_KEY: &[u8] = b"bodies_flushed_upto";

/// `MISC_VALUES` marker, written by the v4 → v5 migration: the flat tables were written by
/// a binary whose storage wipes left flat rows behind, and whether to regenerate them is
/// still to be decided (see `Store::regenerate_flat_tables_from_before_wipe_fix`).
pub(crate) const FLAT_STORAGE_WIPES_PENDING_KEY: &[u8] = b"flat_storage_wipes_pending";

/// Single key under which the bounded list of bad blocks is stored in `BAD_BLOCKS`.
const BAD_BLOCKS_KEY: &[u8] = b"bad_blocks";

/// Maximum number of bad blocks retained for `debug_getBadBlocks`.
const MAX_BAD_BLOCKS: usize = 16;

/// Heap bytes a [`CodeCache`] entry costs beyond [`Code::size`]: its slot in the map's
/// entry vector and index, and the headers of the two shared buffers. Measured at 126 to
/// 133 bytes requested per entry, before the allocator rounds them up to its size classes.
/// Without it, a cache full of small contracts held nearly twice its budget (1.87x at 32
/// bytes).
const CODE_CACHE_ENTRY_OVERHEAD: u64 = 160;

/// Bytecode cache that evicts a uniformly random entry when over budget.
///
/// Not LRU on purpose: blocks can walk the same set of contracts over and over, and
/// once that set outgrows the budget an LRU evicts every entry just before its next
/// use, so the hit rate collapses to zero. A random victim has no such pathology: with
/// a set 1.25x the budget about 62% of the reads still hit, and the hit rate shrinks
/// gradually as the set grows instead of falling off a cliff.
///
/// Seeded: entries outlive the block that loaded them, and a deployer can grind its code
/// hash into a chosen bucket (see `ethrex_common::seeded_hash`).
struct CodeCache {
    entries: IndexMap<H256, Code, SeededState>,
    cache_size: u64,
    max_size: u64,
    /// xorshift64* state; seeded per process so the victims cannot be predicted.
    rng: u64,
}

// Not derived: `Store` derives `Debug`, and a derived impl here would format every cached
// bytecode (up to the whole budget) and the RNG state.
impl std::fmt::Debug for CodeCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodeCache")
            .field("len", &self.entries.len())
            .field("cache_size", &self.cache_size)
            .field("max_size", &self.max_size)
            .finish_non_exhaustive()
    }
}

impl Default for CodeCache {
    fn default() -> Self {
        Self {
            entries: IndexMap::default(),
            cache_size: 0,
            max_size: CODE_CACHE_MAX_SIZE,
            // xorshift must not start at zero.
            rng: std::collections::hash_map::RandomState::new().hash_one(0u64) | 1,
        }
    }
}

impl CodeCache {
    /// What one cached `code` costs against `max_size`.
    fn entry_size(code: &Code) -> u64 {
        (code.size() as u64).saturating_add(CODE_CACHE_ENTRY_OVERHEAD)
    }

    fn get(&self, code_hash: &H256) -> Result<Option<Code>, StoreError> {
        Ok(self.entries.get(code_hash).cloned())
    }

    fn contains(&self, code_hash: &H256) -> bool {
        self.entries.contains_key(code_hash)
    }

    fn insert(&mut self, code: &Code) -> Result<(), StoreError> {
        // A hash already cached must not be added to `cache_size` again, or the counter
        // drifts up permanently and evicts entries that fit.
        if self.entries.contains_key(&code.hash) {
            return Ok(());
        }
        // An entry larger than the whole budget would hold the cache over it, so it is
        // not cached; the caller already has its copy.
        let size = Self::entry_size(code);
        if size > self.max_size {
            return Ok(());
        }

        // Evicting before the insert keeps the new entry out of the draw, so it stays
        // cached for the caller about to read it and every victim is equally likely.
        while self.cache_size + size > self.max_size && !self.entries.is_empty() {
            let victim = (self.next_random() % self.entries.len() as u64) as usize;
            if let Some((_, evicted)) = self.entries.swap_remove_index(victim) {
                self.cache_size -= Self::entry_size(&evicted);
            }
        }
        self.cache_size += size;
        self.entries.insert(code.hash, code.clone());

        let cache_len = self.entries.len();
        let current_size = self.cache_size;
        debug!(
            "[ACCOUNT CODE CACHE] cache elements (): {cache_len}, total size: {current_size} bytes"
        );
        Ok(())
    }

    fn next_random(&mut self) -> u64 {
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        self.rng.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

/// Commits of trie layers to disk, so a reader can tell whether the layer cache it cloned and
/// the disk it reads describe the same state.
#[derive(Debug, Default)]
struct TrieCommits(Mutex<TrieCommitMarker>);

/// Where commits of trie layers stand, read and changed as one value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TrieCommitMarker {
    /// Even while no commit is in progress. Made odd just before a commit's first write to disk
    /// and even again once its layers are gone from the layer cache.
    generation: u64,
    /// The root the commit in progress writes up to; meaningful only while `generation` is odd.
    committing: H256,
}

/// A commit of trie layers in progress; ends when dropped.
struct TrieCommitInProgress<'a>(&'a TrieCommits);

impl TrieCommits {
    fn lock(&self) -> std::sync::MutexGuard<'_, TrieCommitMarker> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Marks a commit of the layers up to `root` as in progress until the returned guard drops.
    fn begin(&self, root: H256) -> TrieCommitInProgress<'_> {
        let mut marker = self.lock();
        marker.generation += 1;
        marker.committing = root;
        TrieCommitInProgress(self)
    }

    fn marker(&self) -> TrieCommitMarker {
        *self.lock()
    }
}

impl Drop for TrieCommitInProgress<'_> {
    fn drop(&mut self) {
        self.0.lock().generation += 1;
    }
}

impl TrieCommitMarker {
    /// Whether a layer cache and a disk snapshot taken while the marker went from `self` to
    /// `end` describe one state for a read at a root whose layer chain passes through a root
    /// when `passes_through` says so: no commit started or ended in between, and either none
    /// was in progress or the root's chain passes through the root that commit writes up to.
    fn binds_one_state(self, end: Self, passes_through: impl FnOnce(H256) -> bool) -> bool {
        self == end && (self.generation.is_multiple_of(2) || passes_through(self.committing))
    }
}

/// Main storage interface for the ethrex client.
///
/// `Store` is `Clone` and thread-safe; all clones share the same backend and
/// caches via `Arc`. Reads consult an in-memory block-data buffer before disk
/// so not-yet-flushed blocks are always visible.
#[derive(Debug, Clone)]
pub struct Store {
    /// Path to the database directory.
    db_path: PathBuf,
    /// Storage backend (InMemory or RocksDB).
    backend: Arc<dyn StorageBackend>,
    /// Chain configuration (fork schedule, chain ID, etc.).
    chain_config: ChainConfig,
    /// Cache for trie nodes from recent blocks.
    trie_cache: Arc<RwLock<Arc<TrieLayerCache>>>,
    /// Commits of `trie_cache` layers to disk.
    trie_commits: Arc<TrieCommits>,
    /// Channel for controlling the FlatKeyValue generator background task.
    flatkeyvalue_control_tx: FlatKeyValueControl,
    /// In-memory overlay of block data not yet flushed to disk.
    block_data_buffer: Arc<RwLock<BlockDataBuffer>>,
    /// Channel to the single persist worker (`apply_updates` → `PersistMessage::Block`,
    /// `wait_for_persistence_idle` → `PersistMessage::Ping`). Held behind `Mutex<Option<...>>`
    /// so [`Store::shutdown`] atomically closes new submissions and queues `Shutdown` with
    /// respect to concurrent `apply_updates` calls.
    persist_tx: Arc<Mutex<Option<std::sync::mpsc::SyncSender<PersistMessage>>>>,
    /// Deferred error from the most recent asynchronous flush/trie-phase1 on the persist
    /// worker; drained on the next `apply_updates`, `Ping`, or `Shutdown` so live-path
    /// disk failures are never silently dropped.
    last_flush_error: Arc<Mutex<Option<StoreError>>>,
    /// Roots whose trie diff-layer is being built but not yet installed in
    /// `trie_cache`. Trie opens block on these so a just-added block's state is
    /// never read as stale before its layer lands.
    pending_trie_roots: Arc<PendingTrieRoots>,
    /// Cached latest canonical block header. May be slightly stale, which is
    /// acceptable for RPC "latest" queries and sync operations.
    latest_block_header: LatestBlockHeaderCache,
    /// Last computed FlatKeyValue for incremental updates.
    last_computed_flatkeyvalue: Arc<RwLock<Vec<u8>>>,
    /// Latched to `true` once FlatKeyValue generation has durably reached `[0xff]`.
    /// Enables lock-free, zero-allocation direct FlatKeyValue reads on `Store`.
    fkv_complete: Arc<std::sync::atomic::AtomicBool>,
    /// `true` iff `INVALID_CHAINS` may hold any entry. On a live node `INVALID_CHAINS` is
    /// almost always empty, so checking this atomic avoids spawning a blocking RocksDB read
    /// transaction on every `engine_newPayload`.
    has_invalid_chains: Arc<std::sync::atomic::AtomicBool>,

    /// Cache for account bytecodes, keyed by the bytecode hash.
    /// Note that we don't remove entries on account code changes, since
    /// those changes already affect the code hash stored in the account, and only
    /// may result in this cache having useless data.
    account_code_cache: Arc<Mutex<CodeCache>>,

    /// Cache for code metadata (code length), keyed by the bytecode hash.
    ///
    /// Bounded: `EXTCODESIZE` reads this on the execution path, so an unbounded map
    /// would grow by one entry per distinct contract ever asked for a length and never
    /// give the memory back. See [`CODE_METADATA_CACHE_MAX_ENTRIES`]. Seeded, like
    /// [`CodeCache`].
    code_metadata_cache: Arc<Mutex<LruCache<H256, CodeMetadata, SeededState>>>,

    /// Serializes concurrent `forkchoice_update` callers so that the cache
    /// update and the DB write transaction remain mutually ordered.
    fcu_lock: Arc<tokio::sync::Mutex<()>>,

    /// Canonical safe-commit state root, computed after each forkchoice update.
    ///
    /// Shared with the [`TrieLayerCache`] so that the Store can update the cell without
    /// replacing the cache Arc. `H256::zero()` means "no safe commit point yet".
    /// Cloning `Store` shares this cell across all clones, which is required and correct.
    safe_commit_root: Arc<RwLock<H256>>,

    /// While set, `forkchoice_update_inner` skips STATE_HISTORY pruning (the
    /// finalized-number update still lands). Set by `Blockchain::enter_reorg` for
    /// the duration of a deep-reorg apply pass: `Overlay::from_journal` reads
    /// journal entries one by one with no snapshot isolation, and syncer-driven
    /// forkchoice updates are not gated by the reorg mutex, so a concurrent
    /// finality advance could otherwise prune entries out from under overlay
    /// construction (spurious `MissingEntry`) or between a case-1 attempt and its
    /// retry. Pruning catches up on the first finality advance after the pass
    /// ends (the pruned range starts at the lowest entry still present).
    journal_pruning_paused: Arc<std::sync::atomic::AtomicBool>,

    /// Signalled when an input of the node's sync status may have changed: the
    /// canonical head, the sync target, the executed head or the synced flag.
    sync_status_changed: Arc<tokio::sync::watch::Sender<()>>,

    background_threads: Arc<ThreadList>,
}

#[derive(Debug, Default)]
struct ThreadList {
    list: Vec<JoinHandle<()>>,
}

impl Drop for ThreadList {
    fn drop(&mut self) {
        for handle in self.list.drain(..) {
            let _ = handle.join();
        }
    }
}

/// Storage trie nodes grouped by account address hash.
///
/// Each entry contains the hashed account address and the trie nodes
/// for that account's storage trie.
pub type StorageTrieNodes = Vec<(H256, Vec<(Nibbles, Vec<u8>)>)>;
type StorageTries = HashMap<Address, (TrieWitness, Trie)>;

/// Storage backend type selection.
///
/// Used when creating a new [`Store`] to specify which backend to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineType {
    /// In-memory storage, non-persistent. Suitable for testing.
    InMemory,
    /// RocksDB storage, persistent. Suitable for production.
    #[cfg(feature = "rocksdb")]
    RocksDB,
}

/// Batch of updates to apply to the store atomically.
///
/// Used during block execution to collect all state changes before
/// committing them to the database in a single transaction.
pub struct UpdateBatch {
    /// New nodes to add to the state trie.
    pub account_updates: Vec<TrieNode>,
    /// Storage trie updates per account (keyed by hashed address).
    pub storage_updates: Vec<(H256, Vec<TrieNode>)>,
    /// Blocks to store.
    pub blocks: Vec<Block>,
    /// Receipts to store, grouped by block hash.
    pub receipts: Vec<(H256, Vec<Receipt>)>,
    /// Contract code updates (code hash -> bytecode).
    pub code_updates: Vec<(H256, Code)>,
    /// Commit gate for this batch's trie layers (independent of `wait_for_flush`).
    ///
    /// - `None`: live path (`newPayload`). The persist worker commits by the canonical
    ///   `head - DB_COMMIT_THRESHOLD` safe-commit root.
    /// - `Some(depth)`: single-canonical-chain execution (batch import, full sync, startup
    ///   state regeneration). The persist worker commits every layer deeper than `depth`
    ///   (see [`Trie::get_commitable_by_depth`]), which bounds resident trie layers to ~`depth`.
    pub commit_depth: Option<usize>,
    /// When the persist worker acks (independent of `commit_depth`).
    ///
    /// - `false`: ack after staging, so the caller's next-block execution overlaps this
    ///   block's disk flush. Used by the live path and the per-block re-execution paths
    ///   (regen / full-sync fallback / import tail) — their memory is already bounded by
    ///   `commit_depth`'s depth gate and the persist channel capacity, so waiting per block
    ///   would only serialize CPU and I/O for no benefit.
    /// - `true`: ack after flush, bounding in-flight work to ~1 message. Used by the bespoke
    ///   batch path, where a single message carries ~1024 blocks (~1 GB of trie diff) and two
    ///   in flight would be a real memory cost.
    pub wait_for_flush: bool,
}

/// A block's historical chain data to backfill below the snap-sync pivot: the
/// (already-canonical) header, its body, and its receipts.
///
/// `index_transactions` controls whether the transaction-lookup index is written
/// for this block; the backfill task drives it from the `--history.transactions`
/// horizon so old blocks can be excluded from the index while still storing their
/// bodies and receipts.
pub struct BackfilledBlock {
    pub header: BlockHeader,
    pub body: BlockBody,
    pub receipts: Vec<Receipt>,
    pub index_transactions: bool,
}

/// Storage trie updates grouped by account address hash.
pub type StorageUpdates = Vec<(H256, Vec<(Nibbles, Vec<u8>)>)>;

/// Collection of account state changes from block execution.
///
/// Contains all the data needed to update the state trie after
/// executing a block: account updates, storage updates, and code deployments.
pub struct AccountUpdatesList {
    /// Root hash of the state trie after applying these updates.
    pub state_trie_hash: H256,
    /// State trie node updates (path -> RLP-encoded node).
    pub state_updates: Vec<(Nibbles, Vec<u8>)>,
    /// Storage trie updates per account.
    pub storage_updates: StorageUpdates,
    /// New contract bytecode deployments.
    pub code_updates: Vec<(H256, Code)>,
}

/// Encodes a tx-location entry as the operand passed to `merge_cf`.
///
/// The operand uses the **same encoding as the stored value** — a
/// `Vec<(BlockNumber, BlockHash, Index)>` with a single element. This is
/// required for an *associative* merge operator: RocksDB folds operands
/// together with PartialMerge (during compaction, without a base value), and
/// the result becomes an operand for a later merge. If the operand format
/// differed from the merge output (e.g. operand = bare tuple, output = Vec),
/// the re-fed result would fail to decode and entries would be silently
/// dropped. Keeping both as `Vec` makes the merge truly associative.
pub(crate) fn encode_tx_location_operand(
    block_number: BlockNumber,
    block_hash: BlockHash,
    index: Index,
) -> Vec<u8> {
    vec![(block_number, block_hash, index)].encode_to_vec()
}

/// Merge function for the `TRANSACTION_LOCATIONS` column family.
///
/// The CF stores `Vec<(BlockNumber, BlockHash, Index)>` keyed by tx hash.
/// Both stored values and operands use this same `Vec` encoding — this
/// associativity requirement is mandatory: RocksDB folds operands together
/// during compaction without a base value (PartialMerge), then feeds that
/// result back into a later merge. A differing format would silently drop
/// entries. See `encode_tx_location_operand`.
///
/// Within the fold, a later entry with the same `block_hash` replaces an
/// earlier one (reorg dedupe). On decode failure the merge returns `None`
/// so RocksDB surfaces a corruption error rather than silently dropping
/// locations.
///
/// Merge instead of read-modify-write avoids the ~5–20 ms/block per-tx point
/// lookup on the write path; consolidation is deferred to compaction or the
/// next read.
pub fn tx_locations_merge(
    existing: Option<&[u8]>,
    operands: impl IntoIterator<Item = impl AsRef<[u8]>>,
) -> Option<Vec<u8>> {
    // Fold one RLP-encoded `Vec` chunk into `list`, deduping by block_hash
    // (later entry wins). Returns false on decode failure so the caller can
    // abort the whole merge.
    fn fold_chunk(
        list: &mut Vec<(BlockNumber, BlockHash, Index)>,
        bytes: &[u8],
        what: &str,
    ) -> bool {
        match <Vec<(BlockNumber, BlockHash, Index)>>::decode(bytes) {
            Ok(entries) => {
                for (bn, bh, idx) in entries {
                    list.retain(|(_, existing_bh, _)| *existing_bh != bh);
                    list.push((bn, bh, idx));
                }
                true
            }
            Err(e) => {
                error!(
                    "tx_locations_merge: failed to decode {what} ({} bytes): {e}; \
                     aborting merge to avoid silent data loss",
                    bytes.len()
                );
                false
            }
        }
    }

    let mut list: Vec<(BlockNumber, BlockHash, Index)> = Vec::new();

    // Order matters: RocksDB delivers operands oldest-first.
    if let Some(bytes) = existing
        && !fold_chunk(&mut list, bytes, "existing value")
    {
        return None;
    }
    for op in operands {
        if !fold_chunk(&mut list, op.as_ref(), "operand") {
            return None;
        }
    }
    Some(list.encode_to_vec())
}

impl Store {
    /// Block until the persist worker has fully processed all previously-sent
    /// `Block` messages (staged, trie-layer built, flushed, evicted).
    ///
    /// Uses an ack-based `Ping` rather than a bare send because the channel is
    /// buffered — a bare send proves nothing about prior message completion. The
    /// worker is FIFO, so it handles the `Ping` only after every earlier `Block`
    /// is done.
    ///
    /// Concurrent-producer caveat: if another thread sends a `Block` after the
    /// `Ping` is enqueued, that block may not be flushed by the time this returns.
    pub async fn wait_for_persistence_idle(&self) -> Result<(), StoreError> {
        let persist_tx = self.persist_tx.clone();
        tokio::task::spawn_blocking(move || {
            let (ack_tx, ack_rx) = sync_channel::<Result<(), StoreError>>(1);
            {
                let guard = persist_tx.lock().map_err(|_| StoreError::LockError)?;
                let tx = guard.as_ref().ok_or_else(|| {
                    StoreError::Custom(
                        "wait_for_persistence_idle send: store is shut down".to_string(),
                    )
                })?;
                tx.send(PersistMessage::Ping(ack_tx)).map_err(|e| {
                    StoreError::Custom(format!("wait_for_persistence_idle send: {e}"))
                })?;
            }
            ack_rx
                .recv()
                .map_err(|e| StoreError::Custom(format!("wait_for_persistence_idle ack: {e}")))?
        })
        .await
        .map_err(|e| StoreError::Custom(format!("wait_for_persistence_idle join: {e}")))?
    }

    /// Flushes all in-memory state to disk for a clean shutdown.
    ///
    /// Sends a `Shutdown` handshake to the persist worker, which (being FIFO)
    /// first drains every queued `Block`, then force-flushes the block-data
    /// buffer to disk. Once the worker acks, this syncs the backend (memtables +
    /// WAL) so the next process start needs no WAL recovery.
    ///
    /// The in-memory trie diff-layers are intentionally *not* force-committed.
    /// The on-disk trie is a single-version, path-based store, so folding the
    /// non-finalized tail into it would leave a post-restart reorg unable to
    /// reconstruct the overwritten ancestor state (the node would wedge). The
    /// recent (< `DB_COMMIT_THRESHOLD`) layers are dropped and re-executed on the
    /// next start from the deep, reorg-safe on-disk base — exactly as after any
    /// restart today.
    ///
    /// After this returns the persist worker has exited; the store must not be
    /// used for further writes. Idempotent only in the sense that a second call
    /// errors on the closed channel — call it exactly once, on shutdown.
    pub async fn shutdown(&self) -> Result<(), StoreError> {
        let persist_tx = self.persist_tx.clone();
        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || {
            let (ack_tx, ack_rx) = sync_channel::<Result<(), StoreError>>(1);
            {
                // Atomically close future submissions and enqueue `Shutdown` under the
                // same lock `apply_updates` holds while staging + sending, so no block
                // can ever be accepted after `Shutdown` is queued.
                let mut guard = persist_tx.lock().map_err(|_| StoreError::LockError)?;
                let tx = guard.take().ok_or_else(|| {
                    StoreError::Custom("shutdown send: store already shut down".to_string())
                })?;
                tx.send(PersistMessage::Shutdown { ack: ack_tx })
                    .map_err(|e| StoreError::Custom(format!("shutdown send: {e}")))?;
            }
            ack_rx
                .recv()
                .map_err(|e| StoreError::Custom(format!("shutdown ack: {e}")))??;
            // Worker has flushed block data to the WAL/memtables; make it durable
            // and recovery-free.
            backend.flush()
        })
        .await
        .map_err(|e| StoreError::Custom(format!("shutdown join: {e}")))?
    }

    /// Add a block in a single transaction.
    /// This will store -> BlockHeader, BlockBody, BlockTransactions, BlockNumber.
    pub async fn add_block(&self, block: Block) -> Result<(), StoreError> {
        self.add_blocks(vec![block]).await
    }

    /// Add a batch of blocks in a single transaction.
    /// This will store -> BlockHeader, BlockBody, BlockTransactions, BlockNumber.
    pub async fn add_blocks(&self, blocks: Vec<Block>) -> Result<(), StoreError> {
        let db = self.backend.clone();
        tokio::task::spawn_blocking(move || {
            let mut tx = db.begin_write()?;

            for block in blocks {
                write_block_data(
                    tx.as_mut(),
                    block.header.number,
                    block.hash(),
                    &block.header,
                    &block.body,
                )?;
            }

            tx.commit()
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Task panicked: {}", e)))?
    }

    /// Add block header
    pub async fn add_block_header(
        &self,
        block_hash: BlockHash,
        block_header: BlockHeader,
    ) -> Result<(), StoreError> {
        let hash_key = block_hash.encode_to_vec();
        let header_value = BlockHeaderRLP::from(block_header).into_vec();
        self.write_async(HEADERS, hash_key, header_value).await
    }

    /// Add a batch of block headers
    pub async fn add_block_headers(
        &self,
        block_headers: Vec<BlockHeader>,
    ) -> Result<(), StoreError> {
        let mut txn = self.backend.begin_write()?;

        for header in block_headers {
            let block_hash = header.hash();
            let block_number = header.number;
            let hash_key = block_hash.encode_to_vec();
            let header_value = BlockHeaderRLP::from(header).into_vec();

            txn.put(HEADERS, &hash_key, &header_value)?;

            let number_key = block_number.to_le_bytes().to_vec();
            txn.put(BLOCK_NUMBERS, &hash_key, &number_key)?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Obtain canonical block header
    pub fn get_block_header(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<BlockHeader>, StoreError> {
        let latest = self.latest_block_header.get();
        if block_number == latest.number {
            return Ok(Some((*latest).clone()));
        }
        // Resolve the canonical hash, then read through the buffer-aware by-hash
        // path so a canonical-but-still-buffered block is visible (mirrors
        // `get_block_body`). `load_block_header` is disk-only and would return
        // `None` for a block whose header has not been flushed yet.
        let Some(block_hash) = self.get_canonical_block_hash_sync(block_number)? else {
            return Ok(None);
        };
        self.get_block_header_by_hash(block_hash)
    }

    /// Add block body
    pub async fn add_block_body(
        &self,
        block_hash: BlockHash,
        block_body: BlockBody,
    ) -> Result<(), StoreError> {
        let hash_key = block_hash.encode_to_vec();
        let body_value = BlockBodyRLP::from(block_body).into_vec();
        self.write_async(BODIES, hash_key, body_value).await
    }

    /// Backfill historical chain data for a contiguous range of already-canonical
    /// blocks (bodies, receipts, and optionally the transaction-lookup index),
    /// then lower `earliest_block_number` to `new_earliest` — all in one write
    /// transaction.
    ///
    /// This is the storage half of `--history.chain` backfill. It does NOT touch
    /// state, the trie layer cache, or fork choice: the headers and canonical
    /// mapping already exist from snap-sync header backfill, so only the
    /// body / receipt / tx-index tables are filled. Writing the data and advancing
    /// the frontier atomically preserves the invariant that every block in
    /// `[earliest_block_number, head]` has a stored body — a crash mid-batch
    /// leaves both the data and the frontier unchanged, so resume never skips a
    /// hole.
    ///
    /// `new_earliest` must be the lowest block number covered by `blocks` (the
    /// bottom of the contiguous filled range); the caller fills downward without
    /// gaps.
    pub async fn add_backfilled_blocks(
        &self,
        blocks: Vec<BackfilledBlock>,
        new_earliest: BlockNumber,
    ) -> Result<(), StoreError> {
        // The frontier block is already stored, and indexed if it is a snap pivot.
        // `earliest` and the floor are read outside the write transaction: backfill is
        // their only writer once the node is synced, and it writes one batch at a time.
        let earliest = self
            .read_chain_data_block_number(ChainDataIndex::EarliestBlockNumber)
            .await?
            .unwrap_or(BlockNumber::MAX);
        let unindexed_top = blocks
            .iter()
            .filter(|block| {
                !block.index_transactions
                    && !block.body.transactions.is_empty()
                    && block.header.number < earliest
            })
            .map(|block| block.header.number)
            .max();
        let mut tx_index_floor = None;
        if let Some(top) = unindexed_top {
            let floor = top.saturating_add(1);
            let current = self.get_tx_index_floor().await?;
            tx_index_floor = Some(current.map_or(floor, |current| current.max(floor)));
        }
        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || {
            let mut txn = backend.begin_write()?;
            for block in &blocks {
                let hash = block.header.hash();
                let hash_key = hash.encode_to_vec();
                txn.put(
                    BODIES,
                    &hash_key,
                    &BlockBodyRLP::from(block.body.clone()).into_vec(),
                )?;
                for (index, receipt) in block.receipts.iter().enumerate() {
                    txn.put(
                        RECEIPTS_V2,
                        &receipt_key(&hash, index as u64),
                        &receipt.encode_storage(),
                    )?;
                }
                if block.index_transactions {
                    for (index, transaction) in block.body.transactions.iter().enumerate() {
                        txn.merge(
                            TRANSACTION_LOCATIONS,
                            transaction.hash(&NativeCrypto).as_bytes(),
                            &encode_tx_location_operand(block.header.number, hash, index as u64),
                        )?;
                    }
                }
            }
            txn.put(
                CHAIN_DATA,
                &chain_data_key(ChainDataIndex::EarliestBlockNumber),
                &new_earliest.to_le_bytes(),
            )?;
            if let Some(floor) = tx_index_floor {
                txn.put(
                    CHAIN_DATA,
                    &chain_data_key(ChainDataIndex::TxIndexFloor),
                    &floor.to_le_bytes(),
                )?;
            }
            txn.commit()
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Backfill write task panicked: {e}")))?
    }

    /// RocksDB observability snapshot (per-column-family sizes/keys/files, block
    /// cache, compaction). `None` for the in-memory backend. Read by the metrics
    /// collector; cheap (RocksDB property reads).
    pub fn rocksdb_stats(&self) -> Option<crate::api::RocksDbStats> {
        self.backend.db_stats()
    }

    /// Obtain canonical block body
    pub async fn get_block_body(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<BlockBody>, StoreError> {
        let Some(block_hash) = self.get_canonical_block_hash_sync(block_number)? else {
            return Ok(None);
        };

        self.get_block_body_by_hash(block_hash).await
    }

    /// Remove canonical block
    pub async fn remove_block(&self, block_number: BlockNumber) -> Result<(), StoreError> {
        let Some(hash) = self.get_canonical_block_hash_sync(block_number)? else {
            return Ok(());
        };

        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || {
            let hash_key = hash.encode_to_vec();

            let mut txn = backend.begin_write()?;
            txn.delete(
                CANONICAL_BLOCK_HASHES,
                block_number.to_le_bytes().as_slice(),
            )?;
            txn.delete(BODIES, &hash_key)?;
            txn.delete(HEADERS, &hash_key)?;
            txn.delete(BLOCK_NUMBERS, &hash_key)?;
            txn.commit()
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Task panicked: {}", e)))?
    }

    /// Obtain canonical block bodies in from..=to
    pub async fn get_block_bodies(
        &self,
        from: BlockNumber,
        to: BlockNumber,
    ) -> Result<Vec<Option<BlockBody>>, StoreError> {
        // TODO: Implement read bulk
        let block_buffer = self.block_data_buffer.clone();
        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || {
            let numbers: Vec<BlockNumber> = (from..=to).collect();
            let txn = backend.begin_read()?;
            let mut hashes: Vec<Option<BlockHash>> = Vec::with_capacity(numbers.len());
            for number in numbers {
                let hash = txn
                    .get(CANONICAL_BLOCK_HASHES, number.to_le_bytes().as_slice())?
                    .map(|bytes| H256::decode(bytes.as_slice()))
                    .transpose()?;
                hashes.push(hash);
            }

            // Collect lightweight `Arc<BufferedBlock>` handles under a brief read lock so
            // cloning full `BlockBody`s happens completely outside the buffer lock.
            let buffered_blocks: Vec<Option<Arc<crate::block_data_buffer::BufferedBlock>>> = {
                let buffer = block_buffer.read().map_err(|_| StoreError::LockError)?;
                hashes
                    .iter()
                    .map(|hash_opt| hash_opt.and_then(|h| buffer.get_buffered_block(&h)))
                    .collect()
            };
            let mut block_bodies: Vec<Option<BlockBody>> = buffered_blocks
                .into_iter()
                .map(|b_opt| b_opt.map(|b| b.body.clone()))
                .collect();

            let mut fresh_txn = None;
            for (slot, hash_opt) in block_bodies.iter_mut().zip(hashes) {
                if slot.is_some() {
                    continue;
                }
                let Some(hash) = hash_opt else {
                    continue;
                };
                let hash_key = hash.encode_to_vec();
                let mut block_body_opt = txn
                    .get(BODIES, &hash_key)?
                    .map(|bytes| BlockBodyRLP::from_bytes(bytes).to())
                    .transpose()
                    .map_err(StoreError::from)?;
                if block_body_opt.is_none() {
                    // Handle the narrow window where a concurrent flush committed and evicted
                    // the body between `txn = backend.begin_read()` and the buffer check.
                    let retry_txn = match &fresh_txn {
                        Some(t) => t,
                        None => fresh_txn.insert(backend.begin_read()?),
                    };
                    block_body_opt = retry_txn
                        .get(BODIES, &hash_key)?
                        .map(|bytes| BlockBodyRLP::from_bytes(bytes).to())
                        .transpose()
                        .map_err(StoreError::from)?;
                }
                *slot = block_body_opt;
            }

            Ok(block_bodies)
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Task panicked: {}", e)))?
    }

    /// Obtain block bodies from a list of hashes
    pub async fn get_block_bodies_by_hash(
        &self,
        hashes: Vec<BlockHash>,
    ) -> Result<Vec<BlockBody>, StoreError> {
        let block_buffer = self.block_data_buffer.clone();
        let backend = self.backend.clone();
        // TODO: Implement read bulk
        tokio::task::spawn_blocking(move || {
            // Check the in-memory buffer BEFORE opening the read snapshot: flush commits to
            // disk before evicting from the buffer, so any miss here is guaranteed visible in
            // the read transaction opened immediately after. Collect only `Arc` handles under
            // the lock and clone full bodies after releasing it.
            let mut buffered_handles: Vec<Option<Arc<crate::block_data_buffer::BufferedBlock>>> =
                Vec::with_capacity(hashes.len());
            let mut any_miss = false;
            {
                let buffer = block_buffer.read().map_err(|_| StoreError::LockError)?;
                for hash in &hashes {
                    let hit = buffer.get_buffered_block(hash);
                    if hit.is_none() {
                        any_miss = true;
                    }
                    buffered_handles.push(hit);
                }
            }
            if !any_miss {
                return Ok(buffered_handles
                    .into_iter()
                    .flatten()
                    .map(|b| b.body.clone())
                    .collect());
            }

            let txn = backend.begin_read()?;
            let mut block_bodies = Vec::with_capacity(hashes.len());
            for (hash, hit) in hashes.into_iter().zip(buffered_handles) {
                if let Some(buffered) = hit {
                    block_bodies.push(buffered.body.clone());
                    continue;
                }
                let hash_key = hash.encode_to_vec();

                let Some(block_body) = txn
                    .get(BODIES, &hash_key)?
                    .map(|bytes| BlockBodyRLP::from_bytes(bytes).to())
                    .transpose()
                    .map_err(StoreError::from)?
                else {
                    return Err(StoreError::Custom(format!(
                        "Block body not found for hash: {hash}"
                    )));
                };
                block_bodies.push(block_body);
            }
            Ok(block_bodies)
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Task panicked: {}", e)))?
    }

    /// Obtain any block body using the hash
    pub async fn get_block_body_by_hash(
        &self,
        block_hash: BlockHash,
    ) -> Result<Option<BlockBody>, StoreError> {
        let buffered = self.buffer()?.get_buffered_block(&block_hash);
        if let Some(b) = buffered {
            return Ok(Some(b.body.clone()));
        }
        self.read_async(BODIES, block_hash.encode_to_vec())
            .await?
            .map(|bytes| BlockBodyRLP::from_bytes(bytes).to())
            .transpose()
            .map_err(StoreError::from)
    }

    pub fn get_block_header_by_hash(
        &self,
        block_hash: BlockHash,
    ) -> Result<Option<BlockHeader>, StoreError> {
        let latest = self.latest_block_header.get();
        if block_hash == latest.hash() {
            return Ok(Some((*latest).clone()));
        }
        if let Some(h) = self.buffer()?.get_header(&block_hash) {
            return Ok(Some(h));
        }
        self.load_block_header_by_hash(block_hash)
    }

    pub fn add_pending_block(&self, block: Block) -> Result<(), StoreError> {
        let block_hash = block.hash();
        let block_value = BlockRLP::from(block).into_vec();
        self.write(PENDING_BLOCKS, block_hash.as_bytes().to_vec(), block_value)
    }

    pub async fn get_pending_block(
        &self,
        block_hash: BlockHash,
    ) -> Result<Option<Block>, StoreError> {
        self.read_async(PENDING_BLOCKS, block_hash.as_bytes().to_vec())
            .await?
            .map(|bytes| BlockRLP::from_bytes(bytes).to())
            .transpose()
            .map_err(StoreError::from)
    }

    /// Add block number for a given hash
    pub async fn add_block_number(
        &self,
        block_hash: BlockHash,
        block_number: BlockNumber,
    ) -> Result<(), StoreError> {
        let number_value = block_number.to_le_bytes().to_vec();
        self.write_async(BLOCK_NUMBERS, block_hash.encode_to_vec(), number_value)
            .await
    }

    /// Obtain block number for a given hash
    pub async fn get_block_number(
        &self,
        block_hash: BlockHash,
    ) -> Result<Option<BlockNumber>, StoreError> {
        if let Some(n) = self.buffer()?.get_number(&block_hash) {
            return Ok(Some(n));
        }
        self.read_async(BLOCK_NUMBERS, block_hash.encode_to_vec())
            .await?
            .map(decode_block_number)
            .transpose()
    }

    /// Whether the transaction index holds `transaction_hash` for the block `block_hash`.
    ///
    /// Unlike [`Self::get_transaction_location`] this does not ask whether the block is
    /// canonical, so the answer does not change while a forkchoice update is written.
    pub async fn is_transaction_indexed_in(
        &self,
        transaction_hash: H256,
        block_hash: BlockHash,
    ) -> Result<bool, StoreError> {
        let buffered = self.buffer()?.get_tx_locations(&transaction_hash);
        if buffered.iter().any(|(_, hash, _)| *hash == block_hash) {
            return Ok(true);
        }
        // The buffer is read first: a flush commits to disk before it evicts, so an
        // entry that has left the buffer since is on disk by now.
        let db = self.backend.clone();
        tokio::task::spawn_blocking(move || {
            let tx = db.begin_read()?;
            let Some(bytes) = tx.get(TRANSACTION_LOCATIONS, transaction_hash.as_bytes())? else {
                return Ok(false);
            };
            let locations = <Vec<(BlockNumber, BlockHash, Index)>>::decode(&bytes)?;
            Ok(locations.iter().any(|(_, hash, _)| *hash == block_hash))
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Task panicked: {}", e)))?
    }

    /// Store transaction location (block number and index of the transaction within the block)
    pub async fn add_transaction_location(
        &self,
        transaction_hash: H256,
        block_number: BlockNumber,
        block_hash: BlockHash,
        index: Index,
    ) -> Result<(), StoreError> {
        self.add_transaction_locations(vec![(transaction_hash, block_number, block_hash, index)])
            .await
    }

    /// Store transaction locations in batch (one db transaction for all)
    pub async fn add_transaction_locations(
        &self,
        locations: Vec<(H256, BlockNumber, BlockHash, Index)>,
    ) -> Result<(), StoreError> {
        let db = self.backend.clone();
        tokio::task::spawn_blocking(move || {
            let mut tx = db.begin_write()?;
            for (tx_hash, block_number, block_hash, index) in locations {
                tx.merge(
                    TRANSACTION_LOCATIONS,
                    tx_hash.as_bytes(),
                    &encode_tx_location_operand(block_number, block_hash, index),
                )?;
            }
            tx.commit()
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Task panicked: {}", e)))?
    }

    /// Obtain transaction location (block hash and index)
    pub async fn get_transaction_location(
        &self,
        transaction_hash: H256,
    ) -> Result<Option<(BlockNumber, BlockHash, Index)>, StoreError> {
        let buffered = self.buffer()?.get_tx_locations(&transaction_hash);
        let db = self.backend.clone();
        tokio::task::spawn_blocking(move || {
            let tx = db.begin_read()?;
            let mut locations = buffered;
            if let Some(bytes) = tx.get(TRANSACTION_LOCATIONS, transaction_hash.as_bytes())? {
                locations.extend(<Vec<(BlockNumber, BlockHash, Index)>>::decode(&bytes)?);
            }
            for (block_number, block_hash, index) in locations {
                let canonical_hash = tx
                    .get(
                        CANONICAL_BLOCK_HASHES,
                        block_number.to_le_bytes().as_slice(),
                    )?
                    .map(|bytes| H256::decode(bytes.as_slice()))
                    .transpose()?;
                if canonical_hash == Some(block_hash) {
                    return Ok(Some((block_number, block_hash, index)));
                }
            }
            Ok(None)
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Task panicked: {}", e)))?
    }

    /// Add receipt
    pub async fn add_receipt(
        &self,
        block_hash: BlockHash,
        index: Index,
        receipt: Receipt,
    ) -> Result<(), StoreError> {
        let key = receipt_key(&block_hash, index);
        // Storage codec (NOT wire/consensus): preserves frame-receipt
        // `succeeded` + aggregated logs; identical to encode_to_vec for
        // non-frame receipts.
        let value = receipt.encode_storage();
        self.write_async(RECEIPTS_V2, key, value).await
    }

    /// Add receipts
    pub async fn add_receipts(
        &self,
        block_hash: BlockHash,
        receipts: Vec<Receipt>,
    ) -> Result<(), StoreError> {
        let batch_items: Vec<_> = receipts
            .into_iter()
            .enumerate()
            .map(|(index, receipt)| {
                let key = receipt_key(&block_hash, index as u64);
                let value = receipt.encode_storage();
                (key, value)
            })
            .collect();
        self.write_batch_async(RECEIPTS_V2, batch_items).await
    }

    /// Obtain receipt for a canonical block represented by the block number.
    pub async fn get_receipt(
        &self,
        block_number: BlockNumber,
        index: Index,
    ) -> Result<Option<Receipt>, StoreError> {
        // FIXME (#4353)
        let Some(block_hash) = self.get_canonical_block_hash(block_number).await? else {
            return Ok(None);
        };
        self.get_receipt_by_block_hash(block_hash, index).await
    }

    /// Obtain receipt by block hash and index
    async fn get_receipt_by_block_hash(
        &self,
        block_hash: BlockHash,
        index: Index,
    ) -> Result<Option<Receipt>, StoreError> {
        if let Some(r) = self.buffer()?.get_receipt(&block_hash, index) {
            return Ok(Some(r));
        }
        let key = receipt_key(&block_hash, index);
        self.read_async(RECEIPTS_V2, key)
            .await?
            .map(|bytes| Receipt::decode_storage(bytes.as_slice()))
            .transpose()
            .map_err(StoreError::from)
    }

    /// Capacity of the bytecode cache, in [`Code::size`] bytes, which is how much
    /// bytecode this node is configured to keep resident and so bounds what a block warm
    /// reads speculatively.
    ///
    /// A poisoned cache reports zero, which stops warming rather than warming into a
    /// cache no reader can reach.
    pub fn code_cache_budget_bytes(&self) -> u64 {
        self.account_code_cache
            .lock()
            .map(|cache| cache.max_size)
            .unwrap_or(0)
    }

    /// Get account code by its hash.
    ///
    /// Checks the in-memory block-data buffer first, then the bytecode cache
    /// (`account_code_cache`), and finally the database.  Code that has been
    /// inserted via `engine_newPayload` but not yet flushed to disk is therefore
    /// visible to callers without an explicit flush.
    pub fn get_account_code(&self, code_hash: H256) -> Result<Option<Code>, StoreError> {
        if let Some(code) = self.buffer()?.get_code(&code_hash) {
            return Ok(Some(code));
        }
        // check cache first
        if let Some(code) = self
            .account_code_cache
            .lock()
            .map_err(|_| StoreError::LockError)?
            .get(&code_hash)?
        {
            return Ok(Some(code));
        }

        let mut decoded: Option<Result<(Code, bool), StoreError>> = None;
        let io_start =
            ethrex_common::utils::backend_read_metrics::is_active().then(std::time::Instant::now);
        let mut io_elapsed = None;
        self.backend
            .get_pinned_with(ACCOUNT_CODES, code_hash.as_bytes(), &mut |bytes| {
                // Stop timing before RLP/jumpdest decoding so legacy bitmap reconstruction
                // CPU time is never charged to backend disk latency.
                if let Some(start) = io_start {
                    io_elapsed = Some(start.elapsed());
                }
                decoded = Some((|| {
                    let (bytecode_slice, jumpdests) = decode_bytes(bytes)?;
                    let (jumpdests, was_legacy) = decode_jumpdests(bytecode_slice, jumpdests)?;
                    Ok((
                        Code::from_parts_unchecked(code_hash, bytecode_slice, jumpdests),
                        was_legacy,
                    ))
                })());
            })?;
        if let Some(start) = io_start {
            ethrex_common::utils::backend_read_metrics::record_duration(
                io_elapsed.unwrap_or_else(|| start.elapsed()),
            );
        }
        let Some(res) = decoded else {
            return Ok(None);
        };
        let (code, was_legacy) = res?;

        // Self-heal a legacy (pre-bitmap) row so the jumpdest recompute above is
        // paid at most once. Fire-and-forget, and only when a Tokio runtime is
        // reachable: this read runs on rayon execution-path workers, where
        // `spawn` would panic. Skipping just leaves the next read to recompute
        // again; there is no correctness dependency (matches the code-metadata
        // backfill in `get_code_metadata`).
        if was_legacy && let Ok(handle) = tokio::runtime::Handle::try_current() {
            let buf = encode_code(&code);
            let hash_key = code_hash.0.to_vec();
            let backend = self.backend.clone();
            handle.spawn(async move {
                if let Err(e) = async {
                    let mut tx = backend.begin_write()?;
                    tx.put(ACCOUNT_CODES, &hash_key, &buf)?;
                    tx.commit()
                }
                .await
                {
                    tracing::warn!("Failed to rewrite legacy jumpdests during backfill: {e}");
                }
            });
        }

        // insert into cache and evict if needed
        self.account_code_cache
            .lock()
            .map_err(|_| StoreError::LockError)?
            .insert(&code)?;

        Ok(Some(code))
    }

    /// Batched [`Self::get_account_code`].
    ///
    /// Resolves the buffer and the bytecode cache first, then reads whatever is left by whichever
    /// of two strategies gets more of those reads in flight for a batch this size: a
    /// parallel fan-out of point gets, or sorted keys split into contiguous shards read
    /// concurrently. See the comment on the read below for how the choice is made. The
    /// cache is locked once for the whole batch rather than twice per code.
    ///
    /// Results are returned in the order of `code_hashes`. Duplicate hashes are read
    /// once. `None` means the hash is absent from the database.
    ///
    /// Every requested code is held at once until the result is dropped, and nothing here
    /// bounds that by the code cache budget: a caller reading many contracts it does not
    /// control must chunk `code_hashes` and charge each chunk against its own budget.
    pub fn get_account_codes_batch(
        &self,
        code_hashes: &[H256],
    ) -> Result<Vec<Option<Code>>, StoreError> {
        self.get_account_codes_batch_inner(code_hashes, false)
            .map(|(codes, _)| codes)
    }

    /// Like [`Self::get_account_codes_batch`], also returning classified per-shard/per-read
    /// backing-store counts (timed strictly before bytecode/jumpdest decoding and excluding
    /// in-memory buffer and `account_code_cache` hits).
    pub fn get_account_codes_batch_counted(
        &self,
        code_hashes: &[H256],
    ) -> Result<
        (
            Vec<Option<Code>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        StoreError,
    > {
        self.get_account_codes_batch_inner(code_hashes, true)
    }

    fn get_account_codes_batch_inner(
        &self,
        code_hashes: &[H256],
        measure_io: bool,
    ) -> Result<
        (
            Vec<Option<Code>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        StoreError,
    > {
        use ethrex_common::utils::backend_read_metrics::BatchReadCounts;

        let mut out: Vec<Option<Code>> = vec![None; code_hashes.len()];
        // Positions to fill per distinct hash, so a repeated hash costs one read.
        let mut pending: HashMap<H256, Vec<usize>> = HashMap::new();

        {
            let buffer = self.buffer()?;
            let cache = self
                .account_code_cache
                .lock()
                .map_err(|_| StoreError::LockError)?;
            for (i, hash) in code_hashes.iter().enumerate() {
                if let Some(code) = buffer.get_code(hash) {
                    out[i] = Some(code);
                } else if let Some(code) = cache.get(hash)? {
                    out[i] = Some(code);
                } else {
                    pending.entry(*hash).or_default().push(i);
                }
            }
        }

        if pending.is_empty() {
            return Ok((out, BatchReadCounts::ZERO));
        }

        let mut missing: Vec<H256> = pending.keys().copied().collect();
        missing.sort_unstable();

        // Cold blob reads here are latency-bound, so what matters is how many are in
        // flight. Two ways to get there, and which one wins depends on the batch size:
        //
        // * A parallel fan-out of point gets reaches queue depth ~= core count. Cheap
        //   for any batch: rayon's pool is already warm.
        // * Contiguous shards of the SORTED keys, read on the shard-read threads, share
        //   RocksDB blocks within a shard and reach queue depth ~= the shards a batch may
        //   have in flight (`SHARDS_IN_FLIGHT_PER_BATCH`), whatever the core count
        //   (async_io is OFF in this build, so a single `multi_get` runs the whole batch
        //   at queue depth 1), but they pay a hand-off per shard.
        //
        // So shard only once sharding can actually beat the fan-out, i.e. once the batch
        // is wide enough to form more shards than there are cores. Below that the
        // fan-out is both deeper and cheaper, and a single serial `multi_get` would be
        // far worse than either.
        //
        // The shard cap has to sit above the core count, or on a host with at least that
        // many cores the fan-out would always win and this path would be unreachable.
        // Twice the cores guarantees that, with a floor so a small host keeps the depth
        // it can already reach: these threads block on I/O rather than compute, so more
        // of them than cores is the point.
        const KEYS_PER_SHARD: usize = 256;
        const MIN_SHARD_CAP: usize = 64;
        let parallelism = std::thread::available_parallelism().map_or(8, |p| p.get());
        let max_shards = parallelism.saturating_mul(2).max(MIN_SHARD_CAP);
        let shards = missing.len().div_ceil(KEYS_PER_SHARD).min(max_shards);
        let read_view = self.backend.begin_read()?;
        // Both paths decode in whatever thread did the read, so rebuilding the jumpdest
        // bitmap for a legacy entry stays off the caller's thread and stays parallel.
        let decode_slice = decode_code_slice;
        let (decoded, read_counts) = if shards > parallelism {
            let chunk = missing.len().div_ceil(shards);
            // A panicked shard becomes an `Err` per key it covered, keeping the results
            // aligned with `missing` and leaving the caller's best-effort handling to decide.
            let shards: Vec<&[H256]> = missing.chunks(chunk).collect();
            let outputs = run_shards(shards.len(), |i| {
                let hashes = shards[i].to_vec();
                let read_view = Arc::clone(&read_view);
                Box::new(move || {
                    let keys: Vec<&[u8]> = hashes.iter().map(|h| h.as_bytes()).collect();
                    let (raw, counts) =
                        timed_multi_get(read_view.as_ref(), ACCOUNT_CODES, &keys, measure_io);
                    let decoded = raw
                        .into_iter()
                        .zip(hashes.iter())
                        .map(|(value, hash)| decode_code(hash, value?))
                        .collect();
                    (decoded, counts)
                }) as Shard<Option<Code>>
            });
            ordered_shard_outputs(
                shards.iter().map(|shard| shard.len()),
                outputs,
                "account code",
            )
        } else if missing.len() <= 1 {
            let rv = read_view.as_ref();
            let mut counts = BatchReadCounts::ZERO;
            let decoded: Vec<Result<Option<Code>, StoreError>> = missing
                .iter()
                .map(|hash| {
                    let mut out: Option<Result<Code, StoreError>> = None;
                    let io_start = measure_io.then(std::time::Instant::now);
                    let mut io_elapsed = None;
                    rv.get_pinned_with(ACCOUNT_CODES, hash.as_bytes(), &mut |bytes| {
                        if let Some(start) = io_start {
                            io_elapsed = Some(start.elapsed());
                        }
                        out = Some(decode_slice(hash, bytes));
                    })?;
                    if let Some(start) = io_start {
                        counts = counts.merge(BatchReadCounts::from_batch(
                            io_elapsed.unwrap_or_else(|| start.elapsed()),
                            1,
                        ));
                    }
                    out.transpose()
                })
                .collect();
            (decoded, counts)
        } else {
            // Bounded Rayon fan-out of zero-copy pinned point gets (avoids copying up to
            // 24 KiB per bytecode before `Code::from_parts_unchecked`, never spawns unbounded
            // OS threads under concurrent callers like `warm_block_from_bal`, and keeps full
            // read concurrency even when io_uring is blocked at runtime).
            let rv = read_view.as_ref();
            let items: Vec<(Result<Option<Code>, StoreError>, BatchReadCounts)> = missing
                .par_iter()
                .map(|hash| {
                    let mut out: Option<Result<Code, StoreError>> = None;
                    let io_start = measure_io.then(std::time::Instant::now);
                    let mut io_elapsed = None;
                    if let Err(err) =
                        rv.get_pinned_with(ACCOUNT_CODES, hash.as_bytes(), &mut |bytes| {
                            if let Some(start) = io_start {
                                io_elapsed = Some(start.elapsed());
                            }
                            out = Some(decode_slice(hash, bytes));
                        })
                    {
                        return (Err(err), BatchReadCounts::ZERO);
                    }
                    let counts = io_start.map_or(BatchReadCounts::ZERO, |start| {
                        BatchReadCounts::from_batch(
                            io_elapsed.unwrap_or_else(|| start.elapsed()),
                            1,
                        )
                    });
                    (out.transpose(), counts)
                })
                .collect();
            let mut decoded = Vec::with_capacity(items.len());
            let mut counts = BatchReadCounts::ZERO;
            for (item, item_counts) in items {
                decoded.push(item);
                counts = counts.merge(item_counts);
            }
            (decoded, counts)
        };

        let mut fetched: Vec<Code> = Vec::new();
        for (hash, code) in missing.iter().zip(decoded) {
            let Some(code) = code? else { continue };
            for &i in pending.get(hash).into_iter().flatten() {
                out[i] = Some(code.clone());
            }
            fetched.push(code);
        }

        if !fetched.is_empty() {
            let mut cache = self
                .account_code_cache
                .lock()
                .map_err(|_| StoreError::LockError)?;
            for code in &fetched {
                cache.insert(code)?;
            }
        }

        Ok((out, read_counts))
    }

    /// Check if account code exists by its hash, without constructing the full `Code` struct.
    /// More efficient than `get_account_code` for existence checks since it skips
    /// RLP decoding and `Code` struct construction (no jumpdest-bitmap decoding).
    /// Note: The underlying `get()` still reads the value from RocksDB (including blob files).
    pub fn code_exists(&self, code_hash: H256) -> Result<bool, StoreError> {
        // Code introduced by a not-yet-flushed block lives only in the buffer; check
        // it first so a contract created in the current block is visible (matches
        // get_account_code / get_code_metadata).
        if self.buffer()?.get_code(&code_hash).is_some() {
            return Ok(true);
        }
        // Check cache first
        if self
            .account_code_cache
            .lock()
            .map_err(|_| StoreError::LockError)?
            .contains(&code_hash)
        {
            return Ok(true);
        }
        // Check DB without reading the full value
        Ok(self
            .backend
            .begin_read()?
            .get(ACCOUNT_CODES, code_hash.as_bytes())?
            .is_some())
    }

    /// Get code metadata (length) by its hash.
    ///
    /// Checks cache first, falls back to database. If metadata is missing,
    /// falls back to loading full code and extracts length (auto-migration).
    pub fn get_code_metadata(&self, code_hash: H256) -> Result<Option<CodeMetadata>, StoreError> {
        use ethrex_common::constants::EMPTY_KECCAK_HASH;

        // Empty code special case
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Some(CodeMetadata { length: 0 }));
        }

        // Check cache first
        if let Some(metadata) = self
            .code_metadata_cache
            .lock()
            .map_err(|_| StoreError::LockError)?
            .get(&code_hash)
            .copied()
        {
            return Ok(Some(metadata));
        }

        // Try reading from metadata table
        let metadata =
            if let Some(bytes) = ethrex_common::utils::backend_read_metrics::timed(|| {
                self.backend
                    .begin_read()?
                    .get(ACCOUNT_CODE_METADATA, code_hash.as_bytes())
            })? {
                let length = u64::from_be_bytes(bytes.try_into().map_err(|_| {
                    StoreError::Custom("Invalid metadata length encoding".to_string())
                })?);
                CodeMetadata { length }
            } else {
                // Fallback: load full code and extract length (auto-migration)
                let Some(code) = self.get_account_code(code_hash)? else {
                    return Ok(None);
                };
                let metadata = CodeMetadata {
                    length: code.len() as u64,
                };

                // Backfill the row for future reads, fire and forget.
                //
                // Only when a Tokio runtime is reachable: this read is on the execution
                // path (`EXTCODESIZE`), which runs on rayon workers, and
                // `tokio::task::spawn` panics outside a runtime. Skipping the backfill
                // costs one code read the next time that hash is asked for; panicking
                // would take the node down.
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let metadata_buf = metadata.length.to_be_bytes().to_vec();
                    let hash_key = code_hash.0.to_vec();
                    let backend = self.backend.clone();
                    handle.spawn(async move {
                        if let Err(e) = async {
                            let mut tx = backend.begin_write()?;
                            tx.put(ACCOUNT_CODE_METADATA, &hash_key, &metadata_buf)?;
                            tx.commit()
                        }
                        .await
                        {
                            tracing::warn!("Failed to write code metadata during backfill: {}", e);
                        }
                    });
                }

                metadata
            };

        // Update cache
        self.code_metadata_cache
            .lock()
            .map_err(|_| StoreError::LockError)?
            .put(code_hash, metadata);

        Ok(Some(metadata))
    }

    /// Add account code
    pub async fn add_account_code(&self, code: Code) -> Result<(), StoreError> {
        let hash_key = code.hash.0.to_vec();
        let buf = encode_code(&code);
        let metadata_buf = (code.len() as u64).to_be_bytes();

        // Write both code and metadata atomically
        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || {
            let mut tx = backend.begin_write()?;
            tx.put(ACCOUNT_CODES, &hash_key, &buf)?;
            tx.put(ACCOUNT_CODE_METADATA, &hash_key, &metadata_buf)?;
            tx.commit()
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Task panicked: {}", e)))?
    }

    /// Clears all checkpoint data created during the last snap sync
    pub async fn clear_snap_state(&self) -> Result<(), StoreError> {
        let db = self.backend.clone();
        tokio::task::spawn_blocking(move || db.clear_table(SNAP_STATE))
            .await
            .map_err(|e| StoreError::Custom(format!("Task panicked: {}", e)))?
    }

    pub async fn get_transaction_by_hash(
        &self,
        transaction_hash: H256,
    ) -> Result<Option<Transaction>, StoreError> {
        let (_block_number, block_hash, index) =
            match self.get_transaction_location(transaction_hash).await? {
                Some(location) => location,
                None => return Ok(None),
            };
        self.get_transaction_by_location(block_hash, index).await
    }

    pub async fn get_transaction_by_location(
        &self,
        block_hash: H256,
        index: u64,
    ) -> Result<Option<Transaction>, StoreError> {
        let index: usize = index.try_into()?;
        if let Some(transaction) = self.buffer()?.get_transaction(&block_hash, index) {
            return Ok(transaction);
        }
        let Some(body) = self.read_async(BODIES, block_hash.encode_to_vec()).await? else {
            return Ok(None);
        };
        Ok(decode_body_transaction(&body, index)?)
    }

    pub async fn get_block_by_hash(
        &self,
        block_hash: BlockHash,
    ) -> Result<Option<Block>, StoreError> {
        let header = match self.get_block_header_by_hash(block_hash)? {
            Some(header) => header,
            None => return Ok(None),
        };
        let body = match self.get_block_body_by_hash(block_hash).await? {
            Some(body) => body,
            None => return Ok(None),
        };
        Ok(Some(Block::new(header, body)))
    }

    pub async fn get_block_by_number(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<Block>, StoreError> {
        let Some(block_hash) = self.get_canonical_block_hash(block_number).await? else {
            return Ok(None);
        };
        self.get_block_by_hash(block_hash).await
    }

    // Get the canonical block hash for a given block number.
    pub async fn get_canonical_block_hash(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<BlockHash>, StoreError> {
        let last = self.latest_block_header.get();
        if last.number == block_number {
            return Ok(Some(last.hash()));
        }
        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || {
            backend
                .begin_read()?
                .get(
                    CANONICAL_BLOCK_HASHES,
                    block_number.to_le_bytes().as_slice(),
                )?
                .map(|bytes| H256::decode(bytes.as_slice()))
                .transpose()
                .map_err(StoreError::from)
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Task panicked: {}", e)))?
    }

    /// Stores the chain configuration values, should only be called once after reading the genesis file
    /// Ignores previously stored values if present
    pub async fn set_chain_config(&mut self, chain_config: &ChainConfig) -> Result<(), StoreError> {
        self.chain_config = *chain_config;
        let key = chain_data_key(ChainDataIndex::ChainConfig);
        let value = serde_json::to_string(chain_config)
            .map_err(|_| StoreError::Custom("Failed to serialize chain config".to_string()))?
            .into_bytes();
        self.write_async(CHAIN_DATA, key, value).await
    }

    /// Update earliest block number
    pub async fn update_earliest_block_number(
        &self,
        block_number: BlockNumber,
    ) -> Result<(), StoreError> {
        let key = chain_data_key(ChainDataIndex::EarliestBlockNumber);
        let value = block_number.to_le_bytes().to_vec();
        self.write_async(CHAIN_DATA, key, value).await
    }

    /// Reads a block number stored under the given chain-data index.
    async fn read_chain_data_block_number(
        &self,
        index: ChainDataIndex,
    ) -> Result<Option<BlockNumber>, StoreError> {
        self.read_async(CHAIN_DATA, chain_data_key(index))
            .await?
            .map(decode_block_number)
            .transpose()
    }

    /// Obtain earliest block number
    pub async fn get_earliest_block_number(&self) -> Result<BlockNumber, StoreError> {
        self.read_chain_data_block_number(ChainDataIndex::EarliestBlockNumber)
            .await?
            .ok_or(StoreError::MissingEarliestBlockNumber)
    }

    /// Lowest block from which every stored block is in the transaction index, if backfill skipped any.
    pub async fn get_tx_index_floor(&self) -> Result<Option<BlockNumber>, StoreError> {
        self.read_chain_data_block_number(ChainDataIndex::TxIndexFloor)
            .await
    }

    /// Whether the history bounds (`earliest_block_number` and the transaction index
    /// floor) were tracked since the database was created, or have been reconciled
    /// since. A database created before they were tracked holds stale ones until then.
    /// The marker is not cleared if a release from before it backfills the database
    /// afterwards.
    pub async fn history_bounds_reconciled(&self) -> Result<bool, StoreError> {
        Ok(self
            .read_chain_data_block_number(ChainDataIndex::HistoryBoundsReconciled)
            .await?
            .is_some())
    }

    /// Marks the history bounds as reconciled, recording the transaction index floor
    /// if the reconciliation found one.
    pub async fn mark_history_bounds_reconciled(
        &self,
        tx_index_floor: Option<BlockNumber>,
    ) -> Result<(), StoreError> {
        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || {
            let mut txn = backend.begin_write()?;
            if let Some(floor) = tx_index_floor {
                txn.put(
                    CHAIN_DATA,
                    &chain_data_key(ChainDataIndex::TxIndexFloor),
                    &floor.to_le_bytes(),
                )?;
            }
            txn.put(
                CHAIN_DATA,
                &chain_data_key(ChainDataIndex::HistoryBoundsReconciled),
                &1u64.to_le_bytes(),
            )?;
            txn.commit()
        })
        .await
        .map_err(|e| StoreError::Custom(format!("History bounds write task panicked: {e}")))?
    }

    /// Obtain finalized block number
    pub async fn get_finalized_block_number(&self) -> Result<Option<BlockNumber>, StoreError> {
        self.read_chain_data_block_number(ChainDataIndex::FinalizedBlockNumber)
            .await
    }

    /// Obtain safe block number
    pub async fn get_safe_block_number(&self) -> Result<Option<BlockNumber>, StoreError> {
        self.read_chain_data_block_number(ChainDataIndex::SafeBlockNumber)
            .await
    }

    /// Obtain latest block number
    pub fn get_latest_block_number(&self) -> Result<BlockNumber, StoreError> {
        Ok(self.latest_block_header.get().number)
    }

    /// Wakes the receivers of [`Self::sync_status_changes`].
    pub fn notify_sync_status_changed(&self) {
        self.sync_status_changed.send_replace(());
    }

    /// Resolves `changed()` after each [`Self::notify_sync_status_changed`];
    /// signals sent before it is awaited collapse into one.
    pub fn sync_status_changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.sync_status_changed.subscribe()
    }

    /// Update pending block number
    pub async fn update_pending_block_number(
        &self,
        block_number: BlockNumber,
    ) -> Result<(), StoreError> {
        let key = chain_data_key(ChainDataIndex::PendingBlockNumber);
        let value = block_number.to_le_bytes().to_vec();
        self.write_async(CHAIN_DATA, key, value).await
    }

    /// Obtain pending block number
    pub async fn get_pending_block_number(&self) -> Result<Option<BlockNumber>, StoreError> {
        self.read_chain_data_block_number(ChainDataIndex::PendingBlockNumber)
            .await
    }

    /// DB mutation step of `forkchoice_update`.
    ///
    /// Callers MUST hold `fcu_lock` (only `forkchoice_update` should invoke this).
    /// The read of `LatestBlockNumber` below happens outside the write
    /// transaction and would be a TOCTOU window without that serialization.
    /// Applies a fork-choice update atomically: writes canonical hashes, latest/safe/
    /// finalized numbers, and prunes the state-history journal up to the new finalized.
    ///
    /// **Concurrency:** This function must be called with exclusive access. In
    /// production it is gated by `fcu_lock` from [`forkchoice_update`]. The
    /// pre-finalized read used to decide journal pruning happens outside the write
    /// transaction; without serialization, two concurrent callers could race on
    /// `prev_finalized` and double-prune. Tests that call this directly must not
    /// run concurrently with another FCU.
    async fn forkchoice_update_inner(
        &self,
        new_canonical_blocks: Vec<(BlockNumber, BlockHash)>,
        head_number: BlockNumber,
        head_hash: BlockHash,
        safe: Option<BlockNumber>,
        finalized: Option<BlockNumber>,
    ) -> Result<(), StoreError> {
        let latest = self.load_latest_block_number().await?.unwrap_or(0);
        let db = self.backend.clone();
        let journal_pruning_paused = self.journal_pruning_paused.clone();
        tokio::task::spawn_blocking(move || {
            let mut txn = db.begin_write()?;

            for (block_number, block_hash) in new_canonical_blocks {
                let head_key = block_number.to_le_bytes();
                let head_value = block_hash.encode_to_vec();
                txn.put(CANONICAL_BLOCK_HASHES, &head_key, &head_value)?;
            }

            // Delete canonical entries above the new head by enumerating each key.
            // `delete_range` is not safe here: keys are `u64::to_le_bytes()`, and
            // RocksDB's lexicographic comparator does not match LE numeric order
            // (e.g. block 256 = [0x00, 0x01, ..] sorts before block 11 = [0x0B, ..]),
            // so a range-delete would silently miss blocks whose LE first byte is
            // smaller than `head+1`'s first byte.
            for number in (head_number + 1)..=(latest) {
                txn.delete(CANONICAL_BLOCK_HASHES, number.to_le_bytes().as_slice())?;
            }

            // Make head canonical
            let head_key = head_number.to_le_bytes();
            let head_value = head_hash.encode_to_vec();
            txn.put(CANONICAL_BLOCK_HASHES, &head_key, &head_value)?;

            // Update chain data
            let latest_key = chain_data_key(ChainDataIndex::LatestBlockNumber);
            txn.put(CHAIN_DATA, &latest_key, &head_number.to_le_bytes())?;

            if let Some(safe) = safe {
                let safe_key = chain_data_key(ChainDataIndex::SafeBlockNumber);
                txn.put(CHAIN_DATA, &safe_key, &safe.to_le_bytes())?;
            }

            if let Some(finalized) = finalized {
                let finalized_key = chain_data_key(ChainDataIndex::FinalizedBlockNumber);

                // Read the previous finalized number from the same backend before we
                // overwrite it. The journal can only be pruned when finality actually
                // advances; a no-op or backwards FCU must not touch STATE_HISTORY.
                // Pre-merge or fresh chains have no entry; treat as 0.
                //
                // A length mismatch is treated as a hard error rather than a silent
                // fallback to 0: if a future schema change stores this field with a
                // different width, the silent default would make `finalized > 0` true
                // for every FCU and prune the entire journal. Bail out instead.
                let read = db.begin_read()?;
                let prev_finalized = match read.get(CHAIN_DATA, &finalized_key)? {
                    Some(bytes) => {
                        let arr: [u8; 8] = bytes.as_slice().try_into().map_err(|_| {
                            StoreError::Custom(format!(
                                "FinalizedBlockNumber has unexpected length {} (want 8)",
                                bytes.len()
                            ))
                        })?;
                        BlockNumber::from_le_bytes(arr)
                    }
                    None => 0,
                };

                txn.put(CHAIN_DATA, &finalized_key, &finalized.to_le_bytes())?;

                // Prune every STATE_HISTORY entry at or below the new finalized number
                // in the same atomic txn. STATE_HISTORY uses big-endian keys, so
                // lexicographic byte order matches numeric order, and `delete_range`
                // is half-open `[start, end)`.
                //
                // The range covers only entries that exist: it starts at the lowest
                // entry present and ends at the highest one at or below finality, and
                // is skipped when the lowest entry is above finality. Entries are
                // written ~DB_COMMIT_THRESHOLD blocks behind head, in increasing block
                // order, while finality can be ahead of them (an L2 finalizes head on
                // every block), so a range ending at `finalized` would cover block
                // numbers whose entries land later. A range delete only hides keys
                // written before it, so those entries would survive and the next
                // prune would overlap this one. Ending at the highest existing entry
                // keeps every range disjoint from the previous ones, and none is
                // written when there is nothing to prune. That matters because
                // RocksDB keeps unflushed range deletes in the memtable and fragments
                // them against each other on reads and flushes: N ranges that all
                // start at 0 overlap pairwise, so the fragmented form grows as N², and
                // a memtable holding a few thousand of them takes seconds and GBs to
                // flush or replay from the WAL. Disjoint ranges fragment in linear
                // time and memory.
                //
                // Skipped while a deep-reorg apply pass is in flight
                // (`journal_pruning_paused`): `Overlay::from_journal` reads entries
                // with no snapshot isolation, so pruning mid-construction fails it
                // with a spurious `MissingEntry`. The finalized-number update above
                // still lands; pruning catches up on the next advance after the
                // pass ends, because the range starts at whatever entry is lowest.
                if finalized > prev_finalized
                    && !journal_pruning_paused.load(std::sync::atomic::Ordering::Acquire)
                    && let Some(lowest) = read.first_key(STATE_HISTORY)?
                {
                    let lowest = state_history_key_number(&lowest)?;
                    if lowest <= finalized {
                        // `first_key` returned an entry, so `last_key` returns one too.
                        let highest = match read.last_key(STATE_HISTORY)? {
                            Some(key) => state_history_key_number(&key)?,
                            None => finalized,
                        };
                        let end = finalized.min(highest).saturating_add(1);
                        txn.delete_range(STATE_HISTORY, &lowest.to_be_bytes(), &end.to_be_bytes())?;
                    }
                }
            }

            txn.commit()
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Task panicked: {}", e)))?
    }

    pub async fn get_receipts_for_block(
        &self,
        block_hash: &BlockHash,
    ) -> Result<Vec<Receipt>, StoreError> {
        self.get_receipts_for_block_from_index(block_hash, 0, None)
            .await
    }

    /// Retrieves receipts for a block starting from the given index,
    /// optionally limited to `max_count` receipts.
    ///
    /// Uses cursor-based prefix iteration over the 32-byte block hash prefix
    /// for efficient batch retrieval. Used by:
    /// - eth/70 partial receipt requests (EIP-7975) via p2p
    /// - `eth_getTransactionReceipt` RPC with a count limit to avoid
    ///   fetching the entire block's receipts
    pub async fn get_receipts_for_block_from_index(
        &self,
        block_hash: &BlockHash,
        start_index: u64,
        max_count: Option<usize>,
    ) -> Result<Vec<Receipt>, StoreError> {
        let buffered = self.buffer()?.get_buffered_block(block_hash);
        if let Some(b) = buffered {
            let start = usize::try_from(start_index).unwrap_or(usize::MAX);
            if start >= b.receipts.len() {
                return Ok(Vec::new());
            }
            let end = match max_count {
                Some(max) => start.saturating_add(max).min(b.receipts.len()),
                None => b.receipts.len(),
            };
            return Ok(b.receipts[start..end].to_vec());
        }
        let backend = self.backend.clone();
        let block_hash = *block_hash;

        tokio::task::spawn_blocking(move || {
            let txn = backend.begin_read()?;
            let prefix = block_hash.as_bytes().to_vec();
            // Seek directly to block_hash || start_index to avoid O(start_index) scan.
            // Keys are big-endian u64, so lexicographic order matches numeric order.
            let mut seek_key = prefix.clone();
            seek_key.extend_from_slice(&start_index.to_be_bytes());
            let iter = txn.prefix_iterator(RECEIPTS_V2, &seek_key)?;
            let mut receipts = Vec::new();
            for result in iter {
                let (k, v) = result?;
                if !k.starts_with(&prefix) {
                    break;
                }
                if k.len() != 40 {
                    continue;
                }
                receipts.push(Receipt::decode_storage(v.as_ref())?);
                if let Some(max) = max_count
                    && receipts.len() >= max
                {
                    break;
                }
            }
            Ok(receipts)
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Task panicked: {e}")))?
    }

    // Snap State methods

    /// Sets the hash of the last header downloaded during a snap sync
    pub async fn set_header_download_checkpoint(
        &self,
        block_hash: BlockHash,
    ) -> Result<(), StoreError> {
        let key = snap_state_key(SnapStateIndex::HeaderDownloadCheckpoint);
        let value = block_hash.encode_to_vec();
        self.write_async(SNAP_STATE, key, value).await
    }

    /// Gets the hash of the last header downloaded during a snap sync
    pub async fn get_header_download_checkpoint(&self) -> Result<Option<BlockHash>, StoreError> {
        let key = snap_state_key(SnapStateIndex::HeaderDownloadCheckpoint);
        self.backend
            .begin_read()?
            .get(SNAP_STATE, &key)?
            .map(|bytes| H256::decode(bytes.as_slice()))
            .transpose()
            .map_err(StoreError::from)
    }

    /// The `forkchoice_update` and `new_payload` methods require the `latest_valid_hash`
    /// when processing an invalid payload. To provide this, we must track invalid chains.
    ///
    /// We only store the last known valid head upon encountering a bad block,
    /// rather than tracking every subsequent invalid block.
    pub async fn set_latest_valid_ancestor(
        &self,
        bad_block: BlockHash,
        latest_valid: BlockHash,
    ) -> Result<(), StoreError> {
        let value = latest_valid.encode_to_vec();
        // Set the conservative "may contain entries" flag BEFORE spawning the write so a
        // concurrent lookup or caller cancellation can never observe the fast-path `false`
        // once the row commits.
        self.has_invalid_chains.store(true, Ordering::Release);
        self.write_async(INVALID_CHAINS, bad_block.as_bytes().to_vec(), value)
            .await
    }

    /// Returns the latest valid ancestor hash for a given invalid block hash.
    /// Used to provide `latest_valid_hash` in the Engine API when processing invalid payloads.
    pub async fn get_latest_valid_ancestor(
        &self,
        block: BlockHash,
    ) -> Result<Option<BlockHash>, StoreError> {
        if !self.has_invalid_chains.load(Ordering::Acquire) {
            return Ok(None);
        }
        self.read_async(INVALID_CHAINS, block.as_bytes().to_vec())
            .await?
            .map(|bytes| H256::decode(bytes.as_slice()))
            .transpose()
            .map_err(StoreError::from)
    }

    /// Looks up invalid-chain entries for two block hashes (typically a child and its parent)
    /// in a single blocking DB roundtrip on the Engine API hot path.
    pub async fn get_latest_valid_ancestors_pair(
        &self,
        first: BlockHash,
        second: BlockHash,
    ) -> Result<(Option<BlockHash>, Option<BlockHash>), StoreError> {
        if !self.has_invalid_chains.load(Ordering::Acquire) {
            return Ok((None, None));
        }
        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || {
            let txn = backend.begin_read()?;
            let first_val = txn
                .get(INVALID_CHAINS, first.as_bytes())?
                .map(|bytes| H256::decode(bytes.as_slice()))
                .transpose()
                .map_err(StoreError::from)?;
            let second_val = if first == second {
                first_val
            } else {
                txn.get(INVALID_CHAINS, second.as_bytes())?
                    .map(|bytes| H256::decode(bytes.as_slice()))
                    .transpose()
                    .map_err(StoreError::from)?
            };
            Ok((first_val, second_val))
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Task panicked: {e}")))?
    }

    /// Records a block that failed validation so it can be served by
    /// `debug_getBadBlocks`. The list is bounded to [`MAX_BAD_BLOCKS`] entries,
    /// kept sorted by descending block number, with the oldest dropped once the
    /// bound is exceeded. Duplicate `(number, hash)` entries are ignored.
    pub async fn add_bad_block(&self, block: Block) -> Result<(), StoreError> {
        let mut bad_blocks = self.get_bad_blocks().await?;
        let block_number = block.header.number;
        let block_hash = block.hash();
        if bad_blocks
            .iter()
            .any(|b| b.header.number == block_number && b.hash() == block_hash)
        {
            return Ok(());
        }
        bad_blocks.push(block);
        bad_blocks.sort_by(|a, b| b.header.number.cmp(&a.header.number));
        bad_blocks.truncate(MAX_BAD_BLOCKS);
        self.write_async(
            BAD_BLOCKS,
            BAD_BLOCKS_KEY.to_vec(),
            bad_blocks.encode_to_vec(),
        )
        .await
    }

    /// Returns the recent bad blocks seen by the client, sorted by descending
    /// block number. Used by `debug_getBadBlocks`.
    pub async fn get_bad_blocks(&self) -> Result<Vec<Block>, StoreError> {
        match self.read_async(BAD_BLOCKS, BAD_BLOCKS_KEY.to_vec()).await? {
            Some(bytes) => Vec::<Block>::decode(&bytes).map_err(StoreError::from),
            None => Ok(Vec::new()),
        }
    }

    /// Obtain block number for a given hash
    pub fn get_block_number_sync(
        &self,
        block_hash: BlockHash,
    ) -> Result<Option<BlockNumber>, StoreError> {
        if let Some(n) = self.buffer()?.get_number(&block_hash) {
            return Ok(Some(n));
        }
        let txn = self.backend.begin_read()?;
        txn.get(BLOCK_NUMBERS, &block_hash.encode_to_vec())?
            .map(decode_block_number)
            .transpose()
    }

    /// Get the canonical block hash for a given block number.
    pub fn get_canonical_block_hash_sync(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<BlockHash>, StoreError> {
        let last = self.latest_block_header.get();
        if last.number == block_number {
            return Ok(Some(last.hash()));
        }
        let txn = self.backend.begin_read()?;
        ethrex_common::utils::backend_read_metrics::timed(|| {
            txn.get(
                CANONICAL_BLOCK_HASHES,
                block_number.to_le_bytes().as_slice(),
            )
        })?
        .map(|bytes| H256::decode(bytes.as_slice()))
        .transpose()
        .map_err(StoreError::from)
    }

    /// CAUTION: This method writes directly to the underlying database, bypassing any caching layer.
    /// For updating the state after block execution, use [`Self::store_block_updates`].
    pub async fn write_storage_trie_nodes_batch(
        &self,
        storage_trie_nodes: StorageUpdates,
    ) -> Result<(), StoreError> {
        let mut txn = self.backend.begin_write()?;
        tokio::task::spawn_blocking(move || {
            for (address_hash, nodes) in storage_trie_nodes {
                for (node_path, node_data) in nodes {
                    let key = apply_prefix(Some(address_hash), node_path);
                    if node_data.is_empty() {
                        txn.delete(STORAGE_TRIE_NODES, key.as_ref())?;
                    } else {
                        txn.put(STORAGE_TRIE_NODES, key.as_ref(), &node_data)?;
                    }
                }
            }
            txn.commit()
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Task panicked: {}", e)))?
    }

    /// CAUTION: This method writes directly to the underlying database, bypassing any caching layer.
    /// For updating the state after block execution, use [`Self::store_block_updates`].
    pub async fn write_account_code_batch(
        &self,
        account_codes: Vec<(H256, Code)>,
    ) -> Result<(), StoreError> {
        let mut code_batch_items = Vec::new();
        let mut metadata_batch_items = Vec::new();

        for (code_hash, code) in account_codes {
            let buf = encode_code(&code);
            let metadata_buf = (code.len() as u64).to_be_bytes().to_vec();
            code_batch_items.push((code_hash.as_bytes().to_vec(), buf));
            metadata_batch_items.push((code_hash.as_bytes().to_vec(), metadata_buf));
        }

        // Write both batches
        self.write_batch_async(ACCOUNT_CODES, code_batch_items)
            .await?;
        self.write_batch_async(ACCOUNT_CODE_METADATA, metadata_batch_items)
            .await
    }

    /// Acquires a brief shared read guard to the in-memory block-data buffer.
    fn buffer(&self) -> Result<std::sync::RwLockReadGuard<'_, BlockDataBuffer>, StoreError> {
        self.block_data_buffer
            .read()
            .map_err(|_| StoreError::LockError)
    }

    // Helper methods for async operations with spawn_blocking
    // These methods ensure RocksDB I/O doesn't block the tokio runtime

    /// Helper method for async writes
    /// Spawns blocking task to avoid blocking tokio runtime
    pub fn write(
        &self,
        table: &'static str,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> Result<(), StoreError> {
        let backend = self.backend.clone();
        let mut txn = backend.begin_write()?;
        txn.put(table, &key, &value)?;
        txn.commit()
    }

    /// Helper method for async writes
    /// Spawns blocking task to avoid blocking tokio runtime
    async fn write_async(
        &self,
        table: &'static str,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> Result<(), StoreError> {
        let backend = self.backend.clone();

        tokio::task::spawn_blocking(move || {
            let mut txn = backend.begin_write()?;
            txn.put(table, &key, &value)?;
            txn.commit()
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Task panicked: {}", e)))?
    }

    /// Helper method for async reads
    /// Spawns blocking task to avoid blocking tokio runtime
    pub async fn read_async(
        &self,
        table: &'static str,
        key: Vec<u8>,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let backend = self.backend.clone();

        tokio::task::spawn_blocking(move || {
            let txn = backend.begin_read()?;
            txn.get(table, &key)
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Task panicked: {}", e)))?
    }

    /// Helper method for sync reads
    /// Spawns blocking task to avoid blocking tokio runtime
    pub fn read(&self, table: &'static str, key: Vec<u8>) -> Result<Option<Vec<u8>>, StoreError> {
        let backend = self.backend.clone();
        let txn = backend.begin_read()?;
        txn.get(table, &key)
    }

    /// Helper method for batch writes
    /// Spawns blocking task to avoid blocking tokio runtime
    /// This is the most important optimization for healing performance
    pub async fn write_batch_async(
        &self,
        table: &'static str,
        batch_ops: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<(), StoreError> {
        let backend = self.backend.clone();

        tokio::task::spawn_blocking(move || {
            let mut txn = backend.begin_write()?;
            txn.put_batch(table, batch_ops)?;
            txn.commit()
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Task panicked: {}", e)))?
    }

    /// Helper method for batch writes
    pub fn write_batch(
        &self,
        table: &'static str,
        batch_ops: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<(), StoreError> {
        let backend = self.backend.clone();
        let mut txn = backend.begin_write()?;
        txn.put_batch(table, batch_ops)?;
        txn.commit()
    }

    pub async fn add_fullsync_batch(&self, headers: Vec<BlockHeader>) -> Result<(), StoreError> {
        self.write_batch_async(
            FULLSYNC_HEADERS,
            headers
                .into_iter()
                .map(|header| (header.number.to_le_bytes().to_vec(), header.encode_to_vec()))
                .collect(),
        )
        .await
    }

    pub async fn read_fullsync_batch(
        &self,
        start: BlockNumber,
        limit: u64,
    ) -> Result<Vec<Option<BlockHeader>>, StoreError> {
        let mut res = vec![];
        let read_tx = self.backend.begin_read()?;
        // TODO: use read_bulk here
        for key in start..start + limit {
            let header_opt = read_tx
                .get(FULLSYNC_HEADERS, &key.to_le_bytes())?
                .map(|header| BlockHeader::decode(&header))
                .transpose()?;
            res.push(header_opt);
        }
        Ok(res)
    }

    pub async fn clear_fullsync_headers(&self) -> Result<(), StoreError> {
        self.backend.clear_table(FULLSYNC_HEADERS)
    }

    /// Delete a key from a table
    pub fn delete(&self, table: &'static str, key: Vec<u8>) -> Result<(), StoreError> {
        let mut txn = self.backend.begin_write()?;
        txn.delete(table, &key)?;
        txn.commit()
    }

    pub fn store_block_updates(&self, update_batch: UpdateBatch) -> Result<(), StoreError> {
        self.apply_updates(update_batch, None)
    }

    /// Variant of [`Self::store_block_updates`] when the caller already holds the first
    /// block's parent state root, skipping a redundant header lookup on the `newPayload` hot
    /// path.
    pub fn store_block_updates_with_parent_state_root(
        &self,
        update_batch: UpdateBatch,
        parent_state_root: H256,
    ) -> Result<(), StoreError> {
        self.apply_updates(update_batch, Some(parent_state_root))
    }

    /// Compute `(parent_state_root, last_state_root, last_block_number,
    /// last_block_hash)` for a batch's trie update: the state root of the first
    /// block's parent, the last block's own state root, and the last block's
    /// number and hash (the identity the journal records for the committed
    /// layer). Used by `apply_updates` for both the live and full-sync paths
    /// (which share the single persist worker).
    fn batch_state_roots(
        &self,
        update_batch: &UpdateBatch,
        parent_state_root_hint: Option<H256>,
    ) -> Result<(H256, H256, BlockNumber, H256), StoreError> {
        let parent_state_root = match parent_state_root_hint {
            Some(root) => {
                if update_batch.blocks.is_empty() {
                    return Err(StoreError::UpdateBatchNoBlocks);
                }
                root
            }
            None => self
                .get_block_header_by_hash(
                    update_batch
                        .blocks
                        .first()
                        .ok_or(StoreError::UpdateBatchNoBlocks)?
                        .header
                        .parent_hash,
                )?
                .map(|header| header.state_root)
                .unwrap_or_default(),
        };
        let last_block = update_batch
            .blocks
            .last()
            .ok_or(StoreError::UpdateBatchNoBlocks)?;
        let last_state_root = last_block.header.state_root;
        let last_block_number = last_block.header.number;
        let last_block_hash = last_block.hash();
        Ok((
            parent_state_root,
            last_state_root,
            last_block_number,
            last_block_hash,
        ))
    }

    /// Single path for all updates: stage block data and hand the trie diff + disk flush to
    /// the SINGLE persist worker. `commit_depth` selects the commit gate; `wait_for_flush`
    /// selects whether the caller blocks for the flush ack (`true`) or stages inline and
    /// returns immediately once queued (`false`, eliminating stalls behind an in-flight
    /// forkchoice commit or prior flush).
    fn apply_updates(
        &self,
        update_batch: UpdateBatch,
        parent_state_root_hint: Option<H256>,
    ) -> Result<(), StoreError> {
        let (parent_state_root, last_state_root, last_block_number, last_block_hash) =
            self.batch_state_roots(&update_batch, parent_state_root_hint)?;

        let UpdateBatch {
            account_updates,
            storage_updates,
            blocks,
            receipts,
            code_updates,
            commit_depth,
            wait_for_flush,
        } = update_batch;

        // Pair blocks with receipts. Single-block fast path avoids a HashMap
        // allocation; full-sync batch joins by hash.
        let blocks_with_receipts: Vec<(Block, Vec<Receipt>)> = if blocks.len() == 1 {
            let block = blocks.into_iter().next().expect("len == 1");
            let hash = block.hash();
            let r = receipts
                .into_iter()
                .find(|(h, _)| *h == hash)
                .map(|(_, r)| r)
                .unwrap_or_default();
            vec![(block, r)]
        } else {
            let mut receipts_by_hash: std::collections::HashMap<BlockHash, Vec<Receipt>> =
                receipts.into_iter().collect();
            blocks
                .into_iter()
                .map(|b| {
                    let r = receipts_by_hash.remove(&b.hash()).unwrap_or_default();
                    (b, r)
                })
                .collect()
        };

        if !wait_for_flush {
            // Surface any deferred failure from the prior async flush before staging new data.
            take_last_flush_error(&self.last_flush_error)?;

            // Hold `persist_tx` across staging + enqueue so `shutdown()` cannot close the
            // channel and enqueue `Shutdown` between staging and sending.
            let persist_guard = self.persist_tx.lock().map_err(|_| StoreError::LockError)?;
            let tx = persist_guard.as_ref().ok_or_else(|| {
                StoreError::Custom("store persist worker is shutting down".to_string())
            })?;

            // Register before staging and returning so any reader opening `last_state_root`
            // blocks in `gated_snapshot` until the worker installs the trie layer.
            self.pending_trie_roots.register(last_state_root)?;

            // Stage inline under a brief write lock so `newPayload` returns immediately even
            // when the persist worker is currently busy committing an earlier forkchoice root
            // or flushing the prior block to disk. Record newly inserted entries so a failed
            // channel send rolls them back cleanly without exposing orphaned buffered data.
            let mut staged_entries: Vec<(BlockHash, Vec<H256>)> = Vec::new();
            if let Err(e) = mutate_block_buffer(&self.block_data_buffer, |b| {
                let mut codes = Some(code_updates);
                for (block, receipts) in blocks_with_receipts {
                    if let Some(entry) = b.insert(block, receipts, codes.take().unwrap_or_default())
                    {
                        staged_entries.push(entry);
                    }
                }
            }) {
                self.pending_trie_roots.clear(last_state_root);
                return Err(e);
            }

            if let Err(e) = tx.send(PersistMessage::Block(Box::new(BlockPersist {
                blocks: Vec::new(),
                codes: Vec::new(),
                blocks_already_staged: true,
                parent_state_root,
                child_state_root: last_state_root,
                account_updates,
                storage_updates,
                commit_depth,
                wait_for_flush: false,
                block_number: last_block_number,
                block_hash: last_block_hash,
                ack: None,
            }))) {
                let _ = mutate_block_buffer(&self.block_data_buffer, |b| {
                    b.rollback_staged(&staged_entries);
                });
                self.pending_trie_roots.clear(last_state_root);
                return Err(StoreError::Custom(format!(
                    "failed to send block persist: {e}"
                )));
            }
            return Ok(());
        }

        // wait_for_flush=true: register pending root, send to worker under lock, then wait.
        let (ack_tx, ack_rx) = sync_channel(1);
        {
            let persist_guard = self.persist_tx.lock().map_err(|_| StoreError::LockError)?;
            let tx = persist_guard.as_ref().ok_or_else(|| {
                StoreError::Custom("store persist worker is shutting down".to_string())
            })?;
            self.pending_trie_roots.register(last_state_root)?;
            if let Err(e) = tx.send(PersistMessage::Block(Box::new(BlockPersist {
                blocks: blocks_with_receipts,
                codes: code_updates,
                blocks_already_staged: false,
                parent_state_root,
                child_state_root: last_state_root,
                account_updates,
                storage_updates,
                commit_depth,
                wait_for_flush: true,
                block_number: last_block_number,
                block_hash: last_block_hash,
                ack: Some(ack_tx),
            }))) {
                self.pending_trie_roots.clear(last_state_root);
                return Err(StoreError::Custom(format!(
                    "failed to send block persist: {e}"
                )));
            }
        }
        ack_rx
            .recv()
            .map_err(|e| StoreError::Custom(format!("block persist ack failed: {e}")))??;

        Ok(())
    }

    /// Opens (or creates) a store at `path` with the default [`StoreConfig`].
    ///
    /// Production callers that need to override storage tunables (e.g. the RocksDB
    /// block cache size from a CLI option) should use [`Store::new_with_config`].
    pub fn new(path: impl AsRef<Path>, engine_type: EngineType) -> Result<Self, StoreError> {
        Self::new_with_config(path, engine_type, StoreConfig::default())
    }

    /// Opens (or creates) a store at `path`, applying the supplied [`StoreConfig`].
    pub fn new_with_config(
        path: impl AsRef<Path>,
        engine_type: EngineType,
        config: StoreConfig,
    ) -> Result<Self, StoreError> {
        let code_cache_size = config.code_cache_size.unwrap_or(CODE_CACHE_MAX_SIZE);
        let store = Self::open_with_config(path, engine_type, config)?;
        if let Ok(mut cache) = store.account_code_cache.lock() {
            cache.max_size = code_cache_size;
        }
        info!(cache_bytes = code_cache_size, "sized bytecode cache");
        Ok(store)
    }

    fn open_with_config(
        path: impl AsRef<Path>,
        engine_type: EngineType,
        // `config` only feeds the RocksDB backend; without that feature it is unused.
        #[cfg_attr(not(feature = "rocksdb"), allow(unused_variables))] config: StoreConfig,
    ) -> Result<Self, StoreError> {
        let db_path = path.as_ref().to_path_buf();

        if engine_type != EngineType::InMemory {
            let version = read_store_schema_version(&db_path)?;

            match version {
                None if db_path.exists() && dir_contains_legacy_db(&db_path)? => {
                    // Pre-metadata DB — cannot migrate safely
                    return Err(StoreError::NotFoundDBVersion);
                }
                None => {
                    // No metadata and no recognizable database files. The directory
                    // may still hold unrelated files (e.g. a JWT secret placed in the
                    // datadir by tooling such as EthDocker, see issue #5680), so treat
                    // this as a fresh datadir and write the initial metadata instead
                    // of erroring out.
                    init_metadata_file(&db_path)?;
                }
                // Neither arm below runs a migration, so neither is a
                // `MigrationFailed`: that variant tells the operator the data may be
                // half-converted, which is false here — the database is untouched.
                Some(v) if v < 1 => {
                    // No ethrex ever wrote a v0 marker; the file is corrupt or hand-edited.
                    return Err(StoreError::IncompatibleDBVersion {
                        found: v,
                        expected: STORE_SCHEMA_VERSION,
                    });
                }
                Some(v) if v > STORE_SCHEMA_VERSION => {
                    // Written by a newer ethrex. Downgrading is unsupported, but the
                    // database is intact: a binary that speaks v{v} opens it as is.
                    return Err(StoreError::IncompatibleDBVersion {
                        found: v,
                        expected: STORE_SCHEMA_VERSION,
                    });
                }
                #[cfg(feature = "rocksdb")]
                Some(v) if v < STORE_SCHEMA_VERSION => {
                    // Open backend, run migrations, then drop obsolete CFs.
                    // Cleanup must happen AFTER migrations so legacy CFs (e.g.
                    // `receipts`) are still readable during the migration.
                    let rocksdb = Arc::new(RocksDBBackend::open(
                        &path,
                        config.rocksdb_block_cache_size,
                    )?);
                    crate::migrations::run_pending_migrations(rocksdb.as_ref(), &db_path, v)?;
                    rocksdb.drop_obsolete_cfs(&path);
                    let backend: Arc<dyn crate::api::StorageBackend> = rocksdb;
                    return Self::from_backend(
                        backend,
                        db_path,
                        DB_COMMIT_THRESHOLD,
                        config.persist_channel_capacity,
                    );
                }
                Some(_) => {
                    // version == STORE_SCHEMA_VERSION, proceed normally.
                    // Without the `rocksdb` feature this also covers v < target,
                    // but that path is unreachable since InMemory is the only
                    // engine type and the outer guard excludes it.
                }
            }
        }

        match engine_type {
            #[cfg(feature = "rocksdb")]
            EngineType::RocksDB => {
                let rocksdb = RocksDBBackend::open(&path, config.rocksdb_block_cache_size)?;
                rocksdb.drop_obsolete_cfs(&path);
                let backend: Arc<dyn StorageBackend> = Arc::new(rocksdb);
                Self::from_backend(
                    backend,
                    db_path,
                    DB_COMMIT_THRESHOLD,
                    config.persist_channel_capacity,
                )
            }
            EngineType::InMemory => {
                let backend = Arc::new(InMemoryBackend::open()?);
                Self::from_backend(
                    backend,
                    db_path,
                    IN_MEMORY_COMMIT_THRESHOLD,
                    config.persist_channel_capacity,
                )
            }
        }
    }

    fn from_backend(
        backend: Arc<dyn StorageBackend>,
        db_path: PathBuf,
        commit_threshold: usize,
        persist_channel_capacity: usize,
    ) -> Result<Self, StoreError> {
        debug!("Initializing Store with {commit_threshold} in-memory diff-layers");
        let (fkv_tx, fkv_rx) = std::sync::mpsc::sync_channel(0);
        let persist_cap = persist_channel_capacity.max(1); // clamp: 0 would be a rendezvous channel
        let (persist_tx, persist_rx) = std::sync::mpsc::sync_channel(persist_cap);

        let (last_written, fkv_is_complete, initial_flushed_upto, initial_has_invalid_chains) = {
            let tx = backend.begin_read()?;
            let last_written = tx
                .get(MISC_VALUES, "last_written".as_bytes())?
                .unwrap_or_else(|| vec![0u8; 64]);
            let fkv_is_complete = last_written == [0xff];
            let last_written = if fkv_is_complete {
                vec![0xff; 64]
            } else {
                last_written
            };
            let initial_flushed_upto = match tx.get(MISC_VALUES, FLUSHED_UPTO_KEY)? {
                Some(bytes) => decode_flushed_upto(&bytes)?,
                None => 0,
            };
            let initial_has_invalid_chains = tx.last_key(INVALID_CHAINS)?.is_some();
            (
                last_written,
                fkv_is_complete,
                initial_flushed_upto,
                initial_has_invalid_chains,
            )
        };
        let mut initial_buffer = BlockDataBuffer::new();
        initial_buffer.set_flushed_upto(initial_flushed_upto);

        let mut background_threads = Vec::new();
        let safe_commit_root = Arc::new(RwLock::new(H256::zero()));
        let last_computed_flatkeyvalue = Arc::new(RwLock::new(last_written));
        let fkv_complete = Arc::new(std::sync::atomic::AtomicBool::new(fkv_is_complete));
        let mut store = Self {
            db_path,
            backend,
            chain_config: Default::default(),
            latest_block_header: Default::default(),
            trie_cache: Arc::new(RwLock::new(Arc::new(TrieLayerCache::new_with_safe_commit(
                commit_threshold,
                safe_commit_root.clone(),
            )))),
            trie_commits: Arc::default(),
            flatkeyvalue_control_tx: FlatKeyValueControl {
                tx: fkv_tx,
                frontier: last_computed_flatkeyvalue.clone(),
                complete: fkv_complete.clone(),
                epoch: Arc::default(),
            },
            block_data_buffer: Arc::new(RwLock::new(initial_buffer)),
            persist_tx: Arc::new(Mutex::new(Some(persist_tx))),
            last_flush_error: Arc::new(Mutex::new(None)),
            pending_trie_roots: Arc::new(PendingTrieRoots::default()),
            last_computed_flatkeyvalue,
            fkv_complete,
            has_invalid_chains: Arc::new(std::sync::atomic::AtomicBool::new(
                initial_has_invalid_chains,
            )),
            account_code_cache: Arc::new(Mutex::new(CodeCache::default())),
            code_metadata_cache: Arc::new(Mutex::new(LruCache::with_hasher(
                NonZeroUsize::new(CODE_METADATA_CACHE_MAX_ENTRIES).unwrap_or(NonZeroUsize::MIN),
                SeededState::default(),
            ))),
            fcu_lock: Arc::new(tokio::sync::Mutex::new(())),
            safe_commit_root,
            journal_pruning_paused: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            sync_status_changed: Arc::new(tokio::sync::watch::Sender::new(())),
            background_threads: Default::default(),
        };
        let backend_clone = store.backend.clone();
        let last_computed_fkv = store.last_computed_flatkeyvalue.clone();
        let fkv_complete_clone = store.fkv_complete.clone();
        background_threads.push(std::thread::spawn(move || {
            ethrex_common::utils::pin_current_thread_to_hybrid_e_cores();
            let rx = fkv_rx;
            // Each Continue runs the generator: it returns at once when the flat tables are
            // complete, and regenerates them when a reorg lowered the frontier on disk.
            loop {
                loop {
                    match rx.recv() {
                        Ok(FKVGeneratorControlMessage::Continue) => break,
                        Ok(FKVGeneratorControlMessage::Stop(parked)) => {
                            let _ = parked.send(());
                        }
                        Err(std::sync::mpsc::RecvError) => {
                            debug!("Closing FlatKeyValue generator.");
                            return;
                        }
                    }
                }

                if let Err(err) = flatkeyvalue_generator(
                    &backend_clone,
                    &last_computed_fkv,
                    &fkv_complete_clone,
                    &rx,
                ) {
                    error!("Error while generating FlatKeyValue: {err}");
                    return;
                }
            }
        }));
        // The single persist worker: sole swapper of `block_data_buffer`, sole
        // builder of trie diff-layers. One DB transaction per `Block` message.
        let persist_backend = store.backend.clone();
        let persist_buffer = store.block_data_buffer.clone();
        let persist_trie_cache = store.trie_cache.clone();
        let persist_trie_commits = store.trie_commits.clone();
        let persist_pending_roots = store.pending_trie_roots.clone();
        let persist_fkv_ctl = store.flatkeyvalue_control_tx.clone();
        let persist_last_flush_error = store.last_flush_error.clone();
        background_threads.push(std::thread::spawn(move || {
            ethrex_common::utils::pin_current_thread_to_hybrid_workers();
            let rx = persist_rx;
            loop {
                match rx.recv() {
                    Ok(PersistMessage::Block(bp)) => {
                        let bp = *bp;
                        if !bp.blocks_already_staged {
                            let staged = mutate_block_buffer(&persist_buffer, move |b| {
                                let mut codes = Some(bp.codes);
                                for (block, receipts) in bp.blocks {
                                    b.insert(block, receipts, codes.take().unwrap_or_default());
                                }
                            });
                            if let Err(e) = staged {
                                persist_pending_roots.clear(bp.child_state_root);
                                if let Some(ack) = bp.ack {
                                    let _ = ack.send(Err(e));
                                } else {
                                    record_flush_error(&persist_last_flush_error, e);
                                }
                                continue;
                            }
                        }
                        // Build + install the trie layer; clear the read gate.
                        if let Err(err) = apply_trie_phase1(
                            &persist_trie_cache,
                            &persist_pending_roots,
                            bp.parent_state_root,
                            bp.child_state_root,
                            bp.block_number,
                            bp.block_hash,
                            bp.account_updates,
                            bp.storage_updates,
                        ) {
                            error!("persist worker trie phase-1 failed: {err}");
                            if let Some(ack) = bp.ack {
                                let _ = ack.send(Err(err));
                            } else {
                                record_flush_error(&persist_last_flush_error, err);
                            }
                            continue;
                        }
                        // Flush block data + commit bottom trie layer when due.
                        let flushed = flush_block_data(persist_backend.as_ref(), &persist_buffer)
                            .inspect_err(|err| error!("flush_block_data failed: {err}"))
                            .and_then(|_| {
                                commit_trie_if_due(
                                    persist_backend.as_ref(),
                                    &persist_trie_cache,
                                    &persist_trie_commits,
                                    &persist_fkv_ctl,
                                    bp.parent_state_root,
                                    bp.commit_depth,
                                    bp.wait_for_flush,
                                )
                            });
                        // ACK-AFTER-FLUSH: fold in any prior deferred error. Live path
                        // (`ack: None`): stash any failure for the next caller/ping/shutdown.
                        if let Some(ack) = bp.ack {
                            let prior = take_last_flush_error(&persist_last_flush_error);
                            let _ = ack.send(prior.and(flushed));
                        } else if let Err(err) = flushed {
                            record_flush_error(&persist_last_flush_error, err);
                        }
                    }
                    Ok(PersistMessage::Commit(root)) => match persist_trie_cache.read() {
                        Ok(guard) => {
                            let trie = guard.clone();
                            drop(guard);
                            // Forkchoice-driven flush is the live (non-batch) path, so
                            // journaling is enabled: pass `is_batch = false`.
                            let _ = commit_to_disk(
                                persist_backend.as_ref(),
                                &persist_fkv_ctl,
                                &persist_trie_cache,
                                &persist_trie_commits,
                                &trie,
                                root,
                                false,
                            )
                            .inspect_err(|err| error!("commit_to_disk failed: {err}"));
                        }
                        Err(_) => error!("trie cache lock poisoned during commit"),
                    },
                    Ok(PersistMessage::Ping(ack)) => {
                        // Idle handshake: reached only after all earlier Block
                        // messages are fully processed. Carry the pending flush
                        // result so a live-path failure is not silently dropped.
                        let _ = ack.send(take_last_flush_error(&persist_last_flush_error));
                    }
                    Ok(PersistMessage::Shutdown { ack }) => {
                        // Drain any in-flight messages that raced into the channel right
                        // before `persist_closed` was observed, so no accepted block is left
                        // unflushed or with an uncleared pending trie root.
                        while let Ok(msg) = rx.try_recv() {
                            match msg {
                                PersistMessage::Block(bp) => {
                                    let bp = *bp;
                                    if !bp.blocks_already_staged {
                                        let staged =
                                            mutate_block_buffer(&persist_buffer, move |b| {
                                                let mut codes = Some(bp.codes);
                                                for (block, receipts) in bp.blocks {
                                                    b.insert(
                                                        block,
                                                        receipts,
                                                        codes.take().unwrap_or_default(),
                                                    );
                                                }
                                            });
                                        if let Err(e) = staged {
                                            persist_pending_roots.clear(bp.child_state_root);
                                            if let Some(block_ack) = bp.ack {
                                                let _ = block_ack.send(Err(e));
                                            } else {
                                                record_flush_error(&persist_last_flush_error, e);
                                            }
                                            continue;
                                        }
                                    }
                                    if let Err(err) = apply_trie_phase1(
                                        &persist_trie_cache,
                                        &persist_pending_roots,
                                        bp.parent_state_root,
                                        bp.child_state_root,
                                        bp.block_number,
                                        bp.block_hash,
                                        bp.account_updates,
                                        bp.storage_updates,
                                    ) {
                                        if let Some(block_ack) = bp.ack {
                                            let _ = block_ack.send(Err(err));
                                        } else {
                                            record_flush_error(&persist_last_flush_error, err);
                                        }
                                    } else if let Some(block_ack) = bp.ack {
                                        let _ = block_ack.send(Ok(()));
                                    }
                                }
                                PersistMessage::Ping(ping_ack) => {
                                    let _ = ping_ack
                                        .send(take_last_flush_error(&persist_last_flush_error));
                                }
                                PersistMessage::Commit(_) | PersistMessage::Shutdown { .. } => {}
                            }
                        }
                        // Graceful shutdown: drain (already guaranteed by FIFO) and
                        // force-flush the not-yet-flushed block-data tail. The trie
                        // diff-layers stay in memory and are dropped on exit: the
                        // on-disk trie is a single-version path store, so committing
                        // the non-finalized tail would make a post-restart reorg
                        // unrecoverable. Those layers re-execute on the next start.
                        let result = flush_block_data(persist_backend.as_ref(), &persist_buffer);
                        let prior = take_last_flush_error(&persist_last_flush_error);
                        let _ = ack.send(prior.and(result));
                        // No more work will follow a shutdown request.
                        return;
                    }
                    Err(_) => return,
                }
            }
        }));
        store.background_threads = Arc::new(ThreadList {
            list: background_threads,
        });
        Ok(store)
    }

    /// Opens (or creates) a store at `store_path` and seeds it from the
    /// given genesis file, using the default [`StoreConfig`].
    pub async fn new_from_genesis(
        store_path: &Path,
        engine_type: EngineType,
        genesis_path: &str,
    ) -> Result<Self, StoreError> {
        Self::new_from_genesis_with_config(
            store_path,
            engine_type,
            genesis_path,
            StoreConfig::default(),
        )
        .await
    }

    /// Opens (or creates) a store at `store_path` from genesis, applying the
    /// supplied [`StoreConfig`].
    pub async fn new_from_genesis_with_config(
        store_path: &Path,
        engine_type: EngineType,
        genesis_path: &str,
        config: StoreConfig,
    ) -> Result<Self, StoreError> {
        let file = std::fs::File::open(genesis_path)
            .map_err(|error| StoreError::Custom(format!("Failed to open genesis file: {error}")))?;
        let reader = std::io::BufReader::new(file);
        let genesis: Genesis = serde_json::from_reader(reader)
            .map_err(|e| StoreError::Custom(format!("Failed to deserialize genesis file: {e}")))?;
        let mut store = Self::new_with_config(store_path, engine_type, config)?;
        store.add_initial_state(genesis).await?;
        Ok(store)
    }

    pub async fn get_account_info(
        &self,
        block_number: BlockNumber,
        address: Address,
    ) -> Result<Option<AccountInfo>, StoreError> {
        match self.get_canonical_block_hash(block_number).await? {
            Some(block_hash) => self.get_account_info_by_hash(block_hash, address),
            None => Ok(None),
        }
    }

    pub fn get_account_info_by_hash(
        &self,
        block_hash: BlockHash,
        address: Address,
    ) -> Result<Option<AccountInfo>, StoreError> {
        let Some(state_trie) = self.state_trie(block_hash)? else {
            return Ok(None);
        };
        let hashed_address = hash_address_fixed(&address);

        let Some(encoded_state) = state_trie.get(hashed_address.as_bytes())? else {
            return Ok(None);
        };

        let account_state = AccountState::decode(&encoded_state)?;
        Ok(Some(AccountInfo {
            code_hash: account_state.code_hash,
            balance: account_state.balance,
            nonce: account_state.nonce,
        }))
    }

    pub fn get_account_state_by_acc_hash(
        &self,
        block_hash: BlockHash,
        account_hash: H256,
    ) -> Result<Option<AccountState>, StoreError> {
        let Some(state_trie) = self.state_trie(block_hash)? else {
            return Ok(None);
        };
        let Some(encoded_state) = state_trie.get(account_hash.as_bytes())? else {
            return Ok(None);
        };
        let account_state = AccountState::decode(&encoded_state)?;
        Ok(Some(account_state))
    }

    pub async fn get_fork_id(&self) -> Result<ForkId, StoreError> {
        let chain_config = self.get_chain_config();
        let genesis_header = self
            .load_block_header(0)?
            .ok_or(StoreError::MissingEarliestBlockNumber)?;
        let block_header = self.latest_block_header.get();

        Ok(ForkId::new(
            chain_config,
            genesis_header,
            block_header.timestamp,
            block_header.number,
        ))
    }

    pub async fn get_code_by_account_address(
        &self,
        block_number: BlockNumber,
        address: Address,
    ) -> Result<Option<Code>, StoreError> {
        let Some(block_hash) = self.get_canonical_block_hash(block_number).await? else {
            return Ok(None);
        };
        let Some(state_trie) = self.state_trie(block_hash)? else {
            return Ok(None);
        };
        let hashed_address = hash_address_fixed(&address);
        let Some(encoded_state) = state_trie.get(hashed_address.as_bytes())? else {
            return Ok(None);
        };
        let account_state = AccountState::decode(&encoded_state)?;
        self.get_account_code(account_state.code_hash)
    }

    pub async fn get_nonce_by_account_address(
        &self,
        block_number: BlockNumber,
        address: Address,
    ) -> Result<Option<u64>, StoreError> {
        let Some(block_hash) = self.get_canonical_block_hash(block_number).await? else {
            return Ok(None);
        };
        let Some(state_trie) = self.state_trie(block_hash)? else {
            return Ok(None);
        };
        let hashed_address = hash_address_fixed(&address);
        let Some(encoded_state) = state_trie.get(hashed_address.as_bytes())? else {
            return Ok(None);
        };
        let account_state = AccountState::decode(&encoded_state)?;
        Ok(Some(account_state.nonce))
    }

    /// Applies account updates based on the block's latest storage state
    /// and returns the new state root after the updates have been applied.
    pub fn apply_account_updates_batch(
        &self,
        block_hash: BlockHash,
        account_updates: &[AccountUpdate],
    ) -> Result<Option<AccountUpdatesList>, StoreError> {
        let Some(mut state_trie) = self.state_trie(block_hash)? else {
            return Ok(None);
        };

        Ok(Some(self.apply_account_updates_from_trie_batch(
            &mut state_trie,
            account_updates,
        )?))
    }

    /// Whether an update restarts `account`'s storage trie from the empty root, which the
    /// layer it lands in has to record as a wipe ([`storage_wipe_marker`]).
    ///
    /// `old_root` is the account's storage root before the update. The update drops a
    /// non-empty storage trie (`removed` or `removed_storage`), or it writes slots into an
    /// empty one: a slot the account held before its storage became empty may still have a
    /// flat row, left by a wipe committed before wipes deleted them, and a trie started from
    /// the empty root never names it.
    fn update_wipes_storage(update: &AccountUpdate, old_root: H256) -> bool {
        let drops = (update.removed || update.removed_storage) && old_root != EMPTY_TRIE_HASH;
        let starts_empty = !update.removed
            && !update.added_storage.is_empty()
            && (update.removed_storage || old_root == EMPTY_TRIE_HASH);
        drops || starts_empty
    }

    pub fn apply_account_updates_from_trie_batch<'a>(
        &self,
        state_trie: &mut Trie,
        account_updates: impl IntoIterator<Item = &'a AccountUpdate>,
    ) -> Result<AccountUpdatesList, StoreError> {
        let updates: Vec<&'a AccountUpdate> = account_updates.into_iter().collect();
        let state_root = state_trie.hash_no_commit(&NativeCrypto);

        // Parallelize per-account storage trie updates when addresses are unique and at least
        // two accounts touch storage; fall back to sequential execution otherwise (e.g. if a
        // caller passes multiple updates for the same address in order).
        let mut seen =
            rustc_hash::FxHashSet::with_capacity_and_hasher(updates.len(), Default::default());
        let mut all_unique = true;
        let mut storage_accounts = 0usize;
        for update in &updates {
            if !seen.insert(update.address) {
                all_unique = false;
                break;
            }
            if !update.removed && !update.added_storage.is_empty() {
                storage_accounts += 1;
            }
        }

        let mut ret_storage_updates = Vec::with_capacity(storage_accounts);
        let mut code_updates = Vec::new();

        if all_unique && storage_accounts > 1 {
            let mut storage_work = Vec::with_capacity(storage_accounts);
            for update in updates {
                let hashed_address = hash_address_fixed(&update.address);
                let mut account_state = match state_trie.get(hashed_address.as_bytes())? {
                    Some(encoded_state) => AccountState::decode(&encoded_state)?,
                    None => AccountState::default(),
                };
                let wipe = Self::update_wipes_storage(update, account_state.storage_root);
                if update.removed {
                    state_trie.remove(hashed_address.as_bytes())?;
                    if wipe {
                        ret_storage_updates.push((hashed_address, vec![storage_wipe_marker()]));
                    }
                    continue;
                }
                if update.removed_storage {
                    account_state.storage_root = EMPTY_TRIE_HASH;
                }
                if let Some(info) = &update.info {
                    account_state.nonce = info.nonce;
                    account_state.balance = info.balance;
                    account_state.code_hash = info.code_hash;
                    if let Some(code) = &update.code {
                        code_updates.push((info.code_hash, code.clone()));
                    }
                }
                if !update.added_storage.is_empty() {
                    storage_work.push((hashed_address, account_state, &update.added_storage, wipe));
                } else {
                    if wipe {
                        ret_storage_updates.push((hashed_address, vec![storage_wipe_marker()]));
                    }
                    state_trie.insert(
                        hashed_address.as_bytes().to_vec(),
                        account_state.encode_to_vec(),
                    )?;
                }
            }

            // Acquire layer cache BEFORE opening the storage read view (matching serial
            // `open_storage_trie`) so a concurrent layer flush cannot pair an older DB
            // view with a pruned cache.
            let cache = self.gated_snapshot(state_root)?;
            let read_view = self.backend.begin_read()?;
            let last_written = self.last_written()?;

            let computed = storage_work
                .into_par_iter()
                .map(|(hashed_address, mut account_state, added_storage, wipe)| {
                    let mut storage_trie = self.open_storage_trie_shared(
                        hashed_address,
                        state_root,
                        account_state.storage_root,
                        read_view.clone(),
                        cache.clone(),
                        last_written.clone(),
                    )?;
                    for (storage_key, storage_value) in added_storage {
                        let hashed_key = hash_key_fixed(storage_key);
                        if storage_value.is_zero() {
                            storage_trie.remove(&hashed_key)?;
                        } else {
                            storage_trie
                                .insert(hashed_key.to_vec(), storage_value.encode_to_vec())?;
                        }
                    }
                    let (storage_hash, mut storage_updates) =
                        storage_trie.collect_changes_since_last_hash(&NativeCrypto);
                    if wipe {
                        storage_updates.push(storage_wipe_marker());
                    }
                    account_state.storage_root = storage_hash;
                    Ok((hashed_address, account_state, storage_updates))
                })
                .collect::<Result<Vec<_>, StoreError>>()?;

            for (hashed_address, account_state, storage_updates) in computed {
                ret_storage_updates.push((hashed_address, storage_updates));
                state_trie.insert(
                    hashed_address.as_bytes().to_vec(),
                    account_state.encode_to_vec(),
                )?;
            }
        } else {
            // An address can repeat here. Each account's storage trie stays open across its
            // updates, so a later update continues the trie the earlier ones built, instead
            // of reopening a root whose nodes exist only in this batch's changes, and the
            // account is written once, after its last update.
            struct Pending {
                /// The account after the updates so far; `None` while it does not exist.
                state: Option<AccountState>,
                /// Its storage trie, once an update writes storage or wipes it.
                storage: Option<Trie>,
                /// Whether some update wiped its storage (see `update_wipes_storage`).
                wiped: bool,
            }
            let mut pending: rustc_hash::FxHashMap<H256, Pending> = Default::default();
            let mut order: Vec<H256> = Vec::new();
            for update in updates {
                let hashed_address = hash_address_fixed(&update.address);
                let account = match pending.entry(hashed_address) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        order.push(hashed_address);
                        let state = state_trie
                            .get(hashed_address.as_bytes())?
                            .map(|encoded| AccountState::decode(&encoded))
                            .transpose()?;
                        entry.insert(Pending {
                            state,
                            storage: None,
                            wiped: false,
                        })
                    }
                };
                // The root the account's storage trie was opened at: the parent's, or empty
                // once an update of this batch restarted it. Hashing the open trie instead
                // would mark its changes as collected. A trie restarted from empty only holds
                // slots this batch writes, so marking its wipe again is harmless.
                let opened_root = account
                    .state
                    .as_ref()
                    .map_or(EMPTY_TRIE_HASH, |state| state.storage_root);
                account.wiped |= Self::update_wipes_storage(update, opened_root);
                if update.removed {
                    // Remove account from trie
                    account.state = None;
                    account.storage = None;
                    continue;
                }
                // Add or update AccountState in the trie
                let mut account_state = account.state.take().unwrap_or_default();
                if update.removed_storage {
                    account_state.storage_root = EMPTY_TRIE_HASH;
                    account.storage = Some(Trie::new_temp());
                }
                if let Some(info) = &update.info {
                    account_state.nonce = info.nonce;
                    account_state.balance = info.balance;
                    account_state.code_hash = info.code_hash;
                    // Store updated code in DB
                    if let Some(code) = &update.code {
                        code_updates.push((info.code_hash, code.clone()));
                    }
                }
                // Store the added storage in the account's storage trie
                if !update.added_storage.is_empty() {
                    let storage_trie = match &mut account.storage {
                        Some(trie) => trie,
                        storage @ None => storage.insert(self.open_storage_trie(
                            hashed_address,
                            state_root,
                            account_state.storage_root,
                        )?),
                    };
                    for (storage_key, storage_value) in &update.added_storage {
                        let hashed_key = hash_key_fixed(storage_key);
                        if storage_value.is_zero() {
                            storage_trie.remove(&hashed_key)?;
                        } else {
                            storage_trie
                                .insert(hashed_key.to_vec(), storage_value.encode_to_vec())?;
                        }
                    }
                }
                account.state = Some(account_state);
            }
            for hashed_address in order {
                let Some(account) = pending.remove(&hashed_address) else {
                    continue;
                };
                let mut storage_updates = Vec::new();
                match account.state {
                    None => {
                        state_trie.remove(hashed_address.as_bytes())?;
                    }
                    Some(mut account_state) => {
                        if let Some(mut storage_trie) = account.storage {
                            let (storage_hash, changes) =
                                storage_trie.collect_changes_since_last_hash(&NativeCrypto);
                            account_state.storage_root = storage_hash;
                            storage_updates = changes;
                        }
                        state_trie.insert(
                            hashed_address.as_bytes().to_vec(),
                            account_state.encode_to_vec(),
                        )?;
                    }
                }
                if account.wiped {
                    storage_updates.push(storage_wipe_marker());
                }
                if !storage_updates.is_empty() {
                    ret_storage_updates.push((hashed_address, storage_updates));
                }
            }
        }
        let (state_trie_hash, state_updates) = collect_state_trie_changes(state_trie);

        Ok(AccountUpdatesList {
            state_trie_hash,
            state_updates,
            storage_updates: ret_storage_updates,
            code_updates,
        })
    }

    /// Performs the same actions as apply_account_updates_from_trie
    ///  but also returns the used storage tries with witness recorded
    pub fn apply_account_updates_from_trie_with_witness(
        &self,
        mut state_trie: Trie,
        account_updates: &[AccountUpdate],
        mut storage_tries: StorageTries,
    ) -> Result<(StorageTries, AccountUpdatesList), StoreError> {
        let mut ret_storage_updates = Vec::new();

        let mut code_updates = Vec::new();

        let state_root = state_trie.hash_no_commit(&NativeCrypto);

        // Apply in address order. The guest replays these same updates on the nodes recorded
        // here, and the nodes a removal reads depend on what was inserted before it: a branch
        // left with one child loads that child. Both lists are built from seeded maps, so
        // only a sort keeps the two sides touching the same nodes.
        let mut ordered: Vec<&AccountUpdate> = account_updates.iter().collect();
        ordered.sort_unstable_by_key(|update| update.address);

        for update in ordered {
            let hashed_address = hash_address(&update.address);
            let account_hash = H256::from_slice(&hashed_address);

            if update.removed {
                // The storage root the removal drops, read off a trie that records no witness,
                // so the witness keeps only the nodes the removal itself reads.
                // Off the nodes, as every other read of this path is.
                let old_root = self
                    .open_state_trie(state_root)?
                    .get_from_nodes(&hashed_address)?
                    .map(|encoded| AccountState::decode(&encoded))
                    .transpose()?
                    .map_or(EMPTY_TRIE_HASH, |account| account.storage_root);
                // Remove account from trie
                state_trie.remove(&hashed_address)?;
                if Self::update_wipes_storage(update, old_root) {
                    ret_storage_updates.push((account_hash, vec![storage_wipe_marker()]));
                }

                continue;
            }

            // Add or update AccountState in the trie
            // Fetch current state or create a new state to be inserted
            let mut account_state = match state_trie.get(&hashed_address)? {
                Some(encoded_state) => AccountState::decode(&encoded_state)?,
                None => AccountState::default(),
            };

            let wipe = Self::update_wipes_storage(update, account_state.storage_root);
            if update.removed_storage {
                account_state.storage_root = EMPTY_TRIE_HASH;
            }

            if let Some(info) = &update.info {
                account_state.nonce = info.nonce;

                account_state.balance = info.balance;

                account_state.code_hash = info.code_hash;

                // Store updated code in DB
                if let Some(code) = &update.code {
                    code_updates.push((info.code_hash, code.clone()));
                }
            }

            let mut storage_updates = Vec::new();
            // Store the added storage in the account's storage trie and compute its new root
            if !update.added_storage.is_empty() {
                let (_witness, storage_trie) = match storage_tries.entry(update.address) {
                    Entry::Occupied(value) => {
                        let entry = value.into_mut();
                        if update.removed_storage {
                            // The trie preloaded for execution holds the storage the wipe
                            // dropped: the writes go to an empty one, as the guest's do. The
                            // witness keeps what execution read.
                            entry.1 =
                                self.open_storage_trie(account_hash, state_root, EMPTY_TRIE_HASH)?;
                        }
                        entry
                    }
                    Entry::Vacant(vacant) => {
                        let trie = self.open_storage_trie(
                            account_hash,
                            state_root,
                            account_state.storage_root,
                        )?;
                        vacant.insert(TrieLogger::open_trie(trie))
                    }
                };

                for (storage_key, storage_value) in &update.added_storage {
                    let hashed_key = hash_key(storage_key);

                    if storage_value.is_zero() {
                        storage_trie.remove(&hashed_key)?;
                    } else {
                        storage_trie.insert(hashed_key, storage_value.encode_to_vec())?;
                    }
                }

                let (storage_hash, changes) =
                    storage_trie.collect_changes_since_last_hash(&NativeCrypto);
                account_state.storage_root = storage_hash;
                storage_updates = changes;
            }
            if wipe {
                storage_updates.push(storage_wipe_marker());
            }
            if !storage_updates.is_empty() {
                ret_storage_updates.push((account_hash, storage_updates));
            }

            state_trie.insert(hashed_address, account_state.encode_to_vec())?;
        }

        let (state_trie_hash, state_updates) = collect_state_trie_changes(&mut state_trie);

        let account_updates_list = AccountUpdatesList {
            state_trie_hash,
            state_updates,
            storage_updates: ret_storage_updates,
            code_updates,
        };

        Ok((storage_tries, account_updates_list))
    }

    /// Adds all genesis accounts and returns the genesis block's state_root
    pub async fn setup_genesis_state_trie(
        &self,
        genesis_accounts: BTreeMap<Address, GenesisAccount>,
    ) -> Result<H256, StoreError> {
        let mut storage_trie_nodes = vec![];
        let mut genesis_state_trie = self.open_direct_state_trie(EMPTY_TRIE_HASH)?;
        for (address, account) in genesis_accounts {
            let hashed_address = hash_address(&address);
            let h256_hashed_address = H256::from_slice(&hashed_address);

            // Store account code (as this won't be stored in the trie)
            let code = Code::from_bytecode(account.code, &NativeCrypto);
            let code_hash = code.hash;
            self.add_account_code(code).await?;

            // Store the account's storage in a clean storage trie and compute its root
            let mut storage_trie =
                self.open_direct_storage_trie(h256_hashed_address, EMPTY_TRIE_HASH)?;
            for (storage_key, storage_value) in account.storage {
                if !storage_value.is_zero() {
                    let hashed_key = hash_key(&H256(storage_key.to_big_endian()));
                    storage_trie.insert(hashed_key, storage_value.encode_to_vec())?;
                }
            }

            let (storage_root, storage_nodes) =
                storage_trie.collect_changes_since_last_hash(&NativeCrypto);

            storage_trie_nodes.extend(
                storage_nodes
                    .into_iter()
                    .map(|(path, n)| (apply_prefix(Some(h256_hashed_address), path).into_vec(), n)),
            );

            // Add account to trie
            let account_state = AccountState {
                nonce: account.nonce,
                balance: account.balance,
                storage_root,
                code_hash,
            };
            genesis_state_trie.insert(hashed_address, account_state.encode_to_vec())?;
        }

        let (state_root, account_trie_nodes) =
            genesis_state_trie.collect_changes_since_last_hash(&NativeCrypto);
        let account_trie_nodes = account_trie_nodes
            .into_iter()
            .map(|(path, n)| (apply_prefix(None, path).into_vec(), n))
            .collect::<Vec<_>>();

        let mut tx = self.backend.begin_write()?;
        tx.put_batch(ACCOUNT_TRIE_NODES, account_trie_nodes)?;
        tx.put_batch(STORAGE_TRIE_NODES, storage_trie_nodes)?;
        tx.commit()?;

        Ok(state_root)
    }

    // Key format: block_number (8 bytes, big-endian) + block_hash (32 bytes)
    fn make_witness_key(block_number: u64, block_hash: &BlockHash) -> Vec<u8> {
        let mut composite_key = Vec::with_capacity(8 + 32);
        composite_key.extend_from_slice(&block_number.to_be_bytes());
        composite_key.extend_from_slice(block_hash.as_bytes());
        composite_key
    }

    /// Stores a pre-serialized execution witness for a block.
    ///
    /// The witness is converted to RPC format (RpcExecutionWitness) before storage
    /// to avoid expensive `encode_subtrie` traversal on every read. This pre-computes
    /// the serialization at write time instead of read time.
    pub fn store_witness(
        &self,
        block_hash: BlockHash,
        block_number: u64,
        witness: ExecutionWitness,
    ) -> Result<(), StoreError> {
        // Convert to RPC format once at storage time
        let rpc_witness = RpcExecutionWitness::try_from(witness)?;
        let key = Self::make_witness_key(block_number, &block_hash);
        let value = serde_json::to_vec(&rpc_witness)?;
        self.write(EXECUTION_WITNESSES, key, value)?;
        // Clean up old witnesses (keep only last 128)
        self.cleanup_old_witnesses(block_number)
    }

    fn cleanup_old_witnesses(&self, latest_block_number: u64) -> Result<(), StoreError> {
        // If we have less than 128 blocks, no cleanup needed
        if latest_block_number <= MAX_WITNESSES {
            return Ok(());
        }

        let threshold = latest_block_number - MAX_WITNESSES;

        if let Some(oldest_block_number) = self.get_oldest_witness_number()? {
            let prefix = oldest_block_number.to_be_bytes();
            let mut to_delete = Vec::new();

            {
                let read_txn = self.backend.begin_read()?;
                let iter = read_txn.prefix_iterator(EXECUTION_WITNESSES, &prefix)?;

                // We may have multiple witnesses for the same block number (forks)
                for item in iter {
                    let (key, _value) = item?;
                    let mut block_number_bytes = [0u8; 8];
                    block_number_bytes.copy_from_slice(&key[0..8]);
                    let block_number = u64::from_be_bytes(block_number_bytes);
                    if block_number > threshold {
                        break;
                    }
                    to_delete.push(key.to_vec());
                }
            }

            for key in to_delete {
                self.delete(EXECUTION_WITNESSES, key)?;
            }
        };

        self.update_oldest_witness_number(threshold + 1)?;

        Ok(())
    }

    fn update_oldest_witness_number(&self, oldest_block_number: u64) -> Result<(), StoreError> {
        self.write(
            MISC_VALUES,
            b"oldest_witness_block_number".to_vec(),
            oldest_block_number.to_le_bytes().to_vec(),
        )?;
        Ok(())
    }

    fn get_oldest_witness_number(&self) -> Result<Option<u64>, StoreError> {
        let Some(value) = self.read(MISC_VALUES, b"oldest_witness_block_number".to_vec())? else {
            return Ok(None);
        };

        let array: [u8; 8] = value.as_slice().try_into().map_err(|_| {
            StoreError::Custom("Invalid oldest witness block number bytes".to_string())
        })?;
        Ok(Some(u64::from_le_bytes(array)))
    }

    /// Returns the raw JSON bytes of a cached witness for a block.
    ///
    /// This is the most efficient method for the RPC handler since it avoids
    /// deserialization and re-serialization. The bytes can be parsed directly
    /// as a JSON Value for the RPC response.
    pub fn get_witness_json_bytes(
        &self,
        block_number: u64,
        block_hash: BlockHash,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let key = Self::make_witness_key(block_number, &block_hash);
        self.read(EXECUTION_WITNESSES, key)
    }

    /// Returns the deserialized RpcExecutionWitness for a block.
    ///
    /// Prefer `get_witness_json_bytes` when you need to return the witness
    /// as JSON (e.g., for RPC responses) to avoid re-serialization.
    pub fn get_witness_by_number_and_hash(
        &self,
        block_number: u64,
        block_hash: BlockHash,
    ) -> Result<Option<RpcExecutionWitness>, StoreError> {
        let key = Self::make_witness_key(block_number, &block_hash);
        match self.read(EXECUTION_WITNESSES, key)? {
            Some(value) => {
                let witness: RpcExecutionWitness = serde_json::from_slice(&value)?;
                Ok(Some(witness))
            }
            None => Ok(None),
        }
    }

    /// Stores a block access list for a given block hash.
    pub fn store_block_access_list(
        &self,
        block_hash: BlockHash,
        bal: &BlockAccessList,
    ) -> Result<(), StoreError> {
        let mut value = vec![];
        bal.encode(&mut value);
        self.store_block_access_list_encoded(block_hash, value)
    }

    /// Store a block access list the caller has already RLP-encoded, so a caller
    /// that also needs the encoded size does not encode it twice.
    pub fn store_block_access_list_encoded(
        &self,
        block_hash: BlockHash,
        encoded: Vec<u8>,
    ) -> Result<(), StoreError> {
        self.write(BLOCK_ACCESS_LISTS, block_hash.as_bytes().to_vec(), encoded)
    }

    /// Returns the block access list for a given block hash, if stored.
    pub fn get_block_access_list(
        &self,
        block_hash: BlockHash,
    ) -> Result<Option<BlockAccessList>, StoreError> {
        let key = block_hash.as_bytes().to_vec();
        match self.read(BLOCK_ACCESS_LISTS, key)? {
            Some(value) => {
                let bal = BlockAccessList::decode(&value)
                    .map_err(|e| StoreError::Custom(format!("Failed to decode BAL: {e}")))?;
                Ok(Some(bal))
            }
            None => Ok(None),
        }
    }

    /// Fetches block access lists for a slice of block hashes, preserving order.
    ///
    /// Returns `None` at any position where the BAL is unavailable (unknown block,
    /// pre-Amsterdam block, or pruned data). Never errors for individual missing entries.
    pub fn iter_block_access_lists_by_hashes(
        &self,
        hashes: &[BlockHash],
    ) -> Result<Vec<Option<BlockAccessList>>, StoreError> {
        let mut out = Vec::with_capacity(hashes.len());
        for hash in hashes {
            out.push(self.get_block_access_list(*hash)?);
        }
        Ok(out)
    }

    pub async fn add_initial_state(&mut self, genesis: Genesis) -> Result<(), StoreError> {
        self.add_initial_state_inner(genesis, false).await
    }

    /// Like [`Store::add_initial_state`], but trusts a pre-existing datadir's
    /// state instead of validating it against the provided genesis. If a genesis
    /// header is already stored, it is kept as-is rather than recomputing the
    /// genesis state root from `genesis.alloc` and rejecting on mismatch. The
    /// chain config from the genesis file is still applied either way.
    ///
    /// Intended for booting a datadir produced out-of-band (e.g. by a state
    /// generator that writes the state trie directly and emits a genesis file
    /// with an empty `alloc`), where the operator vouches for the stored state
    /// root. Has no effect on a fresh datadir: the genesis is built normally.
    pub async fn add_initial_state_skip_validation(
        &mut self,
        genesis: Genesis,
    ) -> Result<(), StoreError> {
        self.add_initial_state_inner(genesis, true).await
    }

    async fn add_initial_state_inner(
        &mut self,
        genesis: Genesis,
        skip_genesis_validation: bool,
    ) -> Result<(), StoreError> {
        debug!("Storing initial state from genesis");

        // Obtain genesis block
        let genesis_block = genesis.get_block();
        let genesis_block_number = genesis_block.header.number;

        let genesis_hash = genesis_block.hash();

        let stored_genesis_header = self.load_block_header(genesis_block_number)?;

        // Always set the chain config from the genesis file. The in-memory
        // `chain_config` starts at `Default::default()` on every boot and is
        // not reloaded from the datadir, so skipping this would leave the store
        // with the wrong chainId and an empty fork schedule. Skip-validation
        // only waives the genesis state-root/header check; the `config` section
        // of the genesis file is still authoritative and must be applied.
        self.set_chain_config(&genesis.config).await?;

        // The cache can't be empty. Clamp the head to the durable block: after a
        // crash, `LatestBlockNumber` can be ahead of `flushed_upto` (FCU writes the
        // head synchronously while block bodies are buffered), so loading the raw
        // latest header would brick boot when its body was never flushed.
        if let Some(latest) = self.load_latest_block_number().await? {
            self.anchor_to_durable_head(latest).await?;
        }

        match stored_genesis_header {
            Some(header) if skip_genesis_validation => {
                info!(
                    stored_genesis = %header.hash(),
                    "Skipping genesis state validation; trusting the genesis header and state already stored in the datadir"
                );
                self.regenerate_flat_tables_from_before_wipe_fix(genesis.timestamp)?;
                return Ok(());
            }
            Some(header) if header.hash() == genesis_hash => {
                info!("Received genesis file matching a previously stored one, nothing to do");
                self.regenerate_flat_tables_from_before_wipe_fix(genesis.timestamp)?;
                return Ok(());
            }
            Some(_) => {
                error!(
                    "The chain configuration stored in the database is incompatible with the provided configuration. If you intended to switch networks, choose another datadir or clear the database (e.g., run `ethrex removedb`) and try again."
                );
                return Err(StoreError::IncompatibleChainConfig);
            }
            None => {
                self.add_block_header(genesis_hash, genesis_block.header.clone())
                    .await?
            }
        }
        // Store genesis accounts
        // TODO: Should we use this root instead of computing it before the block hash check?
        let genesis_state_root = self.setup_genesis_state_trie(genesis.alloc).await?;
        debug_assert_eq!(genesis_state_root, genesis_block.header.state_root);

        // Store genesis block
        info!(hash = %genesis_hash, "Storing genesis block");

        self.add_block(genesis_block).await?;
        self.update_earliest_block_number(genesis_block_number)
            .await?;
        // A new database tracks its history bounds from the first block, so it has none
        // from before the tracking to reconcile. Only this path marks one: the early
        // returns above are for a database that already holds a genesis, which may
        // predate the tracking. They need the genesis to be canonical, which only the
        // forkchoice update below makes it, so a stop before that repeats this path
        // and cannot leave a new database unmarked.
        self.mark_history_bounds_reconciled(None).await?;
        self.forkchoice_update(vec![], genesis_block_number, genesis_hash, None, None)
            .await?;
        self.regenerate_flat_tables_from_before_wipe_fix(genesis.timestamp)?;
        Ok(())
    }

    /// Has the flat tables regenerated, once, when they may hold rows that storage wipes
    /// committed by an earlier binary left behind. Runs after the genesis is validated, so
    /// the fork schedule it reads is the database's.
    ///
    /// Before wipes deleted their accounts' flat storage rows, a SELFDESTRUCT before Cancun
    /// left the destroyed contract's rows in place, and a contract redeployed at the address
    /// before this binary ran reads them back for every slot it never wrote. Nothing on disk
    /// tells those accounts apart, or whether the database executed the blocks that wiped
    /// storage or was snap-synced past them, and checking every row against the trie costs
    /// as much as regenerating the tables. So a database the v4 → v5 migration marked, whose
    /// chain had forks before Cancun after genesis and whose flat tables were started, has
    /// them regenerated; reads walk the trie past the frontier until the generator is done.
    fn regenerate_flat_tables_from_before_wipe_fix(
        &self,
        genesis_timestamp: u64,
    ) -> Result<(), StoreError> {
        let read = self.backend.begin_read()?;
        if read
            .get(MISC_VALUES, FLAT_STORAGE_WIPES_PENDING_KEY)?
            .is_none()
        {
            return Ok(());
        }
        let started = read
            .get(MISC_VALUES, "last_written".as_bytes())?
            .is_some_and(|frontier| !frontier.is_empty());
        drop(read);
        let wipes_possible = self
            .chain_config
            .cancun_time
            .is_none_or(|cancun| cancun > genesis_timestamp);
        let regenerate = started && wipes_possible;
        // Generation resumes on the next trie commit, or on `generate_flatkeyvalue`, which
        // startup calls in full sync mode; in snap mode, which must not generate over a
        // state still being downloaded, it waits for the commit. Stopping the generator here
        // keeps this safe if it runs already.
        if regenerate {
            self.flatkeyvalue_control_tx.stop();
        }
        let mut tx = self.backend.begin_write()?;
        if regenerate {
            warn!(
                "Regenerating the flat key-value tables: they may hold storage slots that \
                 contracts destroyed before Cancun left behind. Reads walk the trie until \
                 the regeneration completes."
            );
            // An absent frontier makes the generator clear both tables and start over.
            tx.delete(MISC_VALUES, "last_written".as_bytes())?;
        }
        tx.delete(MISC_VALUES, FLAT_STORAGE_WIPES_PENDING_KEY)?;
        tx.commit()?;
        if regenerate {
            self.flatkeyvalue_control_tx
                .lower_frontier(&flat_regeneration_frontier(&[]))?;
        }
        Ok(())
    }

    pub async fn load_initial_state(&self) -> Result<(), StoreError> {
        info!("Loading initial state from DB");
        let Some(latest) = self.load_latest_block_number().await? else {
            return Err(StoreError::MissingLatestBlockNumber);
        };
        // Use the same durable-head clamp as the node boot path so export and the
        // running node agree on the head. The persisted head is only rewritten when
        // it actually moved, so a plain export run does not mutate `CHAIN_DATA`.
        self.anchor_to_durable_head(latest).await?;
        Ok(())
    }

    pub fn get_storage_at(
        &self,
        block_number: BlockNumber,
        address: Address,
        storage_key: H256,
    ) -> Result<Option<U256>, StoreError> {
        match self.get_block_header(block_number)? {
            Some(header) => self.get_storage_at_root(header.state_root, address, storage_key),
            None => Ok(None),
        }
    }

    pub fn get_storage_at_root(
        &self,
        state_root: H256,
        address: Address,
        storage_key: H256,
    ) -> Result<Option<U256>, StoreError> {
        self.retry_on_flat_change(|| self.storage_at_root_once(state_root, address, storage_key))
    }

    /// Runs a read that consults the flat tables through a frontier it loaded itself, not
    /// through a bound snapshot, until no commit lowered the frontier or deleted flat rows
    /// while it ran (see `FlatKeyValueControl::epoch`). A read that overlapped one may
    /// have trusted a row that went away, or missed one, and is taken again; the next
    /// attempt sees the lowered frontier. Commits that change the epoch are rare: a deep
    /// reorg, the startup repair, a commit that wipes a contract's storage.
    fn retry_on_flat_change<T>(
        &self,
        mut read: impl FnMut() -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        loop {
            let epoch = self.flatkeyvalue_control_tx.epoch();
            let result = read();
            if self.flatkeyvalue_control_tx.epoch() == epoch {
                return result;
            }
        }
    }

    fn storage_at_root_once(
        &self,
        state_root: H256,
        address: Address,
        storage_key: H256,
    ) -> Result<Option<U256>, StoreError> {
        // Pre-acquire shared resources once for both trie opens
        let read_view = self.backend.begin_read()?;
        let cache = self.gated_snapshot(state_root)?;
        let last_written = self.last_written()?;
        self.storage_at_with(
            state_root,
            address,
            storage_key,
            read_view,
            cache,
            last_written,
        )
    }

    /// [`Self::get_storage_at_root`] over resources the caller already holds,
    /// such as a [`StateView`]'s.
    fn storage_at_with(
        &self,
        state_root: H256,
        address: Address,
        storage_key: H256,
        read_view: Arc<dyn StorageReadView>,
        cache: Arc<TrieLayerCache>,
        last_written: Vec<u8>,
    ) -> Result<Option<U256>, StoreError> {
        let account_hash = hash_address_fixed(&address);
        // While a deep-reorg overlay serves this root, flat-KV reads must
        // go through the trie: journal entries written while the FKV generator was
        // running lack pre-images for keys past the generator frontier, so disk
        // flat-KV may hold the generator's stale values. `TrieWrapper` already
        // forces the trie-node read path in this window; mirror the gate here so
        // the EMPTY_TRIE_HASH shortcut doesn't bypass it.
        let use_fkv = Self::flatkeyvalue_computed_with_last_written(account_hash, &last_written)
            && !cache.overlay_serves(state_root);

        // The account is read even when the slot comes from the flat tables: an absent account
        // or an empty storage trie holds no slot, whatever those tables still hold for it.
        let state_trie = self.open_state_trie_shared(
            state_root,
            read_view.clone(),
            cache.clone(),
            last_written.clone(),
        )?;
        let Some(encoded_account) = state_trie.get(account_hash.as_bytes())? else {
            return Ok(None);
        };
        let account = AccountState::decode(&encoded_account)?;
        if account.storage_root == EMPTY_TRIE_HASH {
            return Ok(None);
        }
        let storage_root = if use_fkv {
            // We will use FKVs, we don't need the root
            EMPTY_TRIE_HASH
        } else {
            account.storage_root
        };
        let storage_trie = self.open_storage_trie_shared(
            account_hash,
            state_root,
            storage_root,
            read_view,
            cache,
            last_written,
        )?;

        let hashed_key = hash_key_fixed(&storage_key);
        storage_trie
            .get(&hashed_key)?
            .map(|rlp| U256::decode(&rlp).map_err(StoreError::RLPDecode))
            .transpose()
    }

    /// Gets storage value when the account hash and storage root are already known.
    ///
    /// This skips the state-trie account lookup and account RLP decode done by
    /// [`Self::get_storage_at_root`], and directly opens the account storage trie.
    pub fn get_storage_at_root_with_known_storage_root(
        &self,
        state_root: H256,
        account_hash: H256,
        storage_root: H256,
        storage_key: H256,
    ) -> Result<Option<U256>, StoreError> {
        self.retry_on_flat_change(|| {
            self.storage_at_known_root_once(state_root, account_hash, storage_root, storage_key)
        })
    }

    fn storage_at_known_root_once(
        &self,
        state_root: H256,
        account_hash: H256,
        storage_root: H256,
        storage_key: H256,
    ) -> Result<Option<U256>, StoreError> {
        // The empty state holds no slot, and neither does a storage trie with the empty root,
        // whatever the flat tables still hold for accounts from before their storage was removed.
        if state_root == EMPTY_TRIE_HASH || storage_root == EMPTY_TRIE_HASH {
            return Ok(None);
        }
        // Zero-allocation direct FlatKeyValue fast path when FKV generation is complete
        // and no deep-reorg overlay serves `state_root`.
        if self.fkv_complete.load(Ordering::SeqCst) {
            let cache = self.gated_snapshot(state_root)?;
            if !cache.overlay_serves(state_root) {
                let hashed_key = hash_key_fixed(&storage_key);
                let mut key = [0u8; 131];
                for (i, &b) in account_hash.as_bytes().iter().enumerate() {
                    key[i * 2] = b >> 4;
                    key[i * 2 + 1] = b & 0x0f;
                }
                key[64] = 16;
                key[65] = 17;
                for (i, &b) in hashed_key.iter().enumerate() {
                    key[66 + i * 2] = b >> 4;
                    key[66 + i * 2 + 1] = b & 0x0f;
                }
                key[130] = 16;
                if let Some(decoded) = cache.get_with(state_root, &key, |bytes| {
                    if bytes.is_empty() {
                        Ok(None)
                    } else {
                        U256::decode(bytes).map(Some).map_err(StoreError::RLPDecode)
                    }
                }) {
                    return decoded;
                }
                #[cfg(test)]
                flat_fast_read_trusted();
                let mut decoded: Result<Option<U256>, StoreError> = Ok(None);
                let io_start = ethrex_common::utils::backend_read_metrics::is_active()
                    .then(std::time::Instant::now);
                let mut io_elapsed = None;
                let _ = self
                    .backend
                    .get_pinned_with(STORAGE_FLATKEYVALUE, &key, &mut |bytes| {
                        if let Some(start) = io_start {
                            io_elapsed = Some(start.elapsed());
                        }
                        if !bytes.is_empty() {
                            decoded = U256::decode(bytes).map(Some).map_err(StoreError::RLPDecode);
                        }
                    })?;
                if let Some(start) = io_start {
                    ethrex_common::utils::backend_read_metrics::record_duration(
                        io_elapsed.unwrap_or_else(|| start.elapsed()),
                    );
                }
                return decoded;
            }
        }

        let cache = self.gated_snapshot(state_root)?;
        let last_written = self.last_written()?;
        // When FKV is active the real storage root is in the flatkeyvalue store,
        // not in the account's RLP-encoded storage_root field. Use EMPTY_TRIE_HASH
        // so open_storage_trie_shared falls through to the FKV path. While a
        // deep-reorg overlay serves this root, keep the real root instead:
        // disk flat-KV may hold stale generator values, so reads must go through
        // the trie (see `TrieWrapper::flatkeyvalue_computed`).
        let use_fkv = Self::flatkeyvalue_computed_with_last_written(account_hash, &last_written)
            && !cache.overlay_serves(state_root);
        if !use_fkv && storage_root == EMPTY_TRIE_HASH {
            return Ok(None);
        }
        let read_view = self.backend.begin_read()?;
        let storage_root = if use_fkv {
            EMPTY_TRIE_HASH
        } else {
            storage_root
        };
        let storage_trie = self.open_storage_trie_shared(
            account_hash,
            state_root,
            storage_root,
            read_view,
            cache,
            last_written,
        )?;

        let hashed_key = hash_key_fixed(&storage_key);
        storage_trie
            .get(&hashed_key)?
            .map(|rlp| U256::decode(&rlp).map_err(StoreError::RLPDecode))
            .transpose()
    }

    pub fn get_chain_config(&self) -> ChainConfig {
        self.chain_config
    }

    pub async fn get_latest_canonical_block_hash(&self) -> Result<Option<BlockHash>, StoreError> {
        Ok(Some(self.latest_block_header.get().hash()))
    }

    /// Acquires the forkchoice serialization lock so callers (such as
    /// `ethrex_blockchain::fork_choice`) can run ancestry validation, head
    /// invalidation, and `forkchoice_update_locked` atomically with respect to
    /// concurrent forkchoice updates.
    pub async fn lock_fcu(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.fcu_lock.lock().await
    }

    /// Updates the canonical chain while the caller already holds [`Self::lock_fcu`].
    /// Inserts new canonical blocks, removes blocks beyond the new head,
    /// and updates the head, safe, and finalized block pointers.
    /// All operations are performed in a single database transaction.
    pub async fn forkchoice_update_locked(
        &self,
        _guard: &tokio::sync::MutexGuard<'_, ()>,
        new_canonical_blocks: Vec<(BlockNumber, BlockHash)>,
        head_number: BlockNumber,
        head_hash: BlockHash,
        safe: Option<BlockNumber>,
        finalized: Option<BlockNumber>,
    ) -> Result<(), StoreError> {
        // Updates first the latest_block_header to avoid nonce inconsistencies #3927.
        // Snapshot the previous header so we can roll the cache back if the DB
        // write fails — otherwise the cache would point at a block the DB does
        // not consider canonical.
        let previous_head = self.latest_block_header.get();
        let new_head = self
            .get_block_header_by_hash(head_hash)?
            .ok_or_else(|| StoreError::MissingLatestBlockNumber)?;
        self.latest_block_header.update(new_head);
        if let Err(err) = self
            .forkchoice_update_inner(
                new_canonical_blocks,
                head_number,
                head_hash,
                safe,
                finalized,
            )
            .await
        {
            self.latest_block_header.update((*previous_head).clone());
            return Err(err);
        }
        self.notify_sync_status_changed();

        // Refresh the canonical safe-commit root now that the canonical tables reflect the new
        // head. `None` (chain shorter than the threshold, e.g. genesis init at head 0) leaves the
        // cell unchanged so genesis-on-disk is never gated away.
        // No `latest_block_header` rollback on error here (unlike the `inner` failure above): the
        // only error is a poisoned safe-commit `RwLock`, which is an unrecoverable process state.
        if let Some(root) = self.compute_safe_commit_root(head_number)? {
            // Advancing the cell alone does not flush: the commit step (Phase 2) only runs
            // while blocks execute, so an execute-all-then-one-forkchoice flow (e.g. block
            // import) would accumulate every layer and never persist. When the safe-commit
            // root advances, poke the worker to flush the now-committable backlog up to it.
            if self.set_safe_commit_root(root)? {
                let persist_tx = self.persist_tx.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Ok(guard) = persist_tx.lock()
                        && let Some(tx) = guard.as_ref()
                    {
                        let _ = tx.send(PersistMessage::Commit(root));
                    }
                })
                .await;
            }
        }

        Ok(())
    }

    /// Updates the canonical chain.
    /// Inserts new canonical blocks, removes blocks beyond the new head,
    /// and updates the head, safe, and finalized block pointers.
    /// All operations are performed in a single database transaction.
    pub async fn forkchoice_update(
        &self,
        new_canonical_blocks: Vec<(BlockNumber, BlockHash)>,
        head_number: BlockNumber,
        head_hash: BlockHash,
        safe: Option<BlockNumber>,
        finalized: Option<BlockNumber>,
    ) -> Result<(), StoreError> {
        // Serialize concurrent forkchoice updates. Without this, two callers
        // could interleave their `latest_block_header` cache updates with each
        // other's DB writes, leaving the cache inconsistent with the DB or
        // letting a later caller's write reorder relative to the cache update
        // order (see the TOCTOU discussion around canonical/latest drift).
        let guard = self.fcu_lock.lock().await;
        self.forkchoice_update_locked(
            &guard,
            new_canonical_blocks,
            head_number,
            head_hash,
            safe,
            finalized,
        )
        .await
    }

    /// Updates the dedicated safe-commit-root cell with the given state root,
    /// returning `true` if the cell changed (so callers can skip a redundant flush).
    ///
    /// This is a plain synchronous function; it touches only the dedicated cell
    /// and is disjoint from the trie-cache Arc (no cache clone or replacement).
    /// Crate-private: only `forkchoice_update` (post-canonicalization) may set it,
    /// preserving the invariant that the cell only ever holds a canonical state root.
    pub(crate) fn set_safe_commit_root(&self, root: H256) -> Result<bool, StoreError> {
        let mut guard = self
            .safe_commit_root
            .write()
            .map_err(|_| StoreError::LockError)?;
        let changed = *guard != root;
        *guard = root;
        Ok(changed)
    }

    /// Computes the canonical safe-commit state root: the state root of the canonical block
    /// `commit_threshold` layers below `head`.
    ///
    /// Returns `Ok(None)` when the chain is shorter than the threshold (underflow), or when the
    /// target block is not yet canonical / its header is absent. Synchronous getters only; no
    /// await and no lock guard held across one. The threshold is read from the trie cache to
    /// avoid duplicating the IN_MEMORY/DB selection that `from_backend` already made.
    /// Crate-private: only `forkchoice_update` consumes it.
    pub(crate) fn compute_safe_commit_root(
        &self,
        head: BlockNumber,
    ) -> Result<Option<H256>, StoreError> {
        let commit_threshold = self
            .trie_cache
            .read()
            .map_err(|_| StoreError::LockError)?
            .commit_threshold;
        let Some(target) = head.checked_sub(commit_threshold as u64) else {
            return Ok(None);
        };
        let Some(hash) = self.get_canonical_block_hash_sync(target)? else {
            return Ok(None);
        };
        let Some(header) = self.get_block_header_by_hash(hash)? else {
            return Ok(None);
        };
        Ok(Some(header.state_root))
    }

    /// Obtain the storage trie for the given block
    pub fn state_trie(&self, block_hash: BlockHash) -> Result<Option<Trie>, StoreError> {
        let Some(header) = self.get_block_header_by_hash(block_hash)? else {
            return Ok(None);
        };
        Ok(Some(self.open_state_trie(header.state_root)?))
    }

    /// Obtain the storage trie for the given account on the given block
    pub fn storage_trie(
        &self,
        block_hash: BlockHash,
        address: Address,
    ) -> Result<Option<Trie>, StoreError> {
        let Some(header) = self.get_block_header_by_hash(block_hash)? else {
            return Ok(None);
        };
        // Fetch Account from state_trie
        let Some(state_trie) = self.state_trie(block_hash)? else {
            return Ok(None);
        };
        let hashed_address = hash_address_fixed(&address);
        let Some(encoded_account) = state_trie.get(hashed_address.as_bytes())? else {
            return Ok(None);
        };
        let account = AccountState::decode(&encoded_account)?;
        // Open storage_trie
        let storage_root = account.storage_root;
        Ok(Some(self.open_storage_trie(
            hashed_address,
            header.state_root,
            storage_root,
        )?))
    }

    pub async fn get_account_state(
        &self,
        block_number: BlockNumber,
        address: Address,
    ) -> Result<Option<AccountState>, StoreError> {
        let Some(block_hash) = self.get_canonical_block_hash(block_number).await? else {
            return Ok(None);
        };
        let Some(state_trie) = self.state_trie(block_hash)? else {
            return Ok(None);
        };
        self.get_account_state_from_trie(&state_trie, address)
    }

    pub fn get_account_state_by_root(
        &self,
        state_root: H256,
        address: Address,
    ) -> Result<Option<AccountState>, StoreError> {
        self.retry_on_flat_change(|| self.account_state_by_root_once(state_root, address))
    }

    fn account_state_by_root_once(
        &self,
        state_root: H256,
        address: Address,
    ) -> Result<Option<AccountState>, StoreError> {
        // Zero-allocation direct FlatKeyValue fast path when FKV generation is complete
        // and no deep-reorg overlay serves `state_root`.
        if self.fkv_complete.load(Ordering::SeqCst) {
            let cache = self.gated_snapshot(state_root)?;
            if !cache.overlay_serves(state_root) {
                let hashed_address = hash_address_fixed(&address);
                let mut key = [0u8; 65];
                for (i, &b) in hashed_address.as_bytes().iter().enumerate() {
                    key[i * 2] = b >> 4;
                    key[i * 2 + 1] = b & 0x0f;
                }
                key[64] = 16;
                if let Some(decoded) = cache.get_with(state_root, &key, |bytes| {
                    if bytes.is_empty() {
                        Ok(None)
                    } else {
                        AccountState::decode(bytes)
                            .map(Some)
                            .map_err(StoreError::RLPDecode)
                    }
                }) {
                    return decoded;
                }
                #[cfg(test)]
                flat_fast_read_trusted();
                let mut decoded: Result<Option<AccountState>, StoreError> = Ok(None);
                let io_start = ethrex_common::utils::backend_read_metrics::is_active()
                    .then(std::time::Instant::now);
                let mut io_elapsed = None;
                let _ = self
                    .backend
                    .get_pinned_with(ACCOUNT_FLATKEYVALUE, &key, &mut |bytes| {
                        if let Some(start) = io_start {
                            io_elapsed = Some(start.elapsed());
                        }
                        if !bytes.is_empty() {
                            decoded = AccountState::decode(bytes)
                                .map(Some)
                                .map_err(StoreError::RLPDecode);
                        }
                    })?;
                if let Some(start) = io_start {
                    ethrex_common::utils::backend_read_metrics::record_duration(
                        io_elapsed.unwrap_or_else(|| start.elapsed()),
                    );
                }
                return decoded;
            }
        }

        let state_trie = self.open_state_trie(state_root)?;
        self.get_account_state_from_trie(&state_trie, address)
    }

    pub fn get_account_state_from_trie(
        &self,
        state_trie: &Trie,
        address: Address,
    ) -> Result<Option<AccountState>, StoreError> {
        let hashed_address = hash_address_fixed(&address);
        let Some(encoded_state) = state_trie.get(hashed_address.as_bytes())? else {
            return Ok(None);
        };
        Ok(Some(AccountState::decode(&encoded_state)?))
    }

    /// Batch lookup of account states by address against a given state root.
    ///
    /// Fast path: for addresses whose hashed path falls within the FKV cursor
    /// (and which are not present in the in-memory diff-layer cache), values
    /// are fetched in a single `multi_get` on `ACCOUNT_FLATKEYVALUE`. Other
    /// addresses fall back to per-address trie walks.
    ///
    /// Results are returned in the same order as the input addresses.
    pub fn get_account_states_batch_by_root(
        &self,
        state_root: H256,
        addresses: &[Address],
    ) -> Result<Vec<Option<AccountState>>, StoreError> {
        self.get_account_states_batch_by_root_inner(state_root, addresses, false)
            .map(|(states, _)| states)
    }

    /// Like [`Self::get_account_states_batch_by_root`], also returning classified per-shard
    /// backing-store read counts (excluding in-memory `trie_cache` hits).
    pub fn get_account_states_batch_by_root_counted(
        &self,
        state_root: H256,
        addresses: &[Address],
    ) -> Result<
        (
            Vec<Option<AccountState>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        StoreError,
    > {
        self.get_account_states_batch_by_root_inner(state_root, addresses, true)
    }

    fn get_account_states_batch_by_root_inner(
        &self,
        state_root: H256,
        addresses: &[Address],
        measure_io: bool,
    ) -> Result<
        (
            Vec<Option<AccountState>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        StoreError,
    > {
        use ethrex_common::utils::backend_read_metrics::BatchReadCounts;

        if addresses.is_empty() {
            return Ok((Vec::new(), BatchReadCounts::ZERO));
        }

        let FlatReadView {
            last_written,
            trie_cache,
            disk: read_view,
        } = self.bind_flat_reads(state_root)?;

        let mut results: Vec<Option<AccountState>> = vec![None; addresses.len()];
        // Per-address leaf paths (nibbles + leaf flag). Fixed 65 bytes on the stack/Vec
        // with zero per-address heap allocations.
        let leaf_paths: Vec<[u8; 65]> = addresses
            .iter()
            .map(|addr| {
                let hashed = hash_address_fixed(addr);
                account_leaf_key(&hashed)
            })
            .collect();

        let mut fkv_indices: Vec<usize> = Vec::new();
        let mut trie_indices: Vec<usize> = Vec::new();

        // Match `BackendTrieDB::flatkeyvalue_computed` semantics: a path is
        // covered by FKV iff `last_written >= path` as raw nibble bytes. This
        // is the same check `Trie::get` uses; the related helper
        // `Store::flatkeyvalue_computed_with_last_written` slices `[0..64]`
        // and is intentionally more conservative — using that here would
        // unnecessarily fall back to the trie when the cursor sits inside an
        // account's storage sweep (the account leaf is already in FKV at that
        // point; see `flatkeyvalue_generator`).
        //
        // While a deep-reorg overlay serves this root, skip the FKV fast
        // path entirely: this function never consults the overlay, and disk
        // flat-KV may hold values the generator computed against the chain being
        // reorged away (journal entries written during generation lack
        // past-frontier flat-KV pre-images). The per-address trie fallback goes
        // through `TrieWrapper`, which routes reads through the overlay.
        let overlay_active = trie_cache.overlay_serves(state_root);
        let fkv_cursor: &[u8] = last_written.as_slice();
        for (i, path) in leaf_paths.iter().enumerate() {
            if let Some(decoded) = trie_cache.get_with(state_root, path.as_slice(), |value| {
                if value.is_empty() {
                    Ok(None)
                } else {
                    AccountState::decode(value).map(Some)
                }
            }) {
                results[i] = decoded?;
                continue;
            }
            if !overlay_active && fkv_cursor >= path.as_slice() {
                fkv_indices.push(i);
            } else {
                trie_indices.push(i);
            }
        }

        let mut read_counts = BatchReadCounts::ZERO;
        if !fkv_indices.is_empty() {
            // Sort by the prefixed (hashed-order) key so adjacent accounts land
            // in the same RocksDB data blocks, then read the sorted keys in
            // contiguous shards concurrently. A single `multi_get` runs the whole
            // batch at queue depth 1 (async_io is off), which on a cold account-
            // heavy block serializes thousands of random reads (coldbench: ~13x
            // slower than this sharded path). Mirrors the storage FKV batch.
            fkv_indices.sort_unstable_by(|&a, &b| leaf_paths[a].cmp(&leaf_paths[b]));
            let keys: Vec<&[u8]> = fkv_indices
                .iter()
                .map(|&i| leaf_paths[i].as_slice())
                .collect();
            let (raw, fkv_counts) = sharded_flat_multi_get(
                &read_view,
                ACCOUNT_FLATKEYVALUE,
                &keys,
                measure_io,
                "account prefetch",
            );
            read_counts = read_counts.merge(fkv_counts);
            for (slot, res) in fkv_indices.iter().zip(raw) {
                let Some(encoded) = res? else { continue };
                if encoded.is_empty() {
                    continue;
                }
                results[*slot] = Some(AccountState::decode(&encoded)?);
            }
        }

        if !trie_indices.is_empty() {
            // Fall back to the regular trie path for any addresses whose path
            // hasn't been swept by the FKV generator yet. Uses `std::thread::scope`
            // rather than the global Rayon pool so callers on dedicated I/O pools
            // cannot form a Rayon wait cycle. The walks use point reads, which leave
            // no `io_uring` ring behind on these short-lived threads.
            // Score each individual `BackendTrieDB::get` inside its worker so cache-only
            // trie walks record 0 and parallel workers never dilute cold reads.
            let open_scope =
                measure_io.then(ethrex_common::utils::backend_read_metrics::Scope::enter);
            let state_trie = self.open_state_trie_shared(
                state_root,
                Arc::clone(&read_view),
                Arc::clone(&trie_cache),
                last_written.clone(),
            )?;
            if let Some(scope) = open_scope.as_ref() {
                let (open_disk, open_total) = scope.take();
                read_counts =
                    read_counts.merge(BatchReadCounts::from_point_reads(open_disk, open_total));
            }
            if trie_indices.len() <= 1 {
                let i = trie_indices[0];
                results[i] = self.get_account_state_from_trie(&state_trie, addresses[i])?;
                if let Some(scope) = open_scope.as_ref() {
                    let (walk_disk, walk_total) = scope.take();
                    read_counts =
                        read_counts.merge(BatchReadCounts::from_point_reads(walk_disk, walk_total));
                }
            } else {
                drop(open_scope);
                let workers = trie_indices.len().min(8);
                let chunk = trie_indices.len().div_ceil(workers);
                let (entries, worker_counts) = std::thread::scope(|scope| {
                    let handles: Vec<_> = trie_indices
                        .chunks(chunk)
                        .map(|ck| {
                            let trie_ref = &state_trie;
                            let walk = move || {
                                #[cfg(test)]
                                assert!(!TRIE_WALK_PANICS.get(), "trie walk failed");
                                #[cfg(test)]
                                trie_walk_fault(state_root, ck)?;
                                let worker_scope = measure_io
                                    .then(ethrex_common::utils::backend_read_metrics::Scope::enter);
                                let mut local = Vec::with_capacity(ck.len());
                                for &i in ck {
                                    local.push((
                                        i,
                                        self.get_account_state_from_trie(trie_ref, addresses[i])?,
                                    ));
                                }
                                let counts = worker_scope.map_or(BatchReadCounts::ZERO, |s| {
                                    let (disk, total) = s.take();
                                    BatchReadCounts::from_point_reads(disk, total)
                                });
                                Ok::<_, StoreError>((local, counts))
                            };
                            // A chunk whose thread cannot spawn is walked on this thread.
                            #[cfg(test)]
                            if TRIE_WALK_SPAWN_FAILS.get() {
                                return Err(walk);
                            }
                            std::thread::Builder::new()
                                .spawn_scoped(scope, walk)
                                .map_err(|_| walk)
                        })
                        .collect();
                    // Every chunk is joined before any result is looked at, so an error in
                    // one cannot leave another's panic to unwind out of the scope. Either way
                    // a panic in a walk becomes this batch's error.
                    let walked: Vec<_> = handles
                        .into_iter()
                        .map(|handle| match handle {
                            Ok(handle) => handle.join(),
                            Err(walk) => {
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(walk))
                            }
                        })
                        .collect();
                    let mut all = Vec::with_capacity(trie_indices.len());
                    let mut counts = BatchReadCounts::ZERO;
                    for walked in walked {
                        let (part, worker_counts) = walked.map_err(|_| {
                            StoreError::Custom("account trie prefetch worker panicked".into())
                        })??;
                        counts = counts.merge(worker_counts);
                        all.extend(part);
                    }
                    Ok::<_, StoreError>((all, counts))
                })?;
                read_counts = read_counts.merge(worker_counts);
                for (i, s) in entries {
                    results[i] = s;
                }
            }
        }

        Ok((results, read_counts))
    }

    /// Batch lookup of storage slot values against a given state root.
    ///
    /// Each input tuple is `(account_hash, storage_root, slot)` where
    /// `account_hash` is the keccak hash of the account address and `slot` is
    /// the raw (un-hashed) storage key, matching the inputs available to
    /// [`Self::get_storage_at_root_with_known_storage_root`].
    ///
    /// Fast path: for slots whose prefixed FKV leaf path falls within the FKV
    /// cursor (and which are not present in the in-memory diff-layer cache),
    /// values are fetched in a single `multi_get` on `STORAGE_FLATKEYVALUE`.
    /// The batch is sorted by the prefixed FKV key (hashed order) before the
    /// `multi_get` so that adjacent slots share RocksDB data blocks, removing
    /// the random-order read amplification of per-slot lookups. Slots not yet
    /// swept by the FKV generator fall back to per-slot trie walks via
    /// [`Self::get_storage_at_root_with_known_storage_root`], which preserves the
    /// exact FKV / trie / diff-cache ordering of the single-slot path.
    ///
    /// Results are returned in the same order as the input slots. A missing slot
    /// (deleted or never written) yields `None`, identical to the single-get path.
    pub fn get_storage_values_batch_by_root(
        &self,
        state_root: H256,
        slots: &[(H256, H256, H256)],
    ) -> Result<Vec<Option<U256>>, StoreError> {
        self.get_storage_values_batch_by_root_inner(state_root, slots, false)
            .map(|(values, _)| values)
    }

    /// Like [`Self::get_storage_values_batch_by_root`], also returning classified per-shard
    /// backing-store read counts (excluding in-memory `trie_cache` hits).
    pub fn get_storage_values_batch_by_root_counted(
        &self,
        state_root: H256,
        slots: &[(H256, H256, H256)],
    ) -> Result<
        (
            Vec<Option<U256>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        StoreError,
    > {
        self.get_storage_values_batch_by_root_inner(state_root, slots, true)
    }

    fn get_storage_values_batch_by_root_inner(
        &self,
        state_root: H256,
        slots: &[(H256, H256, H256)],
        measure_io: bool,
    ) -> Result<
        (
            Vec<Option<U256>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        StoreError,
    > {
        use ethrex_common::utils::backend_read_metrics::BatchReadCounts;

        // The empty state holds no slot. The flat tables may still hold slots of the accounts
        // it removed, so they are not read for it.
        if slots.is_empty() || state_root == EMPTY_TRIE_HASH {
            return Ok((vec![None; slots.len()], BatchReadCounts::ZERO));
        }

        let FlatReadView {
            last_written,
            trie_cache,
            disk: read_view,
        } = self.bind_flat_reads(state_root)?;

        let mut results: Vec<Option<U256>> = vec![None; slots.len()];
        // Per-slot prefixed FKV leaf paths, fixed 131 bytes: 64 account-hash
        // nibbles + 1 (account leaf flag) + 1 (separator) + 64 hashed-slot
        // nibbles + 1 (storage leaf flag). Zero per-slot heap allocations.
        let leaf_paths: Vec<[u8; 131]> = slots
            .iter()
            .map(|(account_hash, _storage_root, slot)| {
                let hashed_slot = hash_key_fixed(slot);
                prefixed_storage_leaf_key(account_hash, &hashed_slot)
            })
            .collect();

        let mut fkv_indices: Vec<usize> = Vec::new();
        let mut trie_indices: Vec<usize> = Vec::new();

        // Same watermark check as the account batch and `BackendTrieDB`: a path
        // is covered by FKV iff `last_written >= prefixed_path` compared as raw
        // nibble bytes. `Nibbles` orders by its inner `data` vec, so the raw
        // slice comparison is byte-identical to the `Nibbles >= Nibbles` check
        // in `BackendTrieDB::flatkeyvalue_computed`.
        //
        // While a deep-reorg overlay serves this root, skip the FKV fast path
        // entirely: this function never consults the overlay, and disk flat-KV may
        // hold values the generator computed against the chain being reorged away
        // (journal entries written during generation lack past-frontier flat-KV
        // pre-images). The per-slot trie fallback reads through `TrieWrapper`, which
        // routes through the overlay. Mirrors the gate in
        // `get_storage_at_root` and `get_account_states_batch_by_root`.
        let overlay_active = trie_cache.overlay_serves(state_root);
        let fkv_cursor: &[u8] = last_written.as_slice();
        for (i, path) in leaf_paths.iter().enumerate() {
            // A storage trie with the empty root holds no slot, whatever the flat tables still
            // hold for the account from before its storage was removed.
            if slots[i].1 == EMPTY_TRIE_HASH {
                continue;
            }
            // Diff-layer cache holds the authoritative latest value for this
            // key at this state root, overriding both FKV and trie. Mirror the
            // cache-first semantics of `TrieWrapper::get` / the account batch:
            // an empty cached value means the slot was deleted -> None.
            if let Some(decoded) = trie_cache.get_with(state_root, path.as_slice(), |value| {
                if value.is_empty() {
                    Ok(None)
                } else {
                    U256::decode(value).map(Some).map_err(StoreError::RLPDecode)
                }
            }) {
                results[i] = decoded?;
                continue;
            }
            if !overlay_active && fkv_cursor >= path.as_slice() {
                fkv_indices.push(i);
            } else {
                trie_indices.push(i);
            }
        }

        let mut read_counts = BatchReadCounts::ZERO;
        if !fkv_indices.is_empty() {
            // Sort the FKV batch by the prefixed (hashed-order) key so adjacent
            // slots land in the same 4KB RocksDB data blocks. This is the whole
            // point of the batch: it removes the random-order amplification of
            // issuing one point lookup per slot in execution order.
            fkv_indices.sort_unstable_by(|&a, &b| leaf_paths[a].cmp(&leaf_paths[b]));
            let keys: Vec<&[u8]> = fkv_indices
                .iter()
                .map(|&i| leaf_paths[i].as_slice())
                .collect();
            // Sharded parallel multi_get. A single `multi_get` runs the whole
            // batch serially inside RocksDB (async_io is OFF in our build, so
            // no io_uring => queue depth ~= 1), which on a cold NVMe is purely
            // read-latency-bound: it touches few blocks (sorted) but serializes
            // them. Splitting the SORTED keys into contiguous shards read by
            // the shard-read threads keeps the per-shard block sharing while
            // issuing the shards concurrently, so effective queue depth ~= shard
            // count. A batch of one shard is read on this thread. All shards
            // share one read view (one snapshot) so the reads stay consistent.
            let (raw, fkv_counts) = sharded_flat_multi_get(
                &read_view,
                STORAGE_FLATKEYVALUE,
                &keys,
                measure_io,
                "storage prefetch",
            );
            read_counts = read_counts.merge(fkv_counts);
            for (slot_idx, res) in fkv_indices.iter().zip(raw) {
                let Some(encoded) = res? else { continue };
                if encoded.is_empty() {
                    continue;
                }
                results[*slot_idx] = Some(U256::decode(&encoded).map_err(StoreError::RLPDecode)?);
            }
        }

        if !trie_indices.is_empty() {
            // Fall back to the regular single-slot path for any slot whose path
            // hasn't been swept by the FKV generator yet. Uses `std::thread::scope`
            // rather than the global Rayon pool so callers on dedicated I/O pools
            // cannot form a Rayon wait cycle. The walks use point reads, which leave
            // no `io_uring` ring behind on these short-lived threads.
            // Score each individual backend read inside its worker so cache-only trie
            // walks record 0 and parallel workers never dilute cold reads.
            let trie_counts = if trie_indices.len() <= 1 {
                let scope =
                    measure_io.then(ethrex_common::utils::backend_read_metrics::Scope::enter);
                let i = trie_indices[0];
                let (account_hash, storage_root, slot) = slots[i];
                results[i] = self.storage_from_trie_in_view(
                    (&read_view, &trie_cache, &last_written),
                    state_root,
                    account_hash,
                    storage_root,
                    slot,
                )?;
                scope.map_or(BatchReadCounts::ZERO, |s| {
                    let (disk, total) = s.take();
                    BatchReadCounts::from_point_reads(disk, total)
                })
            } else {
                let workers = trie_indices.len().min(8);
                let chunk = trie_indices.len().div_ceil(workers);
                let view = (&read_view, &trie_cache, &last_written);
                let (entries, worker_counts) = std::thread::scope(|scope| {
                    let handles: Vec<_> = trie_indices
                        .chunks(chunk)
                        .map(|ck| {
                            let walk = move || {
                                #[cfg(test)]
                                trie_walk_fault(state_root, ck)?;
                                let worker_scope = measure_io
                                    .then(ethrex_common::utils::backend_read_metrics::Scope::enter);
                                let mut local = Vec::with_capacity(ck.len());
                                for &i in ck {
                                    let (account_hash, storage_root, slot) = slots[i];
                                    local.push((
                                        i,
                                        self.storage_from_trie_in_view(
                                            view,
                                            state_root,
                                            account_hash,
                                            storage_root,
                                            slot,
                                        )?,
                                    ));
                                }
                                let counts = worker_scope.map_or(BatchReadCounts::ZERO, |s| {
                                    let (disk, total) = s.take();
                                    BatchReadCounts::from_point_reads(disk, total)
                                });
                                Ok::<_, StoreError>((local, counts))
                            };
                            // A chunk whose thread cannot spawn is walked on this thread.
                            #[cfg(test)]
                            if TRIE_WALK_SPAWN_FAILS.get() {
                                return Err(walk);
                            }
                            std::thread::Builder::new()
                                .spawn_scoped(scope, walk)
                                .map_err(|_| walk)
                        })
                        .collect();
                    // Every chunk is joined before any result is looked at, so an error in
                    // one cannot leave another's panic to unwind out of the scope. Either way
                    // a panic in a walk becomes this batch's error.
                    let walked: Vec<_> = handles
                        .into_iter()
                        .map(|handle| match handle {
                            Ok(handle) => handle.join(),
                            Err(walk) => {
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(walk))
                            }
                        })
                        .collect();
                    let mut all = Vec::with_capacity(trie_indices.len());
                    let mut counts = BatchReadCounts::ZERO;
                    for walked in walked {
                        let (part, worker_counts) = walked.map_err(|_| {
                            StoreError::Custom("storage trie prefetch worker panicked".into())
                        })??;
                        counts = counts.merge(worker_counts);
                        all.extend(part);
                    }
                    Ok::<_, StoreError>((all, counts))
                })?;
                for (i, v) in entries {
                    results[i] = v;
                }
                worker_counts
            };
            read_counts = read_counts.merge(trie_counts);
        }

        Ok((results, read_counts))
    }

    /// Best-effort warming of the MPT *internal* nodes the merkleizer will walk,
    /// driven entirely by the BAL working set. The merkle phase reads trie nodes
    /// from `STORAGE_TRIE_NODES` / `ACCOUNT_TRIE_NODES` (see `BackendTrieDB::get`)
    /// by nibble path; the existing flat-KV prefetch warms only the leaf-value
    /// CFs that *execution* reads, so every merkle-walk node read is otherwise
    /// cold. This pulls those node blocks into the page/block cache up front so
    /// the subsequent walk runs warm.
    ///
    /// The keys are not discovered by walking (a walk is QD1 and serial): the
    /// internal nodes on the path to a leaf are all at *prefixes* of that leaf's
    /// nibble path, so for every BAL leaf we speculatively probe every prefix up
    /// to `MAX_PREFETCH_DEPTH`. Prefixes that are not real nodes are rejected by
    /// the CF bloom filter in RAM (no disk read; measured ~free), and the shallow
    /// prefixes collapse on dedup. This turns the cold merkle node reads into one
    /// sorted, sharded, high-queue-depth `multi_get` per CF — the same lever that
    /// fixed the flat-KV `sload` path, applied to the trie-node CFs.
    ///
    /// Results are discarded. Missing a node (e.g. one deeper than the probe
    /// band) is harmless: the merkleizer just cold-reads it. Run this
    /// synchronously up front (mirroring the flat-KV prefetch) so it never races
    /// the merkleizer; it touches different CFs than execution, so it does not
    /// contend with the executor either.
    /// Returns the number of probed keys that hit a real stored node (warmed).
    /// On the warm/no-op path this still reports coverage; a near-zero hit count
    /// against a non-empty working set signals a key-encoding mismatch (the
    /// effectiveness test asserts on this).
    ///
    /// Prefixes shorter than `min_depth` nibbles are not probed: callers warming many
    /// small batches skip the top levels, which every path shares and which stay cached.
    pub fn prefetch_trie_nodes(
        &self,
        storage_slots: &[(Address, H256)],
        accounts: &[Address],
        min_depth: usize,
    ) -> Result<usize, StoreError> {
        // Probe band: nodes live at depth <= ~ceil(log16(trie_size)). 8 nibbles
        // covers tries up to ~16^8 entries near-fully; any deeper node is simply
        // cold-read by the walk, so under-covering only loses a little warming,
        // never correctness. Tunable.
        const MAX_PREFETCH_DEPTH: usize = 8;

        // STORAGE_TRIE_NODES: prefixes of apply_prefix(hashed_addr, hashed_slot).
        // Each input pushes MAX_PREFETCH_DEPTH+1 prefixes (depths 0..=max_d).
        let mut storage_keys: Vec<Vec<u8>> =
            Vec::with_capacity(storage_slots.len() * (MAX_PREFETCH_DEPTH + 1));
        for (address, slot) in storage_slots {
            let hashed_address = hash_address_fixed(address);
            let hashed_slot = hash_key_fixed(slot);
            let slot_nibbles = Nibbles::from_bytes(&hashed_slot);
            let max_d = MAX_PREFETCH_DEPTH.min(slot_nibbles.len());
            for d in min_depth.min(max_d)..=max_d {
                let prefix = apply_prefix(Some(hashed_address), slot_nibbles.slice(0, d));
                storage_keys.push(prefix.into_vec());
            }
        }

        // ACCOUNT_TRIE_NODES: prefixes of the hashed address (no account prefix).
        let mut account_keys: Vec<Vec<u8>> =
            Vec::with_capacity(accounts.len() * (MAX_PREFETCH_DEPTH + 1));
        for address in accounts {
            let hashed_address = hash_address_fixed(address);
            let addr_nibbles = Nibbles::from_bytes(hashed_address.as_bytes());
            let max_d = MAX_PREFETCH_DEPTH.min(addr_nibbles.len());
            for d in min_depth.min(max_d)..=max_d {
                account_keys.push(addr_nibbles.slice(0, d).into_vec());
            }
        }

        let hits = self.warm_trie_node_keys(STORAGE_TRIE_NODES, storage_keys)?
            + self.warm_trie_node_keys(ACCOUNT_TRIE_NODES, account_keys)?;
        Ok(hits)
    }

    /// Sorted, sharded, high-queue-depth `multi_get` over `keys` in `table`,
    /// discarding results. Sorting makes adjacent keys share RocksDB data blocks;
    /// sharding across blocking threads issues the reads at queue depth ~= shard
    /// count (async_io is off, so a single multi_get runs at QD1). Mirrors the
    /// storage flat-KV batch path. Dedups first so shared shallow prefixes are
    /// read once.
    ///
    /// The batched reads run on the trie-warming threads (see [`trie_warm_pool`]); when none
    /// can be started, the keys are warmed with point reads on this thread.
    fn warm_trie_node_keys(
        &self,
        table: &'static str,
        keys: Vec<Vec<u8>>,
    ) -> Result<usize, StoreError> {
        self.warm_trie_node_keys_on(trie_warm_pool(), table, keys)
    }

    fn warm_trie_node_keys_on(
        &self,
        pool: Option<&rayon::ThreadPool>,
        table: &'static str,
        mut keys: Vec<Vec<u8>>,
    ) -> Result<usize, StoreError> {
        use rayon::prelude::*;

        if keys.is_empty() {
            return Ok(0);
        }
        keys.sort_unstable();
        keys.dedup();

        let read_view = self.backend.begin_read()?;
        let rv = read_view.as_ref();
        let Some(pool) = pool else {
            // Point reads create no `io_uring` ring on whatever thread runs this.
            let hits = keys
                .iter()
                .filter(|key| matches!(rv.get(table, key), Ok(Some(_))))
                .count();
            return Ok(hits);
        };
        let shards = shard_count(keys.len()).min(pool.current_num_threads());
        let chunk = keys.len().div_ceil(shards.max(1));
        let hits: usize = pool.install(|| {
            register_trie_warming_thread();
            if shards <= 1 {
                let refs: Vec<&[u8]> = keys.iter().map(|k| k.as_slice()).collect();
                rv.warm_multi_get(table, &refs)
            } else {
                keys.par_chunks(chunk)
                    .map(|ck| {
                        register_trie_warming_thread();
                        let refs: Vec<&[u8]> = ck.iter().map(|k| k.as_slice()).collect();
                        // Warm-only: keep cache population without copying pinned slices.
                        rv.warm_multi_get(table, &refs)
                    })
                    .sum()
            }
        });
        Ok(hits)
    }

    /// Constructs a merkle proof for the given account address against a given state.
    /// If storage_keys are provided, also constructs the storage proofs for those keys.
    ///
    /// Returns `None` if the state trie is missing, otherwise returns the proof.
    pub async fn get_account_proof(
        &self,
        state_root: H256,
        address: Address,
        storage_keys: &[H256],
    ) -> Result<Option<AccountProof>, StoreError> {
        // TODO: check state root
        // let Some(state_trie) = self.open_state_trie(state_trie)? else {
        //     return Ok(None);
        // };
        let state_trie = self.open_state_trie(state_root)?;
        let address_path = hash_address_fixed(&address);
        let proof = state_trie.get_proof(address_path.as_bytes())?;
        // The account the proof proves, off the same nodes, not a flat row read separately.
        let account_opt = state_trie
            .get_from_nodes(address_path.as_bytes())?
            .map(|encoded_state| AccountState::decode(&encoded_state))
            .transpose()?;

        let mut storage_proof = Vec::with_capacity(storage_keys.len());

        if let Some(account) = &account_opt {
            let storage_trie =
                self.open_storage_trie(address_path, state_root, account.storage_root)?;

            for key in storage_keys {
                let hashed_key = hash_key(key);
                let proof = storage_trie.get_proof(&hashed_key)?;
                // The value the proof proves, off the same nodes: the flat tables of a
                // database that wiped storage before wipes deleted its rows may still hold
                // slots the trie no longer has.
                let value = storage_trie
                    .get_from_nodes(&hashed_key)?
                    .map(|rlp| U256::decode(&rlp).map_err(StoreError::RLPDecode))
                    .transpose()?
                    .unwrap_or_default();

                let slot_proof = StorageSlotProof {
                    proof,
                    key: *key,
                    value,
                };
                storage_proof.push(slot_proof);
            }
        } else {
            storage_proof.extend(storage_keys.iter().map(|key| StorageSlotProof {
                proof: Vec::new(),
                key: *key,
                value: U256::zero(),
            }));
        }
        let account_proof = AccountProof {
            proof,
            account: account_opt,
            storage_proof,
        };
        Ok(Some(account_proof))
    }

    // Returns an iterator across all accounts in the state trie given by the state_root
    // Does not check that the state_root is valid
    pub fn iter_accounts_from(
        &self,
        state_root: H256,
        starting_address: H256,
    ) -> Result<impl Iterator<Item = (H256, AccountState)>, StoreError> {
        let mut iter = self.open_locked_state_trie(state_root)?.into_iter();
        iter.advance(starting_address.0.to_vec())?;
        Ok(iter.content().map_while(|(path, value)| {
            Some((H256::from_slice(&path), AccountState::decode(&value).ok()?))
        }))
    }

    // Returns an iterator across all accounts in the state trie given by the state_root
    // Does not check that the state_root is valid
    pub fn iter_accounts(
        &self,
        state_root: H256,
    ) -> Result<impl Iterator<Item = (H256, AccountState)>, StoreError> {
        self.iter_accounts_from(state_root, H256::zero())
    }

    // Returns an iterator across all accounts in the state trie given by the state_root
    // Does not check that the state_root is valid
    pub fn iter_storage_from(
        &self,
        state_root: H256,
        hashed_address: H256,
        starting_slot: H256,
    ) -> Result<Option<impl Iterator<Item = (H256, U256)>>, StoreError> {
        let state_trie = self.open_locked_state_trie(state_root)?;
        // Off the trie's nodes, like the storage iterated below, so both come from one state.
        let Some(account_rlp) = state_trie.get_from_nodes(hashed_address.as_bytes())? else {
            return Ok(None);
        };
        let storage_root = AccountState::decode(&account_rlp)?.storage_root;
        let mut iter = self
            .open_locked_storage_trie(hashed_address, state_root, storage_root)?
            .into_iter();
        iter.advance(starting_slot.0.to_vec())?;
        Ok(Some(iter.content().map_while(|(path, value)| {
            Some((H256::from_slice(&path), U256::decode(&value).ok()?))
        })))
    }

    // Returns an iterator across all accounts in the state trie given by the state_root
    // Does not check that the state_root is valid
    pub fn iter_storage(
        &self,
        state_root: H256,
        hashed_address: H256,
    ) -> Result<Option<impl Iterator<Item = (H256, U256)>>, StoreError> {
        self.iter_storage_from(state_root, hashed_address, H256::zero())
    }

    pub fn get_account_range_proof(
        &self,
        state_root: H256,
        starting_hash: H256,
        last_hash: Option<H256>,
    ) -> Result<Vec<Vec<u8>>, StoreError> {
        let state_trie = self.open_state_trie(state_root)?;
        let mut proof = state_trie.get_proof(starting_hash.as_bytes())?;
        if let Some(last_hash) = last_hash {
            proof.extend_from_slice(&state_trie.get_proof(last_hash.as_bytes())?);
        }
        Ok(proof)
    }

    pub fn get_storage_range_proof(
        &self,
        state_root: H256,
        hashed_address: H256,
        starting_hash: H256,
        last_hash: Option<H256>,
    ) -> Result<Option<Vec<Vec<u8>>>, StoreError> {
        let state_trie = self.open_state_trie(state_root)?;
        let Some(account_rlp) = state_trie.get(hashed_address.as_bytes())? else {
            return Ok(None);
        };
        let storage_root = AccountState::decode(&account_rlp)?.storage_root;
        let storage_trie = self.open_storage_trie(hashed_address, state_root, storage_root)?;
        let mut proof = storage_trie.get_proof(starting_hash.as_bytes())?;
        if let Some(last_hash) = last_hash {
            proof.extend_from_slice(&storage_trie.get_proof(last_hash.as_bytes())?);
        }
        Ok(Some(proof))
    }

    /// Receives the root of the state trie and a list of paths where the first path will correspond to a path in the state trie
    /// (aka a hashed account address) and the following paths will be paths in the account's storage trie (aka hashed storage keys)
    /// If only one hash (account) is received, then the state trie node containing the account will be returned.
    /// If more than one hash is received, then the storage trie nodes where each storage key is stored will be returned
    /// For more information check out snap capability message [`GetTrieNodes`](https://github.com/ethereum/devp2p/blob/master/caps/snap.md#gettrienodes-0x06)
    /// The paths can be either full paths (hash) or partial paths (compact-encoded nibbles), if a partial path is given for the account this method will not return storage nodes for it
    pub fn get_trie_nodes(
        &self,
        state_root: H256,
        paths: Vec<Vec<u8>>,
        byte_limit: u64,
    ) -> Result<Vec<Vec<u8>>, StoreError> {
        let Some(account_path) = paths.first() else {
            return Ok(vec![]);
        };
        let state_trie = self.open_state_trie(state_root)?;
        // State Trie Nodes Request
        if paths.len() == 1 {
            // Fetch state trie node
            let node = state_trie.get_node(account_path)?;
            return Ok(vec![node]);
        }
        // Storage Trie Nodes Request
        let Some(account_state) = state_trie
            .get(account_path)?
            .map(|ref rlp| AccountState::decode(rlp))
            .transpose()?
        else {
            return Ok(vec![]);
        };
        // We can't access the storage trie without the account's address hash
        let Ok(hashed_address) = account_path.clone().try_into().map(H256) else {
            return Ok(vec![]);
        };
        let storage_trie =
            self.open_storage_trie(hashed_address, state_root, account_state.storage_root)?;
        // Fetch storage trie nodes
        let mut nodes = vec![];
        let mut bytes_used = 0;
        // The number of sub-paths is bounded upstream by the snap server's per-request lookup
        // cap (`MAX_SERVE_LOOKUPS`), which truncates the pathset before this call; here the
        // byte budget only bounds response size.
        for path in paths.iter().skip(1) {
            if bytes_used >= byte_limit {
                break;
            }
            let node = storage_trie.get_node(path)?;
            bytes_used += node.len() as u64;
            nodes.push(node);
        }
        Ok(nodes)
    }

    // Methods exclusive for trie management during snap-syncing

    /// Snapshot the trie layer cache for reading at `state_root`, blocking until
    /// that root's diff layer has been installed if it is still in-flight (see
    /// [`PendingTrieRoots`]). This is the read barrier for deferred layer builds:
    /// taking it at trie-open time guarantees the snapshot contains the layer, so
    /// a just-added block's state is never read as stale. Roots that are not
    /// pending (already installed, historical/committed, genesis) never block.
    fn gated_snapshot(&self, state_root: H256) -> Result<Arc<TrieLayerCache>, StoreError> {
        self.pending_trie_roots.wait_until_ready(state_root)?;
        Ok(self
            .trie_cache
            .read()
            .map_err(|_| StoreError::LockError)?
            .clone())
    }

    /// Obtain a state trie from the given state root
    /// Doesn't check if the state root is valid
    /// Used for internal store operations
    pub fn open_state_trie(&self, state_root: H256) -> Result<Trie, StoreError> {
        let trie_db = TrieWrapper::new(
            state_root,
            self.gated_snapshot(state_root)?,
            Box::new(BackendTrieDB::new_for_accounts(
                self.backend.clone(),
                self.last_written()?,
            )?),
            None,
        );
        Ok(Trie::open(Box::new(trie_db), state_root))
    }

    /// Obtain a state trie from the given state root
    /// Doesn't check if the state root is valid
    /// Used for internal store operations
    pub fn open_direct_state_trie(&self, state_root: H256) -> Result<Trie, StoreError> {
        Ok(Trie::open(
            Box::new(BackendTrieDB::new_for_accounts(
                self.backend.clone(),
                self.last_written()?,
            )?),
            state_root,
        ))
    }

    /// Obtain a state trie locked for reads from the given state root
    /// Doesn't check if the state root is valid
    /// Used for internal store operations
    pub fn open_locked_state_trie(&self, state_root: H256) -> Result<Trie, StoreError> {
        let trie_db = TrieWrapper::new(
            state_root,
            self.gated_snapshot(state_root)?,
            Box::new(state_trie_locked_backend(
                self.backend.as_ref(),
                self.last_written()?,
            )?),
            None,
        );
        Ok(Trie::open(Box::new(trie_db), state_root))
    }

    /// Obtain a storage trie from the given address and storage_root.
    /// Doesn't check if the account is stored
    pub fn open_storage_trie(
        &self,
        account_hash: H256,
        state_root: H256,
        storage_root: H256,
    ) -> Result<Trie, StoreError> {
        let trie_db = TrieWrapper::new(
            state_root,
            self.gated_snapshot(state_root)?,
            Box::new(BackendTrieDB::new_for_storages(
                self.backend.clone(),
                self.last_written()?,
            )?),
            Some(account_hash),
        );
        Ok(Trie::open(Box::new(trie_db), storage_root))
    }

    /// Open a state trie using pre-acquired shared resources.
    /// Avoids redundant RwLock acquisitions when multiple tries are opened
    /// in the same operation (e.g., state trie + storage trie in get_storage_at_root).
    fn open_state_trie_shared(
        &self,
        state_root: H256,
        read_view: Arc<dyn StorageReadView>,
        cache: Arc<TrieLayerCache>,
        last_written: Vec<u8>,
    ) -> Result<Trie, StoreError> {
        let trie_db = TrieWrapper::new(
            state_root,
            cache,
            Box::new(BackendTrieDB::new_for_accounts_with_view(
                self.backend.clone(),
                read_view,
                last_written,
            )?),
            None,
        );
        Ok(Trie::open(Box::new(trie_db), state_root))
    }

    /// Open a storage trie using pre-acquired shared resources.
    fn open_storage_trie_shared(
        &self,
        account_hash: H256,
        state_root: H256,
        storage_root: H256,
        read_view: Arc<dyn StorageReadView>,
        cache: Arc<TrieLayerCache>,
        last_written: Vec<u8>,
    ) -> Result<Trie, StoreError> {
        let trie_db = TrieWrapper::new(
            state_root,
            cache,
            Box::new(BackendTrieDB::new_for_storages_with_view(
                self.backend.clone(),
                read_view,
                last_written,
            )?),
            Some(account_hash),
        );
        Ok(Trie::open(Box::new(trie_db), storage_root))
    }

    /// Obtain a storage trie from the given address and storage_root.
    /// Doesn't check if the account is stored
    pub fn open_direct_storage_trie(
        &self,
        account_hash: H256,
        storage_root: H256,
    ) -> Result<Trie, StoreError> {
        Ok(Trie::open(
            Box::new(BackendTrieDB::new_for_account_storage(
                self.backend.clone(),
                account_hash,
                self.last_written()?,
            )?),
            storage_root,
        ))
    }

    /// Obtain a read-locked storage trie from the given address and storage_root.
    /// Doesn't check if the account is stored
    pub fn open_locked_storage_trie(
        &self,
        account_hash: H256,
        state_root: H256,
        storage_root: H256,
    ) -> Result<Trie, StoreError> {
        let trie_db = TrieWrapper::new(
            state_root,
            self.gated_snapshot(state_root)?,
            Box::new(state_trie_locked_backend(
                self.backend.as_ref(),
                self.last_written()?,
            )?),
            Some(account_hash),
        );
        Ok(Trie::open(Box::new(trie_db), storage_root))
    }

    pub fn has_state_root(&self, state_root: H256) -> Result<bool, StoreError> {
        // Empty state trie is always available
        if state_root == EMPTY_TRIE_HASH {
            return Ok(true);
        }
        // Fast path: wait for any in-flight layer install for `state_root`, then check the
        // in-memory `TrieLayerCache` directly before opening a RocksDB read transaction and
        // RLP-decoding + hashing the root node.
        let cache = self.gated_snapshot(state_root)?;
        if cache.contains(state_root) {
            return Ok(true);
        }
        let trie_db = TrieWrapper::new(
            state_root,
            cache,
            Box::new(BackendTrieDB::new_for_accounts(
                self.backend.clone(),
                self.last_written()?,
            )?),
            None,
        );
        let trie = Trie::open(Box::new(trie_db), state_root);
        trie_holds_root(&trie, state_root)
    }

    /// Opens a [`StateView`] of `state_root`, or `None` when the node does not
    /// hold that state.
    pub fn state_view(&self, state_root: H256) -> Result<Option<StateView>, StoreError> {
        // The frontier, layers and disk snapshot are bound as for a batched flat read: a
        // commit writes disk before it drops the layers it wrote from the cache, so a cache
        // and snapshot taken around it can hold a layer older than the state on disk, and a
        // read at that layer's root would fall through to the newer disk for every key the
        // layers below it would have answered. Such a root is not held.
        let (last_written, read_view, cache) = if state_root == EMPTY_TRIE_HASH {
            (
                self.last_written()?,
                self.backend.begin_snapshot_read()?,
                self.gated_snapshot(state_root)?,
            )
        } else {
            match self.try_bind_flat_reads(state_root)? {
                Ok(FlatReadView {
                    last_written,
                    trie_cache,
                    disk,
                }) => (last_written, disk, trie_cache),
                Err(_) => return Ok(None),
            }
        };
        let state_trie = self.open_state_trie_shared(
            state_root,
            read_view.clone(),
            cache.clone(),
            last_written.clone(),
        )?;
        if state_root != EMPTY_TRIE_HASH && !trie_holds_root(&state_trie, state_root)? {
            return Ok(None);
        }
        Ok(Some(StateView {
            store: self.clone(),
            state_root,
            read_view,
            cache,
            last_written,
            state_trie,
        }))
    }

    // ===========================================================================
    // Deep-reorg primitives (storage side).
    // ===========================================================================

    /// Returns `true` if the in-memory layer cache currently has a layer with
    /// the given `state_root`. Used by the deep-reorg orchestrator to decide
    /// whether the head's state can be reached through forward execution (cache
    /// hit) or whether a deep-reorg path with overlay construction is required.
    pub fn is_state_in_layer_cache(&self, state_root: H256) -> Result<bool, StoreError> {
        let trie = self
            .trie_cache
            .read()
            .map_err(|_| StoreError::LockError)?
            .clone();
        Ok(trie.contains(state_root))
    }

    /// Returns the highest block number with a `STATE_HISTORY` entry; the cache
    /// edge `D` (the deepest block whose post-state is on disk). Returns `None`
    /// if the journal is empty (no commits since boot, fully pruned by finality, or
    /// every layer committed since was already final; see `journal_skip_ceiling`).
    ///
    /// O(1) via reverse seek on the column family's last key.
    pub fn highest_state_history_block_number(&self) -> Result<Option<BlockNumber>, StoreError> {
        let read = self.backend.begin_read()?;
        let Some(key) = read.last_key(STATE_HISTORY)? else {
            return Ok(None);
        };
        let arr = <[u8; 8]>::try_from(key.as_slice()).map_err(|_| {
            StoreError::Custom(format!(
                "STATE_HISTORY key has unexpected length: {}",
                key.len()
            ))
        })?;
        Ok(Some(BlockNumber::from_be_bytes(arr)))
    }

    /// Returns the hash of the block whose trie-layer commit the `STATE_HISTORY`
    /// entry at `block_number` journals, or `None` when there is no entry.
    ///
    /// While the journal is non-empty the persist worker stages one entry per
    /// committed layer (see `journal_skip_ceiling`), so the entry at
    /// [`Self::highest_state_history_block_number`] identifies the block whose
    /// post-state is the one on disk.
    pub fn get_state_history_block_hash(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<BlockHash>, StoreError> {
        let read = self.backend.begin_read()?;
        let Some(bytes) = read.get(STATE_HISTORY, &block_number.to_be_bytes())? else {
            return Ok(None);
        };
        JournalEntry::decode_block_hash(&bytes)
            .map(Some)
            .map_err(|e| StoreError::Custom(format!("STATE_HISTORY entry {block_number}: {e}")))
    }

    /// Returns the lowest block number with a `STATE_HISTORY` entry. Returns `None`
    /// if the journal is empty (no commits since boot, or fully pruned by finality).
    ///
    /// O(1) via forward seek on the column family's first key.
    pub fn lowest_state_history_block_number(&self) -> Result<Option<BlockNumber>, StoreError> {
        let read = self.backend.begin_read()?;
        let Some(key) = read.first_key(STATE_HISTORY)? else {
            return Ok(None);
        };
        let arr = <[u8; 8]>::try_from(key.as_slice()).map_err(|_| {
            StoreError::Custom(format!(
                "STATE_HISTORY key has unexpected length: {}",
                key.len()
            ))
        })?;
        Ok(Some(BlockNumber::from_be_bytes(arr)))
    }

    /// The in-memory diff-layer retention (the layer cache's commit threshold):
    /// the deepest reorg the node can serve straight from the layer cache, with no
    /// journal/overlay reconstruction. RocksDB default 128, in-memory 10000. Used by
    /// `compute_reorg_ceiling` as the physical floor when there is no finality signal.
    pub fn reorg_retention(&self) -> Result<u64, StoreError> {
        let cache = self.trie_cache.read().map_err(|_| StoreError::LockError)?;
        Ok(cache.commit_threshold() as u64)
    }

    /// Test-only: inserts a pre-encoded `STATE_HISTORY` entry at the given block
    /// number. Lets integration tests seed the journal without running enough
    /// commits to trip the in-memory cache's flush threshold.
    #[doc(hidden)]
    pub fn put_state_history_entry_for_test(
        &self,
        block_number: BlockNumber,
        encoded: &[u8],
    ) -> Result<(), StoreError> {
        let mut tx = self.backend.begin_write()?;
        tx.put(STATE_HISTORY, &block_number.to_be_bytes(), encoded)?;
        tx.commit()?;
        Ok(())
    }

    /// Atomically prepares the store for a deep-reorg apply pass.
    ///
    /// Builds an [`Overlay`] from journal entries in `[to_block, from_block]`
    /// (inclusive both ends), verifies each entry's `block_hash` against
    /// `expected_hash`, then swaps the in-memory layer cache for a fresh one
    /// with the overlay installed. After this call:
    ///
    /// - The layer cache contains zero forward layers.
    /// - The overlay is in place; subsequent `TrieWrapper::get` calls cascade
    ///   layer cache -> overlay -> disk.
    /// - The on-disk trie/flat-KV state is unchanged (still at the OLD chain's
    ///   edge `D`).
    ///
    /// Side-chain blocks `[pivot+1 .. new_head]` should now be executed in
    /// chain order through the normal `Blockchain::add_block` path; each
    /// block's reads cascade through the overlay, and each block's commit
    /// produces a new forward layer.
    ///
    /// Errors abort the swap: if overlay construction fails (missing entry,
    /// hash mismatch, decode error), the existing layer cache is left intact.
    pub fn install_overlay_for_reorg(
        &self,
        from_block: BlockNumber,
        to_block: BlockNumber,
        expected_hash: impl Fn(BlockNumber) -> Option<H256>,
    ) -> Result<(), StoreError> {
        // Build the overlay first so any failure aborts before mutating the cache.
        let overlay =
            Overlay::from_journal(self.backend.as_ref(), from_block, to_block, expected_hash)
                .map_err(|e| StoreError::Custom(format!("overlay construction failed: {e}")))?;

        // Flat rows the unwound entries did not journal are regenerated once the new chain's
        // first commit folds the overlay into disk. Readers stop trusting them now: reads at
        // the roots the overlay serves already skip the flat tables, and this keeps every
        // other read off them before that commit deletes them.
        if let Some(from) = overlay
            .flat_unjournaled_after()
            .map(flat_regeneration_frontier)
        {
            self.flatkeyvalue_control_tx.lower_frontier(&from)?;
        }

        let threshold = {
            let current = self.trie_cache.read().map_err(|_| StoreError::LockError)?;
            current.commit_threshold()
        };
        // Share the Store's safe-commit-root cell so the canonical commit gate keeps
        // working after the cache swap (the cell only advances via forkchoice).
        let mut fresh =
            TrieLayerCache::new_with_safe_commit(threshold, self.safe_commit_root.clone());
        fresh.set_overlay(Arc::new(overlay));

        // Wait for the persist worker to be idle before swapping the cache (see
        // [`Self::rendezvous_persist_worker`]).
        self.rendezvous_persist_worker("install_overlay_for_reorg")?;

        let mut guard = self.trie_cache.write().map_err(|_| StoreError::LockError)?;
        *guard = Arc::new(fresh);
        Ok(())
    }

    /// Waits for the persist worker to be idle before a layer-cache swap. That
    /// worker owns the trie-layer install (`apply_trie_phase1`, run from the
    /// `PersistMessage::Block` handler): it reads `trie_cache`, mutates a local
    /// clone, and RCU-writes it back; if it is mid-flight when we swap, its
    /// write-back can clobber the freshly swapped cache (e.g. drop a just-installed
    /// overlay, or install a side-chain layer over a base that no longer has the
    /// overlay underneath). `PersistMessage::Ping` carries an ack channel and the
    /// worker is FIFO, so its ack proves every earlier `Block` (and thus every
    /// earlier trie install) is fully processed and the worker is back at
    /// `rx.recv()`. This is the synchronous core of [`wait_for_persistence_idle`];
    /// we inline it here because callers are not async. The caller's subsequent
    /// `trie_cache.write()` serialising any future RCU makes the swap safe.
    fn rendezvous_persist_worker(&self, caller: &str) -> Result<(), StoreError> {
        let (ack_tx, ack_rx) = sync_channel::<Result<(), StoreError>>(1);
        {
            let guard = self.persist_tx.lock().map_err(|_| StoreError::LockError)?;
            let tx = guard.as_ref().ok_or_else(|| {
                StoreError::Custom(format!("{caller}: persist worker is shut down"))
            })?;
            tx.send(PersistMessage::Ping(ack_tx)).map_err(|e| {
                StoreError::Custom(format!("{caller}: failed to ping persist worker: {e}"))
            })?;
        }
        ack_rx.recv().map_err(|e| {
            StoreError::Custom(format!("{caller}: persist worker ping ack failed: {e}"))
        })??;
        Ok(())
    }

    /// Returns `(entry_count, byte_size)` of the currently installed overlay, or
    /// `(0, 0)` when no overlay is installed. Used by the observability layer in
    /// `fork_choice.rs` immediately after `install_overlay_for_reorg` to emit
    /// `ethrex_reorg_overlay_entries` / `ethrex_reorg_overlay_bytes`.
    pub fn reorg_overlay_size_hint(&self) -> Result<(usize, usize), StoreError> {
        let guard = self.trie_cache.read().map_err(|_| StoreError::LockError)?;
        match guard.overlay() {
            Some(ov) => Ok((ov.len(), ov.byte_size())),
            None => Ok((0, 0)),
        }
    }

    /// Pauses or resumes STATE_HISTORY pruning at finality advance (see the
    /// `journal_pruning_paused` field). Called by `Blockchain::enter_reorg` /
    /// `ReorgGuard::drop` to bracket a deep-reorg apply pass.
    pub fn set_journal_pruning_paused(&self, paused: bool) {
        self.journal_pruning_paused
            .store(paused, std::sync::atomic::Ordering::Release);
    }

    /// Removes any installed overlay from the layer cache. Called by the
    /// reconciliation path after the first new-chain commit folds
    /// the overlay into disk. Idempotent.
    pub fn clear_reorg_overlay(&self) -> Result<(), StoreError> {
        let mut guard = self.trie_cache.write().map_err(|_| StoreError::LockError)?;
        let mut updated = (**guard).clone();
        updated.clear_overlay();
        *guard = Arc::new(updated);
        Ok(())
    }

    /// Aborts an in-progress deep reorg and resets the layer cache to a fresh
    /// empty state with the same commit threshold. Both the overlay and any
    /// partially-built new-chain layers are discarded. On-disk state is
    /// untouched (still at the OLD chain's `D`), so subsequent FCU evaluations
    /// start from a clean foundation.
    pub fn abort_reorg(&self) -> Result<(), StoreError> {
        // Rendezvous with the persist worker before swapping, exactly like
        // `install_overlay_for_reorg`: the live-path ack fires BEFORE
        // `apply_trie_phase1` installs the layer, so the worker can still be
        // mid-flight with a pre-abort RCU snapshot. Without the rendezvous its
        // write-back could install a side-chain layer into the fresh cache with
        // no overlay underneath — reads at that root would then cascade into
        // old-chain disk state.
        self.rendezvous_persist_worker("abort_reorg")?;
        let mut guard = self.trie_cache.write().map_err(|_| StoreError::LockError)?;
        let threshold = guard.commit_threshold();
        *guard = Arc::new(TrieLayerCache::new_with_safe_commit(
            threshold,
            self.safe_commit_root.clone(),
        ));
        drop(guard);
        // The overlay may have lowered the flat-key-value frontier for a reconciliation
        // that will not happen now.
        self.flatkeyvalue_control_tx
            .reload_frontier(self.backend.as_ref())
    }

    /// Takes a block hash and returns an iterator to its ancestors. Block headers are returned
    /// in reverse order, starting from the given block and going up to the genesis block.
    pub fn ancestors(&self, block_hash: BlockHash) -> AncestorIterator {
        AncestorIterator {
            store: self.clone(),
            next_hash: block_hash,
        }
    }

    /// Checks if a given block belongs to the current canonical chain. Returns false if the block is not known
    pub fn is_canonical_sync(&self, block_hash: BlockHash) -> Result<bool, StoreError> {
        let Some(block_number) = self.get_block_number_sync(block_hash)? else {
            return Ok(false);
        };
        Ok(self
            .get_canonical_block_hash_sync(block_number)?
            .is_some_and(|h| h == block_hash))
    }

    pub fn generate_flatkeyvalue(&self) -> Result<(), StoreError> {
        self.flatkeyvalue_control_tx
            .tx
            .send(FKVGeneratorControlMessage::Continue)
            .map_err(|_| StoreError::Custom("FlatKeyValue thread disconnected.".to_string()))
    }

    pub fn create_checkpoint(&self, path: impl AsRef<Path>) -> Result<(), StoreError> {
        self.backend.create_checkpoint(path.as_ref())?;
        init_metadata_file(path.as_ref())?;
        Ok(())
    }

    pub fn get_store_directory(&self) -> Result<PathBuf, StoreError> {
        Ok(self.db_path.clone())
    }

    /// Loads the latest block number stored in the database, bypassing the latest block number cache
    async fn load_latest_block_number(&self) -> Result<Option<BlockNumber>, StoreError> {
        self.read_chain_data_block_number(ChainDataIndex::LatestBlockNumber)
            .await
    }

    fn load_canonical_block_hash(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<BlockHash>, StoreError> {
        let txn = self.backend.begin_read()?;
        ethrex_common::utils::backend_read_metrics::timed(|| {
            txn.get(
                CANONICAL_BLOCK_HASHES,
                block_number.to_le_bytes().as_slice(),
            )
        })?
        .map(|bytes| H256::decode(bytes.as_slice()))
        .transpose()
        .map_err(StoreError::from)
    }

    fn load_block_header(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<BlockHeader>, StoreError> {
        let Some(block_hash) = self.load_canonical_block_hash(block_number)? else {
            return Ok(None);
        };
        self.load_block_header_by_hash(block_hash)
    }

    /// Load a block header, bypassing the latest header cache
    fn load_block_header_by_hash(
        &self,
        block_hash: BlockHash,
    ) -> Result<Option<BlockHeader>, StoreError> {
        let txn = self.backend.begin_read()?;
        let hash_key = block_hash.encode_to_vec();
        let header_value = ethrex_common::utils::backend_read_metrics::timed(|| {
            txn.get(HEADERS, hash_key.as_slice())
        })?;
        let mut header = header_value
            .map(|bytes| BlockHeaderRLP::from_bytes(bytes).to())
            .transpose()
            .map_err(StoreError::from)?;
        header.as_mut().inspect(|h| {
            // Set the hash so we avoid recomputing it later
            let _ = h.hash.set(block_hash);
        });
        Ok(header)
    }

    /// Reads `slot` of the account at `account_hash` from the trie at `state_root` through a
    /// bound view (`read_view`, `trie_cache`, `last_written`), as the trie path of
    /// [`Self::get_storage_at_root_with_known_storage_root`] does through the live store.
    fn storage_from_trie_in_view(
        &self,
        (read_view, trie_cache, last_written): (
            &Arc<dyn StorageReadView>,
            &Arc<TrieLayerCache>,
            &Vec<u8>,
        ),
        state_root: H256,
        account_hash: H256,
        storage_root: H256,
        slot: H256,
    ) -> Result<Option<U256>, StoreError> {
        let use_fkv = Self::flatkeyvalue_computed_with_last_written(account_hash, last_written)
            && !trie_cache.overlay_serves(state_root);
        if !use_fkv && storage_root == EMPTY_TRIE_HASH {
            return Ok(None);
        }
        let storage_root = if use_fkv {
            EMPTY_TRIE_HASH
        } else {
            storage_root
        };
        let storage_trie = self.open_storage_trie_shared(
            account_hash,
            state_root,
            storage_root,
            Arc::clone(read_view),
            Arc::clone(trie_cache),
            last_written.clone(),
        )?;
        storage_trie
            .get(&hash_key_fixed(&slot))?
            .map(|rlp| U256::decode(&rlp).map_err(StoreError::RLPDecode))
            .transpose()
    }

    /// Binds the flat key-value frontier, the layer cache and a disk snapshot that a batched
    /// flat-table read at `state_root` reads through, so that together they describe the state
    /// at `state_root`, or fails when they cannot.
    ///
    /// They are taken in that order. The flat key-value generator writes keys before it
    /// advances the frontier, so every key up to the frontier is on disk when the snapshot is
    /// taken. A read through them answers a key from the newest layer of the chain of
    /// `state_root` that holds it, and from disk otherwise. That is the state at `state_root`
    /// exactly when the state on disk is on that chain: the layers above it answer every key
    /// they wrote, and every other key is the same in both states. The state on disk is the one
    /// whose root node the snapshot holds, and the binding fails when it is not on the chain:
    /// a commit has moved disk past `state_root`, or `state_root` is on a fork the committed
    /// layers do not lead to. While a deep-reorg overlay serves `state_root`, the chain
    /// reaches disk through the overlay instead, which bridges it to the overlay's root.
    ///
    /// `commit_to_disk` writes layers to disk and only then drops them from the cache, so the
    /// snapshot may already hold layers the cloned cache still has, which the check above
    /// accepts. A backend may also show a commit's writes one by one instead of all at once.
    /// Each commit is marked in `trie_commits` from before its first write until its layers
    /// leave the cache, and a binding that overlapped one is taken again, after the commit,
    /// unless the chain of `state_root` passes through the committed root: the cloned layers
    /// then answer every key the commit writes, whichever of its writes the snapshot holds.
    ///
    /// Keys the flat tables cannot answer are read from the trie through the same view, so
    /// both kinds of key in one batch come from the same state.
    fn bind_flat_reads(&self, state_root: H256) -> Result<FlatReadView, StoreError> {
        self.try_bind_flat_reads(state_root)?.map_err(|disk_root| {
            StoreError::Custom(format!(
                "cannot read state {state_root:#x}: the disk holds state {disk_root:#x}, \
                     which its layers do not lead to"
            ))
        })
    }

    /// [`Self::bind_flat_reads`], with the state on disk, when the layers of `state_root` do
    /// not lead to it, as the error.
    fn try_bind_flat_reads(
        &self,
        state_root: H256,
    ) -> Result<Result<FlatReadView, H256>, StoreError> {
        // A root whose layer is still being built is read once the layer is in the cache.
        self.pending_trie_roots.wait_until_ready(state_root)?;
        let mut attempts = 0u32;
        loop {
            let start = self.trie_commits.marker();
            let last_written = self.last_written()?;
            let trie_cache = self
                .trie_cache
                .read()
                .map_err(|_| StoreError::LockError)?
                .clone();
            #[cfg(test)]
            flat_read_cache_cloned();
            let disk = self.backend.begin_snapshot_read()?;
            let consistent = start.binds_one_state(self.trie_commits.marker(), |committing| {
                trie_cache.chain_passes_through(state_root, committing)
            });
            #[cfg(test)]
            let consistent = consistent || FLAT_READ_CHECKS_OFF.get();
            if !consistent {
                // A commit overlapped the binding; the next attempt waits for one still writing.
                attempts += 1;
                if attempts <= 3 {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(std::time::Duration::from_micros(100));
                }
                continue;
            }
            let disk_root = disk_state_root(disk.as_ref())?;
            let reaches_disk = trie_cache.chain_passes_through(state_root, disk_root)
                || trie_cache.overlay().is_some_and(|overlay| {
                    trie_cache.overlay_serves(state_root)
                        && trie_cache.chain_passes_through(state_root, overlay.serves_root())
                });
            #[cfg(test)]
            let reaches_disk = reaches_disk || FLAT_READ_CHECKS_OFF.get();
            if !reaches_disk {
                return Ok(Err(disk_root));
            }
            #[cfg(test)]
            flat_read_view_bound();
            return Ok(Ok(FlatReadView {
                last_written,
                trie_cache,
                disk,
            }));
        }
    }

    pub fn last_written(&self) -> Result<Vec<u8>, StoreError> {
        let last_computed_flatkeyvalue = self
            .last_computed_flatkeyvalue
            .read()
            .map_err(|_| StoreError::LockError)?;
        Ok(last_computed_flatkeyvalue.clone())
    }

    /// Returns `true` once the flat-key-value generator has finished its full pass.
    ///
    /// Completion is recorded by the 1-byte `[0xff]` sentinel the generator writes to
    /// `MISC_VALUES["last_written"]` on the final iteration (see `flatkeyvalue_generator`);
    /// every non-final frontier value is a real nibble path (bytes `0x00..=0x0f`), so the
    /// sentinel is unambiguous. Reads the durable marker rather than the in-memory frontier,
    /// which is expanded to `[0xff; 64]`/`[0xff; 131]` and would need length-aware handling.
    ///
    /// Used to gate journal-backed deep reorgs: entries journaled while generation is still
    /// in progress omit past-frontier flat-KV pre-images.
    pub fn flatkeyvalue_fully_generated(&self) -> Result<bool, StoreError> {
        let tx = self.backend.begin_read()?;
        let marker = tx.get(MISC_VALUES, "last_written".as_bytes())?;
        Ok(Self::flatkeyvalue_generation_complete(marker.as_deref()))
    }

    /// Pure completeness test for the durable `last_written` marker: complete iff it is the
    /// exact 1-byte `[0xff]` sentinel. Any in-progress frontier is a nibble path (bytes
    /// `0x00..=0x0f`) and an unset marker is absent, so neither matches.
    fn flatkeyvalue_generation_complete(marker: Option<&[u8]>) -> bool {
        marker == Some([0xff].as_slice())
    }

    fn flatkeyvalue_computed_with_last_written(account: H256, last_written: &[u8]) -> bool {
        let account_nibbles = Nibbles::from_bytes(account.as_bytes());
        &last_written[0..64] > account_nibbles.as_ref()
    }

    /// Raises the `flushed_upto` marker to `block_number`, on disk and in the
    /// buffer's mirror, so the next start anchors at that height. The marker is a
    /// durability floor and only moves forward: a value at or below the current
    /// one is a no-op.
    ///
    /// Used when startup adopts a head above the recorded one (interrupted
    /// full-sync batch): the blocks were flushed by the persist worker before the
    /// interruption, but the failed starts in between walked the marker down.
    ///
    /// Must run while the persist worker is idle (at startup, before p2p and RPC
    /// exist): the buffer update is a read-clone-swap with no compare-and-swap,
    /// so a concurrent persist message could lose either mutation.
    pub fn advance_flushed_upto(&self, block_number: BlockNumber) -> Result<(), StoreError> {
        if self
            .read_flushed_upto_opt()?
            .is_some_and(|current| current >= block_number)
        {
            return Ok(());
        }
        let mut tx = self.backend.begin_write()?;
        write_flushed_upto(tx.as_mut(), block_number)?;
        tx.commit()?;
        mutate_block_buffer(&self.block_data_buffer, |b| {
            b.set_flushed_upto(block_number)
        })
    }

    /// Returns the highest block number durably flushed to disk, or `0` when
    /// the marker is absent. Use [`Self::read_flushed_upto_opt`] when you need
    /// to distinguish "absent marker" (legacy DB, everything is durable) from
    /// "marker present and equal to 0".
    pub fn read_flushed_upto(&self) -> Result<BlockNumber, StoreError> {
        Ok(self.read_flushed_upto_opt()?.unwrap_or(0))
    }

    /// Returns `None` when the marker has never been written — a legacy or fresh
    /// DB where everything is durable and the head must not be clamped to 0.
    fn read_flushed_upto_opt(&self) -> Result<Option<BlockNumber>, StoreError> {
        let tx = self.backend.begin_read()?;
        match tx.get(MISC_VALUES, FLUSHED_UPTO_KEY)? {
            Some(bytes) => Ok(Some(decode_flushed_upto(&bytes)?)),
            None => Ok(None),
        }
    }

    /// Insert a block into the in-memory buffer without writing to disk.
    /// For testing only — gates production code off.
    #[cfg(any(test, feature = "testing"))]
    pub fn buffer_block_for_test(&self, block: &Block) {
        mutate_block_buffer(&self.block_data_buffer, |b| {
            b.insert(block.clone(), vec![], vec![]);
        })
        .expect("block_data_buffer lock poisoned");
    }

    /// Synchronously flush the block data buffer to disk.
    /// For testing only — gates production code off.
    #[cfg(any(test, feature = "testing"))]
    pub fn flush_block_data_for_test(&self) -> Result<(), StoreError> {
        flush_block_data(self.backend.as_ref(), &self.block_data_buffer)
    }

    /// Read a raw trie node straight from the on-disk account/storage trie-node
    /// table by its committed key. For testing only — lets a reopen assert which
    /// trie diff-layers a shutdown flush did (or did not) commit to disk.
    #[cfg(any(test, feature = "testing"))]
    pub fn get_trie_node_for_test(
        &self,
        is_account: bool,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let table = if is_account {
            ACCOUNT_TRIE_NODES
        } else {
            STORAGE_TRIE_NODES
        };
        self.backend.begin_read()?.get(table, key)
    }

    /// Insert a block plus associated codes into the in-memory buffer without
    /// writing to disk.  For testing only — proves the buffer overlay resolves
    /// code that has not been persisted yet.
    #[cfg(any(test, feature = "testing"))]
    pub fn buffer_block_with_codes_for_test(&self, block: &Block, codes: Vec<(H256, Code)>) {
        mutate_block_buffer(&self.block_data_buffer, |b| {
            b.insert(block.clone(), vec![], codes);
        })
        .expect("block_data_buffer lock poisoned");
    }

    /// Mark a state root as in-flight (build pending) without doing a build.
    /// For testing only — simulates the window where the persist worker has not
    /// yet installed the layer, so reads at this root must block in
    /// `gated_snapshot`.
    #[cfg(any(test, feature = "testing"))]
    pub fn register_pending_root_for_test(&self, root: H256) -> Result<(), StoreError> {
        self.pending_trie_roots.register(root)
    }

    /// Clear an in-flight state root (simulates the worker having installed the
    /// layer), unblocking readers waiting in `gated_snapshot`. For testing only.
    #[cfg(any(test, feature = "testing"))]
    pub fn clear_pending_root_for_test(&self, root: H256) {
        self.pending_trie_roots.clear(root)
    }

    /// Boot-time recovery: clamp `latest_block_header` to the durable head.
    ///
    /// Durable head = `min(flushed_upto, latest)` when the marker is present
    /// (buffered blocks past `flushed_upto` may be lost after a crash; the CL
    /// re-sends them via `newPayload`). When the marker is absent the DB
    /// predates deferred persistence and everything is on disk — use `latest`
    /// as-is, never rewind to 0. On first boot the marker is seeded so a later
    /// crash clamps against it rather than an absent (→ 0) marker.
    ///
    /// The marker tracks the max flushed *block number*, not which hash is
    /// canonical at that height. A tip reorg inside the flush window — `Na` at
    /// height N is flushed (marker = N), then `newPayload(Nb)` buffers a sibling
    /// and FCU durably repoints `canonical[N]` to the still-unflushed `Nb` — can
    /// leave `canonical[head]` resolving to a header that never reached disk if
    /// we crash before `Nb` flushes. So we walk `head` down to the highest height
    /// whose canonical hash actually resolves on disk rather than bricking with
    /// `MissingLatestBlockNumber`. A legacy DB (no marker) is exempt: everything
    /// there is durable, so a missing header is real corruption and must surface.
    async fn anchor_to_durable_head(&self, latest: BlockNumber) -> Result<(), StoreError> {
        let marker = self.read_flushed_upto_opt()?;
        let start = match marker {
            Some(flushed) => flushed.min(latest),
            None => latest,
        };

        let mut head = start;
        let latest_block_header = loop {
            match self.load_block_header(head)? {
                Some(header) => break header,
                // Legacy/fresh DB: everything is supposed to be durable, so a
                // missing header is real corruption — surface it, don't rewind.
                None if marker.is_none() => return Err(StoreError::MissingLatestBlockNumber),
                None if head == 0 => return Err(StoreError::MissingLatestBlockNumber),
                None => {
                    warn!(
                        "durable head {head}: canonical hash has no on-disk header \
                         (reorg inside flush window); rewinding"
                    );
                    head -= 1;
                }
            }
        };
        self.latest_block_header.update(latest_block_header);

        // Re-anchor the persisted head when we moved below `latest`, and (re)write
        // the marker to the resolved head: an absent marker is seeded to the
        // durable baseline, and a walked-down head lowers the marker so a later
        // crash clamps against a hash known to resolve.
        let reanchor = head != latest;
        let rewrite_marker = marker != Some(head);
        if reanchor || rewrite_marker {
            let mut tx = self.backend.begin_write()?;
            if reanchor {
                // Re-anchor the persisted head so `get_latest_block_number` and
                // every downstream consumer agree with the clamped head.
                let latest_key = chain_data_key(ChainDataIndex::LatestBlockNumber);
                tx.put(CHAIN_DATA, &latest_key, &head.to_le_bytes())?;
            }
            if rewrite_marker {
                write_flushed_upto(tx.as_mut(), head)?;
            }
            tx.commit()?;
        }
        Ok(())
    }
}

/// Writes the `flushed_upto` block number into an open write batch.
///
/// The caller is responsible for committing `tx` afterward.
pub fn write_flushed_upto(
    tx: &mut dyn StorageWriteBatch,
    n: BlockNumber,
) -> Result<(), StoreError> {
    tx.put(MISC_VALUES, FLUSHED_UPTO_KEY, &n.to_le_bytes())
}

/// Decode an 8-byte little-endian `flushed_upto` marker value.
///
/// Returns an error for a present-but-malformed value so on-disk corruption is
/// surfaced loudly rather than silently resetting the durable marker. Single
/// source of truth for both `from_backend` and [`Store::read_flushed_upto`].
/// Decodes a `STATE_HISTORY` key (`block_number.to_be_bytes()`). A length mismatch is
/// an error rather than a silent default, which could prune the wrong range.
fn state_history_key_number(key: &[u8]) -> Result<BlockNumber, StoreError> {
    let arr = <[u8; 8]>::try_from(key).map_err(|_| {
        StoreError::Custom(format!(
            "STATE_HISTORY key has unexpected length: {}",
            key.len()
        ))
    })?;
    Ok(BlockNumber::from_be_bytes(arr))
}

fn decode_flushed_upto(bytes: &[u8]) -> Result<BlockNumber, StoreError> {
    let arr: [u8; 8] = bytes
        .try_into()
        .map_err(|_| StoreError::Custom("Invalid flushed_upto bytes".to_string()))?;
    Ok(BlockNumber::from_le_bytes(arr))
}

/// RCU-swap the block-data buffer: read-clone-mutate-swap with no compare-and-swap,
/// so two concurrent callers lose one mutation. In production the persist worker
/// is the only caller while the node runs; [`Store::advance_flushed_upto`] also
/// calls it, but only at startup before the worker has any message in flight.
/// Test helpers call it on one thread.
fn mutate_block_buffer(
    buffer: &Arc<RwLock<BlockDataBuffer>>,
    f: impl FnOnce(&mut BlockDataBuffer),
) -> Result<(), StoreError> {
    let mut guard = buffer.write().map_err(|_| StoreError::LockError)?;
    f(&mut guard);
    Ok(())
}

fn take_last_flush_error(slot: &Mutex<Option<StoreError>>) -> Result<(), StoreError> {
    let mut guard = slot.lock().map_err(|_| StoreError::LockError)?;
    match guard.take() {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn record_flush_error(slot: &Mutex<Option<StoreError>>, err: StoreError) {
    if let Ok(mut guard) = slot.lock()
        && guard.is_none()
    {
        *guard = Some(err);
    }
}

/// Default for [`StoreConfig::persist_channel_capacity`].
const DEFAULT_PERSIST_CHANNEL_CAPACITY: usize = 2;

/// One unit of work for the persist worker: stage block(s) (unless already staged inline),
/// build the trie diff-layer, flush to disk. `commit_depth` selects the commit gate (`None`
/// = canonical safe-commit root, `Some(depth)` = commit layers deeper than `depth`).
/// `wait_for_flush` selects whether the caller blocks on `ack` until flush completes.
struct BlockPersist {
    blocks: Vec<(Block, Vec<Receipt>)>,
    codes: Vec<(H256, Code)>,
    blocks_already_staged: bool,
    parent_state_root: H256,
    child_state_root: H256,
    account_updates: TrieNodesUpdate,
    storage_updates: Vec<(H256, TrieNodesUpdate)>,
    commit_depth: Option<usize>,
    wait_for_flush: bool,
    /// Number of the block whose layer this update represents (the last block in
    /// the batch, matching `child_state_root`). Threaded into the trie layer so
    /// the committed-layer identity is available for the journal write path.
    ///
    /// On a multi-block batch this names only the LAST block, which is NOT a usable
    /// journal identity for the batch's layer. `wait_for_flush` does not make that
    /// safe: it decides when THIS message acks, whereas the layer it creates is
    /// journaled or not by whichever LATER commit sweeps it — `TrieLayerCache::commit`
    /// takes the target layer and every ancestor, so a per-block commit can reach a
    /// batch layer. Any journal entry must therefore be gated on the committed
    /// layer covering exactly one block, not on this message's ack mode.
    block_number: BlockNumber,
    /// Hash of the block whose layer this update represents (see `block_number`).
    block_hash: H256,
    ack: Option<std::sync::mpsc::SyncSender<Result<(), StoreError>>>,
}

/// Messages for the persist worker. `Ping(ack)` is the idle handshake for
/// [`Store::wait_for_persistence_idle`]: the FIFO worker handles it only after
/// all earlier `Block` messages are fully processed.
enum PersistMessage {
    Block(Box<BlockPersist>),
    /// Flush the committable layer backlog up to and including this state root, then
    /// prune the flushed layers. Sent by `forkchoice_update` when the safe-commit root
    /// advances: the commit step otherwise only runs while blocks execute, so an
    /// execute-all-then-one-forkchoice flow (e.g. block import) would accumulate every
    /// layer and never persist anything to disk.
    Commit(H256),
    Ping(std::sync::mpsc::SyncSender<Result<(), StoreError>>),
    /// Graceful-shutdown handshake. Handled only after every earlier `Block`
    /// (FIFO), so it both drains in-flight work and force-flushes the block-data
    /// buffer to disk. The trie diff-layers are deliberately left in memory (see
    /// [`Store::shutdown`]). The worker acks and exits.
    Shutdown {
        ack: std::sync::mpsc::SyncSender<Result<(), StoreError>>,
    },
}

/// Write one block's header, body, number, and tx locations into an open batch.
/// Shared by [`Store::add_blocks`] (sync import) and [`flush_block_data`]
/// (deferred flush) so the on-disk encoding stays in lockstep. Receipts and codes
/// are written by callers that need them (only `flush_block_data` does).
fn write_block_data(
    tx: &mut dyn StorageWriteBatch,
    number: BlockNumber,
    hash: BlockHash,
    header: &BlockHeader,
    body: &BlockBody,
) -> Result<(), StoreError> {
    let hash_key = hash.encode_to_vec();
    tx.put(
        HEADERS,
        &hash_key,
        BlockHeaderRLP::from(header.clone()).bytes(),
    )?;
    tx.put(
        BODIES,
        &hash_key,
        BlockBodyRLP::from_bytes(body.encode_to_vec()).bytes(),
    )?;
    tx.put(BLOCK_NUMBERS, &hash_key, &number.to_le_bytes())?;
    for (index, transaction) in body.transactions.iter().enumerate() {
        tx.merge(
            TRANSACTION_LOCATIONS,
            transaction.hash(&NativeCrypto).as_bytes(),
            &encode_tx_location_operand(number, hash, index as u64),
        )?;
    }
    Ok(())
}

/// Write all unflushed blocks to disk in one tx, advance `flushed_upto`, then
/// evict. Eviction is gap-safe: blocks stay buffered until the commit succeeds, and only
/// the exact committed block/code hashes are evicted so concurrent inline staging of a
/// newer block or same-height reorg sibling is never dropped.
fn flush_block_data(
    backend: &dyn StorageBackend,
    buffer: &Arc<RwLock<BlockDataBuffer>>,
) -> Result<(), StoreError> {
    let (to_flush, hashes, codes, mut max_number) = {
        let guard = buffer.read().map_err(|_| StoreError::LockError)?;
        let to_flush = guard.flushable();
        if to_flush.is_empty() {
            return Ok(());
        }
        let hashes: Vec<BlockHash> = to_flush.iter().map(|b| b.header.hash()).collect();
        let codes = guard.codes_for(&hashes);
        let max_number = guard.flushed_upto();
        (to_flush, hashes, codes, max_number)
    };
    let flushed_code_hashes: Vec<H256> = codes.iter().map(|(h, _)| *h).collect();

    let mut tx = backend.begin_write()?;
    for b in &to_flush {
        let hash = b.header.hash();
        write_block_data(tx.as_mut(), b.number, hash, &b.header, &b.body)?;
        for (index, receipt) in b.receipts.iter().enumerate() {
            tx.put(
                RECEIPTS_V2,
                &receipt_key(&hash, index as u64),
                &receipt.encode_to_vec(),
            )?;
        }
        max_number = max_number.max(b.number);
    }
    for (code_hash, code) in codes {
        let buf = encode_code(&code);
        tx.put(ACCOUNT_CODES, code_hash.as_ref(), &buf)?;
        tx.put(
            ACCOUNT_CODE_METADATA,
            code_hash.as_ref(),
            &(code.len() as u64).to_be_bytes(),
        )?;
    }
    write_flushed_upto(tx.as_mut(), max_number)?;
    tx.commit()?;

    // Phase 3: evict only the exact committed hashes after the commit succeeded.
    mutate_block_buffer(buffer, |b| {
        b.evict_flushed_blocks(&hashes, &flushed_code_hashes, max_number)
    })
}

type TrieNodesUpdate = Vec<(Nibbles, Vec<u8>)>;

/// Tracks state roots whose trie diff-layer is in-flight (building but not yet
/// installed in `trie_cache`). `apply_updates` registers a root *before*
/// returning; the worker clears it *after* swapping the layer in. This ordering
/// is mandatory: a reader opening a trie at a pending root blocks until the
/// layer is installed, preventing stale on-disk reads.
#[derive(Debug, Default)]
struct PendingTrieRoots {
    /// Fast-path: when zero, nothing is in flight and readers skip the lock.
    count: AtomicUsize,
    roots: Mutex<HashSet<H256>>,
    ready: Condvar,
}

impl PendingTrieRoots {
    /// Mark `root` as in-flight. MUST be called before the build is handed to
    /// the worker (so the worker's `clear` always finds it) and before the head
    /// can advance to `root` (so any reader that can reference it sees it pending).
    fn register(&self, root: H256) -> Result<(), StoreError> {
        let mut roots = self.roots.lock().map_err(|_| StoreError::LockError)?;
        if roots.insert(root) {
            self.count.fetch_add(1, Ordering::Release);
        }
        Ok(())
    }

    /// Mark `root` as installed and wake any waiting readers. MUST be called only
    /// after the layer is swapped into `trie_cache`, so a woken reader sees it.
    /// Best-effort: a poisoned lock means a reader's `wait_until_ready` also errors,
    /// so no reader deadlocks.
    fn clear(&self, root: H256) {
        let Ok(mut roots) = self.roots.lock() else {
            return;
        };
        if roots.remove(&root) {
            self.count.fetch_sub(1, Ordering::Release);
            self.ready.notify_all();
        }
    }

    /// Block until `root` is no longer in-flight (its layer is installed). Returns
    /// immediately on the fast path when nothing is pending.
    fn wait_until_ready(&self, root: H256) -> Result<(), StoreError> {
        if self.count.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        let mut roots = self.roots.lock().map_err(|_| StoreError::LockError)?;
        while roots.contains(&root) {
            roots = self.ready.wait(roots).map_err(|_| StoreError::LockError)?;
        }
        Ok(())
    }
}

/// The new root of `state_trie` and the nodes to write for it. A trie emptied by removals
/// commits no node at its root path, which would leave the root it replaces there on disk, so the
/// empty root's `RLP_NULL` is written there instead, as the parallel state writer does.
fn collect_state_trie_changes(state_trie: &mut Trie) -> (H256, Vec<TrieNode>) {
    let (root, mut nodes) = state_trie.collect_changes_since_last_hash(&NativeCrypto);
    if root == EMPTY_TRIE_HASH {
        nodes.push((Nibbles::default(), vec![RLP_NULL]));
    }
    (root, nodes)
}

/// The root of the state trie whose root row is `row`, the value kept at the empty path: the
/// empty-trie root when there is no row or an empty state wrote its `RLP_NULL` there, and
/// otherwise the hash of the root node the row holds.
fn root_of_row(row: Option<&[u8]>) -> Result<H256, StoreError> {
    match row {
        None => Ok(EMPTY_TRIE_HASH),
        Some(row) if row == [RLP_NULL] => Ok(EMPTY_TRIE_HASH),
        Some(row) => Ok(ethrex_trie::Node::decode(row)?
            .compute_hash(&NativeCrypto)
            .finalize(&NativeCrypto)),
    }
}

/// Whether `trie`, opened at `state_root`, actually holds that root: opening a
/// trie does not check it, and the path-keyed disk answers for any root.
fn trie_holds_root(trie: &Trie, state_root: H256) -> Result<bool, StoreError> {
    let row = trie.db().get(Nibbles::default())?;
    Ok(root_of_row(row.as_deref())? == state_root)
}

/// The root of the state trie the disk holds, as read through `view`.
fn disk_state_root(view: &dyn StorageReadView) -> Result<H256, StoreError> {
    root_of_row(view.get(ACCOUNT_TRIE_NODES, &[])?.as_deref())
}

/// One block's state, read from a database snapshot and trie layer cache taken
/// together (see [`Store::state_view`]), so that a commit that lands while it is
/// read can neither prune it nor show newer state through it.
pub struct StateView {
    store: Store,
    state_root: H256,
    read_view: Arc<dyn StorageReadView>,
    cache: Arc<TrieLayerCache>,
    last_written: Vec<u8>,
    state_trie: Trie,
}

impl StateView {
    /// The state root this view reads.
    pub fn state_root(&self) -> H256 {
        self.state_root
    }

    /// The account at `address`, or `None` if it does not exist in this state.
    pub fn account_state(&self, address: Address) -> Result<Option<AccountState>, StoreError> {
        self.store
            .get_account_state_from_trie(&self.state_trie, address)
    }

    /// The value of `address`'s storage slot `storage_key`, or `None` if unset.
    pub fn storage_at(
        &self,
        address: Address,
        storage_key: H256,
    ) -> Result<Option<U256>, StoreError> {
        self.store.storage_at_with(
            self.state_root,
            address,
            storage_key,
            self.read_view.clone(),
            self.cache.clone(),
            self.last_written.clone(),
        )
    }
}

/// Build the trie diff-layer, RCU-swap it into `trie_cache`, then clear the
/// pending root. Swap MUST precede the clear so a woken reader sees the layer.
/// On swap failure the root is still cleared so gated readers error, not deadlock.
#[allow(clippy::too_many_arguments)]
fn apply_trie_phase1(
    trie_cache: &Arc<RwLock<Arc<TrieLayerCache>>>,
    pending_roots: &PendingTrieRoots,
    parent_state_root: H256,
    child_state_root: H256,
    block_number: BlockNumber,
    block_hash: H256,
    account_updates: TrieNodesUpdate,
    storage_updates: Vec<(H256, TrieNodesUpdate)>,
) -> Result<(), StoreError> {
    let build: Result<(), StoreError> = (|| {
        let total_nodes = account_updates.len().saturating_add(
            storage_updates
                .iter()
                .map(|(_, nodes)| nodes.len())
                .sum::<usize>(),
        );
        let mut new_layer: Vec<(Nibbles, Vec<u8>)> = Vec::with_capacity(total_nodes);
        for (account_hash, nodes) in storage_updates {
            let head = crate::layering::account_leaf_key(&account_hash);
            for (path, node) in nodes {
                let mut buf = Vec::with_capacity(66usize.saturating_add(path.len()));
                buf.extend_from_slice(&head);
                buf.push(17);
                buf.extend_from_slice(path.as_ref());
                new_layer.push((Nibbles::from_hex(buf), node));
            }
        }
        new_layer.extend(account_updates);
        let trie = trie_cache
            .read()
            .map_err(|_| StoreError::LockError)?
            .clone();
        let mut trie_mut = (*trie).clone();
        trie_mut.put_batch(
            parent_state_root,
            child_state_root,
            block_number,
            block_hash,
            new_layer,
        );
        *trie_cache.write().map_err(|_| StoreError::LockError)? = Arc::new(trie_mut);
        Ok(())
    })();
    // Always clear the pending root, whether or not the swap succeeded: on success
    // readers see the installed layer; on failure (poisoning) the lock is poisoned
    // so gated readers error rather than read stale, and we must not leave them
    // blocked forever.
    pending_roots.clear(child_state_root);
    build
}

/// Flush and prune the committable trie-layer backlog. No-ops when nothing is committable.
///
/// `commit_depth` selects the gate. `Some(depth)`: single-canonical-chain execution (batch
/// import, full sync, startup regeneration) commits by depth, because the canonical `head - 128`
/// safe-commit root never lands on a batch layer boundary; sound because these paths only ever
/// extend a single canonical chain (no competing forks to mis-commit). `None`: live block-by-block
/// execution uses the canonical safe-commit gate (`TrieLayerCache::get_commitable`) so non-canonical
/// `newPayload` state is never persisted.
///
/// `is_batch` is independent of the gate and only selects journaling (see
/// [`commit_to_disk`]). It tracks `wait_for_flush`, not `commit_depth.is_some()`, so every
/// per-block path journals (layers already final aside, see [`journal_skip_ceiling`]) and
/// only the bespoke batch path skips it. That keeps the full-sync tail and the import
/// tail journaling exactly as they did when `commit_depth` and `wait_for_flush` were a
/// single flag.
///
/// Startup state regeneration is the one path where this is new behavior rather than
/// preserved behavior: it runs before any forkchoice update, so the safe-commit cell is
/// still zero and the canonical gate committed nothing there, which is the unbounded-layer
/// problem the depth gate fixes. Now that it does commit, it also journals. Deriving
/// `is_batch` from `commit_depth` instead would suppress that, but it would also suppress
/// the full-sync and import tails, and it would leave the journal discontiguous with the
/// on-disk root: surviving entries below a non-journaled commit describe pre-images
/// relative to a root the disk has already moved past.
fn commit_trie_if_due(
    backend: &dyn StorageBackend,
    trie_cache: &Arc<RwLock<Arc<TrieLayerCache>>>,
    commits: &TrieCommits,
    fkv_ctl: &FlatKeyValueControl,
    parent_state_root: H256,
    commit_depth: Option<usize>,
    is_batch: bool,
) -> Result<(), StoreError> {
    let trie = trie_cache
        .read()
        .map_err(|_| StoreError::LockError)?
        .clone();
    // Phase 2 + 3: flush and prune the committable backlog.
    let commitable = match commit_depth {
        Some(depth) => trie.get_commitable_by_depth(parent_state_root, depth),
        None => trie.get_commitable(parent_state_root),
    };
    let Some(root) = commitable else {
        // Nothing to commit to disk, move on.
        return Ok(());
    };
    commit_to_disk(backend, fkv_ctl, trie_cache, commits, &trie, root, is_batch)
}

/// Flush the layer at `root` and all older ancestors to disk, then prune them from the
/// in-memory cache (Phases 2 and 3 of the persistence pipeline).
///
/// `trie` must be the current cache snapshot and `root` a committable layer (as returned
/// by [`TrieLayerCache::get_commitable`]). A `root` that is not a layer commits nothing.
///
/// Reused by both the per-block path ([`commit_trie_if_due`]) and the forkchoice-driven
/// flush ([`PersistMessage::Commit`]): without the latter, an execute-all-then-one-forkchoice
/// flow (block import) would never persist, because the commit step only runs while blocks execute.
fn commit_to_disk(
    backend: &dyn StorageBackend,
    fkv_ctl: &FlatKeyValueControl,
    trie_cache: &Arc<RwLock<Arc<TrieLayerCache>>>,
    commits: &TrieCommits,
    trie: &Arc<TrieLayerCache>,
    root: H256,
    is_batch: bool,
) -> Result<(), StoreError> {
    // `root` need not have a layer: the forkchoice `PersistMessage::Commit(root)` path
    // forwards the safe-commit root without consulting the cache, and `put_batch` skips
    // blocks whose state root equals their parent's. Bail before the side effects below.
    if !trie.has_layer(root) {
        debug!(
            root = ?root,
            layers = trie.layer_count(),
            is_batch,
            "Skipping trie commit: state root has no in-memory layer. Expected when the block \
             did not change the state root (empty L2 blocks) or the root was already flushed."
        );
        return Ok(());
    }

    // Stop the flat-key-value generator thread, as the underlying trie is about to change,
    // and wait until it has parked: a batch it committed after `last_written` is read below
    // would hold rows of the state this commit replaces, past the frontier this commit
    // writes and deletes up to, and the generator would resume after them.
    let paused_generator = fkv_ctl.pause();

    // RCU to remove the bottom layer: update step needs to happen after disk layer is updated.
    let mut trie_mut = (**trie).clone();

    // Open the read view BEFORE the write batch so each `.get()` sees disk as it was
    // before our writes. The journal records `(key, prev_value)` so a future rollback
    // can apply diffs directly without reading state.
    //
    // NOTE: `StorageReadView` does not currently promise true snapshot isolation
    // (see the trait docs in `api/mod.rs`). What makes the pre-image read safe here
    // is that `commit_to_disk` only ever runs on the single persist worker thread,
    // `write_tx` is a buffered batch that does not become visible until
    // `write_tx.commit()` at the end of the function, and the other writers to
    // these CFs touch disjoint key space: the flat-KV generator only writes keys
    // strictly past the committed `last_written` frontier, and snap-sync healing
    // completes before block execution commits layers. So every `.get()` below
    // sees on-disk state as of the begin_read call.
    let read_view = backend.begin_read()?;
    let mut last_written = read_view
        .get(MISC_VALUES, "last_written".as_bytes())?
        .unwrap_or_default();

    let mut write_tx = backend.begin_write()?;

    // Before encoding, accounts have only the account address as their path, while storage keys have
    // the account address (32 bytes) + storage path (up to 32 bytes).

    // Snapshot the overlay (if any) BEFORE commit so reconciliation can fold its entries
    // into this write batch. After a deep reorg, the first
    // new-chain commit advances disk from the OLD chain's edge `D` directly to the new
    // chain's tip `T` in a single atomic write; the overlay supplies the bridge for keys
    // layer_T does not touch. Only meaningful when `!is_batch`: the legacy batch-store path
    // (`wait_for_flush == true`) is the one path that does not journal.
    let overlay_for_reconciliation = if !is_batch {
        trie.overlay().cloned()
    } else {
        None
    };

    // While an overlay is installed, commit only the bottom layer per pass. The
    // The reconciliation below is defined for a single layer at the pivot
    // tip `T`: bridge entries are folded into that layer's writes, [T, D] is
    // delete_ranged, and T's journal entry records pre-images against the
    // old-chain disk state. A multi-layer sweep would journal upper layers'
    // pre-images against old-chain disk instead of the new-chain/bridge state
    // (the intra-batch pre-image map is not seeded with bridge values), silently
    // corrupting a future unwind. The backlog above `T` drains in later passes,
    // after this commit clears the overlay (see `trie_mut.clear_overlay` below).
    let root = if overlay_for_reconciliation.is_some() {
        trie.bottom_layer_root(root)
    } else {
        root
    };

    // `commit` removes the committed layer(s) and returns one `CommittedLayer` per block
    // in oldest-first order. In normal block-by-block operation this is a single layer,
    // one commit-cadence behind the just-added block. A forkchoice-driven flush of an
    // accumulated backlog (e.g. block import) can return several layers at once, so we
    // write one journal entry per block below rather than merging diffs across blocks.
    //
    // `has_layer` above established `root` is a layer and `trie_mut` is a `Clone` that
    // preserves the map, so this must be `Some`. Reaching the error means the clone lost the
    // map, which is corruption, not the ordinary no-op handled above.
    let committed_layers = trie_mut.commit(root).ok_or_else(|| {
        StoreError::Custom(format!(
            "trie layer for state root {root:?} disappeared between the has_layer check and \
             commit (layers={}, is_batch={is_batch}): the TrieLayerCache clone lost the layer \
             map, so this block's state was not written",
            trie.layer_count(),
        ))
    })?;

    // Deep-reorg reconciliation is a single new-chain commit advancing disk to the pivot
    // tip `T`; it must map to exactly one committed layer. A multi-layer commit with an
    // overlay installed would mean a backlog accumulated between overlay install and
    // flush, corrupting the [T, D] delete_range below.
    debug_assert!(
        overlay_for_reconciliation.is_none() || committed_layers.len() == 1,
        "overlay-backed reconciliation must commit exactly one layer (T), got {}",
        committed_layers.len()
    );

    // Reconciliation: overlay entries the new chain has NOT rewritten must be
    // bridged onto disk so disk fully reflects the pivot->T transition. Keys any committed
    // layer touches are skipped (the layer wins, its value is the post-T state). Overlay-only
    // entries with `None` become an empty-value write -> deleted on disk, matching the
    // "absent at pivot" semantics.
    let extra_writes: Vec<(Vec<u8>, Vec<u8>)> = match &overlay_for_reconciliation {
        Some(overlay) => {
            let layer_keys: SeededHashSet<&Vec<u8>> = committed_layers
                .iter()
                .flat_map(|l| l.nodes.iter().map(|(k, _)| k))
                .collect();
            overlay
                .iter_all_entries()
                .filter(|(_, key, _)| !layer_keys.contains(key))
                .map(|(_, key, value)| (key.clone(), value.clone().unwrap_or_default()))
                .collect()
        }
        None => Vec::new(),
    };
    // A reconciliation folds into disk the pivot's state as the overlay rebuilt it from the
    // journal. Where an unwound entry's flat diffs are incomplete (it ran during generation,
    // or it wiped an account's flat storage rows), the flat tables past that key cannot be
    // rebuilt from the journal: they are dropped and the generator regenerates them from the
    // trie, from that key on. Readers were already sent to the trie for those keys when the
    // overlay was installed (`Store::install_overlay_for_reorg`).
    let mut flat_rows_dropped = false;
    if let Some(from) = overlay_for_reconciliation
        .as_ref()
        .and_then(|overlay| overlay.flat_unjournaled_after())
        .map(flat_regeneration_frontier)
        .filter(|from| from.as_slice() < last_written.as_slice())
    {
        fkv_ctl.lower_frontier(&from)?;
        flat_rows_dropped = true;
        let mut start = from.clone();
        start.push(0);
        write_tx.delete_range(ACCOUNT_FLATKEYVALUE, &start, &[0xff])?;
        write_tx.delete_range(STORAGE_FLATKEYVALUE, &start, &[0xff])?;
        write_tx.put(MISC_VALUES, "last_written".as_bytes(), &from)?;
        last_written = from;
    }
    // Whether the flat tables are complete, so every flat write is staged and journaled.
    let flat_complete = last_written == [0xff];

    // Pivot heights (T, D) for the reconciliation commit; `None` in steady state.
    let reorg_heights = overlay_for_reconciliation
        .as_ref()
        .map(|ov| (ov.to_block(), ov.from_block()));

    // Layers at or below finality are committed without a journal entry. An entry only
    // serves a reorg that unwinds its block, and finality pruning deletes every entry at
    // or below finality on the next advance, so this one could only serve a reorg across
    // finality that arrives before that advance. Finality is not a reorg limit (see
    // `compute_reorg_ceiling` in the blockchain crate), but the limit is computed from
    // the entries present, so such a reorg is rejected as too deep in that window instead
    // of served. Layers commit ~DB_COMMIT_THRESHOLD blocks behind the head, which on a
    // finalizing chain is already final (an L2 finalizes its head every block, L1
    // finality trails the head by two or three epochs), so otherwise every entry is
    // written only to be range-deleted. The reconciliation layer of a deep reorg always
    // journals. `None` journals every layer.
    let skip_journal_upto = if is_batch || overlay_for_reconciliation.is_some() {
        None
    } else {
        journal_skip_ceiling(read_view.as_ref())
    };
    let journals_layer = |block_number: BlockNumber| {
        !is_batch && skip_journal_upto.is_none_or(|upto| block_number > upto)
    };
    // Skipped layers come first (layers are oldest-first), and a journaled layer after them
    // must see their staged writes as its pre-images, so they still feed the overlay below.
    let track_overlay = committed_layers
        .iter()
        .any(|layer| journals_layer(layer.block_number));

    // Intra-batch overlay of values already staged in THIS write batch, so each block's
    // reverse diff records the value as of the *previous* committed block's write, not
    // just the pre-batch on-disk value. `None` means an earlier block deleted the key.
    // For the common single-layer commit this stays empty and every pre-image comes
    // straight from `read_view`. Only maintained when some layer of this commit journals
    // (`track_overlay`).
    //
    // PERF: the first touch of each key does one synchronous `read_view.get(table, &key)`.
    // For large state diffs this is O(N) extra reads on the per-block critical path.
    // A follow-up could batch these via `multi_get_cf` if profiling shows it's significant.
    let mut overlay: HashMap<Vec<u8>, Option<Vec<u8>>> = HashMap::new();

    // The accounts whose flat storage rows an earlier layer of this commit put, which a
    // storage wipe in a later layer has to delete although disk does not show them yet;
    // with the keys put when the overlay is tracked, whose values a wipe journals. Only a
    // later layer reads it, so a single-layer commit records nothing.
    let record_staged_storage = committed_layers.len() > 1;
    let mut staged_storage: rustc_hash::FxHashMap<H256, Vec<Vec<u8>>> = Default::default();
    // The accounts a layer of this commit wiped: disk still shows their rows until the
    // write batch lands, so a later pre-image of one of them not staged since is absent.
    let mut wiped_in_commit: rustc_hash::FxHashSet<H256> = Default::default();

    // From before the first write, which some backends show at once, until the swap below
    // drops the committed layers from the cache, a reader may see either side of each write;
    // see `Store::bind_flat_reads`.
    let _committing = commits.begin(root);
    let mut result = Ok(());
    'layers: for layer in &committed_layers {
        // Reverse-diff accumulators for this block's journal entry, one per CF. Each entry
        // stores the on-disk key as-is (storage CFs carry their nibble-encoded account-hash
        // prefix), so a future rollback applies diffs directly without interpretation. For
        // the legacy batch-store path (`is_batch == true`) and for layers at or below
        // `skip_journal_upto` no journal entry is written. Every other per-block commit
        // journals — including full sync through the unified pipeline, whose
        // interrupted-batch recovery at startup relies on the newest entry naming the
        // block whose state is on disk.
        let journal_layer = journals_layer(layer.block_number);
        let mut journal_account_trie: FlatDiff = Vec::new();
        let mut journal_storage_trie: FlatDiff = Vec::new();
        let mut journal_account_flat: FlatDiff = Vec::new();
        let mut journal_storage_flat: FlatDiff = Vec::new();

        // The reconciliation commit is single-layer at `T`; fold the overlay bridge entries
        // into that layer's writes so they land in T's journal entry. `extra` is empty in
        // steady state (no overlay) and for any non-T layer.
        // With the bottom-layer-only rule above, a commit made while the overlay
        // is installed always contains exactly this one (bottom) layer, so it is
        // the reconciliation layer by construction. Matching by block number
        // (`layer.block_number == to_block`) would be fragile: root-preserving
        // blocks create no layer (L2 empty blocks), so the bottom layer can sit
        // above `to_block` and the bridge entries would be neither written nor
        // journaled before the overlay is cleared.
        let is_reconciliation_layer = overlay_for_reconciliation.is_some();
        // A bridge entry for a flat storage row of an account this layer wipes would put
        // back a slot of the pivot's storage that the wipe dropped.
        let extra_kept: Vec<(Vec<u8>, Vec<u8>)>;
        let extra: &[(Vec<u8>, Vec<u8>)] = if !is_reconciliation_layer {
            &[]
        } else if layer.storage_wipes.is_empty() {
            &extra_writes
        } else {
            extra_kept = extra_writes
                .iter()
                .filter(|(key, _)| {
                    storage_leaf_account(key)
                        .is_none_or(|account| !layer.storage_wipes.contains(&account))
                })
                .cloned()
                .collect();
            &extra_kept
        };

        // Pre-images for the reconciliation layer must be taken at the pivot, not at the
        // old chain's edge `D`. `T`'s journal entry has to reverse disk back to the pivot
        // state, but this batch is built while disk still holds `D`, so `read_view` yields
        // `D`'s values for every key the old chain rewrote in `[T, D]`. The overlay *is*
        // the pivot-vs-`D` difference, so it wins over `read_view` for any key it carries.
        // `None` in the overlay means "absent at the pivot", which is exactly the journal's
        // "delete on rollback" entry.
        let pivot_overlay = overlay_for_reconciliation.as_ref();

        // The key past which this layer's flat diffs are incomplete: past the generator's
        // frontier, which this commit neither writes nor journals, and from the first account
        // whose flat storage rows a wipe below deletes.
        let mut unjournaled_after: Option<Vec<u8>> = (!flat_complete).then(|| last_written.clone());

        // Storage wipes: the layer reads every slot of a wiped account it does not write as
        // absent (see `storage_wipe_marker`), so the account's flat rows from before it go,
        // in one range delete staged ahead of the layer's own writes, which land after it.
        // The deleted rows are not journaled: that would cost as much as the account has
        // slots. The journal entry records instead that flat rows from the account's key on
        // may have changed without a reverse diff, and a rollback across it has them
        // regenerated from the trie. Within this commit, the account's rows staged by earlier
        // layers enter the overlay as deleted, and pre-images of its other rows read as absent
        // (`wiped_in_commit`).
        for account in &layer.storage_wipes {
            let (start, end) = storage_flat_range(account);
            let mut rows = match read_view.prefix_iterator(STORAGE_FLATKEYVALUE, &start) {
                Ok(rows) => rows,
                Err(e) => {
                    result = Err(e);
                    break 'layers;
                }
            };
            let on_disk = match rows.next() {
                Some(Ok((key, _))) => key.as_ref() < end.as_slice(),
                Some(Err(e)) => {
                    result = Err(e);
                    break 'layers;
                }
                None => false,
            };
            drop(rows);
            let staged = staged_storage.remove(account);
            if on_disk || staged.is_some() {
                result = write_tx.delete_range(STORAGE_FLATKEYVALUE, &start, &end);
                if result.is_err() {
                    break 'layers;
                }
                flat_rows_dropped = true;
            }
            // In the reconciliation layer the wipe also drops the pivot's rows the bridge
            // would have written, which disk need not show: an old branch that cleared every
            // slot left none there. Their values are not journaled either.
            if on_disk || staged.is_some() || is_reconciliation_layer {
                let from = account_leaf_key(account).to_vec();
                if unjournaled_after.as_ref().is_none_or(|after| from < *after) {
                    unjournaled_after = Some(from);
                }
            }
            if track_overlay {
                for key in staged.into_iter().flatten() {
                    overlay.insert(key, None);
                }
            }
            wiped_in_commit.insert(*account);
        }

        // Batch-prefetch all on-disk pre-images for this journaled layer via sorted `multi_get`
        // (enabling RocksDB `batched_multi_get_cf_opt` + `sorted_input` + `io_uring` `async_io`)
        // instead of O(N) synchronous QD1 `read_view.get` calls.
        let mut prefetched_preimages: [rustc_hash::FxHashMap<&[u8], Option<Vec<u8>>>; 4] =
            Default::default();
        if journal_layer {
            let mut batch_keys: [Vec<&[u8]>; 4] = Default::default();
            for (key, _) in layer.nodes.iter().chain(extra.iter()) {
                let (is_leaf, is_account) = classify_trie_key(key.len());
                if is_leaf && key.as_slice() > last_written.as_slice() {
                    continue;
                }
                if overlay.contains_key(key)
                    || storage_leaf_account(key)
                        .is_some_and(|account| wiped_in_commit.contains(&account))
                    || pivot_overlay
                        .and_then(|ov| ov.lookup(OverlayCf::classify_by_key_length(key.len()), key))
                        .is_some()
                {
                    continue;
                }
                let cf_idx = match (is_leaf, is_account) {
                    (false, true) => 0,
                    (false, false) => 1,
                    (true, true) => 2,
                    (true, false) => 3,
                };
                batch_keys[cf_idx].push(key.as_slice());
            }
            let tables: [&'static str; 4] = [
                ACCOUNT_TRIE_NODES,
                STORAGE_TRIE_NODES,
                ACCOUNT_FLATKEYVALUE,
                STORAGE_FLATKEYVALUE,
            ];
            const JOURNAL_PREFETCH_CHUNK: usize = 512;
            for (cf_idx, keys) in batch_keys.iter_mut().enumerate() {
                if keys.is_empty() {
                    continue;
                }
                keys.sort_unstable();
                keys.dedup();
                let map = &mut prefetched_preimages[cf_idx];
                map.reserve(keys.len());
                for chunk in keys.chunks(JOURNAL_PREFETCH_CHUNK) {
                    let values = read_view.multi_get(tables[cf_idx], chunk);
                    for (&k, v) in chunk.iter().zip(values) {
                        match v {
                            Ok(val) => {
                                map.insert(k, val);
                            }
                            Err(e) => {
                                result = Err(e);
                                break 'layers;
                            }
                        }
                    }
                }
            }
        }

        for (key, value) in layer.nodes.iter().chain(extra.iter()) {
            let (is_leaf, is_account) = classify_trie_key(key.len());

            // Keys past the flat-KV generator's frontier aren't written to disk yet, so
            // they must not be journaled either (a `Some(None)` entry recorded here
            // would cause a rollback to delete a key that was never put). The `continue`
            // jumps over both the write and the journal push below.
            if is_leaf && key.as_slice() > last_written.as_slice() {
                continue;
            }
            let (table, cf_idx) = match (is_leaf, is_account) {
                (false, true) => (&ACCOUNT_TRIE_NODES, 0usize),
                (false, false) => (&STORAGE_TRIE_NODES, 1usize),
                (true, true) => (&ACCOUNT_FLATKEYVALUE, 2usize),
                (true, false) => (&STORAGE_FLATKEYVALUE, 3usize),
            };

            // Pre-image: the intra-batch overlay wins over the pivot overlay, which wins
            // over disk, so multi-layer commits record each block's true pre-state and the
            // reconciliation layer records the pivot's. Skipped for layers that don't journal.
            let prev_value = if journal_layer {
                match overlay.get(key) {
                    Some(v) => Some(v.clone()),
                    // A row of an account a layer of this commit wiped, not staged since.
                    None if storage_leaf_account(key)
                        .is_some_and(|account| wiped_in_commit.contains(&account)) =>
                    {
                        Some(None)
                    }
                    None => match pivot_overlay
                        .and_then(|ov| ov.lookup(OverlayCf::classify_by_key_length(key.len()), key))
                    {
                        Some(v) => Some(v),
                        None => match prefetched_preimages[cf_idx].remove(key.as_slice()) {
                            Some(v) => Some(v),
                            None => match read_view.get(table, key) {
                                Ok(v) => Some(v),
                                Err(e) => {
                                    result = Err(e);
                                    break 'layers;
                                }
                            },
                        },
                    },
                }
            } else {
                None
            };

            let new_value = if value.is_empty() {
                result = write_tx.delete(table, key);
                None
            } else {
                result = write_tx.put(table, key, value);
                track_overlay.then(|| value.clone())
            };
            if result.is_err() {
                break 'layers;
            }
            #[cfg(test)]
            commit_wrote_a_key();
            if record_staged_storage
                && !value.is_empty()
                && let Some(account) = storage_leaf_account(key)
            {
                let keys = staged_storage.entry(account).or_default();
                if track_overlay {
                    keys.push(key.clone());
                }
            }

            // Record the reverse-diff entry after the put/delete is staged, so a write
            // error doesn't accumulate state we won't persist.
            if let Some(prev) = prev_value {
                let bucket = match (is_leaf, is_account) {
                    (false, true) => &mut journal_account_trie,
                    (false, false) => &mut journal_storage_trie,
                    (true, true) => &mut journal_account_flat,
                    (true, false) => &mut journal_storage_flat,
                };
                bucket.push((key.clone(), prev));
            }
            // Advance the overlay so a later block in this same commit sees this
            // block's write as its pre-image.
            if track_overlay {
                overlay.insert(key.clone(), new_value);
            }
        }

        // Reconciliation: BEFORE writing this block's journal entry, wipe the
        // obsolete OLD-chain entries in `[T, D]` so the new T entry (below) isn't clobbered
        // by the range delete. Fires only for the single reconciliation layer at height T.
        // T = `overlay.to_block()`, D = `overlay.from_block()`.
        if !is_batch && let Some((t, d)) = reorg_heights {
            debug_assert_eq!(
                layer.block_number, t,
                "first new-chain commit must be at the pivot's T height (overlay.to_block)"
            );
            // Only reconcile when this committed layer is exactly the pivot height `t`.
            // The `delete_range` wipes the OLD-chain journal entries `[t, d]`; if the layer
            // is not at `t` the range delete would drop new-chain entries that belong in
            // `[t, d]` and leave gaps that break later reorg recovery. The debug_assert
            // catches this loudly in tests; in release we skip (and log) rather than corrupt
            // STATE_HISTORY.
            if layer.block_number == t {
                let start = t.to_be_bytes();
                let end = d.saturating_add(1).to_be_bytes();
                result = write_tx.delete_range(STATE_HISTORY, &start, &end);
                if result.is_err() {
                    break 'layers;
                }
            } else {
                error!(
                    block_number = layer.block_number,
                    t,
                    d,
                    "deep-reorg reconciliation skipped: committed layer not at pivot height; skipping STATE_HISTORY delete_range to avoid history gaps"
                );
            }
        }

        // Stage this block's journal entry into the same write batch as the trie/flat-KV
        // overwrites. `put` is buffered until `commit`, so all CFs and every block's entry
        // land atomically (or none do on commit failure). Each entry is keyed and identified
        // by its own COMMITTED block, not the in-flight block whose insertion triggered this
        // commit (that block commits later, one cadence behind).
        if journal_layer {
            let entry = JournalEntry {
                block_hash: layer.block_hash,
                parent_state_root: layer.parent_state_root,
                account_trie_diff: journal_account_trie,
                storage_trie_diff: journal_storage_trie,
                account_flat_diff: journal_account_flat,
                storage_flat_diff: journal_storage_flat,
                flat_unjournaled_after: unjournaled_after,
            };
            result = write_tx.put(
                STATE_HISTORY,
                &layer.block_number.to_be_bytes(),
                &entry.encode(),
            );
            if result.is_err() {
                break 'layers;
            }
        }
    }

    if result.is_ok() {
        result = write_tx.commit();
    }
    // Rows past a lowered frontier, or of a wiped account, are gone now: a fast-path read
    // that trusted them, whenever it loaded the epoch, sees it move (see
    // `FlatKeyValueControl::epoch`).
    if flat_rows_dropped {
        fkv_ctl.bump_epoch();
    }
    // Resumed whatever the result: an error leaves the generator paused only until here,
    // and an early return above resumes it as the guard drops.
    drop(paused_generator);
    result?;

    // Reconciliation succeeded: drop the overlay from the cache. Subsequent
    // commits revert to the normal one-block path.
    if overlay_for_reconciliation.is_some() {
        trie_mut.clear_overlay();
    }

    // Phase 3: update diff layers with the removal of bottom layer.
    //
    // SAFETY: `install_overlay_for_reorg` rendezvous-pings this worker before
    // swapping `trie_cache`, so no concurrent RCU can race the write-back here.
    // See the Ping comment in `install_overlay_for_reorg`.
    *trie_cache.write().map_err(|_| StoreError::LockError)? = Arc::new(trie_mut);
    Ok(())
}

/// Highest block number whose layer [`commit_to_disk`] may commit without a journal
/// entry, or `None` to journal every layer.
///
/// A layer is skipped only when its block is at or below finality, at or below the head,
/// and the journal is empty. Together these leave `STATE_HISTORY` in a state it already
/// reaches without skipping (layers committed, then pruned by the next finality advance),
/// so no reader of the journal sees anything new:
/// - Finality: pruning deletes every entry at or below finality on the next advance, so
///   the entry could only serve a reorg across finality that arrives before that advance.
///   Finality is not a reorg limit (`compute_reorg_ceiling` trusts the CL's fork choice,
///   and the engine API tests reorg across it), but the limit is computed from the entries
///   present, so such a reorg is rejected as too deep in that window instead of served:
///   up to an epoch on L1, one block on L2.
/// - Head: interrupted-batch recovery adopts the newest entry only when it is above the
///   head, so it never needs a skipped one. Finality is normally at or below the head,
///   but a head rewound without a finality update (an L2 revert, a restart clamping the
///   head to the flushed blocks) can leave it above.
/// - Empty journal: a surviving entry below a skipped layer would hold pre-images against
///   a state the disk has moved past, and would no longer be the newest entry naming the
///   block whose state is on disk. Skipping resumes once finality pruning has cleared it.
///
/// A failed or malformed read journals, the conservative choice.
fn journal_skip_ceiling(read_view: &dyn StorageReadView) -> Option<BlockNumber> {
    let read_number = |index| {
        read_view
            .get(CHAIN_DATA, &chain_data_key(index))
            .ok()
            .flatten()
            .and_then(|bytes| <[u8; 8]>::try_from(bytes.as_slice()).ok())
            .map(BlockNumber::from_le_bytes)
    };
    let finalized = read_number(ChainDataIndex::FinalizedBlockNumber)?;
    let head = read_number(ChainDataIndex::LatestBlockNumber)?;
    match read_view.first_key(STATE_HISTORY) {
        Ok(None) => Some(finalized.min(head)),
        _ => None,
    }
}

// NOTE: we don't receive `Store` here to avoid cyclic dependencies
// with the other end of `control_rx`
fn flatkeyvalue_generator(
    backend: &Arc<dyn StorageBackend>,
    last_computed_fkv: &RwLock<Vec<u8>>,
    fkv_complete: &std::sync::atomic::AtomicBool,
    control_rx: &std::sync::mpsc::Receiver<FKVGeneratorControlMessage>,
) -> Result<(), StoreError> {
    let initial_last_written = backend
        .begin_read()?
        .get(MISC_VALUES, "last_written".as_bytes())?
        .unwrap_or_default();
    if initial_last_written == [0xff] {
        // FKV was already generated
        debug!("FlatKeyValue already generated. Skipping.");
        return Ok(());
    }
    info!("Generation of FlatKeyValue started.");
    if initial_last_written.is_empty() {
        // First time generating the FKV. Remove all FKV entries just in case
        backend.clear_table(ACCOUNT_FLATKEYVALUE)?;
        backend.clear_table(STORAGE_FLATKEYVALUE)?;
    }

    loop {
        // Acquire a fresh read view per iteration so updates performed while the
        // generator is paused are visible after a Continue signal.
        let read_tx = backend.begin_read()?;
        // A missing root row means there is no state to generate from yet, not an empty one.
        let root = read_tx
            .get(ACCOUNT_TRIE_NODES, &[])?
            .ok_or(StoreError::MissingLatestBlockNumber)?;
        let state_root = root_of_row(Some(&root))?;

        let last_written = read_tx
            .get(MISC_VALUES, "last_written".as_bytes())?
            .unwrap_or_default();
        let last_written_account = last_written
            .get(0..64)
            .map(|v| Nibbles::from_hex(v.to_vec()))
            .unwrap_or_default();
        let mut last_written_storage = last_written
            .get(66..130)
            .map(|v| Nibbles::from_hex(v.to_vec()))
            .unwrap_or_default();

        debug!("Starting FlatKeyValue loop pivot={last_written:?} SR={state_root:x}");

        let mut ctr = 0;
        let mut write_txn = backend.begin_write()?;
        let mut iter = Trie::open(
            Box::new(BackendTrieDB::new_for_accounts_with_view(
                backend.clone(),
                read_tx.clone(),
                last_written.clone(),
            )?),
            state_root,
        )
        .into_iter();
        if last_written_account > Nibbles::default() {
            iter.advance(last_written_account.to_bytes())?;
        }
        let res = iter.try_for_each(|(path, node)| -> Result<(), StoreError> {
            let Node::Leaf(node) = node else {
                return Ok(());
            };
            let account_state = AccountState::decode(&node.value)?;
            let account_hash = H256::from_slice(&path.to_bytes());
            write_txn.put(MISC_VALUES, "last_written".as_bytes(), path.as_ref())?;
            write_txn.put(ACCOUNT_FLATKEYVALUE, path.as_ref(), &node.value)?;
            ctr += 1;
            if ctr > 10_000 {
                write_txn.commit()?;
                write_txn = backend.begin_write()?;
                *last_computed_fkv
                    .write()
                    .map_err(|_| StoreError::LockError)? = path.as_ref().to_vec();
                ctr = 0;
            }

            let mut iter_inner = Trie::open(
                Box::new(BackendTrieDB::new_for_account_storage_with_view(
                    backend.clone(),
                    read_tx.clone(),
                    account_hash,
                    path.as_ref().to_vec(),
                )?),
                account_state.storage_root,
            )
            .into_iter();
            // The storage cursor belongs to the account the frontier stopped in. If a commit
            // removed that account since, the iterator resumed at the next one, whose
            // storage starts from its first slot.
            if last_written_storage > Nibbles::default() {
                if path.as_ref().get(..64) == last_written.get(..64) {
                    iter_inner.advance(last_written_storage.to_bytes())?;
                }
                last_written_storage = Nibbles::default();
            }
            iter_inner.try_for_each(|(path, node)| -> Result<(), StoreError> {
                let Node::Leaf(node) = node else {
                    return Ok(());
                };
                let key = apply_prefix(Some(account_hash), path);
                write_txn.put(MISC_VALUES, "last_written".as_bytes(), key.as_ref())?;
                write_txn.put(STORAGE_FLATKEYVALUE, key.as_ref(), &node.value)?;
                ctr += 1;
                if ctr > 10_000 {
                    write_txn.commit()?;
                    write_txn = backend.begin_write()?;
                    *last_computed_fkv
                        .write()
                        .map_err(|_| StoreError::LockError)? = key.into_vec();
                    ctr = 0;
                }
                fkv_check_for_stop_msg(control_rx)?;
                Ok(())
            })?;
            fkv_check_for_stop_msg(control_rx)?;
            Ok(())
        });
        match res {
            Err(StoreError::PivotChanged) => {
                // Parked: the batch in progress is dropped uncommitted when this iteration
                // ends, and the next one starts from the frontier on disk with a fresh view.
                let resumed = loop {
                    match control_rx.recv() {
                        Ok(FKVGeneratorControlMessage::Continue) => break Ok(()),
                        Ok(FKVGeneratorControlMessage::Stop(parked)) => {
                            let _ = parked.send(());
                        }
                        Err(err) => break Err(err),
                    }
                };
                match resumed {
                    Ok(()) => {}
                    // If the channel was closed, we stop generation prematurely
                    Err(std::sync::mpsc::RecvError) => {
                        info!("Store closed, stopping FlatKeyValue generation.");
                        return Ok(());
                    }
                }
            }
            Err(err) => return Err(err),
            Ok(()) => {
                write_txn.put(MISC_VALUES, "last_written".as_bytes(), &[0xff])?;
                write_txn.commit()?;
                *last_computed_fkv
                    .write()
                    .map_err(|_| StoreError::LockError)? = vec![0xff; 131];
                fkv_complete.store(true, Ordering::Release);
                info!("FlatKeyValue generation finished.");
                return Ok(());
            }
        };
    }
}

fn fkv_check_for_stop_msg(
    control_rx: &std::sync::mpsc::Receiver<FKVGeneratorControlMessage>,
) -> Result<(), StoreError> {
    match control_rx.try_recv() {
        Ok(FKVGeneratorControlMessage::Stop(parked)) => {
            // Everything this generator committed is on disk, and the batch in progress is
            // dropped uncommitted once the caller sees `PivotChanged`.
            let _ = parked.send(());
            return Err(StoreError::PivotChanged);
        }
        Err(TryRecvError::Disconnected) => {
            return Err(StoreError::PivotChanged);
        }
        // A request to start generating, from `Store::generate_flatkeyvalue`, while it runs.
        Ok(FKVGeneratorControlMessage::Continue) => {}
        Err(TryRecvError::Empty) => {}
    }
    Ok(())
}

fn state_trie_locked_backend(
    backend: &dyn StorageBackend,
    last_written: Vec<u8>,
) -> Result<BackendTrieDBLocked, StoreError> {
    // No address prefix for state trie
    BackendTrieDBLocked::new(backend, last_written)
}

pub struct AccountProof {
    pub proof: Vec<NodeRLP>,
    /// `None` when the account is absent from the state trie.
    pub account: Option<AccountState>,
    pub storage_proof: Vec<StorageSlotProof>,
}

pub struct StorageSlotProof {
    pub proof: Vec<NodeRLP>,
    pub key: H256,
    pub value: U256,
}

pub struct AncestorIterator {
    store: Store,
    next_hash: BlockHash,
}

impl Iterator for AncestorIterator {
    type Item = Result<(BlockHash, BlockHeader), StoreError>;

    fn next(&mut self) -> Option<Self::Item> {
        let next_hash = self.next_hash;
        // Buffer-aware: a not-yet-flushed ancestor (e.g. on a side branch during
        // a reorg) must be visible here, or a BLOCKHASH opcode resolving through
        // this walk would wrongly reject a valid block.
        match self.store.get_block_header_by_hash(next_hash) {
            Ok(Some(header)) => {
                let ret_hash = self.next_hash;
                self.next_hash = header.parent_hash;
                Some(Ok((ret_hash, header)))
            }
            Ok(None) => None,
            Err(e) => Some(Err(e)),
        }
    }
}

pub fn hash_address(address: &Address) -> Vec<u8> {
    keccak_hash(address.to_fixed_bytes()).to_vec()
}

fn hash_address_fixed(address: &Address) -> H256 {
    keccak(address.to_fixed_bytes())
}

pub fn hash_key(key: &H256) -> Vec<u8> {
    keccak_hash(key.to_fixed_bytes()).to_vec()
}

pub fn hash_key_fixed(key: &H256) -> [u8; 32] {
    keccak_hash(key.to_fixed_bytes())
}

fn chain_data_key(index: ChainDataIndex) -> Vec<u8> {
    (index as u8).encode_to_vec()
}

/// Decodes a block number stored as little-endian bytes.
fn decode_block_number(bytes: Vec<u8>) -> Result<BlockNumber, StoreError> {
    let array: [u8; 8] = bytes
        .try_into()
        .map_err(|_| StoreError::Custom("Invalid BlockNumber bytes".to_string()))?;
    Ok(BlockNumber::from_le_bytes(array))
}

fn snap_state_key(index: SnapStateIndex) -> Vec<u8> {
    (index as u8).encode_to_vec()
}

/// Builds a fixed-width RECEIPTS key: block_hash (32B) || index (8B BE).
pub fn receipt_key(block_hash: &BlockHash, index: u64) -> Vec<u8> {
    let mut key = Vec::with_capacity(40);
    key.extend_from_slice(block_hash.as_bytes());
    key.extend_from_slice(&index.to_be_bytes());
    key
}

pub fn encode_code(code: &Code) -> Vec<u8> {
    let jumpdests = code.jumpdests();
    let mut buf = Vec::with_capacity(6 + code.len() + jumpdests.len());
    code.code().encode(&mut buf);
    jumpdests.encode(&mut buf);
    buf
}

/// Decodes the JUMPDEST bitmap stored after the bytecode in an [`ACCOUNT_CODES`] value.
///
/// Values written before the bitmap representation hold an RLP *list* of `u32` offsets
/// there instead. The RLP item header distinguishes a list from a byte string, so both
/// forms are readable: for the older one the bitmap is rebuilt from the bytecode, which
/// is cheaper than decoding the list.
/// Decodes the stored jump-destination bitmap. The bool is `true` when the value
/// was in the legacy RLP-list-of-`u32` format and had to be recomputed from
/// `code` — the caller uses it to self-heal the row to the bitmap format so the
/// recompute is paid at most once per entry rather than on every cold read.
fn decode_jumpdests(code: &[u8], encoded: &[u8]) -> Result<(Arc<[u8]>, bool), StoreError> {
    let (is_list, payload, _) = decode_rlp_item(encoded)?;
    if is_list {
        return Ok((Code::compute_jumpdests(code), true));
    }
    Ok((Arc::from(payload), false))
}

#[derive(Debug, Default, Clone)]
struct LatestBlockHeaderCache {
    current: Arc<Mutex<Arc<BlockHeader>>>,
}

impl LatestBlockHeaderCache {
    pub fn get(&self) -> Arc<BlockHeader> {
        self.current.lock().expect("poisoned mutex").clone()
    }

    pub fn update(&self, header: BlockHeader) {
        let new = Arc::new(header);
        *self.current.lock().expect("poisoned mutex") = new;
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StoreMetadata {
    pub schema_version: u64,
}

impl StoreMetadata {
    pub fn new(schema_version: u64) -> Self {
        Self { schema_version }
    }
}

/// Reads the schema version from the metadata file, if it exists.
///
/// Returns `Some(version)` when metadata.json is present and valid,
/// or `None` when the file does not exist.
fn read_store_schema_version(path: &Path) -> Result<Option<u64>, StoreError> {
    let metadata_path = path.join(STORE_METADATA_FILENAME);
    if !metadata_path.exists() {
        return Ok(None);
    }
    if !metadata_path.is_file() {
        return Err(StoreError::Custom(
            "store schema path exists but is not a file".to_string(),
        ));
    }
    let file_contents = std::fs::read_to_string(metadata_path)?;
    let metadata: StoreMetadata = serde_json::from_str(&file_contents)?;
    Ok(Some(metadata.schema_version))
}

fn init_metadata_file(parent_path: &Path) -> Result<(), StoreError> {
    std::fs::create_dir_all(parent_path)?;

    let metadata_path = parent_path.join(STORE_METADATA_FILENAME);
    let metadata = StoreMetadata::new(STORE_SCHEMA_VERSION);
    let serialized_metadata = serde_json::to_string_pretty(&metadata)?;
    let mut new_file = std::fs::File::create_new(metadata_path)?;
    new_file.write_all(serialized_metadata.as_bytes())?;
    Ok(())
}

/// Returns `true` if `path` contains a *legacy* database — one written before
/// the metadata file existed, so it has no `metadata.json` to identify it.
/// Detected by RocksDB's own marker files, as opposed to unrelated files that
/// merely share the datadir. Only meaningful once metadata has been confirmed
/// absent; otherwise prefer `has_valid_db`, which keys off the metadata file.
///
/// Previously the caller treated *any* non-empty directory as such a legacy
/// database, which made startup fail when unrelated files lived alongside the DB
/// — e.g. EthDocker writes the JWT secret into the datadir (issue #5680). We
/// instead look for RocksDB's marker files, so a datadir that only contains such
/// unrelated files is correctly treated as fresh.
fn dir_contains_legacy_db(path: &Path) -> Result<bool, StoreError> {
    // `CURRENT` has a fixed name and is written by every RocksDB instance, so
    // check for it directly instead of scanning a datadir that may hold many
    // unrelated files.
    if path.join("CURRENT").is_file() {
        return Ok(true);
    }
    // The manifest has a numeric suffix (`MANIFEST-<n>`), so it can only be
    // found by scanning. Restrict to plain files: a directory that happens to
    // share the name is not a database marker.
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        if entry.file_name().to_string_lossy().starts_with("MANIFEST-") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Checks whether a valid (or migratable) database exists at the given path
/// by looking for a metadata.json file with a schema version between 1 and
/// `STORE_SCHEMA_VERSION` (inclusive).
pub fn has_valid_db(path: &Path) -> bool {
    let metadata_path = path.join(STORE_METADATA_FILENAME);
    if !metadata_path.is_file() {
        return false;
    }
    let Ok(contents) = std::fs::read_to_string(&metadata_path) else {
        return false;
    };
    let Ok(metadata) = serde_json::from_str::<StoreMetadata>(&contents) else {
        return false;
    };
    metadata.schema_version >= 1 && metadata.schema_version <= STORE_SCHEMA_VERSION
}

/// Reads the chain ID from an existing database without performing a full
/// store initialization. Returns `None` if the database doesn't exist or
/// the chain config can't be read. Always returns `None` when compiled
/// without the `rocksdb` feature.
///
/// Each failure mode logs a warning so callers (and operators) can diagnose
/// why an existing database was not usable — previously every error was
/// silently swallowed by `.ok()?`.
pub fn read_chain_id_from_db(path: &Path) -> Option<u64> {
    if !has_valid_db(path) {
        return None;
    }
    #[cfg(feature = "rocksdb")]
    {
        // The cache size is irrelevant for this one-shot chain-id read (the LRU
        // is sized as a ceiling, not pre-allocated), so we use the ceiling.
        let backend = match RocksDBBackend::open(path, MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES) {
            Ok(backend) => backend,
            Err(e) => {
                warn!("Failed to open RocksDB at {path:?} to read chain ID: {e}");
                return None;
            }
        };
        let read = match backend.begin_read() {
            Ok(read) => read,
            Err(e) => {
                warn!("Failed to begin read transaction at {path:?}: {e}");
                return None;
            }
        };
        let key = chain_data_key(ChainDataIndex::ChainConfig);
        let bytes = match read.get(CHAIN_DATA, &key) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                warn!("Chain config entry not found in database at {path:?}");
                return None;
            }
            Err(e) => {
                warn!("Failed to read chain config from database at {path:?}: {e}");
                return None;
            }
        };
        // Only extract chain_id here: the stored `ChainConfig` JSON may include
        // fields whose serialization changed across releases (e.g. pre-v10 wrote
        // `terminal_total_difficulty` as a plain number, v10 expects hex string).
        // Deserializing the full struct would reject otherwise-migratable v9 data.
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ChainIdOnly {
            chain_id: u64,
        }
        match serde_json::from_slice::<ChainIdOnly>(&bytes) {
            Ok(partial) => Some(partial.chain_id),
            Err(e) => {
                warn!("Failed to deserialize chain ID from database at {path:?}: {e}");
                None
            }
        }
    }
    #[cfg(not(feature = "rocksdb"))]
    {
        let _ = path;
        None
    }
}

/// Decodes only the transaction at `index` of an RLP-encoded block body, or
/// `None` if the body has fewer transactions. The transactions before it are
/// skipped over by their RLP length prefix rather than decoded, so reading one
/// transaction does not cost decoding the whole body.
fn decode_body_transaction(
    body_rlp: &[u8],
    index: usize,
) -> Result<Option<Transaction>, RLPDecodeError> {
    let (is_list, body, _) = decode_rlp_item(body_rlp)?;
    if !is_list {
        return Err(RLPDecodeError::UnexpectedString);
    }
    let (is_list, mut transactions, _) = decode_rlp_item(body)?;
    if !is_list {
        return Err(RLPDecodeError::UnexpectedString);
    }
    for _ in 0..index {
        if transactions.is_empty() {
            return Ok(None);
        }
        (_, _, transactions) = decode_rlp_item(transactions)?;
    }
    if transactions.is_empty() {
        return Ok(None);
    }
    let (transaction, _) = Transaction::decode_unfinished(transactions)?;
    Ok(Some(transaction))
}

#[cfg(test)]
mod body_transaction_tests {
    use super::*;
    use ethrex_common::types::{EIP1559Transaction, LegacyTransaction, TxKind, Withdrawal};

    fn transactions() -> Vec<Transaction> {
        (0..6u64)
            .map(|nonce| {
                if nonce % 2 == 0 {
                    // Legacy transactions are encoded as RLP lists in a body.
                    Transaction::LegacyTransaction(LegacyTransaction {
                        nonce,
                        gas: 21_000,
                        to: TxKind::Call(Address::repeat_byte(nonce as u8)),
                        data: vec![nonce as u8; 60 * nonce as usize].into(),
                        v: U256::from(27),
                        r: U256::from(nonce + 1),
                        s: U256::from(nonce + 2),
                        ..Default::default()
                    })
                } else {
                    // Typed transactions are encoded as RLP strings in a body.
                    Transaction::EIP1559Transaction(EIP1559Transaction {
                        chain_id: 1,
                        nonce,
                        gas_limit: 21_000,
                        to: TxKind::Create,
                        data: vec![nonce as u8; 60 * nonce as usize].into(),
                        signature_r: U256::from(nonce + 1),
                        signature_s: U256::from(nonce + 2),
                        ..Default::default()
                    })
                }
            })
            .collect()
    }

    #[test]
    fn decodes_the_same_transaction_as_the_whole_body() {
        let withdrawal = Withdrawal {
            index: 1,
            validator_index: 2,
            address: Address::repeat_byte(3),
            amount: 4,
        };
        for withdrawals in [None, Some(vec![withdrawal])] {
            let body = BlockBody {
                transactions: transactions(),
                ommers: vec![],
                withdrawals,
            };
            let rlp = body.encode_to_vec();
            let decoded = BlockBody::decode(&rlp).unwrap();
            for (index, expected) in decoded.transactions.iter().enumerate() {
                let transaction = decode_body_transaction(&rlp, index).unwrap().unwrap();
                assert_eq!(transaction.encode_to_vec(), expected.encode_to_vec());
                assert_eq!(
                    transaction.hash(&NativeCrypto),
                    expected.hash(&NativeCrypto)
                );
            }
            assert!(
                decode_body_transaction(&rlp, decoded.transactions.len())
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn a_body_without_transactions_has_none() {
        let rlp = BlockBody::default().encode_to_vec();
        assert!(decode_body_transaction(&rlp, 0).unwrap().is_none());
        assert!(decode_body_transaction(&rlp, 3).unwrap().is_none());
    }

    #[tokio::test]
    async fn reads_a_stored_transaction_by_location() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let block = Block::new(
            BlockHeader {
                number: 1,
                ..Default::default()
            },
            BlockBody {
                transactions: transactions(),
                ommers: vec![],
                withdrawals: None,
            },
        );
        let hash = block.hash();
        let expected = block.body.transactions.clone();
        store.add_block(block).await.unwrap();
        for (index, transaction) in expected.iter().enumerate() {
            let stored = store
                .get_transaction_by_location(hash, index as u64)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stored.encode_to_vec(), transaction.encode_to_vec());
        }
        assert!(
            store
                .get_transaction_by_location(hash, expected.len() as u64)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .get_transaction_by_location(H256::repeat_byte(9), 0)
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[cfg(test)]
mod account_code_tests {
    use super::*;

    const JUMPDEST: u8 = 0x5b;
    const PUSH1: u8 = 0x60;

    /// `EXTCODESIZE` resolves a length through [`Store::get_code_metadata`], and
    /// execution runs on rayon workers, which are not inside a Tokio runtime. A hash
    /// with no metadata row SHALL still answer from the bytecode there rather than
    /// panicking on the backfill spawn. This test is deliberately NOT `#[tokio::test]`:
    /// the absence of a runtime is the condition under test.
    #[test]
    fn metadata_falls_back_to_the_bytecode_without_a_tokio_runtime() {
        use crate::backend::in_memory::InMemoryBackend;

        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();

        // Code present, metadata row absent: the shape of any database written before
        // ACCOUNT_CODE_METADATA existed, which no migration backfills.
        let code = jumpdest_dense_code();
        let mut tx = backend.begin_write().unwrap();
        tx.put(ACCOUNT_CODES, code.hash.as_bytes(), &encode_code(&code))
            .unwrap();
        tx.commit().unwrap();

        let metadata = store
            .get_code_metadata(code.hash)
            .expect("metadata read must not fail off-runtime");
        assert_eq!(metadata.map(|m| m.length), Some(code.len() as u64));
    }

    /// A max-size contract that is almost entirely JUMPDESTs, the shape that makes the
    /// jump-destination representation matter: as a list of offsets it is ~4x the size
    /// of the bytecode it describes.
    fn jumpdest_dense_code() -> Code {
        let mut bytecode = vec![JUMPDEST; 24576];
        bytecode[0] = 0x00;
        Code::from_bytecode_unchecked(bytecode.into(), H256::zero())
    }

    /// Encodes an `ACCOUNT_CODES` value the way it was written before the bitmap: the
    /// bytecode followed by an RLP list of `u32` JUMPDEST offsets.
    fn encode_code_legacy(code: &Code) -> Vec<u8> {
        let offsets: Vec<u32> = (0..code.len())
            .filter(|offset| code.is_valid_jumpdest(*offset))
            .map(|offset| offset as u32)
            .collect();
        let mut buf = Vec::new();
        code.code().encode(&mut buf);
        offsets.encode(&mut buf);
        buf
    }

    #[test]
    fn encoded_value_carries_one_bitmap_bit_per_code_byte() {
        let code = jumpdest_dense_code();
        let encoded = encode_code(&code);

        assert_eq!(encoded.len(), 6 + code.len() + code.len().div_ceil(8));
    }

    #[test]
    fn round_trip_preserves_the_bitmap() {
        let code = jumpdest_dense_code();
        let encoded = encode_code(&code);

        let (bytecode, jumpdests) = decode_bytes(&encoded).unwrap();
        assert_eq!(bytecode, code.code());
        let (rebuilt, was_legacy) = decode_jumpdests(bytecode, jumpdests).unwrap();
        assert_eq!(rebuilt.as_ref(), code.jumpdests());
        assert!(!was_legacy, "bitmap format must not be flagged legacy");
    }

    /// Values written before the bitmap SHALL still decode, with the bitmap rebuilt from
    /// the bytecode, so an existing database needs no rewriting.
    ///
    /// The expectation is built from the offsets the legacy value itself names, not from
    /// `Code::compute_jumpdests`, so this pins the rebuilt bitmap against the old format
    /// rather than against the implementation that produces it.
    #[test]
    fn legacy_offset_list_values_decode_to_the_same_bitmap() {
        for (bytecode, offsets) in [
            (vec![0x00, JUMPDEST, 0x00, JUMPDEST], vec![1u32, 3]),
            // The byte after PUSH1 is its immediate, so only offset 2 is a destination.
            (vec![PUSH1, JUMPDEST, JUMPDEST], vec![2u32]),
            (vec![0x00; 32], vec![]),
        ] {
            let code = Code::from_bytecode_unchecked(bytecode.clone().into(), H256::zero());
            let legacy = encode_code_legacy(&code);

            let mut expected = vec![0u8; bytecode.len().div_ceil(8)];
            for offset in &offsets {
                let index = usize::try_from(*offset).expect("offset fits usize");
                expected[index / 8] |= 1 << (index % 8);
            }
            // A jumpless contract stores no bitmap at all rather than an all-zero one.
            if offsets.is_empty() {
                expected.clear();
            }

            let (decoded_bytecode, jumpdests) = decode_bytes(&legacy).unwrap();
            assert_eq!(decoded_bytecode, code.code());
            let (rebuilt, was_legacy) = decode_jumpdests(decoded_bytecode, jumpdests).unwrap();
            assert_eq!(
                rebuilt.as_ref(),
                expected.as_slice(),
                "rebuilt bitmap disagrees with the legacy offsets for {bytecode:?}"
            );
            assert!(
                was_legacy,
                "legacy RLP-list format must be flagged for self-heal"
            );
        }
    }

    /// Re-inserting a cached hash SHALL NOT grow the accounted size, or the counter
    /// drifts up until the cache evicts entries that fit.
    #[test]
    fn repeated_inserts_do_not_inflate_the_accounted_size() {
        let code = jumpdest_dense_code();
        let mut cache = CodeCache::default();

        cache.insert(&code).unwrap();
        let after_first = cache.cache_size;
        for _ in 0..8 {
            cache.insert(&code).unwrap();
        }

        assert_eq!(cache.cache_size, after_first);
        assert_eq!(cache.entries.len(), 1);
    }

    /// The accounted size SHALL include the bytecode itself, so the cache honors its
    /// memory budget instead of holding orders of magnitude more than it accounts for.
    #[test]
    fn accounted_size_covers_the_bytecode_and_bitmap() {
        let code = jumpdest_dense_code();
        let mut cache = CodeCache::default();
        cache.insert(&code).unwrap();

        assert!(cache.cache_size >= (code.len() + code.jumpdests().len()) as u64);
    }

    /// Fixed xorshift seed, so a failure of an eviction test reproduces.
    const TEST_RNG_SEED: u64 = 0x9E37_79B9_7F4A_7C15;

    #[test]
    fn cache_evicts_down_to_its_budget() {
        let mut cache = CodeCache {
            max_size: 128 * 1024,
            rng: TEST_RNG_SEED,
            ..Default::default()
        };

        for i in 0..16u8 {
            let mut bytecode = vec![JUMPDEST; 24576];
            bytecode[0] = i;
            cache
                .insert(&Code::from_bytecode_unchecked(
                    bytecode.into(),
                    H256::from_low_u64_be(i.into()),
                ))
                .unwrap();
        }

        assert!(cache.cache_size <= cache.max_size);
        assert!(cache.entries.len() < 16);
    }

    fn numbered_code(i: u64, len: usize) -> Code {
        let mut bytecode = vec![JUMPDEST; len];
        bytecode[..8].copy_from_slice(&i.to_be_bytes());
        Code::from_bytecode_unchecked(bytecode.into(), H256::from_low_u64_be(i))
    }

    /// Blocks can read the same set of contracts in the same order again and again.
    /// Once that set outgrows the budget, the cache SHALL still serve most reads: an
    /// LRU serves none of them, because it evicts every entry just before its reuse.
    #[test]
    fn a_cyclic_scan_larger_than_the_budget_still_hits() {
        let entry_size = CodeCache::entry_size(&numbered_code(0, 4096));
        let mut cache = CodeCache {
            max_size: 400 * entry_size,
            rng: TEST_RNG_SEED,
            ..Default::default()
        };
        // 500 contracts against room for 400: the set is 1.25x the budget.
        let codes: Vec<Code> = (0..500).map(|i| numbered_code(i, 4096)).collect();

        let (mut hits, mut reads) = (0u64, 0u64);
        for round in 0..20 {
            for code in &codes {
                let cached = cache.get(&code.hash).unwrap();
                if round >= 5 {
                    reads += 1;
                    hits += u64::from(cached.is_some());
                }
                if cached.is_none() {
                    cache.insert(code).unwrap();
                }
            }
        }

        assert!(cache.cache_size <= cache.max_size);
        assert!(
            hits * 2 > reads,
            "only {hits} of {reads} reads hit once the scan outgrew the budget"
        );
    }

    /// The entry being inserted SHALL stay cached, since its caller reads it next.
    #[test]
    fn eviction_keeps_the_entry_being_inserted() {
        let entry_size = CodeCache::entry_size(&numbered_code(0, 4096));
        let mut cache = CodeCache {
            max_size: 2 * entry_size,
            rng: TEST_RNG_SEED,
            ..Default::default()
        };
        for i in 0..64 {
            let code = numbered_code(i, 4096);
            cache.insert(&code).unwrap();
            assert!(cache.get(&code.hash).unwrap().is_some());
            assert!(cache.cache_size <= cache.max_size);
        }
    }

    /// An entry larger than the whole budget SHALL NOT be cached, so the cache never
    /// holds more than its budget, and the entries already cached SHALL stay.
    #[test]
    fn an_entry_larger_than_the_budget_is_not_cached() {
        let small = numbered_code(0, 1024);
        let mut cache = CodeCache {
            max_size: 4 * CodeCache::entry_size(&small),
            rng: TEST_RNG_SEED,
            ..Default::default()
        };
        cache.insert(&small).unwrap();

        let large = numbered_code(1, 8192);
        assert!(CodeCache::entry_size(&large) > cache.max_size);
        cache.insert(&large).unwrap();

        assert!(!cache.contains(&large.hash));
        assert!(cache.contains(&small.hash));
        assert_eq!(cache.cache_size, CodeCache::entry_size(&small));
    }

    /// Formatting the cache SHALL NOT print the cached code: `Store` derives `Debug`, and
    /// the cache can hold its whole budget of bytecode.
    #[test]
    fn debug_output_leaves_out_the_cached_code() {
        let mut cache = CodeCache::default();
        cache.insert(&numbered_code(7, 4096)).unwrap();
        let printed = format!("{cache:?}");
        assert!(printed.len() < 200, "{printed}");
    }

    /// Small contracts SHALL be charged what an entry costs besides their bytes, so a cache
    /// full of them stays within its budget instead of holding nearly twice it.
    #[test]
    fn small_contracts_are_charged_their_entry_overhead() {
        let mut cache = CodeCache {
            max_size: 160 * 1024,
            rng: TEST_RNG_SEED,
            ..Default::default()
        };
        let mut charged = 0;
        for i in 0..4096u64 {
            let mut bytecode = vec![JUMPDEST; 32];
            bytecode[..8].copy_from_slice(&i.to_be_bytes());
            let code = Code::from_bytecode_unchecked(bytecode.into(), H256::from_low_u64_be(i));
            charged = code.size() as u64 + CODE_CACHE_ENTRY_OVERHEAD;
            cache.insert(&code).unwrap();
        }

        assert!(cache.cache_size <= cache.max_size);
        assert_eq!(cache.entries.len() as u64, cache.max_size / charged);
    }

    /// The default budget SHALL be the one the cache actually enforces, so a change to
    /// the constant cannot silently leave the cache unbounded.
    #[test]
    fn default_cache_uses_the_configured_budget() {
        assert_eq!(CodeCache::default().max_size, CODE_CACHE_MAX_SIZE);
    }

    /// A store opened with an explicit code cache size SHALL enforce it, and one opened
    /// without SHALL keep the default budget.
    #[test]
    fn store_uses_the_configured_code_cache_budget() {
        let config = StoreConfig {
            code_cache_size: Some(300 * 1024 * 1024),
            ..StoreConfig::with_rocksdb_block_cache_size(MIN_ROCKSDB_BLOCK_CACHE_SIZE_BYTES)
        };
        let store = Store::new_with_config("", EngineType::InMemory, config).unwrap();
        assert_eq!(store.code_cache_budget_bytes(), 300 * 1024 * 1024);

        let config = StoreConfig::with_rocksdb_block_cache_size(MIN_ROCKSDB_BLOCK_CACHE_SIZE_BYTES);
        let store = Store::new_with_config("", EngineType::InMemory, config).unwrap();
        assert_eq!(store.code_cache_budget_bytes(), CODE_CACHE_MAX_SIZE);
    }
}

#[cfg(test)]
mod state_history_tests {
    use super::*;
    use crate::api::tables::STATE_HISTORY;
    use crate::backend::in_memory::InMemoryBackend;
    use crate::journal::JournalEntry;
    use ethrex_common::types::{BlockBody, BlockHeader};
    use ethrex_trie::Nibbles;
    use std::time::{Duration, Instant};

    fn make_block(number: BlockNumber, parent_hash: H256, state_root: H256) -> Block {
        let header = BlockHeader {
            number,
            parent_hash,
            state_root,
            ..Default::default()
        };
        Block::new(header, BlockBody::default())
    }

    /// Polls `STATE_HISTORY` for an entry at the given block number, up to `timeout`.
    /// The trie worker commits to disk asynchronously after `store_block_updates`
    /// returns, so a small wait window is required.
    fn await_journal_entry(
        backend: &Arc<dyn StorageBackend>,
        block_number: BlockNumber,
        timeout: Duration,
    ) -> Option<Vec<u8>> {
        let key = block_number.to_be_bytes();
        let deadline = Instant::now() + timeout;
        loop {
            let read = backend.begin_read().ok()?;
            if let Ok(Some(v)) = read.get(STATE_HISTORY, &key) {
                return Some(v);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Asserts no STATE_HISTORY entry materializes for `block_number` within the
    /// given window. Polls repeatedly; if an entry appears at any poll, fails
    /// loudly. Absence at every poll over the full window counts as verified.
    /// More robust than a single fixed sleep under CI load.
    fn assert_no_journal_entry(backend: &Arc<dyn StorageBackend>, block_number: BlockNumber) {
        let window = Duration::from_millis(500);
        let key = block_number.to_be_bytes();
        let deadline = Instant::now() + window;
        loop {
            let read = backend.begin_read().expect("read view");
            let v = read.get(STATE_HISTORY, &key).expect("get");
            assert!(
                v.is_none(),
                "expected no STATE_HISTORY entry for block {block_number}, got {v:?}"
            );
            if Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Live commits gate on the canonical safe-commit root cell (see `get_commitable`),
    /// which only advances via forkchoice. We simulate that by calling
    /// `set_safe_commit_root` to the parent block's state root before storing the next
    /// block: storing block N+1 then commits block N's layer to disk, producing one
    /// journal entry per committed block. We verify entries for block 1 and block 2.
    #[test]
    fn journal_entry_written_per_block_in_regular_mode() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();

        let state_root_1 = H256::repeat_byte(0x11);
        let block1 = make_block(1, H256::zero(), state_root_1);
        let block1_hash = block1.hash();
        store
            .store_block_updates(UpdateBatch {
                account_updates: vec![(Nibbles::from_raw(&[0x00, 0x01], false), vec![0xab, 0xcd])],
                storage_updates: vec![],
                blocks: vec![block1],
                receipts: vec![],
                code_updates: vec![],
                commit_depth: None,
                wait_for_flush: false,
            })
            .unwrap();

        // Advance the safe-commit root to block 1's state root, then store block 2:
        // the canonical gate now finds block 1's layer committable and flushes it.
        store.set_safe_commit_root(state_root_1).unwrap();
        let state_root_2 = H256::repeat_byte(0x22);
        let block2 = make_block(2, block1_hash, state_root_2);
        let block2_hash = block2.hash();
        store
            .store_block_updates(UpdateBatch {
                account_updates: vec![(Nibbles::from_raw(&[0x00, 0x02], false), vec![0xef, 0x11])],
                storage_updates: vec![],
                blocks: vec![block2],
                receipts: vec![],
                code_updates: vec![],
                commit_depth: None,
                wait_for_flush: false,
            })
            .unwrap();

        let bytes = await_journal_entry(&backend, 1, Duration::from_secs(2))
            .expect("STATE_HISTORY entry for block 1 should appear after block 2 commits it");
        let entry = JournalEntry::decode(&bytes).unwrap();
        assert_eq!(entry.block_hash, block1_hash);
        assert_eq!(entry.parent_state_root, H256::zero());
        assert!(!entry.account_trie_diff.is_empty());
        let (path, prev) = &entry.account_trie_diff[0];
        assert_eq!(prev, &None, "first-time write means previous value is None");
        assert!(path.len() < 65);

        // Advance the safe-commit root to block 2's state root, then store block 3:
        // block 2's layer is now committable.
        store.set_safe_commit_root(state_root_2).unwrap();
        let state_root_3 = H256::repeat_byte(0x33);
        let block3 = make_block(3, block2_hash, state_root_3);
        store
            .store_block_updates(UpdateBatch {
                account_updates: vec![(Nibbles::from_raw(&[0x00, 0x03], false), vec![0x77])],
                storage_updates: vec![],
                blocks: vec![block3],
                receipts: vec![],
                code_updates: vec![],
                commit_depth: None,
                wait_for_flush: false,
            })
            .unwrap();

        let bytes = await_journal_entry(&backend, 2, Duration::from_secs(2))
            .expect("STATE_HISTORY entry for block 2 should appear after block 3 commits it");
        let entry = JournalEntry::decode(&bytes).unwrap();
        assert_eq!(entry.block_hash, block2_hash);
        assert_eq!(entry.parent_state_root, state_root_1);
        assert!(!entry.account_trie_diff.is_empty());
    }

    /// A depth-gated commit that is NOT in batch mode SHALL journal, and its entries
    /// SHALL carry the committed layer's own identity and pre-image.
    ///
    /// `commit_depth: Some(d)` together with `wait_for_flush: false` — the startup
    /// regeneration and sync/import tail paths — is a combination that did not exist while
    /// the commit gate and the ack timing were a single flag, so no other test covers it.
    /// Journaling follows `wait_for_flush`, so deriving it from `commit_depth.is_some()`
    /// instead would silently stop journaling on exactly these paths; this test fails in
    /// that case.
    #[test]
    fn depth_gated_per_block_commit_journals_with_correct_pre_image() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();

        // One shared key rewritten every block, so pre-images are checkable.
        let shared = Nibbles::from_raw(&[0x0a, 0x0b], false);
        let mut prev_hash = H256::zero();
        let mut hashes = vec![H256::zero()];
        let mut roots = vec![H256::zero()];
        for n in 1..=6u64 {
            let state_root = H256::repeat_byte(0xc0 | (n as u8));
            let block = make_block(n, prev_hash, state_root);
            prev_hash = block.hash();
            hashes.push(prev_hash);
            roots.push(state_root);
            store
                .store_block_updates(UpdateBatch {
                    account_updates: vec![(shared.clone(), vec![0xb0 | (n as u8)])],
                    storage_updates: vec![],
                    blocks: vec![block],
                    receipts: vec![],
                    code_updates: vec![],
                    commit_depth: Some(3),
                    wait_for_flush: false,
                })
                .unwrap();
        }

        let bytes = await_journal_entry(&backend, 1, Duration::from_secs(2))
            .expect("a depth-gated per-block commit must journal");
        let entry = JournalEntry::decode(&bytes).unwrap();
        assert_eq!(
            entry.block_hash, hashes[1],
            "entry 1 carries block 1's identity"
        );
        assert_eq!(entry.parent_state_root, H256::zero());
        assert_eq!(
            entry.account_trie_diff[0].1, None,
            "block 1 first-writes the key, so its pre-image is absence"
        );

        let bytes =
            await_journal_entry(&backend, 2, Duration::from_secs(2)).expect("entry for block 2");
        let entry = JournalEntry::decode(&bytes).unwrap();
        assert_eq!(
            entry.block_hash, hashes[2],
            "entry 2 carries block 2's identity"
        );
        assert_eq!(
            entry.parent_state_root, roots[1],
            "entry 2's parent_state_root is block 1's state root"
        );
        assert_eq!(
            entry.account_trie_diff[0].1,
            Some(vec![0xb0 | 1u8]),
            "block 2's pre-image is the value block 1 wrote"
        );
    }

    /// The bespoke batch path SHALL skip the journal entirely. To actually exercise the
    /// gating we push enough batches to trigger a commit under
    /// `BATCH_COMMIT_THRESHOLD = 4`, then verify no STATE_HISTORY entry materializes
    /// despite the commit happening.
    ///
    /// That path is `wait_for_flush: true` with `commit_depth: Some(BATCH_COMMIT_THRESHOLD)`
    /// — the combination the single `batch_mode` flag used to stand for. Journaling follows
    /// `wait_for_flush`, so the depth-gated per-block paths are not covered here.
    #[test]
    fn journal_skipped_in_batch_mode() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();

        let mut prev_hash = H256::zero();
        for n in 1..=5u64 {
            let state_root = H256::repeat_byte(0xa0 | (n as u8));
            let block = make_block(n, prev_hash, state_root);
            prev_hash = block.hash();
            store
                .store_block_updates(UpdateBatch {
                    account_updates: vec![(
                        Nibbles::from_raw(&[n as u8], false),
                        vec![0xde, 0xad, n as u8],
                    )],
                    storage_updates: vec![],
                    blocks: vec![block],
                    receipts: vec![],
                    code_updates: vec![],
                    commit_depth: Some(BATCH_COMMIT_THRESHOLD),
                    wait_for_flush: true,
                })
                .unwrap();
        }

        for n in 1..=5u64 {
            assert_no_journal_entry(&backend, n);
        }
    }

    /// Storage trie updates SHALL appear in `storage_trie_diff` (not
    /// `account_trie_diff`), with their on-disk keys as written.
    #[test]
    fn journal_storage_updates_appear_in_storage_diff() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();

        let account_hash_a = H256::repeat_byte(0xa0);
        let account_hash_b = H256::repeat_byte(0xb0);

        let state_root_1 = H256::repeat_byte(0x33);
        let block1 = make_block(1, H256::zero(), state_root_1);
        let block1_hash = block1.hash();
        store
            .store_block_updates(UpdateBatch {
                account_updates: vec![],
                storage_updates: vec![
                    (
                        account_hash_a,
                        vec![(Nibbles::from_raw(&[0x05], false), vec![0x01])],
                    ),
                    (
                        account_hash_b,
                        vec![(Nibbles::from_raw(&[0x06], false), vec![0x02])],
                    ),
                ],
                blocks: vec![block1],
                receipts: vec![],
                code_updates: vec![],
                commit_depth: None,
                wait_for_flush: false,
            })
            .unwrap();

        // Advance the safe-commit root to block 1's state root, then store block 2:
        // block 1's layer is now committable and flushes to disk.
        store.set_safe_commit_root(state_root_1).unwrap();
        let state_root_2 = H256::repeat_byte(0x44);
        let block2 = make_block(2, block1_hash, state_root_2);
        store
            .store_block_updates(UpdateBatch {
                account_updates: vec![(Nibbles::from_raw(&[0xee], false), vec![0xff])],
                storage_updates: vec![],
                blocks: vec![block2],
                receipts: vec![],
                code_updates: vec![],
                commit_depth: None,
                wait_for_flush: false,
            })
            .unwrap();

        let bytes = await_journal_entry(&backend, 1, Duration::from_secs(2))
            .expect("STATE_HISTORY entry for block 1");
        let entry = JournalEntry::decode(&bytes).unwrap();
        assert_eq!(entry.block_hash, block1_hash);
        assert_eq!(
            entry.storage_trie_diff.len(),
            2,
            "two distinct account hashes must produce two storage_trie entries"
        );
        for (_key, prev) in &entry.storage_trie_diff {
            assert_eq!(prev, &None, "first-time storage write has None pre-image");
        }
        assert!(entry.account_trie_diff.is_empty());
    }

    fn seed_journal_entries(backend: &Arc<dyn StorageBackend>, block_numbers: &[BlockNumber]) {
        let mut tx = backend.begin_write().unwrap();
        for n in block_numbers {
            let entry = JournalEntry {
                block_hash: H256::repeat_byte(*n as u8),
                parent_state_root: H256::zero(),
                account_trie_diff: vec![(vec![*n as u8], None)],
                storage_trie_diff: vec![],
                account_flat_diff: vec![],
                storage_flat_diff: vec![],
                flat_unjournaled_after: None,
            };
            tx.put(STATE_HISTORY, &n.to_be_bytes(), &entry.encode())
                .unwrap();
        }
        tx.commit().unwrap();
    }

    fn journal_entry_exists(backend: &Arc<dyn StorageBackend>, block_number: BlockNumber) -> bool {
        backend
            .begin_read()
            .unwrap()
            .get(STATE_HISTORY, &block_number.to_be_bytes())
            .unwrap()
            .is_some()
    }

    /// Finality advance SHALL prune every STATE_HISTORY entry at or below the
    /// new finalized number, in the same atomic txn as the finalized-number update.
    #[tokio::test]
    async fn finality_advance_prunes_journal_below_boundary() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();

        seed_journal_entries(&backend, &(1..=10).collect::<Vec<_>>());
        for n in 1..=10 {
            assert!(journal_entry_exists(&backend, n), "seed entry {n} present");
        }

        store
            .forkchoice_update_inner(vec![], 100, H256::zero(), None, Some(5))
            .await
            .unwrap();

        for n in 1..=5 {
            assert!(
                !journal_entry_exists(&backend, n),
                "entry {n} should have been pruned (<= finalized)"
            );
        }
        for n in 6..=10 {
            assert!(
                journal_entry_exists(&backend, n),
                "entry {n} should remain (> finalized)"
            );
        }
    }

    /// Forkchoice updates that don't advance finalized SHALL NOT prune the journal.
    #[tokio::test]
    async fn finality_no_op_does_not_prune() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();

        store
            .forkchoice_update_inner(vec![], 100, H256::zero(), None, Some(5))
            .await
            .unwrap();

        seed_journal_entries(&backend, &(6..=10).collect::<Vec<_>>());

        // FCU re-asserting finalized = 5: must not prune anything.
        store
            .forkchoice_update_inner(vec![], 100, H256::zero(), None, Some(5))
            .await
            .unwrap();

        for n in 6..=10 {
            assert!(
                journal_entry_exists(&backend, n),
                "entry {n} should still exist after no-op finality update"
            );
        }

        // FCU with finalized = None: also a no-op for pruning.
        store
            .forkchoice_update_inner(vec![], 100, H256::zero(), None, None)
            .await
            .unwrap();

        for n in 6..=10 {
            assert!(
                journal_entry_exists(&backend, n),
                "entry {n} should still exist when finalized is None"
            );
        }
    }

    /// A malformed (wrong-length) `FinalizedBlockNumber` value SHALL surface as a
    /// hard error rather than a silent fallback to 0, which would over-prune the
    /// journal on the next FCU.
    #[tokio::test]
    async fn malformed_finalized_returns_error_not_silent_zero() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();

        // Plant a 4-byte (instead of 8-byte) FinalizedBlockNumber value.
        let mut tx = backend.begin_write().unwrap();
        let finalized_key = chain_data_key(ChainDataIndex::FinalizedBlockNumber);
        tx.put(CHAIN_DATA, &finalized_key, &[0u8, 0, 0, 0]).unwrap();
        tx.commit().unwrap();

        seed_journal_entries(&backend, &(1..=5).collect::<Vec<_>>());

        let err = store
            .forkchoice_update_inner(vec![], 100, H256::zero(), None, Some(3))
            .await
            .expect_err("malformed finalized must surface as an error");
        let msg = format!("{err}");
        assert!(
            msg.contains("FinalizedBlockNumber has unexpected length"),
            "expected length-mismatch error, got: {msg}"
        );

        // Journal must not have been pruned.
        for n in 1..=5 {
            assert!(
                journal_entry_exists(&backend, n),
                "entry {n} must NOT be pruned when finalized read failed"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Deep-reorg primitive tests.
    // -----------------------------------------------------------------------

    /// `highest_state_history_block_number` SHALL return the max key present in
    /// `STATE_HISTORY`, or `None` when the table is empty.
    #[tokio::test]
    async fn highest_state_history_block_number_finds_max() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();

        assert_eq!(store.highest_state_history_block_number().unwrap(), None);

        seed_journal_entries(&backend, &[3, 7, 5, 11, 8]);
        assert_eq!(
            store.highest_state_history_block_number().unwrap(),
            Some(11),
            "max over present entries"
        );
    }

    /// The interrupted-batch recovery at startup identifies the block whose state is
    /// on disk from the newest `STATE_HISTORY` entry, so the entry's block hash must
    /// read back exactly as journaled and an absent entry must read as `None`.
    #[tokio::test]
    async fn journaled_block_hash_reads_back() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();

        seed_journal_entries(&backend, &[3, 11]);
        assert_eq!(
            store.get_state_history_block_hash(11).unwrap(),
            Some(H256::repeat_byte(11))
        );
        assert_eq!(store.get_state_history_block_hash(4).unwrap(), None);
    }

    /// `flushed_upto` is a durability floor: `advance_flushed_upto` raises it and
    /// ignores a value at or below the current marker.
    #[tokio::test]
    async fn advance_flushed_upto_only_moves_forward() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend,
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();

        store.advance_flushed_upto(10).unwrap();
        assert_eq!(store.read_flushed_upto().unwrap(), 10);
        store.advance_flushed_upto(5).unwrap();
        assert_eq!(store.read_flushed_upto().unwrap(), 10);
        store.advance_flushed_upto(12).unwrap();
        assert_eq!(store.read_flushed_upto().unwrap(), 12);
    }

    /// `lowest_state_history_block_number` SHALL return the min key present in
    /// `STATE_HISTORY`, or `None` when the table is empty. Phase 2's cap fallback
    /// depends on this when no finalized hash is known.
    #[tokio::test]
    async fn lowest_state_history_block_number_finds_min() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();

        assert_eq!(store.lowest_state_history_block_number().unwrap(), None);

        seed_journal_entries(&backend, &[7, 3, 11, 5, 8]);
        assert_eq!(
            store.lowest_state_history_block_number().unwrap(),
            Some(3),
            "min over present entries"
        );
    }

    /// `install_overlay_for_reorg` SHALL atomically swap the layer cache for a
    /// fresh empty one with the overlay installed; layer-cache hits in the OLD
    /// cache MUST NOT survive the swap.
    #[tokio::test]
    async fn install_overlay_replaces_cache_with_fresh_one() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            4,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();

        seed_journal_entries(&backend, &[3, 4]);

        // Pre-populate the cache with a sentinel layer to verify the swap discards it.
        {
            let mut guard = store.trie_cache.write().unwrap();
            let mut updated = (**guard).clone();
            updated.put_batch(
                H256::zero(),
                H256::repeat_byte(0xff),
                42,
                H256::repeat_byte(0x42),
                vec![],
            );
            *guard = Arc::new(updated);
        }
        assert!(
            store
                .is_state_in_layer_cache(H256::repeat_byte(0xff))
                .unwrap()
        );

        store
            .install_overlay_for_reorg(4, 3, |_| None)
            .expect("install must succeed");

        assert!(
            !store
                .is_state_in_layer_cache(H256::repeat_byte(0xff))
                .unwrap(),
            "old cache layer must be gone after swap"
        );
        let cache = store.trie_cache.read().unwrap().clone();
        assert!(cache.overlay().is_some(), "overlay must be installed");
        assert_eq!(
            cache.commit_threshold(),
            4,
            "fresh cache must inherit threshold"
        );
    }

    /// `install_overlay_for_reorg` SHALL leave the existing cache intact when
    /// overlay construction fails (missing journal entry).
    #[tokio::test]
    async fn install_overlay_failure_preserves_cache() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            4,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();

        // Only seed block 5; constructor will walk down through 4 and 3 and fail.
        seed_journal_entries(&backend, &[5]);
        {
            let mut guard = store.trie_cache.write().unwrap();
            let mut updated = (**guard).clone();
            updated.put_batch(
                H256::zero(),
                H256::repeat_byte(0xaa),
                7,
                H256::repeat_byte(0x77),
                vec![],
            );
            *guard = Arc::new(updated);
        }
        assert!(
            store
                .is_state_in_layer_cache(H256::repeat_byte(0xaa))
                .unwrap()
        );

        let err = store
            .install_overlay_for_reorg(5, 3, |_| None)
            .expect_err("missing entries 3 and 4 must abort");
        let msg = format!("{err}");
        assert!(
            msg.contains("overlay construction failed"),
            "error should explain construction failure: {msg}"
        );

        // Cache must be intact: the sentinel layer must still be there.
        assert!(
            store
                .is_state_in_layer_cache(H256::repeat_byte(0xaa))
                .unwrap(),
            "cache must survive a failed overlay install"
        );
        let cache = store.trie_cache.read().unwrap().clone();
        assert!(cache.overlay().is_none(), "no overlay should be installed");
    }

    /// `abort_reorg` SHALL discard both the overlay and any partial new-chain
    /// layers, restoring the cache to a fresh empty state with the same
    /// commit threshold.
    #[tokio::test]
    async fn abort_reorg_resets_cache_to_fresh() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            4,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();

        seed_journal_entries(&backend, &[3, 4]);
        store.install_overlay_for_reorg(4, 3, |_| None).unwrap();
        // Simulate partial new-chain layer.
        {
            let mut guard = store.trie_cache.write().unwrap();
            let mut updated = (**guard).clone();
            updated.put_batch(
                H256::zero(),
                H256::repeat_byte(0xbb),
                4,
                H256::repeat_byte(0xb4),
                vec![],
            );
            *guard = Arc::new(updated);
        }
        assert!(
            store
                .is_state_in_layer_cache(H256::repeat_byte(0xbb))
                .unwrap()
        );

        store.abort_reorg().unwrap();

        assert!(
            !store
                .is_state_in_layer_cache(H256::repeat_byte(0xbb))
                .unwrap(),
            "partial new-chain layer must be discarded"
        );
        let cache = store.trie_cache.read().unwrap().clone();
        assert!(cache.overlay().is_none(), "overlay must be cleared");
        assert_eq!(
            cache.commit_threshold(),
            4,
            "fresh cache must inherit threshold"
        );
    }

    /// `clear_reorg_overlay` SHALL remove an installed overlay and SHALL be
    /// idempotent (safe to call when no overlay is installed).
    #[tokio::test]
    async fn clear_reorg_overlay_removes_overlay_and_is_idempotent() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            4,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();

        // Idempotent when no overlay is installed.
        store.clear_reorg_overlay().unwrap();
        assert!(store.trie_cache.read().unwrap().overlay().is_none());

        seed_journal_entries(&backend, &[7]);
        store.install_overlay_for_reorg(7, 7, |_| None).unwrap();
        assert!(store.trie_cache.read().unwrap().overlay().is_some());

        store.clear_reorg_overlay().unwrap();
        assert!(store.trie_cache.read().unwrap().overlay().is_none());

        // Calling again is still a no-op.
        store.clear_reorg_overlay().unwrap();
        assert!(store.trie_cache.read().unwrap().overlay().is_none());
    }

    /// Regression test: journal entries written while the FKV generator
    /// was running lack flat-KV pre-images for keys past the generator frontier,
    /// and the generator's own flat-KV writes are never journaled. While an
    /// overlay serves the read's state root, every flat-KV fast path must be
    /// disabled so reads fall back to the (always journaled) trie nodes;
    /// otherwise they serve the generator's stale values for the chain being
    /// reorged away. Roots the overlay does not serve must keep the fast path.
    #[tokio::test]
    async fn deep_reorg_overlay_disables_flat_kv_fast_paths() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());

        // Simulate a finished FKV generation BEFORE the Store boots, so its
        // in-memory frontier starts at [0xff; 64] and every path counts as
        // "computed" (the Store expands the durable [0xff] sentinel at open).
        // The disk holds the old chain's edge, the state whose root node it keeps.
        let (old_chain_root, old_chain_root_node) = super::trie_commit_tests::state_root_node(0x99);
        {
            let mut tx = backend.begin_write().unwrap();
            tx.put(MISC_VALUES, "last_written".as_bytes(), &[0xff])
                .unwrap();
            tx.put(ACCOUNT_TRIE_NODES, &[], &old_chain_root_node)
                .unwrap();
            tx.commit().unwrap();
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();

        // The pivot state is empty, so the correct value for every read at the
        // pivot root is None. The old chain created the account/slot after the
        // pivot; the generator then wrote their flat-KV leaves against the old
        // chain — writes that are never journaled.
        let address = Address::from_low_u64_be(0xbeef);
        let account_hash = hash_address_fixed(&address);
        let slot = H256::from_low_u64_be(1);
        let slot_hash = hash_key_fixed(&slot);
        let generator_account = AccountState {
            nonce: 7,
            balance: U256::from(999u64),
            storage_root: H256::zero(),
            code_hash: H256::zero(),
        };
        let generator_slot_value = U256::from(42u64);
        {
            let mut tx = backend.begin_write().unwrap();
            tx.put(
                ACCOUNT_FLATKEYVALUE,
                &Nibbles::from_bytes(account_hash.as_bytes()).into_vec(),
                &generator_account.encode_to_vec(),
            )
            .unwrap();
            tx.put(
                STORAGE_FLATKEYVALUE,
                &apply_prefix(Some(account_hash), Nibbles::from_bytes(&slot_hash)).into_vec(),
                &generator_slot_value.encode_to_vec(),
            )
            .unwrap();
            tx.commit().unwrap();
        }

        // Journal entries for blocks 10 and 11 above the pivot (block 9), as
        // written DURING generation: flat diffs are empty because the keys were
        // past the frontier at commit time (the incomplete-journal hole). The pivot's state
        // root is the empty trie.
        let pivot_root = EMPTY_TRIE_HASH;
        {
            let mut tx = backend.begin_write().unwrap();
            for (n, parent_root) in [(10u64, pivot_root), (11, H256::repeat_byte(0x10))] {
                let entry = JournalEntry {
                    block_hash: H256::repeat_byte(n as u8),
                    parent_state_root: parent_root,
                    account_trie_diff: vec![],
                    storage_trie_diff: vec![],
                    account_flat_diff: vec![],
                    storage_flat_diff: vec![],
                    flat_unjournaled_after: None,
                };
                tx.put(STATE_HISTORY, &n.to_be_bytes(), &entry.encode())
                    .unwrap();
            }
            tx.commit().unwrap();
        }

        store
            .install_overlay_for_reorg(11, 10, |_| None)
            .expect("overlay install must succeed");

        // Reads at the pivot root must return the pivot state (account and slot
        // absent), NOT the generator's stale flat-KV values.
        let accounts = store
            .get_account_states_batch_by_root(pivot_root, &[address])
            .unwrap();
        assert_eq!(
            accounts,
            vec![None],
            "batch account read must not serve the generator's stale flat-KV value"
        );

        let slot_value = store
            .get_storage_at_root(pivot_root, address, slot)
            .unwrap();
        assert_eq!(
            slot_value, None,
            "storage read must not serve the generator's stale flat-KV value"
        );

        let batched_slots = store
            .get_storage_values_batch_by_root(
                pivot_root,
                &[(hash_address_fixed(&address), EMPTY_TRIE_HASH, slot)],
            )
            .unwrap();
        assert_eq!(
            batched_slots,
            vec![None],
            "batch storage read must not serve the generator's stale flat-KV value"
        );

        let state_trie = store.open_state_trie(pivot_root).unwrap();
        assert_eq!(
            state_trie.get(account_hash.as_bytes()).unwrap(),
            None,
            "trie read must not serve the generator's stale flat-KV value"
        );

        // Outside the overlay window the fast paths are untouched: the root the
        // disk holds, which the overlay does not serve, still reads flat-KV
        // straight from disk.
        let unserved_root = old_chain_root;
        let accounts = store
            .get_account_states_batch_by_root(unserved_root, &[address])
            .unwrap();
        assert_eq!(
            accounts,
            vec![Some(generator_account)],
            "unserved roots must keep the flat-KV fast path"
        );
        let slot_value = store
            .get_storage_at_root(unserved_root, address, slot)
            .unwrap();
        assert_eq!(
            slot_value,
            Some(generator_slot_value),
            "unserved roots must keep the flat-KV fast path"
        );

        let batched_slots = store
            .get_storage_values_batch_by_root(
                unserved_root,
                &[(
                    hash_address_fixed(&address),
                    generator_account.storage_root,
                    slot,
                )],
            )
            .unwrap();
        assert_eq!(
            batched_slots,
            vec![Some(generator_slot_value)],
            "unserved roots must keep the flat-KV fast path"
        );
    }

    /// Adversarial regression for the multi-layer reconciliation finding: with an
    /// overlay installed, a commit targeting a root SEVERAL layers above the pivot
    /// must commit ONLY the bottom layer (the pivot tip `T`) per pass. Before the
    /// fix this swept every layer at once: the `debug_assert!(len == 1)` panicked in
    /// debug builds, and in release the upper layers' journal entries recorded
    /// pre-images against the OLD-chain disk state instead of the new-chain/bridge
    /// state — silent corruption for a future unwind.
    #[tokio::test]
    async fn overlay_backed_commit_only_commits_bottom_layer_per_pass() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            4,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();

        // Pivot at block 9's root; journal entries for blocks 10 and 11 (the old
        // chain above the pivot). The overlay serves the pivot root.
        let pivot_root = H256::repeat_byte(0x09);
        {
            let mut tx = backend.begin_write().unwrap();
            for (n, parent_root) in [(10u64, pivot_root), (11, H256::repeat_byte(0x0a))] {
                let entry = JournalEntry {
                    block_hash: H256::repeat_byte(n as u8),
                    parent_state_root: parent_root,
                    account_trie_diff: vec![(vec![0x00, n as u8], None)],
                    storage_trie_diff: vec![],
                    account_flat_diff: vec![],
                    storage_flat_diff: vec![],
                    flat_unjournaled_after: None,
                };
                tx.put(STATE_HISTORY, &n.to_be_bytes(), &entry.encode())
                    .unwrap();
            }
            tx.commit().unwrap();
        }
        store.install_overlay_for_reorg(11, 10, |_| None).unwrap();

        // Three new-chain layers above the pivot: blocks 10, 11, 12.
        let roots: Vec<H256> = (10..=12u8).map(H256::repeat_byte).collect();
        {
            let mut guard = store.trie_cache.write().unwrap();
            let mut updated = (**guard).clone();
            let mut parent = pivot_root;
            for (i, root) in roots.iter().enumerate() {
                let n = 10 + i as u64;
                updated.put_batch(
                    parent,
                    *root,
                    n,
                    H256::repeat_byte(n as u8),
                    vec![(Nibbles::from_raw(&[0x01, n as u8], false), vec![n as u8])],
                );
                parent = *root;
            }
            *guard = Arc::new(updated);
        }

        // Commit targeting the TOP layer (3 deep). With the overlay installed this
        // MUST reduce to the bottom layer only.
        let trie = store.trie_cache.read().unwrap().clone();
        commit_to_disk(
            store.backend.as_ref(),
            &store.flatkeyvalue_control_tx,
            &store.trie_cache,
            &store.trie_commits,
            &trie,
            roots[2],
            false,
        )
        .expect("bottom-layer commit must succeed (no debug_assert panic)");

        // Only the bottom layer (block 10) is committed and pruned; 11 and 12 stay resident.
        assert!(
            !store.is_state_in_layer_cache(roots[0]).unwrap(),
            "bottom layer must be committed and pruned"
        );
        assert!(
            store.is_state_in_layer_cache(roots[1]).unwrap()
                && store.is_state_in_layer_cache(roots[2]).unwrap(),
            "upper layers must remain resident after the bottom-layer-only commit"
        );
        // The overlay was consumed by the reconciliation commit.
        assert!(
            store.trie_cache.read().unwrap().overlay().is_none(),
            "reconciliation must clear the overlay"
        );
        // Journal: an entry exists for block 10, none yet for 11/12.
        assert!(
            journal_entry_exists(&backend, 10),
            "bottom layer T must be journaled"
        );
        assert!(!journal_entry_exists(&backend, 11));
        assert!(!journal_entry_exists(&backend, 12));

        // The reconciliation fold MUST land in the bottom layer's journal entry:
        // the overlay's bridge keys (untouched by the layer) appear with their
        // old-chain pre-images. This is what block-number-keyed reconciliation
        // matching loses when the bottom layer sits above `to_block`.
        let entry_bytes = backend
            .begin_read()
            .unwrap()
            .get(STATE_HISTORY, &10u64.to_be_bytes())
            .unwrap()
            .expect("journal entry for block 10");
        let entry = JournalEntry::decode(&entry_bytes).unwrap();
        let diff_keys: Vec<&Vec<u8>> = entry.account_trie_diff.iter().map(|(k, _)| k).collect();
        assert!(
            diff_keys.contains(&&vec![0x00, 10]) && diff_keys.contains(&&vec![0x00, 11]),
            "bridge keys from the overlay must be folded into T's journal entry, got {diff_keys:?}"
        );

        // Second pass: with the overlay gone the remaining backlog commits normally.
        let trie = store.trie_cache.read().unwrap().clone();
        commit_to_disk(
            store.backend.as_ref(),
            &store.flatkeyvalue_control_tx,
            &store.trie_cache,
            &store.trie_commits,
            &trie,
            roots[2],
            false,
        )
        .unwrap();
        assert!(!store.is_state_in_layer_cache(roots[1]).unwrap());
        assert!(!store.is_state_in_layer_cache(roots[2]).unwrap());
        assert!(journal_entry_exists(&backend, 11));
        assert!(journal_entry_exists(&backend, 12));
    }

    /// Adversarial regression for the journal-pruning race: while a deep-reorg
    /// apply pass holds the pause flag, a finality advance must NOT prune
    /// STATE_HISTORY (a concurrent `Overlay::from_journal` reads entries with no
    /// snapshot isolation). Pruning must catch up once the pause is released.
    #[tokio::test]
    async fn journal_pruning_pauses_during_reorg_and_catches_up_after() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();

        seed_journal_entries(&backend, &(1..=5).collect::<Vec<_>>());

        // Paused: finality advance to 3 must not prune anything.
        store.set_journal_pruning_paused(true);
        store
            .forkchoice_update_inner(vec![], 100, H256::zero(), None, Some(3))
            .await
            .unwrap();
        for n in 1..=5 {
            assert!(
                journal_entry_exists(&backend, n),
                "entry {n} must survive pruning while the reorg pause is held"
            );
        }

        // Released: the next advance prunes from the lowest surviving entry.
        store.set_journal_pruning_paused(false);
        store
            .forkchoice_update_inner(vec![], 100, H256::zero(), None, Some(4))
            .await
            .unwrap();
        for n in 1..=4 {
            assert!(
                !journal_entry_exists(&backend, n),
                "entry {n} must be pruned once the pause is released"
            );
        }
        assert!(journal_entry_exists(&backend, 5));
    }

    /// `(start, end)` block numbers of each STATE_HISTORY `delete_range`, in order.
    type RecordedRanges = Arc<Mutex<Vec<(BlockNumber, BlockNumber)>>>;

    /// Wraps a backend and records every `delete_range` issued on STATE_HISTORY, so
    /// tests can check which ranges finality pruning writes, not just its effect.
    #[derive(Debug)]
    struct RangeDeleteRecorder {
        inner: Arc<dyn StorageBackend>,
        ranges: RecordedRanges,
    }

    struct RecordingWriteBatch {
        inner: Box<dyn StorageWriteBatch + 'static>,
        ranges: RecordedRanges,
    }

    fn block_number_key(key: &[u8]) -> BlockNumber {
        BlockNumber::from_be_bytes(key.try_into().expect("8-byte STATE_HISTORY key"))
    }

    impl StorageBackend for RangeDeleteRecorder {
        fn clear_table(&self, table: &'static str) -> Result<(), StoreError> {
            self.inner.clear_table(table)
        }
        fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
            self.inner.begin_read()
        }
        fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch + 'static>, StoreError> {
            Ok(Box::new(RecordingWriteBatch {
                inner: self.inner.begin_write()?,
                ranges: self.ranges.clone(),
            }))
        }
        fn begin_locked(
            &self,
            table_name: &'static str,
        ) -> Result<Box<dyn crate::api::StorageLockedView + 'static>, StoreError> {
            self.inner.begin_locked(table_name)
        }
        fn create_checkpoint(&self, path: &std::path::Path) -> Result<(), StoreError> {
            self.inner.create_checkpoint(path)
        }
    }

    impl StorageWriteBatch for RecordingWriteBatch {
        fn put_batch(
            &mut self,
            table: &'static str,
            batch: Vec<(Vec<u8>, Vec<u8>)>,
        ) -> Result<(), StoreError> {
            self.inner.put_batch(table, batch)
        }
        fn delete(&mut self, table: &'static str, key: &[u8]) -> Result<(), StoreError> {
            self.inner.delete(table, key)
        }
        fn delete_range(
            &mut self,
            table: &'static str,
            start: &[u8],
            end: &[u8],
        ) -> Result<(), StoreError> {
            if table == STATE_HISTORY {
                self.ranges
                    .lock()
                    .unwrap()
                    .push((block_number_key(start), block_number_key(end)));
            }
            self.inner.delete_range(table, start, end)
        }
        fn merge(
            &mut self,
            table: &'static str,
            key: &[u8],
            operand: &[u8],
        ) -> Result<(), StoreError> {
            self.inner.merge(table, key, operand)
        }
        fn commit(&mut self) -> Result<(), StoreError> {
            self.inner.commit()
        }
    }

    fn recording_store() -> (
        Store,
        Arc<dyn StorageBackend>,
        RecordedRanges,
        tempfile::TempDir,
    ) {
        let ranges = Arc::new(Mutex::new(Vec::new()));
        let backend: Arc<dyn StorageBackend> = Arc::new(RangeDeleteRecorder {
            inner: Arc::new(InMemoryBackend::open().unwrap()),
            ranges: ranges.clone(),
        });
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();
        (store, backend, ranges, dir)
    }

    /// Finality pruning SHALL start each range at the lowest surviving entry, so the
    /// ranges it writes never overlap. Ranges anchored at 0 overlap pairwise, and
    /// RocksDB fragments unflushed range tombstones in time and memory quadratic in
    /// how many overlap.
    #[tokio::test]
    async fn finality_pruning_writes_disjoint_ranges() {
        let (store, backend, ranges, _dir) = recording_store();
        seed_journal_entries(&backend, &[3, 7, 9, 12]);

        for finalized in [5, 8, 10] {
            store
                .forkchoice_update_inner(vec![], 100, H256::zero(), None, Some(finalized))
                .await
                .unwrap();
        }

        assert_eq!(*ranges.lock().unwrap(), vec![(3, 6), (7, 9), (9, 11)]);
        assert!(journal_entry_exists(&backend, 12));
    }

    /// A finality advance that expires no entry SHALL write no range delete at all,
    /// so a chain whose entries are sparse does not accumulate one tombstone per block.
    #[tokio::test]
    async fn finality_advance_without_expired_entries_writes_no_range() {
        let (store, backend, ranges, _dir) = recording_store();

        // Empty STATE_HISTORY: nothing to prune.
        store
            .forkchoice_update_inner(vec![], 100, H256::zero(), None, Some(5))
            .await
            .unwrap();

        // Every surviving entry is above the new finality boundary.
        seed_journal_entries(&backend, &[20]);
        store
            .forkchoice_update_inner(vec![], 100, H256::zero(), None, Some(10))
            .await
            .unwrap();

        assert!(ranges.lock().unwrap().is_empty());
        assert!(journal_entry_exists(&backend, 20));
    }

    /// Finality pruning SHALL write disjoint ranges when entries keep landing below
    /// finality, as on an L2: the commit worker writes the entry for
    /// `head - DB_COMMIT_THRESHOLD` while every FCU finalizes `head`.
    #[tokio::test]
    async fn finality_pruning_stays_disjoint_when_entries_land_below_finality() {
        let (store, backend, ranges, _dir) = recording_store();
        let lag = DB_COMMIT_THRESHOLD as u64;
        for head in 1..=(lag + 50) {
            if head > lag {
                seed_journal_entries(&backend, &[head - lag]);
            }
            store
                .forkchoice_update_inner(vec![], head, H256::zero(), None, Some(head))
                .await
                .unwrap();
        }

        let ranges = ranges.lock().unwrap();
        assert_eq!(ranges.len(), 50);
        for pair in ranges.windows(2) {
            assert!(pair[0].1 <= pair[1].0, "overlapping ranges {pair:?}");
        }
    }

    fn journal_store() -> (Store, Arc<dyn StorageBackend>, tempfile::TempDir) {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();
        (store, backend, dir)
    }

    /// Writes the head and finalized numbers the persist worker reads to decide which
    /// committed layers journal, as a forkchoice update would.
    fn set_head_and_finalized(
        backend: &Arc<dyn StorageBackend>,
        head: BlockNumber,
        finalized: BlockNumber,
    ) {
        let mut tx = backend.begin_write().unwrap();
        tx.put(
            CHAIN_DATA,
            &chain_data_key(ChainDataIndex::LatestBlockNumber),
            &head.to_le_bytes(),
        )
        .unwrap();
        tx.put(
            CHAIN_DATA,
            &chain_data_key(ChainDataIndex::FinalizedBlockNumber),
            &finalized.to_le_bytes(),
        )
        .unwrap();
        tx.commit().unwrap();
    }

    /// Stores block `number` on top of `parent_hash`, rewriting `shared` to `[number]`,
    /// and returns the block's hash and state root.
    fn store_block_rewriting(
        store: &Store,
        number: BlockNumber,
        parent_hash: H256,
        shared: &Nibbles,
        commit_depth: Option<usize>,
    ) -> (H256, H256) {
        let state_root = H256::repeat_byte(0xc0 | number as u8);
        let block = make_block(number, parent_hash, state_root);
        let hash = block.hash();
        store
            .store_block_updates(UpdateBatch {
                account_updates: vec![(shared.clone(), vec![number as u8])],
                storage_updates: vec![],
                blocks: vec![block],
                receipts: vec![],
                code_updates: vec![],
                commit_depth,
                wait_for_flush: false,
            })
            .unwrap();
        (hash, state_root)
    }

    /// Stores blocks `1..=count` rewriting `shared`. With `commit_depth: Some(1)`,
    /// storing block n commits block n-1, one layer per commit.
    fn store_chain(
        store: &Store,
        count: BlockNumber,
        shared: &Nibbles,
        commit_depth: Option<usize>,
    ) {
        let mut parent_hash = H256::zero();
        for number in 1..=count {
            (parent_hash, _) =
                store_block_rewriting(store, number, parent_hash, shared, commit_depth);
        }
    }

    fn journal_entry(backend: &Arc<dyn StorageBackend>, block_number: BlockNumber) -> JournalEntry {
        let bytes = backend
            .begin_read()
            .unwrap()
            .get(STATE_HISTORY, &block_number.to_be_bytes())
            .unwrap()
            .unwrap_or_else(|| panic!("journal entry for block {block_number}"));
        JournalEntry::decode(&bytes).unwrap()
    }

    /// A layer committed at or below finality (and the head) SHALL get no journal entry:
    /// no reorg can unwind it. The first layer above finality SHALL journal, with the
    /// pre-image the skipped layer left on disk.
    #[tokio::test]
    async fn final_layers_are_committed_without_journal_entries() {
        let (store, backend, _dir) = journal_store();
        set_head_and_finalized(&backend, 100, 3);
        let shared = Nibbles::from_raw(&[0x0a, 0x0b], false);

        store_chain(&store, 6, &shared, Some(1));
        store.wait_for_persistence_idle().await.unwrap();

        for n in 1..=3 {
            assert!(!journal_entry_exists(&backend, n), "block {n} is final");
        }
        for n in 4..=5 {
            assert!(journal_entry_exists(&backend, n), "block {n} is not final");
        }
        let entry = journal_entry(&backend, 4);
        assert_eq!(entry.account_trie_diff.len(), 1);
        assert_eq!(
            entry.account_trie_diff[0].1,
            Some(vec![3]),
            "block 4's pre-image is what skipped block 3 wrote"
        );
    }

    /// A single commit spanning finality SHALL skip its final layers yet journal the
    /// layers above them with pre-images that include the skipped layers' writes. Those
    /// are staged in the same write batch, so disk does not have them yet.
    #[tokio::test]
    async fn layer_journaled_after_skipped_ones_in_one_commit_sees_their_writes() {
        let (store, backend, _dir) = journal_store();
        set_head_and_finalized(&backend, 100, 2);
        let shared = Nibbles::from_raw(&[0x0a, 0x0b], false);

        // No safe-commit root yet, so blocks 1..=4 stay in memory.
        let mut parent_hash = H256::zero();
        let mut roots = vec![H256::zero()];
        for number in 1..=4 {
            let (hash, root) = store_block_rewriting(&store, number, parent_hash, &shared, None);
            parent_hash = hash;
            roots.push(root);
        }
        // With block 3 as the safe-commit root, storing block 5 commits layers 1, 2 and 3
        // in one write batch.
        store.set_safe_commit_root(roots[3]).unwrap();
        store_block_rewriting(&store, 5, parent_hash, &shared, None);
        store.wait_for_persistence_idle().await.unwrap();

        assert!(!journal_entry_exists(&backend, 1));
        assert!(!journal_entry_exists(&backend, 2));
        let entry = journal_entry(&backend, 3);
        assert_eq!(entry.account_trie_diff.len(), 1);
        assert_eq!(
            entry.account_trie_diff[0].1,
            Some(vec![2]),
            "block 3's pre-image is what skipped block 2 staged in the same batch"
        );
    }

    /// A head rewound below finality without a finality update SHALL NOT leave layers
    /// above the head unjournaled, final or not: interrupted-batch recovery needs the
    /// newest entry above the head to name the block whose state is on disk.
    #[tokio::test]
    async fn layers_above_the_head_are_journaled_even_when_final() {
        let (store, backend, _dir) = journal_store();
        set_head_and_finalized(&backend, 2, 100);
        let shared = Nibbles::from_raw(&[0x0a, 0x0b], false);

        store_chain(&store, 6, &shared, Some(1));
        store.wait_for_persistence_idle().await.unwrap();

        for n in 1..=2 {
            assert!(
                !journal_entry_exists(&backend, n),
                "block {n} is final and not above the head"
            );
        }
        for n in 3..=5 {
            assert!(
                journal_entry_exists(&backend, n),
                "block {n} is above the head"
            );
        }
    }

    /// While older entries survive, every committed layer SHALL journal, final or not, so
    /// the newest entry keeps naming the block whose state is on disk and no surviving
    /// entry holds pre-images against a state the disk has moved past.
    #[tokio::test]
    async fn final_layers_are_journaled_while_older_entries_survive() {
        let (store, backend, _dir) = journal_store();
        seed_journal_entries(&backend, &[0]);
        set_head_and_finalized(&backend, 100, 100);
        let shared = Nibbles::from_raw(&[0x0a, 0x0b], false);

        store_chain(&store, 4, &shared, Some(1));
        store.wait_for_persistence_idle().await.unwrap();

        for n in 1..=3 {
            assert!(
                journal_entry_exists(&backend, n),
                "block {n} follows a surviving entry"
            );
        }
    }

    /// On an L2, which finalizes its head every block, every layer is final by the time
    /// it commits. The journal SHALL stay empty and finality pruning SHALL write no range
    /// delete.
    #[tokio::test]
    async fn chain_finalizing_its_head_writes_no_journal_and_no_range_deletes() {
        let (store, backend, ranges, _dir) = recording_store();
        let shared = Nibbles::from_raw(&[0x0a, 0x0b], false);

        let mut parent_hash = H256::zero();
        for number in 1..=20 {
            let (hash, _) = store_block_rewriting(&store, number, parent_hash, &shared, Some(4));
            store
                .forkchoice_update_inner(vec![], number, hash, None, Some(number))
                .await
                .unwrap();
            parent_hash = hash;
        }
        store.wait_for_persistence_idle().await.unwrap();

        for n in 1..=20 {
            assert!(
                !journal_entry_exists(&backend, n),
                "block {n} was final when committed"
            );
        }
        assert!(ranges.lock().unwrap().is_empty());
    }
}

#[cfg(test)]
mod merge_tests {
    use super::*;

    fn h256(b: u8) -> H256 {
        H256::from_low_u64_be(b as u64)
    }

    fn op(bn: BlockNumber, bh: H256, idx: Index) -> Vec<u8> {
        encode_tx_location_operand(bn, bh, idx)
    }

    fn decode(v: &[u8]) -> Vec<(BlockNumber, BlockHash, Index)> {
        <Vec<(BlockNumber, BlockHash, Index)>>::decode(v).unwrap()
    }

    #[test]
    fn single_operand_on_empty_base() {
        let out = tx_locations_merge(None, vec![op(100, h256(0x10), 0)]).unwrap();
        assert_eq!(decode(&out), vec![(100, h256(0x10), 0)]);
    }

    #[test]
    fn operand_appended_to_existing_base() {
        let base = vec![(100u64, h256(0x10), 0u64)].encode_to_vec();
        let out = tx_locations_merge(Some(&base), vec![op(101, h256(0x11), 5)]).unwrap();
        let mut got = decode(&out);
        got.sort();
        let mut want = vec![(100, h256(0x10), 0), (101, h256(0x11), 5)];
        want.sort();
        assert_eq!(got, want);
    }

    #[test]
    fn multiple_operands_combined() {
        let out = tx_locations_merge(
            None,
            vec![
                op(100, h256(0x10), 0),
                op(100, h256(0x11), 1),
                op(101, h256(0x12), 2),
            ],
        )
        .unwrap();
        assert_eq!(decode(&out).len(), 3);
    }

    #[test]
    fn same_block_hash_is_deduped() {
        // Two operands with the same block_hash: the later one replaces the earlier.
        let out =
            tx_locations_merge(None, vec![op(100, h256(0x10), 0), op(100, h256(0x10), 7)]).unwrap();
        assert_eq!(decode(&out), vec![(100, h256(0x10), 7)]);
    }

    #[test]
    fn malformed_operand_aborts_merge() {
        // Fail loud: a malformed operand must abort the merge (return None), not
        // silently drop it and commit a partial result.
        let out = tx_locations_merge(None, vec![vec![0xff, 0xff], op(100, h256(0x10), 0)]);
        assert!(out.is_none(), "merge must abort on a malformed operand");
    }

    #[test]
    fn malformed_base_value_aborts_merge() {
        let out = tx_locations_merge(Some(&[0xff, 0xff]), vec![op(100, h256(0x10), 0)]);
        assert!(out.is_none(), "merge must abort on a corrupt base value");
    }

    /// Regression for the associative-merge format bug: a PartialMerge result
    /// must be re-mergeable as an operand. RocksDB folds operands together
    /// without a base value during compaction, then feeds that result back into
    /// a later merge. If the operand format differed from the output format,
    /// the re-fed result would fail to decode and entries would be dropped
    /// (observed as 1664 silent drops during a compaction pass on mainnet).
    #[test]
    fn partial_merge_result_is_a_valid_operand() {
        // Step 1: PartialMerge — combine operands with NO base value.
        let partial =
            tx_locations_merge(None, vec![op(100, h256(0x10), 0), op(101, h256(0x11), 1)]).unwrap();

        // Step 2: the partial result is now itself an operand in a later merge,
        // on top of an existing base value. This is the path that used to drop
        // entries.
        let base = vec![(99u64, h256(0x09), 9u64)].encode_to_vec();
        let out = tx_locations_merge(Some(&base), vec![partial]).unwrap();

        let mut got = decode(&out);
        got.sort();
        let mut want = vec![
            (99, h256(0x09), 9),
            (100, h256(0x10), 0),
            (101, h256(0x11), 1),
        ];
        want.sort();
        assert_eq!(
            got, want,
            "no entries may be lost when re-merging a partial result"
        );
    }

    /// Operand and stored-value encodings must be byte-identical types, so a
    /// freshly-encoded operand round-trips through the value decoder.
    #[test]
    fn operand_encoding_matches_value_encoding() {
        let operand = op(100, h256(0x10), 3);
        // Decoding the operand as the stored Vec type must succeed.
        assert_eq!(decode(&operand), vec![(100, h256(0x10), 3)]);
    }

    /// Chained PartialMerges (operand-only folds applied repeatedly) stay valid.
    #[test]
    fn chained_partial_merges() {
        let p1 = tx_locations_merge(None, vec![op(1, h256(0x01), 0)]).unwrap();
        let p2 = tx_locations_merge(None, vec![p1, op(2, h256(0x02), 0)]).unwrap();
        let p3 = tx_locations_merge(None, vec![p2, op(3, h256(0x03), 0)]).unwrap();
        let out = tx_locations_merge(None, vec![p3]).unwrap();
        assert_eq!(decode(&out).len(), 3);
    }
}

#[cfg(test)]
mod backfill_write_tests {
    use super::*;
    use ethrex_common::types::{EIP1559Transaction, TxType};

    fn test_header(number: BlockNumber) -> BlockHeader {
        BlockHeader {
            number,
            ..Default::default()
        }
    }

    fn test_tx(nonce: u64) -> Transaction {
        Transaction::EIP1559Transaction(EIP1559Transaction {
            nonce,
            ..Default::default()
        })
    }

    fn test_receipt() -> Receipt {
        Receipt {
            tx_type: TxType::EIP1559,
            succeeded: true,
            cumulative_gas_used: 21_000,
            logs: vec![],
            payer: None,
            frame_receipts: None,
        }
    }

    /// `add_backfilled_blocks` writes the body + receipts + transaction index and
    /// lowers the frontier (`earliest_block_number`) in one shot; the indexed tx
    /// is then locatable for its (canonical) block.
    #[tokio::test]
    async fn writes_data_indexes_txs_and_lowers_frontier() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        store.update_earliest_block_number(100).await.unwrap();

        let header = test_header(99);
        let hash = header.hash();
        let tx = test_tx(7);
        let body = BlockBody {
            transactions: vec![tx.clone()],
            ommers: vec![],
            withdrawals: Some(vec![]),
        };
        // In production the header is already stored and canonical from snap
        // header backfill; mirror the canonical mapping so the tx-index lookup
        // (which is canonical-filtered) can resolve.
        store.add_block_headers(vec![header.clone()]).await.unwrap();
        store
            .forkchoice_update(vec![(99, hash)], 99, hash, None, None)
            .await
            .unwrap();

        store
            .add_backfilled_blocks(
                vec![BackfilledBlock {
                    header,
                    body,
                    receipts: vec![test_receipt()],
                    index_transactions: true,
                }],
                99,
            )
            .await
            .unwrap();

        assert_eq!(
            store.get_earliest_block_number().await.unwrap(),
            99,
            "frontier must be lowered atomically with the data write"
        );
        assert!(
            store.get_block_body_by_hash(hash).await.unwrap().is_some(),
            "body must be stored"
        );
        assert_eq!(
            store.get_receipts_for_block(&hash).await.unwrap().len(),
            1,
            "receipts must be stored"
        );
        assert_eq!(
            store
                .get_transaction_location(tx.hash(&NativeCrypto))
                .await
                .unwrap(),
            Some((99, hash, 0)),
            "indexed transaction must be locatable"
        );
    }

    /// With `index_transactions = false` (a block outside the
    /// `--history.transactions` horizon) the body and receipts are still written,
    /// but the transaction index is skipped.
    #[tokio::test]
    async fn skips_tx_index_when_disabled() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        store.update_earliest_block_number(100).await.unwrap();

        let header = test_header(99);
        let hash = header.hash();
        let tx = test_tx(7);
        let body = BlockBody {
            transactions: vec![tx.clone()],
            ommers: vec![],
            withdrawals: Some(vec![]),
        };
        store.add_block_headers(vec![header.clone()]).await.unwrap();
        store
            .forkchoice_update(vec![(99, hash)], 99, hash, None, None)
            .await
            .unwrap();

        store
            .add_backfilled_blocks(
                vec![BackfilledBlock {
                    header,
                    body,
                    receipts: vec![test_receipt()],
                    index_transactions: false,
                }],
                99,
            )
            .await
            .unwrap();

        assert!(
            store.get_block_body_by_hash(hash).await.unwrap().is_some(),
            "body must still be stored"
        );
        assert_eq!(
            store.get_receipts_for_block(&hash).await.unwrap().len(),
            1,
            "receipts must still be stored"
        );
        assert_eq!(
            store
                .get_transaction_location(tx.hash(&NativeCrypto))
                .await
                .unwrap(),
            None,
            "transaction index must be skipped when index_transactions is false"
        );
        assert_eq!(
            store.get_tx_index_floor().await.unwrap(),
            Some(100),
            "the tx index floor must rise above the unindexed block"
        );
    }

    #[tokio::test]
    async fn tx_index_floor_tracks_highest_unindexed_block() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        store.update_earliest_block_number(100).await.unwrap();
        let backfilled = |number: u64, index_transactions: bool| BackfilledBlock {
            header: test_header(number),
            body: BlockBody {
                transactions: vec![test_tx(number)],
                ommers: vec![],
                withdrawals: Some(vec![]),
            },
            receipts: vec![test_receipt()],
            index_transactions,
        };

        store
            .add_backfilled_blocks(
                vec![
                    backfilled(100, false),
                    backfilled(99, true),
                    backfilled(98, true),
                ],
                98,
            )
            .await
            .unwrap();
        assert_eq!(
            store.get_tx_index_floor().await.unwrap(),
            None,
            "the re-fetched frontier block must not raise the floor"
        );

        store
            .add_backfilled_blocks(vec![backfilled(97, true), backfilled(96, false)], 96)
            .await
            .unwrap();
        assert_eq!(store.get_tx_index_floor().await.unwrap(), Some(97));

        store
            .add_backfilled_blocks(vec![backfilled(95, false)], 95)
            .await
            .unwrap();
        assert_eq!(store.get_tx_index_floor().await.unwrap(), Some(97));

        // An empty block has nothing to index, so it does not raise the floor.
        let empty = BackfilledBlock {
            header: test_header(98),
            body: BlockBody {
                transactions: vec![],
                ommers: vec![],
                withdrawals: Some(vec![]),
            },
            receipts: vec![],
            index_transactions: false,
        };
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        store.update_earliest_block_number(99).await.unwrap();
        store
            .add_backfilled_blocks(vec![empty, backfilled(97, false)], 97)
            .await
            .unwrap();
        assert_eq!(store.get_tx_index_floor().await.unwrap(), Some(98));
    }

    /// End-to-end at the storage/RPC boundary: the getters the RPC handlers use
    /// (`get_block_body`, `get_transaction_by_hash`, `get_receipt`) return nothing
    /// for a headers-only (post-snap) block and real data after backfill.
    #[tokio::test]
    async fn historical_getters_transition_from_null_to_present() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        store.update_earliest_block_number(100).await.unwrap();

        let header = test_header(99);
        let hash = header.hash();
        let tx = test_tx(7);
        let tx_hash = tx.hash(&NativeCrypto);
        let body = BlockBody {
            transactions: vec![tx],
            ommers: vec![],
            withdrawals: Some(vec![]),
        };
        // Post-snap state: header stored and canonical, but no body/receipts.
        store.add_block_headers(vec![header.clone()]).await.unwrap();
        store
            .forkchoice_update(vec![(99, hash)], 99, hash, None, None)
            .await
            .unwrap();

        // Previously-null historical queries.
        assert!(
            store.get_block_body(99).await.unwrap().is_none(),
            "body absent before backfill"
        );
        assert!(
            store
                .get_transaction_by_hash(tx_hash)
                .await
                .unwrap()
                .is_none(),
            "tx unlocatable before backfill"
        );
        assert!(
            store.get_receipt(99, 0).await.unwrap().is_none(),
            "receipt absent before backfill"
        );

        store
            .add_backfilled_blocks(
                vec![BackfilledBlock {
                    header,
                    body,
                    receipts: vec![test_receipt()],
                    index_transactions: true,
                }],
                99,
            )
            .await
            .unwrap();

        // The same queries now return real data.
        assert!(
            store.get_block_body(99).await.unwrap().is_some(),
            "body present after backfill"
        );
        assert!(
            store
                .get_transaction_by_hash(tx_hash)
                .await
                .unwrap()
                .is_some(),
            "tx locatable after backfill"
        );
        assert!(
            store.get_receipt(99, 0).await.unwrap().is_some(),
            "receipt present after backfill"
        );
    }

    /// Backfill fills downward in batches; the frontier lowers after each batch,
    /// persists (doubling as the resume cursor), and leaves no gaps.
    #[tokio::test]
    async fn resume_fills_contiguously_without_gaps() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        store.update_earliest_block_number(100).await.unwrap();

        let make_batch = |range: std::ops::Range<u64>| -> Vec<BackfilledBlock> {
            range
                .rev()
                .map(|n| BackfilledBlock {
                    header: test_header(n),
                    body: BlockBody {
                        transactions: vec![],
                        ommers: vec![],
                        withdrawals: Some(vec![]),
                    },
                    receipts: vec![],
                    index_transactions: false,
                })
                .collect()
        };

        // Batch 1: fill [90, 99], lowering the frontier to 90.
        store
            .add_backfilled_blocks(make_batch(90..100), 90)
            .await
            .unwrap();
        assert_eq!(store.get_earliest_block_number().await.unwrap(), 90);

        // Simulate a restart: the task resumes from the persisted frontier.
        let resume_from = store.get_earliest_block_number().await.unwrap();
        assert_eq!(resume_from, 90, "resume reads the persisted frontier");

        // Batch 2: fill [80, 89], lowering the frontier to 80.
        store
            .add_backfilled_blocks(make_batch(80..90), 80)
            .await
            .unwrap();
        assert_eq!(store.get_earliest_block_number().await.unwrap(), 80);

        // No gaps: every block in [80, 99] has a stored body.
        for n in 80..100 {
            assert!(
                store
                    .get_block_body_by_hash(test_header(n).hash())
                    .await
                    .unwrap()
                    .is_some(),
                "block {n} must have a body (no gap left by resume)"
            );
        }
    }

    /// The index is asked about a block by hash, whether or not the block is canonical:
    /// a block is indexed when it is stored, before forkchoice makes it canonical.
    #[tokio::test]
    async fn a_stored_block_is_indexed_before_it_is_canonical() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let header = test_header(1);
        let hash = header.hash();
        let tx = test_tx(7);
        let tx_hash = tx.hash(&NativeCrypto);
        let body = BlockBody {
            transactions: vec![tx],
            ommers: vec![],
            withdrawals: Some(vec![]),
        };
        store.add_block(Block::new(header, body)).await.unwrap();

        assert_eq!(store.get_transaction_location(tx_hash).await.unwrap(), None);
        assert!(
            store
                .is_transaction_indexed_in(tx_hash, hash)
                .await
                .unwrap()
        );
        let other_block = test_header(2).hash();
        assert!(
            !store
                .is_transaction_indexed_in(tx_hash, other_block)
                .await
                .unwrap()
        );
        assert!(
            !store
                .is_transaction_indexed_in(test_tx(8).hash(&NativeCrypto), hash)
                .await
                .unwrap()
        );

        // A block still in the buffer, which is where a new payload waits to be flushed.
        let buffered_header = test_header(3);
        let buffered_hash = buffered_header.hash();
        let buffered_tx = test_tx(9);
        let buffered_tx_hash = buffered_tx.hash(&NativeCrypto);
        let buffered_body = BlockBody {
            transactions: vec![buffered_tx],
            ommers: vec![],
            withdrawals: Some(vec![]),
        };
        store.buffer_block_for_test(&Block::new(buffered_header, buffered_body));
        assert!(
            store
                .is_transaction_indexed_in(buffered_tx_hash, buffered_hash)
                .await
                .unwrap()
        );
    }

    /// Opening a database marks its history bounds as reconciled only when it is new.
    /// One that already holds a genesis may predate the bounds, and is left for the
    /// reconciliation to correct and mark.
    #[tokio::test]
    async fn only_a_new_database_starts_with_reconciled_history_bounds() {
        let mut new = Store::new("", EngineType::InMemory).expect("in-memory store");
        new.add_initial_state(Genesis::default()).await.unwrap();
        assert!(new.history_bounds_reconciled().await.unwrap());

        // The same genesis stored without the marker, as before the bounds were tracked.
        let mut existing = Store::new("", EngineType::InMemory).expect("in-memory store");
        let genesis_block = Genesis::default().get_block();
        let genesis_hash = genesis_block.hash();
        existing.add_block(genesis_block).await.unwrap();
        existing.update_earliest_block_number(0).await.unwrap();
        existing
            .forkchoice_update(vec![], 0, genesis_hash, None, None)
            .await
            .unwrap();
        existing
            .add_initial_state(Genesis::default())
            .await
            .unwrap();
        assert!(!existing.history_bounds_reconciled().await.unwrap());
    }
}

/// The schema-version guard runs before any backend is opened, so these tests need
/// a persistent `EngineType` but never touch RocksDB itself.
#[cfg(test)]
#[cfg(feature = "rocksdb")]
mod schema_version_guard_tests {
    use super::*;

    fn write_marker(dir: &Path, schema_version: u64) {
        let metadata = StoreMetadata::new(schema_version);
        std::fs::write(
            dir.join(STORE_METADATA_FILENAME),
            serde_json::to_string_pretty(&metadata).unwrap(),
        )
        .unwrap();
    }

    fn read_marker(dir: &Path) -> u64 {
        read_store_schema_version(dir).unwrap().unwrap()
    }

    #[test]
    fn a_database_ahead_of_the_binary_is_refused_and_left_untouched() {
        // The scenario behind this test: a datadir opened once by a newer build
        // (which stamps its own schema version) and then handed back to an older
        // one. The older build must refuse with a version error — not a
        // "migration failed" — and must not rewrite the marker, so the newer
        // build can still open the database.
        let dir = tempfile::tempdir().unwrap();
        let newer = STORE_SCHEMA_VERSION + 1;
        write_marker(dir.path(), newer);

        let result =
            Store::new_with_config(dir.path(), EngineType::RocksDB, StoreConfig::default());

        assert!(
            matches!(
                result,
                Err(StoreError::IncompatibleDBVersion { found, expected })
                    if found == newer && expected == STORE_SCHEMA_VERSION
            ),
            "expected IncompatibleDBVersion, got {:?}",
            result.err()
        );
        assert_eq!(read_marker(dir.path()), newer);
    }

    #[test]
    fn a_zero_schema_version_is_incompatible_not_a_failed_migration() {
        // No ethrex ever writes v0; the marker is corrupt. Nothing was migrated,
        // so the error must not claim a migration failed.
        let dir = tempfile::tempdir().unwrap();
        write_marker(dir.path(), 0);

        let result =
            Store::new_with_config(dir.path(), EngineType::RocksDB, StoreConfig::default());

        assert!(
            matches!(
                result,
                Err(StoreError::IncompatibleDBVersion { found: 0, expected })
                    if expected == STORE_SCHEMA_VERSION
            ),
            "expected IncompatibleDBVersion, got {:?}",
            result.err()
        );
    }
}

#[cfg(test)]
mod datadir_tests {
    use super::*;
    use std::fs;

    #[test]
    fn empty_dir_has_no_existing_db() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!dir_contains_legacy_db(dir.path()).unwrap());
    }

    #[test]
    fn dir_with_only_unrelated_files_has_no_existing_db() {
        // Regression for #5680: a JWT secret (or any unrelated file) in the
        // datadir must not be mistaken for an existing database.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("jwt.hex"), "0xdeadbeef").unwrap();
        fs::write(dir.path().join("LOG"), "noise").unwrap();
        assert!(!dir_contains_legacy_db(dir.path()).unwrap());
    }

    #[test]
    fn dir_with_rocksdb_markers_has_existing_db() {
        // A `CURRENT` file (and, separately, a `MANIFEST-*` file) marks a real DB.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("CURRENT"), "MANIFEST-000001\n").unwrap();
        assert!(dir_contains_legacy_db(dir.path()).unwrap());

        let dir2 = tempfile::tempdir().unwrap();
        fs::write(dir2.path().join("MANIFEST-000007"), "x").unwrap();
        assert!(dir_contains_legacy_db(dir2.path()).unwrap());
    }

    #[test]
    fn dir_with_marker_named_subdirectories_has_no_existing_db() {
        // A *directory* named like a marker file must not be mistaken for a DB;
        // RocksDB only ever visits these as plain files.
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("CURRENT")).unwrap();
        fs::create_dir(dir.path().join("MANIFEST-000001")).unwrap();
        assert!(!dir_contains_legacy_db(dir.path()).unwrap());
    }
}

#[cfg(test)]
mod flatkeyvalue_completeness_tests {
    use super::*;

    /// The `last_written` marker signals a finished FKV pass ONLY as the exact 1-byte
    /// `[0xff]` sentinel. This gates journal-backed deep reorgs, so the
    /// boundary must be exact: an unset marker, the initial all-zero frontier, and any
    /// mid-generation nibble path must all read as "not complete".
    #[test]
    fn only_the_one_byte_ff_sentinel_counts_as_complete() {
        // Complete: the durable completion sentinel the generator writes.
        assert!(Store::flatkeyvalue_generation_complete(Some(&[0xff])));

        // Not complete:
        assert!(!Store::flatkeyvalue_generation_complete(None)); // marker never written
        assert!(!Store::flatkeyvalue_generation_complete(Some(&[]))); // empty
        assert!(!Store::flatkeyvalue_generation_complete(Some(&[0u8; 64]))); // initial frontier
        assert!(!Store::flatkeyvalue_generation_complete(Some(&[0x0a; 64]))); // mid-gen nibble path
        // The in-memory frontier is expanded to all-0xff (64/131 bytes), but that is never
        // the durable marker; only the 1-byte form means complete, so these read false.
        assert!(!Store::flatkeyvalue_generation_complete(Some(&[0xff; 64])));
        assert!(!Store::flatkeyvalue_generation_complete(Some(&[
            0xff, 0xff
        ])));
    }
}

#[cfg(test)]
mod cgroup_memory_limit_tests {
    use super::*;
    use std::fs;

    /// Builds `<root>/<relative>` and writes `contents` into the `file` of every
    /// directory the map names, keyed by path relative to `root` ("" is the root).
    fn cgroup_tree(root: &Path, relative: &str, file: &str, limits: &[(&str, &str)]) {
        fs::create_dir_all(root.join(relative)).expect("create cgroup tree");
        for (dir, contents) in limits {
            fs::write(root.join(dir).join(file), contents).expect("write limit");
        }
    }

    /// A limit set on an ancestor cgroup (a systemd slice, a pod's parent) applies to
    /// the process, so it must be found even though the process's own cgroup is
    /// unlimited and the mount root reports `max`.
    #[test]
    fn ancestor_limit_applies() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        cgroup_tree(
            root,
            "system.slice/ethrex.service",
            "memory.max",
            &[("", "max"), ("system.slice", "4294967296")],
        );

        assert_eq!(
            cgroup_limit_up_to_root(root, "/system.slice/ethrex.service", "memory.max"),
            Some(4 * 1024 * 1024 * 1024)
        );
    }

    /// With limits at several levels the tightest one is what the kernel enforces.
    #[test]
    fn smallest_limit_in_the_chain_wins() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        cgroup_tree(
            root,
            "kubepods/pod123/container",
            "memory.max",
            &[
                ("kubepods", "8589934592"),
                ("kubepods/pod123", "2147483648"),
                ("kubepods/pod123/container", "4294967296"),
            ],
        );

        assert_eq!(
            cgroup_limit_up_to_root(root, "kubepods/pod123/container", "memory.max"),
            Some(2 * 1024 * 1024 * 1024)
        );
    }

    /// An unlimited chain is "unknown", not zero: v2 writes the literal `max` and v1 a
    /// sentinel near `u64::MAX`, and absent files must not count either.
    #[test]
    fn unlimited_chain_yields_no_limit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        cgroup_tree(root, "docker/abc", "memory.max", &[("", "max")]);

        assert_eq!(
            cgroup_limit_up_to_root(root, "docker/abc", "memory.max"),
            None
        );
        // A cgroup path that does not exist under this mount (a v1 controller that is
        // not mounted, a stale line in /proc/self/cgroup) reads as unknown too.
        assert_eq!(
            cgroup_limit_up_to_root(root, "not/here", "memory.max"),
            None
        );
    }

    /// The root cgroup is itself a level: a limit set there still applies.
    #[test]
    fn root_limit_applies_to_the_root_cgroup() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        cgroup_tree(root, "", "memory.limit_in_bytes", &[("", "536870912")]);

        assert_eq!(
            cgroup_limit_up_to_root(root, "/", "memory.limit_in_bytes"),
            Some(512 * 1024 * 1024)
        );
    }
}

#[cfg(test)]
mod in_memory_receipts_tests {
    use super::*;
    use ethrex_common::types::TxType;

    /// Receipts read back from the in-memory backend, the one `--datadir memory` uses:
    /// every receipt of the block from the requested index on, and none of the next
    /// block's.
    #[tokio::test]
    async fn in_memory_store_returns_every_receipt_of_a_block() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let receipt = |gas| Receipt::new(TxType::Legacy, true, gas, vec![]);
        let block = BlockHash::repeat_byte(1);
        let next_block = BlockHash::repeat_byte(2);
        store
            .add_receipts(block, vec![receipt(1), receipt(2), receipt(3)])
            .await
            .unwrap();
        store
            .add_receipts(next_block, vec![receipt(4)])
            .await
            .unwrap();

        let gas = |receipts: Vec<Receipt>| {
            receipts
                .iter()
                .map(|receipt| receipt.cumulative_gas_used)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            gas(store.get_receipts_for_block(&block).await.unwrap()),
            [1, 2, 3]
        );
        assert_eq!(
            gas(store
                .get_receipts_for_block_from_index(&block, 1, None)
                .await
                .unwrap()),
            [2, 3]
        );
        assert_eq!(
            gas(store
                .get_receipts_for_block_from_index(&block, 1, Some(1))
                .await
                .unwrap()),
            [2]
        );
        assert_eq!(
            gas(store.get_receipts_for_block(&next_block).await.unwrap()),
            [4]
        );
    }
}

#[cfg(test)]
mod witness_pruning_tests {
    use super::*;

    /// Storing a witness prunes those more than `MAX_WITNESSES` blocks behind it, in one
    /// pass: every block from the oldest kept one up to the threshold, every fork of those
    /// blocks, and nothing above the threshold.
    #[test]
    fn storing_a_witness_prunes_every_block_below_the_window() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let fork = BlockHash::repeat_byte;
        let store_at = |number: u64, hash: BlockHash| {
            store
                .store_witness(hash, number, ExecutionWitness::default())
                .unwrap()
        };
        let kept = |number: u64, hash: BlockHash| {
            store
                .get_witness_json_bytes(number, hash)
                .unwrap()
                .is_some()
        };

        for (number, hash) in [(2, fork(1)), (3, fork(1)), (3, fork(2)), (4, fork(1))] {
            store_at(number, hash);
        }
        // The first cleanup past the window only records where the next one starts,
        // block 2, without deleting anything.
        store_at(MAX_WITNESSES + 1, fork(1));
        assert!(kept(2, fork(1)) && kept(3, fork(1)) && kept(3, fork(2)) && kept(4, fork(1)));

        // The window now starts at block 4: blocks 2 and 3 go, both forks of block 3
        // included, and the scan stops at block 4.
        store_at(MAX_WITNESSES + 3, fork(1));
        assert!(!kept(2, fork(1)));
        assert!(!kept(3, fork(1)));
        assert!(!kept(3, fork(2)));
        assert!(kept(4, fork(1)));
        assert!(kept(MAX_WITNESSES + 1, fork(1)));
        assert!(kept(MAX_WITNESSES + 3, fork(1)));
    }
}

#[cfg(test)]
mod state_view_tests {
    use super::*;

    /// Writes `address` with `nonce` into the on-disk state trie at `root` and
    /// returns the new root. Like a commit, it rewrites the path-keyed disk in
    /// place, so the previous root's nodes are gone afterwards.
    fn write_account_nonce(store: &Store, root: H256, address: Address, nonce: u64) -> H256 {
        let mut trie = store.open_direct_state_trie(root).unwrap();
        let account = AccountState {
            nonce,
            ..Default::default()
        };
        trie.insert(
            hash_address_fixed(&address).as_bytes().to_vec(),
            account.encode_to_vec(),
        )
        .unwrap();
        trie.commit(&NativeCrypto).unwrap();
        trie.hash_no_commit(&NativeCrypto)
    }

    /// A `StateView` keeps reading the state it was checked against after a commit
    /// rewrites the disk under it, while the root itself is no longer held.
    fn state_view_is_pinned_across_a_commit(store: Store) {
        let address = Address::from_low_u64_be(0xabcd);
        let root = write_account_nonce(&store, EMPTY_TRIE_HASH, address, 1);
        let view = store
            .state_view(root)
            .unwrap()
            .expect("the state was just written");

        let newer_root = write_account_nonce(&store, root, address, 2);
        assert_ne!(newer_root, root);
        assert!(!store.has_state_root(root).unwrap());
        assert!(store.state_view(root).unwrap().is_none());
        assert_eq!(view.account_state(address).unwrap().unwrap().nonce, 1);
        let newer = store.state_view(newer_root).unwrap().unwrap();
        assert_eq!(newer.account_state(address).unwrap().unwrap().nonce, 2);
    }

    #[test]
    fn state_view_is_pinned_across_a_commit_in_memory() {
        state_view_is_pinned_across_a_commit(Store::new("", EngineType::InMemory).unwrap());
    }

    #[cfg(feature = "rocksdb")]
    #[test]
    fn state_view_is_pinned_across_a_commit_rocksdb() {
        let dir = tempfile::tempdir().unwrap();
        state_view_is_pinned_across_a_commit(Store::new(dir.path(), EngineType::RocksDB).unwrap());
    }

    #[test]
    fn parallel_storage_trie_merkleization_matches_sequential() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let mut updates = Vec::new();
        for i in 1..=24u64 {
            let mut added_storage = ethrex_common::seeded_hash::SeededHashMap::default();
            for s in 1..=8u64 {
                added_storage.insert(H256::from_low_u64_be(s), U256::from(i * 100 + s));
            }
            updates.push(AccountUpdate {
                address: Address::from_low_u64_be(i),
                removed: false,
                info: Some(AccountInfo {
                    nonce: i,
                    balance: U256::from(i * 1000),
                    code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                }),
                code: None,
                added_storage,
                removed_storage: false,
            });
        }

        // Parallel path (24 unique accounts with storage updates).
        let mut par_trie = store.open_state_trie(EMPTY_TRIE_HASH).unwrap();
        let par_res = store
            .apply_account_updates_from_trie_batch(&mut par_trie, &updates)
            .unwrap();

        // Force sequential path by applying one account at a time onto an identical trie.
        let mut seq_trie = store.open_state_trie(EMPTY_TRIE_HASH).unwrap();
        let mut seq_root = EMPTY_TRIE_HASH;
        for u in &updates {
            let step = store
                .apply_account_updates_from_trie_batch(&mut seq_trie, std::iter::once(u))
                .unwrap();
            seq_root = step.state_trie_hash;
        }

        assert_eq!(par_res.state_trie_hash, seq_root);
        assert_eq!(par_res.storage_updates.len(), 24);
    }

    #[test]
    fn backend_read_metrics_skips_trie_layer_cache_hits() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let addr_disk = Address::from_low_u64_be(0x1111);
        let disk_root = write_account_nonce(&store, EMPTY_TRIE_HASH, addr_disk, 7);

        let scope = ethrex_common::utils::backend_read_metrics::Scope::enter();
        let on_disk = store
            .get_account_state_by_root(disk_root, addr_disk)
            .unwrap()
            .expect("disk account present");
        assert_eq!(on_disk.nonce, 7);
        let (_disk_slow, disk_total) = scope.take();
        assert!(
            disk_total >= 1,
            "on-disk trie walk must record backing-store reads"
        );

        // Batches read a layer chain through to the state on disk, so the cached layer below is
        // built on a store whose disk holds its parent, the empty state.
        let store = Store::new("", EngineType::InMemory).unwrap();
        let addr_cached = Address::from_low_u64_be(0x2222);
        let slot = H256::from_low_u64_be(0x3333);
        let mut added_storage = ethrex_common::seeded_hash::SeededHashMap::default();
        added_storage.insert(slot, U256::from(99));
        let update = AccountUpdate {
            address: addr_cached,
            removed: false,
            info: Some(AccountInfo {
                nonce: 9,
                balance: U256::from(100),
                code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            }),
            code: None,
            added_storage,
            removed_storage: false,
        };
        let mut trie = store.open_state_trie(EMPTY_TRIE_HASH).unwrap();
        let list = store
            .apply_account_updates_from_trie_batch(&mut trie, std::iter::once(&update))
            .unwrap();
        let cached_root = list.state_trie_hash;
        let new_layer: Vec<(Nibbles, Vec<u8>)> = list
            .storage_updates
            .into_iter()
            .flat_map(|(account_hash, nodes)| {
                nodes
                    .into_iter()
                    .map(move |(path, node)| (apply_prefix(Some(account_hash), path), node))
            })
            .chain(list.state_updates)
            .collect();
        {
            let mut guard = store.trie_cache.write().unwrap();
            let mut updated = (**guard).clone();
            updated.put_batch(
                EMPTY_TRIE_HASH,
                cached_root,
                1,
                H256::from_low_u64_be(1),
                new_layer,
            );
            *guard = Arc::new(updated);
        }

        let _ = scope.take();
        let cached_acct = store
            .get_account_state_by_root(cached_root, addr_cached)
            .unwrap()
            .expect("cached account present");
        assert_eq!(cached_acct.nonce, 9);
        let cached_slot = store
            .get_storage_at_root_with_known_storage_root(
                cached_root,
                hash_address_fixed(&addr_cached),
                cached_acct.storage_root,
                slot,
            )
            .unwrap();
        assert_eq!(cached_slot, Some(U256::from(99)));
        let (_cached_slow, cached_total) = scope.take();
        assert_eq!(
            cached_total, 0,
            "in-memory TrieLayerCache account and storage walks must record 0 backing-store reads"
        );

        // Batch fallback trie walks that prove absent keys purely from `TrieLayerCache`
        // must also report 0 backend reads.
        let absent_addr = Address::from_low_u64_be(0x9999);
        let absent_slot = H256::from_low_u64_be(0x8888);
        let (acct_vals, acct_counts) = store
            .get_account_states_batch_by_root_counted(cached_root, &[addr_cached, absent_addr])
            .unwrap();
        assert!(acct_vals[0].is_some());
        assert!(acct_vals[1].is_none());
        assert_eq!(
            acct_counts,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
            "cache-only account batch trie fallback must record 0 backend reads"
        );

        let (slot_vals, slot_counts) = store
            .get_storage_values_batch_by_root_counted(
                cached_root,
                &[
                    (
                        hash_address_fixed(&addr_cached),
                        cached_acct.storage_root,
                        slot,
                    ),
                    (
                        hash_address_fixed(&addr_cached),
                        cached_acct.storage_root,
                        absent_slot,
                    ),
                ],
            )
            .unwrap();
        assert_eq!(slot_vals, vec![Some(U256::from(99)), None]);
        assert_eq!(
            slot_counts,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
            "cache-only storage batch trie fallback must record 0 backend reads"
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod trie_commit_tests {
    use super::*;
    use crate::layering::prefixed_storage_leaf_key;

    /// A state root and its root node, as the state trie keeps it at the empty path: a leaf
    /// that `tag` picks.
    pub(super) fn state_root_node(tag: u8) -> (H256, Vec<u8>) {
        let node = Node::from(ethrex_trie::node::LeafNode {
            partial: Nibbles::from_bytes(&[tag; 32]),
            value: vec![tag; 8],
        });
        (
            node.compute_hash(&NativeCrypto).finalize(&NativeCrypto),
            node.encode_to_vec(),
        )
    }

    /// A state of one account with one slot, on disk, and the empty state that removed it.
    struct EmptiedState {
        store: Store,
        _dir: tempfile::TempDir,
        replaced: H256,
        address: Address,
        slot: H256,
        storage_root: H256,
    }

    /// Commits the empty state that removes the only account of the state on disk, from a layer
    /// that carries the empty root's `RLP_NULL` at the empty path. With `serial_writer` the
    /// serial state writer builds that layer; otherwise it is built here by hand as the parallel
    /// state writer emits it: the account's leaf deleted and `RLP_NULL` at the empty path. Neither
    /// deletes the account's flat storage rows, so its slot stays in the flat tables.
    fn commit_empty_state(serial_writer: bool) -> EmptiedState {
        let address = Address::from_low_u64_be(0x1111);
        let hashed = hash_address_fixed(&address);
        let slot = H256::from_low_u64_be(1);
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let mut tx = backend.begin_write().unwrap();
        tx.put(MISC_VALUES, b"last_written", &[0xff]).unwrap();
        tx.commit().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend,
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();
        let mut storage = store
            .open_direct_storage_trie(hashed, EMPTY_TRIE_HASH)
            .unwrap();
        storage
            .insert(
                hash_key_fixed(&slot).to_vec(),
                U256::from(7).encode_to_vec(),
            )
            .unwrap();
        storage.commit(&NativeCrypto).unwrap();
        let storage_root = storage.hash_no_commit(&NativeCrypto);
        let mut trie = store.open_direct_state_trie(EMPTY_TRIE_HASH).unwrap();
        let account = AccountState {
            nonce: 1,
            storage_root,
            ..Default::default()
        };
        trie.insert(hashed.as_bytes().to_vec(), account.encode_to_vec())
            .unwrap();
        trie.commit(&NativeCrypto).unwrap();
        let replaced = trie.hash_no_commit(&NativeCrypto);
        assert_eq!(
            store
                .get_storage_values_batch_by_root(replaced, &[(hashed, storage_root, slot)])
                .unwrap(),
            vec![Some(U256::from(7))]
        );

        let nodes = if serial_writer {
            let removal = AccountUpdate::removed(address);
            let mut trie = store.open_state_trie(replaced).unwrap();
            let list = store
                .apply_account_updates_from_trie_batch(&mut trie, std::iter::once(&removal))
                .unwrap();
            assert_eq!(list.state_trie_hash, EMPTY_TRIE_HASH);
            list.state_updates
        } else {
            vec![
                (Nibbles::from_bytes(hashed.as_bytes()), Vec::new()),
                (Nibbles::default(), vec![RLP_NULL]),
            ]
        };
        {
            let mut cache = (**store.trie_cache.read().unwrap()).clone();
            cache.put_batch(replaced, EMPTY_TRIE_HASH, 1, H256::repeat_byte(1), nodes);
            *store.trie_cache.write().unwrap() = Arc::new(cache);
        }
        let trie = store.trie_cache.read().unwrap().clone();
        commit_to_disk(
            store.backend.as_ref(),
            &store.flatkeyvalue_control_tx,
            &store.trie_cache,
            &store.trie_commits,
            &trie,
            EMPTY_TRIE_HASH,
            false,
        )
        .unwrap();
        let read = store.backend.begin_read().unwrap();
        assert_eq!(
            read.get(ACCOUNT_TRIE_NODES, &[]).unwrap(),
            Some(vec![RLP_NULL]),
            "serial writer: {serial_writer}"
        );
        assert!(
            read.get(
                STORAGE_FLATKEYVALUE,
                &prefixed_storage_leaf_key(&hashed, &hash_key_fixed(&slot))
            )
            .unwrap()
            .is_some(),
            "the removed account's slot is no longer in the flat tables"
        );
        EmptiedState {
            store,
            _dir: dir,
            replaced,
            address,
            slot,
            storage_root,
        }
    }

    /// A committed empty state SHALL read as empty through both batch reads and the single-key
    /// storage read, though the flat tables still hold the slot of the account it removed, and
    /// the state it replaced SHALL be rejected.
    #[test]
    fn batches_read_a_committed_empty_state_and_reject_the_state_it_replaced() {
        for serial_writer in [false, true] {
            let emptied = commit_empty_state(serial_writer);
            let (store, address, slot) = (&emptied.store, emptied.address, emptied.slot);
            let hashed = hash_address_fixed(&address);
            assert_eq!(
                store
                    .get_account_states_batch_by_root(EMPTY_TRIE_HASH, &[address])
                    .unwrap(),
                vec![None]
            );
            assert_eq!(
                store
                    .get_storage_values_batch_by_root(
                        EMPTY_TRIE_HASH,
                        &[
                            (hashed, emptied.storage_root, slot),
                            (hashed, EMPTY_TRIE_HASH, slot)
                        ]
                    )
                    .unwrap(),
                vec![None, None],
                "serial writer: {serial_writer}"
            );
            assert_eq!(
                store
                    .get_storage_at_root_with_known_storage_root(
                        EMPTY_TRIE_HASH,
                        hashed,
                        emptied.storage_root,
                        slot
                    )
                    .unwrap(),
                None,
                "serial writer: {serial_writer}"
            );
            assert!(
                store
                    .get_account_states_batch_by_root(emptied.replaced, &[address])
                    .is_err()
            );
            assert!(
                store
                    .get_storage_values_batch_by_root(
                        emptied.replaced,
                        &[(hashed, emptied.storage_root, slot)]
                    )
                    .is_err()
            );
        }
    }

    /// Once an empty state is committed, the root checks SHALL find it and SHALL NOT find the
    /// state it replaced, instead of failing on the `RLP_NULL` the disk keeps for it.
    #[test]
    fn root_checks_find_a_committed_empty_state_and_not_the_state_it_replaced() {
        for serial_writer in [false, true] {
            let emptied = commit_empty_state(serial_writer);
            let store = &emptied.store;
            assert!(store.has_state_root(EMPTY_TRIE_HASH).unwrap());
            assert!(!store.has_state_root(emptied.replaced).unwrap());
            assert!(store.state_view(EMPTY_TRIE_HASH).unwrap().is_some());
            assert!(store.state_view(emptied.replaced).unwrap().is_none());
        }
    }

    /// An account created again on top of a committed empty state SHALL read none of the slots
    /// its removal left in the flat tables, through the batch and the single-key read that both
    /// take its storage root, which is empty.
    #[test]
    fn a_recreated_account_reads_no_slot_its_removal_left_behind() {
        let emptied = commit_empty_state(true);
        let (store, address, slot) = (&emptied.store, emptied.address, emptied.slot);
        let hashed = hash_address_fixed(&address);
        let creation = AccountUpdate {
            address,
            info: Some(AccountInfo {
                nonce: 1,
                balance: U256::from(5),
                code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            }),
            ..Default::default()
        };
        let mut trie = store.open_state_trie(EMPTY_TRIE_HASH).unwrap();
        let list = store
            .apply_account_updates_from_trie_batch(&mut trie, std::iter::once(&creation))
            .unwrap();
        let recreated = list.state_trie_hash;
        {
            let mut cache = (**store.trie_cache.read().unwrap()).clone();
            cache.put_batch(
                EMPTY_TRIE_HASH,
                recreated,
                2,
                H256::repeat_byte(2),
                list.state_updates,
            );
            *store.trie_cache.write().unwrap() = Arc::new(cache);
        }
        let accounts = store
            .get_account_states_batch_by_root(recreated, &[address])
            .unwrap();
        assert_eq!(
            accounts[0].as_ref().map(|account| account.storage_root),
            Some(EMPTY_TRIE_HASH)
        );
        assert_eq!(
            store
                .get_storage_values_batch_by_root(recreated, &[(hashed, EMPTY_TRIE_HASH, slot)])
                .unwrap(),
            vec![None]
        );
        assert_eq!(
            store
                .get_storage_at_root_with_known_storage_root(
                    recreated,
                    hashed,
                    EMPTY_TRIE_HASH,
                    slot
                )
                .unwrap(),
            None
        );
    }

    /// A commit SHALL be marked from before its first write: on a backend that shows each
    /// write at once, a batch at the state the commit moves disk past waits for the commit
    /// instead of reading the half-written disk, and then fails, as the disk no longer holds
    /// that state.
    #[test]
    fn a_commit_is_marked_before_its_first_write() {
        let (base, base_node) = state_root_node(0x0b);
        let (committed, committed_node) = state_root_node(0x0c);
        let middle = H256::repeat_byte(0x0d);
        let account = H256::repeat_byte(0x0a);
        let slot = H256::from_low_u64_be(1);
        let flat_key = prefixed_storage_leaf_key(&account, &hash_key_fixed(&slot));
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let mut tx = backend.begin_write().unwrap();
        tx.put(MISC_VALUES, b"last_written", &[0xff]).unwrap();
        tx.put(ACCOUNT_TRIE_NODES, &[], &base_node).unwrap();
        tx.put(
            STORAGE_FLATKEYVALUE,
            &flat_key,
            &U256::from(1).encode_to_vec(),
        )
        .unwrap();
        tx.commit().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend,
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();
        {
            let mut cache = (**store.trie_cache.read().unwrap()).clone();
            // The older layer holds only the slot, so the commit writes the slot first.
            cache.put_batch(
                base,
                middle,
                1,
                H256::repeat_byte(1),
                vec![(
                    Nibbles::from_hex(flat_key.to_vec()),
                    U256::from(2).encode_to_vec(),
                )],
            );
            cache.put_batch(
                middle,
                committed,
                2,
                H256::repeat_byte(2),
                vec![(Nibbles::default(), committed_node)],
            );
            *store.trie_cache.write().unwrap() = Arc::new(cache);
        }

        let reader = Arc::new(Mutex::new(None));
        {
            let (reader, store) = (Arc::clone(&reader), store.clone());
            COMMIT_WROTE_A_KEY.set(Some(Box::new(move || {
                let read = std::thread::spawn(move || {
                    store.get_storage_values_batch_by_root(base, &[(account, H256::zero(), slot)])
                });
                std::thread::sleep(std::time::Duration::from_millis(200));
                let finished = read.is_finished();
                *reader.lock().unwrap() = Some(read);
                assert!(
                    !finished,
                    "a batch read the disk while a commit was writing to it"
                );
            })));
        }
        let trie = store.trie_cache.read().unwrap().clone();
        commit_to_disk(
            store.backend.as_ref(),
            &store.flatkeyvalue_control_tx,
            &store.trie_cache,
            &store.trie_commits,
            &trie,
            committed,
            false,
        )
        .unwrap();
        let read = reader
            .lock()
            .unwrap()
            .take()
            .expect("the commit wrote nothing");
        assert!(read.join().unwrap().is_err());
    }

    /// A binding SHALL hold only while the commit marker stays put: when a commit ends and
    /// another begins in between, the binding fails even if the read root's chain passes
    /// through the second commit's root, and the marker reports each commit's root together
    /// with its own generation.
    #[test]
    fn a_commit_handing_over_to_another_invalidates_a_binding() {
        let commits = TrieCommits::default();
        let (first, second) = (H256::repeat_byte(0x0a), H256::repeat_byte(0x0b));
        let idle = commits.marker();
        assert!(idle.binds_one_state(commits.marker(), |_| false));

        let committing_first = commits.begin(first);
        let start = commits.marker();
        assert_eq!(start.committing, first);
        assert!(!start.generation.is_multiple_of(2));
        assert!(start.binds_one_state(commits.marker(), |root| root == first));
        assert!(!start.binds_one_state(commits.marker(), |root| root == second));
        assert!(!idle.binds_one_state(start, |_| true));

        drop(committing_first);
        let committing_second = commits.begin(second);
        let end = commits.marker();
        assert_eq!(end.committing, second);
        assert!(!start.binds_one_state(end, |root| root == second));
        drop(committing_second);
        assert!(!start.binds_one_state(commits.marker(), |_| true));
        assert!(commits.marker().generation.is_multiple_of(2));
    }
}

/// A storage wipe (an account destroyed, or destroyed and re-created) restarts the account's
/// storage trie from the empty root. The slots it drops SHALL read as absent afterwards
/// through every storage read, in the layer cache and once committed, including after the
/// account's storage trie is non-empty again.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod wiped_storage_tests {
    use super::*;
    use crate::layering::{TrieWrapper, prefixed_storage_leaf_key};
    use proptest::prelude::*;
    use std::collections::BTreeMap;

    /// A store whose flat tables are complete, so every read takes its flat path.
    fn fkv_store() -> (Store, tempfile::TempDir) {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let mut tx = backend.begin_write().unwrap();
        tx.put(MISC_VALUES, b"last_written", &[0xff]).unwrap();
        tx.commit().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend,
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();
        (store, dir)
    }

    /// Writes `address` with `slots` straight to disk, flat rows included, as the state of
    /// a previously committed block. Returns that state's root.
    fn seed(store: &Store, address: Address, slots: &[(H256, u64)]) -> H256 {
        let hashed = hash_address_fixed(&address);
        let mut storage = store
            .open_direct_storage_trie(hashed, EMPTY_TRIE_HASH)
            .unwrap();
        for (slot, value) in slots {
            storage
                .insert(
                    hash_key_fixed(slot).to_vec(),
                    U256::from(*value).encode_to_vec(),
                )
                .unwrap();
        }
        storage.commit(&NativeCrypto).unwrap();
        let account = AccountState {
            nonce: 1,
            storage_root: storage.hash_no_commit(&NativeCrypto),
            ..Default::default()
        };
        let mut trie = store.open_direct_state_trie(EMPTY_TRIE_HASH).unwrap();
        trie.insert(hashed.as_bytes().to_vec(), account.encode_to_vec())
            .unwrap();
        trie.commit(&NativeCrypto).unwrap();
        trie.hash_no_commit(&NativeCrypto)
    }

    /// Applies `updates` on `parent` through the production write path and installs the
    /// result as the layer of block `number`, as the persist worker does. Returns its root.
    fn apply_layer(store: &Store, parent: H256, number: u64, updates: &[AccountUpdate]) -> H256 {
        let mut trie = store.open_state_trie(parent).unwrap();
        let list = store
            .apply_account_updates_from_trie_batch(&mut trie, updates.iter())
            .unwrap();
        let root = list.state_trie_hash;
        let nodes: Vec<_> = list
            .storage_updates
            .into_iter()
            .flat_map(|(hashed, nodes)| {
                nodes
                    .into_iter()
                    .map(move |(path, node)| (apply_prefix(Some(hashed), path), node))
            })
            .chain(list.state_updates)
            .collect();
        let mut cache = (**store.trie_cache.read().unwrap()).clone();
        cache.put_batch(parent, root, number, H256::from_low_u64_be(number), nodes);
        *store.trie_cache.write().unwrap() = Arc::new(cache);
        root
    }

    /// Commits every layer up to `root` to disk.
    fn commit(store: &Store, root: H256) {
        let trie = store.trie_cache.read().unwrap().clone();
        commit_to_disk(
            store.backend.as_ref(),
            &store.flatkeyvalue_control_tx,
            &store.trie_cache,
            &store.trie_commits,
            &trie,
            root,
            false,
        )
        .unwrap();
    }

    /// The oracle: the account and slot read by walking the tries from `state_root`
    /// through the layer cache and the trie nodes on disk, never the flat tables.
    fn trie_read(
        store: &Store,
        state_root: H256,
        address: Address,
        slot: H256,
    ) -> (H256, Option<U256>) {
        let hashed = hash_address_fixed(&address);
        let cache = store.trie_cache.read().unwrap().clone();
        let state = Trie::open(
            Box::new(TrieWrapper::new(
                state_root,
                cache.clone(),
                Box::new(BackendTrieDB::new_for_accounts(store.backend.clone(), vec![]).unwrap()),
                None,
            )),
            state_root,
        );
        let Some(encoded) = state.get(hashed.as_bytes()).unwrap() else {
            return (EMPTY_TRIE_HASH, None);
        };
        let storage_root = AccountState::decode(&encoded).unwrap().storage_root;
        let storage = Trie::open(
            Box::new(TrieWrapper::new(
                state_root,
                cache,
                Box::new(BackendTrieDB::new_for_storages(store.backend.clone(), vec![]).unwrap()),
                Some(hashed),
            )),
            storage_root,
        );
        let value = storage
            .get(&hash_key_fixed(&slot))
            .unwrap()
            .map(|rlp| U256::decode(&rlp).unwrap());
        (storage_root, value)
    }

    /// Asserts every storage read of `slot` agrees with the oracle and with `expected`.
    fn assert_reads(
        store: &Store,
        state_root: H256,
        address: Address,
        slot: H256,
        expected: Option<U256>,
        context: &str,
    ) {
        let hashed = hash_address_fixed(&address);
        let (storage_root, oracle) = trie_read(store, state_root, address, slot);
        assert_eq!(
            oracle, expected,
            "trie oracle disagrees with the model: {context}"
        );
        assert_eq!(
            store
                .get_storage_at_root(state_root, address, slot)
                .unwrap(),
            expected,
            "get_storage_at_root: {context}"
        );
        assert_eq!(
            store
                .get_storage_at_root_with_known_storage_root(state_root, hashed, storage_root, slot)
                .unwrap(),
            expected,
            "get_storage_at_root_with_known_storage_root: {context}"
        );
        assert_eq!(
            store
                .get_storage_values_batch_by_root(state_root, &[(hashed, storage_root, slot)])
                .unwrap(),
            vec![expected],
            "get_storage_values_batch_by_root: {context}"
        );
        assert_eq!(
            store
                .state_view(state_root)
                .unwrap()
                .unwrap()
                .storage_at(address, slot)
                .unwrap(),
            expected,
            "StateView::storage_at: {context}"
        );
    }

    fn flat_row(store: &Store, address: Address, slot: H256) -> Option<Vec<u8>> {
        store
            .backend
            .begin_read()
            .unwrap()
            .get(
                STORAGE_FLATKEYVALUE,
                &prefixed_storage_leaf_key(&hash_address_fixed(&address), &hash_key_fixed(&slot)),
            )
            .unwrap()
    }

    fn info(nonce: u64) -> Option<AccountInfo> {
        Some(AccountInfo {
            nonce,
            ..Default::default()
        })
    }

    /// One update wipes the account's storage and writes one of its slots again, as a
    /// destroy and re-create in one block does. The other slot SHALL read as absent, from
    /// the layer and once committed, and its flat row SHALL be gone.
    #[test]
    fn a_wipe_that_rewrites_a_slot_drops_the_other() {
        let (store, _dir) = fkv_store();
        let address = Address::from_low_u64_be(0x2222);
        let (a, b) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
        let base = seed(&store, address, &[(a, 7), (b, 8)]);
        assert_reads(&store, base, address, a, Some(U256::from(7)), "seeded");

        let mut update = AccountUpdate::new(address);
        update.removed_storage = true;
        update.info = info(1);
        update.added_storage.insert(b, U256::from(9));
        let root = apply_layer(&store, base, 1, &[update]);

        assert_reads(&store, root, address, a, None, "wiped slot, layer");
        assert_reads(
            &store,
            root,
            address,
            b,
            Some(U256::from(9)),
            "rewritten slot, layer",
        );
        commit(&store, root);
        assert_reads(&store, root, address, a, None, "wiped slot, committed");
        assert_reads(
            &store,
            root,
            address,
            b,
            Some(U256::from(9)),
            "rewritten slot, committed",
        );
        assert_eq!(
            flat_row(&store, address, a),
            None,
            "the wiped slot's flat row is left"
        );
    }

    /// An account is removed (a SELFDESTRUCT before Cancun) and re-created with storage by a
    /// later block (a CREATE2 to the same address). The slot it does not write again SHALL
    /// read as absent, whether the removal is still a layer or already committed.
    #[test]
    fn a_removed_account_recreated_later_reads_no_old_slot() {
        for commit_removal_first in [false, true] {
            let (store, _dir) = fkv_store();
            let address = Address::from_low_u64_be(0x3333);
            let (a, b) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
            let base = seed(&store, address, &[(a, 7), (b, 8)]);

            let removed = apply_layer(&store, base, 1, &[AccountUpdate::removed(address)]);
            if commit_removal_first {
                commit(&store, removed);
            }
            assert_reads(&store, removed, address, a, None, "removed");

            let mut recreation = AccountUpdate::new(address);
            recreation.info = info(1);
            recreation.added_storage.insert(b, U256::from(9));
            let recreated = apply_layer(&store, removed, 2, &[recreation]);
            let context = format!("recreated, removal committed first: {commit_removal_first}");
            assert_reads(&store, recreated, address, a, None, &context);
            assert_reads(&store, recreated, address, b, Some(U256::from(9)), &context);
            commit(&store, recreated);
            assert_reads(&store, recreated, address, a, None, &context);
            assert_eq!(flat_row(&store, address, a), None, "{context}");
        }
    }

    /// A database written before wipes deleted their slots keeps flat rows for accounts
    /// that no longer exist or whose storage is empty. The single-slot read SHALL NOT serve
    /// them, as the batch read and the read with a known root already do not.
    #[test]
    fn a_flat_row_left_by_an_old_wipe_is_not_read_for_an_account_without_storage() {
        let (store, _dir) = fkv_store();
        let (gone, bare) = (
            Address::from_low_u64_be(0x4444),
            Address::from_low_u64_be(0x5555),
        );
        let slot = H256::from_low_u64_be(1);
        let base = seed(&store, bare, &[]);
        let mut tx = store.backend.begin_write().unwrap();
        for address in [gone, bare] {
            tx.put(
                STORAGE_FLATKEYVALUE,
                &prefixed_storage_leaf_key(&hash_address_fixed(&address), &hash_key_fixed(&slot)),
                &U256::from(7).encode_to_vec(),
            )
            .unwrap();
        }
        tx.commit().unwrap();
        assert_reads(&store, base, gone, slot, None, "absent account");
        assert_reads(&store, base, bare, slot, None, "account with empty storage");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for address in [gone, bare] {
            let proof = runtime
                .block_on(store.get_account_proof(base, address, &[slot]))
                .unwrap()
                .unwrap();
            assert_eq!(
                proof.storage_proof[0].value,
                U256::zero(),
                "eth_getProof value"
            );
        }
    }

    fn plant_flat_row(store: &Store, address: Address, slot: H256, value: u64) {
        let mut tx = store.backend.begin_write().unwrap();
        tx.put(
            STORAGE_FLATKEYVALUE,
            &prefixed_storage_leaf_key(&hash_address_fixed(&address), &hash_key_fixed(&slot)),
            &U256::from(value).encode_to_vec(),
        )
        .unwrap();
        tx.commit().unwrap();
    }

    /// A database written before wipes deleted their slots keeps the flat rows of an
    /// account destroyed then. When a later block re-creates the account with storage, its
    /// storage starts from the empty root, so the layer SHALL hide the old rows and its
    /// commit SHALL delete them, whether or not the account still exists in between.
    #[test]
    fn a_legacy_flat_row_is_dropped_when_its_account_gets_storage_again() {
        for account_exists in [false, true] {
            let (store, _dir) = fkv_store();
            let address = Address::from_low_u64_be(0x6666);
            let (stale, fresh) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
            let base = if account_exists {
                seed(&store, address, &[])
            } else {
                seed(&store, Address::from_low_u64_be(0x7777), &[])
            };
            plant_flat_row(&store, address, stale, 7);
            let context = format!("account exists before: {account_exists}");

            let mut recreation = AccountUpdate::new(address);
            recreation.info = info(2);
            recreation.added_storage.insert(fresh, U256::from(9));
            let root = apply_layer(&store, base, 1, &[recreation]);
            assert_reads(&store, root, address, stale, None, &context);
            assert_reads(&store, root, address, fresh, Some(U256::from(9)), &context);
            commit(&store, root);
            assert_reads(&store, root, address, stale, None, &context);
            assert_reads(&store, root, address, fresh, Some(U256::from(9)), &context);
            assert_eq!(flat_row(&store, address, stale), None, "{context}");
        }
    }

    /// `eth_getProof` SHALL return the value its proof proves: a flat row the storage trie
    /// does not hold, left by a wipe committed before wipes deleted rows, is not it.
    #[test]
    fn a_storage_proof_value_comes_from_the_trie_not_a_legacy_flat_row() {
        let (store, _dir) = fkv_store();
        let address = Address::from_low_u64_be(0x8888);
        let (kept, stale) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
        let base = seed(&store, address, &[(kept, 5)]);
        plant_flat_row(&store, address, stale, 7);
        let proof = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(store.get_account_proof(base, address, &[kept, stale]))
            .unwrap()
            .unwrap();
        assert_eq!(proof.storage_proof[0].value, U256::from(5));
        assert_eq!(proof.storage_proof[1].value, U256::zero());
    }

    /// The updates a caller passes for one block may name an address several times, in
    /// order. Each SHALL apply on top of the ones before it, a removal or wipe dropping the
    /// slots before it, as if the updates were merged into one.
    #[test]
    fn several_updates_to_one_address_in_one_batch_apply_in_order() {
        let address = Address::from_low_u64_be(0x9999);
        let other = Address::from_low_u64_be(0xaaaa);
        let slot = |n: u64| H256::from_low_u64_be(n);
        let write = |pairs: &[(u64, u64)], wipe: bool| {
            let mut update = AccountUpdate::new(address);
            update.info = info(1);
            update.removed_storage = wipe;
            for (s, v) in pairs {
                update.added_storage.insert(slot(*s), U256::from(*v));
            }
            update
        };
        let mut other_write = AccountUpdate::new(other);
        other_write.info = info(1);
        other_write.added_storage.insert(slot(1), U256::from(1));
        // A name, the updates in order, and the slots that remain, with their values.
        type Case = (&'static str, Vec<AccountUpdate>, Vec<(u64, u64)>);
        let cases: Vec<Case> = vec![
            (
                "writes",
                vec![write(&[(1, 1)], false), write(&[(3, 3), (2, 0)], false)],
                vec![(1, 1), (3, 3)],
            ),
            (
                "writes around a wipe",
                vec![
                    write(&[(1, 1)], false),
                    write(&[(3, 3)], false),
                    write(&[(4, 4)], true),
                    write(&[(5, 5), (1, 6)], false),
                ],
                vec![(1, 6), (4, 4), (5, 5)],
            ),
            (
                "a removal and a re-creation",
                vec![
                    write(&[(1, 1)], false),
                    AccountUpdate::removed(address),
                    write(&[(3, 3)], false),
                ],
                vec![(3, 3)],
            ),
            (
                "a removal last",
                vec![write(&[(1, 1)], false), AccountUpdate::removed(address)],
                vec![],
            ),
        ];
        for (name, updates, expected) in cases {
            let merged = updates
                .iter()
                .cloned()
                .reduce(|mut merged, update| {
                    merged.merge(update);
                    merged
                })
                .unwrap();
            // The reference: the merged update, on the same state, in a store of its own.
            let (reference, _reference_dir) = fkv_store();
            let reference_base = seed(&reference, address, &[(slot(1), 7), (slot(2), 8)]);
            let reference_root = apply_layer(
                &reference,
                reference_base,
                1,
                &[merged, other_write.clone()],
            );

            let (store, _dir) = fkv_store();
            let base = seed(&store, address, &[(slot(1), 7), (slot(2), 8)]);
            let mut batch = updates.clone();
            // A second account keeps the batch off the single-account path.
            batch.push(other_write.clone());
            let root = apply_layer(&store, base, 1, &batch);
            assert_eq!(root, reference_root, "{name}: state root");
            for committed in [false, true] {
                if committed {
                    commit(&store, root);
                }
                for s in 1..=5 {
                    let value = expected
                        .iter()
                        .find(|(slot, _)| *slot == s)
                        .map(|(_, v)| U256::from(*v));
                    let context = format!("{name}, slot {s}, committed: {committed}");
                    assert_reads(&store, root, address, slot(s), value, &context);
                    if committed {
                        assert_eq!(
                            flat_row(&store, address, slot(s)).is_some(),
                            value.is_some(),
                            "{context}: flat row"
                        );
                    }
                }
            }
        }
    }

    /// A deep reorg unwinds committed blocks through their journal entries. Across a block
    /// that wiped storage, and across a reconciliation that wipes, the unwound state SHALL
    /// read the slots the wipe dropped, through the overlay and once the new chain's first
    /// block commits it to disk with its flat rows.
    #[test]
    fn a_deep_reorg_across_a_wipe_restores_the_wiped_slots() {
        let (store, _dir) = fkv_store();
        let address = Address::from_low_u64_be(0xbbbb);
        let slot = |n: u64| H256::from_low_u64_be(n);
        let reads = |root: H256, expected: &[(u64, Option<u64>)], context: &str| {
            // A reconciliation across a wipe has the flat tables regenerated.
            wait_generated(&store);
            for (s, value) in expected {
                assert_reads(
                    &store,
                    root,
                    address,
                    slot(*s),
                    value.map(U256::from),
                    &format!("{context}, slot {s}"),
                );
                assert_eq!(
                    flat_row(&store, address, slot(*s)).is_some(),
                    value.is_some(),
                    "{context}, slot {s}: flat row"
                );
            }
        };
        let block = |parent: H256, number: u64, clock: u64, update: Option<AccountUpdate>| {
            let mut tick = AccountUpdate::new(Address::from_low_u64_be(CLOCK));
            tick.info = info(clock);
            let updates: Vec<_> = update.into_iter().chain([tick]).collect();
            let root = apply_layer(&store, parent, number, &updates);
            commit(&store, root);
            root
        };
        let write = |pairs: &[(u64, u64)], wipe: bool| {
            let mut update = AccountUpdate::new(address);
            update.info = info(1);
            update.removed_storage = wipe;
            for (s, v) in pairs {
                update.added_storage.insert(slot(*s), U256::from(*v));
            }
            Some(update)
        };
        let hash = |n: BlockNumber| Some(H256::from_low_u64_be(n));

        let pivot = seed(&store, address, &[(slot(1), 7), (slot(2), 8)]);
        // Old chain: block 1 wipes and keeps slot 2 only. Disk keeps only the newest state,
        // so reads go to the head.
        let old_1 = block(pivot, 1, 1, write(&[(2, 9)], true));
        let old_2 = block(old_1, 2, 2, None);
        reads(old_2, &[(1, None), (2, Some(9))], "old chain");

        // Unwind both blocks: the pivot has both slots again.
        store.install_overlay_for_reorg(2, 1, hash).unwrap();
        for (s, value) in [(1, 7), (2, 8)] {
            assert_reads(
                &store,
                pivot,
                address,
                slot(s),
                Some(U256::from(value)),
                "pivot",
            );
        }
        // The new chain's block 1 wipes too, keeping slot 3 only: the bridge must not put
        // the pivot's slots back.
        let new_1 = block(pivot, 1, 101, write(&[(3, 3)], true));
        reads(
            new_1,
            &[(1, None), (2, None), (3, Some(3))],
            "reconciliation that wipes",
        );
        // Then a block that wipes again, and one more on top.
        let new_2 = block(new_1, 2, 102, write(&[(4, 4)], true));
        let new_3 = block(new_2, 3, 103, None);
        reads(new_3, &[(3, None), (4, Some(4))], "second wipe");

        // Unwind the normal wipe: slot 3 comes back.
        store.install_overlay_for_reorg(3, 2, hash).unwrap();
        let other_2 = block(new_1, 2, 202, None);
        reads(
            other_2,
            &[(1, None), (2, None), (3, Some(3)), (4, None)],
            "unwound a normal wipe",
        );

        // Unwind the reconciliation's wipe too: back to the pivot's slots.
        store.install_overlay_for_reorg(2, 1, hash).unwrap();
        let other_1 = block(pivot, 1, 301, None);
        reads(
            other_1,
            &[(1, Some(7)), (2, Some(8)), (3, None), (4, None)],
            "unwound the reconciliation's wipe",
        );
    }

    /// A commit stops the flat-key-value generator before reading its frontier. Once the stop
    /// returns, the generator SHALL write nothing until it is told to continue, and a second
    /// stop while it is parked SHALL NOT end it.
    #[test]
    fn a_stopped_generator_writes_nothing_until_it_continues() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend.clone(),
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();
        let mut trie = store.open_direct_state_trie(EMPTY_TRIE_HASH).unwrap();
        for n in 0..60_000u64 {
            let state = AccountState {
                nonce: n,
                ..Default::default()
            };
            trie.insert(
                hash_address_fixed(&Address::from_low_u64_be(n))
                    .as_bytes()
                    .to_vec(),
                state.encode_to_vec(),
            )
            .unwrap();
        }
        trie.commit(&NativeCrypto).unwrap();

        let progress = || {
            let view = backend.begin_read().unwrap();
            let frontier = view
                .get(MISC_VALUES, b"last_written")
                .unwrap()
                .unwrap_or_default();
            let rows = view
                .prefix_iterator(ACCOUNT_FLATKEYVALUE, &[])
                .unwrap()
                .count();
            (frontier, rows)
        };
        store.generate_flatkeyvalue().unwrap();
        let started = std::time::Instant::now();
        while progress().1 == 0 {
            assert!(started.elapsed() < std::time::Duration::from_secs(30));
            std::thread::yield_now();
        }
        for _ in 0..3 {
            store.flatkeyvalue_control_tx.stop();
            let parked = progress();
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert_eq!(progress(), parked, "the generator wrote after it stopped");
        }
        // Fails only if the generator already finished, and with it its thread.
        let _ = store.generate_flatkeyvalue();
        let started = std::time::Instant::now();
        while !store.flatkeyvalue_fully_generated().unwrap() {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(60),
                "the generator did not finish after a stop while parked"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(progress().1, 60_000);
    }

    /// Execution preloads the storage tries it reads for the witness. A destroy and
    /// re-create in the block then writes into an empty storage trie, not the preloaded one:
    /// the witness path SHALL compute the batch path's state root and storage.
    #[test]
    fn the_witness_path_writes_a_wiped_account_into_an_empty_storage_trie() {
        let (store, _dir) = fkv_store();
        let address = Address::from_low_u64_be(0xcccc);
        let hashed = hash_address_fixed(&address);
        let (a, b) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
        let base = seed(&store, address, &[(a, 7), (b, 8)]);
        let old_root = trie_read(&store, base, address, a).0;

        let mut update = AccountUpdate::new(address);
        update.info = info(1);
        update.removed_storage = true;
        update.added_storage.insert(b, U256::from(9));

        let mut expected_trie = store.open_state_trie(base).unwrap();
        let expected = store
            .apply_account_updates_from_trie_batch(&mut expected_trie, [&update])
            .unwrap();

        let mut storage_tries = StorageTries::default();
        let (witness, preloaded) =
            TrieLogger::open_trie(store.open_storage_trie(hashed, base, old_root).unwrap());
        assert!(preloaded.get(&hash_key_fixed(&a)).unwrap().is_some());
        storage_tries.insert(address, (witness, preloaded));
        let (_, list) = store
            .apply_account_updates_from_trie_with_witness(
                store.open_state_trie(base).unwrap(),
                &[update],
                storage_tries,
            )
            .unwrap();
        assert_eq!(list.state_trie_hash, expected.state_trie_hash);
    }

    /// Waits until the flat-key-value generator has finished.
    fn wait_generated(store: &Store) {
        let started = std::time::Instant::now();
        while !store.flatkeyvalue_fully_generated().unwrap() {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(60),
                "the flat tables were not regenerated"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    fn journal_entry(store: &Store, number: BlockNumber) -> JournalEntry {
        let bytes = store
            .backend
            .begin_read()
            .unwrap()
            .get(STATE_HISTORY, &number.to_be_bytes())
            .unwrap()
            .unwrap();
        JournalEntry::decode(&bytes).unwrap()
    }

    /// A wipe SHALL cost the commit what the layer writes, not what the account held: its
    /// rows go in one range delete, and the journal entry records the key they start at
    /// instead of their values.
    #[test]
    fn a_wipe_journals_no_row_of_the_storage_it_drops() {
        let (store, _dir) = fkv_store();
        let address = Address::from_low_u64_be(0xdddd);
        let slots: Vec<(H256, u64)> = (1..=2_000u64)
            .map(|n| (H256::from_low_u64_be(n), n))
            .collect();
        let base = seed(&store, address, &slots);
        let kept = H256::from_low_u64_be(5_000);

        let mut update = AccountUpdate::new(address);
        update.info = info(1);
        update.removed_storage = true;
        update.added_storage.insert(kept, U256::from(1));
        let root = apply_layer(&store, base, 1, &[update]);
        commit(&store, root);

        let entry = journal_entry(&store, 1);
        assert!(
            entry.storage_flat_diff.len() <= 1,
            "the wipe journaled {} flat storage rows",
            entry.storage_flat_diff.len()
        );
        assert_eq!(
            entry.flat_unjournaled_after,
            Some(account_leaf_key(&hash_address_fixed(&address)).to_vec())
        );
        for (slot, _) in slots.iter().step_by(97) {
            assert_eq!(flat_row(&store, address, *slot), None);
        }
        assert_reads(&store, root, address, kept, Some(U256::from(1)), "kept");
        assert_reads(&store, root, address, slots[0].0, None, "dropped");
    }

    /// The generator resumes from its frontier. When a commit removed the account the
    /// frontier stopped in, the next account's storage SHALL be generated from its first
    /// slot, not from the removed account's storage cursor.
    #[test]
    fn the_generator_resumes_past_a_removed_account_from_the_next_ones_first_slot() {
        let (store, _dir) = fkv_store();
        let address = Address::from_low_u64_be(0xeeee);
        let slots: Vec<(H256, u64)> = (1..=40u64).map(|n| (H256::from_low_u64_be(n), n)).collect();
        seed(&store, address, &slots);
        store.backend.clear_table(STORAGE_FLATKEYVALUE).unwrap();
        // A frontier inside the storage of an account before every other, which no longer
        // exists, past every slot path.
        let mut frontier = vec![0u8; 64];
        frontier.extend([16, 17]);
        frontier.extend([0x0f; 64]);
        frontier.push(16);
        let mut tx = store.backend.begin_write().unwrap();
        tx.put(MISC_VALUES, b"last_written", &frontier).unwrap();
        tx.commit().unwrap();
        store
            .flatkeyvalue_control_tx
            .reload_frontier(store.backend.as_ref())
            .unwrap();

        store.generate_flatkeyvalue().unwrap();
        wait_generated(&store);
        for (slot, value) in &slots {
            assert_eq!(
                flat_row(&store, address, *slot),
                Some(U256::from(*value).encode_to_vec()),
                "slot {slot:?} was skipped"
            );
        }
    }

    /// A wipe committed while the flat tables are still generated, past the frontier, is
    /// journaled without the flat rows the generator writes later. A deep reorg that unwinds
    /// it once generation is done SHALL leave the flat tables agreeing with the pivot's trie:
    /// the reconciliation has them regenerated from the unjournaled key.
    #[test]
    fn a_deep_reorg_across_a_wipe_committed_during_generation_regenerates_its_rows() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        // Generation started, before every account.
        let frontier = account_leaf_key(&H256::zero()).to_vec();
        let mut tx = backend.begin_write().unwrap();
        tx.put(MISC_VALUES, b"last_written", &frontier).unwrap();
        tx.commit().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend,
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();
        let address = Address::from_low_u64_be(0xffff);
        let slot = |n: u64| H256::from_low_u64_be(n);
        let pivot = seed(&store, address, &[(slot(1), 7), (slot(2), 8)]);
        store.backend.clear_table(STORAGE_FLATKEYVALUE).unwrap();
        store.backend.clear_table(ACCOUNT_FLATKEYVALUE).unwrap();
        let block = |parent: H256, number: u64, clock: u64, update: Option<AccountUpdate>| {
            let mut tick = AccountUpdate::new(Address::from_low_u64_be(CLOCK));
            tick.info = info(clock);
            let updates: Vec<_> = update.into_iter().chain([tick]).collect();
            let root = apply_layer(&store, parent, number, &updates);
            commit(&store, root);
            root
        };

        let mut wipe = AccountUpdate::new(address);
        wipe.info = info(1);
        wipe.removed_storage = true;
        wipe.added_storage.insert(slot(2), U256::from(9));
        let old_1 = block(pivot, 1, 1, Some(wipe));
        assert_eq!(
            journal_entry(&store, 1).flat_unjournaled_after,
            Some(frontier)
        );
        let old_2 = block(old_1, 2, 2, None);
        store.generate_flatkeyvalue().unwrap();
        wait_generated(&store);
        assert_eq!(flat_row(&store, address, slot(1)), None);
        assert_reads(&store, old_2, address, slot(2), Some(U256::from(9)), "old");

        store
            .install_overlay_for_reorg(2, 1, |n| Some(H256::from_low_u64_be(n)))
            .unwrap();
        let new_1 = block(pivot, 1, 101, None);
        for committed_rows in [false, true] {
            if committed_rows {
                wait_generated(&store);
            }
            let context = format!("after the reorg, regenerated: {committed_rows}");
            assert_reads(
                &store,
                new_1,
                address,
                slot(1),
                Some(U256::from(7)),
                &context,
            );
            assert_reads(
                &store,
                new_1,
                address,
                slot(2),
                Some(U256::from(8)),
                &context,
            );
        }
        assert_eq!(
            flat_row(&store, address, slot(1)),
            Some(U256::from(7).encode_to_vec())
        );
        assert_eq!(
            flat_row(&store, address, slot(2)),
            Some(U256::from(8).encode_to_vec())
        );
    }

    /// A database where a contract was destroyed before Cancun and redeployed, both by an
    /// earlier binary, holds flat rows for slots the new contract never wrote. Starting on a
    /// chain with forks before Cancun SHALL have the flat tables regenerated once, after the
    /// v4 → v5 migration marked them, reads walking the trie meanwhile; a chain that starts
    /// at Cancun keeps them, and a database the migration did not mark is left alone.
    #[test]
    fn flat_tables_from_before_the_fix_are_regenerated_on_chains_with_pre_cancun_forks() {
        for (cancun_time, regenerates) in [(Some(100), true), (None, true), (Some(0), false)] {
            let (mut store, _dir) = fkv_store();
            store.chain_config.cancun_time = cancun_time;
            let address = Address::from_low_u64_be(0x1234);
            let (kept, stale) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
            let root = seed(&store, address, &[(kept, 5)]);
            plant_flat_row(&store, address, stale, 7);
            // The premise: the flat tables serve the stale row.
            assert_eq!(
                store.get_storage_at_root(root, address, stale).unwrap(),
                Some(U256::from(7))
            );

            // Not marked: a database this binary created.
            store
                .regenerate_flat_tables_from_before_wipe_fix(0)
                .unwrap();
            assert!(store.flatkeyvalue_fully_generated().unwrap());
            crate::migrations::MIGRATIONS[3](store.backend.as_ref()).unwrap();
            store
                .regenerate_flat_tables_from_before_wipe_fix(0)
                .unwrap();
            let context = format!("cancun at {cancun_time:?}");
            if !regenerates {
                assert!(store.flatkeyvalue_fully_generated().unwrap(), "{context}");
                assert!(flat_row(&store, address, stale).is_some(), "{context}");
                continue;
            }
            assert_reads(&store, root, address, stale, None, &context);
            assert_reads(&store, root, address, kept, Some(U256::from(5)), &context);
            store.generate_flatkeyvalue().unwrap();
            wait_generated(&store);
            assert_reads(&store, root, address, stale, None, &context);
            assert_reads(&store, root, address, kept, Some(U256::from(5)), &context);
            assert_eq!(flat_row(&store, address, stale), None, "{context}");

            // Once only.
            plant_flat_row(&store, address, stale, 7);
            store
                .regenerate_flat_tables_from_before_wipe_fix(0)
                .unwrap();
            assert!(store.flatkeyvalue_fully_generated().unwrap(), "{context}");
        }
    }

    /// A commit writes disk before it drops the layers it wrote from the cache. A state
    /// view taken in between, at the root of a layer older than the committed one, SHALL NOT
    /// read through that layer into the newer disk: the root is not held then.
    #[test]
    fn a_state_view_does_not_pair_an_older_layer_with_a_newer_disk() {
        let (store, _dir) = fkv_store();
        let address = Address::from_low_u64_be(0x4321);
        let slot = H256::from_low_u64_be(1);
        let base = seed(&store, address, &[(slot, 7)]);
        let mut tick = AccountUpdate::new(Address::from_low_u64_be(CLOCK));
        tick.info = info(1);
        let older = apply_layer(&store, base, 1, &[tick]);
        let mut wipe = AccountUpdate::new(address);
        wipe.info = info(1);
        wipe.removed_storage = true;
        wipe.added_storage
            .insert(H256::from_low_u64_be(2), U256::from(2));
        let newer = apply_layer(&store, older, 2, &[wipe]);

        // The cache a reader cloned before the commit swapped it, with the disk after it.
        let before = store.trie_cache.read().unwrap().clone();
        commit(&store, newer);
        *store.trie_cache.write().unwrap() = before;

        if let Some(view) = store.state_view(older).unwrap() {
            assert_eq!(
                view.storage_at(address, slot).unwrap(),
                Some(U256::from(7)),
                "the older root read the newer disk"
            );
        }
        let view = store.state_view(newer).unwrap().unwrap();
        assert_eq!(view.storage_at(address, slot).unwrap(), None);
    }

    /// The old chain wrote a slot without a wipe; the new chain's first block wipes the
    /// account. The reconciliation SHALL NOT write the pivot's rows of the account back
    /// through the overlay's bridge.
    #[test]
    fn a_reconciliation_that_wipes_drops_the_pivot_rows_the_bridge_carries() {
        let (store, _dir) = fkv_store();
        let address = Address::from_low_u64_be(0x5678);
        let slot = |n: u64| H256::from_low_u64_be(n);
        let pivot = seed(&store, address, &[(slot(1), 7), (slot(2), 8)]);
        let block = |parent: H256, number: u64, clock: u64, update: Option<AccountUpdate>| {
            let mut tick = AccountUpdate::new(Address::from_low_u64_be(CLOCK));
            tick.info = info(clock);
            let updates: Vec<_> = update.into_iter().chain([tick]).collect();
            let root = apply_layer(&store, parent, number, &updates);
            commit(&store, root);
            root
        };
        let mut write = AccountUpdate::new(address);
        write.info = info(1);
        write.added_storage.insert(slot(1), U256::from(1));
        let old_1 = block(pivot, 1, 1, Some(write));
        block(old_1, 2, 2, None);

        store
            .install_overlay_for_reorg(2, 1, |n| Some(H256::from_low_u64_be(n)))
            .unwrap();
        let mut wipe = AccountUpdate::new(address);
        wipe.info = info(1);
        wipe.removed_storage = true;
        wipe.added_storage.insert(slot(3), U256::from(3));
        let new_1 = block(pivot, 1, 101, Some(wipe));
        wait_generated(&store);
        for (s, value) in [(1, None), (2, None), (3, Some(3u64))] {
            let context = format!("slot {s}");
            assert_reads(
                &store,
                new_1,
                address,
                slot(s),
                value.map(U256::from),
                &context,
            );
            assert_eq!(
                flat_row(&store, address, slot(s)).is_some(),
                value.is_some(),
                "{context}: flat row"
            );
        }
    }

    /// The old chain cleared every slot of an account without a wipe, so disk holds no row of
    /// it; the new chain's first block wipes it, dropping the pivot's rows the overlay
    /// restored. A second deep reorg back to the pivot SHALL read the pivot's slots again.
    #[test]
    fn a_second_reorg_restores_pivot_slots_a_reconciliation_wipe_dropped() {
        let (store, _dir) = fkv_store();
        let address = Address::from_low_u64_be(0x6789);
        let slot = |n: u64| H256::from_low_u64_be(n);
        let pivot = seed(&store, address, &[(slot(1), 7), (slot(2), 8)]);
        let block = |parent: H256, number: u64, clock: u64, update: Option<AccountUpdate>| {
            let mut tick = AccountUpdate::new(Address::from_low_u64_be(CLOCK));
            tick.info = info(clock);
            let updates: Vec<_> = update.into_iter().chain([tick]).collect();
            let root = apply_layer(&store, parent, number, &updates);
            commit(&store, root);
            root
        };
        let mut clear = AccountUpdate::new(address);
        clear.info = info(1);
        clear.added_storage.insert(slot(1), U256::zero());
        clear.added_storage.insert(slot(2), U256::zero());
        let old_1 = block(pivot, 1, 1, Some(clear));
        block(old_1, 2, 2, None);
        wait_generated(&store);

        store
            .install_overlay_for_reorg(2, 1, |n| Some(H256::from_low_u64_be(n)))
            .unwrap();
        let mut wipe = AccountUpdate::new(address);
        wipe.info = info(1);
        wipe.removed_storage = true;
        wipe.added_storage.insert(slot(3), U256::from(3));
        let new_1 = block(pivot, 1, 101, Some(wipe));
        block(new_1, 2, 102, None);
        wait_generated(&store);

        store
            .install_overlay_for_reorg(2, 1, |n| Some(H256::from_low_u64_be(n)))
            .unwrap();
        let other_1 = block(pivot, 1, 201, None);
        wait_generated(&store);
        for (s, value) in [(1, Some(7u64)), (2, Some(8)), (3, None)] {
            let context = format!("slot {s}");
            assert_reads(
                &store,
                other_1,
                address,
                slot(s),
                value.map(U256::from),
                &context,
            );
            assert_eq!(
                flat_row(&store, address, slot(s)).is_some(),
                value.is_some(),
                "{context}: flat row"
            );
        }
    }

    /// A read that found the flat tables complete, and reads disk after a reconciliation
    /// dropped the rows past a lowered frontier, SHALL NOT report the slot or account as
    /// absent: it is read again, through the trie.
    #[test]
    fn a_fast_read_overlapping_a_frontier_reset_reads_again_through_the_trie() {
        let (store, _dir) = fkv_store();
        let address = Address::from_low_u64_be(0x789a);
        let slot = H256::from_low_u64_be(1);
        let root = seed(&store, address, &[(slot, 7)]);
        let account_hash = hash_address_fixed(&address);
        let storage_root = store
            .get_account_state_by_root(root, address)
            .unwrap()
            .unwrap()
            .storage_root;
        // What a reconciliation that regenerates from the first key does to the store.
        let reset = || {
            let store = store.clone();
            Box::new(move || {
                let ctl = &store.flatkeyvalue_control_tx;
                ctl.stop();
                ctl.lower_frontier(&flat_regeneration_frontier(&[]))
                    .unwrap();
                let mut tx = store.backend.begin_write().unwrap();
                tx.delete_range(ACCOUNT_FLATKEYVALUE, &[0], &[0xff])
                    .unwrap();
                tx.delete_range(STORAGE_FLATKEYVALUE, &[0], &[0xff])
                    .unwrap();
                tx.put(MISC_VALUES, b"last_written", &[0; 64]).unwrap();
                tx.commit().unwrap();
                ctl.bump_epoch();
            }) as Box<dyn FnOnce()>
        };
        let regenerate = || {
            store.generate_flatkeyvalue().unwrap();
            wait_generated(&store);
        };

        FLAT_FAST_READ_TRUSTED.set(Some(reset()));
        assert_eq!(
            store
                .get_storage_at_root_with_known_storage_root(root, account_hash, storage_root, slot)
                .unwrap(),
            Some(U256::from(7))
        );
        assert!(FLAT_FAST_READ_TRUSTED.take().is_none(), "no fast read ran");
        regenerate();

        FLAT_FAST_READ_TRUSTED.set(Some(reset()));
        assert!(
            store
                .get_account_state_by_root(root, address)
                .unwrap()
                .is_some()
        );
        assert!(FLAT_FAST_READ_TRUSTED.take().is_none(), "no fast read ran");
    }

    const SLOTS: u64 = 4;
    const ACCOUNTS: u64 = 2;
    /// Bumped every block so no two blocks share a state root.
    const CLOCK: u64 = 0xc10c;

    #[derive(Clone, Debug)]
    enum Op {
        /// Writes `(slot, value)` pairs; a zero value removes the slot.
        Write(u64, Vec<(u64, u64)>),
        /// Wipes the account's storage and writes the pairs: destroy and re-create.
        Wipe(u64, Vec<(u64, u64)>),
        /// Removes the account: SELFDESTRUCT before Cancun.
        Remove(u64),
    }

    #[derive(Clone, Debug)]
    enum Step {
        /// One block of operations, applied in order; an account may repeat.
        Block(Vec<Op>),
        /// Commits every layer.
        CommitAll,
        /// Commits every layer but the newest.
        CommitAllButNewest,
        /// Commits every layer, unwinds that many committed blocks by a deep reorg, and
        /// builds and commits the new chain's first block, of these operations.
        Reorg(u64, Vec<Op>),
    }

    fn writes() -> impl Strategy<Value = Vec<(u64, u64)>> {
        prop::collection::vec((0..SLOTS, 0..4u64), 0..4)
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            3 => (0..ACCOUNTS, writes()).prop_map(|(a, w)| Op::Write(a, w)),
            2 => (0..ACCOUNTS, writes()).prop_map(|(a, w)| Op::Wipe(a, w)),
            1 => (0..ACCOUNTS).prop_map(Op::Remove),
        ]
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            6 => prop::collection::vec(op(), 1..4).prop_map(Step::Block),
            1 => Just(Step::CommitAll),
            1 => Just(Step::CommitAllButNewest),
            1 => (1..4u64, prop::collection::vec(op(), 0..3))
                .prop_map(|(depth, ops)| Step::Reorg(depth, ops)),
        ]
    }

    type Model = BTreeMap<u64, Option<BTreeMap<u64, U256>>>;

    /// The updates of one block of `ops`, applied to `model` in order.
    fn block_updates(model: &mut Model, ops: &[Op], clock: u64) -> Vec<AccountUpdate> {
        let mut updates = Vec::new();
        for op in ops {
            let update = match op {
                Op::Write(index, pairs) | Op::Wipe(index, pairs) => {
                    let mut update = AccountUpdate::new(account(*index));
                    update.info = info(1);
                    let entry = model.entry(*index).or_default();
                    let wipe = matches!(op, Op::Wipe(..)) || entry.is_none();
                    update.removed_storage = matches!(op, Op::Wipe(..));
                    let slots = entry.get_or_insert_with(BTreeMap::new);
                    if wipe {
                        slots.clear();
                    }
                    for (s, v) in pairs {
                        update.added_storage.insert(slot(*s), U256::from(*v));
                        if *v == 0 {
                            slots.remove(s);
                        } else {
                            slots.insert(*s, U256::from(*v));
                        }
                    }
                    update
                }
                Op::Remove(index) => {
                    model.insert(*index, None);
                    AccountUpdate::removed(account(*index))
                }
            };
            updates.push(update);
        }
        let mut tick = AccountUpdate::new(Address::from_low_u64_be(CLOCK));
        tick.info = info(clock);
        updates.push(tick);
        updates
    }

    fn account(index: u64) -> Address {
        Address::from_low_u64_be(0x1000 + index)
    }

    fn slot(index: u64) -> H256 {
        H256::from_low_u64_be(index + 1)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(96))]

        /// Any sequence of writes, wipes, removals and commits SHALL leave every storage
        /// read agreeing with the trie, and with a model of the state.
        #[test]
        fn storage_reads_follow_the_trie_across_wipes(steps in prop::collection::vec(step(), 1..14)) {
            let (store, _dir) = fkv_store();
            // Every account starts with every slot set, all on disk with their flat rows.
            let mut model: BTreeMap<u64, Option<BTreeMap<u64, U256>>> = BTreeMap::new();
            let mut root = {
                let mut trie = store.open_direct_state_trie(EMPTY_TRIE_HASH).unwrap();
                for index in 0..ACCOUNTS {
                    let hashed = hash_address_fixed(&account(index));
                    let mut storage = store.open_direct_storage_trie(hashed, EMPTY_TRIE_HASH).unwrap();
                    let mut slots = BTreeMap::new();
                    for s in 0..SLOTS {
                        let value = U256::from(100 + index * 10 + s);
                        storage.insert(hash_key_fixed(&slot(s)).to_vec(), value.encode_to_vec()).unwrap();
                        slots.insert(s, value);
                    }
                    storage.commit(&NativeCrypto).unwrap();
                    let state = AccountState { nonce: 1, storage_root: storage.hash_no_commit(&NativeCrypto), ..Default::default() };
                    trie.insert(hashed.as_bytes().to_vec(), state.encode_to_vec()).unwrap();
                    model.insert(index, Some(slots));
                }
                trie.commit(&NativeCrypto).unwrap();
                trie.hash_no_commit(&NativeCrypto)
            };
            let mut layers: Vec<H256> = Vec::new();
            let mut number = 0u64;
            // Bumped every block, so no two blocks, of either chain, share a state root.
            let mut clock = 0u64;
            // The root and model of every block of the chain, by number.
            let mut chain: Vec<(H256, Model)> = vec![(root, model.clone())];
            for (i, step) in steps.iter().enumerate() {
                match step {
                    Step::Block(ops) => {
                        number += 1;
                        clock += 1;
                        let updates = block_updates(&mut model, ops, clock);
                        root = apply_layer(&store, root, number, &updates);
                        layers.push(root);
                        chain.push((root, model.clone()));
                    }
                    Step::CommitAll => {
                        if let Some(&newest) = layers.last() {
                            commit(&store, newest);
                            layers.clear();
                        }
                    }
                    Step::CommitAllButNewest => {
                        if layers.len() >= 2 {
                            commit(&store, layers[layers.len() - 2]);
                            layers.drain(..layers.len() - 1);
                        }
                    }
                    Step::Reorg(depth, ops) => {
                        if *depth > number {
                            continue;
                        }
                        if let Some(&newest) = layers.last() {
                            commit(&store, newest);
                            layers.clear();
                        }
                        let pivot = number - depth;
                        store
                            .install_overlay_for_reorg(number, pivot + 1, |n| {
                                Some(H256::from_low_u64_be(n))
                            })
                            .unwrap();
                        chain.truncate(usize::try_from(pivot).unwrap() + 1);
                        (root, model) = chain.last().cloned().unwrap();
                        number = pivot + 1;
                        clock += 1;
                        let updates = block_updates(&mut model, ops, clock);
                        root = apply_layer(&store, root, number, &updates);
                        commit(&store, root);
                        chain.push((root, model.clone()));
                    }
                }
                for index in 0..ACCOUNTS {
                    for s in 0..SLOTS {
                        let expected = model[&index].as_ref().and_then(|slots| slots.get(&s).copied());
                        assert_reads(&store, root, account(index), slot(s), expected, &format!("step {i} {step:?}, account {index}, slot {s}"));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod shard_read_tests {
    use super::*;

    /// Shards SHALL come back in the order they were given, however many more there are than
    /// the shard-read threads and their queue hold, and a shard that panics SHALL leave only its
    /// own output missing while the threads keep serving.
    #[test]
    fn shards_come_back_in_order_and_a_panic_stays_in_its_shard() {
        const SHARDS: usize = 4 * (SHARD_READ_THREADS + QUEUED_SHARDS);
        const PANICS: usize = 7;
        let shard = |i: usize| -> Box<dyn FnOnce() -> usize + Send> {
            Box::new(move || {
                assert_ne!(i, PANICS, "shard failed");
                i
            })
        };
        for _ in 0..2 {
            let outputs = run_shards(SHARDS, shard);
            assert_eq!(outputs.len(), SHARDS);
            for (i, output) in outputs.into_iter().enumerate() {
                if i == PANICS {
                    assert_eq!(output, None);
                } else {
                    assert_eq!(output, Some(i));
                }
            }
        }
    }
}

#[cfg(all(test, feature = "rocksdb"))]
#[allow(clippy::unwrap_used)]
mod flat_batch_read_tests {
    use super::trie_commit_tests::state_root_node;
    use super::*;
    use crate::backend::rocksdb::RocksDBBackend;
    use crate::layering::{account_leaf_key, prefixed_storage_leaf_key};

    fn address(n: u64) -> Address {
        Address::from_low_u64_be(0x1_0000 + n)
    }

    fn slot(n: u64) -> H256 {
        H256::from_low_u64_be(n)
    }

    /// An account with storage: an empty storage root would read no slot, whatever the flat
    /// tables hold for it.
    fn account(n: u64) -> AccountState {
        AccountState {
            nonce: n,
            balance: U256::from(n * 7 + 1),
            storage_root: H256::repeat_byte(0x5a),
            ..Default::default()
        }
    }

    fn value(account: u64, slot: u64) -> U256 {
        U256::from(account * 1_000 + slot + 1)
    }

    fn slot_path(account: u64, slot_index: u64) -> [u8; 131] {
        prefixed_storage_leaf_key(
            &hash_address_fixed(&address(account)),
            &hash_key_fixed(&slot(slot_index)),
        )
    }

    /// Writes `accounts` accounts with `slots` slots each to the flat tables, as `account(a +
    /// offset)` and `value(a + offset, s)`.
    fn write_flat_state(backend: &dyn StorageBackend, accounts: u64, slots: u64, offset: u64) {
        let mut tx = backend.begin_write().unwrap();
        for a in 0..accounts {
            let hashed = hash_address_fixed(&address(a));
            tx.put(
                ACCOUNT_FLATKEYVALUE,
                &account_leaf_key(&hashed),
                &account(a + offset).encode_to_vec(),
            )
            .unwrap();
            for s in 0..slots {
                tx.put(
                    STORAGE_FLATKEYVALUE,
                    &slot_path(a, s),
                    &value(a + offset, s).encode_to_vec(),
                )
                .unwrap();
            }
        }
        tx.commit().unwrap();
    }

    /// Keeps the tests that count `io_uring` rings from running alongside this one, whose
    /// shard reads may give the shard-read threads their rings.
    fn counting_rings() -> std::sync::MutexGuard<'static, ()> {
        crate::backend::rocksdb::tests::RING_COUNT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The state the disk of [`store`] holds: it keeps this root's node, and its flat tables
    /// stand in for the rest of the trie.
    fn base_root() -> H256 {
        state_root_node(0x99).0
    }

    /// A store over RocksDB with a finished flat key-value pass, whose flat tables hold
    /// `accounts` accounts with `slots` slots each, flushed to SST files.
    fn store(dir: &Path, accounts: u64, slots: u64) -> Store {
        store_with_frontier(dir, &[0xff], accounts, slots)
    }

    /// Like [`store`], with the flat key-value frontier at `frontier`.
    fn store_with_frontier(dir: &Path, frontier: &[u8], accounts: u64, slots: u64) -> Store {
        let backend: Arc<dyn StorageBackend> = Arc::new(
            RocksDBBackend::open(dir.join("db"), MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES).unwrap(),
        );
        let mut tx = backend.begin_write().unwrap();
        tx.put(MISC_VALUES, b"last_written", frontier).unwrap();
        tx.put(ACCOUNT_TRIE_NODES, &[], &state_root_node(0x99).1)
            .unwrap();
        tx.commit().unwrap();
        write_flat_state(backend.as_ref(), accounts, slots, 0);
        backend.flush().unwrap();
        Store::from_backend(
            backend,
            dir.to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap()
    }

    /// The keys in a fixed shuffled order.
    fn shuffled<T>(mut items: Vec<T>) -> Vec<T> {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        for i in (1..items.len()).rev() {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            items.swap(i, (state >> 33) as usize % (i + 1));
        }
        items
    }

    /// Batched account and storage reads SHALL return, in input order, what the point reads
    /// return: across many shards, from the flat tables at a root no layer covers, and through
    /// a layer above it that overrides some keys and deletes others; and for empty and tiny
    /// batches.
    #[test]
    fn batched_flat_reads_match_point_reads_in_input_order() {
        const ACCOUNTS: u64 = 300;
        const SLOTS: u64 = 3;
        let _serial = counting_rings();
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path(), ACCOUNTS, SLOTS);
        let base = base_root();
        let layer = H256::repeat_byte(0x77);
        {
            let mut changes = Vec::new();
            for a in (0..ACCOUNTS).step_by(10) {
                changes.push((
                    Nibbles::from_hex(slot_path(a, 0).to_vec()),
                    U256::from(5).encode_to_vec(),
                ));
                changes.push((Nibbles::from_hex(slot_path(a, 1).to_vec()), Vec::new()));
                changes.push((
                    Nibbles::from_hex(slot_path(a, 50).to_vec()),
                    U256::from(6).encode_to_vec(),
                ));
                // Removing an account wipes its storage, as the writers mark it.
                let hashed = hash_address_fixed(&address(a + 1));
                changes.push((
                    Nibbles::from_hex(account_leaf_key(&hashed).to_vec()),
                    Vec::new(),
                ));
                let mut wipe = slot_path(a + 1, 0)[..66].to_vec();
                wipe.extend_from_slice(storage_wipe_marker().0.as_ref());
                changes.push((Nibbles::from_hex(wipe), Vec::new()));
            }
            let mut cache = (**store.trie_cache.read().unwrap()).clone();
            cache.put_batch(base, layer, 1, H256::repeat_byte(1), changes);
            *store.trie_cache.write().unwrap() = Arc::new(cache);
        }

        let slots: Vec<(u64, u64)> = shuffled(
            (0..ACCOUNTS + 20)
                .flat_map(|a| (0..SLOTS + 1).chain([50]).map(move |s| (a, s)))
                .collect(),
        );
        let addresses: Vec<u64> = shuffled((0..ACCOUNTS + 50).collect());
        for root in [base, layer] {
            for count in [0, 1, 3, slots.len()] {
                let query: Vec<(H256, H256, H256)> = slots[..count]
                    .iter()
                    .map(|&(a, s)| (hash_address_fixed(&address(a)), H256::zero(), slot(s)))
                    .collect();
                let batched = store
                    .get_storage_values_batch_by_root(root, &query)
                    .unwrap();
                assert_eq!(batched.len(), count);
                for (&(a, s), got) in slots[..count].iter().zip(&batched) {
                    let point = store
                        .get_storage_at_root(root, address(a), slot(s))
                        .unwrap();
                    assert_eq!(*got, point, "root {root:?} account {a} slot {s}");
                    if root == base && a < ACCOUNTS && s < SLOTS {
                        // Served by the flat table, not left to a trie that holds nothing.
                        assert_eq!(*got, Some(value(a, s)));
                    }
                }
            }
            let query: Vec<Address> = addresses.iter().map(|&a| address(a)).collect();
            let batched = store
                .get_account_states_batch_by_root(root, &query)
                .unwrap();
            for (&a, got) in addresses.iter().zip(&batched) {
                let point = store.get_account_state_by_root(root, address(a)).unwrap();
                assert_eq!(*got, point, "root {root:?} account {a}");
                if root == base && a < ACCOUNTS {
                    assert_eq!(*got, Some(account(a)));
                }
            }
        }
        // The layer's overrides and deletions win over the flat tables.
        let at_layer = |a: u64, s: u64| {
            store
                .get_storage_values_batch_by_root(
                    layer,
                    &[(hash_address_fixed(&address(a)), H256::zero(), slot(s))],
                )
                .unwrap()[0]
        };
        assert_eq!(at_layer(0, 0), Some(U256::from(5)));
        assert_eq!(at_layer(0, 1), None);
        assert_eq!(at_layer(0, 50), Some(U256::from(6)));
        assert_eq!(at_layer(0, 2), Some(value(0, 2)));
        assert_eq!(
            store
                .get_account_states_batch_by_root(layer, &[address(1), address(2)])
                .unwrap(),
            vec![None, Some(account(2))]
        );
    }

    /// Batched flat-table reads from any number of short-lived threads, one after another and
    /// many at once, SHALL open no `io_uring` ring beyond the one each shard-read and
    /// batched-read thread may hold; with their shards read on the calling thread through the
    /// point-read fallback they SHALL open none.
    #[cfg(all(target_os = "linux", feature = "rocksdb-io-uring"))]
    #[test]
    fn batched_flat_reads_open_no_io_uring_rings_beyond_their_threads() {
        use crate::backend::rocksdb::batched_reads::{READ_THREADS, force_point_reads};
        use crate::backend::rocksdb::tests::io_uring_rings;

        const CALLERS: u64 = 1_200;
        const CONCURRENT: usize = 64;
        // Three shards per batch.
        const SLOTS: u64 = 48;
        const FALLBACK_CALLERS: u64 = 64;
        const ADDRESSES_PER_FALLBACK: u64 = CALLERS / FALLBACK_CALLERS;

        let _serial = counting_rings();
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path(), CALLERS, SLOTS);
        let root = base_root();
        let read_slots = |a: u64| {
            let query: Vec<(H256, H256, H256)> = (0..SLOTS)
                .map(|s| (hash_address_fixed(&address(a)), H256::zero(), slot(s)))
                .collect();
            let values = store
                .get_storage_values_batch_by_root(root, &query)
                .unwrap();
            for (s, got) in (0..SLOTS).zip(values) {
                assert_eq!(got, Some(value(a, s)), "account {a} slot {s}");
            }
        };
        let read_slots = &read_slots;

        let before = io_uring_rings();
        for a in 0..CALLERS / 2 {
            std::thread::scope(|scope| {
                scope.spawn(move || read_slots(a));
            });
        }
        let at_once: Vec<u64> = (CALLERS / 2..CALLERS).collect();
        for callers in at_once.chunks(CONCURRENT) {
            std::thread::scope(|scope| {
                for &a in callers {
                    scope.spawn(move || read_slots(a));
                }
            });
        }
        let opened = io_uring_rings() - before;
        assert!(
            opened <= SHARD_READ_THREADS + READ_THREADS,
            "{opened} rings opened by {CALLERS} short-lived callers"
        );

        let rings = io_uring_rings();
        for caller in 0..FALLBACK_CALLERS {
            let first = caller * ADDRESSES_PER_FALLBACK;
            let addresses: Vec<Address> = (first..first + ADDRESSES_PER_FALLBACK)
                .map(address)
                .collect();
            let states = std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        SHARD_READ_THREADS_UNAVAILABLE.set(true);
                        force_point_reads(true);
                        store
                            .get_account_states_batch_by_root(root, &addresses)
                            .unwrap()
                    })
                    .join()
                    .unwrap()
            });
            for (a, got) in (first..).zip(states) {
                assert_eq!(got, Some(account(a)), "account {a}");
            }
        }
        assert_eq!(
            io_uring_rings(),
            rings,
            "shards read on short-lived callers through the point-read fallback opened rings"
        );
    }

    /// A flat-to-trie fallback chunk walked on the caller, because its thread could not be
    /// spawned, SHALL return what a spawned one returns, and a panic in it SHALL come back as
    /// the batch's error instead of unwinding through the batch read.
    #[test]
    fn inline_trie_fallback_chunks_turn_panics_into_errors() {
        let _serial = counting_rings();
        let dir = tempfile::tempdir().unwrap();
        // No flat key-value frontier: every key is read from the trie.
        let backend: Arc<dyn StorageBackend> = Arc::new(
            RocksDBBackend::open(dir.path().join("db"), MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES)
                .unwrap(),
        );
        let store = Store::from_backend(
            backend,
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();
        let root = EMPTY_TRIE_HASH;
        let addresses = [address(0), address(1), address(2)];
        let spawned = store
            .get_account_states_batch_by_root(root, &addresses)
            .unwrap();
        TRIE_WALK_SPAWN_FAILS.set(true);
        let inline = store
            .get_account_states_batch_by_root(root, &addresses)
            .unwrap();
        TRIE_WALK_PANICS.set(true);
        let panicked = store.get_account_states_batch_by_root(root, &addresses);
        TRIE_WALK_PANICS.set(false);
        TRIE_WALK_SPAWN_FAILS.set(false);
        assert_eq!(spawned, vec![None; 3]);
        assert_eq!(inline, spawned);
        assert!(panicked.is_err());
    }

    /// Two warms that start the trie-warming pool at once from the same rayon pool SHALL both
    /// finish: starting the pool holds no lock while rayon may run another warm on the waiting
    /// thread.
    #[test]
    fn concurrent_first_warms_from_rayon_finish() {
        let _serial = counting_rings();
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path(), 1, 1);
        let keys: Vec<Vec<u8>> = (0..300u16).map(|k| k.to_be_bytes().to_vec()).collect();
        let mut tx = store.backend.begin_write().unwrap();
        for key in keys.iter().step_by(3) {
            tx.put(ACCOUNT_TRIE_NODES, key, &[1; 40]).unwrap();
        }
        tx.commit().unwrap();
        let fresh: &'static LazyThreadPool = Box::leak(Box::new(LazyThreadPool::new()));
        let (done, finished) = std::sync::mpsc::channel();
        // A detached thread, so a deadlock fails the test instead of hanging it.
        let warmer = store.clone();
        std::thread::spawn(move || {
            let build = || rayon::ThreadPoolBuilder::new().num_threads(2).build().ok();
            let warm = || {
                warmer
                    .warm_trie_node_keys_on(fresh.get(build), ACCOUNT_TRIE_NODES, keys.clone())
                    .unwrap()
            };
            let callers = rayon::ThreadPoolBuilder::new()
                .num_threads(2)
                .build()
                .unwrap();
            let _ = done.send(callers.install(|| rayon::join(warm, warm)));
        });
        let hits = finished
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("concurrent first warms did not finish");
        assert_eq!(hits, (100, 100));
    }

    /// Writes `value` for `slot` into the on-disk storage trie of `account` at `storage_root`,
    /// in place as a commit does, and returns the new storage root.
    fn write_storage_value(
        store: &Store,
        account: Address,
        storage_root: H256,
        slot: H256,
        value: U256,
    ) -> H256 {
        let mut trie = store
            .open_direct_storage_trie(hash_address_fixed(&account), storage_root)
            .unwrap();
        trie.insert(hash_key_fixed(&slot).to_vec(), value.encode_to_vec())
            .unwrap();
        trie.commit(&NativeCrypto).unwrap();
        trie.hash_no_commit(&NativeCrypto)
    }

    /// Writes `accounts` into the on-disk state trie at `root`, in place as a commit does, and
    /// returns the new root.
    fn write_accounts(store: &Store, root: H256, accounts: &[(Address, AccountState)]) -> H256 {
        let mut trie = store.open_direct_state_trie(root).unwrap();
        for (account, state) in accounts {
            trie.insert(
                hash_address_fixed(account).as_bytes().to_vec(),
                state.encode_to_vec(),
            )
            .unwrap();
        }
        trie.commit(&NativeCrypto).unwrap();
        trie.hash_no_commit(&NativeCrypto)
    }

    /// A batch whose keys are read partly from the flat tables and partly from the trie SHALL
    /// read both from the state it bound, even when a commit rewrites the disk under it right
    /// after it binds.
    #[test]
    fn flat_and_trie_reads_in_one_batch_come_from_one_state() {
        let _serial = counting_rings();
        let (mut covered, mut uncovered) = (address(0), address(1));
        let leaf = |a: &Address| account_leaf_key(&hash_address_fixed(a));
        if leaf(&covered) > leaf(&uncovered) {
            std::mem::swap(&mut covered, &mut uncovered);
        }
        let slot = H256::from_low_u64_be(7);
        let covered_slot =
            prefixed_storage_leaf_key(&hash_address_fixed(&covered), &hash_key_fixed(&slot));
        // A stand-in for the covered account's storage root, whose slot is read from the flat
        // tables only.
        let covered_storage = H256::repeat_byte(0xc0);
        let state = |nonce: u64, storage_root: H256| AccountState {
            nonce,
            storage_root,
            ..Default::default()
        };
        let write_flat = move |store: &Store, nonce: u64| {
            let mut tx = store.backend.begin_write().unwrap();
            tx.put(
                ACCOUNT_FLATKEYVALUE,
                &leaf(&covered),
                &state(nonce, covered_storage).encode_to_vec(),
            )
            .unwrap();
            tx.put(
                STORAGE_FLATKEYVALUE,
                &covered_slot,
                &U256::from(nonce).encode_to_vec(),
            )
            .unwrap();
            tx.commit().unwrap();
        };
        // The flat tables cover `covered` and its slot, not `uncovered`: the frontier sits at
        // the slot's flat key.
        let setup = move |dir: &Path| -> (Store, H256, H256) {
            let backend: Arc<dyn StorageBackend> = Arc::new(
                RocksDBBackend::open(dir.join("db"), MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES).unwrap(),
            );
            let mut tx = backend.begin_write().unwrap();
            tx.put(MISC_VALUES, b"last_written", &covered_slot).unwrap();
            tx.commit().unwrap();
            let store = Store::from_backend(
                backend,
                dir.to_path_buf(),
                1,
                DEFAULT_PERSIST_CHANNEL_CAPACITY,
            )
            .unwrap();
            let storage_root =
                write_storage_value(&store, uncovered, EMPTY_TRIE_HASH, slot, U256::from(1));
            let root = write_accounts(
                &store,
                EMPTY_TRIE_HASH,
                &[
                    (covered, state(1, covered_storage)),
                    (uncovered, state(1, storage_root)),
                ],
            );
            write_flat(&store, 1);
            (store, root, storage_root)
        };
        // A commit of a descendant that rewrites the tries and the flat tables in place.
        let rewrite_after_binding = move |store: &Store, root: H256, storage_root: H256| {
            let store = store.clone();
            FLAT_READ_VIEW_BOUND.set(Some(Box::new(move || {
                let new_storage_root =
                    write_storage_value(&store, uncovered, storage_root, slot, U256::from(2));
                write_accounts(
                    &store,
                    root,
                    &[
                        (covered, state(2, covered_storage)),
                        (uncovered, state(2, new_storage_root)),
                    ],
                );
                write_flat(&store, 2);
            })));
        };

        let dir = tempfile::tempdir().unwrap();
        let (store, root, storage_root) = setup(dir.path());
        rewrite_after_binding(&store, root, storage_root);
        assert_eq!(
            store
                .get_account_states_batch_by_root(root, &[covered, uncovered])
                .unwrap(),
            vec![
                Some(state(1, covered_storage)),
                Some(state(1, storage_root))
            ]
        );

        let dir = tempfile::tempdir().unwrap();
        let (store, root, storage_root) = setup(dir.path());
        rewrite_after_binding(&store, root, storage_root);
        let query = [
            (hash_address_fixed(&covered), covered_storage, slot),
            (hash_address_fixed(&uncovered), storage_root, slot),
        ];
        assert_eq!(
            store
                .get_storage_values_batch_by_root(root, &query)
                .unwrap(),
            vec![Some(U256::from(1)), Some(U256::from(1))]
        );
    }

    /// When one spawned flat-to-trie fallback chunk fails and another panics, the batch SHALL
    /// return an error, joining every chunk first so the panic does not unwind out of it.
    #[test]
    fn a_failed_trie_chunk_still_joins_a_panicking_one() {
        let _serial = counting_rings();
        let dir = tempfile::tempdir().unwrap();
        // No flat key-value frontier: every key is read from the trie.
        let backend: Arc<dyn StorageBackend> = Arc::new(
            RocksDBBackend::open(dir.path().join("db"), MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES)
                .unwrap(),
        );
        let store = Store::from_backend(
            backend,
            dir.path().to_path_buf(),
            1,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();
        // A state the disk holds, so the batch binds and walks the trie.
        let faulty = write_accounts(&store, EMPTY_TRIE_HASH, &[(address(9), account(9))]);
        *TRIE_WALK_FAULT_ROOT.lock().unwrap() = Some(faulty);
        let accounts = store.get_account_states_batch_by_root(faulty, &[address(0), address(1)]);
        let slots = store.get_storage_values_batch_by_root(
            faulty,
            &[
                (
                    hash_address_fixed(&address(0)),
                    H256::repeat_byte(1),
                    slot(0),
                ),
                (
                    hash_address_fixed(&address(1)),
                    H256::repeat_byte(1),
                    slot(0),
                ),
            ],
        );
        *TRIE_WALK_FAULT_ROOT.lock().unwrap() = None;
        assert!(accounts.is_err());
        assert!(slots.is_err());
    }

    /// Warming trie nodes SHALL count the same keys found whether it runs on the trie-warming
    /// threads or, when they cannot be started, with point reads on the caller.
    #[test]
    fn trie_node_warming_falls_back_to_point_reads() {
        let _serial = counting_rings();
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path(), 1, 1);
        let keys: Vec<Vec<u8>> = (0..300u16).map(|k| k.to_be_bytes().to_vec()).collect();
        let mut tx = store.backend.begin_write().unwrap();
        for key in keys.iter().step_by(3) {
            tx.put(ACCOUNT_TRIE_NODES, key, &[1; 40]).unwrap();
        }
        tx.commit().unwrap();
        store.backend.flush().unwrap();
        let pooled = store
            .warm_trie_node_keys(ACCOUNT_TRIE_NODES, keys.clone())
            .unwrap();
        TRIE_WARM_POOL_UNAVAILABLE.set(true);
        let point_read = store.warm_trie_node_keys(ACCOUNT_TRIE_NODES, keys).unwrap();
        TRIE_WARM_POOL_UNAVAILABLE.set(false);
        assert_eq!(pooled, 100);
        assert_eq!(point_read, 100);
    }

    /// A batched flat-table read at a root whose layers a commit of a descendant moved to disk
    /// SHALL fail instead of reading the descendant's state for some keys and its own for
    /// others, whether the commit lands before the batch or between its clone of the layer
    /// cache and its disk snapshot. The descendant updates a slot the flat tables cover, adds
    /// another they cover, and adds the first slot of an account past their frontier, which
    /// the caller passes with the empty storage root that account has at the read root.
    #[test]
    fn a_batch_at_a_root_a_commit_moved_disk_past_fails() {
        let (mut covered, mut uncovered) = (address(0), address(1));
        let leaf = |a: &Address| account_leaf_key(&hash_address_fixed(a));
        if leaf(&covered) > leaf(&uncovered) {
            std::mem::swap(&mut covered, &mut uncovered);
        }
        let flat_key = move |a: Address, s: u64| {
            prefixed_storage_leaf_key(&hash_address_fixed(&a), &hash_key_fixed(&slot(s)))
        };
        let ancestor = H256::repeat_byte(0xa1);
        let (descendant, descendant_node) = state_root_node(0xd1);
        let [on_disk, at_ancestor, updated, added, first] =
            [100, 111, 222, 333, 444].map(U256::from);
        // `covered` has storage at every root read here, `uncovered` none at the ancestor.
        let query = |slots: &[(Address, u64)]| -> Vec<(H256, H256, H256)> {
            slots
                .iter()
                .map(|&(a, s)| {
                    let storage_root = if a == covered {
                        H256::zero()
                    } else {
                        EMPTY_TRIE_HASH
                    };
                    (hash_address_fixed(&a), storage_root, slot(s))
                })
                .collect()
        };
        let read_at_ancestor = |commit_between: bool, checks: bool| {
            let _serial = counting_rings();
            let dir = tempfile::tempdir().unwrap();
            // The flat tables cover every slot of `covered` and nothing of `uncovered`.
            let frontier = prefixed_storage_leaf_key(&hash_address_fixed(&covered), &[0xff; 32]);
            let store = store_with_frontier(dir.path(), &frontier, 0, 0);
            let mut tx = store.backend.begin_write().unwrap();
            tx.put(
                STORAGE_FLATKEYVALUE,
                &flat_key(covered, 0),
                &on_disk.encode_to_vec(),
            )
            .unwrap();
            tx.commit().unwrap();
            {
                let entry = |a: Address, s: u64, value: U256| {
                    (
                        Nibbles::from_hex(flat_key(a, s).to_vec()),
                        value.encode_to_vec(),
                    )
                };
                let mut cache = (**store.trie_cache.read().unwrap()).clone();
                cache.put_batch(
                    base_root(),
                    ancestor,
                    1,
                    H256::repeat_byte(1),
                    vec![entry(covered, 0, at_ancestor)],
                );
                cache.put_batch(
                    ancestor,
                    descendant,
                    2,
                    H256::repeat_byte(2),
                    vec![
                        entry(covered, 0, updated),
                        entry(covered, 1, added),
                        entry(uncovered, 0, first),
                        (Nibbles::default(), descendant_node.clone()),
                    ],
                );
                *store.trie_cache.write().unwrap() = Arc::new(cache);
            }
            let committer = store.clone();
            let commit = move || {
                let trie = committer.trie_cache.read().unwrap().clone();
                commit_to_disk(
                    committer.backend.as_ref(),
                    &committer.flatkeyvalue_control_tx,
                    &committer.trie_cache,
                    &committer.trie_commits,
                    &trie,
                    descendant,
                    false,
                )
                .unwrap();
            };
            if commit_between {
                FLAT_READ_CACHE_CLONED.set(Some(Box::new(commit)));
            } else {
                commit();
            }
            FLAT_READ_CHECKS_OFF.set(!checks);
            let values = store.get_storage_values_batch_by_root(
                ancestor,
                &query(&[(covered, 0), (covered, 1), (uncovered, 0)]),
            );
            FLAT_READ_CHECKS_OFF.set(false);
            assert!(FLAT_READ_CACHE_CLONED.take().is_none());
            assert_eq!(
                store
                    .get_storage_values_batch_by_root(
                        descendant,
                        &query(&[(covered, 0), (covered, 1)])
                    )
                    .unwrap(),
                vec![Some(updated), Some(added)]
            );
            values
        };
        // The state at the ancestor is `[at_ancestor, None, None]`.
        assert_eq!(
            read_at_ancestor(false, false).unwrap(),
            vec![Some(updated), Some(added), None],
            "without the checks the batch reads covered slots from the descendant and misses \
             the slot it added past the frontier"
        );
        assert_eq!(
            read_at_ancestor(true, false).unwrap(),
            vec![Some(at_ancestor), Some(added), None],
            "without the checks the batch mixes the cloned layers with the committed disk"
        );
        assert!(read_at_ancestor(false, true).is_err());
        assert!(read_at_ancestor(true, true).is_err());
    }

    /// A batched flat-table read at a fork whose layer outlived the commit of a sibling SHALL
    /// fail instead of reading its own layer for some keys and the committed sibling's state
    /// for others. The fork's layer was added after the sibling's, so the commit keeps it,
    /// though the fork does not descend from the committed root.
    #[test]
    fn a_batch_at_a_fork_a_commit_left_behind_fails() {
        let _serial = counting_rings();
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path(), 1, 2);
        let (canonical, canonical_node) = state_root_node(0xc1);
        let fork = H256::repeat_byte(0xf1);
        let entry = |s: u64, value: u64| {
            (
                Nibbles::from_hex(slot_path(0, s).to_vec()),
                U256::from(value).encode_to_vec(),
            )
        };
        {
            let mut cache = (**store.trie_cache.read().unwrap()).clone();
            cache.put_batch(
                base_root(),
                canonical,
                1,
                H256::repeat_byte(1),
                vec![entry(0, 222), (Nibbles::default(), canonical_node)],
            );
            cache.put_batch(
                base_root(),
                fork,
                1,
                H256::repeat_byte(2),
                vec![entry(1, 333)],
            );
            *store.trie_cache.write().unwrap() = Arc::new(cache);
        }
        let trie = store.trie_cache.read().unwrap().clone();
        commit_to_disk(
            store.backend.as_ref(),
            &store.flatkeyvalue_control_tx,
            &store.trie_cache,
            &store.trie_commits,
            &trie,
            canonical,
            false,
        )
        .unwrap();
        assert!(store.trie_cache.read().unwrap().has_layer(fork));

        let query = [0, 1].map(|s| (hash_address_fixed(&address(0)), H256::zero(), slot(s)));
        FLAT_READ_CHECKS_OFF.set(true);
        let unchecked = store.get_storage_values_batch_by_root(fork, &query);
        FLAT_READ_CHECKS_OFF.set(false);
        // The state at the fork is `[value(0, 0), 333]`.
        assert_eq!(
            unchecked.unwrap(),
            vec![Some(U256::from(222)), Some(U256::from(333))],
            "without the checks the batch reads the fork's layer over the sibling's state"
        );
        assert!(
            store
                .get_storage_values_batch_by_root(fork, &query)
                .is_err()
        );
        assert_eq!(
            store
                .get_storage_values_batch_by_root(canonical, &query)
                .unwrap(),
            vec![Some(U256::from(222)), Some(value(0, 1))]
        );
    }

    /// While a commit is writing, a batched flat-table read at a root whose chain passes through
    /// the committing root SHALL return at once, from the layers it cloned; a read at a root the
    /// commit moves disk past SHALL wait for the commit to finish and then fail.
    #[test]
    fn batched_flat_reads_wait_only_for_commits_they_straddle() {
        let _serial = counting_rings();
        let ancestor = H256::repeat_byte(0xa1);
        let (descendant, descendant_node) = state_root_node(0xd1);
        let cached = U256::from(111);
        let overwritten = U256::from(222);
        let added = U256::from(333);
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path(), 1, 2);
        let leaf = |s: u64| Nibbles::from_hex(slot_path(0, s).to_vec());
        {
            let mut cache = (**store.trie_cache.read().unwrap()).clone();
            cache.put_batch(
                base_root(),
                ancestor,
                1,
                H256::repeat_byte(1),
                vec![(leaf(0), cached.encode_to_vec())],
            );
            cache.put_batch(
                ancestor,
                descendant,
                2,
                H256::repeat_byte(2),
                vec![
                    (leaf(0), overwritten.encode_to_vec()),
                    (leaf(1), added.encode_to_vec()),
                    (Nibbles::default(), descendant_node.clone()),
                ],
            );
            *store.trie_cache.write().unwrap() = Arc::new(cache);
        }
        let query = [0, 1].map(|s| (hash_address_fixed(&address(0)), H256::zero(), slot(s)));
        let committed = vec![Some(overwritten), Some(added)];
        let read_at = |root: H256| store.get_storage_values_batch_by_root(root, &query);
        std::thread::scope(|scope| {
            // A commit of the descendant that has written to disk but not yet dropped its
            // layers from the cache.
            let committing = store.trie_commits.begin(descendant);
            let mut tx = store.backend.begin_write().unwrap();
            tx.put(
                STORAGE_FLATKEYVALUE,
                &slot_path(0, 0),
                &overwritten.encode_to_vec(),
            )
            .unwrap();
            tx.put(
                STORAGE_FLATKEYVALUE,
                &slot_path(0, 1),
                &added.encode_to_vec(),
            )
            .unwrap();
            tx.put(ACCOUNT_TRIE_NODES, &[], &descendant_node).unwrap();
            tx.commit().unwrap();

            let at_descendant = scope.spawn(|| read_at(descendant));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !at_descendant.is_finished() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "a read at the committing root waited for the commit"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert_eq!(at_descendant.join().unwrap().unwrap(), committed);

            let at_ancestor = scope.spawn(|| read_at(ancestor));
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert!(
                !at_ancestor.is_finished(),
                "a read at a root the commit moves disk past did not wait for it"
            );
            let mut cache = (**store.trie_cache.read().unwrap()).clone();
            cache.commit(descendant).unwrap();
            *store.trie_cache.write().unwrap() = Arc::new(cache);
            drop(committing);
            assert!(at_ancestor.join().unwrap().is_err());
        });
    }

    /// A batched flat-table read SHALL read every key from the state it bound before reading
    /// any of them, even when a commit rewrites all of them while it reads.
    #[test]
    fn batched_flat_reads_ignore_a_commit_landing_while_they_read() {
        const ACCOUNTS: u64 = 40;
        const SLOTS: u64 = 25;
        const REWRITTEN: u64 = 1_000_000;
        let _serial = counting_rings();
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path(), ACCOUNTS, SLOTS);
        let root = base_root();
        let rewrite = |store: &Store| {
            let backend = Arc::clone(&store.backend);
            FLAT_READ_VIEW_BOUND.set(Some(Box::new(move || {
                write_flat_state(backend.as_ref(), ACCOUNTS, SLOTS, REWRITTEN);
            })));
        };
        let slots: Vec<(u64, u64)> = (0..ACCOUNTS)
            .flat_map(|a| (0..SLOTS).map(move |s| (a, s)))
            .collect();
        let query: Vec<(H256, H256, H256)> = slots
            .iter()
            .map(|&(a, s)| (hash_address_fixed(&address(a)), H256::zero(), slot(s)))
            .collect();
        let addresses: Vec<Address> = (0..ACCOUNTS).map(address).collect();

        rewrite(&store);
        let bound = store
            .get_storage_values_batch_by_root(root, &query)
            .unwrap();
        let fresh = store
            .get_storage_values_batch_by_root(root, &query)
            .unwrap();
        for (&(a, s), (bound, fresh)) in slots.iter().zip(bound.iter().zip(&fresh)) {
            assert_eq!(*bound, Some(value(a, s)), "account {a} slot {s}");
            assert_eq!(
                *fresh,
                Some(value(a + REWRITTEN, s)),
                "account {a} slot {s}"
            );
        }

        rewrite(&store);
        write_flat_state(store.backend.as_ref(), ACCOUNTS, SLOTS, 0);
        let bound = store
            .get_account_states_batch_by_root(root, &addresses)
            .unwrap();
        let fresh = store
            .get_account_states_batch_by_root(root, &addresses)
            .unwrap();
        for (a, (bound, fresh)) in (0..ACCOUNTS).zip(bound.iter().zip(&fresh)) {
            assert_eq!(*bound, Some(account(a)), "account {a}");
            assert_eq!(*fresh, Some(account(a + REWRITTEN)), "account {a}");
        }
    }
}

/// What regenerating the flat tables costs: how long the generator takes over a state of
/// `FLAT_BENCH_ACCOUNTS` accounts with `FLAT_BENCH_SLOTS` slots each (defaults 100 000 and
/// 4), on RocksDB, and how much slower reads are while it runs, when they walk the trie.
/// Run with `--release --ignored --nocapture`.
#[cfg(all(test, feature = "rocksdb"))]
#[allow(clippy::unwrap_used)]
mod flat_regeneration_cost {
    use super::*;
    use std::time::{Duration, Instant};

    fn env(name: &str, default: u64) -> u64 {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    }

    fn address(n: u64) -> Address {
        Address::from_low_u64_be(n + 1)
    }

    fn slot(n: u64) -> H256 {
        H256::from_low_u64_be(n + 1)
    }

    fn wait_generated(store: &Store) -> Duration {
        let started = Instant::now();
        while !store.flatkeyvalue_fully_generated().unwrap() {
            std::thread::sleep(Duration::from_millis(20));
        }
        started.elapsed()
    }

    /// Mean time of `reads` storage reads and as many account reads, at random keys.
    fn read_latency(store: &Store, root: H256, accounts: u64, slots: u64) -> (Duration, Duration) {
        const READS: u64 = 200_000;
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            seed >> 17
        };
        let keys: Vec<_> = (0..READS)
            .map(|_| (address(next() % accounts), slot(next() % slots)))
            .collect();
        let started = Instant::now();
        for (a, s) in &keys {
            assert!(store.get_storage_at_root(root, *a, *s).unwrap().is_some());
        }
        let storage = started.elapsed() / READS as u32;
        let started = Instant::now();
        for (a, _) in &keys {
            assert!(store.get_account_state_by_root(root, *a).unwrap().is_some());
        }
        (storage, started.elapsed() / READS as u32)
    }

    #[test]
    #[ignore = "benchmark"]
    fn measure() {
        let accounts = env("FLAT_BENCH_ACCOUNTS", 100_000);
        let slots = env("FLAT_BENCH_SLOTS", 4);
        let dir = std::env::var("FLAT_BENCH_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("flat-regeneration-cost"));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::new(&dir, EngineType::RocksDB).unwrap();

        let started = Instant::now();
        let mut root = EMPTY_TRIE_HASH;
        const CHUNK: u64 = 20_000;
        for chunk in (0..accounts).step_by(CHUNK as usize) {
            let mut state = store.open_direct_state_trie(root).unwrap();
            for n in chunk..(chunk + CHUNK).min(accounts) {
                let hashed = hash_address_fixed(&address(n));
                let mut storage = store
                    .open_direct_storage_trie(hashed, EMPTY_TRIE_HASH)
                    .unwrap();
                for s in 0..slots {
                    storage
                        .insert(
                            hash_key_fixed(&slot(s)).to_vec(),
                            U256::from(n * slots + s + 1).encode_to_vec(),
                        )
                        .unwrap();
                }
                storage.commit(&NativeCrypto).unwrap();
                let account = AccountState {
                    nonce: 1,
                    storage_root: storage.hash_no_commit(&NativeCrypto),
                    ..Default::default()
                };
                state
                    .insert(hashed.as_bytes().to_vec(), account.encode_to_vec())
                    .unwrap();
            }
            state.commit(&NativeCrypto).unwrap();
            root = state.hash_no_commit(&NativeCrypto);
        }
        eprintln!(
            "state: {accounts} accounts x {slots} slots built in {:.1?}",
            started.elapsed()
        );

        // A database whose frontier is gone, as the startup repair leaves it.
        store.generate_flatkeyvalue().unwrap();
        let rebuild = wait_generated(&store);
        eprintln!(
            "regeneration: {:.1?} ({:.0} accounts/s, {:.0} rows/s)",
            rebuild,
            accounts as f64 / rebuild.as_secs_f64(),
            (accounts * (slots + 1)) as f64 / rebuild.as_secs_f64()
        );

        let (storage_flat, account_flat) = read_latency(&store, root, accounts, slots);
        store.flatkeyvalue_control_tx.stop();
        let mut tx = store.backend.begin_write().unwrap();
        tx.delete(MISC_VALUES, "last_written".as_bytes()).unwrap();
        tx.commit().unwrap();
        store
            .flatkeyvalue_control_tx
            .lower_frontier(&flat_regeneration_frontier(&[]))
            .unwrap();
        let (storage_trie, account_trie) = read_latency(&store, root, accounts, slots);
        eprintln!(
            "storage read: {storage_flat:.2?} complete, {storage_trie:.2?} regenerating ({:.1}x)",
            storage_trie.as_secs_f64() / storage_flat.as_secs_f64()
        );
        eprintln!(
            "account read: {account_flat:.2?} complete, {account_trie:.2?} regenerating ({:.1}x)",
            account_trie.as_secs_f64() / account_flat.as_secs_f64()
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
