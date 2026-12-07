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
    canonical_cache::{CANONICAL_HASH_SLOTS, CanonicalChainCache},
    error::StoreError,
    journal::{FlatDiff, JournalEntry},
    layering::{
        Overlay, OverlayCf, TrieLayerCache, TrieWrapper, account_leaf_key,
        prefixed_storage_leaf_key,
    },
    recent_headers::{RECENT_HEADER_SLOTS, RecentHeaders},
    reorg_marker::{DEEP_REORG_MARKER_KEY, DeepReorgMarker},
    rlp::{BlockBodyRLP, BlockHeaderRLP, BlockRLP},
    trie::{BackendTrieDB, BackendTrieDBLocked, classify_trie_key},
    utils::{ChainDataIndex, SnapStateIndex},
};

use arc_swap::{ArcSwap, ArcSwapOption};
use ethrex_common::{
    Address, Bytes, H256, U256,
    seeded_hash::{SeededHashMap, SeededHashSet, SeededState},
    types::{
        AccountInfo, AccountState, AccountUpdate, Block, BlockBody, BlockHash, BlockHeader,
        BlockNumber, ChainConfig, Code, CodeMetadata, ForkId, Genesis, GenesisAccount, Index, Log,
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
    collections::{BTreeMap, HashMap, hash_map::Entry},
    fmt::Debug,
    hash::BuildHasher,
    io::Write,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, RwLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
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
fn flat_read_cache_cloned() {
    if let Some(cloned) = FLAT_READ_CACHE_CLONED.take() {
        cloned();
    }
}

/// What a batched flat-table read reads through: the flat key-value frontier, the layer cache
/// and a disk snapshot, describing one state.
struct FlatReadView {
    last_written: Vec<u8>,
    fkv_complete: bool,
    trie_cache: Arc<TrieLayerCache>,
    disk: Arc<dyn StorageReadView>,
}

enum PinnedReadBinding {
    Flat(FlatReadView, u64, u64),
    EmptyRooted(Arc<TrieLayerCache>, u64, u64),
}

#[cfg(test)]
thread_local! {
    /// Makes this test thread find no trie-warming pool, as if it could not be started.
    static TRIE_WARM_POOL_UNAVAILABLE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// Forces `get_account_codes_batch_inner` on this thread to take the sharded `multi_get`
    /// path with the given target shard size, so unit tests can exercise both small and
    /// heap-tracked (`> 64`-key) shards directly.
    static FORCE_CODE_SHARD_SIZE: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// Decodes a stored bytecode entry for `hash`. This is the bulk prefetch warm path; a legacy
/// row is recomputed here and self-healed later when `get_account_code` reads it on the hot
/// path.
pub(crate) fn decode_code_slice(hash: &H256, bytes: &[u8]) -> Result<Code, StoreError> {
    let (bytecode_slice, jumpdests) = decode_bytes(bytes)?;
    let (jumpdests, _was_legacy) = decode_jumpdests(bytecode_slice, jumpdests)?;
    Ok(Code::from_parts_unchecked(*hash, bytecode_slice, jumpdests))
}

/// Stack-allocated RLP encoding of a 32-byte `H256` (`[0xa0, ..bytes]`), identical to
/// `hash.encode_to_vec()` without heap allocation.
#[inline]
fn encode_h256_rlp(hash: &H256) -> [u8; 33] {
    let mut out = [0u8; 33];
    out[0] = 0xa0;
    out[1..].copy_from_slice(hash.as_bytes());
    out
}

/// Keys per shard of a batched flat-table read (accounts and storage slots). Every shard of a
/// batch is read at once on the shard-read threads, so smaller shards put more reads in flight:
/// on a cold NVMe disk, 64 to 1 000 scattered keys read 1.3x to 3x faster in 16-key shards than
/// in 256-key ones, and no slower once the disk is saturated.
const FLAT_KEYS_PER_SHARD: usize = 16;

/// Upper bound on persistent shard-read threads, shared by batched flat-KV/code reads
/// (foreground lane) and trie-node warming (speculative lane).
const SHARD_READ_THREADS_MAX: usize = 32;

/// Sizes the persistent shard-read threads from available fast CPUs: keeps a floor of
/// `SHARDS_IN_FLIGHT_PER_BATCH` (16) so an otherwise idle pool can serve a full foreground batch
/// concurrently (with active speculative trie warming capped to `<= 25%` on pools of `>= 4`
/// started workers, or at most `1` under partial startup of `1..=3` workers), while capping at 32
/// to avoid 64-thread oversubscription on 4-16 thread hosts.
fn shard_read_threads(fast_cpus: usize) -> usize {
    fast_cpus
        .saturating_mul(3)
        .clamp(SHARDS_IN_FLIGHT_PER_BATCH, SHARD_READ_THREADS_MAX)
}

/// Shards waiting for a shard-read thread in the foreground lane.
const QUEUED_SHARDS: usize = MAX_SHARDS;

/// Separate cap on queued speculative (trie-warming) shards so speculative warming can never
/// exhaust foreground admission capacity.
const SPECULATIVE_QUEUED_SHARDS: usize = QUEUED_SHARDS / 2;

/// Maximum concurrent shard-read workers that may execute speculative trie-warming reads at once,
/// derived from the number of workers that actually started so foreground reads always retain
/// immediate worker capacity (at least 75% on pools with >= 4 workers, and at least 1 worker
/// whenever >= 2 workers started).
fn speculative_worker_limit(started: usize) -> usize {
    if started == 0 {
        0
    } else if started == 1 {
        1
    } else {
        (started / 4).clamp(1, 8).min(started - 1)
    }
}

/// Disposes a panic payload without letting a panicking destructor (or chain of panicking
/// destructors) unwind out of a worker thread or inline shard fallback.
fn dispose_panic_payload(mut payload: Box<dyn std::any::Any + Send + 'static>) {
    for _ in 0..8 {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(payload))) {
            Ok(()) => return,
            Err(next) => payload = next,
        }
    }
    // Pathological self-reproducing panic-on-drop chain: leak rather than unwind a worker.
    std::mem::forget(payload);
}

/// Runs `f` catching any panic and disposing its payload safely even if the payload's `Drop`
/// implementation panics.
fn catch_shard_unwind<T>(f: impl FnOnce() -> T) -> Option<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(value) => Some(value),
        Err(payload) => {
            dispose_panic_payload(payload);
            None
        }
    }
}

/// Drops an unexecuted expired shard closure outside the queue lock, containing any panic raised
/// by its captured state destructors so neither worker threads nor producers can unwind.
fn drop_shard_contained(read: ShardRead) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        drop(read);
    })) {
        dispose_panic_payload(payload);
    }
}

/// Shards of one batch waiting or being read at a time. The batch hands over its next shard
/// each time one of its shards comes back, keeping a single batch's fan-out bounded to 16 shards
/// so concurrent batches share larger pools (`> 16` workers) while a single foreground batch can
/// still saturate all workers at the 16-worker floor.
const SHARDS_IN_FLIGHT_PER_BATCH: usize = 16;

/// A shard of a batched read, run on a shard-read thread.
type ShardRead = Box<dyn FnOnce() + Send>;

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
    /// Optional one-shot hook fired immediately before `run_shards_on_queue` enters
    /// `outputs.recv_timeout`, after the pre-receive cancel check has already passed.
    static ON_SPECULATIVE_RECV_WAIT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Optional one-shot hook fired when `outputs.recv_timeout`'s `Timeout` branch triggers
    /// `purge_expired_speculative`.
    static ON_SPECULATIVE_TIMEOUT_PURGE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Optional one-shot hook fired right before `hold_room_with_timeout` parks on
    /// `speculative_room`.
    static ON_SPECULATIVE_HOLD_WAIT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn fire_speculative_recv_wait_hook() {
    if let Some(hook) = ON_SPECULATIVE_RECV_WAIT.with(|cell| cell.borrow_mut().take()) {
        hook();
    }
}

#[cfg(test)]
fn fire_speculative_timeout_purge_hook() {
    if let Some(hook) = ON_SPECULATIVE_TIMEOUT_PURGE.with(|cell| cell.borrow_mut().take()) {
        hook();
    }
}

#[cfg(test)]
fn fire_speculative_hold_wait_hook() {
    if let Some(hook) = ON_SPECULATIVE_HOLD_WAIT.with(|cell| cell.borrow_mut().take()) {
        hook();
    }
}

/// Result of a speculative trie-node prefetch pass, separating cache hits from whether every
/// lookup completed without error, panic, or cancellation/deadline expiry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrieWarmOutcome {
    pub hits: usize,
    pub completed: bool,
}

#[derive(Clone, Default)]
struct SpeculativeExpiry {
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    deadline: Option<std::time::Instant>,
}

impl SpeculativeExpiry {
    fn from_parts(
        cancel: Option<&Arc<std::sync::atomic::AtomicBool>>,
        deadline: Option<std::time::Instant>,
    ) -> Self {
        Self {
            cancel: cancel.cloned(),
            deadline,
        }
    }

    #[inline]
    fn has_expiry(&self) -> bool {
        self.cancel.is_some() || self.deadline.is_some()
    }

    #[inline]
    fn is_expired(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Acquire))
            || self
                .deadline
                .is_some_and(|deadline| std::time::Instant::now() >= deadline)
    }

    #[inline]
    fn wait_duration(&self, poll_timeout: std::time::Duration) -> std::time::Duration {
        match self.deadline {
            Some(deadline) => {
                poll_timeout.min(deadline.saturating_duration_since(std::time::Instant::now()))
            }
            None => poll_timeout,
        }
    }
}

struct QueuedSpeculative {
    read: ShardRead,
    expiry: SpeculativeExpiry,
}

/// The shards waiting for a shard-read thread, and the room held for shards being built.
/// Foreground and speculative lanes have separate queue capacities and admission Condvars so
/// speculative warming can never block foreground admission or consume a foreground wakeup.
struct ShardQueue {
    slots: Mutex<ShardSlots>,
    /// Signalled when a shard is queued or a speculative worker finishes.
    queued: Condvar,
    /// Signalled when a foreground shard is taken or a foreground reservation is released.
    foreground_room: Condvar,
    /// Signalled when a speculative shard is taken, purged, or a speculative reservation is released.
    speculative_room: Condvar,
    /// Number of worker threads actually serving this queue.
    started: AtomicUsize,
    foreground_cap: usize,
    speculative_cap: usize,
    #[cfg(test)]
    handoff_notifies: AtomicUsize,
}

/// Maximum consecutive foreground shards drained while eligible speculative work is waiting
/// before granting one speculative shard so non-cancellable speculative callers cannot starve.
const MAX_CONSECUTIVE_FOREGROUND_BEFORE_SPECULATIVE: usize = 16;

struct ShardSlots {
    /// Foreground flat-KV / code reads, drained ahead of `speculative` with bounded fairness.
    foreground: std::collections::VecDeque<ShardRead>,
    /// Best-effort trie-node warming shards, drained when no foreground shard is waiting (or
    /// after `MAX_CONSECUTIVE_FOREGROUND_BEFORE_SPECULATIVE` foreground pops) and
    /// `speculative_running < speculative_worker_limit(started)`.
    speculative: std::collections::VecDeque<QueuedSpeculative>,
    /// Foreground room held by batches building their next shard.
    foreground_held: usize,
    /// Speculative room held by batches building their next shard.
    speculative_held: usize,
    /// Speculative shards currently executing on worker threads.
    speculative_running: usize,
    /// Consecutive foreground shards popped while eligible speculative work was queued.
    consecutive_foreground: usize,
    #[cfg(test)]
    closed: bool,
}

enum PoppedShard {
    Foreground(ShardRead),
    Speculative(ShardRead),
    Expired(ShardRead),
    Empty,
}

impl ShardSlots {
    fn pop_next(&mut self, max_speculative_running: usize) -> PoppedShard {
        let speculative_eligible =
            self.speculative_running < max_speculative_running && !self.speculative.is_empty();
        if speculative_eligible
            && self.consecutive_foreground >= MAX_CONSECUTIVE_FOREGROUND_BEFORE_SPECULATIVE
            && let Some(spec) = self.speculative.pop_front()
        {
            self.consecutive_foreground = 0;
            if spec.expiry.is_expired() {
                return PoppedShard::Expired(spec.read);
            }
            self.speculative_running += 1;
            return PoppedShard::Speculative(spec.read);
        }
        if let Some(read) = self.foreground.pop_front() {
            if speculative_eligible {
                self.consecutive_foreground = self.consecutive_foreground.saturating_add(1);
            } else {
                self.consecutive_foreground = 0;
            }
            return PoppedShard::Foreground(read);
        }
        if let Some(front) = self.speculative.front()
            && front.expiry.is_expired()
            && let Some(expired) = self.speculative.pop_front()
        {
            return PoppedShard::Expired(expired.read);
        }
        if self.speculative_running < max_speculative_running
            && let Some(spec) = self.speculative.pop_front()
        {
            if spec.expiry.is_expired() {
                return PoppedShard::Expired(spec.read);
            }
            self.consecutive_foreground = 0;
            self.speculative_running += 1;
            return PoppedShard::Speculative(spec.read);
        }
        self.consecutive_foreground = 0;
        PoppedShard::Empty
    }
}

static SHARD_QUEUE: ShardQueue = ShardQueue {
    slots: Mutex::new(ShardSlots {
        foreground: std::collections::VecDeque::new(),
        speculative: std::collections::VecDeque::new(),
        foreground_held: 0,
        speculative_held: 0,
        speculative_running: 0,
        consecutive_foreground: 0,
        #[cfg(test)]
        closed: false,
    }),
    queued: Condvar::new(),
    foreground_room: Condvar::new(),
    speculative_room: Condvar::new(),
    started: AtomicUsize::new(0),
    foreground_cap: QUEUED_SHARDS,
    speculative_cap: SPECULATIVE_QUEUED_SHARDS,
    #[cfg(test)]
    handoff_notifies: AtomicUsize::new(0),
};

/// Room for one shard in the queue, held until the shard is queued or the room given back.
struct ShardRoom<'a> {
    queue: &'a ShardQueue,
    foreground: bool,
}

impl ShardQueue {
    #[cfg(test)]
    fn new_for_test(foreground_cap: usize, speculative_cap: usize) -> Self {
        Self {
            slots: Mutex::new(ShardSlots {
                foreground: std::collections::VecDeque::new(),
                speculative: std::collections::VecDeque::new(),
                foreground_held: 0,
                speculative_held: 0,
                speculative_running: 0,
                consecutive_foreground: 0,
                closed: false,
            }),
            queued: Condvar::new(),
            foreground_room: Condvar::new(),
            speculative_room: Condvar::new(),
            started: AtomicUsize::new(0),
            foreground_cap,
            speculative_cap,
            handoff_notifies: AtomicUsize::new(0),
        }
    }

    fn slots(&self) -> std::sync::MutexGuard<'_, ShardSlots> {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn started_threads(&self) -> usize {
        self.started.load(Ordering::Acquire)
    }

    /// Waits until the requested lane has room for one more shard, and holds it. When `cancel`
    /// becomes `true` while waiting on the speculative lane, declines admission without stealing a
    /// wakeup from another waiting speculative producer.
    #[cfg(test)]
    fn hold_room<'a>(
        &'a self,
        foreground: bool,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Option<ShardRoom<'a>> {
        self.hold_room_with_timeout(foreground, cancel, std::time::Duration::from_millis(1))
    }

    #[cfg(test)]
    fn hold_room_with_timeout<'a>(
        &'a self,
        foreground: bool,
        cancel: Option<&std::sync::atomic::AtomicBool>,
        poll_timeout: std::time::Duration,
    ) -> Option<ShardRoom<'a>> {
        self.hold_room_with_expiry(foreground, cancel, None, poll_timeout)
    }

    fn hold_room_with_expiry<'a>(
        &'a self,
        foreground: bool,
        cancel: Option<&std::sync::atomic::AtomicBool>,
        deadline: Option<std::time::Instant>,
        poll_timeout: std::time::Duration,
    ) -> Option<ShardRoom<'a>> {
        let is_expired = || {
            cancel.is_some_and(|c| c.load(Ordering::Acquire))
                || deadline.is_some_and(|d| std::time::Instant::now() >= d)
        };
        let mut slots = self.slots();
        if foreground {
            while slots.foreground.len() + slots.foreground_held >= self.foreground_cap {
                slots = self
                    .foreground_room
                    .wait(slots)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            slots.foreground_held += 1;
            return Some(ShardRoom {
                queue: self,
                foreground: true,
            });
        }
        while slots.speculative.len() + slots.speculative_held >= self.speculative_cap {
            if is_expired() {
                return None;
            }
            #[cfg(test)]
            fire_speculative_hold_wait_hook();
            slots = if cancel.is_some() || deadline.is_some() {
                let wait = match deadline {
                    Some(d) => {
                        poll_timeout.min(d.saturating_duration_since(std::time::Instant::now()))
                    }
                    None => poll_timeout,
                };
                self.speculative_room
                    .wait_timeout(slots, wait)
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .0
            } else {
                self.speculative_room
                    .wait(slots)
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            };
        }
        if is_expired() {
            drop(slots);
            // Hand off available-space wakeup to any other waiting speculative producer.
            #[cfg(test)]
            self.handoff_notifies.fetch_add(1, Ordering::AcqRel);
            self.speculative_room.notify_one();
            return None;
        }
        slots.speculative_held += 1;
        Some(ShardRoom {
            queue: self,
            foreground: false,
        })
    }

    /// Removes all expired speculative entries under the queue lock, notifies admission waiters,
    /// and drops the expired closures outside the lock (firing their completion guards and
    /// releasing captured database views immediately).
    fn purge_expired_speculative(&self) -> usize {
        let mut expired: Vec<ShardRead> = Vec::new();
        {
            let mut slots = self.slots();
            let len = slots.speculative.len();
            for _ in 0..len {
                if let Some(item) = slots.speculative.pop_front() {
                    if item.expiry.is_expired() {
                        expired.push(item.read);
                    } else {
                        slots.speculative.push_back(item);
                    }
                }
            }
        }
        let purged = expired.len();
        if purged > 0 {
            self.speculative_room.notify_all();
        }
        for read in expired {
            drop_shard_contained(read);
        }
        purged
    }
}

impl ShardRoom<'_> {
    /// Queues `read` in the held room on its reserved lane.
    fn queue(self, read: ShardRead, expiry: SpeculativeExpiry) {
        let queue = self.queue;
        let foreground = self.foreground;
        std::mem::forget(self);
        let mut slots = queue.slots();
        if foreground {
            slots.foreground_held -= 1;
            slots.foreground.push_back(read);
        } else {
            slots.speculative_held -= 1;
            slots
                .speculative
                .push_back(QueuedSpeculative { read, expiry });
        }
        drop(slots);
        queue.queued.notify_one();
    }

    /// Releases the held reservation while publishing `cancel = true` under the same queue lock
    /// so a waiting cancellable producer cannot spuriously wake between the two operations and
    /// exit inside the wait loop before observing available room.
    #[cfg(test)]
    fn release_with_cancel(self, cancel: &std::sync::atomic::AtomicBool) {
        let queue = self.queue;
        let foreground = self.foreground;
        std::mem::forget(self);
        let mut slots = queue.slots();
        cancel.store(true, Ordering::Release);
        if foreground {
            slots.foreground_held -= 1;
            drop(slots);
            queue.foreground_room.notify_one();
        } else {
            slots.speculative_held -= 1;
            drop(slots);
            queue.speculative_room.notify_one();
        }
    }
}

impl Drop for ShardRoom<'_> {
    fn drop(&mut self) {
        let mut slots = self.queue.slots();
        if self.foreground {
            slots.foreground_held -= 1;
            drop(slots);
            self.queue.foreground_room.notify_one();
        } else {
            slots.speculative_held -= 1;
            drop(slots);
            self.queue.speculative_room.notify_one();
        }
    }
}

#[cfg(all(test, target_os = "linux", feature = "rocksdb-io-uring"))]
fn shard_read_started_threads() -> usize {
    SHARD_QUEUE.started_threads()
}

/// The shard-read threads' queue, once at least one of them runs. They are started on first
/// use; after a start that got none, the next is tried at most a second later.
fn shard_queue() -> Option<&'static ShardQueue> {
    static LAST_START: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    if SHARD_QUEUE.started_threads() > 0 {
        return Some(&SHARD_QUEUE);
    }
    let mut last_start = LAST_START
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if SHARD_QUEUE.started_threads() > 0 {
        return Some(&SHARD_QUEUE);
    }
    if last_start.is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(1)) {
        return None;
    }
    *last_start = Some(std::time::Instant::now());
    let target = shard_read_threads(ethrex_common::utils::effective_fast_cpus());
    for i in 0..target {
        let spawned = std::thread::Builder::new()
            .name(format!("shard-read-{i}"))
            .spawn(|| serve_shard_reads(&SHARD_QUEUE));
        if spawned.is_err() {
            break;
        }
        SHARD_QUEUE.started.fetch_add(1, Ordering::Release);
    }
    (SHARD_QUEUE.started_threads() > 0).then_some(&SHARD_QUEUE)
}

/// A shard-read thread. Production workers live as long as the process and register to run
/// RocksDB batched reads themselves; isolated test workers pass `register_rocksdb = false` so
/// short-lived test threads do not consume process-wide registration slots.
fn serve_shard_reads(queue: &ShardQueue) {
    serve_shard_reads_inner(queue, true);
}

fn serve_shard_reads_inner(queue: &ShardQueue, register_rocksdb: bool) {
    ON_SHARD_READ_THREAD.set(true);
    #[cfg(feature = "rocksdb")]
    if register_rocksdb {
        crate::backend::rocksdb::read_batches_on_this_thread();
    }
    #[cfg(not(feature = "rocksdb"))]
    let _ = register_rocksdb;
    struct SpeculativeRunGuard<'a>(&'a ShardQueue);
    impl Drop for SpeculativeRunGuard<'_> {
        fn drop(&mut self) {
            let mut slots = self.0.slots();
            slots.speculative_running = slots.speculative_running.saturating_sub(1);
            drop(slots);
            self.0.queued.notify_one();
        }
    }
    let mut slots = queue.slots();
    loop {
        let max_spec = speculative_worker_limit(queue.started_threads());
        match slots.pop_next(max_spec) {
            PoppedShard::Foreground(read) => {
                drop(slots);
                queue.foreground_room.notify_one();
                if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)) {
                    dispose_panic_payload(payload);
                }
                slots = queue.slots();
            }
            PoppedShard::Speculative(read) => {
                drop(slots);
                queue.speculative_room.notify_one();
                let _spec_guard = SpeculativeRunGuard(queue);
                if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)) {
                    dispose_panic_payload(payload);
                }
                drop(_spec_guard);
                slots = queue.slots();
            }
            PoppedShard::Expired(read) => {
                drop(slots);
                queue.speculative_room.notify_one();
                // Dropping the expired closure outside the lock fires its CompletionGuard
                // without running the read, containing any panicking capture destructor.
                drop_shard_contained(read);
                slots = queue.slots();
            }
            PoppedShard::Empty => {
                #[cfg(test)]
                if slots.closed {
                    return;
                }
                slots = queue
                    .queued
                    .wait(slots)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
    }
}

/// Runs `count` shards on the shard-read threads, building shard `i` with `shard(i)` only once
/// there is room to queue it, and returns their outputs in order, `None` for a shard that
/// panicked. At most `SHARDS_IN_FLIGHT_PER_BATCH` of them wait or run at a time. The shards run
/// on this thread instead when it is a shard-read thread itself, so a batch nested in a shard
/// never waits on the threads it occupies, or when no shard-read thread can be started.
fn run_shards<T: Send + 'static>(
    count: usize,
    shard: impl FnMut(usize) -> Box<dyn FnOnce() -> T + Send>,
) -> Vec<Option<T>> {
    run_shards_in_lane_with_expiry(
        count,
        SHARDS_IN_FLIGHT_PER_BATCH,
        true,
        false,
        &SpeculativeExpiry::default(),
        shard,
    )
}

fn run_shards_in_lane_with_expiry<T: Send + 'static>(
    count: usize,
    max_in_flight: usize,
    foreground: bool,
    allow_single_offload: bool,
    expiry: &SpeculativeExpiry,
    mut shard: impl FnMut(usize) -> Box<dyn FnOnce() -> T + Send>,
) -> Vec<Option<T>> {
    let mut run_here = || -> Vec<Option<T>> {
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            if expiry.is_expired() {
                out.resize_with(count, || None);
                break;
            }
            out.push(catch_shard_unwind(shard(i)));
        }
        out
    };
    #[cfg(test)]
    if SHARD_READ_THREADS_UNAVAILABLE.get() {
        return run_here();
    }
    if (count <= 1 && !allow_single_offload) || ON_SHARD_READ_THREAD.get() {
        return run_here();
    }
    let Some(queue) = shard_queue() else {
        return run_here();
    };
    run_shards_on_queue_with_expiry(queue, count, max_in_flight, foreground, expiry, shard)
}

#[cfg(test)]
fn run_shards_on_queue<T: Send + 'static>(
    queue: &ShardQueue,
    count: usize,
    max_in_flight: usize,
    foreground: bool,
    cancel: Option<&Arc<std::sync::atomic::AtomicBool>>,
    shard: impl FnMut(usize) -> Box<dyn FnOnce() -> T + Send>,
) -> Vec<Option<T>> {
    let expiry = SpeculativeExpiry::from_parts(cancel, None);
    run_shards_on_queue_with_expiry(queue, count, max_in_flight, foreground, &expiry, shard)
}

fn run_shards_on_queue_with_expiry<T: Send + 'static>(
    queue: &ShardQueue,
    count: usize,
    max_in_flight: usize,
    foreground: bool,
    expiry: &SpeculativeExpiry,
    mut shard: impl FnMut(usize) -> Box<dyn FnOnce() -> T + Send>,
) -> Vec<Option<T>> {
    let cancel_ref = expiry.cancel.as_deref();
    let in_flight_cap = max_in_flight.max(1);
    let (done, outputs) = std::sync::mpsc::channel();
    let mut ordered: Vec<Option<T>> = (0..count).map(|_| None).collect();
    let mut next = 0;
    let mut in_flight = 0;
    let mut cancelled = false;
    while (!cancelled && next < count) || in_flight > 0 {
        while !cancelled && next < count && in_flight < in_flight_cap {
            if expiry.is_expired() {
                cancelled = true;
                if !foreground {
                    queue.purge_expired_speculative();
                }
                break;
            }
            let Some(room) = queue.hold_room_with_expiry(
                foreground,
                cancel_ref,
                expiry.deadline,
                std::time::Duration::from_millis(1),
            ) else {
                cancelled = true;
                if !foreground {
                    queue.purge_expired_speculative();
                }
                break;
            };
            // Re-check expiry right before building the shard closure.
            if expiry.is_expired() {
                drop(room);
                cancelled = true;
                if !foreground {
                    queue.purge_expired_speculative();
                }
                break;
            }
            let read = shard(next);
            let index = next;
            struct CompletionGuard<U> {
                done: Option<std::sync::mpsc::Sender<(usize, Option<U>)>>,
                index: usize,
            }
            impl<U> Drop for CompletionGuard<U> {
                fn drop(&mut self) {
                    if let Some(done) = self.done.take() {
                        let _ = done.send((self.index, None));
                    }
                }
            }
            // Constructed BEFORE queuing and moved into the closure so purging/dropping an
            // unexecuted expired closure still notifies the waiting producer via `Drop`.
            let mut guard = CompletionGuard {
                done: Some(done.clone()),
                index,
            };
            let item_expiry = if foreground {
                SpeculativeExpiry::default()
            } else {
                expiry.clone()
            };
            room.queue(
                Box::new(move || {
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)) {
                        Ok(value) => {
                            if let Some(done) = guard.done.take() {
                                let _ = done.send((index, Some(value)));
                            }
                        }
                        Err(payload) => {
                            // Notify caller BEFORE disposing `payload` so even a chain of
                            // panicking payload destructors cannot strand the waiting batch or
                            // terminate the worker thread.
                            if let Some(done) = guard.done.take() {
                                let _ = done.send((index, None));
                            }
                            dispose_panic_payload(payload);
                        }
                    }
                }),
                item_expiry,
            );
            next += 1;
            in_flight += 1;
        }
        if in_flight == 0 {
            break;
        }
        if !foreground && (cancelled || expiry.is_expired()) {
            if !cancelled {
                queue.purge_expired_speculative();
            }
            // Return partial incomplete output immediately instead of blocking on still-running
            // shards (which own their read views and key slices and drop cleanly on completion).
            break;
        }
        // Every queued shard sends its output (or fires CompletionGuard when purged), and `done`
        // lives until this loop ends. When a speculative cancel flag or deadline is attached, poll
        // periodically so queued shards are purged promptly if expiry trips mid-wait.
        let received = if !foreground && expiry.has_expiry() {
            #[cfg(test)]
            fire_speculative_recv_wait_hook();
            let wait = expiry.wait_duration(std::time::Duration::from_millis(1));
            match outputs.recv_timeout(wait) {
                Ok(msg) => Some(msg),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if expiry.is_expired() {
                        queue.purge_expired_speculative();
                        #[cfg(test)]
                        fire_speculative_timeout_purge_hook();
                        break;
                    }
                    continue;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
            }
        } else {
            outputs.recv().ok()
        };
        let Some((index, output)) = received else {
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

/// Deduplicates a slice of indices already sorted by `keys[i]`.
///
/// Returns `None` when every key is already distinct (zero-allocation fast path). Otherwise
/// returns `Some((unique_indices, group_ends))`, where `unique_indices[u]` represents all
/// original positions in `sorted_indices[group_start..group_ends[u]]`.
fn dedup_sorted_indices<const KEY_LEN: usize>(
    keys: &[[u8; KEY_LEN]],
    sorted_indices: &[usize],
) -> Option<(Vec<usize>, Vec<usize>)> {
    if sorted_indices.windows(2).all(|w| keys[w[0]] != keys[w[1]]) {
        return None;
    }
    let mut unique = Vec::with_capacity(sorted_indices.len());
    let mut group_ends = Vec::with_capacity(sorted_indices.len());
    for (pos, &idx) in sorted_indices.iter().enumerate() {
        if unique
            .last()
            .is_some_and(|&prev_idx| keys[prev_idx] == keys[idx])
        {
            if let Some(end) = group_ends.last_mut() {
                *end = pos + 1;
            }
        } else {
            unique.push(idx);
            group_ends.push(pos + 1);
        }
    }
    Some((unique, group_ends))
}

/// Compact seen-index tracker: uses a single stack `u64` bitmask for batches of at most 64
/// unique keys (covering every `FLAT_KEYS_PER_SHARD` flat-KV shard with zero heap allocations)
/// and falls back to `Vec<bool>` for larger shards or batches (such as 256-key bytecode shards).
enum SeenSlots {
    Inline(u64),
    Heap(Vec<bool>),
}

impl SeenSlots {
    #[inline]
    fn new(len: usize) -> Self {
        if len <= 64 {
            Self::Inline(0)
        } else {
            Self::Heap(vec![false; len])
        }
    }

    /// Marks `idx` as seen and returns whether it was already seen.
    #[inline]
    fn mark(&mut self, idx: usize) -> bool {
        match self {
            Self::Inline(bits) => {
                let mask = 1u64 << idx;
                let prev = (*bits & mask) != 0;
                *bits |= mask;
                prev
            }
            Self::Heap(v) => std::mem::replace(&mut v[idx], true),
        }
    }

    #[inline]
    fn was_seen(&self, idx: usize) -> bool {
        match self {
            Self::Inline(bits) => (*bits & (1u64 << idx)) != 0,
            Self::Heap(v) => v[idx],
        }
    }
}

/// Zero-copy-capable pinned `multi_get` of `keys` in `table`, decoding each hit in-place with
/// `decode` and measuring backing-store I/O duration (excluding callback validation, decoding,
/// and scattering time) when `measure_io` is set.
///
/// Duplicate keys are deduplicated before calling the backend so every backend performs
/// exactly `unique_keys.len()` lookups, and both the latency threshold and `disk`/`warm`
/// weights in [`ReadCounts`] reflect that exact lookup count.
fn timed_multi_get_pinned_decoded<T>(
    read_view: &dyn StorageReadView,
    table: &'static str,
    keys: &[&[u8]],
    measure_io: bool,
    decode: impl FnMut(usize, &[u8]) -> Result<Option<T>, StoreError>,
) -> (Vec<Result<Option<T>, StoreError>>, ReadCounts) {
    timed_multi_get_pinned_decoded_with_clock(
        read_view,
        table,
        keys,
        measure_io,
        std::time::Instant::now,
        |start, end| end.saturating_duration_since(start),
        decode,
    )
}

fn timed_multi_get_pinned_decoded_with_clock<T, C: Copy>(
    read_view: &dyn StorageReadView,
    table: &'static str,
    keys: &[&[u8]],
    measure_io: bool,
    mut now: impl FnMut() -> C,
    elapsed: impl Fn(C, C) -> std::time::Duration,
    mut decode: impl FnMut(usize, &[u8]) -> Result<Option<T>, StoreError>,
) -> (Vec<Result<Option<T>, StoreError>>, ReadCounts) {
    if keys.is_empty() {
        return (Vec::new(), ReadCounts::ZERO);
    }

    struct DedupBatch<'a> {
        unique_keys: Vec<&'a [u8]>,
        positions: Vec<Vec<usize>>,
    }

    // Check for duplicates so every backend (including InMemoryBackend) executes one lookup
    // per distinct key and ReadCounts matches the actual number of backend lookups performed.
    let dedup_map: Option<DedupBatch<'_>> =
        if keys.len() <= 1 || keys.windows(2).all(|w| w[0] < w[1]) {
            // Empty, single-key, or strictly increasing: guaranteed duplicate-free with zero allocs.
            None
        } else {
            let mut by_key: rustc_hash::FxHashMap<&[u8], usize> =
                rustc_hash::FxHashMap::with_capacity_and_hasher(keys.len(), Default::default());
            let mut unique_keys: Vec<&[u8]> = Vec::with_capacity(keys.len());
            let mut positions: Vec<Vec<usize>> = Vec::with_capacity(keys.len());
            for (idx, &k) in keys.iter().enumerate() {
                if let Some(&u_idx) = by_key.get(k) {
                    positions[u_idx].push(idx);
                } else {
                    let u_idx = unique_keys.len();
                    by_key.insert(k, u_idx);
                    unique_keys.push(k);
                    positions.push(vec![idx]);
                }
            }
            if unique_keys.len() == keys.len() {
                None
            } else {
                Some(DedupBatch {
                    unique_keys,
                    positions,
                })
            }
        };

    let query_keys: &[&[u8]] = match dedup_map.as_ref() {
        Some(batch) => batch.unique_keys.as_slice(),
        None => keys,
    };
    let query_len = query_keys.len();

    let mut out: Vec<Result<Option<T>, StoreError>> = (0..keys.len()).map(|_| Ok(None)).collect();
    let mut seen = SeenSlots::new(query_len);
    let mut delivered_unique = 0usize;
    let mut duplicate_query_pos: Option<usize> = None;
    let mut out_of_bounds_pos: Option<usize> = None;

    let start = measure_io.then(&mut now);
    let mut callback_elapsed = std::time::Duration::ZERO;
    read_view.multi_get_pinned_with(table, query_keys, &mut |q_pos, res| {
        let cb_start = measure_io.then(&mut now);
        if q_pos >= query_len {
            out_of_bounds_pos.get_or_insert(q_pos);
        } else if seen.mark(q_pos) {
            duplicate_query_pos.get_or_insert(q_pos);
        } else {
            delivered_unique += 1;
            let target_indices: &[usize] = match dedup_map.as_ref() {
                Some(batch) => batch.positions[q_pos].as_slice(),
                None => std::slice::from_ref(&q_pos),
            };
            match res {
                Ok(Some(bytes)) => {
                    for &orig_pos in target_indices {
                        out[orig_pos] = decode(orig_pos, bytes);
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    if let Some((&last, rest)) = target_indices.split_last() {
                        let msg = err.to_string();
                        for &orig_pos in rest {
                            out[orig_pos] = Err(StoreError::Custom(msg.clone()));
                        }
                        out[last] = Err(err);
                    }
                }
            }
        }
        if let Some(t0) = cb_start {
            callback_elapsed = callback_elapsed.saturating_add(elapsed(t0, now()));
        }
    });
    if let Some(pos) = out_of_bounds_pos {
        let msg = format!(
            "Storage backend emitted out-of-bounds multi_get_pinned_with index {pos} for table {table} (len {query_len})"
        );
        return (
            (0..keys.len())
                .map(|_| Err(StoreError::Custom(msg.clone())))
                .collect(),
            ReadCounts::ZERO,
        );
    }
    if let Some(pos) = duplicate_query_pos {
        let msg = format!(
            "Storage backend emitted duplicate multi_get_pinned_with result for table {table} index {pos}"
        );
        return (
            (0..keys.len())
                .map(|_| Err(StoreError::Custom(msg.clone())))
                .collect(),
            ReadCounts::ZERO,
        );
    }
    if delivered_unique != query_len {
        for q_pos in 0..query_len {
            if !seen.was_seen(q_pos) {
                let target_indices: &[usize] = match dedup_map.as_ref() {
                    Some(batch) => batch.positions[q_pos].as_slice(),
                    None => std::slice::from_ref(&q_pos),
                };
                for &orig_pos in target_indices {
                    out[orig_pos] = Err(StoreError::Custom(format!(
                        "Storage backend omitted multi_get_pinned_with result for table {table} index {orig_pos}"
                    )));
                }
            }
        }
        return (out, ReadCounts::ZERO);
    }
    let counts = start.map_or(ReadCounts::ZERO, |t_start| {
        let total_elapsed = elapsed(t_start, now());
        let io_elapsed = total_elapsed.saturating_sub(callback_elapsed);
        ReadCounts::from_batch(io_elapsed, query_len)
    });
    (out, counts)
}

#[allow(clippy::too_many_arguments)]
fn single_shard_flat_multi_get_into_with_clock<const KEY_LEN: usize, T: Copy, C: Copy>(
    read_view: &dyn StorageReadView,
    table: &'static str,
    keys: &[[u8; KEY_LEN]],
    sorted_indices: &[usize],
    unique_indices: &[usize],
    group_ends: Option<&[usize]>,
    results: &mut [Option<T>],
    measure_io: bool,
    mut now: impl FnMut() -> C,
    elapsed: impl Fn(C, C) -> std::time::Duration,
    mut decode: impl FnMut(&[u8]) -> Result<Option<T>, StoreError>,
) -> Result<ReadCounts, StoreError> {
    let query_len = unique_indices.len();
    debug_assert!(query_len <= FLAT_KEYS_PER_SHARD);
    let mut key_refs: [&[u8]; FLAT_KEYS_PER_SHARD] = [&[]; FLAT_KEYS_PER_SHARD];
    for (dst, &idx) in key_refs[..query_len].iter_mut().zip(unique_indices) {
        *dst = keys[idx].as_slice();
    }

    let mut seen = SeenSlots::new(query_len);
    let mut delivered_unique = 0usize;
    let mut duplicate_query_pos: Option<usize> = None;
    let mut out_of_bounds_pos: Option<usize> = None;
    let mut first_err: Option<(usize, StoreError)> = None;

    let start = measure_io.then(&mut now);
    let mut callback_elapsed = std::time::Duration::ZERO;
    read_view.multi_get_pinned_with(table, &key_refs[..query_len], &mut |q_pos, res| {
        let cb_start = measure_io.then(&mut now);
        if q_pos >= query_len {
            out_of_bounds_pos.get_or_insert(q_pos);
        } else if seen.mark(q_pos) {
            duplicate_query_pos.get_or_insert(q_pos);
        } else {
            delivered_unique += 1;
            let decoded = match res {
                Ok(Some(bytes)) => decode(bytes),
                Ok(None) => Ok(None),
                Err(err) => Err(err),
            };
            match decoded {
                Ok(val) => {
                    if let Some(ends) = group_ends {
                        let group_start = if q_pos == 0 { 0 } else { ends[q_pos - 1] };
                        for &slot in &sorted_indices[group_start..ends[q_pos]] {
                            results[slot] = val;
                        }
                    } else {
                        results[unique_indices[q_pos]] = val;
                    }
                }
                Err(err) => {
                    if first_err.as_ref().is_none_or(|(pos, _)| q_pos < *pos) {
                        first_err = Some((q_pos, err));
                    }
                }
            }
        }
        if let Some(t0) = cb_start {
            callback_elapsed = callback_elapsed.saturating_add(elapsed(t0, now()));
        }
    });
    if let Some(pos) = out_of_bounds_pos {
        return Err(StoreError::Custom(format!(
            "Storage backend emitted out-of-bounds multi_get_pinned_with index {pos} for table {table} (len {query_len})"
        )));
    }
    if let Some(pos) = duplicate_query_pos {
        return Err(StoreError::Custom(format!(
            "Storage backend emitted duplicate multi_get_pinned_with result for table {table} index {pos}"
        )));
    }
    if delivered_unique != query_len {
        let missing = (0..query_len).find(|&pos| !seen.was_seen(pos)).unwrap_or(0);
        return Err(StoreError::Custom(format!(
            "Storage backend omitted multi_get_pinned_with result for table {table} index {missing}"
        )));
    }
    if let Some((_, err)) = first_err {
        return Err(err);
    }
    let counts = start.map_or(ReadCounts::ZERO, |t_start| {
        let io_elapsed = elapsed(t_start, now()).saturating_sub(callback_elapsed);
        ReadCounts::from_batch(io_elapsed, query_len)
    });
    Ok(counts)
}

/// Sharded `multi_get_pinned_with` of sorted fixed-size keys in `table`, decoding each hit
/// directly into `results` inside the callback.
///
/// For single-shard batches (`unique_indices.len() <= FLAT_KEYS_PER_SHARD`), keys are passed
/// via a stack-allocated slice and decoded directly into `results` with zero intermediate
/// result buffers (zero-copy on RocksDB inline/point-read routes; under `rocksdb-io-uring`,
/// unregistered callers reading 3–16 distinct keys still go through the RocksDB read pool, which
/// copies hit values before invoking the callback). Larger batches split into contiguous
/// `FLAT_KEYS_PER_SHARD`-key shards read in parallel on the registered `shard-read` threads
/// (inline pinned slices). Callback validation, decoding, and scattering time are excluded from
/// `ReadCounts` when `measure_io` is set.
#[allow(clippy::too_many_arguments)]
fn sharded_flat_multi_get_into<const KEY_LEN: usize, T: Copy + Send + 'static>(
    read_view: &Arc<dyn StorageReadView>,
    table: &'static str,
    keys: &[[u8; KEY_LEN]],
    sorted_indices: &[usize],
    results: &mut [Option<T>],
    measure_io: bool,
    what: &'static str,
    decode: fn(&[u8]) -> Result<Option<T>, StoreError>,
) -> Result<ReadCounts, StoreError> {
    let dedup = dedup_sorted_indices(keys, sorted_indices);
    let unique_indices: &[usize] = match dedup.as_ref() {
        Some((unique, _)) => unique.as_slice(),
        None => sorted_indices,
    };
    let group_ends: Option<&[usize]> = dedup.as_ref().map(|(_, ends)| ends.as_slice());

    if unique_indices.len() <= FLAT_KEYS_PER_SHARD {
        return single_shard_flat_multi_get_into_with_clock(
            read_view.as_ref(),
            table,
            keys,
            sorted_indices,
            unique_indices,
            group_ends,
            results,
            measure_io,
            std::time::Instant::now,
            |start, end| end.saturating_duration_since(start),
            decode,
        );
    }

    let shards: Vec<&[usize]> = unique_indices.chunks(FLAT_KEYS_PER_SHARD).collect();
    let outputs = run_shards(shards.len(), |i| {
        let shard_keys: Vec<[u8; KEY_LEN]> = shards[i].iter().map(|&idx| keys[idx]).collect();
        let read_view = Arc::clone(read_view);
        Box::new(move || {
            let mut key_refs: [&[u8]; FLAT_KEYS_PER_SHARD] = [&[]; FLAT_KEYS_PER_SHARD];
            let len = shard_keys.len();
            for (dst, key) in key_refs[..len].iter_mut().zip(&shard_keys) {
                *dst = key.as_slice();
            }
            timed_multi_get_pinned_decoded(
                read_view.as_ref(),
                table,
                &key_refs[..len],
                measure_io,
                |_, bytes| decode(bytes),
            )
        }) as Shard<Option<T>>
    });
    let (decoded, counts) =
        ordered_shard_outputs(shards.iter().map(|shard| shard.len()), outputs, what);
    if let Some(ends) = group_ends {
        let mut start = 0usize;
        for (res, &end) in decoded.into_iter().zip(ends) {
            let val = res?;
            for &slot in &sorted_indices[start..end] {
                results[slot] = val;
            }
            start = end;
        }
    } else {
        for (&slot, res) in unique_indices.iter().zip(decoded) {
            results[slot] = res?;
        }
    }
    Ok(counts)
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
    let size = rocksdb_block_cache_size_beside_flat_state_for(limit);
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

const GIB: usize = 1024 * 1024 * 1024;

/// Smallest memory limit for which the flat state cache is enabled by default.
pub const FLAT_STATE_CACHE_MIN_MEMORY_BYTES: usize = 8 * GIB;

/// Largest memory limit sized as a constrained host. Up to it the flat state cache gets
/// 2 GiB, paid for by a lower block cache ceiling
/// ([`CONSTRAINED_ROCKSDB_BLOCK_CACHE_MAX_BYTES`]) and a smaller default bytecode cache
/// ([`CONSTRAINED_CODE_CACHE_SIZE`]), so the node's memory does not grow.
pub const CONSTRAINED_MEMORY_MAX_BYTES: usize = 32 * GIB;

/// Block cache ceiling on a constrained host, still above the ~8 GiB floor where the
/// filter set starts to thrash (see [`MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES`]).
pub const CONSTRAINED_ROCKSDB_BLOCK_CACHE_MAX_BYTES: usize = 10 * GIB;

/// Default bytecode cache budget on a constrained host: 1.25 GiB.
pub const CONSTRAINED_CODE_CACHE_SIZE: u64 = 1280 * 1024 * 1024;

/// Byte budget of the flat state cache, split between storage slots and accounts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FlatStateCacheBudget {
    /// Bytes for storage slots.
    pub slot_bytes: usize,
    /// Bytes for account states.
    pub account_bytes: usize,
}

impl FlatStateCacheBudget {
    /// Whether the budget allows any entry at all.
    pub fn is_enabled(&self) -> bool {
        self.slot_bytes > 0 || self.account_bytes > 0
    }
}

fn is_constrained(memory_limit: usize) -> bool {
    (FLAT_STATE_CACHE_MIN_MEMORY_BYTES..=CONSTRAINED_MEMORY_MAX_BYTES).contains(&memory_limit)
}

/// The smaller of physical memory and the cgroup limit, read once; `None` when neither can
/// be read.
pub fn detected_memory_limit_bytes() -> Option<usize> {
    static LIMIT: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        [physical_memory_bytes(), cgroup_memory_limit_bytes()]
            .into_iter()
            .flatten()
            .min()
    })
}

/// Default flat state cache budget for a detected memory limit: none under
/// [`FLAT_STATE_CACHE_MIN_MEMORY_BYTES`] or when the limit is unknown, 1.5 GiB of slots and
/// 0.5 GiB of accounts up to [`CONSTRAINED_MEMORY_MAX_BYTES`], twice that above it.
pub fn flat_state_cache_budget_for(memory_limit: Option<usize>) -> FlatStateCacheBudget {
    match memory_limit {
        Some(limit) if is_constrained(limit) => FlatStateCacheBudget {
            slot_bytes: 3 * GIB / 2,
            account_bytes: GIB / 2,
        },
        Some(limit) if limit > CONSTRAINED_MEMORY_MAX_BYTES => FlatStateCacheBudget {
            slot_bytes: 3 * GIB,
            account_bytes: GIB,
        },
        _ => FlatStateCacheBudget::default(),
    }
}

/// [`rocksdb_block_cache_size_for`], with the ceiling lowered to
/// [`CONSTRAINED_ROCKSDB_BLOCK_CACHE_MAX_BYTES`] on a constrained host, where the flat state
/// cache takes the difference.
pub fn rocksdb_block_cache_size_beside_flat_state_for(memory_limit: Option<usize>) -> usize {
    let size = rocksdb_block_cache_size_for(memory_limit);
    match memory_limit {
        Some(limit) if is_constrained(limit) => size.min(CONSTRAINED_ROCKSDB_BLOCK_CACHE_MAX_BYTES),
        _ => size,
    }
}

/// Default bytecode cache budget for a detected memory limit: [`CONSTRAINED_CODE_CACHE_SIZE`]
/// on a constrained host, [`CODE_CACHE_MAX_SIZE`] otherwise.
pub fn code_cache_size_for(memory_limit: Option<usize>) -> u64 {
    match memory_limit {
        Some(limit) if is_constrained(limit) => CONSTRAINED_CODE_CACHE_SIZE,
        _ => CODE_CACHE_MAX_SIZE,
    }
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
    /// Byte budget of the bytecode cache. `None` sizes it to the detected memory limit
    /// ([`code_cache_size_for`]); in-memory stores keep [`CODE_CACHE_MAX_SIZE`].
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
#[derive(Debug, PartialEq)]
enum FKVGeneratorControlMessage {
    Stop,
    Continue,
    /// Clear & regenerate flat-KV from the current on-disk trie (e.g. after deep-reorg
    /// reconciliation over a range whose journal entries lacked flat-KV pre-images).
    Restart,
}

/// Marker in `MISC_VALUES` indicating that `STORAGE_FLATKEYVALUE` was built and maintained with
/// storage-wipe flat-KV tombstoning enabled (no pre-upgrade orphaned storage rows).
const FKV_STORAGE_CLEAN_KEY: &[u8] = b"fkv_storage_clean_v1";

/// Monotonic highest block height in `MISC_VALUES` whose journaled commit (or FKV generation)
/// overlapped an incomplete flat-KV frontier, meaning flat-KV pre-images for blocks `<= height`
/// may be incomplete and reconciliation unwinding across `height` must rebuild flat-KV.
const FKV_INCOMPLETE_JOURNAL_UPTO_KEY: &[u8] = b"fkv_incomplete_journal_upto";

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

/// Reaches a crash point of the storage write path (see [`crate::failpoint`]). Compiles to
/// nothing outside tests and the `testing` feature.
/// `$block` is the block the write is about, if any, and `$detail` a closure returning
/// what it writes, as `key=value` pairs, for the crash report.
macro_rules! crash_point {
    ($point:ident) => {
        crash_point!($point, None, String::new)
    };
    ($point:ident, $block:expr, $detail:expr) => {
        #[cfg(any(test, feature = "testing"))]
        crate::failpoint::hit(crate::failpoint::CrashPoint::$point, $block, $detail);
    };
}

/// Lowercase hex, for crash reports.
#[cfg(any(test, feature = "testing"))]
fn hex_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A block number or `-`, for crash reports.
#[cfg(any(test, feature = "testing"))]
fn number_or_dash(number: Option<BlockNumber>) -> String {
    number.map_or_else(|| "-".to_string(), |n| n.to_string())
}

/// Key used to persist the `flushed_upto` block number in `MISC_VALUES`.
pub(crate) const FLUSHED_UPTO_KEY: &[u8] = b"bodies_flushed_upto";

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

/// Most shards a [`ShardedCodeCache`] or [`ShardedCodeMetadataCache`] is split into.
const CODE_CACHE_MAX_SHARDS: usize = 64;

/// Smallest budget a [`ShardedCodeCache`] shard gets. A shard holds whole contracts only, so
/// splitting a small budget finely would leave shards too small for the largest contracts
/// (~72 KiB accounted each); below twice this budget the cache stays a single shard.
const CODE_CACHE_MIN_SHARD_SIZE: u64 = 8 * 1024 * 1024;

/// [`CodeCache`] split into shards, each with its own lock and an equal part of the budget, so
/// block execution, the warmers and RPC readers looking up different codes do not wait on one
/// another.
///
/// A code's shard comes from a seeded hash of its code hash: with a fixed rule (such as the
/// hash's first byte) a deployer could grind its code into one shard and crowd out every other
/// contract cached there.
struct ShardedCodeCache {
    shards: Box<[Mutex<CodeCache>]>,
    shard_hasher: SeededState,
    /// The budget the shards share.
    max_size: u64,
}

impl std::fmt::Debug for ShardedCodeCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShardedCodeCache")
            .field("shards", &self.shards.len())
            .field("max_size", &self.max_size)
            .finish_non_exhaustive()
    }
}

impl ShardedCodeCache {
    fn new(max_size: u64) -> Self {
        let wanted = usize::try_from(max_size / CODE_CACHE_MIN_SHARD_SIZE).unwrap_or(usize::MAX);
        let shard_count = if wanted < 2 {
            1
        } else {
            (1usize << wanted.ilog2()).min(CODE_CACHE_MAX_SHARDS)
        };
        let shard_size = max_size / shard_count as u64;
        let shards = (0..shard_count)
            .map(|_| {
                Mutex::new(CodeCache {
                    max_size: shard_size,
                    ..CodeCache::default()
                })
            })
            .collect();
        Self {
            shards,
            shard_hasher: SeededState::default(),
            max_size,
        }
    }

    fn shard_index(&self, code_hash: &H256) -> usize {
        shard_of(self.shard_hasher.hash_one(code_hash), self.shards.len())
    }

    fn shard(&self, code_hash: &H256) -> Result<MutexGuard<'_, CodeCache>, StoreError> {
        self.shards[self.shard_index(code_hash)]
            .lock()
            .map_err(|_| StoreError::LockError)
    }

    fn is_poisoned(&self) -> bool {
        self.shards.iter().any(|shard| shard.is_poisoned())
    }
}

/// The code-metadata LRU split into [`CODE_CACHE_MAX_SHARDS`] shards that share
/// [`CODE_METADATA_CACHE_MAX_ENTRIES`] evenly, picked like [`ShardedCodeCache`]'s.
struct ShardedCodeMetadataCache {
    shards: Box<[Mutex<LruCache<H256, CodeMetadata, SeededState>>]>,
    shard_hasher: SeededState,
}

impl std::fmt::Debug for ShardedCodeMetadataCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShardedCodeMetadataCache")
            .field("shards", &self.shards.len())
            .finish_non_exhaustive()
    }
}

impl Default for ShardedCodeMetadataCache {
    fn default() -> Self {
        let per_shard = NonZeroUsize::new(CODE_METADATA_CACHE_MAX_ENTRIES / CODE_CACHE_MAX_SHARDS)
            .unwrap_or(NonZeroUsize::MIN);
        Self {
            shards: (0..CODE_CACHE_MAX_SHARDS)
                .map(|_| Mutex::new(LruCache::with_hasher(per_shard, SeededState::default())))
                .collect(),
            shard_hasher: SeededState::default(),
        }
    }
}

impl ShardedCodeMetadataCache {
    fn shard(
        &self,
        code_hash: &H256,
    ) -> Result<MutexGuard<'_, LruCache<H256, CodeMetadata, SeededState>>, StoreError> {
        let index = shard_of(self.shard_hasher.hash_one(code_hash), self.shards.len());
        self.shards[index].lock().map_err(|_| StoreError::LockError)
    }
}

/// Commits of trie layers to disk, so a reader can tell whether the layer cache it cloned and
/// the disk it reads describe the same state.
#[derive(Debug, Default)]
struct TrieCommits {
    inner: Mutex<TrieCommitMarker>,
    /// Lock-free mirror of `TrieCommitMarker::generation` (even while idle, odd while a commit
    /// to disk is in progress). Updated under `inner` lock before releasing so any reader that
    /// observes an unchanged even generation after reading live state is guaranteed no commit
    /// started before or during that read.
    generation: AtomicU64,
}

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
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Marks a commit of the layers up to `root` as in progress until the returned guard drops.
    fn begin(&self, root: H256) -> TrieCommitInProgress<'_> {
        let mut marker = self.lock();
        marker.generation += 1;
        marker.committing = root;
        self.generation.store(marker.generation, Ordering::Release);
        TrieCommitInProgress(self)
    }

    fn marker(&self) -> TrieCommitMarker {
        *self.lock()
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
}

impl Drop for TrieCommitInProgress<'_> {
    fn drop(&mut self) {
        let mut marker = self.0.lock();
        marker.generation += 1;
        self.0
            .generation
            .store(marker.generation, Ordering::Release);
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
    flatkeyvalue_control_tx: std::sync::mpsc::SyncSender<FKVGeneratorControlMessage>,
    /// In-memory overlay of block data not yet flushed to disk.
    block_data_buffer: Arc<RwLock<BlockDataBuffer>>,
    /// Serializes FIFO ordering across `apply_updates`, overlay lifecycle commands, and
    /// [`Store::shutdown`] so `reorg_generation` checks + inline staging + channel enqueueing stay
    /// atomic with respect to overlay swaps and shutdown.
    persist_order_lock: Arc<Mutex<()>>,
    /// Lock-free channel handle to the single persist worker (`None` once [`Store::shutdown`]
    /// closes submissions). Wait-free loads let [`SafeCommitPauseGuard::drop`] and
    /// `notify_safe_commit_nonblocking` wake the worker without ever contending on
    /// `persist_order_lock`.
    persist_tx: Arc<ArcSwapOption<std::sync::mpsc::SyncSender<PersistMessage>>>,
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
    /// Headers of recent heights the database holds, kept in memory (see
    /// [`RecentHeaders`]).
    recent_headers: Arc<RecentHeaders>,
    /// Last computed FlatKeyValue for incremental updates.
    last_computed_flatkeyvalue: Arc<RwLock<Vec<u8>>>,
    /// Latched to `true` once FlatKeyValue generation has durably reached `[0xff]`.
    /// Enables lock-free, zero-allocation direct FlatKeyValue reads on `Store`.
    fkv_complete: Arc<std::sync::atomic::AtomicBool>,
    /// Default budget of the flat state cache kept by block execution above this store.
    flat_state_cache_budget: FlatStateCacheBudget,
    /// `true` iff `INVALID_CHAINS` may hold any entry. On a live node `INVALID_CHAINS` is
    /// almost always empty, so checking this atomic avoids spawning a blocking RocksDB read
    /// transaction on every `engine_newPayload`.
    has_invalid_chains: Arc<std::sync::atomic::AtomicBool>,

    /// Cache for account bytecodes, keyed by the bytecode hash.
    /// Note that we don't remove entries on account code changes, since
    /// those changes already affect the code hash stored in the account, and only
    /// may result in this cache having useless data.
    account_code_cache: Arc<ShardedCodeCache>,

    /// Cache for code metadata (code length), keyed by the bytecode hash.
    ///
    /// Bounded: `EXTCODESIZE` reads this on the execution path, so an unbounded map
    /// would grow by one entry per distinct contract ever asked for a length and never
    /// give the memory back. See [`CODE_METADATA_CACHE_MAX_ENTRIES`]. Seeded, like
    /// [`CodeCache`].
    code_metadata_cache: Arc<ShardedCodeMetadataCache>,

    /// Serializes concurrent `forkchoice_update` callers so that the cache
    /// update and the DB write transaction remain mutually ordered.
    fcu_lock: Arc<tokio::sync::Mutex<()>>,

    /// Canonical safe-commit state root, computed after each forkchoice update.
    ///
    /// Shared with the [`TrieLayerCache`] so that the Store can update the cell without
    /// replacing the cache Arc. `H256::zero()` means "no safe commit point yet". Lock-free via
    /// [`ArcSwap`] so RAII pause guards never block on an `RwLock`.
    safe_commit_root: Arc<ArcSwap<H256>>,
    /// Monotonic counter bumped on every overlay install, abort, explicit clear, or
    /// reconciliation-driven overlay clear so [`TrieReadContext::live_reads_consistent_since`]
    /// detects overlay transitions in addition to disk commits.
    overlay_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Active count of [`SafeCommitPauseGuard`] holders pausing ALL background trie commits
    /// (both safe-commit and depth-gated FullSync commits) during FCU branch verification and
    /// promotion.
    commits_paused: Arc<std::sync::atomic::AtomicUsize>,
    /// Lock-free flag set whenever a safe-commit flush was skipped during a commit pause or
    /// requested when a pause ends; drained by the persist worker once `commits_paused == 0`.
    pending_safe_commit: Arc<std::sync::atomic::AtomicBool>,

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

    /// What the forkchoice writes, kept in memory: recent canonical hashes, the safe and
    /// finalized numbers and the head last committed (see [`CanonicalChainCache`]).
    canonical: Arc<CanonicalChainCache>,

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
        let persist_order_lock = self.persist_order_lock.clone();
        let persist_tx = self.persist_tx.clone();
        tokio::task::spawn_blocking(move || {
            let (ack_tx, ack_rx) = sync_channel::<Result<(), StoreError>>(1);
            {
                let _order = persist_order_lock
                    .lock()
                    .map_err(|_| StoreError::LockError)?;
                let tx_guard = persist_tx.load();
                let tx = tx_guard.as_ref().ok_or_else(|| {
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
        // Wait for any in-flight blocking forkchoice commit or overlay install to finish and
        // disarm/rollback before closing `persist_tx` and flushing the backend.
        let _fcu_guard = self.fcu_lock.lock().await;
        // A pinned state holds a database snapshot.
        self.latest_block_header.release_pinned_states(|_| true);
        let persist_order_lock = self.persist_order_lock.clone();
        let persist_tx = self.persist_tx.clone();
        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || {
            let (ack_tx, ack_rx) = sync_channel::<Result<(), StoreError>>(1);
            {
                // Atomically close future submissions and enqueue `Shutdown` under the
                // same lock `apply_updates` holds while staging + sending, so no block
                // can ever be accepted after `Shutdown` is queued.
                let _order = persist_order_lock
                    .lock()
                    .map_err(|_| StoreError::LockError)?;
                let tx = persist_tx.swap(None).ok_or_else(|| {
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

    /// The headers [`Self::get_block_header`] gives for blocks `first..=last` that `keep`
    /// accepts, in block order, and the first of those blocks found without a header, where
    /// the read stops. Every header is read through one read view of the database, with
    /// no copy of the stored canonical hash or header. Read on the calling thread.
    pub fn get_block_headers_sync<F>(
        &self,
        first: BlockNumber,
        last: BlockNumber,
        keep: F,
    ) -> Result<(Vec<BlockHeader>, Option<BlockNumber>), StoreError>
    where
        F: FnMut(&BlockHeader) -> bool,
    {
        self.get_block_headers_sync_skipping(first, last, |_, _| false, keep)
    }

    /// [`Self::get_block_headers_sync`] for a reader that already holds what it needs of
    /// some of those blocks: each block's canonical hash is handed to `known` first, and a
    /// block it accepts is not read further, kept, or found without a header. A canonical
    /// hash read from the database is not kept in memory, so a scan over old heights does
    /// not take the place of the recent ones the forkchoice reads.
    pub fn get_block_headers_sync_skipping<K, F>(
        &self,
        first: BlockNumber,
        last: BlockNumber,
        mut known: K,
        mut keep: F,
    ) -> Result<(Vec<BlockHeader>, Option<BlockNumber>), StoreError>
    where
        K: FnMut(BlockNumber, BlockHash) -> bool,
        F: FnMut(&BlockHeader) -> bool,
    {
        let txn = self.backend.begin_read()?;
        let latest = self.latest_block_header.get();
        let mut kept = Vec::new();
        for block_number in first..=last {
            let Some(block_hash) = self.canonical_hash_in(txn.as_ref(), &latest, block_number)?
            else {
                return Ok((kept, Some(block_number)));
            };
            if known(block_number, block_hash) {
                continue;
            }
            let Some(header) =
                self.block_header_in(txn.as_ref(), &latest, block_number, block_hash)?
            else {
                return Ok((kept, Some(block_number)));
            };
            if keep(&header) {
                kept.push(header);
            }
        }
        Ok((kept, None))
    }

    /// The canonical hash of `block_number`, `latest` being the latest header: from memory
    /// when kept there, else read through `txn` and not kept.
    fn canonical_hash_in(
        &self,
        txn: &dyn StorageReadView,
        latest: &BlockHeader,
        block_number: BlockNumber,
    ) -> Result<Option<BlockHash>, StoreError> {
        if block_number == latest.number {
            return Ok(Some(latest.hash()));
        }
        if let Some(hash) = self.canonical.get(block_number) {
            return Ok(Some(hash));
        }
        let mut canonical_hash = None;
        txn.get_pinned_with(
            CANONICAL_BLOCK_HASHES,
            block_number.to_le_bytes().as_slice(),
            &mut |bytes| canonical_hash = Some(H256::decode(bytes)),
        )?;
        Ok(canonical_hash.transpose()?)
    }

    /// The header of `block_hash`, the canonical block at `block_number`, `latest` being the
    /// latest header, as [`Self::get_block_header`] gives it, reading the database through
    /// `txn`.
    fn block_header_in(
        &self,
        txn: &dyn StorageReadView,
        latest: &BlockHeader,
        block_number: BlockNumber,
        block_hash: BlockHash,
    ) -> Result<Option<BlockHeader>, StoreError> {
        if block_hash == latest.hash() {
            return Ok(Some(latest.clone()));
        }
        // Bound on its own so the buffer's read guard is released before the read below.
        let buffered = self.buffer()?.get_header(&block_hash);
        if buffered.is_some() {
            return Ok(buffered);
        }
        if let Some(header) = self.recent_headers.get(block_number, &block_hash) {
            return Ok(Some((*header).clone()));
        }
        let hash_key = encode_h256_rlp(&block_hash);
        let mut header = None;
        txn.get_pinned_with(HEADERS, &hash_key, &mut |bytes| {
            header = Some(BlockHeader::decode(bytes))
        })?;
        let Some(header) = header.transpose()? else {
            return Ok(None);
        };
        // Set the hash so it is not computed again.
        let _ = header.hash.set(block_hash);
        Ok(Some(header))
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
        let canonical = self.canonical.clone();
        let recent_headers = self.recent_headers.clone();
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
            let committed = txn.commit();
            // Forgotten whether or not the write committed, and the head committed last is
            // no longer known to be the table's.
            canonical.invalidate([block_number]);
            recent_headers.remove(block_number, &hash);
            committed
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

    /// [`Self::get_block_body_by_hash`] on the calling thread, for callers already off the
    /// async executor.
    pub fn get_block_body_by_hash_sync(
        &self,
        block_hash: BlockHash,
    ) -> Result<Option<BlockBody>, StoreError> {
        if let Some(b) = self.buffer()?.get_buffered_block(&block_hash) {
            return Ok(Some(b.body.clone()));
        }
        self.read(BODIES, block_hash.encode_to_vec())?
            .map(|bytes| BlockBodyRLP::from_bytes(bytes).to())
            .transpose()
            .map_err(StoreError::from)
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
        if let Some(header) = self.recent_headers.get_by_hash(&block_hash) {
            return Ok(Some((*header).clone()));
        }
        let header = self.load_block_header_by_hash(block_hash)?;
        if let Some(header) = &header {
            self.keep_if_recent(header, latest.number);
        }
        Ok(header)
    }

    /// The header of `block_hash`, the canonical block at `block_number`, read as
    /// [`Self::get_block_header_by_hash`] reads it but found among the recent headers by
    /// its height, which a lookup by hash alone may miss.
    fn get_block_header_at(
        &self,
        block_number: BlockNumber,
        block_hash: BlockHash,
    ) -> Result<Option<BlockHeader>, StoreError> {
        let latest = self.latest_block_header.get();
        if block_hash == latest.hash() {
            return Ok(Some((*latest).clone()));
        }
        if let Some(h) = self.buffer()?.get_header(&block_hash) {
            return Ok(Some(h));
        }
        if let Some(header) = self.recent_headers.get(block_number, &block_hash) {
            return Ok(Some((*header).clone()));
        }
        let header = self.load_block_header_by_hash(block_hash)?;
        if let Some(header) = &header {
            self.keep_if_recent(header, latest.number);
        }
        Ok(header)
    }

    /// Keeps `header`, just read from the database, among the recent headers when its
    /// height is among the recent ones below `latest_number` or above it: a read of an
    /// older block would only take the slot of a recent one.
    fn keep_if_recent(&self, header: &BlockHeader, latest_number: BlockNumber) {
        if header.number.saturating_add(RECENT_HEADER_SLOTS as u64) > latest_number {
            self.recent_headers.insert(Arc::new(header.clone()));
        }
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
        if let Some(location) = self.location_on_buffered_head_chain(&buffered)? {
            return Ok(Some(location));
        }
        let db = self.backend.clone();
        tokio::task::spawn_blocking(move || {
            canonical_transaction_location(db.as_ref(), transaction_hash, buffered)
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Task panicked: {}", e)))?
    }

    /// [`Self::get_transaction_location`] on the calling thread, for callers that read the
    /// store in place: a transaction of a buffered head-chain block is found in memory,
    /// any other with a read of the transaction index and of the canonical table.
    pub fn get_transaction_location_sync(
        &self,
        transaction_hash: H256,
    ) -> Result<Option<(BlockNumber, BlockHash, Index)>, StoreError> {
        let buffered = self.buffer()?.get_tx_locations(&transaction_hash);
        if let Some(location) = self.location_on_buffered_head_chain(&buffered)? {
            return Ok(Some(location));
        }
        canonical_transaction_location(self.backend.as_ref(), transaction_hash, buffered)
    }

    /// The one of `locations` in the head block or in an ancestor of it still buffered,
    /// found by following parent hashes from the head through the buffer. Such a block is
    /// canonical, so its location needs no read of the canonical table. A buffered sibling
    /// of a canonical block is not on that chain and is left to the table.
    fn location_on_buffered_head_chain(
        &self,
        locations: &[(BlockNumber, BlockHash, Index)],
    ) -> Result<Option<(BlockNumber, BlockHash, Index)>, StoreError> {
        let Some(lowest) = locations.iter().map(|(number, _, _)| *number).min() else {
            return Ok(None);
        };
        let head = self.latest_block_header.get();
        let (mut number, mut hash, mut parent) = (head.number, head.hash(), head.parent_hash);
        let buffer = self.buffer()?;
        loop {
            if let Some(location) = locations
                .iter()
                .find(|(at, block, _)| *at == number && *block == hash)
            {
                return Ok(Some(*location));
            }
            if number <= lowest {
                return Ok(None);
            }
            let Some(block) = buffer.get_buffered_block(&parent) else {
                return Ok(None);
            };
            (number, hash, parent) = (number - 1, parent, block.header.parent_hash);
        }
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
        if self.account_code_cache.is_poisoned() {
            return 0;
        }
        self.account_code_cache.max_size
    }

    /// Get account code by its hash.
    ///
    /// Checks the in-memory block-data buffer first, then the bytecode cache
    /// (`account_code_cache`), and finally the database.  Code that has been
    /// inserted via `engine_newPayload` but not yet flushed to disk is therefore
    /// visible to callers without an explicit flush.
    /// Default budget of the flat state cache kept above this store: zero for in-memory
    /// stores, sized to the detected memory limit otherwise ([`flat_state_cache_budget_for`]).
    pub fn flat_state_cache_budget(&self) -> FlatStateCacheBudget {
        self.flat_state_cache_budget
    }

    /// Whether the flat key-value table has been generated in full.
    pub fn flat_key_values_complete(&self) -> bool {
        self.fkv_complete.load(Ordering::Acquire)
    }

    /// Current monotonic canonical-chain epoch; incremented on every committed forkchoice write.
    pub fn canonical_epoch(&self) -> u64 {
        self.canonical.settled_epoch()
    }

    /// The bytecode for `code_hash` if it sits in memory (the write buffer or the bytecode
    /// cache), without reading the database.
    pub fn peek_account_code(&self, code_hash: H256) -> Option<Code> {
        if let Some(code) = self.buffer().ok()?.get_code(&code_hash) {
            return Some(code);
        }
        self.account_code_cache
            .shard(&code_hash)
            .ok()?
            .get(&code_hash)
            .ok()
            .flatten()
    }

    pub fn get_account_code(&self, code_hash: H256) -> Result<Option<Code>, StoreError> {
        if let Some(code) = self.buffer()?.get_code(&code_hash) {
            return Ok(Some(code));
        }
        // check cache first
        if let Some(code) = self.account_code_cache.shard(&code_hash)?.get(&code_hash)? {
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
        self.account_code_cache.shard(&code_hash)?.insert(&code)?;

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

        // Positions the buffer does not hold, by cache shard, so each shard is locked once
        // for the whole batch.
        let cache = &self.account_code_cache;
        let mut by_shard: Vec<Vec<usize>> = vec![Vec::new(); cache.shards.len()];
        {
            let buffer = self.buffer()?;
            for (i, hash) in code_hashes.iter().enumerate() {
                if let Some(code) = buffer.get_code(hash) {
                    out[i] = Some(code);
                } else {
                    by_shard[cache.shard_index(hash)].push(i);
                }
            }
        }
        for (shard, positions) in by_shard.iter().enumerate() {
            if positions.is_empty() {
                continue;
            }
            let shard = cache.shards[shard]
                .lock()
                .map_err(|_| StoreError::LockError)?;
            for &i in positions {
                let hash = &code_hashes[i];
                if let Some(code) = shard.get(hash)? {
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
        let shard_count = if shards > parallelism {
            Some(shards)
        } else {
            #[cfg(test)]
            {
                FORCE_CODE_SHARD_SIZE
                    .get()
                    .filter(|_| missing.len() > 1)
                    .map(|target| missing.len().div_ceil(target.max(1)).max(2))
            }
            #[cfg(not(test))]
            {
                None
            }
        };
        let (decoded, read_counts) = if let Some(shard_count) = shard_count {
            let chunk = missing.len().div_ceil(shard_count);
            // A panicked shard becomes an `Err` per key it covered, keeping the results
            // aligned with `missing` and leaving the caller's best-effort handling to decide.
            let shards: Vec<&[H256]> = missing.chunks(chunk).collect();
            let outputs = run_shards(shards.len(), |i| {
                let hashes = shards[i].to_vec();
                let read_view = Arc::clone(&read_view);
                Box::new(move || {
                    let keys: Vec<&[u8]> = hashes.iter().map(|h| h.as_bytes()).collect();
                    timed_multi_get_pinned_decoded(
                        read_view.as_ref(),
                        ACCOUNT_CODES,
                        &keys,
                        measure_io,
                        |pos, bytes| decode_slice(&hashes[pos], bytes).map(Some),
                    )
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
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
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
                    })) {
                        Ok(item) => item,
                        Err(payload) => {
                            dispose_panic_payload(payload);
                            (
                                Err(StoreError::Custom(
                                    "parallel code batch read panicked".to_string(),
                                )),
                                BatchReadCounts::ZERO,
                            )
                        }
                    }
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

        for code in &fetched {
            self.account_code_cache.shard(&code.hash)?.insert(code)?;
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
            .shard(&code_hash)?
            .contains(&code_hash)
        {
            return Ok(true);
        }
        // Check DB without copying the bytecode value into a Vec<u8>.
        self.backend
            .get_pinned_with(ACCOUNT_CODES, code_hash.as_bytes(), &mut |_| {})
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
            .shard(&code_hash)?
            .get(&code_hash)
            .copied()
        {
            return Ok(Some(metadata));
        }

        // Try reading from metadata table without allocating a read view or copying bytes.
        let mut decoded_meta: Option<Result<CodeMetadata, StoreError>> = None;
        let io_start =
            ethrex_common::utils::backend_read_metrics::is_active().then(std::time::Instant::now);
        let mut io_elapsed = None;
        let lookup = self.backend.get_pinned_with(
            ACCOUNT_CODE_METADATA,
            code_hash.as_bytes(),
            &mut |bytes| {
                if let Some(start) = io_start {
                    io_elapsed = Some(start.elapsed());
                }
                decoded_meta = Some(
                    <[u8; 8]>::try_from(bytes)
                        .map(|arr| CodeMetadata {
                            length: u64::from_be_bytes(arr),
                        })
                        .map_err(|_| {
                            StoreError::Custom("Invalid metadata length encoding".to_string())
                        }),
                );
            },
        );
        if let Some(start) = io_start {
            ethrex_common::utils::backend_read_metrics::record_duration(
                io_elapsed.unwrap_or_else(|| start.elapsed()),
            );
        }
        lookup?;
        let metadata = if let Some(res) = decoded_meta {
            res?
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
            .shard(&code_hash)?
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

    /// [`Self::get_transaction_by_location`] on the calling thread, for callers already off
    /// the async executor.
    pub fn get_transaction_by_location_sync(
        &self,
        block_hash: H256,
        index: u64,
    ) -> Result<Option<Transaction>, StoreError> {
        let index: usize = index.try_into()?;
        if let Some(transaction) = self.buffer()?.get_transaction(&block_hash, index) {
            return Ok(transaction);
        }
        let Some(body) = self.read(BODIES, block_hash.encode_to_vec())? else {
            return Ok(None);
        };
        Ok(decode_body_transaction(&body, index)?)
    }

    /// The number of transactions in the body of block `block_hash`, and its transactions
    /// at `indices`, which must be ascending, each `None` past the last transaction. The
    /// body is read once and only those transactions are decoded: the others are skipped
    /// over by their RLP length prefix. `None` when the body is not stored.
    pub async fn get_block_transactions_at(
        &self,
        block_hash: H256,
        indices: Vec<usize>,
    ) -> Result<Option<(usize, Vec<Option<Transaction>>)>, StoreError> {
        if let Some(selected) = self.buffered_transactions_at(&block_hash, &indices)? {
            return Ok(Some(selected));
        }
        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || {
            let txn = backend.begin_read()?;
            let Some(body) = txn.get(BODIES, &block_hash.encode_to_vec())? else {
                return Ok(None);
            };
            Ok(Some(decode_body_transactions_at(&body, &indices)?))
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Task panicked: {}", e)))?
    }

    /// [`Self::get_block_transactions_at`] on the calling thread, for callers already off
    /// the async executor.
    pub fn get_block_transactions_at_sync(
        &self,
        block_hash: H256,
        indices: &[usize],
    ) -> Result<Option<BlockTransactionsAt>, StoreError> {
        if let Some(selected) = self.buffered_transactions_at(&block_hash, indices)? {
            return Ok(Some(selected));
        }
        let Some(body) = self.read(BODIES, block_hash.encode_to_vec())? else {
            return Ok(None);
        };
        Ok(Some(decode_body_transactions_at(&body, indices)?))
    }

    /// [`Self::get_block_transactions_at`] of a block still buffered, `None` for any other.
    fn buffered_transactions_at(
        &self,
        block_hash: &H256,
        indices: &[usize],
    ) -> Result<Option<BlockTransactionsAt>, StoreError> {
        let Some(block) = self.buffer()?.get_buffered_block(block_hash) else {
            return Ok(None);
        };
        let transactions = &block.body.transactions;
        let selected = indices
            .iter()
            .map(|&index| transactions.get(index).cloned())
            .collect();
        Ok(Some((transactions.len(), selected)))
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

    /// [`Self::get_block_by_hash`] on the calling thread, for a blocking context.
    pub fn get_block_by_hash_sync(
        &self,
        block_hash: BlockHash,
    ) -> Result<Option<Block>, StoreError> {
        let Some(header) = self.get_block_header_by_hash(block_hash)? else {
            return Ok(None);
        };
        let Some(body) = self.get_block_body_by_hash_sync(block_hash)? else {
            return Ok(None);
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
        if let Some(hash) = self.canonical.get(block_number) {
            return Ok(Some(hash));
        }
        let backend = self.backend.clone();
        let canonical = self.canonical.clone();
        let latest_number = last.number;
        tokio::task::spawn_blocking(move || {
            read_canonical_block_hash(backend.as_ref(), &canonical, block_number, latest_number)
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

    /// Obtain finalized block number, from memory once read or written.
    pub async fn get_finalized_block_number(&self) -> Result<Option<BlockNumber>, StoreError> {
        if let Some(finalized) = self.canonical.finalized() {
            return Ok(finalized);
        }
        let finalized = self
            .read_chain_data_block_number(ChainDataIndex::FinalizedBlockNumber)
            .await?;
        self.canonical.fill_finalized(finalized);
        Ok(finalized)
    }

    /// Obtain safe block number, from memory once read or written.
    pub async fn get_safe_block_number(&self) -> Result<Option<BlockNumber>, StoreError> {
        if let Some(safe) = self.canonical.safe() {
            return Ok(safe);
        }
        let safe = self
            .read_chain_data_block_number(ChainDataIndex::SafeBlockNumber)
            .await?;
        self.canonical.fill_safe(safe);
        Ok(safe)
    }

    /// Obtain latest block number
    pub fn get_latest_block_number(&self) -> Result<BlockNumber, StoreError> {
        Ok(self.latest_block_header.number())
    }

    /// The latest canonical block header, from memory.
    pub fn get_latest_block_header(&self) -> Arc<BlockHeader> {
        self.latest_block_header.get()
    }

    /// [`Self::has_state_root`], answered from memory for a root already found on disk
    /// since the canonical head last changed. Meant for the head's own state root, which
    /// pollers such as `eth_syncing` ask about over and over.
    pub fn has_state_root_memoized(&self, state_root: H256) -> Result<bool, StoreError> {
        if self
            .latest_block_header
            .state_root_known_on_disk(state_root)
        {
            return Ok(true);
        }
        let on_disk = self.has_state_root(state_root)?;
        if on_disk {
            self.latest_block_header
                .remember_state_root_on_disk(state_root);
        }
        Ok(on_disk)
    }

    /// Whether `state_root` is the head's state root and was found on disk since the head
    /// last changed (see [`Self::has_state_root_memoized`]), answered from memory without
    /// reading the database or taking a lock.
    pub fn latest_state_root_known_on_disk(&self, state_root: H256) -> bool {
        self.latest_block_header
            .state_root_known_on_disk(state_root)
    }

    /// Whether `eth_syncing` last found the node synced and nothing that answer depends on
    /// changed since, answered with one atomic load. The canonical head and its state's
    /// check change here; the forkchoice target and the synced latch, kept elsewhere, call
    /// [`Self::forget_synced`] when they change.
    pub fn is_known_synced(&self) -> bool {
        self.latest_block_header.is_known_synced()
    }

    /// The count of changes to what `eth_syncing` depends on, to take before computing an
    /// answer and hand to [`Self::remember_synced`] with it.
    pub fn sync_inputs_epoch(&self) -> u64 {
        self.latest_block_header.sync_inputs_epoch()
    }

    /// Records that `eth_syncing` found the node synced, computing from inputs read after
    /// `epoch` was taken, unless any of them changed since. Only an answer that stays the
    /// same until one of those inputs changes may be remembered.
    pub fn remember_synced(&self, epoch: u64) {
        self.latest_block_header.remember_synced(epoch);
    }

    /// Forgets a synced answer [`Self::remember_synced`] recorded. Called right after a
    /// change to anything `eth_syncing` depends on is visible, never before it.
    pub fn forget_synced(&self) {
        self.latest_block_header.forget_synced();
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

    /// [`Self::forkchoice_update_inner_with_sync`] without a deep-reorg marker.
    #[cfg(test)]
    async fn forkchoice_update_inner(
        &self,
        new_canonical_blocks: Vec<(BlockNumber, BlockHash)>,
        head_number: BlockNumber,
        head_hash: BlockHash,
        safe: Option<BlockNumber>,
        finalized: Option<BlockNumber>,
    ) -> Result<(), StoreError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.forkchoice_update_inner_with_sync(
                &new_canonical_blocks,
                head_number,
                head_hash,
                safe,
                finalized,
                None,
                None,
            )
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Task panicked: {}", e)))??;
        Ok(())
    }

    /// DB mutation step of `forkchoice_update`.
    ///
    /// Callers MUST hold `fcu_lock` (only `forkchoice_update` should invoke this).
    /// The read of `LatestBlockNumber` below happens outside the write
    /// transaction and would be a TOCTOU window without that serialization.
    /// Returns the epoch the write advanced the canonical cache to.
    /// Applies a fork-choice update atomically: writes canonical hashes, latest/safe/
    /// finalized numbers, and prunes the state-history journal up to the new finalized.
    ///
    /// **Concurrency:** This function must be called with exclusive access. In
    /// production it is gated by `fcu_lock` from [`forkchoice_update`]. The
    /// pre-finalized read used to decide journal pruning happens outside the write
    /// transaction; without serialization, two concurrent callers could race on
    /// `prev_finalized` and double-prune. Tests that call this directly must not
    /// run concurrently with another FCU.
    ///
    /// Also writes `reorg_marker` (see [`crate::reorg_marker`]) in the same batch when
    /// it is given.
    #[allow(clippy::too_many_arguments)]
    fn forkchoice_update_inner_with_sync(
        &self,
        new_canonical_blocks: &[(BlockNumber, BlockHash)],
        head_number: BlockNumber,
        head_hash: BlockHash,
        safe: Option<BlockNumber>,
        finalized: Option<BlockNumber>,
        reorg_marker: Option<&DeepReorgMarker>,
        snap_pivot: Option<BlockNumber>,
    ) -> Result<u64, StoreError> {
        let db = &self.backend;
        let journal_pruning_paused = &self.journal_pruning_paused;
        let canonical = &self.canonical;
        // The stored latest and finalized numbers, when kept in memory: the caller holds
        // `fcu_lock`, and only a forkchoice update writes them while the node runs, so what
        // the last one committed is what the database holds. Read from the database
        // otherwise, as on the first update after a start.
        let known_latest = canonical.committed_head_number();
        let known_finalized = canonical.finalized();
        // Read in the same hop as the write: the caller holds `fcu_lock`, so no other
        // forkchoice update moves it in between.
        let latest = match known_latest {
            Some(latest) => latest,
            None => db
                .begin_read()?
                .get(
                    CHAIN_DATA,
                    &chain_data_key(ChainDataIndex::LatestBlockNumber),
                )?
                .map(decode_block_number)
                .transpose()?
                .unwrap_or(0),
        };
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

        // When promoting a validated same-state-transition sibling without a deep-reorg overlay
        // (`reorg_marker.is_none()`), any already-flushed `STATE_HISTORY` entry at that height
        // still carries the previous sibling's `block_hash` even though its reverse diff unwinds
        // the exact same `parent_state_root -> state_root` transition. Rewrite `entry.block_hash`
        // atomically in this FCU transaction so subsequent deep-reorg unwinds and no-op gap fills
        // match the new canonical hash.
        if let Some(pivot_number) = snap_pivot {
            // Snap sync replaced the on-disk state trie directly outside `commit_to_disk_inner`.
            // Atomically clear any obsolete pre-snap deep-reorg marker and state history, and
            // advance `FLUSHED_UPTO_KEY` to at least `pivot_number` in the same transaction as the
            // canonical head update so restarts never clamp below the new snap pivot.
            txn.delete(MISC_VALUES, DEEP_REORG_MARKER_KEY)?;
            let read_for_snap = db.begin_read()?;
            let current_flushed = match read_for_snap.get(MISC_VALUES, FLUSHED_UPTO_KEY)? {
                Some(bytes) => decode_flushed_upto(&bytes)?,
                None => 0,
            };
            let new_flushed = current_flushed.max(pivot_number);
            write_flushed_upto(txn.as_mut(), new_flushed)?;
            if let Some(lowest) = read_for_snap.first_key(STATE_HISTORY)? {
                let lowest = state_history_key_number(&lowest)?;
                let highest = match read_for_snap.last_key(STATE_HISTORY)? {
                    Some(key) => state_history_key_number(&key)?,
                    None => lowest,
                };
                if highest == u64::MAX {
                    txn.delete_range(STATE_HISTORY, &lowest.to_be_bytes(), &highest.to_be_bytes())?;
                    txn.delete(STATE_HISTORY, &highest.to_be_bytes())?;
                } else {
                    let end = highest + 1;
                    txn.delete_range(STATE_HISTORY, &lowest.to_be_bytes(), &end.to_be_bytes())?;
                }
            }
        } else if reorg_marker.is_none() {
            let read_for_journal = db.begin_read()?;
            if let Some(existing_marker) = DeepReorgMarker::read(read_for_journal.as_ref())? {
                // Reject any markerless FCU that would rewind below or overwrite an active
                // durable deep-reorg marker's pivot: startup recovery requires the marker's
                // pivot to remain canonical until reconciliation consumes the marker (or a
                // new deep reorg replaces the marker).
                let overwrites_pivot = head_number < existing_marker.pivot_number
                    || new_canonical_blocks
                        .iter()
                        .copied()
                        .chain(std::iter::once((head_number, head_hash)))
                        .any(|(num, hash)| {
                            num == existing_marker.pivot_number
                                && hash != existing_marker.pivot_hash
                        });
                if overwrites_pivot {
                    return Err(StoreError::Custom(format!(
                        "forkchoice_update rejected: markerless update to head {head_number} ({head_hash:?}) \
                         would invalidate active durable deep-reorg marker pivot {} ({:?})",
                        existing_marker.pivot_number, existing_marker.pivot_hash
                    )));
                }
            } else {
                for (block_number, block_hash) in new_canonical_blocks
                    .iter()
                    .copied()
                    .chain(std::iter::once((head_number, head_hash)))
                {
                    let journal_key = block_number.to_be_bytes();
                    let Some(entry_bytes) = read_for_journal.get(STATE_HISTORY, &journal_key)?
                    else {
                        continue;
                    };
                    if JournalEntry::decode_block_hash(&entry_bytes).ok() == Some(block_hash) {
                        continue;
                    }
                    let Ok(mut entry) = JournalEntry::decode(&entry_bytes) else {
                        continue;
                    };
                    let matches_transition = if let Some(hdr) =
                        read_header_from_view(read_for_journal.as_ref(), block_hash)?
                        && hdr.number == block_number
                        && let Some(old_hdr) =
                            read_header_from_view(read_for_journal.as_ref(), entry.block_hash)?
                        && old_hdr.state_root == hdr.state_root
                    {
                        if block_number == 0 {
                            entry.parent_state_root == EMPTY_TRIE_HASH
                        } else if let Some(parent_hdr) =
                            read_header_from_view(read_for_journal.as_ref(), hdr.parent_hash)?
                        {
                            parent_hdr.state_root == entry.parent_state_root
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if matches_transition {
                        entry.block_hash = block_hash;
                        txn.put(STATE_HISTORY, &journal_key, &entry.encode())?;
                    }
                }
            }
        }

        // A deep reorg becomes canonical before the state on disk follows it: record
        // how to get the state back, until the reconciliation commit moves it.
        if let Some(marker) = reorg_marker {
            txn.put(MISC_VALUES, DEEP_REORG_MARKER_KEY, &marker.encode())?;
        }

        // Update chain data
        let latest_key = chain_data_key(ChainDataIndex::LatestBlockNumber);
        txn.put(CHAIN_DATA, &latest_key, &head_number.to_le_bytes())?;

        if let Some(safe) = safe {
            let safe_key = chain_data_key(ChainDataIndex::SafeBlockNumber);
            txn.put(CHAIN_DATA, &safe_key, &safe.to_le_bytes())?;
        }

        if let Some(finalized) = finalized {
            let finalized_key = chain_data_key(ChainDataIndex::FinalizedBlockNumber);

            let prev_finalized = match known_finalized {
                Some(known) => known.unwrap_or(0),
                None => match db.begin_read()?.get(CHAIN_DATA, &finalized_key)? {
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
                },
            };

            txn.put(CHAIN_DATA, &finalized_key, &finalized.to_le_bytes())?;

            if finalized > prev_finalized
                && !journal_pruning_paused.load(std::sync::atomic::Ordering::Acquire)
            {
                let read = db.begin_read()?;
                let pinned_from = match reorg_marker {
                    Some(marker) => Some(marker.pivot_number),
                    None => DeepReorgMarker::read(read.as_ref())?.map(|m| m.pivot_number),
                };
                let prune_upto = pinned_from.map_or(finalized, |pivot| finalized.min(pivot));
                if let Some(lowest) = read.first_key(STATE_HISTORY)? {
                    let lowest = state_history_key_number(&lowest)?;
                    if lowest <= prune_upto {
                        let highest = match read.last_key(STATE_HISTORY)? {
                            Some(key) => state_history_key_number(&key)?,
                            None => prune_upto,
                        };
                        let end = prune_upto.min(highest).saturating_add(1);
                        txn.delete_range(STATE_HISTORY, &lowest.to_be_bytes(), &end.to_be_bytes())?;
                    }
                }
            }
        }

        #[cfg(any(test, feature = "testing"))]
        let detail = || {
            format!(
                "hash={head_hash:#x} safe={} finalized={} prev_latest={latest}",
                number_or_dash(safe),
                number_or_dash(finalized)
            )
        };
        crash_point!(ForkchoiceBeforeWrite, Some(head_number), detail);
        let written = new_canonical_blocks
            .iter()
            .copied()
            .chain(std::iter::once((head_number, head_hash)));
        // Mark the canonical cache seqlock odd BEFORE committing `txn` so concurrent readers can
        // never observe the newly committed DB rows alongside stale cached hashes or an old even
        // epoch.
        let commit_guard = canonical.begin_commit();
        if let Err(err) = txn.commit() {
            // The heights this write touched are read from the table again.
            commit_guard.abort_invalidating(
                written
                    .map(|(number, _)| number)
                    .chain((head_number + 1)..=latest),
            );
            return Err(err);
        }
        crash_point!(ForkchoiceAfterWrite, Some(head_number), detail);
        let epoch = commit_guard.finish(written, (head_number + 1)..=latest);
        canonical.set_forkchoice_numbers(safe, finalized);
        Ok(epoch)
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
        if let Some(receipts) = self.buffered_receipts(block_hash, start_index, max_count)? {
            return Ok(receipts);
        }
        let backend = self.backend.clone();
        let block_hash = *block_hash;

        tokio::task::spawn_blocking(move || {
            read_receipts_from_index(backend.as_ref(), &block_hash, start_index, max_count)
        })
        .await
        .map_err(|e| StoreError::Custom(format!("Task panicked: {e}")))?
    }

    /// [`Self::get_receipts_for_block`] on the calling thread, for callers already off the
    /// async executor.
    pub fn get_receipts_for_block_sync(
        &self,
        block_hash: &BlockHash,
    ) -> Result<Vec<Receipt>, StoreError> {
        self.get_receipts_for_block_from_index_sync(block_hash, 0, None)
    }

    /// [`Self::get_receipts_for_block_from_index`] on the calling thread, for callers
    /// already off the async executor.
    pub fn get_receipts_for_block_from_index_sync(
        &self,
        block_hash: &BlockHash,
        start_index: u64,
        max_count: Option<usize>,
    ) -> Result<Vec<Receipt>, StoreError> {
        if let Some(receipts) = self.buffered_receipts(block_hash, start_index, max_count)? {
            return Ok(receipts);
        }
        read_receipts_from_index(self.backend.as_ref(), block_hash, start_index, max_count)
    }

    /// [`Self::get_receipts_for_block_from_index`] of a block still buffered, `None` for
    /// any other.
    fn buffered_receipts(
        &self,
        block_hash: &BlockHash,
        start_index: u64,
        max_count: Option<usize>,
    ) -> Result<Option<Vec<Receipt>>, StoreError> {
        let Some(b) = self.buffer()?.get_buffered_block(block_hash) else {
            return Ok(None);
        };
        let start = usize::try_from(start_index).unwrap_or(usize::MAX);
        if start >= b.receipts.len() {
            return Ok(Some(Vec::new()));
        }
        let end = match max_count {
            Some(max) => start.saturating_add(max).min(b.receipts.len()),
            None => b.receipts.len(),
        };
        Ok(Some(b.receipts[start..end].to_vec()))
    }

    /// The number of receipts [`Self::get_receipts_for_block_sync`] reads for block
    /// `block_hash`, and the logs of its successful ones that `matches` accepts by address
    /// and topics, in order, each with its receipt's index and its index among the logs of
    /// the block's successful receipts. Read on the calling thread.
    ///
    /// No receipt is built: a stored receipt's logs are read in place, and only the
    /// matching ones are copied out, so a block none of whose logs match costs no
    /// allocation per log.
    pub fn scan_block_logs_sync<F>(
        &self,
        block_hash: &BlockHash,
        mut matches: F,
    ) -> Result<(usize, Vec<MatchedBlockLog>), StoreError>
    where
        F: FnMut(Address, &[H256]) -> bool,
    {
        let mut matched = Vec::new();
        let mut block_log_index = 0_u64;
        // Bound on its own so the buffer's read guard is released before the scan.
        let buffered = self.buffer()?.get_buffered_block(block_hash);
        if let Some(block) = buffered {
            for (tx_index, receipt) in block.receipts.iter().enumerate() {
                if !receipt.succeeded {
                    continue;
                }
                for log in &receipt.logs {
                    if matches(log.address, &log.topics) {
                        matched.push((tx_index, block_log_index, log.clone()));
                    }
                    block_log_index += 1;
                }
            }
            return Ok((block.receipts.len(), matched));
        }
        // The key of the block's first receipt, as `read_receipts_from_index` seeks it.
        let mut seek_key = [0_u8; 40];
        let (hash_part, index_part) = seek_key.split_at_mut(32);
        hash_part.copy_from_slice(block_hash.as_bytes());
        index_part.copy_from_slice(&0_u64.to_be_bytes());
        let txn = self.backend.begin_read()?;
        let mut receipt_count = 0;
        for result in txn.prefix_iterator(RECEIPTS_V2, &seek_key)? {
            let (key, value) = result?;
            if !key.starts_with(block_hash.as_bytes()) {
                break;
            }
            if key.len() != 40 {
                continue;
            }
            let tx_index = receipt_count;
            let first_log_index = block_log_index;
            let log_count =
                Receipt::scan_storage_logs(&value, |log_index, address, topics, data| {
                    if matches(address, topics) {
                        let log = Log {
                            address,
                            topics: topics.to_vec(),
                            data: Bytes::copy_from_slice(data),
                        };
                        matched.push((tx_index, first_log_index + log_index, log));
                    }
                })?;
            block_log_index += log_count;
            receipt_count += 1;
        }
        Ok((receipt_count, matched))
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
        bad_blocks.sort_by_key(|a| std::cmp::Reverse(a.header.number));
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

    /// Get the canonical block hash for a given block number: the head's from memory, a
    /// recent height's from the canonical hash cache, any other from the database.
    pub fn get_canonical_block_hash_sync(
        &self,
        block_number: BlockNumber,
    ) -> Result<Option<BlockHash>, StoreError> {
        let last = self.latest_block_header.get();
        if last.number == block_number {
            return Ok(Some(last.hash()));
        }
        if let Some(hash) = self.canonical.get(block_number) {
            return Ok(Some(hash));
        }
        read_canonical_block_hash(
            self.backend.as_ref(),
            &self.canonical,
            block_number,
            last.number,
        )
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
        self.apply_updates(update_batch, None, true, None, None)
    }

    /// Variant of [`Self::store_block_updates`] for witness re-execution paths that persist
    /// a block's state diff without running full header/receipts/gas/BAL validation, so the
    /// block is NOT recorded in `TrieLayerCache::validated_blocks`.
    pub fn store_block_updates_unvalidated(
        &self,
        update_batch: UpdateBatch,
    ) -> Result<(), StoreError> {
        self.apply_updates(update_batch, None, false, None, None)
    }

    /// Variant of [`Self::store_block_updates_unvalidated`] that also verifies no deep-reorg
    /// overlay swap or abort occurred since `expected_reorg_generation`.
    pub fn store_block_updates_unvalidated_with_reorg_gen(
        &self,
        update_batch: UpdateBatch,
        expected_reorg_generation: Option<u64>,
    ) -> Result<(), StoreError> {
        self.apply_updates(update_batch, None, false, expected_reorg_generation, None)
    }

    /// Variant of [`Self::store_block_updates`] when the caller already holds the first
    /// block's parent state root, skipping a redundant header lookup on the `newPayload` hot
    /// path.
    pub fn store_block_updates_with_parent_state_root(
        &self,
        update_batch: UpdateBatch,
        parent_state_root: H256,
    ) -> Result<(), StoreError> {
        self.apply_updates(update_batch, Some(parent_state_root), true, None, None)
    }

    /// Like [`Self::store_block_updates_with_parent_state_root`], also enforcing that no deep
    /// reorg overlay swap or abort occurred since `expected_reorg_generation` (captured when the
    /// parent snapshot was pinned).
    pub fn store_block_updates_with_parent_state_root_and_reorg_gen(
        &self,
        update_batch: UpdateBatch,
        parent_state_root: H256,
        expected_reorg_generation: Option<u64>,
    ) -> Result<(), StoreError> {
        self.apply_updates(
            update_batch,
            Some(parent_state_root),
            true,
            expected_reorg_generation,
            None,
        )
    }

    /// Like [`Self::store_block_updates_with_parent_state_root_and_reorg_gen`], also carrying an
    /// explicit `expected_canonical_epoch` captured when the depth-gated import target was
    /// selected (e.g. start of a FullSync cycle) so a competing Engine FCU during execution
    /// prevents the stale import from firing a depth commit.
    pub fn store_block_updates_with_parent_state_root_and_epochs(
        &self,
        update_batch: UpdateBatch,
        parent_state_root: H256,
        expected_reorg_generation: Option<u64>,
        expected_canonical_epoch: Option<u64>,
    ) -> Result<(), StoreError> {
        self.apply_updates(
            update_batch,
            Some(parent_state_root),
            true,
            expected_reorg_generation,
            expected_canonical_epoch,
        )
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
        mark_validated: bool,
        expected_reorg_generation: Option<u64>,
        expected_canonical_epoch: Option<u64>,
    ) -> Result<(), StoreError> {
        let (parent_state_root, last_state_root, last_block_number, last_block_hash) =
            self.batch_state_roots(&update_batch, parent_state_root_hint)?;

        let validated_blocks: Vec<(BlockHash, BlockNumber, H256, H256)> = if mark_validated {
            let mut prev_root = parent_state_root;
            update_batch
                .blocks
                .iter()
                .map(|b| {
                    let entry = (b.hash(), b.header.number, prev_root, b.header.state_root);
                    prev_root = b.header.state_root;
                    entry
                })
                .collect()
        } else {
            Vec::new()
        };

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

        let is_aggregate_batch = blocks_with_receipts.len() > 1;
        if !wait_for_flush {
            // Surface any deferred failure from the prior async flush before staging new data.
            take_last_flush_error(&self.last_flush_error)?;

            // Hold `persist_order_lock` across generation check + staging + enqueue. Since
            // `install_overlay_for_reorg` and `abort_reorg` ALSO hold `persist_order_lock` until
            // the persist worker completes their swap, checking `trie_cache.reorg_generation()`
            // under this lock guarantees every accepted write lands in FIFO order strictly before
            // any later overlay swap and no superseded async write ever stages data or returns
            // `Ok(())`.
            let _persist_order = self
                .persist_order_lock
                .lock()
                .map_err(|_| StoreError::LockError)?;
            if let Some(expected_gen) = expected_reorg_generation
                && self
                    .trie_cache
                    .read()
                    .map_err(|_| StoreError::LockError)?
                    .reorg_generation()
                    != expected_gen
            {
                return Err(StoreError::Custom(
                    "deep reorg superseded pinned parent snapshot".to_string(),
                ));
            }
            let tx_guard = self.persist_tx.load();
            let tx = tx_guard.as_ref().ok_or_else(|| {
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
                is_aggregate_batch,
                block_number: last_block_number,
                block_hash: last_block_hash,
                validated_blocks,
                expected_reorg_generation,
                expected_canonical_epoch: commit_depth
                    .map(|_| expected_canonical_epoch.unwrap_or_else(|| self.canonical.epoch())),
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
            let _persist_order = self
                .persist_order_lock
                .lock()
                .map_err(|_| StoreError::LockError)?;
            if let Some(expected_gen) = expected_reorg_generation
                && self
                    .trie_cache
                    .read()
                    .map_err(|_| StoreError::LockError)?
                    .reorg_generation()
                    != expected_gen
            {
                return Err(StoreError::Custom(
                    "deep reorg superseded pinned parent snapshot".to_string(),
                ));
            }
            let tx_guard = self.persist_tx.load();
            let tx = tx_guard.as_ref().ok_or_else(|| {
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
                is_aggregate_batch,
                block_number: last_block_number,
                block_hash: last_block_hash,
                validated_blocks,
                expected_reorg_generation,
                expected_canonical_epoch: commit_depth
                    .map(|_| expected_canonical_epoch.unwrap_or_else(|| self.canonical.epoch())),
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
        let memory_limit = (engine_type != EngineType::InMemory)
            .then(detected_memory_limit_bytes)
            .flatten();
        let code_cache_size = config.code_cache_size.unwrap_or_else(|| {
            if engine_type == EngineType::InMemory {
                CODE_CACHE_MAX_SIZE
            } else {
                code_cache_size_for(memory_limit)
            }
        });
        let mut store = Self::open_with_config(path, engine_type, config)?;
        // Nothing has read through the store yet, so the cache is still empty.
        store.account_code_cache = Arc::new(ShardedCodeCache::new(code_cache_size));
        info!(cache_bytes = code_cache_size, "sized bytecode cache");
        // In-memory stores serve tests and tools, which opt in to the flat state cache.
        if engine_type != EngineType::InMemory {
            store.flat_state_cache_budget = flat_state_cache_budget_for(memory_limit);
            info!(
                detected_limit_bytes = ?memory_limit,
                slot_bytes = store.flat_state_cache_budget.slot_bytes,
                account_bytes = store.flat_state_cache_budget.account_bytes,
                "sized flat state cache"
            );
        }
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

    /// Builds a store over a caller-supplied backend, so a test in another crate can wrap
    /// a backend to observe or stall its writes and flushes. For testing only.
    #[cfg(any(test, feature = "testing"))]
    pub fn from_backend_for_test(
        backend: Arc<dyn StorageBackend>,
        db_path: impl AsRef<Path>,
    ) -> Result<Self, StoreError> {
        Self::from_backend(
            backend,
            db_path.as_ref().to_path_buf(),
            IN_MEMORY_COMMIT_THRESHOLD,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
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

        let (
            mut last_written,
            mut fkv_is_complete,
            initial_flushed_upto,
            initial_has_invalid_chains,
            storage_clean_marker,
            has_storage_fkv_rows,
            highest_legacy_journal,
            existing_incomplete_upto,
        ) = {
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
            let storage_clean_marker =
                tx.get(MISC_VALUES, FKV_STORAGE_CLEAN_KEY)?.as_deref() == Some(&[1]);
            let has_storage_fkv_rows = tx.last_key(STORAGE_FLATKEYVALUE)?.is_some();
            let highest_legacy_journal = match tx.last_key(STATE_HISTORY)? {
                Some(key) if key.len() == 8 => {
                    let mut buf = [0u8; 8];
                    buf.copy_from_slice(&key);
                    Some(BlockNumber::from_be_bytes(buf))
                }
                _ => None,
            };
            let existing_incomplete_upto =
                read_u64_be_misc(tx.as_ref(), FKV_INCOMPLETE_JOURNAL_UPTO_KEY)?;
            (
                last_written,
                fkv_is_complete,
                initial_flushed_upto,
                initial_has_invalid_chains,
                storage_clean_marker,
                has_storage_fkv_rows,
                highest_legacy_journal,
                existing_incomplete_upto,
            )
        };
        if !storage_clean_marker {
            let mut tx = backend.begin_write()?;
            // A legacy database may retain journal entries written before FKV generation
            // completed (missing account and/or storage flat-KV pre-images) even if
            // `STORAGE_FLATKEYVALUE` happens to be empty. Seed the incomplete-journal cutoff
            // from the highest retained legacy journal height so a future deep-reorg
            // reconciliation unwinding across it always rebuilds flat-KV cleanly.
            if let Some(legacy_top) = highest_legacy_journal {
                let merged = existing_incomplete_upto.map_or(legacy_top, |cur| cur.max(legacy_top));
                tx.put(
                    MISC_VALUES,
                    FKV_INCOMPLETE_JOURNAL_UPTO_KEY,
                    &merged.to_be_bytes(),
                )?;
            }
            if !has_storage_fkv_rows {
                // Brand-new or empty-storage DB: no pre-upgrade orphaned flat storage rows exist.
                tx.put(MISC_VALUES, FKV_STORAGE_CLEAN_KEY, &[1])?;
            } else {
                // Pre-upgrade DB with existing `STORAGE_FLATKEYVALUE` rows written before
                // storage-wipe flat-KV tombstoning existed: force trie reads until the background
                // FKV generator clears and cleanly rebuilds both flat-KV tables from the trie.
                tx.delete(MISC_VALUES, "last_written".as_bytes())?;
                fkv_is_complete = false;
                last_written = vec![0u8; 64];
            }
            tx.commit()?;
        }
        let mut initial_buffer = BlockDataBuffer::new();
        initial_buffer.set_flushed_upto(initial_flushed_upto);

        let mut background_threads = Vec::new();
        let safe_commit_root = Arc::new(ArcSwap::from_pointee(H256::zero()));
        let mut initial_trie_cache =
            TrieLayerCache::new_with_safe_commit(commit_threshold, safe_commit_root.clone());
        {
            let read = backend.begin_read()?;
            if read.get(ACCOUNT_TRIE_NODES, &[])?.is_some() {
                initial_trie_cache.set_committed_disk_root(disk_state_root(read.as_ref())?);
            }
        }
        let mut store = Self {
            db_path,
            backend,
            chain_config: Default::default(),
            latest_block_header: Default::default(),
            recent_headers: Arc::default(),
            trie_cache: Arc::new(RwLock::new(Arc::new(initial_trie_cache))),
            trie_commits: Arc::default(),
            flatkeyvalue_control_tx: fkv_tx,
            block_data_buffer: Arc::new(RwLock::new(initial_buffer)),
            persist_order_lock: Arc::new(Mutex::new(())),
            persist_tx: Arc::new(ArcSwapOption::from_pointee(persist_tx)),
            last_flush_error: Arc::new(Mutex::new(None)),
            pending_trie_roots: Arc::new(PendingTrieRoots::default()),
            last_computed_flatkeyvalue: Arc::new(RwLock::new(last_written)),
            fkv_complete: Arc::new(std::sync::atomic::AtomicBool::new(fkv_is_complete)),
            has_invalid_chains: Arc::new(std::sync::atomic::AtomicBool::new(
                initial_has_invalid_chains,
            )),
            account_code_cache: Arc::new(ShardedCodeCache::new(CODE_CACHE_MAX_SIZE)),
            flat_state_cache_budget: FlatStateCacheBudget::default(),
            code_metadata_cache: Arc::new(ShardedCodeMetadataCache::default()),
            fcu_lock: Arc::new(tokio::sync::Mutex::new(())),
            safe_commit_root,
            overlay_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            commits_paused: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            pending_safe_commit: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            journal_pruning_paused: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            sync_status_changed: Arc::new(tokio::sync::watch::Sender::new(())),
            canonical: Arc::default(),
            background_threads: Default::default(),
        };
        let backend_clone = store.backend.clone();
        let last_computed_fkv = store.last_computed_flatkeyvalue.clone();
        let fkv_complete_clone = store.fkv_complete.clone();
        background_threads.push(std::thread::spawn(move || {
            let rx = fkv_rx;
            // Wait once for the initial Continue/Restart to start generation.
            loop {
                match rx.recv() {
                    Ok(
                        FKVGeneratorControlMessage::Continue | FKVGeneratorControlMessage::Restart,
                    ) => break,
                    Ok(FKVGeneratorControlMessage::Stop) => continue,
                    Err(std::sync::mpsc::RecvError) => {
                        debug!("Closing FlatKeyValue generator.");
                        return;
                    }
                }
            }

            loop {
                let _ = flatkeyvalue_generator(
                    &backend_clone,
                    &last_computed_fkv,
                    &fkv_complete_clone,
                    &rx,
                )
                .inspect_err(|err| error!("Error while generating FlatKeyValue: {err}"));

                // After finishing (or skipping because already generated), wait specifically for a
                // Restart signal so ordinary Continue messages do not re-enter the generator loop,
                // and immediately re-run generation on receipt of that Restart.
                loop {
                    match rx.recv() {
                        Ok(FKVGeneratorControlMessage::Restart) => break,
                        Ok(
                            FKVGeneratorControlMessage::Continue | FKVGeneratorControlMessage::Stop,
                        ) => {}
                        Err(std::sync::mpsc::RecvError) => {
                            debug!("Closing FlatKeyValue generator.");
                            return;
                        }
                    }
                }
            }
        }));
        // The single persist worker: sole swapper of `block_data_buffer`, sole
        // builder of trie diff-layers. One DB transaction per `Block` message.
        let persist_backend = store.backend.clone();
        let persist_buffer = store.block_data_buffer.clone();
        let persist_recent_headers = store.recent_headers.clone();
        let persist_trie_cache = store.trie_cache.clone();
        let persist_safe_commit_root = store.safe_commit_root.clone();
        let persist_overlay_generation = store.overlay_generation.clone();
        let persist_commits_paused = store.commits_paused.clone();
        let persist_pending_safe_commit = store.pending_safe_commit.clone();
        let persist_canonical = store.canonical.clone();
        let persist_trie_commits = store.trie_commits.clone();
        let persist_pending_roots = store.pending_trie_roots.clone();
        let persist_fkv_ctl = store.flatkeyvalue_control_tx.clone();
        let persist_last_computed_fkv = store.last_computed_flatkeyvalue.clone();
        let persist_fkv_complete = store.fkv_complete.clone();
        let persist_last_flush_error = store.last_flush_error.clone();
        background_threads.push(std::thread::spawn(move || {
            let rx = persist_rx;
            // Snapshot of the pre-install `TrieLayerCache` retained across an unarmed deep-reorg
            // overlay install so a pre-commit abort restores the canonical in-memory state (with
            // a bumped `reorg_generation`) instead of dropping it to an empty cache. Cleared on
            // `ArmOverlayReconciliation` or `ClearOverlay`.
            let mut pre_reorg_trie_cache: Option<Arc<TrieLayerCache>> = None;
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
                        match apply_trie_phase1(
                            &persist_trie_cache,
                            &persist_pending_roots,
                            bp.parent_state_root,
                            bp.child_state_root,
                            bp.block_number,
                            bp.block_hash,
                            bp.account_updates,
                            bp.storage_updates,
                            bp.validated_blocks,
                            bp.expected_reorg_generation,
                            bp.is_aggregate_batch,
                        ) {
                            Ok(true) => {}
                            Ok(false) => {
                                // Superseded by a concurrent deep-reorg overlay swap/abort:
                                // skip layer install and commit without poisoning
                                // `last_flush_error` for the active reorg replay.
                                if let Some(ack) = bp.ack {
                                    let _ = ack.send(Err(StoreError::Custom(
                                        "deep reorg superseded pinned parent snapshot".to_string(),
                                    )));
                                }
                                continue;
                            }
                            Err(err) => {
                                error!("persist worker trie phase-1 failed: {err}");
                                if let Some(ack) = bp.ack {
                                    let _ = ack.send(Err(err));
                                } else {
                                    record_flush_error(&persist_last_flush_error, err);
                                }
                                continue;
                            }
                        }
                        // Flush block data + commit bottom trie layer when due.
                        let flushed = flush_block_data(
                            persist_backend.as_ref(),
                            &persist_buffer,
                            &persist_recent_headers,
                        )
                        .inspect_err(|err| error!("flush_block_data failed: {err}"))
                        .and_then(|_| {
                            if persist_commits_paused.load(Ordering::Acquire) > 0 {
                                if bp.commit_depth.is_none() {
                                    persist_pending_safe_commit.store(true, Ordering::Release);
                                }
                                return Ok(());
                            }
                            let (effective_commit_depth, effective_is_batch) =
                                match (bp.commit_depth, bp.expected_canonical_epoch) {
                                    (Some(_), Some(expected))
                                        if expected != persist_canonical.epoch() =>
                                    {
                                        // Canonical forkchoice moved after this depth-gated block
                                        // was enqueued (e.g. an Engine FCU promoted a competing
                                        // branch while FullSync was in flight): fall back to the
                                        // canonical safe-commit gate with journaling enabled
                                        // instead of firing an unchecked depth commit on the
                                        // superseded branch.
                                        (None, false)
                                    }
                                    (depth, _) => (depth, bp.wait_for_flush),
                                };
                            commit_trie_if_due(
                                persist_backend.as_ref(),
                                &persist_trie_cache,
                                &persist_trie_commits,
                                &persist_fkv_ctl,
                                Some((&persist_last_computed_fkv, &persist_fkv_complete)),
                                Some(&persist_overlay_generation),
                                bp.parent_state_root,
                                effective_commit_depth.map(|_| bp.block_hash),
                                effective_commit_depth,
                                effective_is_batch,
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
                    Ok(PersistMessage::Commit {
                        root,
                        expected_epoch,
                    }) => {
                        if persist_commits_paused.load(Ordering::Acquire) > 0 {
                            persist_pending_safe_commit.store(true, Ordering::Release);
                            continue;
                        }
                        if expected_epoch
                            .is_none_or(|expected| expected == persist_canonical.epoch())
                        {
                            // Clear any pending-safe-commit bit before committing the requested
                            // root so a redundant second commit isn't triggered at the bottom of
                            // the loop. When a stale epoch is skipped, fall through to the
                            // bottom-of-loop `pending_safe_commit` drain so any pending newer-epoch
                            // safe commit still executes promptly.
                            persist_pending_safe_commit.store(false, Ordering::Release);
                            match persist_trie_cache.read() {
                                Ok(guard) => {
                                    let trie = guard.clone();
                                    drop(guard);
                                    // Forkchoice-driven flush is the live (non-batch) path, so
                                    // journaling is enabled: pass `is_batch = false`.
                                    if let Err(err) = commit_to_disk_inner(
                                        persist_backend.as_ref(),
                                        &persist_fkv_ctl,
                                        Some((&persist_last_computed_fkv, &persist_fkv_complete)),
                                        Some(&persist_overlay_generation),
                                        &persist_trie_cache,
                                        &persist_trie_commits,
                                        &trie,
                                        root,
                                        None,
                                        false,
                                    ) {
                                        error!("commit_to_disk failed: {err}");
                                        record_flush_error(&persist_last_flush_error, err);
                                    }
                                }
                                Err(_) => {
                                    error!("trie cache lock poisoned during commit");
                                    record_flush_error(
                                        &persist_last_flush_error,
                                        StoreError::LockError,
                                    );
                                }
                            }
                        }
                    }
                    Ok(PersistMessage::WakeSafeCommit) => {
                        persist_pending_safe_commit.store(true, Ordering::Release);
                    }
                    Ok(PersistMessage::Ping(ack)) => {
                        // Idle handshake: reached only after all earlier Block
                        // messages are fully processed. Carry the pending flush
                        // result so a live-path failure is not silently dropped.
                        let _ = ack.send(take_last_flush_error(&persist_last_flush_error));
                    }
                    Ok(PersistMessage::Barrier { ack }) => {
                        let _ = ack.send(());
                    }
                    Ok(PersistMessage::InstallOverlay {
                        from_block,
                        to_block,
                        expected_hashes,
                        reconciliation_armed,
                        ack,
                    }) => {
                        let res = (|| -> Result<(), StoreError> {
                            // Verify disk state history AND live disk state root have not
                            // advanced past `from_block` during any earlier queued commit (including
                            // a non-journaled batch flush) on this persist worker.
                            {
                                let read = persist_backend.begin_read()?;
                                let disk_edge = match read.last_key(STATE_HISTORY)? {
                                    Some(key) if key.len() == 8 => {
                                        let mut buf = [0u8; 8];
                                        buf.copy_from_slice(&key);
                                        Some(BlockNumber::from_be_bytes(buf))
                                    }
                                    _ => None,
                                };
                                if let Some(edge) = disk_edge
                                    && edge > from_block
                                {
                                    return Err(StoreError::Custom(format!(
                                        "overlay construction failed: disk state history advanced to {edge} past from_block {from_block}"
                                    )));
                                }
                                if read.get(ACCOUNT_TRIE_NODES, &[])?.is_some() {
                                    let from_hash =
                                        expected_hashes.get(&from_block).copied().or_else(|| {
                                            read.get(STATE_HISTORY, &from_block.to_be_bytes())
                                                .ok()
                                                .flatten()
                                                .and_then(|bytes| {
                                                    JournalEntry::decode_block_hash(&bytes).ok()
                                                })
                                        });
                                    if let Some(from_hash) = from_hash
                                        && let Some(from_hdr) =
                                            read_header_from_view(read.as_ref(), from_hash)?
                                    {
                                        let current_disk_root = disk_state_root(read.as_ref())?;
                                        if current_disk_root != from_hdr.state_root {
                                            return Err(StoreError::Custom(format!(
                                                "overlay construction failed: disk state root {current_disk_root:?} does not match from_block {from_block} header state root {:?}",
                                                from_hdr.state_root
                                            )));
                                        }
                                    }
                                }
                            }
                            let overlay = Overlay::from_journal(
                                persist_backend.as_ref(),
                                from_block,
                                to_block,
                                |n| expected_hashes.get(&n).copied(),
                            )
                            .map_err(|e| {
                                StoreError::Custom(format!("overlay construction failed: {e}"))
                            })?;
                            // Clear any stale old-chain safe_commit_root so side-chain replay
                            // cannot trigger a premature commit before forkchoice publishes the
                            // new canonical chain and recovery marker.
                            persist_safe_commit_root.store(Arc::new(H256::zero()));
                            let mut guard = persist_trie_cache
                                .write()
                                .map_err(|_| StoreError::LockError)?;
                            let threshold = guard.commit_threshold();
                            let next_gen = guard.reorg_generation().wrapping_add(1);
                            if !reconciliation_armed {
                                pre_reorg_trie_cache = Some(Arc::clone(&guard));
                            } else {
                                pre_reorg_trie_cache = None;
                            }
                            let mut fresh = TrieLayerCache::new_with_safe_commit_and_reorg_gen(
                                threshold,
                                persist_safe_commit_root.clone(),
                                next_gen,
                            );
                            fresh.set_overlay_with_armed(Arc::new(overlay), reconciliation_armed);
                            *guard = Arc::new(fresh);
                            persist_overlay_generation.fetch_add(1, Ordering::AcqRel);
                            Ok(())
                        })();
                        let _ = ack.send(res);
                    }
                    Ok(PersistMessage::ArmOverlayReconciliation { ack }) => {
                        let res = (|| -> Result<(), StoreError> {
                            let mut guard = persist_trie_cache
                                .write()
                                .map_err(|_| StoreError::LockError)?;
                            let Some(ov) = guard.overlay() else {
                                return Err(StoreError::Custom(
                                    "arm_overlay_reconciliation rejected: no overlay is installed"
                                        .to_string(),
                                ));
                            };
                            let read = persist_backend.begin_read()?;
                            let Some(marker) = DeepReorgMarker::read(read.as_ref())? else {
                                return Err(StoreError::Custom(
                                    "arm_overlay_reconciliation rejected: no durable deep-reorg marker on disk"
                                        .to_string(),
                                ));
                            };
                            if !marker_matches_overlay(read.as_ref(), &marker, ov)? {
                                return Err(StoreError::Custom(
                                    "arm_overlay_reconciliation rejected: durable deep-reorg marker does not match installed overlay"
                                        .to_string(),
                                ));
                            }
                            let mut updated = (**guard).clone();
                            updated.arm_overlay_reconciliation();
                            *guard = Arc::new(updated);
                            pre_reorg_trie_cache = None;
                            Ok(())
                        })();
                        let _ = ack.send(res);
                    }
                    Ok(PersistMessage::ClearOverlay { ack }) => {
                        let res = (|| -> Result<(), StoreError> {
                            let mut guard = persist_trie_cache
                                .write()
                                .map_err(|_| StoreError::LockError)?;
                            if let Some(ov) = guard.overlay() {
                                let read = persist_backend.begin_read()?;
                                if let Some(marker) = DeepReorgMarker::read(read.as_ref())?
                                    && (guard.overlay_reconciliation_armed()
                                        || marker_matches_overlay(read.as_ref(), &marker, ov)?)
                                {
                                    return Err(StoreError::Custom(
                                        "clear_reorg_overlay rejected: active durable deep-reorg marker requires overlay reconciliation"
                                            .to_string(),
                                    ));
                                }
                                let mut updated = (**guard).clone();
                                updated.clear_overlay_and_discard_dependent();
                                if read.get(ACCOUNT_TRIE_NODES, &[])?.is_some() {
                                    updated.set_committed_disk_root(disk_state_root(read.as_ref())?);
                                }
                                *guard = Arc::new(updated);
                                persist_overlay_generation.fetch_add(1, Ordering::AcqRel);
                            }
                            pre_reorg_trie_cache = None;
                            Ok(())
                        })();
                        let _ = ack.send(res);
                    }
                    Ok(PersistMessage::AbortReorg { ack }) => {
                        let res = (|| -> Result<(), StoreError> {
                            let mut guard = persist_trie_cache
                                .write()
                                .map_err(|_| StoreError::LockError)?;
                            let Some(ov) = guard.overlay() else {
                                // Idempotent: a repeated abort after the first abort already
                                // restored the pre-reorg cache must not wipe the restored cache.
                                return Ok(());
                            };
                            if guard.overlay_reconciliation_armed() {
                                return Err(StoreError::Custom(
                                    "abort_reorg rejected: overlay reconciliation is already armed"
                                        .to_string(),
                                ));
                            }
                            let read = persist_backend.begin_read()?;
                            if let Some(marker) = DeepReorgMarker::read(read.as_ref())?
                                && marker_matches_overlay(read.as_ref(), &marker, ov)?
                            {
                                return Err(StoreError::Custom(
                                    "abort_reorg rejected: matching durable deep-reorg marker is already committed on disk"
                                        .to_string(),
                                ));
                            }
                            let threshold = guard.commit_threshold();
                            let next_gen = guard.reorg_generation().wrapping_add(1);
                            if let Some(saved) = pre_reorg_trie_cache.take() {
                                // Restore the pre-install canonical trie cache with a bumped
                                // `reorg_generation` so a pre-commit abort never wipes readable
                                // canonical state while still rejecting layers from the aborted
                                // replay.
                                let mut restored = (*saved).clone();
                                restored.set_reorg_generation(next_gen);
                                *guard = Arc::new(restored);
                            } else {
                                let mut fresh = TrieLayerCache::new_with_safe_commit_and_reorg_gen(
                                    threshold,
                                    persist_safe_commit_root.clone(),
                                    next_gen,
                                );
                                if read.get(ACCOUNT_TRIE_NODES, &[])?.is_some() {
                                    fresh.set_committed_disk_root(disk_state_root(read.as_ref())?);
                                }
                                *guard = Arc::new(fresh);
                            }
                            persist_overlay_generation.fetch_add(1, Ordering::AcqRel);
                            Ok(())
                        })();
                        let _ = ack.send(res);
                    }
                    Ok(PersistMessage::ResetTrieCacheFromDisk { ack }) => {
                        let res = (|| -> Result<(), StoreError> {
                            let read = persist_backend.begin_read()?;
                            if DeepReorgMarker::read(read.as_ref())?.is_some() {
                                return Err(StoreError::Custom(
                                    "refresh_trie_cache_from_disk rejected: active durable deep-reorg marker on disk"
                                        .to_string(),
                                ));
                            }
                            let mut guard = persist_trie_cache
                                .write()
                                .map_err(|_| StoreError::LockError)?;
                            let threshold = guard.commit_threshold();
                            let next_gen = guard.reorg_generation().wrapping_add(1);
                            let mut fresh = TrieLayerCache::new_with_safe_commit_and_reorg_gen(
                                threshold,
                                persist_safe_commit_root.clone(),
                                next_gen,
                            );
                            if read.get(ACCOUNT_TRIE_NODES, &[])?.is_some() {
                                fresh.set_committed_disk_root(disk_state_root(read.as_ref())?);
                            }
                            *guard = Arc::new(fresh);
                            pre_reorg_trie_cache = None;
                            persist_overlay_generation.fetch_add(1, Ordering::AcqRel);
                            Ok(())
                        })();
                        let _ = ack.send(res);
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
                                    match apply_trie_phase1(
                                        &persist_trie_cache,
                                        &persist_pending_roots,
                                        bp.parent_state_root,
                                        bp.child_state_root,
                                        bp.block_number,
                                        bp.block_hash,
                                        bp.account_updates,
                                        bp.storage_updates,
                                        bp.validated_blocks,
                                        bp.expected_reorg_generation,
                                        bp.is_aggregate_batch,
                                    ) {
                                        Ok(true) => {
                                            if let Some(block_ack) = bp.ack {
                                                let _ = block_ack.send(Ok(()));
                                            }
                                        }
                                        Ok(false) => {
                                            if let Some(block_ack) = bp.ack {
                                                let _ = block_ack.send(Err(StoreError::Custom(
                                                    "deep reorg superseded pinned parent snapshot"
                                                        .to_string(),
                                                )));
                                            }
                                        }
                                        Err(err) => {
                                            if let Some(block_ack) = bp.ack {
                                                let _ = block_ack.send(Err(err));
                                            } else {
                                                record_flush_error(&persist_last_flush_error, err);
                                            }
                                        }
                                    }
                                }
                                PersistMessage::Ping(ping_ack) => {
                                    let _ = ping_ack
                                        .send(take_last_flush_error(&persist_last_flush_error));
                                }
                                PersistMessage::Barrier { ack } => {
                                    let _ = ack.send(());
                                }
                                PersistMessage::InstallOverlay { ack, .. }
                                | PersistMessage::ArmOverlayReconciliation { ack }
                                | PersistMessage::ClearOverlay { ack }
                                | PersistMessage::AbortReorg { ack }
                                | PersistMessage::ResetTrieCacheFromDisk { ack } => {
                                    let _ = ack.send(Err(StoreError::Custom(
                                        "persist worker is shutting down".to_string(),
                                    )));
                                }
                                PersistMessage::Commit { .. }
                                | PersistMessage::WakeSafeCommit
                                | PersistMessage::Shutdown { .. } => {}
                            }
                        }
                        // Graceful shutdown: drain (already guaranteed by FIFO) and
                        // force-flush the not-yet-flushed block-data tail. The trie
                        // diff-layers stay in memory and are dropped on exit: the
                        // on-disk trie is a single-version path store, so committing
                        // the non-finalized tail would make a post-restart reorg
                        // unrecoverable. Those layers re-execute on the next start.
                        let result = flush_block_data(
                            persist_backend.as_ref(),
                            &persist_buffer,
                            &persist_recent_headers,
                        );
                        let prior = take_last_flush_error(&persist_last_flush_error);
                        let _ = ack.send(prior.and(result));
                        // No more work will follow a shutdown request.
                        return;
                    }
                    Err(_) => return,
                }
                // Service any deferred safe-commit flush once commits are no longer paused.
                if persist_commits_paused.load(Ordering::Acquire) == 0
                    && persist_pending_safe_commit.swap(false, Ordering::AcqRel)
                {
                    let root = **persist_safe_commit_root.load();
                    if !root.is_zero() {
                        match persist_trie_cache.read() {
                            Ok(guard) => {
                                let trie = guard.clone();
                                drop(guard);
                                if let Err(err) = commit_to_disk_inner(
                                    persist_backend.as_ref(),
                                    &persist_fkv_ctl,
                                    Some((&persist_last_computed_fkv, &persist_fkv_complete)),
                                    Some(&persist_overlay_generation),
                                    &persist_trie_cache,
                                    &persist_trie_commits,
                                    &trie,
                                    root,
                                    None,
                                    false,
                                ) {
                                    error!("deferred commit_to_disk failed: {err}");
                                    record_flush_error(&persist_last_flush_error, err);
                                }
                            }
                            Err(_) => {
                                error!("trie cache lock poisoned during deferred commit");
                                record_flush_error(
                                    &persist_last_flush_error,
                                    StoreError::LockError,
                                );
                            }
                        }
                    }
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
        let Some(header) = self.get_block_header_by_hash(block_hash)? else {
            return Ok(None);
        };
        let Some(view) = self.unshared_state_view(header.state_root)? else {
            return Ok(None);
        };
        Ok(Some(self.apply_account_updates_batch_in_view(
            &view,
            account_updates,
        )?))
    }

    /// Applies `account_updates` against a caller-pinned [`StateView`] so account reads,
    /// storage-trie opens, and overlay-aware flat-KV orphan scans all observe one consistent
    /// snapshot (never mixing live RocksDB reads across concurrent commits).
    pub fn apply_account_updates_batch_in_view(
        &self,
        view: &StateView,
        account_updates: &[AccountUpdate],
    ) -> Result<AccountUpdatesList, StoreError> {
        let mut state_trie = view.open_working_state_trie()?;
        let trie_ctx = view.to_trie_read_context();
        self.apply_account_updates_from_trie_batch_with_ctx(
            &mut state_trie,
            account_updates,
            &trie_ctx,
        )
    }

    pub fn apply_account_updates_from_trie_batch<'a>(
        &self,
        state_trie: &mut Trie,
        account_updates: impl IntoIterator<Item = &'a AccountUpdate>,
    ) -> Result<AccountUpdatesList, StoreError> {
        let state_root = state_trie.hash_no_commit(&NativeCrypto);
        let trie_ctx = self.open_trie_read_context(state_root)?;
        self.apply_account_updates_from_trie_batch_with_ctx(state_trie, account_updates, &trie_ctx)
    }

    fn apply_account_updates_from_trie_batch_with_ctx<'a>(
        &self,
        state_trie: &mut Trie,
        account_updates: impl IntoIterator<Item = &'a AccountUpdate>,
        trie_ctx: &TrieReadContext,
    ) -> Result<AccountUpdatesList, StoreError> {
        let updates: Vec<&'a AccountUpdate> = account_updates.into_iter().collect();

        // Parallelize per-account storage trie updates when addresses are unique and at least
        // two accounts touch storage; fall back to sequential execution otherwise (e.g. if a
        // caller passes multiple updates for the same address in order). Seeded: the addresses
        // are the ones the applied block or call wrote, which its sender chooses.
        let mut seen = SeededHashSet::with_capacity_and_hasher(updates.len(), Default::default());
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
            let mut removed_storage_work = Vec::new();
            for update in updates {
                let hashed_address = hash_address_fixed(&update.address);
                if update.removed {
                    let prev_storage_root = match state_trie.remove(hashed_address.as_bytes())? {
                        Some(encoded_state) => AccountState::decode(&encoded_state)?.storage_root,
                        None => EMPTY_TRIE_HASH,
                    };
                    removed_storage_work.push((hashed_address, prev_storage_root));
                    continue;
                }
                let mut account_state = match state_trie.get(hashed_address.as_bytes())? {
                    Some(encoded_state) => AccountState::decode(&encoded_state)?,
                    None => AccountState::default(),
                };
                let prev_storage_root = account_state.storage_root;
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
                if !update.added_storage.is_empty() || update.removed_storage {
                    storage_work.push((
                        hashed_address,
                        account_state,
                        prev_storage_root,
                        update.removed_storage,
                        &update.added_storage,
                    ));
                } else {
                    state_trie.insert(
                        hashed_address.as_bytes().to_vec(),
                        account_state.encode_to_vec(),
                    )?;
                }
            }

            for (hashed_address, prev_storage_root) in removed_storage_work {
                let mut wiped_nibs = trie_ctx.collect_flat_storage_leaf_nibbles(hashed_address)?;
                if prev_storage_root != EMPTY_TRIE_HASH {
                    let old_trie = trie_ctx.open_storage_trie(hashed_address, prev_storage_root)?;
                    let trie_paths = old_trie
                        .into_iter()
                        .try_collect_content_paths()
                        .map_err(StoreError::Trie)?;
                    extend_unique_leaf_nibbles(&mut wiped_nibs, trie_paths);
                }
                if !wiped_nibs.is_empty() || prev_storage_root != EMPTY_TRIE_HASH {
                    let mut tombstones = Vec::with_capacity(wiped_nibs.len() + 1);
                    tombstones.push((Nibbles::default(), vec![RLP_NULL]));
                    for nib in wiped_nibs {
                        tombstones.push((nib, Vec::new()));
                    }
                    ret_storage_updates.push((hashed_address, tombstones));
                }
            }

            let computed = storage_work
                .into_par_iter()
                .map(
                    |(
                        hashed_address,
                        mut account_state,
                        prev_storage_root,
                        removed_storage,
                        added_storage,
                    )| {
                        let mut wiped_nibs = if removed_storage
                            || (prev_storage_root == EMPTY_TRIE_HASH && !added_storage.is_empty())
                        {
                            trie_ctx.collect_flat_storage_leaf_nibbles(hashed_address)?
                        } else {
                            Vec::new()
                        };
                        if removed_storage && prev_storage_root != EMPTY_TRIE_HASH {
                            let old_trie =
                                trie_ctx.open_storage_trie(hashed_address, prev_storage_root)?;
                            let trie_paths = old_trie
                                .into_iter()
                                .try_collect_content_paths()
                                .map_err(StoreError::Trie)?;
                            extend_unique_leaf_nibbles(&mut wiped_nibs, trie_paths);
                        }
                        let mut storage_trie = trie_ctx
                            .open_storage_trie(hashed_address, account_state.storage_root)?;
                        for wiped_nib in wiped_nibs {
                            storage_trie.record_pending_removal_nibbles(wiped_nib);
                        }
                        for (storage_key, storage_value) in added_storage {
                            let hashed_key = hash_key_fixed(storage_key);
                            if storage_value.is_zero() {
                                storage_trie.remove(&hashed_key)?;
                            } else {
                                storage_trie
                                    .insert(hashed_key.to_vec(), storage_value.encode_to_vec())?;
                            }
                        }
                        let (storage_hash, storage_updates) =
                            storage_trie.collect_changes_since_last_hash(&NativeCrypto);
                        account_state.storage_root = storage_hash;
                        Ok((hashed_address, account_state, storage_updates))
                    },
                )
                .collect::<Result<Vec<_>, StoreError>>()?;

            for (hashed_address, account_state, storage_updates) in computed {
                ret_storage_updates.push((hashed_address, storage_updates));
                state_trie.insert(
                    hashed_address.as_bytes().to_vec(),
                    account_state.encode_to_vec(),
                )?;
            }
        } else {
            let mut parent_storage_roots: SeededHashMap<H256, H256> = Default::default();
            let mut wiped_parent_nibs: SeededHashMap<H256, Vec<Nibbles>> = Default::default();
            let mut flat_orphan_scanned: SeededHashSet<H256> = Default::default();
            let mut working_storage_tries: SeededHashMap<H256, Trie> = Default::default();
            let mut final_storage_updates: SeededHashMap<H256, Vec<TrieNode>> = Default::default();
            let mut storage_update_order: Vec<H256> = Vec::new();

            for update in updates {
                let hashed_address = hash_address_fixed(&update.address);
                if update.removed {
                    // Remove account from trie
                    let prev_encoded = state_trie.remove(hashed_address.as_bytes())?;
                    working_storage_tries.remove(&hashed_address);
                    let orig_parent_root = match parent_storage_roots.entry(hashed_address) {
                        Entry::Occupied(e) => *e.get(),
                        Entry::Vacant(e) => {
                            let root = match prev_encoded {
                                Some(encoded_state) => {
                                    AccountState::decode(&encoded_state)?.storage_root
                                }
                                None => EMPTY_TRIE_HASH,
                            };
                            *e.insert(root)
                        }
                    };
                    let wiped_nibs = match wiped_parent_nibs.entry(hashed_address) {
                        Entry::Occupied(e) => e.get().clone(),
                        Entry::Vacant(e) => {
                            let mut nibs =
                                trie_ctx.collect_flat_storage_leaf_nibbles(hashed_address)?;
                            flat_orphan_scanned.insert(hashed_address);
                            if orig_parent_root != EMPTY_TRIE_HASH {
                                let old_trie =
                                    trie_ctx.open_storage_trie(hashed_address, orig_parent_root)?;
                                let trie_paths = old_trie
                                    .into_iter()
                                    .try_collect_content_paths()
                                    .map_err(StoreError::Trie)?;
                                extend_unique_leaf_nibbles(&mut nibs, trie_paths);
                            }
                            e.insert(nibs).clone()
                        }
                    };
                    if !wiped_nibs.is_empty()
                        || orig_parent_root != EMPTY_TRIE_HASH
                        || final_storage_updates.contains_key(&hashed_address)
                    {
                        let mut tombstones = Vec::with_capacity(wiped_nibs.len() + 1);
                        tombstones.push((Nibbles::default(), vec![RLP_NULL]));
                        for nib in wiped_nibs {
                            tombstones.push((nib, Vec::new()));
                        }
                        record_storage_updates(
                            &mut final_storage_updates,
                            &mut storage_update_order,
                            hashed_address,
                            tombstones,
                            true,
                        );
                    }
                    continue;
                }
                // Add or update AccountState in the trie
                // Fetch current state or create a new state to be inserted
                let mut account_state = match state_trie.get(hashed_address.as_bytes())? {
                    Some(encoded_state) => AccountState::decode(&encoded_state)?,
                    None => AccountState::default(),
                };
                let orig_parent_root = *parent_storage_roots
                    .entry(hashed_address)
                    .or_insert(account_state.storage_root);
                if update.removed_storage {
                    account_state.storage_root = EMPTY_TRIE_HASH;
                    working_storage_tries.insert(hashed_address, Trie::new_temp());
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
                let wiped_leaf_nibs: Vec<Nibbles> = if update.removed_storage {
                    match wiped_parent_nibs.entry(hashed_address) {
                        Entry::Occupied(e) => e.get().clone(),
                        Entry::Vacant(e) => {
                            let mut nibs =
                                trie_ctx.collect_flat_storage_leaf_nibbles(hashed_address)?;
                            flat_orphan_scanned.insert(hashed_address);
                            if orig_parent_root != EMPTY_TRIE_HASH {
                                let old_trie =
                                    trie_ctx.open_storage_trie(hashed_address, orig_parent_root)?;
                                let trie_paths = old_trie
                                    .into_iter()
                                    .try_collect_content_paths()
                                    .map_err(StoreError::Trie)?;
                                extend_unique_leaf_nibbles(&mut nibs, trie_paths);
                            }
                            e.insert(nibs).clone()
                        }
                    }
                } else if orig_parent_root == EMPTY_TRIE_HASH
                    && !update.added_storage.is_empty()
                    && flat_orphan_scanned.insert(hashed_address)
                {
                    trie_ctx.collect_flat_storage_leaf_nibbles(hashed_address)?
                } else {
                    Vec::new()
                };
                // Store the added storage in the account's storage trie and compute its new root
                if !update.added_storage.is_empty() || !wiped_leaf_nibs.is_empty() {
                    let storage_trie = match working_storage_tries.entry(hashed_address) {
                        Entry::Occupied(e) => e.into_mut(),
                        Entry::Vacant(e) => e.insert(
                            trie_ctx
                                .open_storage_trie(hashed_address, account_state.storage_root)?,
                        ),
                    };
                    for wiped_nib in wiped_leaf_nibs {
                        storage_trie.record_pending_removal_nibbles(wiped_nib);
                    }
                    for (storage_key, storage_value) in &update.added_storage {
                        let hashed_key = hash_key_fixed(storage_key);
                        if storage_value.is_zero() {
                            storage_trie.remove(&hashed_key)?;
                        } else {
                            storage_trie
                                .insert(hashed_key.to_vec(), storage_value.encode_to_vec())?;
                        }
                    }
                    let (storage_hash, storage_updates) =
                        storage_trie.collect_changes_since_last_hash(&NativeCrypto);
                    account_state.storage_root = storage_hash;
                    record_storage_updates(
                        &mut final_storage_updates,
                        &mut storage_update_order,
                        hashed_address,
                        storage_updates,
                        update.removed_storage,
                    );
                } else if update.removed_storage
                    && final_storage_updates.contains_key(&hashed_address)
                {
                    record_storage_updates(
                        &mut final_storage_updates,
                        &mut storage_update_order,
                        hashed_address,
                        vec![(Nibbles::default(), vec![RLP_NULL])],
                        true,
                    );
                }
                state_trie.insert(
                    hashed_address.as_bytes().to_vec(),
                    account_state.encode_to_vec(),
                )?;
            }
            for hashed_addr in storage_update_order {
                if let Some(nodes) = final_storage_updates.remove(&hashed_addr) {
                    ret_storage_updates.push((hashed_addr, nodes));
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
        state_trie: Trie,
        account_updates: &[AccountUpdate],
        storage_tries: StorageTries,
    ) -> Result<(StorageTries, AccountUpdatesList), StoreError> {
        self.apply_account_updates_from_trie_with_witness_in_view(
            state_trie,
            account_updates,
            storage_tries,
            None,
        )
    }

    /// Like [`Self::apply_account_updates_from_trie_with_witness`], opening any additional
    /// storage tries through `state_view` when provided so witness reconstruction stays pinned
    /// to the same snapshot as execution.
    pub fn apply_account_updates_from_trie_with_witness_in_view(
        &self,
        state_trie: Trie,
        account_updates: &[AccountUpdate],
        storage_tries: StorageTries,
        state_view: Option<&StateView>,
    ) -> Result<(StorageTries, AccountUpdatesList), StoreError> {
        self.apply_account_updates_from_trie_with_witness_inner(
            state_trie,
            account_updates,
            storage_tries,
            state_view,
            true,
        )
    }

    /// Like [`Self::apply_account_updates_from_trie_with_witness_in_view`], for witness-only
    /// callers that discard the returned `AccountUpdatesList`: skips scanning pre-wipe storage
    /// tries for flat-KV tombstones so witness generation stays proportional to touched slots.
    pub fn apply_account_updates_for_witness_only_in_view(
        &self,
        state_trie: Trie,
        account_updates: &[AccountUpdate],
        storage_tries: StorageTries,
        state_view: Option<&StateView>,
    ) -> Result<StorageTries, StoreError> {
        let (storage_tries, _updates_list) = self
            .apply_account_updates_from_trie_with_witness_inner(
                state_trie,
                account_updates,
                storage_tries,
                state_view,
                false,
            )?;
        Ok(storage_tries)
    }

    fn apply_account_updates_from_trie_with_witness_inner(
        &self,
        mut state_trie: Trie,
        account_updates: &[AccountUpdate],
        mut storage_tries: StorageTries,
        state_view: Option<&StateView>,
        collect_wiped_storage_tombstones: bool,
    ) -> Result<(StorageTries, AccountUpdatesList), StoreError> {
        let mut ret_storage_updates = Vec::new();

        let mut code_updates = Vec::new();

        let state_root = state_trie.hash_no_commit(&NativeCrypto);
        if let Some(view) = state_view
            && view.state_root() != state_root
        {
            return Err(StoreError::Custom(format!(
                "state_view root {:#x} does not match state_trie root {state_root:#x}",
                view.state_root()
            )));
        }

        // Apply in address order (preserving relative order for any repeated updates to the
        // same address). The guest replays these same updates on the nodes recorded here, and
        // the nodes a removal reads depend on what was inserted before it: a branch left with
        // one child loads that child. Both lists are built from seeded maps, so only a sort
        // keeps the two sides touching the same nodes.
        let mut ordered: Vec<&AccountUpdate> = account_updates.iter().collect();
        ordered.sort_by_key(|update| update.address);

        let mut parent_storage_roots: SeededHashMap<H256, H256> = Default::default();
        let mut wiped_parent_nibs: SeededHashMap<H256, Vec<Nibbles>> = Default::default();
        let mut flat_orphan_scanned: SeededHashSet<H256> = Default::default();
        let mut final_storage_updates: SeededHashMap<H256, Vec<TrieNode>> = Default::default();
        let mut storage_update_order: Vec<H256> = Vec::new();
        // Bind one consistent, overlay-aware `TrieReadContext` for every storage-trie open and
        // flat-KV orphan tombstone scan so the no-view path never mixes live disk reads or misses
        // overlay-only leaves.
        let trie_ctx = match state_view {
            Some(view) => view.to_trie_read_context(),
            None => self.open_trie_read_context(state_root)?,
        };

        for update in ordered {
            let hashed_address = hash_address(&update.address);
            let hashed_addr_h256 = H256::from_slice(&hashed_address);

            if update.removed {
                // Remove account from trie. `remove` returns the pre-removal encoded account
                // without recording any additional witness nodes.
                let prev_encoded = state_trie.remove(&hashed_address)?;
                if let Some(entry) = storage_tries.get_mut(&update.address) {
                    // Keep any pre-removal witness nodes recorded in `entry.0`, but reset the
                    // working storage trie to empty even in witness-only mode.
                    entry.1 = Trie::new_temp();
                }
                let orig_parent_root = match parent_storage_roots.entry(hashed_addr_h256) {
                    Entry::Occupied(e) => *e.get(),
                    Entry::Vacant(e) => {
                        let root = match prev_encoded {
                            Some(encoded_state) => {
                                AccountState::decode(&encoded_state)?.storage_root
                            }
                            None => EMPTY_TRIE_HASH,
                        };
                        *e.insert(root)
                    }
                };
                if collect_wiped_storage_tombstones {
                    let wiped_nibs = match wiped_parent_nibs.entry(hashed_addr_h256) {
                        Entry::Occupied(e) => e.get().clone(),
                        Entry::Vacant(e) => {
                            let mut nibs =
                                trie_ctx.collect_flat_storage_leaf_nibbles(hashed_addr_h256)?;
                            flat_orphan_scanned.insert(hashed_addr_h256);
                            if orig_parent_root != EMPTY_TRIE_HASH {
                                let old_trie = trie_ctx
                                    .open_storage_trie(hashed_addr_h256, orig_parent_root)?;
                                let trie_paths = old_trie
                                    .into_iter()
                                    .try_collect_content_paths()
                                    .map_err(StoreError::Trie)?;
                                extend_unique_leaf_nibbles(&mut nibs, trie_paths);
                            }
                            e.insert(nibs).clone()
                        }
                    };
                    if !wiped_nibs.is_empty()
                        || orig_parent_root != EMPTY_TRIE_HASH
                        || final_storage_updates.contains_key(&hashed_addr_h256)
                    {
                        let mut tombstones = Vec::with_capacity(wiped_nibs.len() + 1);
                        tombstones.push((Nibbles::default(), vec![RLP_NULL]));
                        for nib in wiped_nibs {
                            tombstones.push((nib, Vec::new()));
                        }
                        record_storage_updates(
                            &mut final_storage_updates,
                            &mut storage_update_order,
                            hashed_addr_h256,
                            tombstones,
                            true,
                        );
                    }
                }

                continue;
            }

            // Add or update AccountState in the trie
            // Fetch current state or create a new state to be inserted
            let mut account_state = match state_trie.get(&hashed_address)? {
                Some(encoded_state) => AccountState::decode(&encoded_state)?,
                None => AccountState::default(),
            };

            let orig_parent_root = *parent_storage_roots
                .entry(hashed_addr_h256)
                .or_insert(account_state.storage_root);
            if update.removed_storage {
                account_state.storage_root = EMPTY_TRIE_HASH;
                if let Some(entry) = storage_tries.get_mut(&update.address) {
                    // Keep the pre-wipe witness nodes recorded in `entry.0`, but reset the
                    // working storage trie to empty unconditionally (including witness-only
                    // mode and wipes with no new slots).
                    entry.1 = Trie::new_temp();
                }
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

            // When storage was wiped or an empty storage account acquires new slots, collect
            // pre-wipe trie leaves (using `orig_parent_root`, never an unpersisted intermediate
            // root) and any orphaned disk `STORAGE_FLATKEYVALUE` rows (e.g. left behind by a
            // pre-upgrade wipe) so `storage_updates` emits flat-KV tombstones for every slot not
            // overwritten below (without adding unaccessed nodes to the witness). Skipped for
            // witness-only callers that discard `AccountUpdatesList`.
            let wiped_leaf_nibs: Vec<Nibbles> = if collect_wiped_storage_tombstones {
                if update.removed_storage {
                    match wiped_parent_nibs.entry(hashed_addr_h256) {
                        Entry::Occupied(e) => e.get().clone(),
                        Entry::Vacant(e) => {
                            let mut nibs =
                                trie_ctx.collect_flat_storage_leaf_nibbles(hashed_addr_h256)?;
                            flat_orphan_scanned.insert(hashed_addr_h256);
                            if orig_parent_root != EMPTY_TRIE_HASH {
                                let old_trie = trie_ctx
                                    .open_storage_trie(hashed_addr_h256, orig_parent_root)?;
                                let trie_paths = old_trie
                                    .into_iter()
                                    .try_collect_content_paths()
                                    .map_err(StoreError::Trie)?;
                                extend_unique_leaf_nibbles(&mut nibs, trie_paths);
                            }
                            e.insert(nibs).clone()
                        }
                    }
                } else if orig_parent_root == EMPTY_TRIE_HASH
                    && !update.added_storage.is_empty()
                    && flat_orphan_scanned.insert(hashed_addr_h256)
                {
                    trie_ctx.collect_flat_storage_leaf_nibbles(hashed_addr_h256)?
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };

            // Store the added storage in the account's storage trie and compute its new root
            if !update.added_storage.is_empty() || !wiped_leaf_nibs.is_empty() {
                let (_witness, storage_trie) = match storage_tries.entry(update.address) {
                    Entry::Occupied(value) => value.into_mut(),
                    Entry::Vacant(vacant) => {
                        let trie = trie_ctx
                            .open_storage_trie(hashed_addr_h256, account_state.storage_root)?;
                        vacant.insert(TrieLogger::open_trie(trie))
                    }
                };

                for wiped_nib in wiped_leaf_nibs {
                    storage_trie.record_pending_removal_nibbles(wiped_nib);
                }

                for (storage_key, storage_value) in &update.added_storage {
                    let hashed_key = hash_key(storage_key);

                    if storage_value.is_zero() {
                        storage_trie.remove(&hashed_key)?;
                    } else {
                        storage_trie.insert(hashed_key, storage_value.encode_to_vec())?;
                    }
                }

                let (storage_hash, storage_updates) =
                    storage_trie.collect_changes_since_last_hash(&NativeCrypto);

                account_state.storage_root = storage_hash;

                record_storage_updates(
                    &mut final_storage_updates,
                    &mut storage_update_order,
                    hashed_addr_h256,
                    storage_updates,
                    update.removed_storage,
                );
            } else if update.removed_storage
                && final_storage_updates.contains_key(&hashed_addr_h256)
            {
                record_storage_updates(
                    &mut final_storage_updates,
                    &mut storage_update_order,
                    hashed_addr_h256,
                    vec![(Nibbles::default(), vec![RLP_NULL])],
                    true,
                );
            }

            state_trie.insert(hashed_address, account_state.encode_to_vec())?;
        }

        for hashed_addr in storage_update_order {
            if let Some(nodes) = final_storage_updates.remove(&hashed_addr) {
                ret_storage_updates.push((hashed_addr, nodes));
            }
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
        self.refresh_trie_cache_from_disk()?;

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
                return Ok(());
            }
            Some(header) if header.hash() == genesis_hash => {
                info!("Received genesis file matching a previously stored one, nothing to do");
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
        if state_root == EMPTY_TRIE_HASH {
            return Ok(None);
        }
        // Route through a pinned `StateView` so account resolution and storage lookup observe one
        // consistent RocksDB snapshot + trie-layer cache (never mixing live reads across commits).
        let Some(view) = self.state_view(state_root)? else {
            return Ok(None);
        };
        view.storage_at(address, storage_key)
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
        // The empty state holds no slot, and neither does a storage trie with the empty root,
        // whatever the flat tables still hold for accounts from before their storage was removed.
        if state_root == EMPTY_TRIE_HASH || storage_root == EMPTY_TRIE_HASH {
            return Ok(None);
        }
        // Bind the layer cache, disk snapshot, flat-KV frontier, and completion marker atomically
        // so deep-reorg reconciliation cannot invalidate flat tables between checking completeness
        // and reading the slot.
        let (read_view, cache, last_written, fkv_complete) =
            match self.try_bind_pinned_reads(state_root, true, &|| false)? {
                Some(PinnedReadBinding::Flat(view, _, _)) => (
                    view.disk,
                    view.trie_cache,
                    view.last_written,
                    view.fkv_complete,
                ),
                Some(PinnedReadBinding::EmptyRooted(cache, _, _)) => (
                    Arc::new(EmptyReadView) as Arc<dyn StorageReadView>,
                    cache,
                    Vec::new(),
                    false,
                ),
                None => {
                    return Err(StoreError::Custom(format!(
                        "state root {state_root:#x} is not reachable from current store state"
                    )));
                }
            };

        let overlay_active = cache.overlay_serves(state_root);
        // Zero-allocation direct FlatKeyValue fast path when FKV generation is complete
        // in the bound snapshot and no deep-reorg overlay serves `state_root`.
        if fkv_complete && !overlay_active {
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
            let mut decoded: Result<Option<U256>, StoreError> = Ok(None);
            let io_start = ethrex_common::utils::backend_read_metrics::is_active()
                .then(std::time::Instant::now);
            let mut io_elapsed = None;
            let _ = read_view.get_pinned_with(STORAGE_FLATKEYVALUE, &key, &mut |bytes| {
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

        // When FKV is active the real storage root is in the flatkeyvalue store,
        // not in the account's RLP-encoded storage_root field. Use EMPTY_TRIE_HASH
        // so open_storage_trie_shared falls through to the FKV path. While a
        // deep-reorg overlay serves this root, keep the real root instead:
        // disk flat-KV may hold stale generator values, so reads must go through
        // the trie (see `TrieWrapper::flatkeyvalue_computed`).
        let use_fkv = Self::flatkeyvalue_computed_with_last_written(account_hash, &last_written)
            && !overlay_active;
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

    /// Acquires an owned forkchoice serialization lock so callers can hand ownership into a
    /// cancellation-safe background commit task.
    pub async fn lock_fcu_owned(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.fcu_lock.clone().lock_owned().await
    }

    /// Whether a forkchoice update to head `head_number`/`head_hash` with `safe` and
    /// `finalized` would write nothing new: its head is the one the last forkchoice update
    /// this process committed wrote, nothing wrote to the canonical table since, and the
    /// safe and finalized numbers it gives are the stored ones. Such an update writes the
    /// same canonical entries and numbers again, and finds the same safe-commit root.
    fn forkchoice_update_is_noop(
        &self,
        new_canonical_blocks: &[(BlockNumber, BlockHash)],
        head_number: BlockNumber,
        head_hash: BlockHash,
        safe: Option<BlockNumber>,
        finalized: Option<BlockNumber>,
    ) -> bool {
        let unchanged = |given: Option<BlockNumber>, stored: Option<Option<BlockNumber>>| {
            given.is_none() || stored == Some(given)
        };
        new_canonical_blocks
            .iter()
            .all(|block| *block == (head_number, head_hash))
            && self.canonical.is_committed_head(head_number, head_hash)
            && self.latest_block_header.get().hash() == head_hash
            && unchanged(safe, self.canonical.safe())
            && unchanged(finalized, self.canonical.finalized())
    }

    /// Durably commits canonical hashes, head/safe/finalized pointers, and any deep-reorg recovery
    /// marker inside a non-cancellable `spawn_blocking` critical section that owns all
    /// FCU/reorg/pause guards.
    ///
    /// Returns whether a write actually landed (`Committed`) or the update was a no-op (`Noop`),
    /// allowing callers to disarm pre-commit rollback guards immediately at the durable commit
    /// boundary before running [`Self::forkchoice_update_post_commit_sync`].
    #[allow(clippy::too_many_arguments)]
    pub fn forkchoice_update_commit_durable_sync(
        &self,
        _guard: &tokio::sync::OwnedMutexGuard<()>,
        new_canonical_blocks: &[(BlockNumber, BlockHash)],
        head_number: BlockNumber,
        head_hash: BlockHash,
        new_head: BlockHeader,
        safe: Option<BlockNumber>,
        finalized: Option<BlockNumber>,
        reorg_marker: Option<&DeepReorgMarker>,
    ) -> Result<ForkchoiceCommitOutcome, StoreError> {
        self.forkchoice_update_commit_durable_inner_sync(
            new_canonical_blocks,
            head_number,
            head_hash,
            new_head,
            safe,
            finalized,
            reorg_marker,
            None,
        )
    }

    /// Runs the idempotent post-commit forkchoice follow-up inside a non-cancellable
    /// `spawn_blocking` critical section after [`Self::forkchoice_update_commit_durable_sync`]:
    /// arms overlay reconciliation (if `has_reorg_marker` or an unarmed marker-backed overlay is
    /// pending), resumes background trie commits, and advances/pokes the canonical safe-commit
    /// root idempotently (including retrying unfinished post-commit work on a no-op retry).
    pub fn forkchoice_update_post_commit_sync(
        &self,
        _guard: &tokio::sync::OwnedMutexGuard<()>,
        head_number: BlockNumber,
        has_reorg_marker: bool,
        outcome: ForkchoiceCommitOutcome,
        safe_commit_pause: &mut Option<SafeCommitPauseGuard>,
    ) -> Result<(), StoreError> {
        self.forkchoice_update_post_commit_inner_sync(
            head_number,
            has_reorg_marker,
            outcome,
            safe_commit_pause,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn forkchoice_update_commit_durable_inner_sync(
        &self,
        new_canonical_blocks: &[(BlockNumber, BlockHash)],
        head_number: BlockNumber,
        head_hash: BlockHash,
        new_head: BlockHeader,
        safe: Option<BlockNumber>,
        finalized: Option<BlockNumber>,
        reorg_marker: Option<&DeepReorgMarker>,
        snap_pivot: Option<BlockNumber>,
    ) -> Result<ForkchoiceCommitOutcome, StoreError> {
        if reorg_marker.is_none()
            && snap_pivot.is_none()
            && self.forkchoice_update_is_noop(
                new_canonical_blocks,
                head_number,
                head_hash,
                safe,
                finalized,
            )
        {
            self.notify_sync_status_changed();
            return Ok(ForkchoiceCommitOutcome::Noop);
        }
        let previous_head = self.latest_block_header.get();
        self.latest_block_header.update(new_head);
        let epoch = match self.forkchoice_update_inner_with_sync(
            new_canonical_blocks,
            head_number,
            head_hash,
            safe,
            finalized,
            reorg_marker,
            snap_pivot,
        ) {
            Ok(epoch) => epoch,
            Err(err) => {
                self.latest_block_header.update((*previous_head).clone());
                return Err(err);
            }
        };
        self.canonical
            .set_committed_head(head_number, head_hash, epoch);
        self.notify_sync_status_changed();
        Ok(ForkchoiceCommitOutcome::Committed)
    }

    /// Whether an unarmed deep-reorg overlay is installed in memory while a matching durable
    /// `DEEP_REORG_MARKER_KEY` exists on disk (meaning a previous post-commit arming failed and
    /// should be retried idempotently).
    fn has_unarmed_committed_overlay(&self) -> Result<bool, StoreError> {
        let unarmed_overlay = {
            let guard = self.trie_cache.read().map_err(|_| StoreError::LockError)?;
            match guard.overlay() {
                Some(ov) if !guard.overlay_reconciliation_armed() => Some(Arc::clone(ov)),
                _ => None,
            }
        };
        let Some(ov) = unarmed_overlay else {
            return Ok(false);
        };
        let read = self.backend.begin_read()?;
        let Some(marker) = DeepReorgMarker::read(read.as_ref())? else {
            return Ok(false);
        };
        marker_matches_overlay(read.as_ref(), &marker, &ov)
    }

    /// Lock-free / non-blocking notification to the persist worker to flush `safe_commit_root`.
    fn notify_safe_commit_nonblocking(&self, root: H256) {
        if root.is_zero() {
            return;
        }
        let expected_epoch = Some(self.canonical.epoch());
        self.pending_safe_commit.store(true, Ordering::Release);
        if let Some(tx) = self.persist_tx.load().as_ref() {
            let _ = tx.try_send(PersistMessage::Commit {
                root,
                expected_epoch,
            });
        }
    }

    fn forkchoice_update_post_commit_inner_sync(
        &self,
        head_number: BlockNumber,
        has_reorg_marker: bool,
        outcome: ForkchoiceCommitOutcome,
        safe_commit_pause: &mut Option<SafeCommitPauseGuard>,
    ) -> Result<(), StoreError> {
        // Arm overlay reconciliation whenever this update wrote a marker OR an earlier durable
        // commit left a matching marker-backed overlay unarmed (idempotent retry on Noop).
        if has_reorg_marker || self.has_unarmed_committed_overlay()? {
            self.arm_overlay_reconciliation()?;
        }

        // Release commit pause before refreshing `safe_commit_root`: on Noop restore any
        // pre-existing saved root first; on Committed disarm so the stale root is not restored.
        if let Some(mut guard) = safe_commit_pause.take() {
            match outcome {
                ForkchoiceCommitOutcome::Noop => guard.disarm_and_restore(),
                ForkchoiceCommitOutcome::Committed => guard.disarm(),
            }
        }

        // Refresh the canonical safe-commit root idempotently (even on Noop, in case a prior
        // durable commit succeeded while its post-commit safe-root refresh failed and left the
        // cell cleared, or a deferred safe-commit flag is still pending).
        if let Some(root) = self.compute_safe_commit_root(head_number)? {
            let changed = self.set_safe_commit_root(root)?;
            if changed || self.pending_safe_commit.load(Ordering::Acquire) {
                self.notify_safe_commit_nonblocking(root);
            }
        }

        Ok(())
    }

    /// Updates the canonical chain.
    /// Inserts new canonical blocks, removes blocks beyond the new head,
    /// and updates the head, safe, and finalized block pointers.
    /// All operations are performed in a single database transaction inside a non-cancellable
    /// blocking task that owns `fcu_lock` and pauses/drains background trie commits before
    /// mutating canonical tables.
    pub async fn forkchoice_update(
        &self,
        new_canonical_blocks: Vec<(BlockNumber, BlockHash)>,
        head_number: BlockNumber,
        head_hash: BlockHash,
        safe: Option<BlockNumber>,
        finalized: Option<BlockNumber>,
    ) -> Result<(), StoreError> {
        let _ = self
            .forkchoice_update_returning_epoch(
                new_canonical_blocks,
                head_number,
                head_hash,
                safe,
                finalized,
            )
            .await?;
        Ok(())
    }

    /// Like [`Self::forkchoice_update`], returning the exact settled canonical epoch recorded
    /// under `fcu_lock` upon commit (without re-reading the live epoch after releasing the lock).
    pub async fn forkchoice_update_returning_epoch(
        &self,
        new_canonical_blocks: Vec<(BlockNumber, BlockHash)>,
        head_number: BlockNumber,
        head_hash: BlockHash,
        safe: Option<BlockNumber>,
        finalized: Option<BlockNumber>,
    ) -> Result<u64, StoreError> {
        self.forkchoice_update_owned_blocking(
            None,
            new_canonical_blocks,
            head_number,
            head_hash,
            safe,
            finalized,
            || true,
            || (),
            |_, _| {},
        )
        .await?
        .ok_or_else(|| {
            StoreError::Custom("unconditional forkchoice_update unexpectedly skipped".to_string())
        })
    }

    /// Atomically applies a forkchoice update ONLY IF [`Self::canonical_epoch`] still equals
    /// `expected_epoch` while holding `fcu_lock` and after draining in-flight background trie
    /// commits. Returns `Ok(Some(new_epoch))` if applied (or already at the requested head), or
    /// `Ok(None)` without mutating canonical state if a competing FCU already advanced the epoch
    /// or disconnected the batch's parent block.
    pub async fn forkchoice_update_if_epoch_matches(
        &self,
        expected_epoch: u64,
        new_canonical_blocks: Vec<(BlockNumber, BlockHash)>,
        head_number: BlockNumber,
        head_hash: BlockHash,
        safe: Option<BlockNumber>,
        finalized: Option<BlockNumber>,
    ) -> Result<Option<u64>, StoreError> {
        self.forkchoice_update_owned_blocking(
            Some(expected_epoch),
            new_canonical_blocks,
            head_number,
            head_hash,
            safe,
            finalized,
            || true,
            || (),
            |_, _| {},
        )
        .await
    }

    /// Like [`Self::forkchoice_update_if_epoch_matches`], but verifies `should_proceed()` under
    /// `fcu_lock` (e.g. shutdown cancellation), validates full parent linkage across the entire
    /// supplied chain, invokes `on_commit_start` inside the non-cancellable `spawn_blocking`
    /// critical section ONLY AFTER all checks pass, and invokes `on_committed(&mut guard, epoch)`
    /// immediately upon a durable [`ForkchoiceCommitOutcome::Committed`] write (before post-commit
    /// follow-up).
    #[allow(clippy::too_many_arguments)]
    pub async fn forkchoice_update_if_epoch_matches_with_hook<G, P, F, C>(
        &self,
        expected_epoch: u64,
        new_canonical_blocks: Vec<(BlockNumber, BlockHash)>,
        head_number: BlockNumber,
        head_hash: BlockHash,
        safe: Option<BlockNumber>,
        finalized: Option<BlockNumber>,
        should_proceed: P,
        on_commit_start: F,
        on_committed: C,
    ) -> Result<Option<u64>, StoreError>
    where
        G: Send + 'static,
        P: FnOnce() -> bool + Send + 'static,
        F: FnOnce() -> G + Send + 'static,
        C: FnOnce(&mut G, u64) + Send + 'static,
    {
        self.forkchoice_update_owned_blocking(
            Some(expected_epoch),
            new_canonical_blocks,
            head_number,
            head_hash,
            safe,
            finalized,
            should_proceed,
            on_commit_start,
            on_committed,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn forkchoice_update_owned_blocking<G, P, F, C>(
        &self,
        expected_epoch: Option<u64>,
        new_canonical_blocks: Vec<(BlockNumber, BlockHash)>,
        head_number: BlockNumber,
        head_hash: BlockHash,
        safe: Option<BlockNumber>,
        finalized: Option<BlockNumber>,
        should_proceed: P,
        on_commit_start: F,
        on_committed: C,
    ) -> Result<Option<u64>, StoreError>
    where
        G: Send + 'static,
        P: FnOnce() -> bool + Send + 'static,
        F: FnOnce() -> G + Send + 'static,
        C: FnOnce(&mut G, u64) + Send + 'static,
    {
        let fcu_guard = self.fcu_lock.clone().lock_owned().await;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let _fcu_guard = fcu_guard;
            if !should_proceed() {
                return Ok(None);
            }
            if let Some(expected) = expected_epoch {
                let current_epoch = store.canonical.epoch();
                if !expected.is_multiple_of(2) || current_epoch != expected {
                    return Ok(None);
                }
                // Verify directly against `CANONICAL_BLOCK_HASHES` and `HEADERS` that the ENTIRE
                // supplied batch (including `(head_number, head_hash)`) is an unbroken,
                // parent-linked chain anchored onto the committed canonical block below it.
                let mut chain: std::collections::BTreeMap<BlockNumber, BlockHash> =
                    std::collections::BTreeMap::new();
                for &(num, hash) in &new_canonical_blocks {
                    if let Some(prev) = chain.insert(num, hash)
                        && prev != hash
                    {
                        return Ok(None);
                    }
                }
                if let Some(prev) = chain.insert(head_number, head_hash)
                    && prev != head_hash
                {
                    return Ok(None);
                }
                let read = store.backend.begin_read()?;
                let mut expected_prev: Option<(BlockNumber, BlockHash)> = None;
                for (&num, &hash) in &chain {
                    let Some(hdr) = store.get_block_header_by_hash(hash)? else {
                        return Ok(None);
                    };
                    if hdr.number != num {
                        return Ok(None);
                    }
                    match expected_prev {
                        None => {
                            if num > 0
                                && read_canonical_hash_from_view(read.as_ref(), num - 1)?
                                    != Some(hdr.parent_hash)
                            {
                                return Ok(None);
                            }
                        }
                        Some((prev_num, prev_hash)) => {
                            if num != prev_num.saturating_add(1) || hdr.parent_hash != prev_hash {
                                return Ok(None);
                            }
                        }
                    }
                    expected_prev = Some((num, hash));
                }
                if expected_prev != Some((head_number, head_hash)) {
                    return Ok(None);
                }
            }
            let new_head = store
                .get_block_header_by_hash(head_hash)?
                .ok_or(StoreError::MissingLatestBlockNumber)?;
            // Run caller's pre-commit hook (e.g. mempool maintenance invalidation with restore
            // guard) inside this non-cancellable blocking section only after winning `fcu_lock`
            // and passing cancellation, epoch, and full chain-linkage checks.
            let mut hook_guard = on_commit_start();
            // Pause background trie commits and wait for any in-flight persist-worker commit to
            // finish BEFORE mutating canonical tables so no superseded branch can flush concurrently.
            let mut safe_commit_pause = Some(store.pause_safe_commit_root()?);
            store.wait_for_persist_barrier_blocking()?;
            let outcome = store.forkchoice_update_commit_durable_inner_sync(
                &new_canonical_blocks,
                head_number,
                head_hash,
                new_head,
                safe,
                finalized,
                None,
                None,
            )?;
            let committed_epoch = store.canonical.epoch();
            if matches!(outcome, ForkchoiceCommitOutcome::Committed) {
                on_committed(&mut hook_guard, committed_epoch);
            }
            store.forkchoice_update_post_commit_inner_sync(
                head_number,
                false,
                outcome,
                &mut safe_commit_pause,
            )?;
            Ok(Some(committed_epoch))
        })
        .await
        .map_err(|e| StoreError::Custom(format!("forkchoice_update task panicked: {e}")))?
    }

    /// Updates the dedicated safe-commit-root cell with the given state root,
    /// returning `true` if the cell changed (so callers can skip a redundant flush).
    ///
    /// Lock-free via [`ArcSwap`]. Crate-private: only `forkchoice_update` (post-canonicalization)
    /// may set it, preserving the invariant that the cell only ever holds a canonical state root.
    pub(crate) fn set_safe_commit_root(&self, root: H256) -> Result<bool, StoreError> {
        let prev = self.safe_commit_root.swap(Arc::new(root));
        Ok(*prev != root)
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
        let Some(header) = self.get_block_header_at(target, hash)? else {
            return Ok(None);
        };
        Ok(Some(header.state_root))
    }

    /// Obtain the pinned state trie for the given block.
    pub fn state_trie(&self, block_hash: BlockHash) -> Result<Option<Trie>, StoreError> {
        let Some(header) = self.get_block_header_by_hash(block_hash)? else {
            return Ok(None);
        };
        Ok(Some(self.open_state_trie(header.state_root)?))
    }

    /// Obtain the pinned storage trie for the given account on the given block.
    pub fn storage_trie(
        &self,
        block_hash: BlockHash,
        address: Address,
    ) -> Result<Option<Trie>, StoreError> {
        let Some(header) = self.get_block_header_by_hash(block_hash)? else {
            return Ok(None);
        };
        // Open one pinned `TrieReadContext` so account resolution and storage trie construction
        // observe the exact same RocksDB snapshot + trie-layer cache.
        let ctx = self.open_trie_read_context(header.state_root)?;
        let state_trie = ctx.open_state_trie()?;
        let hashed_address = hash_address_fixed(&address);
        let Some(encoded_account) = state_trie.get(hashed_address.as_bytes())? else {
            return Ok(None);
        };
        let account = AccountState::decode(&encoded_account)?;
        Ok(Some(
            ctx.open_storage_trie(hashed_address, account.storage_root)?,
        ))
    }

    pub async fn get_account_state(
        &self,
        block_number: BlockNumber,
        address: Address,
    ) -> Result<Option<AccountState>, StoreError> {
        let Some(block_hash) = self.get_canonical_block_hash(block_number).await? else {
            return Ok(None);
        };
        let Some(header) = self.get_block_header_by_hash(block_hash)? else {
            return Ok(None);
        };
        self.get_account_state_by_root(header.state_root, address)
    }

    pub fn get_account_state_by_root(
        &self,
        state_root: H256,
        address: Address,
    ) -> Result<Option<AccountState>, StoreError> {
        if state_root == EMPTY_TRIE_HASH {
            return Ok(None);
        }
        // Bind the layer cache, disk snapshot, flat-KV frontier, and completion marker atomically
        // so deep-reorg reconciliation cannot invalidate flat tables between checking completeness
        // and reading the account.
        let (read_view, cache, last_written, fkv_complete) =
            match self.try_bind_pinned_reads(state_root, true, &|| false)? {
                Some(PinnedReadBinding::Flat(view, _, _)) => (
                    view.disk,
                    view.trie_cache,
                    view.last_written,
                    view.fkv_complete,
                ),
                Some(PinnedReadBinding::EmptyRooted(cache, _, _)) => (
                    Arc::new(EmptyReadView) as Arc<dyn StorageReadView>,
                    cache,
                    Vec::new(),
                    false,
                ),
                None => {
                    return Err(StoreError::Custom(format!(
                        "state root {state_root:#x} is not reachable from current store state"
                    )));
                }
            };

        // Zero-allocation direct FlatKeyValue fast path when FKV generation is complete
        // in the bound snapshot and no deep-reorg overlay serves `state_root`.
        if fkv_complete && !cache.overlay_serves(state_root) {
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
            let mut decoded: Result<Option<AccountState>, StoreError> = Ok(None);
            let io_start = ethrex_common::utils::backend_read_metrics::is_active()
                .then(std::time::Instant::now);
            let mut io_elapsed = None;
            let _ = read_view.get_pinned_with(ACCOUNT_FLATKEYVALUE, &key, &mut |bytes| {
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

        let state_trie = self.open_state_trie_shared(state_root, read_view, cache, last_written)?;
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

        if addresses.is_empty() || state_root == EMPTY_TRIE_HASH {
            return Ok((vec![None; addresses.len()], BatchReadCounts::ZERO));
        }

        let FlatReadView {
            last_written,
            trie_cache,
            disk: read_view,
            ..
        } = self.bind_flat_reads(state_root)?;

        self.get_account_states_batch_with_view(
            state_root,
            addresses,
            measure_io,
            true,
            &last_written,
            &trie_cache,
            &read_view,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn get_account_states_batch_with_view(
        &self,
        state_root: H256,
        addresses: &[Address],
        measure_io: bool,
        flat_bound: bool,
        last_written: &[u8],
        trie_cache: &Arc<TrieLayerCache>,
        read_view: &Arc<dyn StorageReadView>,
    ) -> Result<
        (
            Vec<Option<AccountState>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        StoreError,
    > {
        use ethrex_common::utils::backend_read_metrics::BatchReadCounts;

        if addresses.is_empty() || state_root == EMPTY_TRIE_HASH {
            return Ok((vec![None; addresses.len()], BatchReadCounts::ZERO));
        }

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
        let fkv_cursor: &[u8] = last_written;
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
            if flat_bound && !overlay_active && fkv_cursor >= path.as_slice() {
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
            let decode_account = |bytes: &[u8]| {
                if bytes.is_empty() {
                    Ok(None)
                } else {
                    AccountState::decode(bytes)
                        .map(Some)
                        .map_err(StoreError::RLPDecode)
                }
            };
            let fkv_counts = sharded_flat_multi_get_into(
                read_view,
                ACCOUNT_FLATKEYVALUE,
                &leaf_paths,
                &fkv_indices,
                &mut results,
                measure_io,
                "account prefetch",
                decode_account,
            )?;
            read_counts = read_counts.merge(fkv_counts);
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
                Arc::clone(read_view),
                Arc::clone(trie_cache),
                last_written.to_vec(),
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
                    // Every chunk is joined and any panic payload disposed before any result is
                    // inspected, so an error in one cannot leave another's panic (or panicking
                    // payload destructor) to unwind out of the scope.
                    let walked: Vec<Result<_, StoreError>> = handles
                        .into_iter()
                        .map(|handle| {
                            let res = match handle {
                                Ok(handle) => handle.join(),
                                Err(walk) => {
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(walk))
                                }
                            };
                            match res {
                                Ok(inner) => inner,
                                Err(payload) => {
                                    dispose_panic_payload(payload);
                                    Err(StoreError::Custom(
                                        "account trie prefetch worker panicked".into(),
                                    ))
                                }
                            }
                        })
                        .collect();
                    let mut all = Vec::with_capacity(trie_indices.len());
                    let mut counts = BatchReadCounts::ZERO;
                    for walked in walked {
                        let (part, worker_counts) = walked?;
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
            ..
        } = self.bind_flat_reads(state_root)?;

        self.get_storage_values_batch_with_view(
            state_root,
            slots,
            measure_io,
            true,
            &last_written,
            &trie_cache,
            &read_view,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn get_storage_values_batch_with_view(
        &self,
        state_root: H256,
        slots: &[(H256, H256, H256)],
        measure_io: bool,
        flat_bound: bool,
        last_written: &[u8],
        trie_cache: &Arc<TrieLayerCache>,
        read_view: &Arc<dyn StorageReadView>,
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
        let fkv_cursor: &[u8] = last_written;
        for (i, path) in leaf_paths.iter().enumerate() {
            // A storage trie with the empty root holds no slot, whatever the flat tables still
            // hold for the account from before its storage was removed.
            if slots[i].1 == EMPTY_TRIE_HASH {
                continue;
            }
            if flat_bound && !overlay_active {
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
                if fkv_cursor >= path.as_slice() {
                    fkv_indices.push(i);
                    continue;
                }
            }
            trie_indices.push(i);
        }

        let mut read_counts = BatchReadCounts::ZERO;
        if !fkv_indices.is_empty() {
            // Sort the FKV batch by the prefixed (hashed-order) key so adjacent
            // slots land in the same 4KB RocksDB data blocks. This is the whole
            // point of the batch: it removes the random-order amplification of
            // issuing one point lookup per slot in execution order.
            fkv_indices.sort_unstable_by(|&a, &b| leaf_paths[a].cmp(&leaf_paths[b]));
            // Sharded parallel `multi_get_pinned_with`. Even when `rocksdb-io-uring` enables
            // per-SST `MultiRead`, a single `multi_get` without cross-SST `async_io`
            // coroutines (and all reads without `rocksdb-io-uring`) serializes across SST
            // files and levels, which on a cold NVMe is read-latency-bound. Splitting the
            // SORTED unique keys into contiguous shards read by the registered `shard-read`
            // threads keeps per-shard block sharing while issuing shards concurrently across
            // SSTs and decoding from RocksDB pinned slices. A batch of one shard runs directly
            // via `read_view.multi_get_pinned_with` without shard-pool handoff (using pinned
            // slices inline/point-read, or the RocksDB read pool on unregistered threads with
            // 3–16 distinct keys under `rocksdb-io-uring`), writing decoded `U256`s straight
            // into `results`. All shards share one read view (one snapshot) for consistency.
            let decode_slot = |bytes: &[u8]| {
                if bytes.is_empty() {
                    Ok(None)
                } else {
                    U256::decode(bytes).map(Some).map_err(StoreError::RLPDecode)
                }
            };
            let fkv_counts = sharded_flat_multi_get_into(
                read_view,
                STORAGE_FLATKEYVALUE,
                &leaf_paths,
                &fkv_indices,
                &mut results,
                measure_io,
                "storage prefetch",
                decode_slot,
            )?;
            read_counts = read_counts.merge(fkv_counts);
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
                    (read_view, trie_cache, last_written),
                    flat_bound,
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
                let view = (read_view, trie_cache, last_written);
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
                                            flat_bound,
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
                    // Every chunk is joined and any panic payload disposed before any result is
                    // inspected, so an error in one cannot leave another's panic (or panicking
                    // payload destructor) to unwind out of the scope.
                    let walked: Vec<Result<_, StoreError>> = handles
                        .into_iter()
                        .map(|handle| {
                            let res = match handle {
                                Ok(handle) => handle.join(),
                                Err(walk) => {
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(walk))
                                }
                            };
                            match res {
                                Ok(inner) => inner,
                                Err(payload) => {
                                    dispose_panic_payload(payload);
                                    Err(StoreError::Custom(
                                        "storage trie prefetch worker panicked".into(),
                                    ))
                                }
                            }
                        })
                        .collect();
                    let mut all = Vec::with_capacity(trie_indices.len());
                    let mut counts = BatchReadCounts::ZERO;
                    for walked in walked {
                        let (part, worker_counts) = walked?;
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
    /// band) is harmless: the merkleizer just cold-reads it. Callers may invoke
    /// this synchronously or dispatch it asynchronously via `warm-bg` overlapping
    /// execution and merkleization; because it targets trie-node CFs on the
    /// bounded speculative lane, it does not block foreground flat-KV admission.
    /// Returns the number of probed keys that hit a real stored node (warmed).
    /// On the warm/no-op path this still reports coverage; a near-zero hit count
    /// against a non-empty working set signals a key-encoding mismatch (the
    /// effectiveness test asserts on this).
    ///
    /// Prefixes shorter than `min_depth` nibbles (clamped to `MAX_PREFETCH_DEPTH`, currently 8)
    /// are not probed: callers warming many small batches skip the top levels, which every path
    /// shares and which stay cached.
    pub fn prefetch_trie_nodes(
        &self,
        storage_slots: &[(Address, H256)],
        accounts: &[Address],
        min_depth: usize,
    ) -> Result<usize, StoreError> {
        self.prefetch_trie_nodes_until(storage_slots, accounts, min_depth, None)
    }

    /// Like [`Self::prefetch_trie_nodes`], stopping early and skipping unstarted speculative
    /// shards once `cancel` becomes `true` so expired sweeps release background warming and
    /// shard-read slots promptly.
    pub fn prefetch_trie_nodes_until(
        &self,
        storage_slots: &[(Address, H256)],
        accounts: &[Address],
        min_depth: usize,
        cancel: Option<&Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<usize, StoreError> {
        const MAX_PREFETCH_DEPTH: usize = 8;
        let clamped_min = min_depth.min(MAX_PREFETCH_DEPTH);
        self.prefetch_trie_nodes_with_depth_ranges(
            storage_slots,
            accounts,
            clamped_min..=MAX_PREFETCH_DEPTH,
            clamped_min..=MAX_PREFETCH_DEPTH,
            cancel,
        )
    }

    /// Returns `true` iff the underlying storage backend has a disk/block read cache that benefits
    /// from speculative trie-path prefetching (true for RocksDB, false for `InMemoryBackend`).
    pub fn has_read_cache(&self) -> bool {
        self.backend.has_read_cache()
    }

    /// Like [`Self::prefetch_trie_nodes_until`], allowing distinct inclusive depth ranges for
    /// per-contract storage tries and the global account state trie. Ranges are intersected with
    /// `0..=8`; empty or out-of-range inputs (e.g. `9..=8`) are preserved as empty no-ops.
    pub fn prefetch_trie_nodes_with_depth_ranges(
        &self,
        storage_slots: &[(Address, H256)],
        accounts: &[Address],
        storage_depths: std::ops::RangeInclusive<usize>,
        account_depths: std::ops::RangeInclusive<usize>,
        cancel: Option<&Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<usize, StoreError> {
        self.prefetch_trie_nodes_with_depth_ranges_checked(
            storage_slots,
            accounts,
            storage_depths,
            account_depths,
            cancel,
            None,
        )
        .map(|outcome| outcome.hits)
    }

    /// Like [`Self::prefetch_trie_nodes_with_depth_ranges`], also enforcing an optional wall-clock
    /// `deadline` inside shard admission, queue purging, and shard start checks, and returning
    /// [`TrieWarmOutcome`] so callers can distinguish absent nodes (`completed == true`) from
    /// failed, panicked, cancelled, or expired lookups (`completed == false`).
    pub fn prefetch_trie_nodes_with_depth_ranges_checked(
        &self,
        storage_slots: &[(Address, H256)],
        accounts: &[Address],
        storage_depths: std::ops::RangeInclusive<usize>,
        account_depths: std::ops::RangeInclusive<usize>,
        cancel: Option<&Arc<std::sync::atomic::AtomicBool>>,
        deadline: Option<std::time::Instant>,
    ) -> Result<TrieWarmOutcome, StoreError> {
        let expiry = SpeculativeExpiry::from_parts(cancel, deadline);
        if expiry.is_expired() {
            return Ok(TrieWarmOutcome {
                hits: 0,
                completed: false,
            });
        }
        // Probe band ceiling: 8 nibbles covers tries up to ~16^8 entries near-fully; any deeper
        // node is simply cold-read by the walk, so under-covering only loses a little warming,
        // never correctness.
        const MAX_PREFETCH_DEPTH: usize = 8;

        let intersect = |range: std::ops::RangeInclusive<usize>| -> Option<(usize, usize)> {
            if range.is_empty() {
                return None;
            }
            let start = *range.start();
            let end = (*range.end()).min(MAX_PREFETCH_DEPTH);
            (start <= end).then_some((start, end))
        };

        // Bound per-pass prefix expansion and sorting so even an uncapped caller cannot allocate
        // or sort an unbounded prefix vector before submitting its first bounded shard, while
        // standard per-block capped flushes (`<= 2048` slots / `<= 1024` accounts) execute in a
        // single sorted, deduplicated pass.
        const MAX_EXPAND_SLOTS: usize = 2_048;
        const MAX_EXPAND_ACCOUNTS: usize = 1_024;

        let mut total_hits = 0usize;
        let mut all_completed = true;

        // STORAGE_TRIE_NODES: prefixes of apply_prefix(hashed_addr, hashed_slot).
        let storage_range = intersect(storage_depths);
        if let Some((storage_min, storage_max)) = storage_range {
            let storage_span = storage_max - storage_min + 1;
            for slot_chunk in storage_slots.chunks(MAX_EXPAND_SLOTS) {
                if expiry.is_expired() {
                    return Ok(TrieWarmOutcome {
                        hits: total_hits,
                        completed: false,
                    });
                }
                let mut storage_keys: Vec<Vec<u8>> =
                    Vec::with_capacity(slot_chunk.len().saturating_mul(storage_span));
                let mut last_addr: Option<(Address, H256)> = None;
                for (i, (address, slot)) in slot_chunk.iter().enumerate() {
                    if i.is_multiple_of(32) && expiry.is_expired() {
                        return Ok(TrieWarmOutcome {
                            hits: total_hits,
                            completed: false,
                        });
                    }
                    let hashed_address = match last_addr {
                        Some((prev, hashed)) if prev == *address => hashed,
                        _ => {
                            let hashed = hash_address_fixed(address);
                            last_addr = Some((*address, hashed));
                            hashed
                        }
                    };
                    let hashed_slot = hash_key_fixed(slot);
                    let slot_nibbles = Nibbles::from_bytes(&hashed_slot);
                    let max_d = storage_max.min(slot_nibbles.len());
                    if storage_min <= max_d {
                        for d in storage_min..=max_d {
                            let prefix =
                                apply_prefix(Some(hashed_address), slot_nibbles.slice(0, d));
                            storage_keys.push(prefix.into_vec());
                        }
                    }
                }
                let out = self.warm_trie_node_keys_with_expiry(
                    STORAGE_TRIE_NODES,
                    storage_keys,
                    &expiry,
                )?;
                total_hits += out.hits;
                all_completed &= out.completed;
                if expiry.is_expired() {
                    return Ok(TrieWarmOutcome {
                        hits: total_hits,
                        completed: false,
                    });
                }
            }
        }

        // ACCOUNT_TRIE_NODES: prefixes of the hashed address (no account prefix).
        let account_range = intersect(account_depths);
        if let Some((account_min, account_max)) = account_range {
            let account_span = account_max - account_min + 1;
            for acct_chunk in accounts.chunks(MAX_EXPAND_ACCOUNTS) {
                if expiry.is_expired() {
                    return Ok(TrieWarmOutcome {
                        hits: total_hits,
                        completed: false,
                    });
                }
                let mut account_keys: Vec<Vec<u8>> =
                    Vec::with_capacity(acct_chunk.len().saturating_mul(account_span));
                for (i, address) in acct_chunk.iter().enumerate() {
                    if i.is_multiple_of(32) && expiry.is_expired() {
                        return Ok(TrieWarmOutcome {
                            hits: total_hits,
                            completed: false,
                        });
                    }
                    let hashed_address = hash_address_fixed(address);
                    let addr_nibbles = Nibbles::from_bytes(hashed_address.as_bytes());
                    let max_d = account_max.min(addr_nibbles.len());
                    if account_min <= max_d {
                        for d in account_min..=max_d {
                            account_keys.push(addr_nibbles.slice(0, d).into_vec());
                        }
                    }
                }
                let out = self.warm_trie_node_keys_with_expiry(
                    ACCOUNT_TRIE_NODES,
                    account_keys,
                    &expiry,
                )?;
                total_hits += out.hits;
                all_completed &= out.completed;
                if expiry.is_expired() {
                    return Ok(TrieWarmOutcome {
                        hits: total_hits,
                        completed: false,
                    });
                }
            }
        }

        Ok(TrieWarmOutcome {
            hits: total_hits,
            completed: all_completed && !expiry.is_expired(),
        })
    }

    /// Sorted, sharded, high-queue-depth `multi_get` over `keys` in `table`,
    /// discarding results. Sorting makes adjacent keys share RocksDB data blocks;
    /// sharding into fixed `KEYS_PER_SHARD` (256) slices bounded by `max_in_flight`
    /// keeps each speculative `MultiGet` bounded and promptly cancellable. Dedups
    /// first so shared shallow prefixes are read once.
    ///
    /// Runs on the speculative lane of the shared Condvar-parked `shard-read` threads (which
    /// already register for RocksDB batched reads) instead of spawning a separate spinning Rayon
    /// pool. When no shard-read threads can be started, falls back to point reads on this thread.
    #[cfg(all(test, feature = "rocksdb"))]
    fn warm_trie_node_keys(
        &self,
        table: &'static str,
        keys: Vec<Vec<u8>>,
    ) -> Result<usize, StoreError> {
        self.warm_trie_node_keys_with_expiry(table, keys, &SpeculativeExpiry::default())
            .map(|out| out.hits)
    }

    fn warm_trie_node_keys_with_expiry(
        &self,
        table: &'static str,
        mut keys: Vec<Vec<u8>>,
        expiry: &SpeculativeExpiry,
    ) -> Result<TrieWarmOutcome, StoreError> {
        if expiry.is_expired() {
            return Ok(TrieWarmOutcome {
                hits: 0,
                completed: false,
            });
        }
        if keys.is_empty() {
            return Ok(TrieWarmOutcome {
                hits: 0,
                completed: true,
            });
        }
        keys.sort_unstable();
        keys.dedup();
        if expiry.is_expired() {
            return Ok(TrieWarmOutcome {
                hits: 0,
                completed: false,
            });
        }

        let Some(read_view_res) = catch_shard_unwind(|| self.backend.begin_read()) else {
            return Ok(TrieWarmOutcome {
                hits: 0,
                completed: false,
            });
        };
        let read_view = read_view_res?;
        if expiry.is_expired() {
            return Ok(TrieWarmOutcome {
                hits: 0,
                completed: false,
            });
        }
        #[cfg(test)]
        let unavailable = TRIE_WARM_POOL_UNAVAILABLE.get() || SHARD_READ_THREADS_UNAVAILABLE.get();
        #[cfg(not(test))]
        let unavailable = false;
        let queue = (!unavailable).then(shard_queue).flatten();
        let Some(queue) = queue else {
            // Skip synchronous point-read fallback when a cancellation flag or deadline is
            // attached so a stalled backend read cannot hold the caller past its deadline.
            if expiry.has_expiry() {
                return Ok(TrieWarmOutcome {
                    hits: 0,
                    completed: false,
                });
            }
            // Point reads create no `io_uring` ring on whatever thread runs this; contain panics
            // identically to shard workers so a failing fallback returns an incomplete chunk.
            let rv = read_view.as_ref();
            let mut hits = 0usize;
            let mut all_ok = true;
            for key in &keys {
                if expiry.is_expired() {
                    return Ok(TrieWarmOutcome {
                        hits,
                        completed: false,
                    });
                }
                match catch_shard_unwind(|| rv.get(table, key)) {
                    Some(Ok(Some(_))) => hits += 1,
                    Some(Ok(None)) => {}
                    Some(Err(_)) | None => all_ok = false,
                }
            }
            return Ok(TrieWarmOutcome {
                hits,
                completed: all_ok && !expiry.is_expired(),
            });
        };

        let started_threads = queue.started_threads().max(1);
        let max_in_flight = speculative_worker_limit(started_threads).max(1);
        // Fixed-size 256-key sorted shards so large seeded or BAL flushes never issue oversized
        // `MultiGet`s that pin speculative workers past cancellation/deadline boundaries;
        // `max_in_flight` bounds concurrent worker occupancy.
        let total_keys = keys.len();
        let num_shards = total_keys.div_ceil(KEYS_PER_SHARD);
        let keys_arc = Arc::new(keys);
        let outputs =
            run_shards_in_lane_with_expiry(num_shards, max_in_flight, false, true, expiry, |i| {
                let start = i * KEYS_PER_SHARD;
                let end = (start + KEYS_PER_SHARD).min(total_keys);
                let keys_ref = Arc::clone(&keys_arc);
                let rv = Arc::clone(&read_view);
                let shard_expiry = expiry.clone();
                Box::new(move || -> Option<(usize, bool)> {
                    if shard_expiry.is_expired() {
                        return None;
                    }
                    let refs: Vec<&[u8]> = keys_ref[start..end].iter().map(Vec::as_slice).collect();
                    // Warm-only: keep cache population without copying pinned slices, poll expiry
                    // between point reads, and report error status so callers distinguish absent
                    // nodes from failed or aborted reads.
                    Some(rv.warm_multi_get_until(table, &refs, &|| shard_expiry.is_expired()))
                })
            });
        let mut hits = 0usize;
        let mut all_completed = outputs.len() == num_shards;
        for out in outputs {
            match out {
                Some(Some((shard_hits, true))) => hits += shard_hits,
                Some(Some((shard_hits, false))) => {
                    hits += shard_hits;
                    all_completed = false;
                }
                _ => all_completed = false,
            }
        }
        Ok(TrieWarmOutcome {
            hits,
            completed: all_completed && !expiry.is_expired(),
        })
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
        self.get_account_proof_sync(state_root, address, storage_keys)
    }

    /// [`Self::get_account_proof`] on the calling thread. Every trie node it walks may be
    /// a database read, so call it off the async executor.
    pub fn get_account_proof_sync(
        &self,
        state_root: H256,
        address: Address,
        storage_keys: &[H256],
    ) -> Result<Option<AccountProof>, StoreError> {
        let trie_ctx = self.open_trie_read_context(state_root)?;
        let state_trie = trie_ctx.open_state_trie()?;
        let address_path = hash_address_fixed(&address);
        let proof = state_trie.get_proof(address_path.as_bytes())?;
        let account_opt = state_trie
            .get(address_path.as_bytes())?
            .map(|encoded_state| AccountState::decode(&encoded_state))
            .transpose()?;

        let mut storage_proof = Vec::with_capacity(storage_keys.len());

        if let Some(account) = &account_opt {
            let storage_trie = trie_ctx.open_storage_trie(address_path, account.storage_root)?;

            for key in storage_keys {
                let hashed_key = hash_key(key);
                let proof = storage_trie.get_proof(&hashed_key)?;
                let value = storage_trie
                    .get(&hashed_key)?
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
        let Some(account_rlp) = state_trie.get(hashed_address.as_bytes())? else {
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
        let trie_ctx = self.open_trie_read_context(state_root)?;
        let state_trie = trie_ctx.open_state_trie()?;
        let Some(account_rlp) = state_trie.get(hashed_address.as_bytes())? else {
            return Ok(None);
        };
        let storage_root = AccountState::decode(&account_rlp)?.storage_root;
        let storage_trie = trie_ctx.open_storage_trie(hashed_address, storage_root)?;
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
        let trie_ctx = self.open_trie_read_context(state_root)?;
        let state_trie = trie_ctx.open_state_trie()?;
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
            trie_ctx.open_storage_trie(hashed_address, account_state.storage_root)?;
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

    /// Obtain a snapshot-pinned state trie for the given reachable state root (or
    /// `EMPTY_TRIE_HASH`).
    pub fn open_state_trie(&self, state_root: H256) -> Result<Trie, StoreError> {
        self.open_trie_read_context(state_root)?.open_state_trie()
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

    /// Obtain a snapshot-pinned storage trie for the given account hash, state root, and storage
    /// root.
    pub fn open_storage_trie(
        &self,
        account_hash: H256,
        state_root: H256,
        storage_root: H256,
    ) -> Result<Trie, StoreError> {
        self.open_trie_read_context(state_root)?
            .open_storage_trie(account_hash, storage_root)
    }

    /// Lock-free commit generation counter for trie-layer disk flushes: even when no commit is
    /// in progress, odd while a commit is writing to disk, monotonically incremented on every
    /// commit start and completion.
    pub fn trie_commit_generation(&self) -> u64 {
        self.trie_commits.generation()
    }

    /// Acquire shared read resources for opening multiple state and storage tries at
    /// `state_root` (e.g. a merkleization worker opening one state trie and many storage tries).
    ///
    /// Pairs a pinned backend snapshot, the layer cache, and the flat-KV frontier consistently
    /// against `state_root` (retrying across overlapping commits):
    /// - When `state_root` reaches the pinned disk root (or is served by a deep-reorg overlay),
    ///   disk and flat-KV reads are enabled against that pinned snapshot.
    /// - When `state_root` is `EMPTY_TRIE_HASH` or an in-memory layer chain terminating at
    ///   `EMPTY_TRIE_HASH` (even when disk holds a different non-empty root), reads are served
    ///   exclusively from the in-memory layers with an empty disk view and empty flat-KV frontier
    ///   so unrelated disk nodes or flat-KV rows can never leak into the branch.
    pub fn open_trie_read_context(&self, state_root: H256) -> Result<TrieReadContext, StoreError> {
        self.pending_trie_roots.wait_until_ready(state_root)?;
        let mut attempts = 0u32;
        loop {
            let start = self.trie_commits.marker();
            let start_overlay_gen = self.overlay_generation.load(Ordering::Acquire);
            let trie_cache = self
                .trie_cache
                .read()
                .map_err(|_| StoreError::LockError)?
                .clone();
            let disk = self.backend.begin_snapshot_read()?;
            let consistent = start.binds_one_state(self.trie_commits.marker(), |committing| {
                trie_cache.chain_passes_through(state_root, committing)
            }) && self.overlay_generation.load(Ordering::Acquire)
                == start_overlay_gen;
            #[cfg(test)]
            let consistent = consistent || FLAT_READ_CHECKS_OFF.get();
            if !consistent {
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
            if reaches_disk {
                let last_written = if state_root == EMPTY_TRIE_HASH {
                    Vec::new()
                } else {
                    let raw = disk
                        .get(MISC_VALUES, "last_written".as_bytes())?
                        .unwrap_or_default();
                    if raw == [0xff] { vec![0xff; 64] } else { raw }
                };
                return Ok(TrieReadContext {
                    store: self.clone(),
                    state_root,
                    read_view: disk,
                    cache: trie_cache,
                    last_written,
                    commit_generation: start.generation,
                    overlay_generation: start_overlay_gen,
                    reaches_disk: true,
                });
            }
            if state_root == EMPTY_TRIE_HASH
                || trie_cache.chain_passes_through(state_root, EMPTY_TRIE_HASH)
            {
                return Ok(TrieReadContext {
                    store: self.clone(),
                    state_root,
                    read_view: Arc::new(EmptyReadView),
                    cache: trie_cache,
                    last_written: Vec::new(),
                    commit_generation: start.generation,
                    overlay_generation: start_overlay_gen,
                    reaches_disk: false,
                });
            }
            return Err(StoreError::Custom(format!(
                "cannot read state {state_root:#x}: the disk holds state {disk_root:#x}, \
                 which its layers do not lead to"
            )));
        }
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
    ///
    /// The states of the head and of the heads just before it are pinned once each and
    /// shared: a view of one of those state roots reuses the database snapshot taken for
    /// it, and the accounts and slots read through it, for [`HEAD_STATE_MAX_AGE`] at most,
    /// and while it stays among the last [`RECENT_PINNED_STATES`] heads' states. A view of
    /// any other root is opened for the caller alone.
    pub fn state_view(&self, state_root: H256) -> Result<Option<StateView>, StoreError> {
        self.open_state_view(state_root, true)
    }

    /// [`Self::state_view`] when the view it would open is shared: `None` for a root that
    /// is not one of the recent heads', or whose state another caller is pinning at this
    /// moment, as well as for a state the node does not hold. Never opens a view for the
    /// caller alone.
    pub fn shared_state_view(&self, state_root: H256) -> Result<Option<StateView>, StoreError> {
        self.open_state_view(state_root, false)
    }

    /// Returns whether `state_root` is currently reachable for pinned reads using the exact
    /// same snapshot binding as [`Self::unshared_state_view`] / [`Self::pin_state`].
    ///
    /// Unlike [`Self::is_state_in_layer_cache`], this rejects detached layers whose ancestor was
    /// pruned by a commit and never mixes live reads across concurrent disk commits.
    pub fn can_pin_state(&self, state_root: H256) -> Result<bool, StoreError> {
        Ok(self.pin_state_inner(state_root, true, &|| false)?.is_some())
    }

    /// Opens a caller-private pinned [`StateView`] for `block_hash` (at `block_number`, claiming
    /// `state_root`) ONLY if:
    /// 1. `state_root` is currently pinnable AND backed by the on-disk state or active deep-reorg
    ///    overlay (rejecting `EmptyRooted` branches over an unrelated non-empty disk state, which
    ///    cannot safely be committed or promoted without an overlay), AND
    /// 2. `block_hash` was fully validated at `(block_number, state_root)` — either explicitly
    ///    recorded in `TrieLayerCache::validated_blocks`, or on the canonical chain with a stored
    ///    header matching `(block_number, state_root)`.
    pub fn unshared_validated_state_view(
        &self,
        block_hash: BlockHash,
        block_number: BlockNumber,
        state_root: H256,
    ) -> Result<Option<StateView>, StoreError> {
        self.unshared_validated_state_view_inner(block_hash, block_number, None, state_root, None)
    }

    fn unshared_validated_state_view_inner(
        &self,
        block_hash: BlockHash,
        block_number: BlockNumber,
        expected_parent_state_root: Option<H256>,
        state_root: H256,
        timeout: Option<std::time::Duration>,
    ) -> Result<Option<StateView>, StoreError> {
        let deadline = timeout.map(|d| std::time::Instant::now() + d);
        let is_cancelled = || deadline.is_some_and(|dl| std::time::Instant::now() >= dl);
        let Some(pinned) = self.pin_state_inner(state_root, true, &is_cancelled)? else {
            return Ok(None);
        };
        // Reject empty-rooted branches sitting above an unrelated non-empty disk state: promoting
        // or committing such a branch without an overlay would leave old-chain flat rows on disk.
        // An active overlay whose `serves_root()` is `EMPTY_TRIE_HASH` legitimately backs the
        // empty pivot even while physical disk still holds the old chain's non-empty root.
        let reaches_disk = pinned.flat_bound
            || (pinned.state_root == EMPTY_TRIE_HASH
                && (disk_state_root(pinned.read_view.as_ref())? == EMPTY_TRIE_HASH
                    || pinned
                        .cache
                        .overlay()
                        .is_some_and(|ov| ov.serves_root() == EMPTY_TRIE_HASH)));
        if !reaches_disk {
            return Ok(None);
        }
        // When checking a specific branch transition (`expected_parent_state_root`), ensure that
        // if `state_root` is currently held as an in-memory layer, the cache retains a matching
        // transition layer for `(expected_parent_state_root -> state_root)` so converging branches
        // cannot commit another branch's parent chain into canonical history.
        if let Some(parent_root) = expected_parent_state_root
            && !pinned.cache.has_matching_transition_if_layered(
                parent_root,
                state_root,
                block_number,
            )
        {
            return Ok(None);
        }
        if pinned
            .cache
            .has_validated_block(block_hash, block_number, state_root)
        {
            return Ok(Some(StateView {
                store: self.clone(),
                pinned: Arc::new(pinned),
            }));
        }
        // Check committed canonical membership directly from `pinned.read_view` (one DB snapshot)
        // so an optimistic in-memory `latest_block_header` whose FCU transaction has not yet
        // committed cannot certify a tentative head.
        let committed_latest = pinned
            .read_view
            .get(
                CHAIN_DATA,
                &chain_data_key(ChainDataIndex::LatestBlockNumber),
            )?
            .map(decode_block_number)
            .transpose()?;
        let is_canonical = committed_latest.is_some_and(|latest| block_number <= latest)
            && read_canonical_hash_from_view(pinned.read_view.as_ref(), block_number)?
                == Some(block_hash)
            && read_header_from_view(pinned.read_view.as_ref(), block_hash)?
                .or(self.get_block_header_by_hash(block_hash)?)
                .is_some_and(|hdr| hdr.number == block_number && hdr.state_root == state_root);
        if is_canonical {
            return Ok(Some(StateView {
                store: self.clone(),
                pinned: Arc::new(pinned),
            }));
        }
        Ok(None)
    }

    /// Returns whether `block_hash` (at `block_number`, claiming `state_root`) was fully
    /// validated AND its state is currently pinnable from this store.
    pub fn is_block_validated_and_pinnable(
        &self,
        block_hash: BlockHash,
        block_number: BlockNumber,
        state_root: H256,
    ) -> Result<bool, StoreError> {
        Ok(self
            .unshared_validated_state_view(block_hash, block_number, state_root)?
            .is_some())
    }

    /// Like [`Self::is_block_validated_and_pinnable`], also verifying any in-memory layer for
    /// `state_root` matches `expected_parent_state_root` and bounding pending-root waits to
    /// `timeout`.
    pub fn is_block_validated_and_pinnable_for_transition(
        &self,
        block_hash: BlockHash,
        block_number: BlockNumber,
        expected_parent_state_root: Option<H256>,
        state_root: H256,
        timeout: Option<std::time::Duration>,
    ) -> Result<bool, StoreError> {
        Ok(self
            .unshared_validated_state_view_inner(
                block_hash,
                block_number,
                expected_parent_state_root,
                state_root,
                timeout,
            )?
            .is_some())
    }

    /// Waits until `state_root` is no longer in-flight in `pending_trie_roots`, polling
    /// `is_cancelled` periodically so speculative callers (e.g. mempool prewarming) can abort
    /// without blocking indefinitely on a stalled persist worker.
    ///
    /// Returns `Ok(true)` once ready, or `Ok(false)` if cancelled while waiting.
    pub fn wait_for_state_root_ready_cancellable(
        &self,
        state_root: H256,
        is_cancelled: impl Fn() -> bool,
    ) -> Result<bool, StoreError> {
        self.pending_trie_roots
            .wait_until_ready_cancellable(state_root, is_cancelled)
    }

    /// Opens a caller-private pinned [`StateView`] without sharing or installing it in
    /// `latest_block_header`'s recent-state table (avoiding `HeadStateReads` lock overhead
    /// for block execution and prewarming, which keep their own caches).
    pub fn unshared_state_view(&self, state_root: H256) -> Result<Option<StateView>, StoreError> {
        let Some(pinned) = self.pin_state_inner(state_root, true, &|| false)? else {
            return Ok(None);
        };
        Ok(Some(StateView {
            store: self.clone(),
            pinned: Arc::new(pinned),
        }))
    }

    /// Like [`Self::unshared_state_view`], but returns `Ok(None)` immediately instead of
    /// blocking if `state_root` is currently pending in `pending_trie_roots`.
    pub fn unshared_state_view_if_ready(
        &self,
        state_root: H256,
    ) -> Result<Option<StateView>, StoreError> {
        self.unshared_state_view_if_ready_cancellable(state_root, || false)
    }

    /// Like [`Self::unshared_state_view_if_ready`], also polling `is_cancelled` if a concurrent
    /// commit overlaps snapshot binding so speculative callers abort promptly.
    pub fn unshared_state_view_if_ready_cancellable(
        &self,
        state_root: H256,
        is_cancelled: impl Fn() -> bool,
    ) -> Result<Option<StateView>, StoreError> {
        let Some(pinned) = self.pin_state_inner(state_root, false, &is_cancelled)? else {
            return Ok(None);
        };
        Ok(Some(StateView {
            store: self.clone(),
            pinned: Arc::new(pinned),
        }))
    }

    fn open_state_view(
        &self,
        state_root: H256,
        or_unshared: bool,
    ) -> Result<Option<StateView>, StoreError> {
        let head = &self.latest_block_header;
        if let Some(pinned) = head.pinned_state(state_root) {
            return Ok(Some(StateView {
                store: self.clone(),
                pinned,
            }));
        }
        // One caller at a time pins a recent head's state, and only where a runtime can
        // expire the pin; the others meanwhile read through a view of their own, as every
        // caller did before.
        let runtime = tokio::runtime::Handle::try_current().ok();
        let refresh = match &runtime {
            Some(_) if head.is_recent_state_root(state_root) => head.try_begin_refresh(),
            _ => None,
        };
        if refresh.is_some()
            && let Some(pinned) = head.pinned_state(state_root)
        {
            return Ok(Some(StateView {
                store: self.clone(),
                pinned,
            }));
        }
        if refresh.is_none() && !or_unshared {
            return Ok(None);
        }
        let Some(mut pinned) = self.pin_state(state_root)? else {
            return Ok(None);
        };
        let pinned = match (refresh, runtime) {
            (Some(_refresh), Some(runtime)) => {
                pinned.reads = Some(if head.state_root() == state_root {
                    HeadStateReads::default()
                } else {
                    HeadStateReads::recent()
                });
                let pinned = Arc::new(pinned);
                head.install_pinned_state(&pinned, &runtime);
                pinned
            }
            _ => Arc::new(pinned),
        };
        Ok(Some(StateView {
            store: self.clone(),
            pinned,
        }))
    }

    /// The database snapshot and trie layers that read `state_root`, or `None` when the
    /// node does not hold that state.
    fn pin_state(&self, state_root: H256) -> Result<Option<PinnedState>, StoreError> {
        self.pin_state_inner(state_root, true, &|| false)
    }

    fn pin_state_inner(
        &self,
        state_root: H256,
        wait_if_pending: bool,
        is_cancelled: &impl Fn() -> bool,
    ) -> Result<Option<PinnedState>, StoreError> {
        if is_cancelled() {
            return Ok(None);
        }
        if !wait_if_pending && self.pending_trie_roots.is_pending(state_root)? {
            return Ok(None);
        }
        // The empty state holds no accounts or slots; never consult the flat-KV tables or
        // disk layers for it (disk may hold a newer, non-empty state). Still bind `cache`,
        // `read_view`, `commit_generation`, and `reorg_generation` together with a consistency
        // retry so callers validating disk base + reorg generation see one coherent instant.
        if state_root == EMPTY_TRIE_HASH {
            if wait_if_pending
                && !self
                    .pending_trie_roots
                    .wait_until_ready_cancellable(state_root, is_cancelled)?
            {
                return Ok(None);
            }
            let mut attempts = 0u32;
            let (read_view, cache, commit_generation, reorg_generation, overlay_generation) = loop {
                if is_cancelled() {
                    return Ok(None);
                }
                let start_commit_gen = self.trie_commits.generation();
                let start_overlay_gen = self.overlay_generation.load(Ordering::Acquire);
                let cache = self
                    .trie_cache
                    .read()
                    .map_err(|_| StoreError::LockError)?
                    .clone();
                let reorg_generation = cache.reorg_generation();
                let read_view = self.backend.begin_snapshot_read()?;
                if start_commit_gen.is_multiple_of(2)
                    && self.trie_commits.generation() == start_commit_gen
                    && self.overlay_generation.load(Ordering::Acquire) == start_overlay_gen
                {
                    break (
                        read_view,
                        cache,
                        start_commit_gen,
                        reorg_generation,
                        start_overlay_gen,
                    );
                }
                attempts += 1;
                if attempts <= 3 {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(std::time::Duration::from_micros(100));
                }
            };
            let last_written = Vec::new();
            let state_trie = self.open_state_trie_shared(
                state_root,
                read_view.clone(),
                cache.clone(),
                last_written.clone(),
            )?;
            return Ok(Some(PinnedState {
                id: NEXT_PINNED_STATE_ID.fetch_add(1, Ordering::Relaxed),
                state_root,
                read_view,
                cache,
                last_written,
                commit_generation,
                reorg_generation,
                overlay_generation,
                flat_bound: false,
                fkv_complete: false,
                state_trie,
                reads: None,
            }));
        }
        // Require a compatible `(disk, trie_cache, last_written, fkv_complete)` binding whose
        // flat-KV frontier and completeness are read directly from the bound `disk` snapshot so
        // reconciliation invalidating `last_written` can never leave a pin with stale `fkv_complete`.
        let (
            last_written,
            cache,
            read_view,
            commit_generation,
            overlay_generation,
            flat_bound,
            fkv_complete,
        ) = match self.try_bind_pinned_reads(state_root, wait_if_pending, is_cancelled)? {
            Some(PinnedReadBinding::Flat(
                FlatReadView {
                    last_written,
                    fkv_complete,
                    trie_cache,
                    disk,
                },
                commit_generation,
                overlay_generation,
            )) => (
                last_written,
                trie_cache,
                disk,
                commit_generation,
                overlay_generation,
                true,
                fkv_complete,
            ),
            Some(PinnedReadBinding::EmptyRooted(
                trie_cache,
                commit_generation,
                overlay_generation,
            )) => (
                Vec::new(),
                trie_cache,
                Arc::new(EmptyReadView) as Arc<dyn StorageReadView>,
                commit_generation,
                overlay_generation,
                false,
                false,
            ),
            None => return Ok(None),
        };
        let state_trie = self.open_state_trie_shared(
            state_root,
            read_view.clone(),
            cache.clone(),
            last_written.clone(),
        )?;
        if !trie_holds_root(&state_trie, state_root)? {
            return Ok(None);
        }
        let reorg_generation = cache.reorg_generation();
        Ok(Some(PinnedState {
            id: NEXT_PINNED_STATE_ID.fetch_add(1, Ordering::Relaxed),
            state_root,
            read_view,
            cache,
            last_written,
            commit_generation,
            reorg_generation,
            overlay_generation,
            flat_bound,
            fkv_complete: flat_bound && fkv_complete,
            state_trie,
            reads: None,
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
    /// Like [`Self::install_overlay_for_reorg`], taking an owned `expected_hashes` map and
    /// bounding the lock/enqueue wait to `enqueue_timeout`. Returns `Ok(false)` if the persist
    /// worker could not accept the command before `enqueue_timeout` (zero side effects), or
    /// `Ok(true)` once the overlay has been installed on the persist worker.
    pub fn install_overlay_for_reorg_owned(
        &self,
        from_block: BlockNumber,
        to_block: BlockNumber,
        expected_hashes: HashMap<BlockNumber, H256>,
        enqueue_timeout: std::time::Duration,
    ) -> Result<bool, StoreError> {
        let deadline = std::time::Instant::now() + enqueue_timeout;
        let (ack_tx, ack_rx) = sync_channel::<Result<(), StoreError>>(1);
        let mut msg = Some(PersistMessage::InstallOverlay {
            from_block,
            to_block,
            expected_hashes,
            reconciliation_armed: false,
            ack: ack_tx,
        });
        // Hold `persist_order_lock` across send + ack so every earlier queued commit/block drains
        // on the persist worker before overlay construction, no concurrent `apply_updates` can
        // stage or enqueue under the old `reorg_generation`, and the persist worker remains
        // the sole mutator of `trie_cache`.
        let _guard = loop {
            if std::time::Instant::now() >= deadline {
                return Ok(false);
            }
            match self.persist_order_lock.try_lock() {
                Ok(guard) => {
                    let tx_guard = self.persist_tx.load();
                    let Some(tx) = tx_guard.as_ref() else {
                        return Err(StoreError::Custom(
                            "install_overlay_for_reorg: persist worker is shut down".to_string(),
                        ));
                    };
                    let pending = msg.take().expect("install overlay message present");
                    match tx.try_send(pending) {
                        Ok(()) => break guard,
                        Err(std::sync::mpsc::TrySendError::Full(returned)) => {
                            msg = Some(returned);
                        }
                        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                            return Err(StoreError::Custom(
                                "install_overlay_for_reorg: persist worker disconnected"
                                    .to_string(),
                            ));
                        }
                    }
                }
                Err(std::sync::TryLockError::WouldBlock) => {}
                Err(std::sync::TryLockError::Poisoned(_)) => return Err(StoreError::LockError),
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            std::thread::sleep(remaining.min(std::time::Duration::from_millis(1)));
        };
        ack_rx.recv().map_err(|e| {
            StoreError::Custom(format!(
                "install_overlay_for_reorg: persist worker ack failed: {e}"
            ))
        })??;
        Ok(true)
    }

    pub fn install_overlay_for_reorg(
        &self,
        from_block: BlockNumber,
        to_block: BlockNumber,
        expected_hash: impl Fn(BlockNumber) -> Option<H256>,
    ) -> Result<(), StoreError> {
        self.install_overlay_for_reorg_inner(from_block, to_block, expected_hash, false)
    }

    fn install_overlay_for_reorg_inner(
        &self,
        from_block: BlockNumber,
        to_block: BlockNumber,
        expected_hash: impl Fn(BlockNumber) -> Option<H256>,
        reconciliation_armed: bool,
    ) -> Result<(), StoreError> {
        let mut expected_hashes = HashMap::new();
        if from_block >= to_block {
            for n in to_block..=from_block {
                if let Some(h) = expected_hash(n) {
                    expected_hashes.insert(n, h);
                }
            }
        }
        // Hold `persist_order_lock` across send + ack so every earlier queued commit/block drains
        // on the persist worker before overlay construction, no concurrent `apply_updates` can
        // stage or enqueue under the old `reorg_generation`, and the persist worker remains
        // the sole mutator of `trie_cache`.
        let (ack_tx, ack_rx) = sync_channel::<Result<(), StoreError>>(1);
        let _order = self
            .persist_order_lock
            .lock()
            .map_err(|_| StoreError::LockError)?;
        let tx_guard = self.persist_tx.load();
        let tx = tx_guard.as_ref().ok_or_else(|| {
            StoreError::Custom("install_overlay_for_reorg: persist worker is shut down".to_string())
        })?;
        tx.send(PersistMessage::InstallOverlay {
            from_block,
            to_block,
            expected_hashes,
            reconciliation_armed,
            ack: ack_tx,
        })
        .map_err(|e| {
            StoreError::Custom(format!(
                "install_overlay_for_reorg: failed to send command to persist worker: {e}"
            ))
        })?;
        ack_rx.recv().map_err(|e| {
            StoreError::Custom(format!(
                "install_overlay_for_reorg: persist worker ack failed: {e}"
            ))
        })?
    }

    /// Arms overlay-backed disk reconciliation on the persist worker once forkchoice has
    /// committed the new canonical chain and `DEEP_REORG_MARKER_KEY`.
    pub fn arm_overlay_reconciliation(&self) -> Result<(), StoreError> {
        let (ack_tx, ack_rx) = sync_channel::<Result<(), StoreError>>(1);
        let _order = self
            .persist_order_lock
            .lock()
            .map_err(|_| StoreError::LockError)?;
        let tx_guard = self.persist_tx.load();
        let tx = tx_guard.as_ref().ok_or_else(|| {
            StoreError::Custom(
                "arm_overlay_reconciliation: persist worker is shut down".to_string(),
            )
        })?;
        tx.send(PersistMessage::ArmOverlayReconciliation { ack: ack_tx })
            .map_err(|e| {
                StoreError::Custom(format!(
                    "arm_overlay_reconciliation: failed to send command to persist worker: {e}"
                ))
            })?;
        ack_rx.recv().map_err(|e| {
            StoreError::Custom(format!(
                "arm_overlay_reconciliation: persist worker ack failed: {e}"
            ))
        })?
    }

    /// Blocking FIFO barrier on the persist worker ensuring every previously queued `Block` and
    /// `Commit` has completed before returning. Fails if the persist worker is shut down or
    /// disconnected so FCU callers never mutate canonical tables while an in-flight flush status
    /// is unknown.
    fn wait_for_persist_barrier_blocking(&self) -> Result<(), StoreError> {
        let (ack_tx, ack_rx) = sync_channel::<()>(1);
        {
            let _order = self
                .persist_order_lock
                .lock()
                .map_err(|_| StoreError::LockError)?;
            let tx_guard = self.persist_tx.load();
            let Some(tx) = tx_guard.as_ref() else {
                return Err(StoreError::Custom(
                    "wait_for_persist_barrier_blocking: store persist worker is shut down"
                        .to_string(),
                ));
            };
            tx.send(PersistMessage::Barrier { ack: ack_tx })
                .map_err(|e| {
                    StoreError::Custom(format!(
                        "wait_for_persist_barrier_blocking: persist worker disconnected: {e}"
                    ))
                })?;
        }
        ack_rx.recv().map_err(|e| {
            StoreError::Custom(format!(
                "wait_for_persist_barrier_blocking: persist worker ack failed: {e}"
            ))
        })
    }

    /// Drains every earlier queued `Block` and `Commit` on the persist worker within a single
    /// wall-clock deadline covering mutex acquisition, channel enqueueing, and worker ack.
    /// Returns `Ok(true)` ONLY when the persist worker explicitly acknowledged the barrier within
    /// `timeout`, or `Ok(false)` on timeout or if the persist worker is shutting down/disconnected.
    pub fn wait_for_persist_barrier_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> Result<bool, StoreError> {
        let deadline = std::time::Instant::now() + timeout;
        let (ack_tx, ack_rx) = sync_channel::<()>(1);
        let mut msg = Some(PersistMessage::Barrier { ack: ack_tx });
        loop {
            let now = std::time::Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            match self.persist_order_lock.try_lock() {
                Ok(_order) => {
                    let tx_guard = self.persist_tx.load();
                    let Some(tx) = tx_guard.as_ref() else {
                        return Ok(false);
                    };
                    let pending = msg.take().expect("barrier message present");
                    match tx.try_send(pending) {
                        Ok(()) => break,
                        Err(std::sync::mpsc::TrySendError::Full(returned)) => {
                            msg = Some(returned);
                        }
                        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                            return Ok(false);
                        }
                    }
                }
                Err(std::sync::TryLockError::WouldBlock) => {}
                Err(std::sync::TryLockError::Poisoned(_)) => return Err(StoreError::LockError),
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            std::thread::sleep(remaining.min(std::time::Duration::from_millis(1)));
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        match ack_rx.recv_timeout(remaining) {
            Ok(()) => Ok(true),
            Err(
                std::sync::mpsc::RecvTimeoutError::Timeout
                | std::sync::mpsc::RecvTimeoutError::Disconnected,
            ) => Ok(false),
        }
    }

    /// Temporarily pauses ALL background trie commits (both safe-commit and depth-gated FullSync
    /// commits) and zeroes `safe_commit_root` so no queued or concurrent block import can prune a
    /// reorg pivot while FCU validates and promotes a branch.
    pub fn pause_safe_commit_root(&self) -> Result<SafeCommitPauseGuard, StoreError> {
        self.commits_paused.fetch_add(1, Ordering::AcqRel);
        let saved = *self.safe_commit_root.swap(Arc::new(H256::zero()));
        Ok(SafeCommitPauseGuard {
            safe_commit_root: self.safe_commit_root.clone(),
            commits_paused: self.commits_paused.clone(),
            pending_safe_commit: self.pending_safe_commit.clone(),
            persist_tx: self.persist_tx.clone(),
            saved,
            restore_on_drop: true,
            pause_active: true,
        })
    }

    /// Rebuilds the overlay of a deep reorg that became canonical before the node
    /// stopped but whose reconciliation commit did not happen (see
    /// [`crate::reorg_marker`]), so the state at its pivot is readable again and the
    /// canonical blocks above it can be re-executed. Returns the marker, or `None`
    /// when there was no interrupted deep reorg. Call it on start, before looking for
    /// the state to re-execute from.
    pub fn recover_interrupted_deep_reorg(&self) -> Result<Option<DeepReorgMarker>, StoreError> {
        let read = self.backend.begin_read()?;
        let Some(marker) = DeepReorgMarker::read(read.as_ref())? else {
            return Ok(None);
        };
        let hashes = crate::reorg_marker::verify(read.as_ref(), &marker)?.map_err(|why| {
            StoreError::Custom(format!(
                "interrupted deep reorg to pivot {} cannot be recovered: {why}",
                marker.pivot_number
            ))
        })?;
        drop(read);
        // Canonical hashes and `DEEP_REORG_MARKER_KEY` are already committed on disk at startup,
        // so reconciliation is armed immediately.
        self.install_overlay_for_reorg_inner(
            marker.old_tip_number,
            marker.pivot_number + 1,
            |n| hashes.get(&n).copied(),
            true,
        )?;
        info!(
            pivot = marker.pivot_number,
            old_tip = marker.old_tip_number,
            "Rebuilt the state of an interrupted deep reorg at its pivot"
        );
        Ok(Some(marker))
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
        let (ack_tx, ack_rx) = sync_channel::<Result<(), StoreError>>(1);
        let _order = self
            .persist_order_lock
            .lock()
            .map_err(|_| StoreError::LockError)?;
        let tx_guard = self.persist_tx.load();
        let tx = tx_guard.as_ref().ok_or_else(|| {
            StoreError::Custom("clear_reorg_overlay: persist worker is shut down".to_string())
        })?;
        tx.send(PersistMessage::ClearOverlay { ack: ack_tx })
            .map_err(|e| {
                StoreError::Custom(format!(
                    "clear_reorg_overlay: failed to send command to persist worker: {e}"
                ))
            })?;
        ack_rx.recv().map_err(|e| {
            StoreError::Custom(format!(
                "clear_reorg_overlay: persist worker ack failed: {e}"
            ))
        })?
    }

    /// Aborts an in-progress deep reorg and resets the layer cache to the saved pre-reorg state
    /// (with bumped `reorg_generation`). Both the overlay and any partially-built new-chain layers
    /// are discarded. On-disk state is untouched (still at the OLD chain's `D`). Idempotent once
    /// no overlay is installed; rejects aborting an already-armed committed overlay.
    pub fn abort_reorg(&self) -> Result<(), StoreError> {
        let (ack_tx, ack_rx) = sync_channel::<Result<(), StoreError>>(1);
        let _order = self
            .persist_order_lock
            .lock()
            .map_err(|_| StoreError::LockError)?;
        let tx_guard = self.persist_tx.load();
        let tx = tx_guard.as_ref().ok_or_else(|| {
            StoreError::Custom("abort_reorg: persist worker is shut down".to_string())
        })?;
        tx.send(PersistMessage::AbortReorg { ack: ack_tx })
            .map_err(|e| {
                StoreError::Custom(format!(
                    "abort_reorg: failed to send command to persist worker: {e}"
                ))
            })?;
        ack_rx.recv().map_err(|e| {
            StoreError::Custom(format!("abort_reorg: persist worker ack failed: {e}"))
        })?
    }

    /// Resets the in-memory `TrieLayerCache` and re-seeds `committed_disk_root` from the current
    /// on-disk `ACCOUNT_TRIE_NODES` root via the persist worker.
    ///
    /// Callers that write a new state trie directly to disk outside `commit_to_disk_inner` (such
    /// as genesis initialization and snap sync) must call this so `committed_disk_root` never
    /// retains a stale pre-snap root on the same `Store`.
    pub fn refresh_trie_cache_from_disk(&self) -> Result<(), StoreError> {
        let _order = self
            .persist_order_lock
            .lock()
            .map_err(|_| StoreError::LockError)?;
        let tx_guard = self.persist_tx.load();
        let Some(tx) = tx_guard.as_ref() else {
            return Err(StoreError::Custom(
                "refresh_trie_cache_from_disk: persist worker is shut down".to_string(),
            ));
        };
        let (ack_tx, ack_rx) = sync_channel::<Result<(), StoreError>>(1);
        tx.send(PersistMessage::ResetTrieCacheFromDisk { ack: ack_tx })
            .map_err(|e| {
                StoreError::Custom(format!(
                    "refresh_trie_cache_from_disk: failed to send command to persist worker: {e}"
                ))
            })?;
        ack_rx.recv().map_err(|e| {
            StoreError::Custom(format!(
                "refresh_trie_cache_from_disk: persist worker ack failed: {e}"
            ))
        })?
    }

    /// Atomically installs a snap-sync pivot as the new canonical head under `fcu_lock` and a
    /// paused persist barrier:
    /// 1. In a single durable write transaction, clears any obsolete pre-snap
    ///    `DEEP_REORG_MARKER_KEY` and `STATE_HISTORY`, advances `FLUSHED_UPTO_KEY` to at least
    ///    `pivot_number`, and commits the canonical chain up to `(pivot_number, pivot_hash)`.
    /// 2. Invokes `on_committed(committed_epoch)` immediately after the durable commit so callers
    ///    never lose the new epoch even if a subsequent in-memory refresh errors.
    /// 3. Advances the in-memory `block_data_buffer` flush marker, refreshes `TrieLayerCache` from
    ///    disk so `committed_disk_root` reflects the pivot state root, and runs post-commit
    ///    safe-commit upkeep.
    pub async fn commit_snap_pivot_forkchoice<F>(
        &self,
        new_canonical_blocks: Vec<(BlockNumber, BlockHash)>,
        pivot_number: BlockNumber,
        pivot_hash: BlockHash,
        on_committed: F,
    ) -> Result<u64, StoreError>
    where
        F: FnOnce(u64) + Send + 'static,
    {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let _fcu_guard = store.fcu_lock.blocking_lock();
            let new_head = store
                .get_block_header_by_hash(pivot_hash)?
                .ok_or(StoreError::MissingLatestBlockNumber)?;
            let mut safe_commit_pause = Some(store.pause_safe_commit_root()?);
            store.wait_for_persist_barrier_blocking()?;
            let outcome = store.forkchoice_update_commit_durable_inner_sync(
                &new_canonical_blocks,
                pivot_number,
                pivot_hash,
                new_head,
                None,
                None,
                None,
                Some(pivot_number),
            )?;
            let committed_epoch = store.canonical.epoch();
            on_committed(committed_epoch);
            let _ = mutate_block_buffer(&store.block_data_buffer, |b| {
                if pivot_number > b.flushed_upto() {
                    b.set_flushed_upto(pivot_number);
                }
            });
            store.refresh_trie_cache_from_disk()?;
            store.forkchoice_update_post_commit_inner_sync(
                pivot_number,
                false,
                outcome,
                &mut safe_commit_pause,
            )?;
            Ok(committed_epoch)
        })
        .await
        .map_err(|e| StoreError::Custom(format!("commit_snap_pivot_forkchoice panicked: {e}")))?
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
        let mut decoded: Option<Result<BlockHash, StoreError>> = None;
        let io_start =
            ethrex_common::utils::backend_read_metrics::is_active().then(std::time::Instant::now);
        let mut io_elapsed = None;
        let lookup = self.backend.get_pinned_with(
            CANONICAL_BLOCK_HASHES,
            block_number.to_le_bytes().as_slice(),
            &mut |bytes| {
                if let Some(start) = io_start {
                    io_elapsed = Some(start.elapsed());
                }
                decoded = Some(H256::decode(bytes).map_err(StoreError::from));
            },
        );
        if let Some(start) = io_start {
            ethrex_common::utils::backend_read_metrics::record_duration(
                io_elapsed.unwrap_or_else(|| start.elapsed()),
            );
        }
        lookup?;
        decoded.transpose()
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
        let hash_key = encode_h256_rlp(&block_hash);
        let mut decoded: Option<Result<BlockHeader, StoreError>> = None;
        let io_start =
            ethrex_common::utils::backend_read_metrics::is_active().then(std::time::Instant::now);
        let mut io_elapsed = None;
        let lookup = self
            .backend
            .get_pinned_with(HEADERS, &hash_key, &mut |bytes| {
                if let Some(start) = io_start {
                    io_elapsed = Some(start.elapsed());
                }
                decoded = Some(BlockHeader::decode(bytes).map_err(StoreError::from));
            });
        if let Some(start) = io_start {
            ethrex_common::utils::backend_read_metrics::record_duration(
                io_elapsed.unwrap_or_else(|| start.elapsed()),
            );
        }
        lookup?;
        let mut header = decoded.transpose()?;
        header.as_mut().inspect(|h| {
            // Set the hash so we avoid recomputing it later
            let _ = h.hash.set(block_hash);
        });
        Ok(header)
    }

    /// Reads `slot` of the account at `account_hash` from the trie at `state_root` through a
    /// bound view (`read_view`, `trie_cache`, `last_written`), as the trie path of
    /// [`Self::get_storage_at_root_with_known_storage_root`] does through the live store.
    #[allow(clippy::too_many_arguments)]
    fn storage_from_trie_in_view(
        &self,
        (read_view, trie_cache, last_written): (
            &Arc<dyn StorageReadView>,
            &Arc<TrieLayerCache>,
            &[u8],
        ),
        flat_bound: bool,
        state_root: H256,
        account_hash: H256,
        storage_root: H256,
        slot: H256,
    ) -> Result<Option<U256>, StoreError> {
        let use_fkv = flat_bound
            && Self::flatkeyvalue_computed_with_last_written(account_hash, last_written)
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
            last_written.to_vec(),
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
        match self.try_bind_flat_reads_inner(state_root, true, false, true, &|| false)? {
            Some(PinnedReadBinding::Flat(view, _, _)) => Ok(view),
            _ => Err(StoreError::Custom(format!(
                "cannot read state {state_root:#x}: its layers do not lead to the disk root"
            ))),
        }
    }

    fn try_bind_pinned_reads(
        &self,
        state_root: H256,
        wait_if_pending: bool,
        is_cancelled: &impl Fn() -> bool,
    ) -> Result<Option<PinnedReadBinding>, StoreError> {
        self.try_bind_flat_reads_inner(state_root, false, true, wait_if_pending, is_cancelled)
    }

    fn try_bind_flat_reads_inner(
        &self,
        state_root: H256,
        err_on_unreachable: bool,
        allow_empty_rooted: bool,
        wait_if_pending: bool,
        is_cancelled: &impl Fn() -> bool,
    ) -> Result<Option<PinnedReadBinding>, StoreError> {
        if is_cancelled() {
            return Ok(None);
        }
        // A root whose layer is still being built is read once the layer is in the cache.
        if wait_if_pending {
            if !self
                .pending_trie_roots
                .wait_until_ready_cancellable(state_root, is_cancelled)?
            {
                return Ok(None);
            }
        } else if self.pending_trie_roots.is_pending(state_root)? {
            return Ok(None);
        }
        let mut attempts = 0u32;
        loop {
            if is_cancelled() {
                return Ok(None);
            }
            let start = self.trie_commits.marker();
            let start_overlay_gen = self.overlay_generation.load(Ordering::Acquire);
            let trie_cache = self
                .trie_cache
                .read()
                .map_err(|_| StoreError::LockError)?
                .clone();
            if is_cancelled() {
                return Ok(None);
            }
            #[cfg(test)]
            flat_read_cache_cloned();
            let disk = self.backend.begin_snapshot_read()?;
            let consistent = start.binds_one_state(self.trie_commits.marker(), |committing| {
                trie_cache.chain_passes_through(state_root, committing)
            }) && self.overlay_generation.load(Ordering::Acquire)
                == start_overlay_gen;
            #[cfg(test)]
            let consistent = consistent || FLAT_READ_CHECKS_OFF.get();
            if !consistent {
                if is_cancelled() {
                    return Ok(None);
                }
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
                if allow_empty_rooted
                    && trie_cache.chain_passes_through(state_root, EMPTY_TRIE_HASH)
                {
                    return Ok(Some(PinnedReadBinding::EmptyRooted(
                        trie_cache,
                        start.generation,
                        start_overlay_gen,
                    )));
                }
                if err_on_unreachable {
                    return Err(StoreError::Custom(format!(
                        "cannot read state {state_root:#x}: the disk holds state {disk_root:#x}, \
                         which its layers do not lead to"
                    )));
                }
                return Ok(None);
            }
            // Read both the flat-KV frontier and completion marker from the bound DB snapshot so
            // flat-KV invalidation during deep-reorg reconciliation can never race with pinning.
            let raw_last_written = disk
                .get(MISC_VALUES, "last_written".as_bytes())?
                .unwrap_or_default();
            let fkv_complete = raw_last_written == [0xff];
            let last_written = if fkv_complete {
                vec![0xff; 64]
            } else {
                raw_last_written
            };
            #[cfg(test)]
            flat_read_view_bound();
            return Ok(Some(PinnedReadBinding::Flat(
                FlatReadView {
                    last_written,
                    fkv_complete,
                    trie_cache,
                    disk,
                },
                start.generation,
                start_overlay_gen,
            )));
        }
    }

    /// The storage backend, for the offline integrity checker.
    pub(crate) fn backend_for_integrity(&self) -> &Arc<dyn StorageBackend> {
        &self.backend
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
    pub(crate) fn flatkeyvalue_generation_complete(marker: Option<&[u8]>) -> bool {
        marker == Some([0xff].as_slice())
    }

    fn flatkeyvalue_computed_with_last_written(account: H256, last_written: &[u8]) -> bool {
        let account_nibbles = Nibbles::from_bytes(account.as_bytes());
        match last_written.get(..64) {
            Some(prefix) => prefix > account_nibbles.as_ref(),
            None => last_written > account_nibbles.as_ref(),
        }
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
        crash_point!(FlushedUptoBeforeWrite, Some(block_number), String::new);
        tx.commit()?;
        crash_point!(FlushedUptoAfterWrite, Some(block_number), String::new);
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
        flush_block_data(
            self.backend.as_ref(),
            &self.block_data_buffer,
            &self.recent_headers,
        )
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
            #[cfg(any(test, feature = "testing"))]
            let detail = || format!("reanchor={reanchor} prev_latest={latest}");
            crash_point!(AnchorBeforeWrite, Some(head), detail);
            let committed = tx.commit();
            // The stored latest number may have moved: the committed head kept in memory is
            // no longer known to be it.
            self.canonical.invalidate(std::iter::empty());
            committed?;
            crash_point!(AnchorAfterWrite, Some(head), detail);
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
pub(crate) fn state_history_key_number(key: &[u8]) -> Result<BlockNumber, StoreError> {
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
    /// True iff this message aggregates diffs from more than one block (`blocks.len() > 1`).
    is_aggregate_batch: bool,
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
    /// `(block_hash, block_number, parent_state_root, state_root)` tuples in this batch that
    /// passed full block validation (empty for witness-only re-execution writes).
    validated_blocks: Vec<(BlockHash, BlockNumber, H256, H256)>,
    /// If `Some(gen)`, the persist worker skips mutating `trie_cache` when
    /// `trie_cache.reorg_generation()` has moved past `gen` (a deep-reorg overlay swap/abort
    /// superseded this payload's parent).
    expected_reorg_generation: Option<u64>,
    /// If `Some(epoch)`, recorded when `commit_depth` was set; if canonical forkchoice advances
    /// past `epoch` before the persist worker commits, the unchecked depth gate falls back to
    /// the canonical safe-commit gate.
    expected_canonical_epoch: Option<u64>,
    ack: Option<std::sync::mpsc::SyncSender<Result<(), StoreError>>>,
}

/// Outcome of [`Store::forkchoice_update_commit_durable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkchoiceCommitOutcome {
    /// Canonical tables were already at the requested head/safe/finalized; nothing was written.
    Noop,
    /// Canonical tables (and any deep-reorg recovery marker) were durably written to disk.
    Committed,
}

/// Messages for the persist worker. `Ping(ack)` is the idle handshake for
/// [`Store::wait_for_persistence_idle`]: the FIFO worker handles it only after
/// all earlier `Block` messages are fully processed.
enum PersistMessage {
    Block(Box<BlockPersist>),
    /// Flush the committable layer backlog up to and including this state root, then
    /// prune the flushed layers. Carries the canonical epoch observed when queued so a stale
    /// queued commit is dropped if a newer forkchoice update already superseded it.
    Commit {
        root: H256,
        expected_epoch: Option<u64>,
    },
    /// Lock-free wakeup sent when a commit pause ends so the persist worker drains
    /// `pending_safe_commit` against the latest `safe_commit_root`.
    WakeSafeCommit,
    /// Build a deep-reorg overlay from journal entries `[to_block, from_block]` and
    /// atomically install a fresh `TrieLayerCache` with incremented `reorg_generation`,
    /// serialized on the persist worker against every queued `Block` and `Commit`.
    InstallOverlay {
        from_block: BlockNumber,
        to_block: BlockNumber,
        expected_hashes: HashMap<BlockNumber, H256>,
        reconciliation_armed: bool,
        ack: std::sync::mpsc::SyncSender<Result<(), StoreError>>,
    },
    /// Enable overlay-backed disk reconciliation once forkchoice has committed the new
    /// canonical hashes and `DEEP_REORG_MARKER_KEY`.
    ArmOverlayReconciliation {
        ack: std::sync::mpsc::SyncSender<Result<(), StoreError>>,
    },
    /// Remove any installed overlay from `trie_cache` on the persist worker.
    ClearOverlay {
        ack: std::sync::mpsc::SyncSender<Result<(), StoreError>>,
    },
    /// Abort an in-progress deep reorg on the persist worker, replacing `trie_cache` with a
    /// fresh empty cache and incremented `reorg_generation`.
    AbortReorg {
        ack: std::sync::mpsc::SyncSender<Result<(), StoreError>>,
    },
    /// Replaces the in-memory trie cache with a fresh cache seeded from the current on-disk root.
    ResetTrieCacheFromDisk {
        ack: std::sync::mpsc::SyncSender<Result<(), StoreError>>,
    },
    /// Lightweight FIFO barrier ensuring every previously queued `Block` and `Commit` has
    /// finished on the persist worker without touching `last_flush_error`.
    Barrier {
        ack: std::sync::mpsc::SyncSender<()>,
    },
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
///
/// The headers written are kept among the recent headers before they leave the buffer, so
/// a read finds them in memory throughout.
fn flush_block_data(
    backend: &dyn StorageBackend,
    buffer: &Arc<RwLock<BlockDataBuffer>>,
    recent_headers: &RecentHeaders,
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
    #[cfg(any(test, feature = "testing"))]
    let prev_flushed = max_number;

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
    #[cfg(any(test, feature = "testing"))]
    let detail = || {
        let blocks: Vec<String> = to_flush
            .iter()
            .map(|b| format!("{}:{:#x}", b.number, b.header.hash()))
            .collect();
        format!("prev_flushed={prev_flushed} blocks={}", blocks.join(","))
    };
    crash_point!(BlockDataBeforeWrite, Some(max_number), detail);
    tx.commit()?;
    crash_point!(BlockDataAfterWrite, Some(max_number), detail);

    for b in &to_flush {
        recent_headers.insert(Arc::new(b.header.clone()));
    }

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
    /// Reference-counted per-root pending installs so two concurrent sibling blocks sharing
    /// the same post-state root do not unblock readers until BOTH installs have published.
    roots: Mutex<HashMap<H256, usize>>,
    ready: Condvar,
}

impl PendingTrieRoots {
    /// Mark `root` as in-flight. MUST be called before the build is handed to
    /// the worker (so the worker's `clear` always finds it) and before the head
    /// can advance to `root` (so any reader that can reference it sees it pending).
    fn register(&self, root: H256) -> Result<(), StoreError> {
        let mut roots = self.roots.lock().map_err(|_| StoreError::LockError)?;
        let entry = roots.entry(root).or_insert(0);
        *entry = entry.saturating_add(1);
        self.count.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Mark one in-flight install for `root` as complete and wake waiting readers once the
    /// reference count reaches zero. MUST be called only after the layer is swapped into
    /// `trie_cache`, so a woken reader sees it. Best-effort: a poisoned lock means a reader's
    /// `wait_until_ready` also errors, so no reader deadlocks.
    fn clear(&self, root: H256) {
        let Ok(mut roots) = self.roots.lock() else {
            return;
        };
        if let Some(cnt) = roots.get_mut(&root) {
            if *cnt > 1 {
                *cnt -= 1;
                self.count.fetch_sub(1, Ordering::Release);
            } else {
                roots.remove(&root);
                self.count.fetch_sub(1, Ordering::Release);
                self.ready.notify_all();
            }
        }
    }

    /// Returns whether `root` is currently in-flight without blocking.
    fn is_pending(&self, root: H256) -> Result<bool, StoreError> {
        if self.count.load(Ordering::Acquire) == 0 {
            return Ok(false);
        }
        let roots = self.roots.lock().map_err(|_| StoreError::LockError)?;
        Ok(roots.contains_key(&root))
    }

    /// Block until `root` is no longer in-flight (its layer is installed). Returns
    /// immediately on the fast path when nothing is pending.
    fn wait_until_ready(&self, root: H256) -> Result<(), StoreError> {
        if self.count.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        let mut roots = self.roots.lock().map_err(|_| StoreError::LockError)?;
        while roots.contains_key(&root) {
            roots = self.ready.wait(roots).map_err(|_| StoreError::LockError)?;
        }
        Ok(())
    }

    /// Like [`Self::wait_until_ready`], polling `is_cancelled` periodically so speculative
    /// readers can abort while waiting on a stalled persist worker.
    fn wait_until_ready_cancellable(
        &self,
        root: H256,
        is_cancelled: impl Fn() -> bool,
    ) -> Result<bool, StoreError> {
        if self.count.load(Ordering::Acquire) == 0 {
            return Ok(true);
        }
        let mut roots = self.roots.lock().map_err(|_| StoreError::LockError)?;
        while roots.contains_key(&root) {
            if is_cancelled() {
                return Ok(false);
            }
            let (guard, _) = self
                .ready
                .wait_timeout(roots, std::time::Duration::from_millis(5))
                .map_err(|_| StoreError::LockError)?;
            roots = guard;
        }
        Ok(true)
    }
}

/// Scans `STORAGE_FLATKEYVALUE` on `read_view` (and, when active for the caller's state root,
/// live entries in `overlay`) for any live flat rows under `hashed_address` (e.g. orphaned rows
/// left behind by a pre-upgrade storage wipe or restored by a deep-reorg overlay) and returns
/// their unprefixed 65-nibble storage leaf keys so writers can emit tombstones for any slot not
/// overwritten.
fn collect_flat_storage_leaf_nibbles_with_overlay(
    read_view: &dyn StorageReadView,
    overlay: Option<&Overlay>,
    hashed_address: H256,
) -> Result<Vec<Nibbles>, StoreError> {
    let mut prefix = [0u8; 66];
    for (i, &b) in hashed_address.as_bytes().iter().enumerate() {
        prefix[i * 2] = b >> 4;
        prefix[i * 2 + 1] = b & 0x0f;
    }
    prefix[64] = 16;
    prefix[65] = 17;
    let mut out = Vec::new();
    for item in read_view.prefix_iterator(STORAGE_FLATKEYVALUE, &prefix)? {
        let (key, value) = item?;
        if !key.starts_with(&prefix) {
            break;
        }
        if !value.is_empty() && key.len() > prefix.len() {
            let slot_nibs = Nibbles::from_hex(key[prefix.len()..].to_vec());
            if slot_nibs.is_leaf() {
                out.push(slot_nibs);
            }
        }
    }
    if let Some(overlay) = overlay {
        let ov_nibs = overlay.live_storage_flat_leaf_nibbles(&prefix);
        if !ov_nibs.is_empty() {
            if out.is_empty() {
                out = ov_nibs.to_vec();
            } else {
                let mut seen: SeededHashSet<Nibbles> = out.iter().cloned().collect();
                for nib in ov_nibs {
                    if seen.insert(nib.clone()) {
                        out.push(nib.clone());
                    }
                }
            }
        }
    }
    Ok(out)
}

/// RAII guard returned by [`Store::pause_safe_commit_root`] that pauses all background trie
/// commits and zeroes `safe_commit_root` while FCU validates and promotes a branch, restoring the
/// saved root on drop if FCU fails without installing a new canonical safe-commit root.
pub struct SafeCommitPauseGuard {
    safe_commit_root: Arc<ArcSwap<H256>>,
    commits_paused: Arc<std::sync::atomic::AtomicUsize>,
    pending_safe_commit: Arc<std::sync::atomic::AtomicBool>,
    persist_tx: Arc<ArcSwapOption<SyncSender<PersistMessage>>>,
    saved: H256,
    restore_on_drop: bool,
    pause_active: bool,
}

impl SafeCommitPauseGuard {
    fn restore_saved_lockfree(&self) {
        if self.saved.is_zero() {
            return;
        }
        let saved = self.saved;
        self.safe_commit_root.rcu(|cur| {
            if cur.is_zero() {
                Arc::new(saved)
            } else {
                Arc::clone(cur)
            }
        });
    }

    fn reschedule_safe_commit(&self) {
        let root = **self.safe_commit_root.load();
        if root.is_zero() {
            return;
        }
        // Record the pending safe-commit flag lock-free first, then send a non-blocking wakeup
        // through the wait-free `ArcSwapOption` handle (never contending on `persist_order_lock`).
        // If `try_send` returns `Full`, the channel already holds queued work strictly after our
        // `store(true, Release)`, guaranteeing the worker drains `pending_safe_commit`.
        self.pending_safe_commit.store(true, Ordering::Release);
        if let Some(tx) = self.persist_tx.load().as_ref() {
            let _ = tx.try_send(PersistMessage::WakeSafeCommit);
        }
    }

    /// Resumes background commits and prevents restoring the old safe-commit root once the new
    /// canonical chain has been committed.
    pub fn disarm(&mut self) {
        self.restore_on_drop = false;
        if self.pause_active {
            self.pause_active = false;
            if self.commits_paused.fetch_sub(1, Ordering::AcqRel) == 1 {
                self.reschedule_safe_commit();
            }
        }
    }

    /// Resumes background commits and restores the saved safe-commit root (used on no-op FCU),
    /// rescheduling any commit that may have been skipped while paused.
    pub fn disarm_and_restore(&mut self) {
        if self.restore_on_drop {
            self.restore_on_drop = false;
            self.restore_saved_lockfree();
        }
        if self.pause_active {
            self.pause_active = false;
            if self.commits_paused.fetch_sub(1, Ordering::AcqRel) == 1 {
                self.reschedule_safe_commit();
            }
        }
    }
}

impl Drop for SafeCommitPauseGuard {
    fn drop(&mut self) {
        if self.restore_on_drop {
            self.restore_saved_lockfree();
        }
        if self.pause_active {
            self.pause_active = false;
            if self.commits_paused.fetch_sub(1, Ordering::AcqRel) == 1 {
                self.reschedule_safe_commit();
            }
        }
    }
}

/// Extends `dst` with `Nibbles::from_bytes(&path)` for each `path` in `paths`, deduplicating
/// against entries already present in `dst`.
fn extend_unique_leaf_nibbles(dst: &mut Vec<Nibbles>, paths: Vec<Vec<u8>>) {
    if dst.is_empty() {
        dst.extend(paths.into_iter().map(|p| Nibbles::from_bytes(&p)));
        return;
    }
    let mut seen: SeededHashSet<Nibbles> = dst.iter().cloned().collect();
    for path in paths {
        let nib = Nibbles::from_bytes(&path);
        if seen.insert(nib.clone()) {
            dst.push(nib);
        }
    }
}

fn record_storage_updates(
    final_storage_updates: &mut SeededHashMap<H256, Vec<TrieNode>>,
    storage_update_order: &mut Vec<H256>,
    hashed_addr: H256,
    nodes: Vec<TrieNode>,
    replace: bool,
) {
    match final_storage_updates.entry(hashed_addr) {
        Entry::Vacant(e) => {
            storage_update_order.push(hashed_addr);
            e.insert(nodes);
        }
        Entry::Occupied(mut e) => {
            if replace {
                e.insert(nodes);
            } else {
                merge_storage_nodes(e.get_mut(), nodes);
            }
        }
    }
}

/// Merges `incoming` trie node updates into `existing`, overwriting any duplicate path
/// with the newer value so repeated non-wipe updates for the same address emit each path once.
fn merge_storage_nodes(existing: &mut Vec<TrieNode>, incoming: Vec<TrieNode>) {
    if existing.is_empty() {
        *existing = incoming;
        return;
    }
    let mut positions: SeededHashMap<Nibbles, usize> = existing
        .iter()
        .enumerate()
        .map(|(idx, (path, _))| (path.clone(), idx))
        .collect();
    for (path, value) in incoming {
        if let Some(&idx) = positions.get(&path) {
            existing[idx].1 = value;
        } else {
            positions.insert(path.clone(), existing.len());
            existing.push((path, value));
        }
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
pub(crate) fn root_of_row(row: Option<&[u8]>) -> Result<H256, StoreError> {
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

/// A read-only view containing no keys. Used by [`TrieReadContext`] when reading
/// `EMPTY_TRIE_HASH` or an in-memory layer chain terminating at `EMPTY_TRIE_HASH` on a store
/// whose disk holds an unrelated state root, so neither trie-node nor flat-KV lookups can leak
/// rows from disk.
struct EmptyReadView;

impl StorageReadView for EmptyReadView {
    fn get(&self, _table: &'static str, _key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(None)
    }

    fn prefix_iterator(
        &self,
        _table: &'static str,
        _prefix: &[u8],
    ) -> Result<Box<dyn Iterator<Item = crate::api::PrefixResult> + '_>, StoreError> {
        Ok(Box::new(std::iter::empty()))
    }

    fn first_key(&self, _table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(None)
    }

    fn last_key(&self, _table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(None)
    }
}

/// Pre-acquired read resources shared across multiple state/storage trie opens against
/// the same `state_root` (e.g., merkleization workers).
///
/// Cloning this handle is cheap (clones `Arc` handles and the flat-KV frontier bytes) and
/// avoids repeated `pending_trie_roots` waits, `trie_cache` / `last_written` lock
/// acquisitions, and `backend.begin_read()` calls.
#[derive(Clone)]
pub struct TrieReadContext {
    store: Store,
    state_root: H256,
    read_view: Arc<dyn StorageReadView>,
    cache: Arc<TrieLayerCache>,
    last_written: Vec<u8>,
    /// Commit generation observed when this context was bound.
    commit_generation: u64,
    /// Overlay lifecycle generation observed when this context was bound.
    overlay_generation: u64,
    /// True iff `state_root` reaches the pinned disk root (or overlay), meaning live flat-KV
    /// reads on `Store` observe the same disk state as this context while no commit occurs.
    reaches_disk: bool,
}

impl TrieReadContext {
    /// The state root this context reads.
    pub fn state_root(&self) -> H256 {
        self.state_root
    }

    /// Returns `true` iff this context reads through disk (`reaches_disk`), no trie commit was
    /// in progress at `since_generation`, no trie commit has started or finished between
    /// `since_generation` and now, and no deep-reorg overlay install/abort/clear occurred.
    ///
    /// Callers that read an account state cached from a live point-read DB (`CachingDatabase` /
    /// `Store::get_account_state_by_root`) MUST call this **after** reading the cached entry:
    /// because commits advance the generation counter before their first write to disk, an
    /// unchanged even generation guarantees the cached read observed the exact same disk state
    /// as this pinned snapshot.
    pub fn live_reads_consistent_since(&self, since_generation: u64) -> bool {
        self.reaches_disk
            && since_generation.is_multiple_of(2)
            && self.commit_generation == since_generation
            && self.store.trie_commit_generation() == since_generation
            && self.store.overlay_generation.load(Ordering::Acquire) == self.overlay_generation
    }

    /// Open a state trie backed by the shared read resources.
    pub fn open_state_trie(&self) -> Result<Trie, StoreError> {
        self.store.open_state_trie_shared(
            self.state_root,
            self.read_view.clone(),
            self.cache.clone(),
            self.last_written.clone(),
        )
    }

    /// Open a storage trie for `account_hash` backed by the shared read resources.
    ///
    /// When `storage_root == EMPTY_TRIE_HASH`, passes an empty flat-KV frontier so `Trie::get`
    /// never falls through to stale `STORAGE_FLATKEYVALUE` rows from before a storage wipe.
    pub fn open_storage_trie(
        &self,
        account_hash: H256,
        storage_root: H256,
    ) -> Result<Trie, StoreError> {
        let last_written = if storage_root == EMPTY_TRIE_HASH {
            Vec::new()
        } else {
            self.last_written.clone()
        };
        self.store.open_storage_trie_shared(
            account_hash,
            self.state_root,
            storage_root,
            self.read_view.clone(),
            self.cache.clone(),
            last_written,
        )
    }

    /// Collects any live `STORAGE_FLATKEYVALUE` leaf keys under `account_hash` from this
    /// context's pinned `read_view` (and any active deep-reorg overlay serving `self.state_root`)
    /// so writers can tombstone pre-upgrade orphaned flat rows.
    pub fn collect_flat_storage_leaf_nibbles(
        &self,
        account_hash: H256,
    ) -> Result<Vec<Nibbles>, StoreError> {
        let overlay = self
            .cache
            .overlay_serves(self.state_root)
            .then(|| self.cache.overlay().map(Arc::as_ref))
            .flatten();
        collect_flat_storage_leaf_nibbles_with_overlay(
            self.read_view.as_ref(),
            overlay,
            account_hash,
        )
    }

    /// Iterates accounts starting at `starting_address` using this single pinned snapshot.
    pub fn iter_accounts_from(
        &self,
        starting_address: H256,
    ) -> Result<impl Iterator<Item = (H256, AccountState)>, StoreError> {
        let mut iter = self.open_state_trie()?.into_iter();
        iter.advance(starting_address.0.to_vec())?;
        Ok(iter.content().map_while(|(path, value)| {
            Some((H256::from_slice(&path), AccountState::decode(&value).ok()?))
        }))
    }

    /// Builds an account range proof using this single pinned snapshot.
    pub fn get_account_range_proof(
        &self,
        starting_hash: H256,
        last_hash: Option<H256>,
    ) -> Result<Vec<Vec<u8>>, StoreError> {
        let state_trie = self.open_state_trie()?;
        let mut proof = state_trie.get_proof(starting_hash.as_bytes())?;
        if let Some(last_hash) = last_hash {
            proof.extend_from_slice(&state_trie.get_proof(last_hash.as_bytes())?);
        }
        Ok(proof)
    }

    /// Iterates storage slots for `hashed_address` starting at `starting_slot` using this single
    /// pinned snapshot.
    pub fn iter_storage_from(
        &self,
        hashed_address: H256,
        starting_slot: H256,
    ) -> Result<Option<impl Iterator<Item = (H256, U256)>>, StoreError> {
        let state_trie = self.open_state_trie()?;
        let Some(account_rlp) = state_trie.get(hashed_address.as_bytes())? else {
            return Ok(None);
        };
        let storage_root = AccountState::decode(&account_rlp)?.storage_root;
        let mut iter = self
            .open_storage_trie(hashed_address, storage_root)?
            .into_iter();
        iter.advance(starting_slot.0.to_vec())?;
        Ok(Some(iter.content().map_while(|(path, value)| {
            Some((H256::from_slice(&path), U256::decode(&value).ok()?))
        })))
    }

    /// Builds a storage range proof for `hashed_address` using this single pinned snapshot.
    pub fn get_storage_range_proof(
        &self,
        hashed_address: H256,
        starting_hash: H256,
        last_hash: Option<H256>,
    ) -> Result<Option<Vec<Vec<u8>>>, StoreError> {
        let state_trie = self.open_state_trie()?;
        let Some(account_rlp) = state_trie.get(hashed_address.as_bytes())? else {
            return Ok(None);
        };
        let storage_root = AccountState::decode(&account_rlp)?.storage_root;
        let storage_trie = self.open_storage_trie(hashed_address, storage_root)?;
        let mut proof = storage_trie.get_proof(starting_hash.as_bytes())?;
        if let Some(last_hash) = last_hash {
            proof.extend_from_slice(&storage_trie.get_proof(last_hash.as_bytes())?);
        }
        Ok(Some(proof))
    }
}

/// One block's state, read from a database snapshot and trie layer cache taken
/// together (see [`Store::state_view`]), so that a commit that lands while it is
/// read can neither prune it nor show newer state through it.
pub struct StateView {
    store: Store,
    pinned: Arc<PinnedState>,
}

/// What a [`StateView`] reads through. Holds no [`Store`], so the store can keep the
/// recent heads' own (see [`LatestBlockHeader::recent_states`]) without holding itself.
struct PinnedState {
    /// Unique to this pin for the life of the process, unlike its address, which a later
    /// pin may reuse once this one is freed.
    id: u64,
    state_root: H256,
    read_view: Arc<dyn StorageReadView>,
    cache: Arc<TrieLayerCache>,
    last_written: Vec<u8>,
    /// Disk commit generation captured when this pinned snapshot was bound.
    commit_generation: u64,
    /// Deep-reorg generation observed when this pinned snapshot was bound.
    reorg_generation: u64,
    /// Overlay lifecycle generation observed when this pinned snapshot was bound.
    overlay_generation: u64,
    /// Whether `(read_view, cache, last_written)` was bound via `bind_flat_reads` and is
    /// therefore proven consistent for direct flat-KV reads (both point and batch).
    flat_bound: bool,
    /// Whether flat-KV was complete in the bound `read_view` snapshot.
    fkv_complete: bool,
    state_trie: Trie,
    /// The reads made through a recent head's pinned state, kept for the views that share
    /// it. `None` on a view opened for one caller.
    reads: Option<HeadStateReads>,
}

impl StateView {
    /// The state root this view reads.
    pub fn state_root(&self) -> H256 {
        self.pinned.state_root
    }

    /// Derives a [`TrieReadContext`] backed by this view's already-pinned snapshot and trie
    /// layer cache without re-binding against the live store.
    pub fn trie_read_context(&self) -> TrieReadContext {
        let pinned = &self.pinned;
        TrieReadContext {
            store: self.store.clone(),
            state_root: pinned.state_root,
            read_view: pinned.read_view.clone(),
            cache: pinned.cache.clone(),
            last_written: pinned.last_written.clone(),
            commit_generation: pinned.commit_generation,
            overlay_generation: pinned.overlay_generation,
            reaches_disk: pinned.flat_bound,
        }
    }

    /// Identifies the pinned state this view shares, the head's or a recent head's: views
    /// with the same id read through one database snapshot and one set of cached reads.
    /// `None` for a view opened for its caller alone.
    pub fn shared_state_id(&self) -> Option<u64> {
        self.pinned.reads.as_ref().map(|_| self.pinned.id)
    }

    /// The account at `address`, or `None` if it does not exist in this state.
    pub fn account_state(&self, address: Address) -> Result<Option<AccountState>, StoreError> {
        let pinned = &self.pinned;
        if pinned.state_root == EMPTY_TRIE_HASH {
            return Ok(None);
        }
        let reads = pinned.reads.as_ref();
        if let Some(account) = reads.and_then(|reads| reads.account(&address)) {
            return Ok(account);
        }
        let account = if pinned.flat_bound
            && pinned.fkv_complete
            && !pinned.cache.overlay_serves(pinned.state_root)
        {
            let hashed_address = hash_address_fixed(&address);
            let key = account_leaf_key(&hashed_address);
            if let Some(decoded) = pinned.cache.get_with(pinned.state_root, &key, |bytes| {
                if bytes.is_empty() {
                    Ok(None)
                } else {
                    AccountState::decode(bytes)
                        .map(Some)
                        .map_err(StoreError::RLPDecode)
                }
            }) {
                decoded?
            } else {
                let mut decoded: Result<Option<AccountState>, StoreError> = Ok(None);
                let io_start = ethrex_common::utils::backend_read_metrics::is_active()
                    .then(std::time::Instant::now);
                let mut io_elapsed = None;
                let _ =
                    pinned
                        .read_view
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
                decoded?
            }
        } else {
            self.store
                .get_account_state_from_trie(&pinned.state_trie, address)?
        };
        if let Some(reads) = reads {
            reads.remember_account(address, account);
        }
        Ok(account)
    }

    /// Batched account lookup served entirely from this pinned snapshot and trie cache,
    /// without re-binding against the live store.
    pub fn account_states_batch(
        &self,
        addresses: &[Address],
        measure_io: bool,
    ) -> Result<
        (
            Vec<Option<AccountState>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        StoreError,
    > {
        let pinned = &self.pinned;
        self.store.get_account_states_batch_with_view(
            pinned.state_root,
            addresses,
            measure_io,
            pinned.flat_bound,
            &pinned.last_written,
            &pinned.cache,
            &pinned.read_view,
        )
    }

    /// The state trie of this view's state, for a caller that changes it in memory to
    /// compute the roots of states built on this one. It reads through this view's
    /// snapshot, and nothing it holds is ever written to the database.
    pub fn open_working_state_trie(&self) -> Result<Trie, StoreError> {
        let pinned = &self.pinned;
        self.store.open_state_trie_shared(
            pinned.state_root,
            pinned.read_view.clone(),
            pinned.cache.clone(),
            pinned.last_written.clone(),
        )
    }

    /// The storage trie with root `storage_root` of the account at `hashed_address` in this
    /// view's state, for a caller that changes it in memory like
    /// [`Self::open_working_state_trie`]'s.
    pub fn open_working_storage_trie(
        &self,
        hashed_address: H256,
        storage_root: H256,
    ) -> Result<Trie, StoreError> {
        let pinned = &self.pinned;
        let last_written = if storage_root == EMPTY_TRIE_HASH {
            Vec::new()
        } else {
            pinned.last_written.clone()
        };
        self.store.open_storage_trie_shared(
            hashed_address,
            pinned.state_root,
            storage_root,
            pinned.read_view.clone(),
            pinned.cache.clone(),
            last_written,
        )
    }

    /// Deep-reorg generation observed when this pinned view was bound.
    pub fn reorg_generation(&self) -> u64 {
        self.pinned.reorg_generation
    }

    /// Derives a [`TrieReadContext`] sharing this view's exact pinned snapshot, layer cache,
    /// and flat-KV frontier.
    pub fn to_trie_read_context(&self) -> TrieReadContext {
        TrieReadContext {
            store: self.store.clone(),
            state_root: self.pinned.state_root,
            read_view: self.pinned.read_view.clone(),
            cache: self.pinned.cache.clone(),
            last_written: self.pinned.last_written.clone(),
            commit_generation: self.pinned.commit_generation,
            overlay_generation: self.pinned.overlay_generation,
            reaches_disk: self.pinned.flat_bound,
        }
    }

    /// Collects any live `STORAGE_FLATKEYVALUE` leaf keys under `hashed_address` from this
    /// view's pinned snapshot (and any active deep-reorg overlay serving this state root) so
    /// writers can tombstone pre-upgrade orphaned flat rows.
    pub fn collect_flat_storage_leaf_nibbles(
        &self,
        hashed_address: H256,
    ) -> Result<Vec<Nibbles>, StoreError> {
        let overlay = self
            .pinned
            .cache
            .overlay_serves(self.pinned.state_root)
            .then(|| self.pinned.cache.overlay().map(Arc::as_ref))
            .flatten();
        collect_flat_storage_leaf_nibbles_with_overlay(
            self.pinned.read_view.as_ref(),
            overlay,
            hashed_address,
        )
    }

    /// The value of `address`'s storage slot `storage_key`, for a caller that already
    /// read the account: `hashed_address` is its hashed address and `storage_root` its
    /// storage root in this view's state. Skips the account read
    /// [`Self::storage_at`] makes.
    pub fn storage_at_with_root(
        &self,
        address: Address,
        hashed_address: H256,
        storage_root: H256,
        storage_key: H256,
    ) -> Result<Option<U256>, StoreError> {
        let pinned = &self.pinned;
        let reads = pinned.reads.as_ref();
        if pinned.state_root == EMPTY_TRIE_HASH || storage_root == EMPTY_TRIE_HASH {
            if let Some(reads) = reads {
                reads.remember_slot((address, storage_key), None);
            }
            return Ok(None);
        }
        if let Some(value) = reads.and_then(|reads| reads.slot(&(address, storage_key))) {
            return Ok(value);
        }
        let value = if pinned.flat_bound
            && pinned.fkv_complete
            && !pinned.cache.overlay_serves(pinned.state_root)
        {
            let hashed_key = hash_key_fixed(&storage_key);
            let key = prefixed_storage_leaf_key(&hashed_address, &hashed_key);
            if let Some(decoded) = pinned.cache.get_with(pinned.state_root, &key, |bytes| {
                if bytes.is_empty() {
                    Ok(None)
                } else {
                    U256::decode(bytes).map(Some).map_err(StoreError::RLPDecode)
                }
            }) {
                decoded?
            } else {
                let mut decoded: Result<Option<U256>, StoreError> = Ok(None);
                let io_start = ethrex_common::utils::backend_read_metrics::is_active()
                    .then(std::time::Instant::now);
                let mut io_elapsed = None;
                let _ =
                    pinned
                        .read_view
                        .get_pinned_with(STORAGE_FLATKEYVALUE, &key, &mut |bytes| {
                            if let Some(start) = io_start {
                                io_elapsed = Some(start.elapsed());
                            }
                            if !bytes.is_empty() {
                                decoded =
                                    U256::decode(bytes).map(Some).map_err(StoreError::RLPDecode);
                            }
                        })?;
                if let Some(start) = io_start {
                    ethrex_common::utils::backend_read_metrics::record_duration(
                        io_elapsed.unwrap_or_else(|| start.elapsed()),
                    );
                }
                decoded?
            }
        } else {
            let storage_trie = self.store.open_storage_trie_shared(
                hashed_address,
                pinned.state_root,
                storage_root,
                pinned.read_view.clone(),
                pinned.cache.clone(),
                pinned.last_written.clone(),
            )?;
            storage_trie
                .get(&hash_key_fixed(&storage_key))?
                .map(|rlp| U256::decode(&rlp).map_err(StoreError::RLPDecode))
                .transpose()?
        };
        if let Some(reads) = reads {
            reads.remember_slot((address, storage_key), value);
        }
        Ok(value)
    }

    /// Batched storage lookup served entirely from this pinned snapshot and trie cache,
    /// without re-binding against the live store.
    pub fn storage_values_batch(
        &self,
        slots: &[(H256, H256, H256)],
        measure_io: bool,
    ) -> Result<
        (
            Vec<Option<U256>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        StoreError,
    > {
        let pinned = &self.pinned;
        self.store.get_storage_values_batch_with_view(
            pinned.state_root,
            slots,
            measure_io,
            pinned.flat_bound,
            &pinned.last_written,
            &pinned.cache,
            &pinned.read_view,
        )
    }

    /// The value of `address`'s storage slot `storage_key`, or `None` if unset.
    ///
    /// Resolves `address` in this pinned view and delegates to [`Self::storage_at_with_root`] so
    /// an account whose `storage_root == EMPTY_TRIE_HASH` never exposes orphaned pre-upgrade rows
    /// in `STORAGE_FLATKEYVALUE`.
    pub fn storage_at(
        &self,
        address: Address,
        storage_key: H256,
    ) -> Result<Option<U256>, StoreError> {
        let reads = self.pinned.reads.as_ref();
        if let Some(value) = reads.and_then(|reads| reads.slot(&(address, storage_key))) {
            return Ok(value);
        }
        let Some(account) = self.account_state(address)? else {
            if let Some(reads) = reads {
                reads.remember_slot((address, storage_key), None);
            }
            return Ok(None);
        };
        self.storage_at_with_root(
            address,
            hash_address_fixed(&address),
            account.storage_root,
            storage_key,
        )
    }
}

/// How many shards [`HeadStateReads`] splits each of its maps into.
const HEAD_STATE_SHARDS: usize = 64;
/// Most accounts [`HeadStateReads`] keeps, absent ones included.
const HEAD_STATE_MAX_ACCOUNTS: usize = 65_536;
/// Most storage slots [`HeadStateReads`] keeps, unset ones included.
const HEAD_STATE_MAX_SLOTS: usize = 131_072;

/// Most accounts kept by the [`HeadStateReads`] of a pinned state other than the head's.
const RECENT_STATE_MAX_ACCOUNTS: usize = 8_192;
/// Most storage slots kept by the [`HeadStateReads`] of a pinned state other than the
/// head's.
const RECENT_STATE_MAX_SLOTS: usize = 32_768;

/// Most states pinned at once: the head's and those of the heads just before it, which
/// the parent of a block traced at the head and calls on the last few blocks read.
const RECENT_PINNED_STATES: usize = 4;

/// Longest a state is kept pinned: a head that stops changing must not hold its
/// database snapshot, and with it every value written over since, for longer than this.
const HEAD_STATE_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(30);

/// The id the next [`PinnedState`] gets.
static NEXT_PINNED_STATE_ID: AtomicU64 = AtomicU64::new(0);

/// One shard of [`HeadStateReads`]: a map that takes entries until it holds its cap.
struct HeadStateShard<K, V> {
    map: RwLock<SeededHashMap<K, V>>,
    /// Set once the map holds its cap, so later misses skip the write lock.
    full: AtomicBool,
}

impl<K, V> Default for HeadStateShard<K, V> {
    fn default() -> Self {
        Self {
            map: RwLock::new(SeededHashMap::default()),
            full: AtomicBool::new(false),
        }
    }
}

type HeadStateShards<K, V> = Box<[HeadStateShard<K, V>]>;

/// Accounts and storage slots read through a recent head's pinned state, absent ones
/// included.
///
/// The state they come from never changes, so an entry is never stale and nothing is
/// evicted: each shard takes entries until it is full and the whole cache goes with its
/// pinned state. A state other than the head's keeps fewer entries, and the head's keeps
/// only that many once a new head replaces it. Shards and maps are seeded, since requests
/// choose the keys.
struct HeadStateReads {
    accounts: HeadStateShards<Address, Option<AccountState>>,
    slots: HeadStateShards<(Address, H256), Option<U256>>,
    shard_hasher: SeededState,
    /// Set once these are the reads of a state other than the head's, held to
    /// [`RECENT_STATE_MAX_ACCOUNTS`] and [`RECENT_STATE_MAX_SLOTS`].
    recent: AtomicBool,
}

impl Default for HeadStateReads {
    fn default() -> Self {
        fn shards<K, V>() -> HeadStateShards<K, V> {
            (0..HEAD_STATE_SHARDS)
                .map(|_| HeadStateShard::default())
                .collect()
        }
        Self {
            accounts: shards(),
            slots: shards(),
            shard_hasher: SeededState::default(),
            recent: AtomicBool::new(false),
        }
    }
}

impl HeadStateReads {
    /// Reads for a state other than the head's.
    fn recent() -> Self {
        let reads = Self::default();
        reads.recent.store(true, Ordering::Relaxed);
        reads
    }

    fn is_recent(&self) -> bool {
        self.recent.load(Ordering::Relaxed)
    }

    /// Holds these reads to a recent state's caps from now on, dropping what each shard
    /// holds past its part of them.
    fn limit_to_recent(&self) {
        self.recent.store(true, Ordering::Relaxed);
        trim_shards(
            &self.accounts,
            RECENT_STATE_MAX_ACCOUNTS / HEAD_STATE_SHARDS,
        );
        trim_shards(&self.slots, RECENT_STATE_MAX_SLOTS / HEAD_STATE_SHARDS);
    }

    fn shard<'a, K: std::hash::Hash, V>(
        &self,
        shards: &'a [HeadStateShard<K, V>],
        key: &K,
    ) -> &'a HeadStateShard<K, V> {
        &shards[shard_of(self.shard_hasher.hash_one(key), shards.len())]
    }

    fn account(&self, address: &Address) -> Option<Option<AccountState>> {
        read_shard(self.shard(&self.accounts, address), address)
    }

    fn remember_account(&self, address: Address, account: Option<AccountState>) {
        let max = if self.is_recent() {
            RECENT_STATE_MAX_ACCOUNTS
        } else {
            HEAD_STATE_MAX_ACCOUNTS
        };
        let cap = max / HEAD_STATE_SHARDS;
        fill_shard(self.shard(&self.accounts, &address), address, account, cap);
    }

    fn slot(&self, key: &(Address, H256)) -> Option<Option<U256>> {
        read_shard(self.shard(&self.slots, key), key)
    }

    fn remember_slot(&self, key: (Address, H256), value: Option<U256>) {
        let max = if self.is_recent() {
            RECENT_STATE_MAX_SLOTS
        } else {
            HEAD_STATE_MAX_SLOTS
        };
        let cap = max / HEAD_STATE_SHARDS;
        fill_shard(self.shard(&self.slots, &key), key, value, cap);
    }
}

/// A poisoned shard is skipped rather than failing the read: it only caches.
fn read_shard<K: std::hash::Hash + Eq, V: Copy>(
    shard: &HeadStateShard<K, V>,
    key: &K,
) -> Option<V> {
    shard.map.read().ok()?.get(key).copied()
}

/// Keeps `key` unless the shard is full. A full shard is never locked for writing again:
/// it stays full until the whole cache goes with the head.
fn fill_shard<K: std::hash::Hash + Eq, V>(
    shard: &HeadStateShard<K, V>,
    key: K,
    value: V,
    cap: usize,
) {
    if shard.full.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(mut map) = shard.map.write() {
        if map.len() < cap {
            map.insert(key, value);
        }
        if map.len() >= cap {
            shard.full.store(true, Ordering::Relaxed);
        }
    }
}

/// Drops what each of `shards` holds past `cap` entries, and marks the ones left holding
/// `cap` full. Any entries may go: they only cache.
fn trim_shards<K: std::hash::Hash + Eq, V>(shards: &[HeadStateShard<K, V>], cap: usize) {
    for shard in shards {
        let Ok(mut map) = shard.map.write() else {
            continue;
        };
        if map.len() > cap {
            let mut kept = 0;
            map.retain(|_, _| {
                kept += 1;
                kept <= cap
            });
            map.shrink_to_fit();
        }
        if map.len() >= cap {
            shard.full.store(true, Ordering::Relaxed);
        }
    }
}

/// Picks one of `shards` from the high bits of `hash`, which a map in the shard does not
/// index its buckets by.
fn shard_of(hash: u64, shards: usize) -> usize {
    ((u128::from(hash) * shards as u128) >> 64) as usize
}

/// Holds the reads of a state that stopped being the head's to a recent state's caps, off
/// the calling thread: dropping what they hold past them can take a millisecond, which a
/// forkchoice update must not wait on.
fn limit_to_recent_off_thread(pinned: Arc<PinnedState>) {
    let Some(reads) = &pinned.reads else {
        return;
    };
    if reads.is_recent() {
        return;
    }
    // Takes no more entries from now on, whenever the trimming runs.
    reads.recent.store(true, Ordering::Relaxed);
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => {
            runtime.spawn_blocking(move || {
                if let Some(reads) = &pinned.reads {
                    reads.limit_to_recent();
                }
            });
        }
        Err(_) => reads.limit_to_recent(),
    }
}

/// Drops a pinned state off the calling thread when it was the last holder. Its trie
/// layers may be all that keeps layers committed since alive, and freeing those can take
/// milliseconds, which a forkchoice update must not wait on.
fn release_off_thread(pinned: Option<Arc<PinnedState>>) {
    let Some(pinned) = pinned else {
        return;
    };
    if Arc::strong_count(&pinned) == 1
        && let Ok(runtime) = tokio::runtime::Handle::try_current()
    {
        runtime.spawn_blocking(move || drop(pinned));
    }
}

/// Build the trie diff-layer, RCU-swap it into `trie_cache`, then clear the
/// pending root. Swap MUST precede the clear so a woken reader sees the layer.
/// On swap failure the root is still cleared so gated readers error, not deadlock.
///
/// Runs exclusively on the single persist worker (which also owns `InstallOverlay`,
/// `AbortReorg`, `ClearOverlay`, and `commit_to_disk`). Returns `Ok(false)` (leaving
/// `trie_cache` untouched) if `expected_reorg_generation` is `Some(gen)` and
/// `trie_cache.reorg_generation()` has already moved past `gen`.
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
    validated_blocks: Vec<(BlockHash, BlockNumber, H256, H256)>,
    expected_reorg_generation: Option<u64>,
    is_aggregate_batch: bool,
) -> Result<bool, StoreError> {
    let build: Result<bool, StoreError> = (|| {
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
        if let Some(expected_gen) = expected_reorg_generation
            && trie.reorg_generation() != expected_gen
        {
            return Ok(false);
        }
        let mut trie_mut = (*trie).clone();
        trie_mut.put_batch_with_mode(
            parent_state_root,
            child_state_root,
            block_number,
            block_hash,
            new_layer,
            is_aggregate_batch,
        );
        for (validated_hash, validated_number, validated_parent, validated_root) in validated_blocks
        {
            trie_mut.mark_block_validated(
                validated_hash,
                validated_number,
                validated_parent,
                validated_root,
            );
        }
        *trie_cache.write().map_err(|_| StoreError::LockError)? = Arc::new(trie_mut);
        Ok(true)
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
fn read_header_from_view(
    read_view: &dyn StorageReadView,
    block_hash: BlockHash,
) -> Result<Option<BlockHeader>, StoreError> {
    let key = block_hash.encode_to_vec();
    let Some(bytes) = read_view.get(HEADERS, &key)? else {
        return Ok(None);
    };
    Ok(Some(BlockHeader::decode(&bytes)?))
}

fn read_canonical_hash_from_view(
    read_view: &dyn StorageReadView,
    block_number: BlockNumber,
) -> Result<Option<BlockHash>, StoreError> {
    read_view
        .get(CANONICAL_BLOCK_HASHES, &block_number.to_le_bytes())?
        .map(|bytes| H256::decode(&bytes).map_err(StoreError::from))
        .transpose()
}

fn read_canonical_transition_from_view(
    read_view: &dyn StorageReadView,
    block_number: BlockNumber,
) -> Result<Option<(BlockHash, H256, H256)>, StoreError> {
    let Some(canon_hash) = read_canonical_hash_from_view(read_view, block_number)? else {
        return Ok(None);
    };
    let Some(hdr) = read_header_from_view(read_view, canon_hash)? else {
        return Ok(None);
    };
    if hdr.number != block_number {
        return Ok(None);
    }
    let parent_state_root = if block_number == 0 {
        EMPTY_TRIE_HASH
    } else {
        let Some(parent_hdr) = read_header_from_view(read_view, hdr.parent_hash)? else {
            return Ok(None);
        };
        parent_hdr.state_root
    };
    Ok(Some((canon_hash, parent_state_root, hdr.state_root)))
}

fn read_u64_be_misc(
    read_view: &dyn StorageReadView,
    key: &[u8],
) -> Result<Option<u64>, StoreError> {
    match read_view.get(MISC_VALUES, key)? {
        Some(bytes) if bytes.len() == 8 => {
            let mut buf = [0u8; 8];
            buf.copy_from_slice(&bytes);
            Ok(Some(u64::from_be_bytes(buf)))
        }
        _ => Ok(None),
    }
}

type TargetTransitions = HashMap<BlockNumber, (BlockHash, H256, H256)>;

fn target_transitions_match(
    transitions: &TargetTransitions,
    block_number: BlockNumber,
    parent_root: H256,
    post_root: H256,
    is_aggregate_batch: bool,
) -> bool {
    let Some(&(_, immediate_parent, target_post)) = transitions.get(&block_number) else {
        return false;
    };
    if target_post != post_root {
        return false;
    }
    if immediate_parent == parent_root {
        return true;
    }
    if !is_aggregate_batch {
        return false;
    }
    let mut cur = block_number;
    while cur > 0 {
        cur -= 1;
        let Some(&(_, earlier_parent, _)) = transitions.get(&cur) else {
            return false;
        };
        if earlier_parent == parent_root {
            return true;
        }
    }
    false
}

/// Outcome of walking immutable block headers backward from `tip_hash` down to the persisted disk
/// base (or active overlay pivot).
enum TargetAncestryWalk {
    /// `tip_hash` itself is not stored in `HEADERS` (e.g. a storage-only test inserting layers
    /// without persisting headers).
    TipHeaderMissing,
    /// The walk started at `tip_hash` but could not reach the persisted base (missing ancestor
    /// header or non-monotonic height). Callers must NOT depth-flush on partial ancestry.
    Incomplete,
    /// Full verified ancestry from `tip_hash` down to the persisted disk base or genesis.
    Complete(TargetTransitions),
}

/// Walks immutable block headers backward from `tip_hash` to collect `(block_hash,
/// parent_state_root, state_root)` transitions for the imported branch all the way down to the
/// persisted disk base (or active overlay pivot). Termination is guaranteed without an arbitrary
/// empty-block cap because every step strictly decrements `hdr.number` by 1.
fn collect_target_transitions(
    read_view: &dyn StorageReadView,
    trie: &TrieLayerCache,
    tip_hash: BlockHash,
    stop_root: Option<H256>,
) -> Result<TargetAncestryWalk, StoreError> {
    let Some(first_hdr) = read_header_from_view(read_view, tip_hash)? else {
        return Ok(TargetAncestryWalk::TipHeaderMissing);
    };
    let mut transitions = HashMap::new();
    let mut cur_hash = tip_hash;
    let mut cur_hdr = first_hdr;
    loop {
        if cur_hdr.number == 0 {
            transitions.insert(0, (cur_hash, EMPTY_TRIE_HASH, cur_hdr.state_root));
            return Ok(TargetAncestryWalk::Complete(transitions));
        }
        let Some(parent_hdr) = read_header_from_view(read_view, cur_hdr.parent_hash)? else {
            // In test fixtures seeding block 1 on an empty DB with no block-0 header in `HEADERS`,
            // accept an exact empty-base bottom layer (`EMPTY_TRIE_HASH` or `H256::zero()`).
            // Production builds always require a complete header walk to `stop_root` or genesis.
            #[cfg(any(test, feature = "testing"))]
            if stop_root.is_none() && cur_hdr.number == 1 {
                for empty_base in [EMPTY_TRIE_HASH, H256::zero()] {
                    if trie.has_layer(cur_hdr.state_root)
                        && trie.has_matching_transition_if_layered(
                            empty_base,
                            cur_hdr.state_root,
                            cur_hdr.number,
                        )
                    {
                        transitions
                            .insert(cur_hdr.number, (cur_hash, empty_base, cur_hdr.state_root));
                        return Ok(TargetAncestryWalk::Complete(transitions));
                    }
                }
            }
            return Ok(TargetAncestryWalk::Incomplete);
        };
        if parent_hdr.number.saturating_add(1) != cur_hdr.number {
            return Ok(TargetAncestryWalk::Incomplete);
        }
        let parent_root = parent_hdr.state_root;
        transitions.insert(cur_hdr.number, (cur_hash, parent_root, cur_hdr.state_root));
        let reached_base = match stop_root {
            Some(stop) => {
                parent_root == stop
                    && !trie.has_layer(parent_root)
                    && !trie.has_alternate_for_root(parent_root)
            }
            None => {
                #[cfg(any(test, feature = "testing"))]
                let empty_ok = true;
                #[cfg(not(any(test, feature = "testing")))]
                let empty_ok = parent_root == EMPTY_TRIE_HASH;
                empty_ok
                    && !trie.has_layer(parent_root)
                    && !trie.has_alternate_for_root(parent_root)
            }
        };
        if reached_base {
            return Ok(TargetAncestryWalk::Complete(transitions));
        }
        cur_hash = cur_hdr.parent_hash;
        cur_hdr = parent_hdr;
    }
}

/// Checks whether a durable `DEEP_REORG_MARKER_KEY` matches the currently installed deep-reorg
/// overlay: pivot height, old tip height, old-tip journal hash in `STATE_HISTORY`, pivot header
/// number + state root in `HEADERS`, and parent-hash linkage from `ov.to_block()`'s journaled
/// header back to `marker.pivot_hash`.
fn marker_matches_overlay(
    read_view: &dyn crate::api::StorageReadView,
    marker: &DeepReorgMarker,
    ov: &crate::layering::Overlay,
) -> Result<bool, StoreError> {
    if marker.pivot_number.saturating_add(1) != ov.to_block()
        || marker.old_tip_number != ov.from_block()
    {
        return Ok(false);
    }
    let Some(tip_entry_bytes) = read_view.get(STATE_HISTORY, &ov.from_block().to_be_bytes())?
    else {
        return Ok(false);
    };
    if JournalEntry::decode_block_hash(&tip_entry_bytes).ok() != Some(marker.old_tip_hash) {
        return Ok(false);
    }
    let Some(pivot_hdr) = read_header_from_view(read_view, marker.pivot_hash)? else {
        return Ok(false);
    };
    if pivot_hdr.number != marker.pivot_number || pivot_hdr.state_root != ov.serves_root() {
        return Ok(false);
    }
    // Verify the oldest unwound block (`ov.to_block() = pivot_number + 1`) actually descends
    // from `marker.pivot_hash` (not merely a same-height, same-state-root sibling).
    let Some(to_entry_bytes) = read_view.get(STATE_HISTORY, &ov.to_block().to_be_bytes())? else {
        return Ok(false);
    };
    let Ok(to_block_hash) = JournalEntry::decode_block_hash(&to_entry_bytes) else {
        return Ok(false);
    };
    let Some(to_hdr) = read_header_from_view(read_view, to_block_hash)? else {
        return Ok(false);
    };
    Ok(to_hdr.number == ov.to_block() && to_hdr.parent_hash == marker.pivot_hash)
}

#[allow(clippy::too_many_arguments)]
fn commit_trie_if_due(
    backend: &dyn StorageBackend,
    trie_cache: &Arc<RwLock<Arc<TrieLayerCache>>>,
    commits: &TrieCommits,
    fkv_ctl: &SyncSender<FKVGeneratorControlMessage>,
    fkv_state: Option<(&RwLock<Vec<u8>>, &std::sync::atomic::AtomicBool)>,
    overlay_generation: Option<&std::sync::atomic::AtomicU64>,
    parent_state_root: H256,
    target_block_hash: Option<BlockHash>,
    commit_depth: Option<usize>,
    is_batch: bool,
) -> Result<(), StoreError> {
    let trie = trie_cache
        .read()
        .map_err(|_| StoreError::LockError)?
        .clone();
    // Phase 2 + 3: flush and prune the committable backlog.
    let (commitable, verified_transitions) = match commit_depth {
        Some(depth) => {
            if trie.layer_count() < depth {
                (None, None)
            } else if let Some(ov) = trie.overlay() {
                // While a deep-reorg overlay is installed (including startup replay after deep
                // reorg recovery), keep depth-gated bounded commits active ONLY along canonical,
                // non-aggregate layers descending from `ov.serves_root()`, and never pass
                // `verified_transitions` so `commit_to_disk_inner` enforces `CANONICAL_BLOCK_HASHES`.
                if !trie.overlay_reconciliation_armed() {
                    (None, None)
                } else {
                    let read_view = backend.begin_read()?;
                    let root = trie.get_commitable_by_depth_strict_ancestry(
                        parent_state_root,
                        depth,
                        Some(ov.serves_root()),
                        |num, parent, post, is_agg| {
                            if is_agg {
                                return false;
                            }
                            matches!(
                                read_canonical_transition_from_view(read_view.as_ref(), num),
                                Ok(Some((_, canon_parent, canon_post)))
                                    if canon_parent == parent && canon_post == post
                            )
                        },
                    );
                    (root, None)
                }
            } else if let Some(tip_hash) = target_block_hash {
                let read_view = backend.begin_read()?;
                let stop_root = if let Some(ov) = trie.overlay() {
                    Some(ov.serves_root())
                } else if read_view.get(ACCOUNT_TRIE_NODES, &[])?.is_some() {
                    Some(disk_state_root(read_view.as_ref())?)
                } else {
                    None
                };
                match collect_target_transitions(read_view.as_ref(), &trie, tip_hash, stop_root)? {
                    TargetAncestryWalk::Complete(transitions) => {
                        let root = trie.get_commitable_by_depth_strict_ancestry(
                            parent_state_root,
                            depth,
                            stop_root,
                            |num, parent, post, is_agg| {
                                target_transitions_match(&transitions, num, parent, post, is_agg)
                            },
                        );
                        (root, root.map(|_| transitions))
                    }
                    TargetAncestryWalk::Incomplete => {
                        // Partial header ancestry: defer depth flush rather than risking a
                        // sibling transition commit or wrong journal hash.
                        (None, None)
                    }
                    TargetAncestryWalk::TipHeaderMissing => {
                        // In test fixtures inserting layers without persisted headers, fall back
                        // to basic depth walk. Production builds defer when tip header is missing.
                        #[cfg(any(test, feature = "testing"))]
                        let res = (trie.get_commitable_by_depth(parent_state_root, depth), None);
                        #[cfg(not(any(test, feature = "testing")))]
                        let res = (None, None);
                        res
                    }
                }
            } else {
                #[cfg(any(test, feature = "testing"))]
                let res = (trie.get_commitable_by_depth(parent_state_root, depth), None);
                #[cfg(not(any(test, feature = "testing")))]
                let res = (None, None);
                res
            }
        }
        None => (trie.get_commitable(parent_state_root), None),
    };
    let Some(root) = commitable else {
        // Nothing to commit to disk, move on.
        return Ok(());
    };
    commit_to_disk_inner(
        backend,
        fkv_ctl,
        fkv_state,
        overlay_generation,
        trie_cache,
        commits,
        &trie,
        root,
        verified_transitions,
        is_batch,
    )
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
#[cfg_attr(not(test), allow(dead_code))]
fn commit_to_disk(
    backend: &dyn StorageBackend,
    fkv_ctl: &SyncSender<FKVGeneratorControlMessage>,
    trie_cache: &Arc<RwLock<Arc<TrieLayerCache>>>,
    commits: &TrieCommits,
    trie: &Arc<TrieLayerCache>,
    root: H256,
    is_batch: bool,
) -> Result<(), StoreError> {
    commit_to_disk_inner(
        backend, fkv_ctl, None, None, trie_cache, commits, trie, root, None, is_batch,
    )
}

/// RAII guard ensuring every [`FKVGeneratorControlMessage::Stop`] sent before a disk trie commit
/// is paired with [`FKVGeneratorControlMessage::Continue`] or [`FKVGeneratorControlMessage::Restart`]
/// on all exit paths (including early `?` errors).
struct FkvPauseGuard<'a> {
    fkv_ctl: &'a SyncSender<FKVGeneratorControlMessage>,
    active: bool,
}

impl<'a> FkvPauseGuard<'a> {
    fn pause(fkv_ctl: &'a SyncSender<FKVGeneratorControlMessage>) -> Self {
        // Ignore the error, if the channel is closed it means there is no worker to notify.
        let _ = fkv_ctl.send(FKVGeneratorControlMessage::Stop);
        Self {
            fkv_ctl,
            active: true,
        }
    }

    fn restart(mut self) {
        self.active = false;
        let _ = self.fkv_ctl.send(FKVGeneratorControlMessage::Restart);
    }

    fn resume(mut self) {
        self.active = false;
        let _ = self.fkv_ctl.send(FKVGeneratorControlMessage::Continue);
    }
}

impl Drop for FkvPauseGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.fkv_ctl.send(FKVGeneratorControlMessage::Continue);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn commit_to_disk_inner(
    backend: &dyn StorageBackend,
    fkv_ctl: &SyncSender<FKVGeneratorControlMessage>,
    fkv_state: Option<(&RwLock<Vec<u8>>, &std::sync::atomic::AtomicBool)>,
    overlay_generation: Option<&std::sync::atomic::AtomicU64>,
    trie_cache: &Arc<RwLock<Arc<TrieLayerCache>>>,
    commits: &TrieCommits,
    trie: &Arc<TrieLayerCache>,
    root: H256,
    verified_target_transitions: Option<TargetTransitions>,
    is_batch: bool,
) -> Result<(), StoreError> {
    // `root` need not have a layer: the forkchoice `PersistMessage::Commit` path forwards the
    // safe-commit root without consulting the cache, and `put_batch` skips blocks whose state root
    // equals their parent's. Accept either a primary or alternate layer targeting `root`.
    if !trie.has_layer(root) && !trie.has_alternate_for_root(root) {
        debug!(
            root = ?root,
            layers = trie.layer_count(),
            is_batch,
            "Skipping trie commit: state root has no in-memory layer. Expected when the block \
             did not change the state root (empty L2 blocks) or the root was already flushed."
        );
        return Ok(());
    }

    // While a deep-reorg overlay is installed, refuse to commit anything until forkchoice has
    // published the new canonical chain & recovery marker (arming reconciliation) AND `root`
    // descends from the overlay's pivot.
    if trie.overlay().is_some()
        && (!trie.overlay_reconciliation_armed() || !trie.overlay_serves(root))
    {
        debug!(
            root = ?root,
            armed = trie.overlay_reconciliation_armed(),
            serves = trie.overlay_serves(root),
            "Skipping trie commit while unreconciled overlay is unarmed or does not serve root"
        );
        return Ok(());
    }

    // Stop the flat-key-value generator thread, as the underlying trie is about to change.
    // The RAII guard guarantees `Continue` is sent if any subsequent fallible step exits early.
    let fkv_pause = FkvPauseGuard::pause(fkv_ctl);

    // RCU to remove the bottom layer: update step needs to happen after disk layer is updated.
    let mut trie_mut = (**trie).clone();

    // Open the read view BEFORE the write batch so each `.get()` sees disk as it was
    // before our writes. The journal records `(key, prev_value)` so a future rollback
    // can apply diffs directly without reading state.
    let read_view = backend.begin_read()?;
    let last_written = read_view
        .get(MISC_VALUES, "last_written".as_bytes())?
        .unwrap_or_default();
    let fkv_was_complete = last_written == [0xff];
    let incomplete_journal_upto =
        read_u64_be_misc(read_view.as_ref(), FKV_INCOMPLETE_JOURNAL_UPTO_KEY)?;

    // Snapshot the overlay (if any) BEFORE commit regardless of `is_batch`: a synchronous batch
    // flush (`wait_for_flush == true`) while an armed overlay is active MUST still run full
    // overlay-bridge reconciliation (folding bridge entries, single bottom layer, journaling, and
    // deleting `DEEP_REORG_MARKER_KEY`) rather than applying pivot-based diffs onto old-chain disk.
    let overlay_for_reconciliation = trie.overlay().cloned();
    let is_batch = is_batch && overlay_for_reconciliation.is_none();

    let disk_root_opt = if read_view.get(ACCOUNT_TRIE_NODES, &[])?.is_some() {
        Some(disk_state_root(read_view.as_ref())?)
    } else {
        None
    };
    // Overlay reconciliation must ALWAYS validate against canonical chain state, never against
    // depth-gated `target_transitions`.
    let target_transitions = if overlay_for_reconciliation.is_some() {
        TargetTransitions::new()
    } else {
        verified_target_transitions.unwrap_or_default()
    };
    let enforce_target_transitions = !target_transitions.is_empty();

    let is_overlay_reconciliation = overlay_for_reconciliation.is_some();
    let matches_canonical =
        |block_number: BlockNumber, parent_root: H256, post_root: H256, is_agg: bool| {
            if is_overlay_reconciliation && is_agg {
                return false;
            }
            if enforce_target_transitions {
                return target_transitions_match(
                    &target_transitions,
                    block_number,
                    parent_root,
                    post_root,
                    is_agg,
                );
            }
            match read_canonical_transition_from_view(read_view.as_ref(), block_number) {
                Ok(Some((_, canon_parent, canon_post))) => {
                    canon_post == post_root && (is_agg || canon_parent == parent_root)
                }
                _ => false,
            }
        };

    // While an overlay is installed, commit only the bottom layer per pass.
    let root = if overlay_for_reconciliation.is_some() {
        trie.bottom_layer_root_with_canonical(root, matches_canonical)
    } else {
        root
    };

    // `commit_with_canonical` removes the committed layer(s) and returns one `CommittedLayer`
    // per block in oldest-first order, selecting the canonical branch (or depth-gated target
    // branch) when converging or height-shifted branches share a post-state root.
    let committed_layers = trie_mut
        .commit_with_canonical(root, matches_canonical)
        .ok_or_else(|| {
            StoreError::Custom(format!(
                "trie layer for state root {root:?} disappeared between the has_layer check and \
                 commit (layers={}, is_batch={is_batch}): the TrieLayerCache clone lost the layer \
                 map, so this block's state was not written",
                trie.layer_count(),
            ))
        })?;

    if enforce_target_transitions {
        for layer in &committed_layers {
            if !target_transitions_match(
                &target_transitions,
                layer.block_number,
                layer.parent_state_root,
                layer.state_root,
                layer.is_aggregate_batch,
            ) {
                return Err(StoreError::Custom(format!(
                    "depth-gated trie commit rejected: layer at height {} ({:?} -> {:?}) does not \
                     match verified target branch ancestry",
                    layer.block_number, layer.parent_state_root, layer.state_root,
                )));
            }
        }
    } else {
        // On canonical commits, reject any layer that disagrees with (or is missing from, once a
        // canonical chain exists) `CANONICAL_BLOCK_HASHES` so a superseded or uncanonical fork
        // can never flush.
        let has_canonical_chain = read_view.last_key(CANONICAL_BLOCK_HASHES)?.is_some();
        for layer in &committed_layers {
            match read_canonical_transition_from_view(read_view.as_ref(), layer.block_number)? {
                Some((_, canon_parent, canon_post)) => {
                    if canon_post != layer.state_root
                        || (!layer.is_aggregate_batch && canon_parent != layer.parent_state_root)
                    {
                        return Err(StoreError::Custom(format!(
                            "canonical trie commit rejected: layer at height {} ({:?} -> {:?}) disagrees \
                             with canonical transition ({canon_parent:?} -> {canon_post:?})",
                            layer.block_number, layer.parent_state_root, layer.state_root,
                        )));
                    }
                }
                None if has_canonical_chain => {
                    return Err(StoreError::Custom(format!(
                        "canonical trie commit rejected: layer at height {} ({:?} -> {:?}) has no \
                         canonical entry in CANONICAL_BLOCK_HASHES",
                        layer.block_number, layer.parent_state_root, layer.state_root,
                    )));
                }
                None => {}
            }
        }
    }

    if let Some(overlay) = &overlay_for_reconciliation {
        if committed_layers.len() != 1
            || committed_layers[0].parent_state_root != overlay.serves_root()
        {
            return Err(StoreError::Custom(format!(
                "overlay-backed reconciliation rejected: expected single bottom layer parented at \
                 pivot root {:?}, got {} layer(s) with bottom parent {:?}",
                overlay.serves_root(),
                committed_layers.len(),
                committed_layers.first().map(|l| l.parent_state_root),
            )));
        }
        if committed_layers[0].is_aggregate_batch {
            return Err(StoreError::Custom(format!(
                "overlay-backed reconciliation rejected: cannot reconcile using multi-block \
                 aggregate batch layer at height {}",
                committed_layers[0].block_number,
            )));
        }
        if let Some(current_disk_root) = disk_root_opt
            && let Some(from_entry_bytes) =
                read_view.get(STATE_HISTORY, &overlay.from_block().to_be_bytes())?
            && let Ok(from_hash) = JournalEntry::decode_block_hash(&from_entry_bytes)
            && let Some(from_hdr) = read_header_from_view(read_view.as_ref(), from_hash)?
            && from_hdr.state_root != current_disk_root
        {
            return Err(StoreError::Custom(format!(
                "overlay-backed reconciliation rejected: disk state root {current_disk_root:?} \
                 does not match overlay from_block {} header state root {:?}",
                overlay.from_block(),
                from_hdr.state_root,
            )));
        }
    } else if let Some(current_disk_root) = disk_root_opt
        && let Some(oldest) = committed_layers.first()
        && oldest.parent_state_root != current_disk_root
    {
        return Err(StoreError::Custom(format!(
            "trie commit rejected: oldest layer at height {} expects parent root {:?}, \
             but disk holds {:?}",
            oldest.block_number, oldest.parent_state_root, current_disk_root,
        )));
    }

    // Pivot heights (T, D) for the reconciliation commit; `None` in steady state.
    let reorg_heights = overlay_for_reconciliation
        .as_ref()
        .map(|ov| (ov.to_block(), ov.from_block()));

    // Pre-validate reconciliation height bounds and intervening no-op headers BEFORE issuing ANY
    // `write_tx` mutation so backends that apply writes eagerly (`InMemoryBackend`) cannot be left
    // half-mutated if validation fails.
    let prevalidated_reorg_noops: Vec<(BlockNumber, BlockHash)> = if let Some((t, _d)) =
        reorg_heights
    {
        let layer = &committed_layers[0];
        if layer.block_number < t {
            return Err(StoreError::Custom(format!(
                "deep-reorg reconciliation aborted: committed layer height {} below pivot tip {t}",
                layer.block_number
            )));
        }
        let mut noops = Vec::new();
        for noop_height in t..layer.block_number {
            let noop_hash = match read_canonical_hash_from_view(read_view.as_ref(), noop_height)? {
                Some(h) => match read_header_from_view(read_view.as_ref(), h)? {
                    Some(hdr)
                        if hdr.number == noop_height
                            && hdr.state_root == layer.parent_state_root =>
                    {
                        h
                    }
                    _ => {
                        return Err(StoreError::Custom(format!(
                            "deep-reorg reconciliation aborted: canonical header at no-op \
                                 height {noop_height} does not match pivot root {:?}",
                            layer.parent_state_root
                        )));
                    }
                },
                None => {
                    return Err(StoreError::Custom(format!(
                        "deep-reorg reconciliation aborted: missing canonical hash at no-op \
                             height {noop_height}"
                    )));
                }
            };
            noops.push((noop_height, noop_hash));
        }
        noops
    } else {
        Vec::new()
    };

    // Never journal multi-block aggregate batch layers under a single block's identity, and skip
    // journaling layers at or before the last aggregate batch layer in this commit (so
    // `STATE_HISTORY` is never left with a newly written pre-aggregate entry trailing behind
    // disk state), while still journaling ordinary per-block layers that follow the aggregate.
    let last_aggregate_idx = committed_layers.iter().rposition(|l| l.is_aggregate_batch);
    let skip_journal_upto = if is_batch || overlay_for_reconciliation.is_some() {
        None
    } else {
        journal_skip_ceiling(read_view.as_ref())
    };
    let journals_layer = |idx: usize, layer: &crate::layering::CommittedLayer| {
        !is_batch
            && !layer.is_aggregate_batch
            && last_aggregate_idx.is_none_or(|agg_idx| idx > agg_idx)
            && skip_journal_upto.is_none_or(|upto| layer.block_number > upto)
    };

    // Pre-resolve every journaled layer's `entry_block_hash` and any verified intervening no-op
    // journal entries BEFORE beginning `write_tx` so read errors cannot leave partial mutations.
    let mut initial_last_journaled: Option<(BlockNumber, BlockHash)> =
        if overlay_for_reconciliation.is_some() || last_aggregate_idx.is_some() {
            None
        } else {
            match read_view.last_key(STATE_HISTORY)? {
                Some(key) if key.len() == 8 => {
                    let mut buf = [0u8; 8];
                    buf.copy_from_slice(&key);
                    let h = BlockNumber::from_be_bytes(buf);
                    let prev_hash = read_view
                        .get(STATE_HISTORY, &key)?
                        .and_then(|bytes| JournalEntry::decode_block_hash(&bytes).ok());
                    prev_hash.map(|hash| (h, hash))
                }
                _ => None,
            }
        };
    type PrevalidatedJournalMeta = Option<(BlockHash, Vec<(BlockNumber, BlockHash)>)>;
    let mut prevalidated_journal_meta: Vec<PrevalidatedJournalMeta> =
        Vec::with_capacity(committed_layers.len());
    for (idx, layer) in committed_layers.iter().enumerate() {
        if !journals_layer(idx, layer) {
            prevalidated_journal_meta.push(None);
            continue;
        }
        let entry_block_hash = if let Some(&(target_hash, target_parent, target_post)) =
            target_transitions.get(&layer.block_number)
            && target_parent == layer.parent_state_root
            && target_post == layer.state_root
        {
            target_hash
        } else {
            match read_canonical_transition_from_view(read_view.as_ref(), layer.block_number)? {
                Some((canonical_hash, canon_parent, canon_post))
                    if canon_parent == layer.parent_state_root
                        && canon_post == layer.state_root =>
                {
                    canonical_hash
                }
                _ => layer.block_hash,
            }
        };
        let mut verified_noops: Vec<(BlockNumber, BlockHash)> = Vec::new();
        if let Some((prev_h, prev_hash)) = initial_last_journaled
            && layer.block_number > prev_h.saturating_add(1)
        {
            let mut all_verified = true;
            let mut next_parent_hash =
                match read_header_from_view(read_view.as_ref(), entry_block_hash)? {
                    Some(hdr)
                        if hdr.number == layer.block_number
                            && hdr.state_root == layer.state_root =>
                    {
                        Some(hdr.parent_hash)
                    }
                    _ => {
                        all_verified = false;
                        None
                    }
                };
            if all_verified {
                for noop_height in (prev_h.saturating_add(1)..layer.block_number).rev() {
                    let Some(cur_hash) = next_parent_hash else {
                        all_verified = false;
                        break;
                    };
                    match read_header_from_view(read_view.as_ref(), cur_hash)? {
                        Some(hdr)
                            if hdr.number == noop_height
                                && hdr.state_root == layer.parent_state_root =>
                        {
                            verified_noops.push((noop_height, cur_hash));
                            next_parent_hash = Some(hdr.parent_hash);
                        }
                        _ => {
                            all_verified = false;
                            break;
                        }
                    }
                }
            }
            if !all_verified || next_parent_hash != Some(prev_hash) {
                verified_noops.clear();
            } else {
                verified_noops.reverse();
            }
        }
        initial_last_journaled = Some((layer.block_number, entry_block_hash));
        prevalidated_journal_meta.push(Some((entry_block_hash, verified_noops)));
    }

    let mut write_tx = backend.begin_write()?;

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

    // Skipped layers come first (layers are oldest-first), and a journaled layer after them
    // must see their staged writes as its pre-images, so they still feed the overlay below.
    let track_overlay = committed_layers
        .iter()
        .enumerate()
        .any(|(idx, layer)| journals_layer(idx, layer));

    let mut overlay: HashMap<Vec<u8>, Option<Vec<u8>>> = HashMap::new();
    let mut invalidate_fkv_after_commit = false;
    let mut max_incomplete_journal_height = incomplete_journal_upto;

    // From before the first write, which some backends show at once, until the swap below
    // drops the committed layers from the cache, a reader may see either side of each write;
    // see `Store::bind_flat_reads`.
    let _committing = commits.begin(root);
    let mut result = Ok(());
    'layers: for (layer, journal_meta) in committed_layers.iter().zip(prevalidated_journal_meta) {
        // Reverse-diff accumulators for this block's journal entry, one per CF. Each entry
        // stores the on-disk key as-is (storage CFs carry their nibble-encoded account-hash
        // prefix), so a future rollback applies diffs directly without interpretation.
        let journal_layer = journal_meta.is_some();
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
        let extra: &[(Vec<u8>, Vec<u8>)] = if is_reconciliation_layer {
            &extra_writes
        } else {
            &[]
        };

        // Pre-images for the reconciliation layer must be taken at the pivot, not at the
        // old chain's edge `D`. `T`'s journal entry has to reverse disk back to the pivot
        // state, but this batch is built while disk still holds `D`, so `read_view` yields
        // `D`'s values for every key the old chain rewrote in `[T, D]`. The overlay *is*
        // the pivot-vs-`D` difference, so it wins over `read_view` for any key it carries.
        // `None` in the overlay means "absent at the pivot", which is exactly the journal's
        // "delete on rollback" entry.
        let pivot_overlay = overlay_for_reconciliation.as_ref();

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

        // Reconciliation: BEFORE writing this block's journal entry, wipe the obsolete
        // OLD-chain entries in `[T, D]`, write the pre-validated empty no-op journal entries for
        // `t..layer.block_number`, and delete `DEEP_REORG_MARKER_KEY`.
        if let Some((t, d)) = reorg_heights {
            let start = t.to_be_bytes();
            let end = d.saturating_add(1).to_be_bytes();
            result = write_tx.delete_range(STATE_HISTORY, &start, &end);
            if result.is_err() {
                break 'layers;
            }
            for &(noop_height, noop_hash) in &prevalidated_reorg_noops {
                let noop_entry = JournalEntry {
                    block_hash: noop_hash,
                    parent_state_root: layer.parent_state_root,
                    account_trie_diff: Vec::new(),
                    storage_trie_diff: Vec::new(),
                    account_flat_diff: Vec::new(),
                    storage_flat_diff: Vec::new(),
                };
                result = write_tx.put(
                    STATE_HISTORY,
                    &noop_height.to_be_bytes(),
                    &noop_entry.encode(),
                );
                if result.is_err() {
                    break 'layers;
                }
            }
            // If any unwound journal entry in `[t, d]` was written while flat-KV was incomplete
            // (missing flat pre-images), invalidate `last_written` atomically inside this write
            // batch and trigger a clean FKV rebuild before clearing the overlay.
            if !fkv_was_complete || incomplete_journal_upto.is_some_and(|upto| upto >= t) {
                result = write_tx.delete(MISC_VALUES, "last_written".as_bytes());
                if result.is_err() {
                    break 'layers;
                }
                invalidate_fkv_after_commit = true;
                max_incomplete_journal_height = Some(
                    max_incomplete_journal_height
                        .map_or(layer.block_number, |cur| cur.max(layer.block_number)),
                );
            }
            // The disk state leaves the old chain in this write: a restart no longer needs to
            // unwind it.
            result = write_tx.delete(MISC_VALUES, DEEP_REORG_MARKER_KEY);
            if result.is_err() {
                break 'layers;
            }
        }

        // Stage this block's pre-validated journal entry (and any verified intervening no-op
        // entries) into the same write batch as the trie/flat-KV overwrites.
        if let Some((entry_block_hash, verified_noops)) = journal_meta {
            for (noop_height, noop_hash) in verified_noops {
                let noop_entry = JournalEntry {
                    block_hash: noop_hash,
                    parent_state_root: layer.parent_state_root,
                    account_trie_diff: Vec::new(),
                    storage_trie_diff: Vec::new(),
                    account_flat_diff: Vec::new(),
                    storage_flat_diff: Vec::new(),
                };
                result = write_tx.put(
                    STATE_HISTORY,
                    &noop_height.to_be_bytes(),
                    &noop_entry.encode(),
                );
                if result.is_err() {
                    break 'layers;
                }
            }
            let entry = JournalEntry {
                block_hash: entry_block_hash,
                parent_state_root: layer.parent_state_root,
                account_trie_diff: journal_account_trie,
                storage_trie_diff: journal_storage_trie,
                account_flat_diff: journal_account_flat,
                storage_flat_diff: journal_storage_flat,
            };
            result = write_tx.put(
                STATE_HISTORY,
                &layer.block_number.to_be_bytes(),
                &entry.encode(),
            );
            if result.is_err() {
                break 'layers;
            }
            if !fkv_was_complete {
                max_incomplete_journal_height = Some(
                    max_incomplete_journal_height
                        .map_or(layer.block_number, |cur| cur.max(layer.block_number)),
                );
            }
        }
    }

    if result.is_ok()
        && max_incomplete_journal_height != incomplete_journal_upto
        && let Some(h) = max_incomplete_journal_height
    {
        result = write_tx.put(
            MISC_VALUES,
            FKV_INCOMPLETE_JOURNAL_UPTO_KEY,
            &h.to_be_bytes(),
        );
    }

    if result.is_ok() {
        #[cfg(any(test, feature = "testing"))]
        let (top, detail) = {
            let prev_root = disk_state_root(read_view.as_ref()).unwrap_or_default();
            let top = committed_layers.last().map(|layer| layer.block_number);
            let journaled = committed_layers
                .last()
                .is_some_and(|layer| journals_layer(committed_layers.len() - 1, layer));
            let first = committed_layers.first().map(|layer| layer.block_number);
            let detail = move || {
                format!(
                    "root={root:#x} prev_root={prev_root:#x} journaled={journaled} first={}",
                    number_or_dash(first)
                )
            };
            (top, detail)
        };
        crash_point!(TrieBeforeWrite, top, detail);
        result = write_tx.commit();
        if result.is_ok() {
            crash_point!(TrieAfterWrite, top, detail);
        }
    }
    if result.is_ok() && invalidate_fkv_after_commit {
        // Flip in-memory FKV state BEFORE clearing the overlay & publishing `trie_mut` so no
        // reader can observe an un-overlaid view with `fkv_complete == true` over stale flat rows.
        if let Some((last_computed_fkv, fkv_complete)) = fkv_state {
            fkv_complete.store(false, Ordering::Release);
            if let Ok(mut guard) = last_computed_fkv.write() {
                *guard = vec![0u8; 64];
            }
        }
        fkv_pause.restart();
    } else {
        // Send `Continue` even if there was an error during the batch write.
        fkv_pause.resume();
    }
    result?;

    // Reconciliation succeeded: drop the overlay from the cache and bump `overlay_generation`.
    if overlay_for_reconciliation.is_some() {
        trie_mut.clear_overlay();
        if let Some(ov_gen) = overlay_generation {
            ov_gen.fetch_add(1, Ordering::AcqRel);
        }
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
    info!("Generation of FlatKeyValue started.");
    let initial_last_written = backend
        .begin_read()?
        .get(MISC_VALUES, "last_written".as_bytes())?
        .unwrap_or_default();

    if initial_last_written.is_empty() {
        // First time generating the FKV. Remove all FKV entries just in case
        backend.clear_table(ACCOUNT_FLATKEYVALUE)?;
        crash_point!(FlatKeyValueAccountsCleared);
        backend.clear_table(STORAGE_FLATKEYVALUE)?;
        crash_point!(FlatKeyValueStorageCleared);
    } else if initial_last_written == [0xff] {
        // FKV was already generated
        info!("FlatKeyValue already generated. Skipping.");
        return Ok(());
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
        let last_written_account_hash = (last_written_account.len() == 64)
            .then(|| H256::from_slice(&last_written_account.to_bytes()));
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
                last_written,
            )?),
            state_root,
        )
        .into_iter();
        let res: Result<(), StoreError> = (|| {
            if last_written_account > Nibbles::default() {
                iter.try_advance(last_written_account.to_bytes())?;
            }
            while let Some((path, node)) = iter.try_next()? {
                let Node::Leaf(node) = node else {
                    continue;
                };
                let account_state = AccountState::decode(&node.value)?;
                let account_hash = H256::from_slice(&path.to_bytes());
                write_txn.put(MISC_VALUES, "last_written".as_bytes(), path.as_ref())?;
                write_txn.put(ACCOUNT_FLATKEYVALUE, path.as_ref(), &node.value)?;
                ctr += 1;
                if ctr > 10_000 {
                    #[cfg(any(test, feature = "testing"))]
                    let detail = || format!("frontier={}", hex_bytes(path.as_ref()));
                    crash_point!(FlatKeyValueBeforeWrite, None, detail);
                    write_txn.commit()?;
                    crash_point!(FlatKeyValueAfterWrite, None, detail);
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
                if last_written_storage > Nibbles::default() {
                    // Apply the saved storage cursor ONLY when resuming on the exact account it
                    // belonged to; if that account was deleted while paused, start the next
                    // account from slot 0 so none of its slots are skipped.
                    if last_written_account_hash == Some(account_hash) {
                        iter_inner.try_advance(last_written_storage.to_bytes())?;
                    }
                    last_written_storage = Nibbles::default();
                }
                while let Some((slot_path, slot_node)) = iter_inner.try_next()? {
                    let Node::Leaf(node) = slot_node else {
                        continue;
                    };
                    let key = apply_prefix(Some(account_hash), slot_path);
                    write_txn.put(MISC_VALUES, "last_written".as_bytes(), key.as_ref())?;
                    write_txn.put(STORAGE_FLATKEYVALUE, key.as_ref(), &node.value)?;
                    ctr += 1;
                    if ctr > 10_000 {
                        #[cfg(any(test, feature = "testing"))]
                        let detail = || format!("frontier={}", hex_bytes(key.as_ref()));
                        crash_point!(FlatKeyValueBeforeWrite, None, detail);
                        write_txn.commit()?;
                        crash_point!(FlatKeyValueAfterWrite, None, detail);
                        write_txn = backend.begin_write()?;
                        *last_computed_fkv
                            .write()
                            .map_err(|_| StoreError::LockError)? = key.into_vec();
                        ctr = 0;
                    }
                    fkv_check_for_stop_msg(control_rx)?;
                }
                fkv_check_for_stop_msg(control_rx)?;
            }
            Ok(())
        })();
        match res {
            Err(StoreError::PivotChanged) => {
                match control_rx.recv() {
                    Ok(FKVGeneratorControlMessage::Continue) => {}
                    Ok(FKVGeneratorControlMessage::Restart) => {
                        backend.clear_table(ACCOUNT_FLATKEYVALUE)?;
                        backend.clear_table(STORAGE_FLATKEYVALUE)?;
                    }
                    Ok(FKVGeneratorControlMessage::Stop) => {
                        return Err(StoreError::Custom("Unexpected Stop message".to_string()));
                    }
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
                write_txn.put(MISC_VALUES, FKV_STORAGE_CLEAN_KEY, &[1])?;
                // Any `STATE_HISTORY` entry written before generation completed may lack flat-KV
                // pre-images for keys populated by this generator; record the highest journal
                // height so a future deep-reorg reconciliation unwinding across it rebuilds FKV.
                if let Some(key) = read_tx.last_key(STATE_HISTORY)?
                    && key.len() == 8
                {
                    let mut buf = [0u8; 8];
                    buf.copy_from_slice(&key);
                    let highest_journal = BlockNumber::from_be_bytes(buf);
                    let existing =
                        read_u64_be_misc(read_tx.as_ref(), FKV_INCOMPLETE_JOURNAL_UPTO_KEY)?;
                    let merged = existing.map_or(highest_journal, |cur| cur.max(highest_journal));
                    write_txn.put(
                        MISC_VALUES,
                        FKV_INCOMPLETE_JOURNAL_UPTO_KEY,
                        &merged.to_be_bytes(),
                    )?;
                }
                #[cfg(any(test, feature = "testing"))]
                let detail = || "frontier=ff".to_string();
                crash_point!(FlatKeyValueBeforeWrite, None, detail);
                write_txn.commit()?;
                crash_point!(FlatKeyValueAfterWrite, None, detail);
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
        Ok(FKVGeneratorControlMessage::Stop | FKVGeneratorControlMessage::Restart)
        | Err(TryRecvError::Disconnected) => {
            return Err(StoreError::PivotChanged);
        }
        Ok(FKVGeneratorControlMessage::Continue) => {
            return Err(StoreError::Custom(
                "Unexpected Continue message".to_string(),
            ));
        }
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

pub(crate) fn chain_data_key(index: ChainDataIndex) -> Vec<u8> {
    (index as u8).encode_to_vec()
}

/// Decodes a block number stored as little-endian bytes.
pub(crate) fn decode_block_number(bytes: Vec<u8>) -> Result<BlockNumber, StoreError> {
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

/// The latest canonical header, read on every RPC poll and EVM setup, so readers take no
/// lock: the header sits behind an [`ArcSwap`] and its number in an atomic of its own.
#[derive(Debug, Default, Clone)]
struct LatestBlockHeaderCache {
    current: Arc<LatestBlockHeader>,
}

#[derive(Default)]
struct LatestBlockHeader {
    header: ArcSwap<BlockHeader>,
    number: AtomicU64,
    /// A state root found on disk since the head last changed. Cleared on every update, so
    /// it never outlives the head it was checked for: a head's state is not pruned while
    /// it is the head.
    state_root_on_disk: ArcSwapOption<H256>,
    /// Whether `eth_syncing` found the node synced with nothing it depends on changed
    /// since, read with one atomic load: bit 0 is set once a computed answer was synced,
    /// and the bits above it count the changes to what that answer depends on. A change
    /// clears bit 0 and bumps the count, so an answer computed before it cannot set the
    /// bit afterwards (see [`Store::remember_synced`]).
    known_synced: AtomicU64,
    /// The state roots of the last heads and the states pinned for them (see
    /// [`Store::state_view`]). Changed only under `head_state_lock`, so a state is pinned
    /// only while its root is among those heads'.
    recent_states: ArcSwap<RecentStates>,
    /// Held to change `recent_states`, never while pinning a state.
    head_state_lock: Mutex<()>,
    /// Held by the one caller pinning a recent head's state.
    head_state_refresh: Mutex<()>,
}

/// The state roots of the last [`RECENT_PINNED_STATES`] heads and the states pinned for
/// some of them.
#[derive(Default)]
struct RecentStates {
    /// The heads' state roots, the current head's first, each once.
    roots: Vec<H256>,
    /// The states pinned for those roots, one per root at most, the latest pinned first.
    pinned: Vec<Arc<PinnedState>>,
}

impl std::fmt::Debug for LatestBlockHeader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LatestBlockHeader")
            .field("header", &self.header)
            .field("number", &self.number)
            .field("state_root_on_disk", &self.state_root_on_disk)
            .field("pinned_states", &self.recent_states.load().pinned.len())
            .finish_non_exhaustive()
    }
}

impl LatestBlockHeaderCache {
    pub fn get(&self) -> Arc<BlockHeader> {
        self.current.header.load_full()
    }

    pub fn number(&self) -> BlockNumber {
        self.current.number.load(Ordering::Acquire)
    }

    pub fn update(&self, header: BlockHeader) {
        let number = header.number;
        let state_root = header.state_root;
        self.current.header.store(Arc::new(header));
        self.current.number.store(number, Ordering::Release);
        self.current.state_root_on_disk.store(None);
        // After the head and its state's check changed, so an answer that read them before
        // cannot be remembered.
        self.forget_synced();
        self.head_state_changed(state_root);
    }

    /// Whether the last computed `eth_syncing` answer was synced and nothing it depends on
    /// changed since.
    fn is_known_synced(&self) -> bool {
        self.current.known_synced.load(Ordering::SeqCst) & 1 != 0
    }

    /// The count of changes to what `eth_syncing` depends on, to take before computing an
    /// answer and hand to [`Self::remember_synced`].
    fn sync_inputs_epoch(&self) -> u64 {
        self.current.known_synced.load(Ordering::SeqCst) & !1
    }

    /// Records a synced answer computed after `epoch` was taken, unless anything it
    /// depends on changed since.
    fn remember_synced(&self, epoch: u64) {
        let _ = self.current.known_synced.compare_exchange(
            epoch,
            epoch | 1,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }

    /// Forgets the synced answer, after a change to what it depends on. Clears bit 0 and
    /// bumps the count in one step: an answer remembered just before is forgotten, and one
    /// computed before this cannot be remembered after it.
    fn forget_synced(&self) {
        let known_synced = &self.current.known_synced;
        let mut value = known_synced.load(Ordering::SeqCst);
        while let Err(current) = known_synced.compare_exchange_weak(
            value,
            (value & !1).wrapping_add(2),
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            value = current;
        }
    }

    /// Puts `state_root` first among the recent heads' state roots. The states pinned for
    /// the heads before it stay pinned, held to a recent state's caps, while their roots
    /// stay among the last [`RECENT_PINNED_STATES`]; the others are let go.
    fn head_state_changed(&self, state_root: H256) {
        let (released, demoted) = {
            let _guard = self
                .current
                .head_state_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let current = self.current.recent_states.load_full();
            let mut roots = Vec::with_capacity(RECENT_PINNED_STATES);
            roots.push(state_root);
            roots.extend(
                current
                    .roots
                    .iter()
                    .filter(|root| **root != state_root)
                    .take(RECENT_PINNED_STATES - 1),
            );
            let (pinned, released): (Vec<_>, Vec<_>) = current
                .pinned
                .iter()
                .cloned()
                .partition(|pinned| roots.contains(&pinned.state_root));
            let demoted: Vec<_> = pinned
                .iter()
                .filter(|pinned| pinned.state_root != state_root)
                .cloned()
                .collect();
            self.current
                .recent_states
                .store(Arc::new(RecentStates { roots, pinned }));
            (released, demoted)
        };
        for pinned in demoted {
            limit_to_recent_off_thread(pinned);
        }
        for pinned in released {
            release_off_thread(Some(pinned));
        }
    }

    /// The head's state root.
    fn state_root(&self) -> H256 {
        self.current.header.load().state_root
    }

    /// Whether `state_root` is the state root of the head or of one of the heads just
    /// before it.
    fn is_recent_state_root(&self, state_root: H256) -> bool {
        self.current
            .recent_states
            .load()
            .roots
            .contains(&state_root)
    }

    /// The pinned state that reads `state_root`, if any.
    fn pinned_state(&self, state_root: H256) -> Option<Arc<PinnedState>> {
        self.current
            .recent_states
            .load()
            .pinned
            .iter()
            .find(|pinned| pinned.state_root == state_root)
            .cloned()
    }

    /// The right to pin the head's state, unless another caller is pinning it.
    fn try_begin_refresh(&self) -> Option<MutexGuard<'_, ()>> {
        match self.current.head_state_refresh.try_lock() {
            Ok(guard) => Some(guard),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// Keeps `pinned` for the views that follow while it reads a recent head's state, and
    /// lets it go after [`HEAD_STATE_MAX_AGE`] at the latest.
    fn install_pinned_state(&self, pinned: &Arc<PinnedState>, runtime: &tokio::runtime::Handle) {
        self.install_pinned_state_for(pinned, runtime, HEAD_STATE_MAX_AGE);
    }

    /// [`Self::install_pinned_state`] kept for `max_age` at most. A state pinned before
    /// for the same root, and the oldest pinned state past [`RECENT_PINNED_STATES`], are
    /// let go.
    fn install_pinned_state_for(
        &self,
        pinned: &Arc<PinnedState>,
        runtime: &tokio::runtime::Handle,
        max_age: std::time::Duration,
    ) {
        let replaced = {
            let _guard = self
                .current
                .head_state_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let current = self.current.recent_states.load_full();
            // A root that left the recent heads' since the caller looked must not be pinned.
            if !current.roots.contains(&pinned.state_root) {
                return;
            }
            if current.roots.first() != Some(&pinned.state_root)
                && let Some(reads) = &pinned.reads
            {
                // Pinned for the head, which changed before it was installed; it holds
                // nothing yet.
                reads.recent.store(true, Ordering::Relaxed);
            }
            let mut kept = Vec::with_capacity(RECENT_PINNED_STATES);
            kept.push(pinned.clone());
            let mut replaced = Vec::new();
            for other in &current.pinned {
                if other.state_root == pinned.state_root || kept.len() >= RECENT_PINNED_STATES {
                    replaced.push(other.clone());
                } else {
                    kept.push(other.clone());
                }
            }
            self.current.recent_states.store(Arc::new(RecentStates {
                roots: current.roots.clone(),
                pinned: kept,
            }));
            replaced
        };
        for pinned in replaced {
            release_off_thread(Some(pinned));
        }
        let current = Arc::downgrade(&self.current);
        let expiring = pinned.id;
        runtime.spawn(async move {
            tokio::time::sleep(max_age).await;
            if let Some(current) = current.upgrade() {
                LatestBlockHeaderCache { current }
                    .release_pinned_states(|pinned| pinned.id == expiring);
            }
        });
    }

    /// Lets go of the pinned states `release` picks.
    fn release_pinned_states(&self, release: impl Fn(&Arc<PinnedState>) -> bool) {
        let released = {
            let _guard = self
                .current
                .head_state_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let current = self.current.recent_states.load_full();
            if !current.pinned.iter().any(&release) {
                return;
            }
            let (released, kept): (Vec<_>, Vec<_>) = current
                .pinned
                .iter()
                .cloned()
                .partition(|pinned| release(pinned));
            self.current.recent_states.store(Arc::new(RecentStates {
                roots: current.roots.clone(),
                pinned: kept,
            }));
            released
        };
        for pinned in released {
            release_off_thread(Some(pinned));
        }
    }

    fn state_root_known_on_disk(&self, state_root: H256) -> bool {
        self.current
            .state_root_on_disk
            .load()
            .as_deref()
            .is_some_and(|known| *known == state_root)
    }

    /// Remembers `state_root` only while it is still the head's: a root checked for a head
    /// that has since been replaced may be pruned, so it must not be remembered as on disk.
    fn remember_state_root_on_disk(&self, state_root: H256) {
        if self.current.header.load().state_root != state_root {
            return;
        }
        self.current
            .state_root_on_disk
            .store(Some(Arc::new(state_root)));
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
pub fn read_store_schema_version(path: &Path) -> Result<Option<u64>, StoreError> {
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

/// The number of transactions in a block's body, and those of its transactions asked for by
/// index, each `None` past the last.
type BlockTransactionsAt = (usize, Vec<Option<Transaction>>);

/// A log [`Store::scan_block_logs_sync`] matched: its receipt's index in the block, its index
/// among the logs of the block's successful receipts, and the log.
type MatchedBlockLog = (usize, u64, Log);

/// The receipts stored for block `block_hash` from `start_index` on, at most `max_count` of
/// them, read with one prefix iteration that seeks straight to the first.
fn read_receipts_from_index(
    backend: &dyn StorageBackend,
    block_hash: &BlockHash,
    start_index: u64,
    max_count: Option<usize>,
) -> Result<Vec<Receipt>, StoreError> {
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
}

/// The canonical hash of `block_number` read from the database, kept in `canonical` unless
/// a write to the canonical table commits while it is read, or the height is older than the
/// last [`CANONICAL_HASH_SLOTS`] below `latest_number`: kept, an old height requested by a
/// client would take the slot of a recent one the forkchoice reads.
fn read_canonical_block_hash(
    backend: &dyn StorageBackend,
    canonical: &CanonicalChainCache,
    block_number: BlockNumber,
    latest_number: BlockNumber,
) -> Result<Option<BlockHash>, StoreError> {
    let epoch = canonical.epoch();
    let mut decoded: Option<Result<BlockHash, StoreError>> = None;
    let io_start =
        ethrex_common::utils::backend_read_metrics::is_active().then(std::time::Instant::now);
    let mut io_elapsed = None;
    let lookup = backend.get_pinned_with(
        CANONICAL_BLOCK_HASHES,
        block_number.to_le_bytes().as_slice(),
        &mut |bytes| {
            if let Some(start) = io_start {
                io_elapsed = Some(start.elapsed());
            }
            decoded = Some(H256::decode(bytes).map_err(StoreError::from));
        },
    );
    if let Some(start) = io_start {
        ethrex_common::utils::backend_read_metrics::record_duration(
            io_elapsed.unwrap_or_else(|| start.elapsed()),
        );
    }
    lookup?;
    let hash = decoded.transpose()?;
    if let Some(hash) = hash
        && block_number.saturating_add(CANONICAL_HASH_SLOTS as u64) > latest_number
    {
        canonical.fill(epoch, block_number, hash);
    }
    Ok(hash)
}

/// The first of `locations`, followed by the ones the transaction index holds for
/// `transaction_hash`, whose block is the canonical one at its height.
fn canonical_transaction_location(
    backend: &dyn StorageBackend,
    transaction_hash: H256,
    mut locations: Vec<(BlockNumber, BlockHash, Index)>,
) -> Result<Option<(BlockNumber, BlockHash, Index)>, StoreError> {
    let tx = backend.begin_read()?;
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

/// The number of transactions in an RLP-encoded block body, and its transactions at
/// `indices` (ascending), each `None` past the last one. Only those transactions are
/// decoded; the others are skipped over as [`decode_body_transaction`] skips them.
fn decode_body_transactions_at(
    body_rlp: &[u8],
    indices: &[usize],
) -> Result<(usize, Vec<Option<Transaction>>), RLPDecodeError> {
    debug_assert!(indices.is_sorted(), "indices must be ascending");
    let (is_list, body, _) = decode_rlp_item(body_rlp)?;
    if !is_list {
        return Err(RLPDecodeError::UnexpectedString);
    }
    let (is_list, mut transactions, _) = decode_rlp_item(body)?;
    if !is_list {
        return Err(RLPDecodeError::UnexpectedString);
    }
    let mut selected = Vec::with_capacity(indices.len());
    let mut wanted = indices.iter().copied().peekable();
    let mut count = 0;
    while !transactions.is_empty() {
        if wanted.next_if_eq(&count).is_some() {
            let (transaction, rest) = Transaction::decode_unfinished(transactions)?;
            // An index asked for more than once gets the same transaction each time.
            while wanted.next_if_eq(&count).is_some() {
                selected.push(Some(transaction.clone()));
            }
            selected.push(Some(transaction));
            transactions = rest;
        } else {
            (_, _, transactions) = decode_rlp_item(transactions)?;
        }
        count += 1;
    }
    selected.resize(indices.len(), None);
    Ok((count, selected))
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

    /// Every subset of a body's indices, repeats and indices past the end included, SHALL
    /// decode to the whole body's transactions at those indices, with the body's count.
    #[test]
    fn selected_transactions_match_the_whole_body() {
        let body = BlockBody {
            transactions: transactions(),
            ommers: vec![],
            withdrawals: None,
        };
        let rlp = body.encode_to_vec();
        let count = body.transactions.len();
        let encoded = |transaction: &Option<Transaction>| {
            transaction
                .as_ref()
                .map(|transaction| transaction.encode_to_vec())
        };
        for indices in [
            vec![],
            vec![0],
            vec![count - 1],
            vec![1, 3, 4],
            vec![2, 2, 5],
            vec![0, 1, 2, 3, 4, 5],
            vec![4, count, count + 7],
        ] {
            let (decoded_count, selected) = decode_body_transactions_at(&rlp, &indices).unwrap();
            assert_eq!(decoded_count, count, "{indices:?}");
            let expected: Vec<_> = indices
                .iter()
                .map(|&index| body.transactions.get(index).cloned())
                .collect();
            assert_eq!(
                selected.iter().map(encoded).collect::<Vec<_>>(),
                expected.iter().map(encoded).collect::<Vec<_>>(),
                "{indices:?}"
            );
        }
        let (empty_count, none) =
            decode_body_transactions_at(&BlockBody::default().encode_to_vec(), &[0, 2]).unwrap();
        assert_eq!(empty_count, 0);
        assert!(none.iter().all(Option::is_none));
    }

    #[tokio::test]
    async fn reads_selected_transactions_of_a_stored_body() {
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
        let (count, selected) = store
            .get_block_transactions_at(hash, vec![1, 4, expected.len()])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(count, expected.len());
        assert_eq!(
            selected[0].as_ref().unwrap().encode_to_vec(),
            expected[1].encode_to_vec()
        );
        assert_eq!(
            selected[1].as_ref().unwrap().encode_to_vec(),
            expected[4].encode_to_vec()
        );
        assert!(selected[2].is_none());
        assert_eq!(
            store
                .get_block_body_by_hash_sync(hash)
                .unwrap()
                .unwrap()
                .transactions
                .len(),
            expected.len()
        );
        assert!(
            store
                .get_block_transactions_at(H256::repeat_byte(9), vec![0])
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .get_block_body_by_hash_sync(H256::repeat_byte(9))
                .unwrap()
                .is_none()
        );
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

    const MIB: u64 = 1024 * 1024;

    /// The default budget SHALL be split into the most shards, a budget too small to give
    /// each shard room for the largest contracts SHALL stay one shard, and the shards SHALL
    /// share the whole budget, which the cache still reports.
    #[test]
    fn sharded_code_cache_splits_its_budget_by_size() {
        for (budget, shards) in [
            (CODE_CACHE_MAX_SIZE, CODE_CACHE_MAX_SHARDS),
            (300 * MIB, 32),
            (16 * MIB, 2),
            (16 * MIB - 1, 1),
            (MIB, 1),
            (0, 1),
        ] {
            let cache = ShardedCodeCache::new(budget);
            assert_eq!(cache.shards.len(), shards, "budget {budget}");
            let shared: u64 = cache
                .shards
                .iter()
                .map(|shard| shard.lock().unwrap().max_size)
                .sum();
            assert!(shared <= budget, "budget {budget}");
            assert!(budget - shared < shards as u64, "budget {budget}");
            assert_eq!(cache.max_size, budget);
        }
    }

    /// Codes inserted from many threads at once SHALL all be found until evicted, and the
    /// shards SHALL never hold more than the budget between them.
    #[test]
    fn sharded_code_cache_holds_its_budget_under_concurrent_use() {
        let cache = Arc::new(ShardedCodeCache::new(16 * MIB));
        let threads: Vec<_> = (0..8u64)
            .map(|thread| {
                let cache = cache.clone();
                std::thread::spawn(move || {
                    for i in 0..64 {
                        let code = numbered_code(thread * 1000 + i, 32 * 1024);
                        cache.shard(&code.hash).unwrap().insert(&code).unwrap();
                        let cached = cache.shard(&code.hash).unwrap().get(&code.hash).unwrap();
                        assert_eq!(cached.map(|cached| cached.hash), Some(code.hash));
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let held: u64 = cache
            .shards
            .iter()
            .map(|shard| shard.lock().unwrap().cache_size)
            .sum();
        // 512 codes of 32 KiB do not fit in 16 MiB, so eviction ran.
        assert!(held <= 16 * MIB, "{held}");
        assert!(held > 8 * MIB, "{held}");
    }

    /// The store SHALL find a code through its shard after reading it once, and its
    /// metadata likewise.
    #[test]
    fn store_reads_codes_and_lengths_through_the_shards() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let code = numbered_code(7, 100);
        store
            .account_code_cache
            .shard(&code.hash)
            .unwrap()
            .insert(&code)
            .unwrap();
        assert_eq!(
            store
                .get_account_code(code.hash)
                .unwrap()
                .map(|code| code.hash),
            Some(code.hash)
        );
        assert!(store.code_exists(code.hash).unwrap());
        assert_eq!(
            store
                .get_account_codes_batch(&[code.hash, H256::repeat_byte(9), code.hash])
                .unwrap()
                .iter()
                .map(|code| code.as_ref().map(|code| code.hash))
                .collect::<Vec<_>>(),
            vec![Some(code.hash), None, Some(code.hash)]
        );
        assert_eq!(
            store
                .get_code_metadata(code.hash)
                .unwrap()
                .map(|meta| meta.length),
            Some(100)
        );
        assert!(
            store
                .code_metadata_cache
                .shard(&code.hash)
                .unwrap()
                .contains(&code.hash)
        );
    }

    /// The flat state cache, the block cache ceiling and the default bytecode cache SHALL
    /// follow the detected memory limit: nothing for the flat state cache without a limit or
    /// under 8 GiB, 2 GiB with a 10 GiB ceiling and 1.25 GiB of bytecode up to 32 GiB, and
    /// 4 GiB with the usual 12 GiB and 2 GiB above it.
    #[test]
    fn caches_follow_the_detected_memory_limit() {
        const GIB: usize = 1024 * 1024 * 1024;
        let off = FlatStateCacheBudget::default();
        let constrained = FlatStateCacheBudget {
            slot_bytes: 3 * GIB / 2,
            account_bytes: GIB / 2,
        };
        let large = FlatStateCacheBudget {
            slot_bytes: 3 * GIB,
            account_bytes: GIB,
        };
        let cases = [
            (
                None,
                off,
                MAX_ROCKSDB_BLOCK_CACHE_SIZE_BYTES,
                CODE_CACHE_MAX_SIZE,
            ),
            (Some(4 * GIB), off, 4 * GIB * 40 / 100, CODE_CACHE_MAX_SIZE),
            (
                Some(8 * GIB - 1),
                off,
                (8 * GIB - 1) * 40 / 100,
                CODE_CACHE_MAX_SIZE,
            ),
            (
                Some(8 * GIB),
                constrained,
                8 * GIB * 40 / 100,
                CONSTRAINED_CODE_CACHE_SIZE,
            ),
            (
                Some(16 * GIB),
                constrained,
                16 * GIB * 40 / 100,
                CONSTRAINED_CODE_CACHE_SIZE,
            ),
            (
                Some(31 * GIB),
                constrained,
                10 * GIB,
                CONSTRAINED_CODE_CACHE_SIZE,
            ),
            (
                Some(32 * GIB),
                constrained,
                10 * GIB,
                CONSTRAINED_CODE_CACHE_SIZE,
            ),
            (Some(33 * GIB), large, 12 * GIB, CODE_CACHE_MAX_SIZE),
            (Some(64 * GIB), large, 12 * GIB, CODE_CACHE_MAX_SIZE),
        ];
        for (limit, flat, block_cache, code) in cases {
            assert_eq!(flat_state_cache_budget_for(limit), flat, "{limit:?}");
            assert_eq!(
                rocksdb_block_cache_size_beside_flat_state_for(limit),
                block_cache,
                "{limit:?}"
            );
            assert_eq!(code_cache_size_for(limit), code, "{limit:?}");
        }
        // On a 31 GiB host the flat state cache costs less than the two caches give up.
        let given_up =
            (12 * GIB - 10 * GIB) as u64 + (CODE_CACHE_MAX_SIZE - CONSTRAINED_CODE_CACHE_SIZE);
        let taken = (constrained.slot_bytes + constrained.account_bytes) as u64;
        assert!(taken <= given_up);
    }

    /// An in-memory store SHALL leave the flat state cache off and keep the full bytecode
    /// budget, whatever the host.
    #[test]
    fn in_memory_stores_leave_the_flat_state_cache_off() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        assert!(!store.flat_state_cache_budget().is_enabled());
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
        let pivot_header = BlockHeader {
            number: 9,
            state_root: pivot_root,
            ..Default::default()
        };
        let pivot_hash = pivot_header.hash();
        let old_b10_header = BlockHeader {
            number: 10,
            parent_hash: pivot_hash,
            state_root: H256::repeat_byte(0x0a),
            ..Default::default()
        };
        let old_b10_hash = old_b10_header.hash();
        {
            let mut tx = backend.begin_write().unwrap();
            tx.put(
                HEADERS,
                &pivot_hash.encode_to_vec(),
                BlockHeaderRLP::from(pivot_header).bytes(),
            )
            .unwrap();
            tx.put(
                HEADERS,
                &old_b10_hash.encode_to_vec(),
                BlockHeaderRLP::from(old_b10_header).bytes(),
            )
            .unwrap();
            for (n, parent_root, block_hash) in [
                (10u64, pivot_root, old_b10_hash),
                (11, H256::repeat_byte(0x0a), H256::repeat_byte(11)),
            ] {
                let entry = JournalEntry {
                    block_hash,
                    parent_state_root: parent_root,
                    account_trie_diff: vec![(vec![0x00, n as u8], None)],
                    storage_trie_diff: vec![],
                    account_flat_diff: vec![],
                    storage_flat_diff: vec![],
                };
                tx.put(STATE_HISTORY, &n.to_be_bytes(), &entry.encode())
                    .unwrap();
            }
            tx.commit().unwrap();
        }
        store.install_overlay_for_reorg(11, 10, |_| None).unwrap();
        {
            let marker = DeepReorgMarker {
                pivot_number: 9,
                pivot_hash,
                old_tip_number: 11,
                old_tip_hash: H256::repeat_byte(11),
            };
            let mut tx = backend.begin_write().unwrap();
            tx.put(MISC_VALUES, DEEP_REORG_MARKER_KEY, &marker.encode())
                .unwrap();
            tx.commit().unwrap();
        }
        store.arm_overlay_reconciliation().unwrap();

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

        // Force sequential path by applying one account at a time onto an identical trie
        // backed by the same pinned context.
        let mut seq_trie = store.open_state_trie(EMPTY_TRIE_HASH).unwrap();
        let seq_ctx = store.open_trie_read_context(EMPTY_TRIE_HASH).unwrap();
        let mut seq_root = EMPTY_TRIE_HASH;
        for u in &updates {
            let step = store
                .apply_account_updates_from_trie_batch_with_ctx(
                    &mut seq_trie,
                    std::iter::once(u),
                    &seq_ctx,
                )
                .unwrap();
            seq_root = step.state_trie_hash;
        }

        assert_eq!(par_res.state_trie_hash, seq_root);
        assert_eq!(par_res.storage_updates.len(), 24);
    }

    #[test]
    fn witness_storage_wipe_preserves_pre_wipe_nodes_and_excludes_old_slots() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let addr = Address::from_low_u64_be(0x7777);
        let slot_old = H256::from_low_u64_be(1);
        let slot_new = H256::from_low_u64_be(2);

        // Seed parent state with `addr` holding `slot_old = 42`.
        let mut init_storage = ethrex_common::seeded_hash::SeededHashMap::default();
        init_storage.insert(slot_old, U256::from(42));
        let init_update = AccountUpdate {
            address: addr,
            removed: false,
            info: Some(AccountInfo {
                nonce: 1,
                balance: U256::from(100),
                code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            }),
            code: None,
            added_storage: init_storage,
            removed_storage: false,
        };
        let mut init_trie = store.open_state_trie(EMPTY_TRIE_HASH).unwrap();
        let init_list = store
            .apply_account_updates_from_trie_batch(&mut init_trie, std::iter::once(&init_update))
            .unwrap();
        let parent_root = init_list.state_trie_hash;
        let init_layer: Vec<(Nibbles, Vec<u8>)> = init_list
            .storage_updates
            .into_iter()
            .flat_map(|(account_hash, nodes)| {
                nodes
                    .into_iter()
                    .map(move |(path, node)| (apply_prefix(Some(account_hash), path), node))
            })
            .chain(init_list.state_updates)
            .collect();
        {
            let mut guard = store.trie_cache.write().unwrap();
            let mut updated = (**guard).clone();
            updated.put_batch(
                EMPTY_TRIE_HASH,
                parent_root,
                1,
                H256::from_low_u64_be(1),
                init_layer,
            );
            *guard = Arc::new(updated);
        }

        let view = store
            .unshared_state_view(parent_root)
            .unwrap()
            .expect("parent state pins");
        let parent_account = view
            .account_state(addr)
            .unwrap()
            .expect("account exists in parent");
        assert_ne!(parent_account.storage_root, EMPTY_TRIE_HASH);

        // Simulate witness collection: read `slot_old` from the parent storage trie so
        // `storage_tries` already has an `Occupied` entry holding the pre-wipe witness nodes.
        let hashed_addr = hash_address_fixed(&addr);
        let parent_storage_trie = view
            .open_working_storage_trie(hashed_addr, parent_account.storage_root)
            .unwrap();
        let (pre_wipe_witness, pre_wipe_trie) = TrieLogger::open_trie(parent_storage_trie);
        assert!(pre_wipe_trie.get(&hash_key(&slot_old)).unwrap().is_some());
        let pre_wipe_node_hashes: std::collections::BTreeSet<_> =
            pre_wipe_witness.lock().unwrap().keys().copied().collect();
        assert!(!pre_wipe_node_hashes.is_empty());

        let mut storage_tries = StorageTries::new();
        storage_tries.insert(addr, (pre_wipe_witness, pre_wipe_trie));

        // Now apply a wipe (`removed_storage = true`) + new slot write (`slot_new = 99`).
        let mut post_storage = ethrex_common::seeded_hash::SeededHashMap::default();
        post_storage.insert(slot_new, U256::from(99));
        let wipe_update = AccountUpdate {
            address: addr,
            removed: false,
            info: Some(AccountInfo {
                nonce: 2,
                balance: U256::from(100),
                code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            }),
            code: None,
            added_storage: post_storage.clone(),
            removed_storage: true,
        };
        let working_state_trie = view.open_working_state_trie().unwrap();
        let (out_storage_tries, out_list) = store
            .apply_account_updates_from_trie_with_witness_in_view(
                working_state_trie,
                &[wipe_update],
                storage_tries,
                Some(&view),
            )
            .unwrap();

        // Pre-wipe witness nodes must still be preserved in the returned witness map.
        let (out_witness, _) = out_storage_tries
            .get(&addr)
            .expect("storage trie entry retained");
        let out_node_hashes: std::collections::BTreeSet<_> =
            out_witness.lock().unwrap().keys().copied().collect();
        assert!(
            pre_wipe_node_hashes.is_subset(&out_node_hashes),
            "pre-wipe witness nodes must be preserved across removed_storage"
        );

        // Compute the expected clean post-state root containing ONLY `slot_new = 99` (no `slot_old`).
        let clean_update = AccountUpdate {
            address: addr,
            removed: false,
            info: Some(AccountInfo {
                nonce: 2,
                balance: U256::from(100),
                code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            }),
            code: None,
            added_storage: post_storage,
            removed_storage: false,
        };
        let mut clean_trie = Trie::new_temp();
        let clean_list = store
            .apply_account_updates_from_trie_batch(&mut clean_trie, std::iter::once(&clean_update))
            .unwrap();
        assert_eq!(
            out_list.state_trie_hash, clean_list.state_trie_hash,
            "post-wipe state root must exclude pre-wipe slots"
        );

        // Install `out_list` into `store.trie_cache` (with `fkv_complete = true`) and verify
        // that flat storage reads on the post-wipe non-empty storage root hide `slot_old` via
        // its tombstone while returning `slot_new = 99`.
        let post_root = out_list.state_trie_hash;
        let post_layer: Vec<(Nibbles, Vec<u8>)> = out_list
            .storage_updates
            .into_iter()
            .flat_map(|(account_hash, nodes)| {
                nodes
                    .into_iter()
                    .map(move |(path, node)| (apply_prefix(Some(account_hash), path), node))
            })
            .chain(out_list.state_updates)
            .collect();
        {
            let mut guard = store.trie_cache.write().unwrap();
            let mut updated = (**guard).clone();
            updated.put_batch(
                parent_root,
                post_root,
                2,
                H256::from_low_u64_be(2),
                post_layer,
            );
            *guard = Arc::new(updated);
        }
        {
            let mut tx = store.backend.begin_write().unwrap();
            tx.put(MISC_VALUES, b"last_written", &[0xff]).unwrap();
            tx.commit().unwrap();
        }
        store.fkv_complete.store(true, Ordering::Release);
        let post_view = store
            .unshared_state_view(post_root)
            .unwrap()
            .expect("post-wipe state pins");
        let post_acct = post_view
            .account_state(addr)
            .unwrap()
            .expect("account exists post-wipe");
        assert_ne!(post_acct.storage_root, EMPTY_TRIE_HASH);
        assert_eq!(
            post_view
                .storage_at_with_root(addr, hashed_addr, post_acct.storage_root, slot_old)
                .unwrap(),
            None,
            "flat lookup must not surface pre-wipe slot after storage wipe"
        );
        assert_eq!(
            post_view
                .storage_at_with_root(addr, hashed_addr, post_acct.storage_root, slot_new)
                .unwrap(),
            Some(U256::from(99)),
            "flat lookup must return post-wipe slot"
        );
    }

    #[test]
    fn witness_update_rejects_mismatched_view_and_tombstones_removed_account_storage() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let addr = Address::from_low_u64_be(0x7788);
        let hashed_addr = hash_address_fixed(&addr);
        let slot_old = H256::from_low_u64_be(0x11);
        let slot_new = H256::from_low_u64_be(0x22);

        // Parent state on disk: `addr` with `slot_old = 42`.
        let mut init_storage = ethrex_common::seeded_hash::SeededHashMap::default();
        init_storage.insert(slot_old, U256::from(42));
        let init_update = AccountUpdate {
            address: addr,
            removed: false,
            info: Some(AccountInfo {
                nonce: 1,
                balance: U256::from(100),
                code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            }),
            code: None,
            added_storage: init_storage,
            removed_storage: false,
        };
        let mut parent_trie = store.open_direct_state_trie(EMPTY_TRIE_HASH).unwrap();
        let init_list = store
            .apply_account_updates_from_trie_batch(&mut parent_trie, std::iter::once(&init_update))
            .unwrap();
        let mut write_txn = store.backend.begin_write().unwrap();
        for (path, node) in &init_list.state_updates {
            if path.is_leaf() {
                write_txn
                    .put(ACCOUNT_FLATKEYVALUE, path.as_ref(), node)
                    .unwrap();
            } else {
                write_txn
                    .put(ACCOUNT_TRIE_NODES, path.as_ref(), node)
                    .unwrap();
            }
        }
        for (account_hash, nodes) in &init_list.storage_updates {
            for (path, node) in nodes {
                let prefixed = apply_prefix(Some(*account_hash), path.clone());
                if path.is_leaf() {
                    write_txn
                        .put(STORAGE_FLATKEYVALUE, prefixed.as_ref(), node)
                        .unwrap();
                } else {
                    write_txn
                        .put(STORAGE_TRIE_NODES, prefixed.as_ref(), node)
                        .unwrap();
                }
            }
        }
        write_txn.commit().unwrap();
        let parent_root = init_list.state_trie_hash;

        // Mismatched `state_view` root must be rejected.
        let empty_view = store
            .unshared_state_view(EMPTY_TRIE_HASH)
            .unwrap()
            .expect("empty view");
        let parent_view = store
            .unshared_state_view(parent_root)
            .unwrap()
            .expect("parent view");
        let mismatch = store.apply_account_updates_from_trie_with_witness_in_view(
            parent_view.open_working_state_trie().unwrap(),
            &[AccountUpdate::removed(addr)],
            StorageTries::new(),
            Some(&empty_view),
        );
        assert!(
            mismatch.is_err(),
            "mismatched state_view root must be rejected"
        );

        // Removing the account (`removed = true`) must emit flat-KV tombstones for `slot_old`.
        let (_, removed_list) = store
            .apply_account_updates_from_trie_with_witness_in_view(
                parent_view.open_working_state_trie().unwrap(),
                &[AccountUpdate::removed(addr)],
                StorageTries::new(),
                Some(&parent_view),
            )
            .unwrap();
        let removed_root = removed_list.state_trie_hash;
        let removed_layer: Vec<(Nibbles, Vec<u8>)> = removed_list
            .storage_updates
            .into_iter()
            .flat_map(|(account_hash, nodes)| {
                nodes
                    .into_iter()
                    .map(move |(path, node)| (apply_prefix(Some(account_hash), path), node))
            })
            .chain(removed_list.state_updates)
            .collect();
        {
            let mut guard = store.trie_cache.write().unwrap();
            let mut updated = (**guard).clone();
            updated.put_batch(
                parent_root,
                removed_root,
                2,
                H256::from_low_u64_be(2),
                removed_layer,
            );
            *guard = Arc::new(updated);
        }

        // Recreate `addr` in the next block with only `slot_new = 99` and verify flat reads hide `slot_old`.
        let mut recreate_storage = ethrex_common::seeded_hash::SeededHashMap::default();
        recreate_storage.insert(slot_new, U256::from(99));
        let recreate_update = AccountUpdate {
            address: addr,
            removed: false,
            info: Some(AccountInfo {
                nonce: 1,
                balance: U256::from(50),
                code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            }),
            code: None,
            added_storage: recreate_storage,
            removed_storage: false,
        };
        let removed_view = store
            .unshared_state_view(removed_root)
            .unwrap()
            .expect("removed view");
        let (_, recreated_list) = store
            .apply_account_updates_from_trie_with_witness_in_view(
                removed_view.open_working_state_trie().unwrap(),
                &[recreate_update],
                StorageTries::new(),
                Some(&removed_view),
            )
            .unwrap();
        let recreated_root = recreated_list.state_trie_hash;
        let recreated_layer: Vec<(Nibbles, Vec<u8>)> = recreated_list
            .storage_updates
            .into_iter()
            .flat_map(|(account_hash, nodes)| {
                nodes
                    .into_iter()
                    .map(move |(path, node)| (apply_prefix(Some(account_hash), path), node))
            })
            .chain(recreated_list.state_updates)
            .collect();
        {
            let mut guard = store.trie_cache.write().unwrap();
            let mut updated = (**guard).clone();
            updated.put_batch(
                removed_root,
                recreated_root,
                3,
                H256::from_low_u64_be(3),
                recreated_layer,
            );
            *guard = Arc::new(updated);
        }
        {
            let mut tx = store.backend.begin_write().unwrap();
            tx.put(MISC_VALUES, b"last_written", &[0xff]).unwrap();
            tx.commit().unwrap();
        }
        store.fkv_complete.store(true, Ordering::Release);
        let recreated_view = store
            .unshared_state_view(recreated_root)
            .unwrap()
            .expect("recreated view");
        let recreated_acct = recreated_view
            .account_state(addr)
            .unwrap()
            .expect("recreated account");
        assert_ne!(recreated_acct.storage_root, EMPTY_TRIE_HASH);
        assert_eq!(
            recreated_view
                .storage_at_with_root(addr, hashed_addr, recreated_acct.storage_root, slot_old)
                .unwrap(),
            None,
            "removed account's old storage slot must not resurface after recreation"
        );
        assert_eq!(
            recreated_view
                .storage_at_with_root(addr, hashed_addr, recreated_acct.storage_root, slot_new)
                .unwrap(),
            Some(U256::from(99)),
        );
    }

    #[test]
    fn can_pin_state_rejects_detached_fork_layer() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let addr_base = Address::from_low_u64_be(0x1001);
        let base_root = write_account_nonce(&store, EMPTY_TRIE_HASH, addr_base, 1);

        // Build two forks off `base_root` in `trie_cache`:
        //   Fork A: base_root -> fork_a1 (id 1) -> fork_a2 (id 3)
        //   Canon:  base_root -> canon_1 (id 2)
        // Committing `canon_1` prunes `fork_a1` (id 1 < id 2) while retaining `fork_a2` (id 3 > id 2)
        // as a detached layer whose parent `fork_a1` is gone!
        let make_layer = |parent_root: H256, addr: Address, nonce: u64| -> (H256, Vec<TrieNode>) {
            let mut trie = store.open_state_trie(parent_root).unwrap();
            let acct = AccountState {
                nonce,
                ..Default::default()
            };
            trie.insert(
                hash_address_fixed(&addr).as_bytes().to_vec(),
                acct.encode_to_vec(),
            )
            .unwrap();
            collect_state_trie_changes(&mut trie)
        };

        let (fork_a1, a1_nodes) = make_layer(base_root, Address::from_low_u64_be(0x2001), 1);
        {
            let mut guard = store.trie_cache.write().unwrap();
            let mut updated = (**guard).clone();
            updated.put_batch(base_root, fork_a1, 2, H256::from_low_u64_be(21), a1_nodes);
            *guard = Arc::new(updated);
        }
        let (canon_1, c1_nodes) = make_layer(base_root, Address::from_low_u64_be(0x3001), 1);
        {
            let mut guard = store.trie_cache.write().unwrap();
            let mut updated = (**guard).clone();
            updated.put_batch(base_root, canon_1, 2, H256::from_low_u64_be(22), c1_nodes);
            *guard = Arc::new(updated);
        }
        let (fork_a2, a2_nodes) = make_layer(fork_a1, Address::from_low_u64_be(0x2002), 2);
        {
            let mut guard = store.trie_cache.write().unwrap();
            let mut updated = (**guard).clone();
            updated.put_batch(fork_a1, fork_a2, 3, H256::from_low_u64_be(31), a2_nodes);
            *guard = Arc::new(updated);
        }

        assert!(store.can_pin_state(fork_a2).unwrap());

        // Commit `canon_1` to disk and prune older layers (`fork_a1`), detaching `fork_a2`.
        let committed = {
            let mut guard = store.trie_cache.write().unwrap();
            let mut updated = (**guard).clone();
            let committed = updated.commit(canon_1).expect("commit canon_1");
            *guard = Arc::new(updated);
            committed
        };
        let mut write_txn = store.backend.begin_write().unwrap();
        for layer in committed {
            for (path, node) in layer.nodes {
                if path.last() == Some(&16) {
                    write_txn.put(ACCOUNT_FLATKEYVALUE, &path, &node).unwrap();
                } else {
                    write_txn.put(ACCOUNT_TRIE_NODES, &path, &node).unwrap();
                }
            }
        }
        write_txn.commit().unwrap();

        // `fork_a2` is still present in `trie_cache`, but detached from disk!
        assert!(store.is_state_in_layer_cache(fork_a2).unwrap());
        assert!(
            !store.can_pin_state(fork_a2).unwrap(),
            "can_pin_state must reject a detached fork layer whose ancestor was pruned"
        );
        assert!(store.unshared_state_view(fork_a2).unwrap().is_none());
        assert!(store.can_pin_state(canon_1).unwrap());
        // `is_block_validated_and_pinnable` must only accept blocks explicitly recorded as
        // validated at their state root (rejecting unvalidated `ACCEPTED` blocks and
        // witness-only layers, while supporting multiple validated blocks sharing one root).
        let (fork_b1, b1_nodes) = make_layer(canon_1, Address::from_low_u64_be(0x4001), 9);
        let fork_b1_hash = H256::from_low_u64_be(41);
        let fork_b2_hash = H256::from_low_u64_be(42);
        let unrelated_hash = H256::from_low_u64_be(999);
        {
            let mut guard = store.trie_cache.write().unwrap();
            let mut updated = (**guard).clone();
            updated.put_batch(canon_1, fork_b1, 3, fork_b1_hash, b1_nodes);
            updated.mark_block_validated(fork_b1_hash, 3, base_root, fork_b1);
            updated.mark_block_validated(fork_b2_hash, 3, base_root, fork_b1);
            *guard = Arc::new(updated);
        }
        assert!(
            store
                .is_block_validated_and_pinnable(fork_b1_hash, 3, fork_b1)
                .unwrap()
        );
        assert!(
            store
                .is_block_validated_and_pinnable(fork_b2_hash, 3, fork_b1)
                .unwrap(),
            "second validated block sharing the same state root must also be recognized"
        );
        assert!(
            !store
                .is_block_validated_and_pinnable(unrelated_hash, 3, fork_b1)
                .unwrap(),
            "unvalidated block_hash must not match another block's layer"
        );
    }

    #[test]
    fn batch_writer_and_witness_replay_handle_write_then_wipe_and_witness_only_empty_wipe() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let addr = Address::from_low_u64_be(0x8899);
        let hashed_addr = hash_address_fixed(&addr);
        let slot_old = H256::from_low_u64_be(0x01);
        let slot_mid = H256::from_low_u64_be(0x02);
        let slot_new = H256::from_low_u64_be(0x03);

        let mut init_storage = ethrex_common::seeded_hash::SeededHashMap::default();
        init_storage.insert(slot_old, U256::from(11));
        let init_update = AccountUpdate {
            address: addr,
            removed: false,
            info: Some(AccountInfo {
                nonce: 1,
                balance: U256::from(100),
                code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            }),
            code: None,
            added_storage: init_storage,
            removed_storage: false,
        };
        let mut parent_trie = store.open_direct_state_trie(EMPTY_TRIE_HASH).unwrap();
        let init_list = store
            .apply_account_updates_from_trie_batch(&mut parent_trie, std::iter::once(&init_update))
            .unwrap();
        let mut write_txn = store.backend.begin_write().unwrap();
        for (path, node) in &init_list.state_updates {
            if path.is_leaf() {
                write_txn
                    .put(ACCOUNT_FLATKEYVALUE, path.as_ref(), node)
                    .unwrap();
            } else {
                write_txn
                    .put(ACCOUNT_TRIE_NODES, path.as_ref(), node)
                    .unwrap();
            }
        }
        for (account_hash, nodes) in &init_list.storage_updates {
            for (path, node) in nodes {
                let prefixed = apply_prefix(Some(*account_hash), path.clone());
                if path.is_leaf() {
                    write_txn
                        .put(STORAGE_FLATKEYVALUE, prefixed.as_ref(), node)
                        .unwrap();
                } else {
                    write_txn
                        .put(STORAGE_TRIE_NODES, prefixed.as_ref(), node)
                        .unwrap();
                }
            }
        }
        write_txn.commit().unwrap();
        let parent_root = init_list.state_trie_hash;

        // 1. Write-then-wipe for the same address in one batch (full witness replay + batch writer).
        let mut mid_storage = ethrex_common::seeded_hash::SeededHashMap::default();
        mid_storage.insert(slot_mid, U256::from(22));
        let mut new_storage = ethrex_common::seeded_hash::SeededHashMap::default();
        new_storage.insert(slot_new, U256::from(33));
        let write_update = AccountUpdate {
            address: addr,
            removed: false,
            info: None,
            code: None,
            added_storage: mid_storage,
            removed_storage: false,
        };
        let wipe_update = AccountUpdate {
            address: addr,
            removed: false,
            info: None,
            code: None,
            added_storage: new_storage,
            removed_storage: true,
        };
        let parent_view = store
            .unshared_state_view(parent_root)
            .unwrap()
            .expect("parent view");
        let (_, witness_list) = store
            .apply_account_updates_from_trie_with_witness_in_view(
                parent_view.open_working_state_trie().unwrap(),
                &[write_update.clone(), wipe_update.clone()],
                StorageTries::new(),
                Some(&parent_view),
            )
            .unwrap();
        let mut batch_trie = store.open_state_trie(parent_root).unwrap();
        let batch_list = store
            .apply_account_updates_from_trie_batch(&mut batch_trie, [&write_update, &wipe_update])
            .unwrap();
        assert_eq!(witness_list.state_trie_hash, batch_list.state_trie_hash);

        // Install `batch_list` into `trie_cache` with `fkv_complete = true` and confirm neither
        // `slot_old` nor `slot_mid` surfaces through flat reads while `slot_new = 33` does.
        let post_root = batch_list.state_trie_hash;
        let post_layer: Vec<(Nibbles, Vec<u8>)> = batch_list
            .storage_updates
            .into_iter()
            .flat_map(|(account_hash, nodes)| {
                nodes
                    .into_iter()
                    .map(move |(path, node)| (apply_prefix(Some(account_hash), path), node))
            })
            .chain(batch_list.state_updates)
            .collect();
        {
            let mut guard = store.trie_cache.write().unwrap();
            let mut updated = (**guard).clone();
            updated.put_batch(
                parent_root,
                post_root,
                2,
                H256::from_low_u64_be(2),
                post_layer,
            );
            *guard = Arc::new(updated);
        }
        {
            let mut tx = store.backend.begin_write().unwrap();
            tx.put(MISC_VALUES, b"last_written", &[0xff]).unwrap();
            tx.commit().unwrap();
        }
        store.fkv_complete.store(true, Ordering::Release);
        let post_view = store
            .unshared_state_view(post_root)
            .unwrap()
            .expect("post view");
        let post_acct = post_view.account_state(addr).unwrap().expect("post acct");
        assert_eq!(
            post_view
                .storage_at_with_root(addr, hashed_addr, post_acct.storage_root, slot_old)
                .unwrap(),
            None
        );
        assert_eq!(
            post_view
                .storage_at_with_root(addr, hashed_addr, post_acct.storage_root, slot_mid)
                .unwrap(),
            None
        );
        assert_eq!(
            post_view
                .storage_at_with_root(addr, hashed_addr, post_acct.storage_root, slot_new)
                .unwrap(),
            Some(U256::from(33))
        );

        // 2. Witness-only replay with `removed_storage = true` and NO new slots must still reset
        // the occupied working storage trie to empty while keeping pre-wipe witness nodes.
        let parent_acct = parent_view.account_state(addr).unwrap().unwrap();
        let pre_trie = parent_view
            .open_working_storage_trie(hashed_addr, parent_acct.storage_root)
            .unwrap();
        let (pre_witness, pre_logged) = TrieLogger::open_trie(pre_trie);
        assert!(pre_logged.get(&hash_key(&slot_old)).unwrap().is_some());
        let mut storage_tries = StorageTries::new();
        storage_tries.insert(addr, (pre_witness, pre_logged));
        let empty_wipe = AccountUpdate {
            address: addr,
            removed: false,
            info: None,
            code: None,
            added_storage: Default::default(),
            removed_storage: true,
        };
        let out_tries = store
            .apply_account_updates_for_witness_only_in_view(
                parent_view.open_working_state_trie().unwrap(),
                &[empty_wipe],
                storage_tries,
                Some(&parent_view),
            )
            .unwrap();
        let (out_witness, out_trie) = out_tries.get(&addr).expect("entry retained");
        assert!(!out_witness.lock().unwrap().is_empty());
        assert_eq!(
            out_trie.hash_no_commit(&NativeCrypto),
            EMPTY_TRIE_HASH,
            "witness-only wipe with no new slots must reset the returned working trie to empty"
        );
    }

    #[test]
    fn pre_upgrade_orphaned_flat_storage_rows_are_tombstoned_when_storage_becomes_non_empty() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let addr = Address::from_low_u64_be(0xabcd);
        let hashed_addr = hash_address_fixed(&addr);
        let slot_orphan = H256::from_low_u64_be(0x11);
        let slot_new = H256::from_low_u64_be(0x22);

        // Seed an account on disk whose storage_root is EMPTY_TRIE_HASH, simulating an upgraded
        // store where a prior wipe emptied the trie without deleting `STORAGE_FLATKEYVALUE`.
        let init_update = AccountUpdate {
            address: addr,
            removed: false,
            info: Some(AccountInfo {
                nonce: 1,
                balance: U256::from(100),
                code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            }),
            code: None,
            added_storage: Default::default(),
            removed_storage: false,
        };
        let mut init_trie = store.open_state_trie(EMPTY_TRIE_HASH).unwrap();
        let init_list = store
            .apply_account_updates_from_trie_batch(&mut init_trie, std::iter::once(&init_update))
            .unwrap();
        let parent_root = init_list.state_trie_hash;
        {
            let mut write_txn = store.backend.begin_write().unwrap();
            for (path, node) in &init_list.state_updates {
                if path.is_leaf() {
                    write_txn
                        .put(ACCOUNT_FLATKEYVALUE, path.as_ref(), node)
                        .unwrap();
                } else {
                    write_txn
                        .put(ACCOUNT_TRIE_NODES, path.as_ref(), node)
                        .unwrap();
                }
            }
            // Plant an orphaned flat-KV storage row under `hashed_addr` while storage_root is empty.
            let orphan_key = prefixed_storage_leaf_key(&hashed_addr, &hash_key_fixed(&slot_orphan));
            write_txn
                .put(
                    STORAGE_FLATKEYVALUE,
                    &orphan_key,
                    &U256::from(777u64).encode_to_vec(),
                )
                .unwrap();
            write_txn
                .put(MISC_VALUES, b"last_written", &[0xff])
                .unwrap();
            write_txn.commit().unwrap();
        }
        *store.last_computed_flatkeyvalue.write().unwrap() = vec![0xff];
        store.fkv_complete.store(true, Ordering::Release);

        // Now write a new slot (`slot_new = 42`) without `removed_storage` (ordinary transition
        // from EMPTY_TRIE_HASH -> non-empty). Both batch and witness writers must emit a tombstone
        // for `slot_orphan` so it never resurfaces once the account has a non-empty storage root.
        let mut added = ethrex_common::seeded_hash::SeededHashMap::default();
        added.insert(slot_new, U256::from(42));
        let write_update = AccountUpdate {
            address: addr,
            removed: false,
            info: None,
            code: None,
            added_storage: added,
            removed_storage: false,
        };
        let parent_view = store.unshared_state_view(parent_root).unwrap().unwrap();
        let (_tries, witness_list) = store
            .apply_account_updates_from_trie_with_witness_in_view(
                parent_view.open_working_state_trie().unwrap(),
                std::slice::from_ref(&write_update),
                StorageTries::new(),
                Some(&parent_view),
            )
            .unwrap();
        let mut batch_trie = store.open_state_trie(parent_root).unwrap();
        let batch_list = store
            .apply_account_updates_from_trie_batch(&mut batch_trie, std::iter::once(&write_update))
            .unwrap();
        assert_eq!(witness_list.state_trie_hash, batch_list.state_trie_hash);
        assert!(
            batch_list
                .storage_updates
                .iter()
                .any(|(h, nodes)| *h == hashed_addr && nodes.iter().any(|(_, v)| v.is_empty())),
            "batch writer must also emit a tombstone for the orphaned pre-upgrade flat-KV slot"
        );

        let post_root = witness_list.state_trie_hash;
        let post_layer: Vec<(Nibbles, Vec<u8>)> = witness_list
            .storage_updates
            .into_iter()
            .flat_map(|(account_hash, nodes)| {
                nodes
                    .into_iter()
                    .map(move |(path, node)| (apply_prefix(Some(account_hash), path), node))
            })
            .chain(witness_list.state_updates)
            .collect();
        {
            let mut guard = store.trie_cache.write().unwrap();
            let mut updated = (**guard).clone();
            updated.put_batch(
                parent_root,
                post_root,
                2,
                H256::from_low_u64_be(2),
                post_layer,
            );
            *guard = Arc::new(updated);
        }

        let post_view = store.unshared_state_view(post_root).unwrap().unwrap();
        let post_acct = post_view.account_state(addr).unwrap().unwrap();
        assert_ne!(post_acct.storage_root, EMPTY_TRIE_HASH);
        assert_eq!(
            post_view
                .storage_at_with_root(addr, hashed_addr, post_acct.storage_root, slot_orphan)
                .unwrap(),
            None,
            "orphaned pre-upgrade flat-KV slot must be tombstoned when storage becomes non-empty"
        );
        assert_eq!(
            post_view
                .storage_at_with_root(addr, hashed_addr, post_acct.storage_root, slot_new)
                .unwrap(),
            Some(U256::from(42))
        );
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

#[cfg(test)]
mod shard_read_tests {
    use super::*;

    /// Shards SHALL come back in the order they were given, however many more there are than
    /// the shard-read threads and their queue hold, and a shard that panics SHALL leave only its
    /// own output missing while the threads keep serving.
    #[test]
    fn shards_come_back_in_order_and_a_panic_stays_in_its_shard() {
        const SHARDS: usize = 4 * (SHARD_READ_THREADS_MAX + QUEUED_SHARDS);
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

    #[test]
    fn shard_read_threads_scales_within_bounds() {
        assert_eq!(shard_read_threads(1), 16);
        assert_eq!(shard_read_threads(4), 16);
        assert_eq!(shard_read_threads(6), 18);
        assert_eq!(shard_read_threads(10), 30);
        assert_eq!(shard_read_threads(12), 32);
        assert_eq!(shard_read_threads(32), 32);

        assert_eq!(speculative_worker_limit(0), 0);
        assert_eq!(speculative_worker_limit(1), 1);
        assert_eq!(speculative_worker_limit(2), 1);
        assert_eq!(speculative_worker_limit(8), 2);
        assert_eq!(speculative_worker_limit(16), 4);
        assert_eq!(speculative_worker_limit(30), 7);
        assert_eq!(speculative_worker_limit(32), 8);
    }

    #[test]
    fn speculative_lane_makes_bounded_progress_under_continuous_foreground_backlog() {
        let mut slots = ShardSlots {
            foreground: std::collections::VecDeque::new(),
            speculative: std::collections::VecDeque::new(),
            foreground_held: 0,
            speculative_held: 0,
            speculative_running: 0,
            consecutive_foreground: 0,
            closed: false,
        };
        let total_fg = MAX_CONSECUTIVE_FOREGROUND_BEFORE_SPECULATIVE * 3 + 4;
        for _ in 0..total_fg {
            slots.foreground.push_back(Box::new(|| {}));
        }
        let cancelled = Arc::new(AtomicBool::new(true));
        slots.speculative.push_back(QueuedSpeculative {
            read: Box::new(|| {}),
            expiry: SpeculativeExpiry::from_parts(Some(&cancelled), None),
        });
        slots.speculative.push_back(QueuedSpeculative {
            read: Box::new(|| {}),
            expiry: SpeculativeExpiry::default(),
        });
        slots.speculative.push_back(QueuedSpeculative {
            read: Box::new(|| {}),
            expiry: SpeculativeExpiry::default(),
        });

        // 1. After MAX_CONSECUTIVE_FOREGROUND_BEFORE_SPECULATIVE pops, an expired speculative head
        //    is popped once and resets the streak so foreground immediately resumes.
        for _ in 0..MAX_CONSECUTIVE_FOREGROUND_BEFORE_SPECULATIVE {
            assert!(matches!(slots.pop_next(1), PoppedShard::Foreground(_)));
        }
        assert!(matches!(slots.pop_next(1), PoppedShard::Expired(_)));
        assert_eq!(slots.speculative_running, 0);
        assert_eq!(slots.consecutive_foreground, 0);

        // 2. After another streak, a live speculative shard runs even with foreground queued.
        for _ in 0..MAX_CONSECUTIVE_FOREGROUND_BEFORE_SPECULATIVE {
            assert!(matches!(slots.pop_next(1), PoppedShard::Foreground(_)));
        }
        assert!(!slots.foreground.is_empty());
        assert!(matches!(slots.pop_next(1), PoppedShard::Speculative(_)));
        assert_eq!(slots.speculative_running, 1);
        assert_eq!(slots.consecutive_foreground, 0);

        // 3. With a second speculative shard waiting while `speculative_running == cap`, an entire
        //    foreground streak + 1 stays on foreground and never exceeds the speculative running cap.
        assert!(!slots.speculative.is_empty());
        for _ in 0..=MAX_CONSECUTIVE_FOREGROUND_BEFORE_SPECULATIVE {
            assert!(matches!(slots.pop_next(1), PoppedShard::Foreground(_)));
        }
        assert_eq!(slots.speculative_running, 1);
        assert_eq!(slots.consecutive_foreground, 0);
    }

    #[test]
    fn panicking_payload_destructor_chain_does_not_strand_batch_or_kill_worker() {
        struct ChainedPanickingDrop(u8);
        impl Drop for ChainedPanickingDrop {
            fn drop(&mut self) {
                if self.0 > 0 {
                    std::panic::panic_any(ChainedPanickingDrop(self.0 - 1));
                }
            }
        }

        // 1. Isolated 1-worker queue: if the chained panicking destructor killed the sole worker,
        //    the second batch would permanently deadlock.
        let queue = Arc::new(ShardQueue::new_for_test(8, 4));
        queue.started.store(1, Ordering::Release);
        let worker_q = Arc::clone(&queue);
        let (worker_exit_tx, worker_exit_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            serve_shard_reads_inner(&worker_q, false);
            let _ = worker_exit_tx.send(());
        });

        let (done, finished) = std::sync::mpsc::channel();
        let caller_q = Arc::clone(&queue);
        std::thread::spawn(move || {
            let first = run_shards_on_queue(&caller_q, 4, 4, true, None, |i| {
                Box::new(move || -> usize {
                    if i == 1 {
                        std::panic::panic_any(ChainedPanickingDrop(3));
                    }
                    i
                })
            });
            let second = run_shards_on_queue(&caller_q, 2, 2, true, None, |i| {
                Box::new(move || -> usize { i + 10 })
            });
            let _ = done.send((first, second));
        });
        let (first, second) = finished
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("batch stranded or worker killed by chained panicking payload destructor");
        assert_eq!(first, vec![Some(0), None, Some(2), Some(3)]);
        assert_eq!(second, vec![Some(10), Some(11)]);

        {
            let mut slots = queue.slots();
            slots.closed = true;
        }
        queue.queued.notify_all();
        worker_exit_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("isolated worker did not exit after close");
        worker.join().expect("isolated worker exits cleanly");

        // 2. Inline fallback path (`SHARD_READ_THREADS_UNAVAILABLE`) must also contain panicking
        //    payload destructors instead of unwinding into the caller.
        SHARD_READ_THREADS_UNAVAILABLE.set(true);
        let inline = run_shards(3, |i| {
            Box::new(move || -> usize {
                if i == 1 {
                    std::panic::panic_any(ChainedPanickingDrop(3));
                }
                i
            })
        });
        SHARD_READ_THREADS_UNAVAILABLE.set(false);
        assert_eq!(inline, vec![Some(0), None, Some(2)]);
    }

    #[test]
    fn shard_queue_reserves_foreground_capacity_and_purges_expired_speculative_shards() {
        // Bounded one-shot signal so a regression never hangs CI on an unbounded barrier.
        struct BoundedSignal {
            ready: Mutex<bool>,
            cvar: Condvar,
        }
        impl BoundedSignal {
            fn new() -> Self {
                Self {
                    ready: Mutex::new(false),
                    cvar: Condvar::new(),
                }
            }
            fn signal(&self) {
                let mut ready = self
                    .ready
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *ready = true;
                self.cvar.notify_all();
            }
            fn wait_timeout(&self, timeout: std::time::Duration) -> bool {
                let deadline = std::time::Instant::now() + timeout;
                let mut ready = self
                    .ready
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                while !*ready {
                    let Some(rem) = deadline.checked_duration_since(std::time::Instant::now())
                    else {
                        return false;
                    };
                    let (guard, _) = self
                        .cvar
                        .wait_timeout(ready, rem)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    ready = guard;
                }
                true
            }
        }

        let timeout = std::time::Duration::from_secs(5);

        // Part A: 2-worker queue -> speculative_worker_limit(2) == 1.
        // While 1 speculative shard is held on a bounded signal, a second speculative shard must
        // not occupy the 2nd worker, leaving it immediately available to run foreground work.
        let queue = Arc::new(ShardQueue::new_for_test(4, 2));
        queue.started.store(2, Ordering::Release);
        let (workers_exit_tx, workers_exit_rx) = std::sync::mpsc::channel();
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let q = Arc::clone(&queue);
                let exit_tx = workers_exit_tx.clone();
                std::thread::spawn(move || {
                    serve_shard_reads_inner(&q, false);
                    let _ = exit_tx.send(());
                })
            })
            .collect();

        let spec0_entered = Arc::new(BoundedSignal::new());
        let spec0_release = Arc::new(BoundedSignal::new());
        let spec1_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let spec_q = Arc::clone(&queue);
        let entered_clone = Arc::clone(&spec0_entered);
        let release_clone = Arc::clone(&spec0_release);
        let spec1_ran_clone = Arc::clone(&spec1_ran);
        let (spec_tx, spec_rx) = std::sync::mpsc::channel();
        let spec_handle = std::thread::spawn(move || {
            let out = run_shards_on_queue(&spec_q, 2, 2, false, None, |i| {
                if i == 0 {
                    let entered = Arc::clone(&entered_clone);
                    let release = Arc::clone(&release_clone);
                    Box::new(move || {
                        entered.signal();
                        assert!(release.wait_timeout(timeout), "spec-0 release timed out");
                        0usize
                    })
                } else {
                    let ran = Arc::clone(&spec1_ran_clone);
                    Box::new(move || {
                        ran.store(true, Ordering::Release);
                        1usize
                    })
                }
            });
            let _ = spec_tx.send(out);
        });

        assert!(
            spec0_entered.wait_timeout(timeout),
            "spec-0 did not enter worker"
        );
        let (fg_tx, fg_rx) = std::sync::mpsc::channel();
        let fg_q = Arc::clone(&queue);
        std::thread::spawn(move || {
            let out = run_shards_on_queue(&fg_q, 3, 3, true, None, |i| Box::new(move || i + 100));
            let _ = fg_tx.send(out);
        });
        let fg_out = fg_rx
            .recv_timeout(timeout)
            .expect("foreground blocked behind speculative shard");
        assert_eq!(fg_out, vec![Some(100), Some(101), Some(102)]);
        assert!(
            !spec1_ran.load(Ordering::Acquire),
            "second speculative shard ran despite speculative_worker_limit(2) == 1"
        );

        spec0_release.signal();
        let spec_out = spec_rx
            .recv_timeout(timeout)
            .expect("speculative batch did not complete after release");
        assert_eq!(spec_out, vec![Some(0), Some(1)]);
        spec_handle.join().expect("speculative thread exits");

        {
            let mut slots = queue.slots();
            slots.closed = true;
        }
        queue.queued.notify_all();
        for _ in 0..workers.len() {
            workers_exit_rx
                .recv_timeout(timeout)
                .expect("isolated worker did not exit after close");
        }
        for w in workers {
            w.join().expect("worker exits");
        }

        // Part B1 (`recv_timeout` purge + panicking capture destructor containment):
        // Two-way rendezvous inside `ON_SPECULATIVE_RECV_WAIT` holds the producer AFTER the
        // pre-receive cancel check and BEFORE `outputs.recv_timeout(1ms)` so cancellation is
        // guaranteed to be observed and purged inside the `Timeout` branch itself.
        let q1 = Arc::new(ShardQueue::new_for_test(4, 2));
        q1.started.store(1, Ordering::Release);
        let w1_q = Arc::clone(&q1);
        let (w1_exit_tx, w1_exit_rx) = std::sync::mpsc::channel();
        let w1 = std::thread::spawn(move || {
            serve_shard_reads_inner(&w1_q, false);
            let _ = w1_exit_tx.send(());
        });

        let fg_entered = Arc::new(BoundedSignal::new());
        let fg_release = Arc::new(BoundedSignal::new());
        let fg_q1 = Arc::clone(&q1);
        let fg_ent = Arc::clone(&fg_entered);
        let fg_rel = Arc::clone(&fg_release);
        let (fg_holder_tx, fg_holder_rx) = std::sync::mpsc::channel();
        let fg_holder = std::thread::spawn(move || {
            let out = run_shards_on_queue(&fg_q1, 1, 1, true, None, |_| {
                let ent = Arc::clone(&fg_ent);
                let rel = Arc::clone(&fg_rel);
                Box::new(move || {
                    ent.signal();
                    assert!(rel.wait_timeout(timeout), "fg release timed out");
                    7usize
                })
            });
            let _ = fg_holder_tx.send(out);
        });
        assert!(
            fg_entered.wait_timeout(timeout),
            "foreground did not enter worker"
        );

        struct DropCountAndPanic(Arc<AtomicUsize>);
        impl Drop for DropCountAndPanic {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::AcqRel);
                panic!("expired speculative capture drop panicked");
            }
        }
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let dropped = Arc::new(AtomicUsize::new(0));
        let executed = Arc::new(AtomicUsize::new(0));
        let timeout_purge_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (entered_recv_tx, entered_recv_rx) = std::sync::mpsc::channel();
        let (proceed_recv_tx, proceed_recv_rx) = std::sync::mpsc::channel();
        let (spec_done_tx, spec_done_rx) = std::sync::mpsc::channel();
        let sp_q = Arc::clone(&q1);
        let sp_cancel = Arc::clone(&cancel);
        let sp_dropped = Arc::clone(&dropped);
        let sp_executed = Arc::clone(&executed);
        let sp_timeout_purge = Arc::clone(&timeout_purge_fired);
        std::thread::spawn(move || {
            ON_SPECULATIVE_RECV_WAIT.with(|cell| {
                *cell.borrow_mut() = Some(Box::new(move || {
                    let _ = entered_recv_tx.send(());
                    let _ = proceed_recv_rx.recv_timeout(timeout);
                }));
            });
            ON_SPECULATIVE_TIMEOUT_PURGE.with(|cell| {
                *cell.borrow_mut() = Some(Box::new(move || {
                    sp_timeout_purge.store(true, Ordering::Release);
                }));
            });
            let out = run_shards_on_queue(&sp_q, 1, 1, false, Some(&sp_cancel), |_| {
                let dc = DropCountAndPanic(Arc::clone(&sp_dropped));
                let exec = Arc::clone(&sp_executed);
                Box::new(move || {
                    let _keep = dc;
                    exec.fetch_add(1, Ordering::AcqRel);
                    1usize
                })
            });
            let _ = spec_done_tx.send(out);
        });

        // Producer is now paused AFTER the pre-receive cancel check and BEFORE `recv_timeout`.
        entered_recv_rx
            .recv_timeout(timeout)
            .expect("producer did not reach recv_timeout hook");
        assert_eq!(q1.slots().speculative.len(), 1);
        // Flip cancel BEFORE releasing the producer into `recv_timeout(1ms)` so only the
        // `Timeout` branch can observe and purge it.
        cancel.store(true, Ordering::Release);
        let _ = proceed_recv_tx.send(());

        let cancelled_out = spec_done_rx
            .recv_timeout(timeout)
            .expect("cancelled speculative sweep did not release via recv_timeout purge");
        assert_eq!(cancelled_out, vec![None]);
        assert!(
            timeout_purge_fired.load(Ordering::Acquire),
            "purge did not occur inside the recv_timeout Timeout branch"
        );
        assert_eq!(executed.load(Ordering::Acquire), 0);
        assert_eq!(
            dropped.load(Ordering::Acquire),
            1,
            "queued expired closure and its captures must be dropped promptly"
        );

        fg_release.signal();
        let fg_holder_out = fg_holder_rx
            .recv_timeout(timeout)
            .expect("foreground holder did not complete after release");
        assert_eq!(fg_holder_out, vec![Some(7)]);
        fg_holder.join().expect("foreground holder exits");

        {
            let mut slots = q1.slots();
            slots.closed = true;
        }
        q1.queued.notify_all();
        w1_exit_rx
            .recv_timeout(timeout)
            .expect("worker 1 did not exit after close");
        w1.join().expect("worker 1 exits");
    }

    #[test]
    fn hold_room_cancel_hands_off_wakeup_without_purge() {
        let timeout = std::time::Duration::from_secs(5);

        // Step 1 (100% deterministic, zero spurious-wakeup window):
        // Park waiter 1 ALONE in `hold_room_with_timeout` (10s poll timeout so it cannot wake
        // early from timeout), then atomically set `cancel = true` and release `held_room` under
        // `q1.slots()` via `release_with_cancel`. Even on a spurious wakeup, waiter 1 can never
        // observe `cancel == true` while the lane is still full, so it MUST exit the wait loop,
        // decline available room, and invoke the `speculative_room.notify_one()` handoff
        // (incrementing `handoff_notifies` to 1).
        let q1 = Arc::new(ShardQueue::new_for_test(4, 1));
        let held_room = q1
            .hold_room(false, None)
            .expect("initial speculative reservation");
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (w1_park_tx, w1_park_rx) = std::sync::mpsc::channel();
        let (w1_done_tx, w1_done_rx) = std::sync::mpsc::channel();
        let q1_w = Arc::clone(&q1);
        let c1 = Arc::clone(&cancel);
        std::thread::spawn(move || {
            ON_SPECULATIVE_HOLD_WAIT.with(|cell| {
                *cell.borrow_mut() = Some(Box::new(move || {
                    let _ = w1_park_tx.send(());
                }));
            });
            let got = q1_w
                .hold_room_with_timeout(false, Some(&c1), std::time::Duration::from_secs(10))
                .is_some();
            let _ = w1_done_tx.send(got);
        });
        w1_park_rx
            .recv_timeout(timeout)
            .expect("sole waiter did not reach hold_room wait");
        drop(q1.slots());

        held_room.release_with_cancel(&cancel);
        assert!(
            !w1_done_rx
                .recv_timeout(timeout)
                .expect("sole cancelled waiter did not wake on room release"),
            "cancelled waiter should decline room"
        );
        assert_eq!(
            q1.handoff_notifies.load(Ordering::Acquire),
            1,
            "declining available room on cancel must hand off speculative_room.notify_one()"
        );

        // Step 2 (live two-waiter completion check):
        // Park both a cancellable waiter and a live waiter behind `held2`, then atomically cancel
        // waiter 1 and release `held2`. Both waiters must complete cleanly with zero hangs
        // regardless of which waiter `Condvar::notify_one` wakes first (Step 1 above
        // deterministically asserts the `handoff_notifies == 1` handoff itself).
        let q2 = Arc::new(ShardQueue::new_for_test(4, 1));
        let held2 = q2
            .hold_room(false, None)
            .expect("second speculative reservation");
        let cancel2 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (p1_tx, p1_rx) = std::sync::mpsc::channel();
        let (p2_tx, p2_rx) = std::sync::mpsc::channel();
        let (d1_tx, d1_rx) = std::sync::mpsc::channel();
        let (d2_tx, d2_rx) = std::sync::mpsc::channel();

        let q2a = Arc::clone(&q2);
        let c2 = Arc::clone(&cancel2);
        std::thread::spawn(move || {
            ON_SPECULATIVE_HOLD_WAIT.with(|cell| {
                *cell.borrow_mut() = Some(Box::new(move || {
                    let _ = p1_tx.send(());
                }));
            });
            let got = q2a
                .hold_room_with_timeout(false, Some(&c2), std::time::Duration::from_secs(10))
                .is_some();
            let _ = d1_tx.send(got);
        });
        p1_rx.recv_timeout(timeout).expect("waiter 1 parked");
        drop(q2.slots());

        let q2b = Arc::clone(&q2);
        std::thread::spawn(move || {
            ON_SPECULATIVE_HOLD_WAIT.with(|cell| {
                *cell.borrow_mut() = Some(Box::new(move || {
                    let _ = p2_tx.send(());
                }));
            });
            let room = q2b.hold_room(false, None);
            let got = room.is_some();
            drop(room);
            let _ = d2_tx.send(got);
        });
        p2_rx.recv_timeout(timeout).expect("waiter 2 parked");
        drop(q2.slots());

        held2.release_with_cancel(&cancel2);
        assert!(
            !d1_rx
                .recv_timeout(timeout)
                .expect("cancelled waiter timed out"),
            "cancelled waiter must decline room"
        );
        assert!(
            d2_rx
                .recv_timeout(timeout)
                .expect("live waiter missed wakeup"),
            "live waiter must acquire room"
        );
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

    fn account(n: u64) -> AccountState {
        AccountState {
            nonce: n,
            balance: U256::from(n * 7 + 1),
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
        tx.put(MISC_VALUES, FKV_STORAGE_CLEAN_KEY, &[1]).unwrap();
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
                let hashed = hash_address_fixed(&address(a + 1));
                changes.push((
                    Nibbles::from_hex(account_leaf_key(&hashed).to_vec()),
                    Vec::new(),
                ));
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
        const TRIE_CALLERS: usize = 64;
        const TRIE_KEYS_PER_CALLER: usize = 16;
        // Write 2 * TRIE_CALLERS distinct cold key ranges with 2 KiB values (~32 KiB per caller,
        // spanning multiple 16 KiB SST data blocks each) so every pooled trie-warm caller AND
        // every subsequent point-read fallback caller hits fresh uncached SST data blocks.
        let trie_value = vec![0x5au8; 2048];
        let mut trie_tx = store.backend.begin_write().unwrap();
        for c in 0..(2 * TRIE_CALLERS) {
            for k in 0..TRIE_KEYS_PER_CALLER {
                let id = ((c * TRIE_KEYS_PER_CALLER + k) as u32).to_be_bytes();
                trie_tx.put(ACCOUNT_TRIE_NODES, &id, &trie_value).unwrap();
            }
        }
        trie_tx.commit().unwrap();
        store.backend.flush().unwrap();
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
        let trie_range = |caller: usize| -> Vec<Vec<u8>> {
            (0..TRIE_KEYS_PER_CALLER)
                .map(|k| {
                    ((caller * TRIE_KEYS_PER_CALLER + k) as u32)
                        .to_be_bytes()
                        .to_vec()
                })
                .collect()
        };

        // Run TRIE_CALLERS (64 > SHARD_READ_THREADS_MAX=32) short-lived trie-warming submitters
        // over distinct 32 KiB cold SST ranges before the flat-read callers, exercising both
        // pooled trie warming and flat batched reads under the combined `started_shard_threads +
        // READ_THREADS` ceiling. The isolated fresh-process trie-only positive control and
        // shard-worker ceiling live in `tests/rocksdb_io_uring_trie_warm.rs`, where no concurrent
        // backend tests can open `rocksdb-read` rings.
        const TRIE_SUBMITTER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
        let before = io_uring_rings();
        for c in 0..TRIE_CALLERS {
            let keys = trie_range(c);
            let store = store.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            let handle = std::thread::spawn(move || {
                let res = store.warm_trie_node_keys(ACCOUNT_TRIE_NODES, keys);
                let _ = tx.send(res);
            });
            let hits = rx
                .recv_timeout(TRIE_SUBMITTER_TIMEOUT)
                .expect("trie-warming submitter hung (lost wakeup or missing shard completion)")
                .unwrap();
            assert_eq!(hits, TRIE_KEYS_PER_CALLER);
            handle.join().unwrap();
        }
        let started_shard_threads = shard_read_started_threads();
        let target_shard_threads = shard_read_threads(ethrex_common::utils::effective_fast_cpus());
        assert!(
            started_shard_threads > 0 && started_shard_threads <= target_shard_threads,
            "unexpected shard-read worker count: started={started_shard_threads} target={target_shard_threads}"
        );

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
        let opened_total = io_uring_rings() - before;
        assert!(
            opened_total <= started_shard_threads + READ_THREADS,
            "{opened_total} total rings opened across trie + flat callers (limit {started_shard_threads} + {READ_THREADS})"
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
            // Use the second half of distinct cold 32 KiB SST ranges so fallback point reads
            // never reuse blocks warmed during the pooled phase above.
            let trie_keys = trie_range(TRIE_CALLERS + caller as usize);
            let trie_hits = std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        TRIE_WARM_POOL_UNAVAILABLE.set(true);
                        store
                            .warm_trie_node_keys(ACCOUNT_TRIE_NODES, trie_keys)
                            .unwrap()
                    })
                    .join()
                    .unwrap()
            });
            assert_eq!(trie_hits, TRIE_KEYS_PER_CALLER);
        }
        assert_eq!(
            io_uring_rings(),
            rings,
            "shards or trie warms read on short-lived callers through the point-read fallback opened rings"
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
        // A non-empty state the disk holds, so the batch binds and walks the trie rather than
        // short-circuiting on `EMPTY_TRIE_HASH`.
        let root = write_accounts(&store, EMPTY_TRIE_HASH, &[(address(9), account(9))]);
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

    /// Concurrent speculative trie-node warms and foreground flat-KV batch reads dispatched from
    /// a Rayon pool onto the production `ShardQueue` SHALL all finish without deadlock, and an
    /// already-expired sweep SHALL exit early without warming.
    #[test]
    fn concurrent_first_warms_from_rayon_finish() {
        let _serial = counting_rings();
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path(), 32, 4);
        let root = base_root();
        let keys: Vec<Vec<u8>> = (0..300u16).map(|k| k.to_be_bytes().to_vec()).collect();
        let mut tx = store.backend.begin_write().unwrap();
        for key in keys.iter().step_by(3) {
            tx.put(ACCOUNT_TRIE_NODES, key, &[1; 40]).unwrap();
        }
        tx.commit().unwrap();
        // Flush trie rows to SSTs so speculative warming exercises cold SST reads alongside flat reads.
        store.backend.flush().unwrap();
        let addresses: Vec<Address> = (0..32).map(address).collect();
        let fg_addresses = addresses.clone();
        let (done, finished) = std::sync::mpsc::channel();
        // A detached thread, so a deadlock fails the test instead of hanging it.
        let warmer = store.clone();
        std::thread::spawn(move || {
            let warm = || {
                warmer
                    .warm_trie_node_keys(ACCOUNT_TRIE_NODES, keys.clone())
                    .unwrap()
            };
            let fg_read = || {
                let got = warmer
                    .get_account_states_batch_by_root(root, &fg_addresses)
                    .unwrap();
                assert_eq!(got.len(), fg_addresses.len());
                got.into_iter().filter(Option::is_some).count()
            };
            let callers = rayon::ThreadPoolBuilder::new()
                .num_threads(4)
                .build()
                .unwrap();
            let result = callers.install(|| {
                let ((w1, w2), (fg1, fg2)) =
                    rayon::join(|| rayon::join(warm, warm), || rayon::join(fg_read, fg_read));
                (w1, w2, fg1, fg2)
            });
            let _ = done.send(result);
        });
        let (w1, w2, fg1, fg2) = finished
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("concurrent mixed-lane warms and foreground reads did not finish");
        assert_eq!((w1, w2), (100, 100));
        assert_eq!((fg1, fg2), (32, 32));

        // Expired cancellation flag stops speculative trie warming cleanly.
        let expired = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let cancelled_hits = store
            .prefetch_trie_nodes_until(&[], &addresses, 0, Some(&expired))
            .unwrap();
        assert_eq!(cancelled_hits, 0);
    }

    #[cfg(feature = "rocksdb")]
    #[test]
    fn prefetch_trie_nodes_with_depth_ranges_warms_bounded_storage_nodes_and_honors_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), EngineType::RocksDB).unwrap();
        assert!(store.has_read_cache());
        assert!(
            !Store::new("", EngineType::InMemory)
                .unwrap()
                .has_read_cache()
        );
        let contract = Address::from_low_u64_be(0x4242);
        let slot = H256::from_low_u64_be(0x99);
        let hashed_addr = hash_address_fixed(&contract);
        let hashed_slot = hash_key_fixed(&slot);
        let slot_nibbles = Nibbles::from_bytes(&hashed_slot);
        let addr_nibbles = Nibbles::from_bytes(hashed_addr.as_bytes());

        // Populate shallow storage trie nodes (depths 0, 1, 2) + one deep storage node (depth 7)
        // and shallow account trie nodes (depths 1, 2) + one deep account trie node (depth 4).
        let mut tx = store.backend.begin_write().unwrap();
        for d in [0usize, 1, 2, 7] {
            let key = apply_prefix(Some(hashed_addr), slot_nibbles.slice(0, d)).into_vec();
            tx.put(STORAGE_TRIE_NODES, &key, &[0xaa; 32]).unwrap();
        }
        for d in [1usize, 2, 4] {
            let key = addr_nibbles.slice(0, d).into_vec();
            tx.put(ACCOUNT_TRIE_NODES, &key, &[0xbb; 32]).unwrap();
        }
        tx.commit().unwrap();

        // With old uniform min_depth=3, all 3 shallow storage trie nodes were missed (only depth-7
        // storage and depth-4 account hit).
        let uniform_hits = store
            .prefetch_trie_nodes_until(&[(contract, slot)], &[contract], 3, None)
            .unwrap();
        assert_eq!(uniform_hits, 2);

        // With storage_depths=0..=5 and account_depths=3..=8, all 3 shallow storage nodes plus
        // the depth-4 account node hit while depth-7 storage and depths 1–2 account are skipped.
        let split_hits = store
            .prefetch_trie_nodes_with_depth_ranges(
                &[(contract, slot)],
                &[contract],
                0..=5,
                3..=8,
                None,
            )
            .unwrap();
        assert_eq!(split_hits, 4);

        // Empty/out-of-range ranges are preserved as no-ops.
        let empty_hits = store
            .prefetch_trie_nodes_with_depth_ranges(
                &[(contract, slot)],
                &[contract],
                std::ops::RangeInclusive::new(9, 8),
                9..=12,
                None,
            )
            .unwrap();
        assert_eq!(empty_hits, 0);

        // Pre-cancelled flag skips all reads cleanly.
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let cancelled = store
            .prefetch_trie_nodes_with_depth_ranges(
                &[(contract, slot)],
                &[contract],
                0..=5,
                3..=8,
                Some(&cancel),
            )
            .unwrap();
        assert_eq!(cancelled, 0);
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

#[cfg(test)]
mod latest_block_header_cache_tests {
    use super::*;

    fn header_with_state_root(number: BlockNumber, state_root: H256) -> BlockHeader {
        BlockHeader {
            number,
            state_root,
            ..Default::default()
        }
    }

    /// Only the current head's state root is remembered as on disk, and a new head
    /// forgets it.
    #[test]
    fn remembers_only_the_current_heads_state_root() {
        let cache = LatestBlockHeaderCache::default();
        let (old_root, new_root) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
        cache.update(header_with_state_root(1, old_root));
        cache.remember_state_root_on_disk(old_root);
        assert!(cache.state_root_known_on_disk(old_root));

        cache.update(header_with_state_root(2, new_root));
        assert!(!cache.state_root_known_on_disk(old_root));
        // A check that started at the old head and finished after the update.
        cache.remember_state_root_on_disk(old_root);
        assert!(!cache.state_root_known_on_disk(old_root));

        cache.remember_state_root_on_disk(new_root);
        assert!(cache.state_root_known_on_disk(new_root));
    }
}

#[cfg(test)]
mod head_state_tests {
    use super::*;

    /// Writes `address` with `nonce` into the on-disk state trie at `root` and returns the
    /// new root, rewriting the path-keyed disk in place as a commit does.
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

    fn set_head(store: &Store, number: BlockNumber, state_root: H256) {
        store.latest_block_header.update(BlockHeader {
            number,
            state_root,
            ..Default::default()
        });
    }

    /// The pinned state of the head's root, if any.
    fn pinned(store: &Store) -> Option<Arc<PinnedState>> {
        let head = &store.latest_block_header;
        head.pinned_state(head.state_root())
    }

    fn pinned_count(store: &Store) -> usize {
        store
            .latest_block_header
            .current
            .recent_states
            .load()
            .pinned
            .len()
    }

    /// Waits for a state let go off the calling thread to be freed.
    async fn assert_freed(state: std::sync::Weak<PinnedState>) {
        for _ in 0..1000 {
            if state.upgrade().is_none() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        panic!("the head state was not freed");
    }

    /// Makes heads of roots no view ever reads, until every earlier head's root has left
    /// the recent ones.
    fn push_out_recent_heads(store: &Store, from_number: BlockNumber) {
        for offset in 0..RECENT_PINNED_STATES as u64 {
            let number = from_number + offset;
            set_head(store, number, H256::from_low_u64_be(0xf000 + number));
        }
    }

    /// Views of the head's state SHALL share one pinned state, with the accounts and
    /// slots read through it, absent ones included. A new head SHALL leave it pinned and
    /// shared as a recent state, holding it to a recent state's caps, and its own state
    /// SHALL be pinned apart; the two SHALL never answer for one another. It SHALL be let
    /// go once its root leaves the recent heads', and freed once no view holds it.
    #[tokio::test]
    async fn head_state_is_shared_and_stays_shared_as_a_recent_state() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let address = Address::from_low_u64_be(0xabcd);
        let absent = Address::from_low_u64_be(0xdead);
        let slot = H256::from_low_u64_be(3);
        let root = write_account_nonce(&store, EMPTY_TRIE_HASH, address, 1);
        set_head(&store, 1, root);

        let first = store.state_view(root).unwrap().unwrap();
        let second = store.state_view(root).unwrap().unwrap();
        assert!(Arc::ptr_eq(&first.pinned, &second.pinned));
        assert_eq!(first.account_state(address).unwrap().unwrap().nonce, 1);
        assert_eq!(first.account_state(absent).unwrap(), None);
        assert_eq!(first.storage_at(address, slot).unwrap(), None);
        let reads = second.pinned.reads.as_ref().unwrap();
        assert!(!reads.is_recent());
        assert_eq!(reads.account(&address).unwrap().unwrap().nonce, 1);
        assert_eq!(reads.account(&absent), Some(None));
        assert_eq!(reads.slot(&(address, slot)), Some(None));
        assert_eq!(second.account_state(absent).unwrap(), None);

        let old = Arc::downgrade(&first.pinned);
        drop(second);
        let newer_root = write_account_nonce(&store, root, address, 2);
        set_head(&store, 2, newer_root);
        assert!(pinned(&store).is_none());
        let again = store.state_view(root).unwrap().unwrap();
        assert!(Arc::ptr_eq(&again.pinned, &first.pinned));
        assert!(again.pinned.reads.as_ref().unwrap().is_recent());
        assert_eq!(again.account_state(address).unwrap().unwrap().nonce, 1);

        let newer = store.state_view(newer_root).unwrap().unwrap();
        assert_eq!(newer.account_state(address).unwrap().unwrap().nonce, 2);
        assert!(Arc::ptr_eq(&newer.pinned, &pinned(&store).unwrap()));
        assert!(!newer.pinned.reads.as_ref().unwrap().is_recent());
        assert_ne!(newer.shared_state_id(), again.shared_state_id());
        assert_eq!(again.account_state(address).unwrap().unwrap().nonce, 1);

        // A request still reading the old state keeps it while it runs.
        push_out_recent_heads(&store, 3);
        assert_eq!(pinned_count(&store), 0);
        assert_eq!(first.account_state(address).unwrap().unwrap().nonce, 1);
        drop((first, again));
        assert_freed(old).await;
    }

    /// A reorg to a sibling head SHALL pin the sibling's state apart from the replaced
    /// head's, which stays shared as a recent state, and neither SHALL answer for the
    /// other. A root that was never a recent head's SHALL never be pinned.
    #[tokio::test]
    async fn reorg_pins_the_sibling_apart() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let address = Address::from_low_u64_be(0xabcd);
        let other = Address::from_low_u64_be(7);
        let parent = write_account_nonce(&store, EMPTY_TRIE_HASH, address, 1);
        let fork_a = write_account_nonce(&store, parent, address, 2);
        set_head(&store, 2, fork_a);
        let a = store.state_view(fork_a).unwrap().unwrap();
        assert!(a.pinned.reads.is_some());

        // The sibling's state is also held, so both can be opened.
        let fork_b = write_account_nonce(&store, parent, other, 1);
        set_head(&store, 2, fork_b);
        assert!(pinned(&store).is_none());
        let b = store.state_view(fork_b).unwrap().unwrap();
        assert!(Arc::ptr_eq(&b.pinned, &pinned(&store).unwrap()));
        assert_ne!(a.shared_state_id(), b.shared_state_id());
        for _ in 0..2 {
            assert_eq!(b.account_state(other).unwrap().unwrap().nonce, 1);
            assert_eq!(a.account_state(other).unwrap(), None);
            assert_eq!(a.account_state(address).unwrap().unwrap().nonce, 2);
        }
        let a_again = store.state_view(fork_a).unwrap().unwrap();
        assert!(Arc::ptr_eq(&a_again.pinned, &a.pinned));

        // A root that is not a recent head's is never pinned.
        if let Some(view) = store.state_view(parent).unwrap() {
            assert!(view.pinned.reads.is_none());
            assert_eq!(view.shared_state_id(), None);
        }
        assert!(store.shared_state_view(parent).unwrap().is_none());
        assert_eq!(pinned_count(&store), 2);
    }

    /// The states of the last heads SHALL each be pinned once and shared, the head's with
    /// a head's caps and the others with a recent state's; a fifth head SHALL let go of the
    /// oldest one's, and every view SHALL read its own state.
    #[tokio::test]
    async fn the_last_heads_states_are_shared_up_to_the_ring_size() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let address = Address::from_low_u64_be(0xabcd);
        let mut roots = Vec::new();
        let mut views = Vec::new();
        let mut root = EMPTY_TRIE_HASH;
        // The fixture rewrites the disk in place, so each state is read through a view
        // opened while it is the newest written.
        for nonce in 1..=RECENT_PINNED_STATES as u64 {
            root = write_account_nonce(&store, root, address, nonce);
            set_head(&store, nonce, root);
            roots.push(root);
            views.push(store.state_view(root).unwrap().unwrap());
        }
        let ids: Vec<u64> = views
            .iter()
            .map(|view| view.shared_state_id().unwrap())
            .collect();
        for (index, view) in views.iter().enumerate() {
            let is_head = index == RECENT_PINNED_STATES - 1;
            assert_eq!(view.pinned.reads.as_ref().unwrap().is_recent(), !is_head);
            assert_eq!(
                view.account_state(address).unwrap().unwrap().nonce,
                index as u64 + 1
            );
            let again = store.shared_state_view(roots[index]).unwrap().unwrap();
            assert_eq!(again.shared_state_id(), Some(ids[index]));
            assert_eq!(
                again.account_state(address).unwrap().unwrap().nonce,
                index as u64 + 1
            );
            assert!(ids[..index].iter().all(|id| *id != ids[index]));
        }
        assert_eq!(pinned_count(&store), RECENT_PINNED_STATES);

        let oldest = Arc::downgrade(&views[0].pinned);
        views.remove(0);
        let fifth = write_account_nonce(&store, root, address, RECENT_PINNED_STATES as u64 + 1);
        set_head(&store, RECENT_PINNED_STATES as u64 + 1, fifth);
        assert_freed(oldest).await;
        assert!(store.shared_state_view(roots[0]).unwrap().is_none());
        let head = store.state_view(fifth).unwrap().unwrap();
        assert_eq!(
            head.account_state(address).unwrap().unwrap().nonce,
            RECENT_PINNED_STATES as u64 + 1
        );
        assert_eq!(pinned_count(&store), RECENT_PINNED_STATES);
        for (index, root) in roots.iter().enumerate().skip(1) {
            let view = store.shared_state_view(*root).unwrap().unwrap();
            assert_eq!(view.shared_state_id(), Some(ids[index]));
            assert_eq!(
                view.account_state(address).unwrap().unwrap().nonce,
                index as u64 + 1
            );
        }
    }

    /// A recent head's state that nothing pinned while it was the head SHALL be pinned on
    /// the first view of it, with a recent state's caps, and shared by the views after it.
    #[tokio::test]
    async fn a_recent_heads_state_is_pinned_on_request() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let address = Address::from_low_u64_be(0xabcd);
        let root = write_account_nonce(&store, EMPTY_TRIE_HASH, address, 1);
        set_head(&store, 1, root);
        set_head(&store, 2, H256::repeat_byte(0x22));
        assert_eq!(pinned_count(&store), 0);
        let first = store.state_view(root).unwrap().unwrap();
        let second = store.shared_state_view(root).unwrap().unwrap();
        assert!(Arc::ptr_eq(&first.pinned, &second.pinned));
        assert!(first.pinned.reads.as_ref().unwrap().is_recent());
        assert_eq!(second.account_state(address).unwrap().unwrap().nonce, 1);
    }

    /// A pinned state SHALL be let go once its time is up, and a later view SHALL pin the
    /// state afresh.
    #[tokio::test]
    async fn pinned_states_expire() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let root = write_account_nonce(&store, EMPTY_TRIE_HASH, Address::from_low_u64_be(1), 1);
        set_head(&store, 1, root);
        let mut pin = store.pin_state(root).unwrap().unwrap();
        pin.reads = Some(HeadStateReads::default());
        let pin = Arc::new(pin);
        let expiring = Arc::downgrade(&pin);
        store.latest_block_header.install_pinned_state_for(
            &pin,
            &tokio::runtime::Handle::current(),
            std::time::Duration::from_millis(20),
        );
        assert!(Arc::ptr_eq(&pinned(&store).unwrap(), &pin));
        drop(pin);
        assert_freed(expiring).await;
        assert!(pinned(&store).is_none());
        let view = store.state_view(root).unwrap().unwrap();
        assert!(view.shared_state_id().is_some());
    }

    /// The reads of the head and of three recent states SHALL hold, all told, no more than
    /// a head's caps and three recent states' once the head has moved on, whatever each
    /// held while it was the head.
    #[tokio::test]
    async fn recent_states_are_held_to_their_caps() {
        fn count<K, V>(shards: &[HeadStateShard<K, V>]) -> usize {
            shards
                .iter()
                .map(|shard| shard.map.read().unwrap().len())
                .sum()
        }
        fn held(reads: &HeadStateReads) -> (usize, usize) {
            (count(&reads.accounts), count(&reads.slots))
        }
        fn fill(view: &StateView, seed: u64) {
            let reads = view.pinned.reads.as_ref().unwrap();
            for i in 0..(HEAD_STATE_MAX_ACCOUNTS as u64 * 2) {
                reads.remember_account(Address::from_low_u64_be(seed << 32 | i), None);
            }
            for i in 0..(HEAD_STATE_MAX_SLOTS as u64 * 2) {
                reads.remember_slot(
                    (Address::zero(), H256::from_low_u64_be(seed << 32 | i)),
                    None,
                );
            }
        }
        let store = Store::new("", EngineType::InMemory).unwrap();
        let address = Address::from_low_u64_be(0xabcd);
        let mut root = EMPTY_TRIE_HASH;
        let mut views = Vec::new();
        for nonce in 1..=RECENT_PINNED_STATES as u64 {
            root = write_account_nonce(&store, root, address, nonce);
            set_head(&store, nonce, root);
            let view = store.state_view(root).unwrap().unwrap();
            fill(&view, nonce);
            views.push(view);
        }
        let bound = (
            HEAD_STATE_MAX_ACCOUNTS + (RECENT_PINNED_STATES - 1) * RECENT_STATE_MAX_ACCOUNTS,
            HEAD_STATE_MAX_SLOTS + (RECENT_PINNED_STATES - 1) * RECENT_STATE_MAX_SLOTS,
        );
        let total = || {
            views.iter().fold((0, 0), |(accounts, slots), view| {
                let (a, s) = held(view.pinned.reads.as_ref().unwrap());
                (accounts + a, slots + s)
            })
        };
        // Trimming runs off the thread that changed the head.
        for _ in 0..1000 {
            if total().0 <= bound.0 && total().1 <= bound.1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        let (accounts, slots) = total();
        assert!(
            accounts <= bound.0 && slots <= bound.1,
            "{accounts} {slots}"
        );
        for view in &views[..RECENT_PINNED_STATES - 1] {
            let reads = view.pinned.reads.as_ref().unwrap();
            assert!(reads.is_recent());
            let (accounts, slots) = held(reads);
            assert!(accounts <= RECENT_STATE_MAX_ACCOUNTS, "{accounts}");
            assert!(slots <= RECENT_STATE_MAX_SLOTS, "{slots}");
            // Full at the recent cap, and takes nothing more.
            fill(view, 99);
            assert_eq!(held(reads), (accounts, slots));
        }
    }

    /// A state pinned for a root that left the recent heads' before it could be installed
    /// SHALL be dropped, not installed; and the expiry SHALL take out only the state it was
    /// set for, told apart by id, never by address.
    #[tokio::test]
    async fn only_a_recent_heads_state_is_installed_or_expired() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let address = Address::from_low_u64_be(0xabcd);
        let root = write_account_nonce(&store, EMPTY_TRIE_HASH, address, 1);
        set_head(&store, 1, root);
        let late = Arc::new(store.pin_state(root).unwrap().unwrap());
        let late_id = late.id;
        push_out_recent_heads(&store, 2);
        let runtime = tokio::runtime::Handle::current();
        store
            .latest_block_header
            .install_pinned_state(&late, &runtime);
        assert_eq!(pinned_count(&store), 0);
        // Freed before the next pin, whose allocation may then take its address.
        drop(late);

        set_head(&store, 10, root);
        let view = store.state_view(root).unwrap().unwrap();
        let current = pinned(&store).unwrap();
        assert!(Arc::ptr_eq(&view.pinned, &current));
        assert_ne!(current.id, late_id);
        assert_eq!(view.shared_state_id(), Some(current.id));
        store
            .latest_block_header
            .release_pinned_states(|pinned| pinned.id == late_id);
        assert!(Arc::ptr_eq(&pinned(&store).unwrap(), &current));
        let current_id = current.id;
        drop(current);
        store
            .latest_block_header
            .release_pinned_states(|pinned| pinned.id == current_id);
        assert!(pinned(&store).is_none());
    }

    /// Every pin SHALL get an id of its own, even of the same root, and only views of the
    /// head's shared state SHALL report one.
    #[tokio::test]
    async fn pins_are_told_apart_by_id() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let root = write_account_nonce(&store, EMPTY_TRIE_HASH, Address::from_low_u64_be(1), 1);
        set_head(&store, 1, root);
        let ids: Vec<u64> = (0..4)
            .map(|_| store.pin_state(root).unwrap().unwrap().id)
            .collect();
        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]), "{ids:?}");
        let shared = store.state_view(root).unwrap().unwrap();
        assert!(shared.shared_state_id().is_some_and(|id| id > ids[3]));
        let other = write_account_nonce(&store, root, Address::from_low_u64_be(2), 1);
        assert_eq!(
            store.state_view(other).unwrap().unwrap().shared_state_id(),
            None
        );
    }

    /// Without a runtime to expire it, nothing SHALL be pinned.
    #[test]
    fn nothing_is_pinned_without_a_runtime() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let root = write_account_nonce(&store, EMPTY_TRIE_HASH, Address::from_low_u64_be(1), 1);
        set_head(&store, 1, root);
        let view = store.state_view(root).unwrap().unwrap();
        assert!(view.pinned.reads.is_none());
        assert!(pinned(&store).is_none());
    }

    /// Shutting the store down SHALL let every pinned state, and its snapshot, go.
    #[tokio::test]
    async fn shutdown_releases_the_pinned_state() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let root = write_account_nonce(&store, EMPTY_TRIE_HASH, Address::from_low_u64_be(1), 1);
        set_head(&store, 1, root);
        let state = Arc::downgrade(&store.state_view(root).unwrap().unwrap().pinned);
        assert!(pinned(&store).is_some());
        let next = write_account_nonce(&store, root, Address::from_low_u64_be(1), 2);
        set_head(&store, 2, next);
        let next_state = Arc::downgrade(&store.state_view(next).unwrap().unwrap().pinned);
        assert_eq!(pinned_count(&store), 2);
        store.shutdown().await.unwrap();
        assert_eq!(pinned_count(&store), 0);
        assert_freed(state).await;
        assert_freed(next_state).await;
    }

    /// Each shard SHALL stop taking entries once full, and keep answering for those it has.
    #[test]
    fn head_state_reads_stop_at_their_cap() {
        let reads = HeadStateReads::default();
        let per_shard = HEAD_STATE_MAX_ACCOUNTS / HEAD_STATE_SHARDS;
        let total = HEAD_STATE_MAX_ACCOUNTS + HEAD_STATE_MAX_ACCOUNTS / 2;
        for i in 0..total as u64 {
            reads.remember_account(Address::from_low_u64_be(i), None);
        }
        let mut held = 0;
        for shard in reads.accounts.iter() {
            let len = shard.map.read().unwrap().len();
            assert!(len <= per_shard);
            held += len;
        }
        assert!(held <= HEAD_STATE_MAX_ACCOUNTS);
        assert!(held > HEAD_STATE_MAX_ACCOUNTS / 2);
        // A shard is marked full exactly when it holds its cap, and a full shard takes
        // nothing more.
        for shard in reads.accounts.iter() {
            let len = shard.map.read().unwrap().len();
            assert_eq!(shard.full.load(Ordering::Relaxed), len == per_shard);
        }
        let full = reads
            .accounts
            .iter()
            .position(|shard| shard.full.load(Ordering::Relaxed))
            .unwrap();
        fill_shard(
            &reads.accounts[full],
            Address::repeat_byte(0xfe),
            None,
            per_shard,
        );
        assert_eq!(reads.accounts[full].map.read().unwrap().len(), per_shard);
        assert!(read_shard(&reads.accounts[full], &Address::repeat_byte(0xfe)).is_none());
        let slots_per_shard = HEAD_STATE_MAX_SLOTS / HEAD_STATE_SHARDS;
        for i in 0..(HEAD_STATE_MAX_SLOTS + 1000) as u64 {
            reads.remember_slot(
                (Address::zero(), H256::from_low_u64_be(i)),
                Some(U256::one()),
            );
        }
        assert!(
            reads
                .slots
                .iter()
                .all(|shard| shard.map.read().unwrap().len() <= slots_per_shard)
        );
    }
}

#[cfg(test)]
mod buffered_location_tests {
    use super::*;
    use ethrex_common::types::{BlockBody, LegacyTransaction, Transaction};

    fn block(
        number: BlockNumber,
        parent_hash: H256,
        timestamp: u64,
        txs: Vec<Transaction>,
    ) -> Block {
        let header = BlockHeader {
            number,
            parent_hash,
            timestamp,
            ..Default::default()
        };
        Block::new(
            header,
            BlockBody {
                transactions: txs,
                ..Default::default()
            },
        )
    }

    fn buffer(store: &Store, block: &Block) {
        store
            .block_data_buffer
            .write()
            .unwrap()
            .insert(block.clone(), vec![], vec![]);
    }

    /// A transaction in a buffered block on the head's chain SHALL be found there without the
    /// canonical table, and one in a buffered sibling SHALL NOT: the table, empty here,
    /// decides it.
    #[tokio::test]
    async fn buffered_locations_on_the_head_chain_are_canonical() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let tx = Transaction::LegacyTransaction(LegacyTransaction {
            nonce: 7,
            ..Default::default()
        });
        let other = Transaction::LegacyTransaction(LegacyTransaction {
            nonce: 8,
            ..Default::default()
        });
        let tx_hash = tx.hash(&NativeCrypto);
        let parent = H256::repeat_byte(1);
        let a = block(2, parent, 10, vec![tx.clone()]);
        let sibling = block(2, parent, 11, vec![other, tx]);
        let b = block(3, a.hash(), 12, vec![]);
        for block in [&a, &sibling, &b] {
            buffer(&store, block);
        }

        store.latest_block_header.update(b.header.clone());
        assert_eq!(
            store.get_transaction_location(tx_hash).await.unwrap(),
            Some((2, a.hash(), 0))
        );
        store.latest_block_header.update(sibling.header.clone());
        assert_eq!(
            store.get_transaction_location(tx_hash).await.unwrap(),
            Some((2, sibling.hash(), 1))
        );
        // A head off both chains finds neither.
        store
            .latest_block_header
            .update(block(3, H256::repeat_byte(9), 13, vec![]).header);
        assert_eq!(store.get_transaction_location(tx_hash).await.unwrap(), None);
    }
}

#[cfg(test)]
mod sync_read_tests {
    use super::*;
    use ethrex_common::types::{BlockBody, LegacyTransaction, Transaction, TxType};

    fn block(number: BlockNumber, parent_hash: H256, nonces: std::ops::Range<u64>) -> Block {
        Block::new(
            BlockHeader {
                number,
                parent_hash,
                timestamp: number * 12,
                ..Default::default()
            },
            BlockBody {
                transactions: nonces
                    .map(|nonce| {
                        Transaction::LegacyTransaction(LegacyTransaction {
                            nonce,
                            ..Default::default()
                        })
                    })
                    .collect(),
                ..Default::default()
            },
        )
    }

    fn receipts(count: u64) -> Vec<Receipt> {
        (1..=count)
            .map(|gas| Receipt::new(TxType::Legacy, true, gas * 21_000, vec![]))
            .collect()
    }

    /// Each read on the calling thread SHALL answer what its async counterpart answers,
    /// for a block on disk, a block still buffered on the head's chain and a block the
    /// store does not hold, and for indices within and past a block's transactions and
    /// receipts.
    #[tokio::test]
    async fn sync_reads_answer_as_their_async_counterparts() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let on_disk = block(1, H256::repeat_byte(1), 0..3);
        let buffered = block(2, on_disk.hash(), 10..12);
        store.add_block(on_disk.clone()).await.unwrap();
        store
            .add_receipts(on_disk.hash(), receipts(3))
            .await
            .unwrap();
        store
            .forkchoice_update(vec![], 1, on_disk.hash(), None, None)
            .await
            .unwrap();
        store
            .block_data_buffer
            .write()
            .unwrap()
            .insert(buffered.clone(), receipts(2), vec![]);
        store.latest_block_header.update(buffered.header.clone());
        let unknown = H256::repeat_byte(0x42);

        for hash in [on_disk.hash(), buffered.hash(), unknown] {
            assert_eq!(
                store.get_receipts_for_block_sync(&hash).unwrap(),
                store.get_receipts_for_block(&hash).await.unwrap()
            );
            for (start, max) in [(0, None), (1, None), (1, Some(1)), (0, Some(0)), (5, None)] {
                assert_eq!(
                    store
                        .get_receipts_for_block_from_index_sync(&hash, start, max)
                        .unwrap(),
                    store
                        .get_receipts_for_block_from_index(&hash, start, max)
                        .await
                        .unwrap(),
                    "{start} {max:?}"
                );
            }
            for indices in [vec![], vec![0], vec![0, 2], vec![1, 1], vec![1, 7]] {
                assert_eq!(
                    store
                        .get_block_transactions_at_sync(hash, &indices)
                        .unwrap(),
                    store
                        .get_block_transactions_at(hash, indices.clone())
                        .await
                        .unwrap(),
                    "{indices:?}"
                );
            }
            for index in 0..4 {
                assert_eq!(
                    store.get_transaction_by_location_sync(hash, index).unwrap(),
                    store
                        .get_transaction_by_location(hash, index)
                        .await
                        .unwrap(),
                    "{index}"
                );
            }
        }
        assert_eq!(
            store.get_receipts_for_block_sync(&on_disk.hash()).unwrap(),
            receipts(3)
        );
        assert_eq!(
            store.get_receipts_for_block_sync(&buffered.hash()).unwrap(),
            receipts(2)
        );

        let mut found = 0;
        for transaction in on_disk
            .body
            .transactions
            .iter()
            .chain(&buffered.body.transactions)
        {
            let hash = transaction.hash(&NativeCrypto);
            let location = store.get_transaction_location_sync(hash).unwrap();
            assert_eq!(
                location,
                store.get_transaction_location(hash).await.unwrap()
            );
            found += usize::from(location.is_some());
        }
        assert_eq!(found, 5);
        assert_eq!(store.get_transaction_location_sync(unknown).unwrap(), None);
    }

    /// Scanning a block's logs SHALL count the receipts reading them counts and report, of
    /// the successful ones, the logs the filter accepts with their receipt and block log
    /// indices, as filtering the receipts read whole does: for a block on disk, one still
    /// buffered, an empty block and a block the store does not hold, with failed receipts
    /// among them, under filters accepting every log, none, or some.
    #[tokio::test]
    async fn scanned_block_logs_match_the_filtered_receipts() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let log = |address: u64, topics: &[u64]| Log {
            address: Address::from_low_u64_be(address),
            topics: topics.iter().map(|t| H256::from_low_u64_be(*t)).collect(),
            data: Bytes::from(vec![address as u8; (address * 29 % 70) as usize]),
        };
        let logged_receipts = || {
            vec![
                Receipt::new(
                    TxType::Legacy,
                    true,
                    21_000,
                    vec![log(1, &[1]), log(2, &[1, 2])],
                ),
                Receipt::new(TxType::EIP1559, false, 42_000, vec![log(1, &[1])]),
                Receipt::new(TxType::EIP1559, true, 63_000, vec![]),
                Receipt::new(
                    TxType::EIP2930,
                    true,
                    84_000,
                    vec![log(3, &[]), log(1, &[2, 3, 4, 5, 6]), log(2, &[1])],
                ),
            ]
        };
        let on_disk = block(1, H256::repeat_byte(1), 0..4);
        let empty = block(2, on_disk.hash(), 0..0);
        let buffered = block(3, empty.hash(), 10..14);
        store.add_block(on_disk.clone()).await.unwrap();
        store
            .add_receipts(on_disk.hash(), logged_receipts())
            .await
            .unwrap();
        store.add_block(empty.clone()).await.unwrap();
        store.block_data_buffer.write().unwrap().insert(
            buffered.clone(),
            logged_receipts(),
            vec![],
        );
        let unknown = H256::repeat_byte(0x42);

        type LogFilter = dyn Fn(Address, &[H256]) -> bool;
        let filters: [&LogFilter; 4] = [
            &|_, _| true,
            &|_, _| false,
            &|address, _| address == Address::from_low_u64_be(1),
            &|_, topics| topics.first() == Some(&H256::from_low_u64_be(1)),
        ];
        for hash in [on_disk.hash(), empty.hash(), buffered.hash(), unknown] {
            let receipts = store.get_receipts_for_block_sync(&hash).unwrap();
            for (filter_index, filter) in filters.iter().enumerate() {
                let mut expected = Vec::new();
                let mut block_log_index = 0;
                for (tx_index, receipt) in receipts.iter().enumerate() {
                    if !receipt.succeeded {
                        continue;
                    }
                    for log in &receipt.logs {
                        if filter(log.address, &log.topics) {
                            expected.push((tx_index, block_log_index, log.clone()));
                        }
                        block_log_index += 1;
                    }
                }
                assert_eq!(
                    store.scan_block_logs_sync(&hash, filter).unwrap(),
                    (receipts.len(), expected),
                    "{hash:#x} filter {filter_index}"
                );
            }
        }
        for hash in [on_disk.hash(), buffered.hash()] {
            let (receipt_count, logs) = store.scan_block_logs_sync(&hash, |_, _| true).unwrap();
            assert_eq!(receipt_count, 4);
            let positions: Vec<(usize, u64)> = logs
                .iter()
                .map(|(tx_index, log_index, _)| (*tx_index, *log_index))
                .collect();
            assert_eq!(positions, vec![(0, 0), (0, 1), (3, 2), (3, 3), (3, 4)]);
        }
        assert_eq!(
            store
                .scan_block_logs_sync(&empty.hash(), |_, _| true)
                .unwrap(),
            (0, Vec::new())
        );
    }

    /// Reading a range of headers SHALL give each header reading it alone gives, for blocks
    /// on disk, one still buffered and the head, keep only those the filter accepts, and
    /// stop at the first block without a header.
    #[tokio::test]
    async fn header_ranges_read_as_single_headers() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let mut blocks: Vec<Block> = Vec::new();
        for number in 1..=5 {
            let parent_hash = blocks
                .last()
                .map_or(H256::repeat_byte(1), |parent| parent.hash());
            blocks.push(block(number, parent_hash, 0..number));
        }
        for on_disk in &blocks[..3] {
            store.add_block(on_disk.clone()).await.unwrap();
        }
        for buffered in &blocks[3..] {
            store
                .block_data_buffer
                .write()
                .unwrap()
                .insert(buffered.clone(), vec![], vec![]);
        }
        let canonical: Vec<(BlockNumber, BlockHash)> = blocks[..4]
            .iter()
            .map(|block| (block.header.number, block.hash()))
            .collect();
        store
            .forkchoice_update(canonical, 4, blocks[3].hash(), None, None)
            .await
            .unwrap();
        // The head is served without a canonical hash on disk.
        store.latest_block_header.update(blocks[4].header.clone());

        let single = |number: BlockNumber| store.get_block_header(number).unwrap();
        let (headers, missing) = store.get_block_headers_sync(1, 5, |_| true).unwrap();
        assert_eq!(missing, None);
        let expected: Vec<BlockHeader> = (1..=5).map(|n| single(n).unwrap()).collect();
        assert_eq!(headers, expected);
        assert_eq!(
            headers.iter().map(BlockHeader::hash).collect::<Vec<_>>(),
            blocks.iter().map(Block::hash).collect::<Vec<_>>()
        );

        let (headers, missing) = store
            .get_block_headers_sync(2, 8, |header| header.number % 2 == 1)
            .unwrap();
        assert_eq!(single(6), None);
        assert_eq!(missing, Some(6));
        assert_eq!(headers, vec![single(3).unwrap(), single(5).unwrap()]);

        assert_eq!(
            store.get_block_headers_sync(0, 3, |_| true).unwrap(),
            (vec![], Some(0))
        );
    }

    #[test]
    fn encode_h256_rlp_matches_rlp_encode() {
        for hash in [
            H256::zero(),
            H256::repeat_byte(0xff),
            H256::from_low_u64_be(0x0123_4567_89ab_cdef),
            keccak(b"ethrex-rocksdb-p95"),
        ] {
            assert_eq!(
                encode_h256_rlp(&hash).as_slice(),
                hash.encode_to_vec().as_slice()
            );
        }
    }

    #[derive(Default, Debug)]
    struct BackendCallCounts {
        pinned_multi_gets: std::sync::atomic::AtomicUsize,
        copying_multi_gets: std::sync::atomic::AtomicUsize,
        max_pinned_multi_get_len: std::sync::atomic::AtomicUsize,
        pinned_gets: std::sync::atomic::AtomicUsize,
        copying_gets: std::sync::atomic::AtomicUsize,
    }

    impl BackendCallCounts {
        fn reset(&self) {
            self.pinned_multi_gets.store(0, Ordering::Release);
            self.copying_multi_gets.store(0, Ordering::Release);
            self.max_pinned_multi_get_len.store(0, Ordering::Release);
            self.pinned_gets.store(0, Ordering::Release);
            self.copying_gets.store(0, Ordering::Release);
        }
    }

    /// Wraps `store.backend` so every `begin_read`, `begin_snapshot_read`, and direct backend
    /// point lookup records pinned vs copying dispatch counts and maximum pinned batch width.
    fn wrap_counting_backend(store: &mut Store) -> Arc<BackendCallCounts> {
        struct CountingView {
            inner: Arc<dyn StorageReadView>,
            counts: Arc<BackendCallCounts>,
        }
        impl StorageReadView for CountingView {
            fn get(&self, table: &'static str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
                self.counts.copying_gets.fetch_add(1, Ordering::Relaxed);
                self.inner.get(table, key)
            }
            fn get_pinned_with(
                &self,
                table: &'static str,
                key: &[u8],
                f: &mut dyn FnMut(&[u8]),
            ) -> Result<bool, StoreError> {
                self.counts.pinned_gets.fetch_add(1, Ordering::Relaxed);
                self.inner.get_pinned_with(table, key, f)
            }
            fn multi_get(
                &self,
                table: &'static str,
                keys: &[&[u8]],
            ) -> Vec<Result<Option<Vec<u8>>, StoreError>> {
                self.counts
                    .copying_multi_gets
                    .fetch_add(1, Ordering::Relaxed);
                self.inner.multi_get(table, keys)
            }
            fn multi_get_pinned_with(
                &self,
                table: &'static str,
                keys: &[&[u8]],
                f: &mut dyn FnMut(usize, crate::api::PinnedSliceResult<'_>),
            ) {
                self.counts
                    .pinned_multi_gets
                    .fetch_add(1, Ordering::Relaxed);
                self.counts
                    .max_pinned_multi_get_len
                    .fetch_max(keys.len(), Ordering::Relaxed);
                self.inner.multi_get_pinned_with(table, keys, f);
            }
            fn warm_multi_get_until(
                &self,
                table: &'static str,
                keys: &[&[u8]],
                should_stop: &(dyn Fn() -> bool + Sync),
            ) -> (usize, bool) {
                self.inner.warm_multi_get_until(table, keys, should_stop)
            }
            fn warm_multi_get_checked(&self, table: &'static str, keys: &[&[u8]]) -> (usize, bool) {
                self.inner.warm_multi_get_checked(table, keys)
            }
            fn warm_multi_get(&self, table: &'static str, keys: &[&[u8]]) -> usize {
                self.inner.warm_multi_get(table, keys)
            }
            fn prefix_iterator(
                &self,
                table: &'static str,
                prefix: &[u8],
            ) -> Result<Box<dyn Iterator<Item = crate::api::PrefixResult> + '_>, StoreError>
            {
                self.inner.prefix_iterator(table, prefix)
            }
            fn first_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
                self.inner.first_key(table)
            }
            fn last_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
                self.inner.last_key(table)
            }
        }
        #[derive(Debug)]
        struct CountingBackend {
            inner: Arc<dyn StorageBackend>,
            counts: Arc<BackendCallCounts>,
        }
        impl StorageBackend for CountingBackend {
            fn clear_table(&self, table: &'static str) -> Result<(), StoreError> {
                self.inner.clear_table(table)
            }
            fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
                Ok(Arc::new(CountingView {
                    inner: self.inner.begin_read()?,
                    counts: Arc::clone(&self.counts),
                }))
            }
            fn begin_snapshot_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
                Ok(Arc::new(CountingView {
                    inner: self.inner.begin_snapshot_read()?,
                    counts: Arc::clone(&self.counts),
                }))
            }
            fn get_pinned_with(
                &self,
                table: &'static str,
                key: &[u8],
                f: &mut dyn FnMut(&[u8]),
            ) -> Result<bool, StoreError> {
                self.counts.pinned_gets.fetch_add(1, Ordering::Relaxed);
                self.inner.get_pinned_with(table, key, f)
            }
            fn begin_write(
                &self,
            ) -> Result<Box<dyn crate::api::StorageWriteBatch + 'static>, StoreError> {
                self.inner.begin_write()
            }
            fn begin_locked(
                &self,
                table_name: &'static str,
            ) -> Result<Box<dyn crate::api::StorageLockedView + 'static>, StoreError> {
                self.inner.begin_locked(table_name)
            }
            fn create_checkpoint(&self, path: &Path) -> Result<(), StoreError> {
                self.inner.create_checkpoint(path)
            }
            fn flush(&self) -> Result<(), StoreError> {
                self.inner.flush()
            }
        }
        let counts = Arc::new(BackendCallCounts::default());
        store.backend = Arc::new(CountingBackend {
            inner: Arc::clone(&store.backend),
            counts: Arc::clone(&counts),
        });
        counts
    }

    /// Pinned sharded flat-KV decoding and zero-copy single-key lookups
    /// (`load_block_header_by_hash`, `get_canonical_block_hash_sync`, `load_canonical_block_hash`,
    /// `get_code_metadata`, `code_exists`) SHALL match standard lookups across both small
    /// (`<= FLAT_KEYS_PER_SHARD`) and multi-shard (`> FLAT_KEYS_PER_SHARD`) batches including
    /// unsorted/duplicate keys and misses.
    #[test]
    fn pinned_sharded_flat_batch_and_single_lookups_equivalence() {
        #[cfg(feature = "rocksdb")]
        let _serial = crate::backend::rocksdb::tests::RING_COUNT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        #[cfg(feature = "rocksdb")]
        let _dir = tempfile::tempdir().unwrap();
        #[cfg(feature = "rocksdb")]
        let mut store = Store::new(_dir.path(), EngineType::RocksDB).unwrap();
        #[cfg(not(feature = "rocksdb"))]
        let mut store = Store::new("", EngineType::InMemory).unwrap();

        // Populate 40 accounts with non-empty storage slots so flat-KV batch reads exercise
        // both single-shard (<= 16) and multi-shard (> 16) paths.
        let mut updates = Vec::new();
        let mut addrs = Vec::new();
        let mut code_hashes = Vec::new();
        for i in 1u64..=40 {
            let addr = Address::from_low_u64_be(i);
            addrs.push(addr);
            let bytecode = Bytes::from(vec![0x60u8, (i & 0xff) as u8, 0x00, 0x5b]);
            let code = Code::from_bytecode(bytecode, &NativeCrypto);
            let code_hash = code.hash;
            code_hashes.push((code_hash, code.len() as u64));
            let mut added_storage = SeededHashMap::default();
            added_storage.insert(H256::from_low_u64_be(i * 10), U256::from(i * 100));
            added_storage.insert(H256::from_low_u64_be(i * 10 + 1), U256::from(i * 100 + 1));
            updates.push(AccountUpdate {
                address: addr,
                removed: false,
                info: Some(AccountInfo {
                    code_hash,
                    balance: U256::from(i * 1_000),
                    nonce: i,
                }),
                code: Some(code),
                added_storage,
                removed_storage: false,
            });
        }

        // Mark FKV complete before committing block 1 so `commit_to_disk` writes flat-KV leaves
        // into `ACCOUNT_FLATKEYVALUE` and `STORAGE_FLATKEYVALUE` and batch reads hit them directly.
        {
            let mut tx = store.backend.begin_write().unwrap();
            tx.put(MISC_VALUES, b"last_written", &[0xff]).unwrap();
            tx.commit().unwrap();
            *store.last_computed_flatkeyvalue.write().unwrap() = vec![0xff];
            store.fkv_complete.store(true, Ordering::Release);
        }

        let mut genesis_block = block(0, H256::zero(), 0..0);
        genesis_block.header.state_root = EMPTY_TRIE_HASH;
        let genesis_hash = genesis_block.hash();
        rt.block_on(async {
            store.add_block(genesis_block.clone()).await.unwrap();
            store
                .forkchoice_update(vec![(0, genesis_hash)], 0, genesis_hash, None, None)
                .await
                .unwrap();
        });

        let applied = store
            .apply_account_updates_batch(genesis_hash, &updates)
            .unwrap()
            .unwrap();
        let state_root = applied.state_trie_hash;
        let mut b1 = block(1, genesis_hash, 0..1);
        b1.header.state_root = state_root;
        let b1_hash = b1.hash();
        let update_batch = UpdateBatch {
            account_updates: applied.state_updates,
            storage_updates: applied.storage_updates,
            receipts: vec![(b1_hash, vec![])],
            blocks: vec![b1.clone()],
            code_updates: applied.code_updates,
            commit_depth: Some(0),
            wait_for_flush: true,
        };
        store.store_block_updates(update_batch).unwrap();
        rt.block_on(async {
            store
                .forkchoice_update(vec![(1, b1_hash)], 1, b1_hash, None, None)
                .await
                .unwrap();
        });

        // Commit block 1's trie layer to disk and flush RocksDB SSTs so subsequent batch reads
        // MUST read and decode every populated account and storage slot from the flat-KV tables
        // on disk rather than answering from the in-memory `trie_cache`.
        {
            let trie = store.trie_cache.read().unwrap().clone();
            commit_to_disk(
                store.backend.as_ref(),
                &store.flatkeyvalue_control_tx,
                &store.trie_cache,
                &store.trie_commits,
                &trie,
                state_root,
                false,
            )
            .unwrap();
            store.backend.flush().unwrap();
        }

        // Wrap the backend so snapshot views verify that single- and multi-shard flat-KV reads
        // dispatch through `multi_get_pinned_with` and never regress to copying `multi_get`, and
        // uncached point lookups dispatch through `get_pinned_with` rather than copying `get`.
        let call_counts = wrap_counting_backend(&mut store);

        // Build unsorted query list with duplicates and missing accounts.
        let missing_addr = Address::from_low_u64_be(9_999);
        let mut query_addrs: Vec<Address> = addrs.iter().rev().copied().collect();
        query_addrs.push(missing_addr);
        query_addrs.push(addrs[0]);
        query_addrs.push(addrs[19]);
        query_addrs.push(missing_addr);

        // Multi-shard (> 16) and single-shard (<= 16) account batch reads from disk.
        call_counts.reset();
        let (batch_accounts, acc_counts) = store
            .get_account_states_batch_by_root_counted(state_root, &query_addrs)
            .unwrap();
        assert!(
            call_counts.pinned_multi_gets.load(Ordering::Acquire) >= 2,
            "multi-shard account batch must invoke multi_get_pinned_with across >= 2 shards"
        );
        assert_eq!(
            call_counts.copying_multi_gets.load(Ordering::Acquire),
            0,
            "multi-shard account batch must not fall back to copying multi_get"
        );
        // Every populated account + the missing account must have hit backing-store flat-KV
        // (40 populated + 1 missing = 41 distinct lookups, deduplicating the 3 duplicate entries).
        assert_eq!(acc_counts.disk + acc_counts.warm, addrs.len() + 1);
        assert_eq!(
            batch_accounts.iter().filter(|a| a.is_some()).count(),
            addrs.len() + 2
        );
        for (addr, got) in query_addrs.iter().zip(&batch_accounts) {
            let expected = store.get_account_state_by_root(state_root, *addr).unwrap();
            assert_eq!(got, &expected, "account mismatch for {addr:?}");
        }
        call_counts.reset();
        let (small_accounts, small_acc_counts) = store
            .get_account_states_batch_by_root_counted(state_root, &query_addrs[..8])
            .unwrap();
        assert_eq!(
            call_counts.pinned_multi_gets.load(Ordering::Acquire),
            1,
            "single-shard account batch must invoke multi_get_pinned_with once"
        );
        assert_eq!(
            call_counts.copying_multi_gets.load(Ordering::Acquire),
            0,
            "single-shard account batch must not fall back to copying multi_get"
        );
        assert_eq!(small_acc_counts.disk + small_acc_counts.warm, 8);
        assert_eq!(&small_accounts[..], &batch_accounts[..8]);

        // Multi-shard (> 16) and single-shard (<= 16) storage batch reads with duplicate hits & misses.
        let mut slot_queries: Vec<(H256, H256, H256)> = Vec::new();
        for (idx, addr) in addrs.iter().enumerate() {
            let i = (idx + 1) as u64;
            let acc_hash = hash_address_fixed(addr);
            let acc_state = store
                .get_account_state_by_root(state_root, *addr)
                .unwrap()
                .unwrap();
            slot_queries.push((
                acc_hash,
                acc_state.storage_root,
                H256::from_low_u64_be(i * 10),
            ));
            slot_queries.push((
                acc_hash,
                acc_state.storage_root,
                H256::from_low_u64_be(i * 10 + 1),
            ));
            slot_queries.push((
                acc_hash,
                acc_state.storage_root,
                H256::from_low_u64_be(999_999),
            ));
        }
        slot_queries.reverse();
        slot_queries.push(slot_queries[0]); // duplicate miss
        slot_queries.push(slot_queries[1]); // duplicate hit
        call_counts.reset();
        let (batch_slots, slot_counts) = store
            .get_storage_values_batch_by_root_counted(state_root, &slot_queries)
            .unwrap();
        assert!(
            call_counts.pinned_multi_gets.load(Ordering::Acquire) >= 2,
            "multi-shard storage batch must invoke multi_get_pinned_with across >= 2 shards"
        );
        assert_eq!(
            call_counts.copying_multi_gets.load(Ordering::Acquire),
            0,
            "multi-shard storage batch must not fall back to copying multi_get"
        );
        // Every distinct slot (40 * 3 = 120) must have hit backing-store flat-KV.
        assert_eq!(slot_counts.disk + slot_counts.warm, addrs.len() * 3);
        assert_eq!(
            batch_slots.iter().filter(|s| s.is_some()).count(),
            addrs.len() * 2 + 1
        );
        for ((acc_hash, storage_root, slot), got) in slot_queries.iter().zip(&batch_slots) {
            let expected = store
                .get_storage_at_root_with_known_storage_root(
                    state_root,
                    *acc_hash,
                    *storage_root,
                    *slot,
                )
                .unwrap();
            assert_eq!(got, &expected, "storage mismatch for slot {slot:?}");
        }
        call_counts.reset();
        let (small_slots, small_slot_counts) = store
            .get_storage_values_batch_by_root_counted(state_root, &slot_queries[..6])
            .unwrap();
        assert_eq!(
            call_counts.pinned_multi_gets.load(Ordering::Acquire),
            1,
            "single-shard storage batch must invoke multi_get_pinned_with once"
        );
        assert_eq!(
            call_counts.copying_multi_gets.load(Ordering::Acquire),
            0,
            "single-shard storage batch must not fall back to copying multi_get"
        );
        assert_eq!(small_slot_counts.disk + small_slot_counts.warm, 6);
        assert_eq!(&small_slots[..], &batch_slots[..6]);

        // Verify zero-copy single-key lookups on disk (evicting latest_block_header cache via
        // reading genesis block 0 while head is block 1, and checking code_exists + metadata)
        // dispatch through `get_pinned_with` rather than copying `get`. The canonical hash
        // cache already holds height 0, so it is forgotten to make the lookup read the table.
        store.canonical.invalidate([0]);
        call_counts.reset();
        assert_eq!(
            store.get_canonical_block_hash_sync(0).unwrap(),
            Some(genesis_hash)
        );
        assert_eq!(call_counts.pinned_gets.load(Ordering::Acquire), 1);
        assert_eq!(call_counts.copying_gets.load(Ordering::Acquire), 0);

        call_counts.reset();
        assert_eq!(
            store.load_canonical_block_hash(0).unwrap(),
            Some(genesis_hash)
        );
        assert_eq!(call_counts.pinned_gets.load(Ordering::Acquire), 1);
        assert_eq!(call_counts.copying_gets.load(Ordering::Acquire), 0);

        call_counts.reset();
        assert_eq!(
            store.load_block_header_by_hash(genesis_hash).unwrap(),
            Some(genesis_block.header)
        );
        assert_eq!(call_counts.pinned_gets.load(Ordering::Acquire), 1);
        assert_eq!(call_counts.copying_gets.load(Ordering::Acquire), 0);

        for (code_hash, expected_len) in &code_hashes[..5] {
            call_counts.reset();
            assert!(store.code_exists(*code_hash).unwrap());
            assert_eq!(call_counts.pinned_gets.load(Ordering::Acquire), 1);
            assert_eq!(call_counts.copying_gets.load(Ordering::Acquire), 0);

            call_counts.reset();
            let meta = store.get_code_metadata(*code_hash).unwrap().unwrap();
            assert_eq!(meta.length, *expected_len);
            assert_eq!(call_counts.pinned_gets.load(Ordering::Acquire), 1);
            assert_eq!(call_counts.copying_gets.load(Ordering::Acquire), 0);
        }
        call_counts.reset();
        assert!(!store.code_exists(H256::repeat_byte(0xde)).unwrap());
        assert_eq!(call_counts.pinned_gets.load(Ordering::Acquire), 1);
        assert_eq!(call_counts.copying_gets.load(Ordering::Acquire), 0);

        call_counts.reset();
        assert_eq!(
            store.get_code_metadata(H256::repeat_byte(0xde)).unwrap(),
            None
        );
        // Miss checks `ACCOUNT_CODE_METADATA` then falls back to `ACCOUNT_CODES`, both pinned.
        assert_eq!(call_counts.pinned_gets.load(Ordering::Acquire), 2);
        assert_eq!(call_counts.copying_gets.load(Ordering::Acquire), 0);

        // Verify stored empty flat-KV values decode to `Ok(None)` while malformed RLP bytes
        // propagate `Err(StoreError::RLPDecode(_))` through the pinned flat-KV decoders.
        let empty_addr = Address::from_low_u64_be(50_001);
        let corrupt_addr = Address::from_low_u64_be(50_002);
        let acc0_hash = hash_address_fixed(&addrs[0]);
        let acc0_storage_root = store
            .get_account_state_by_root(state_root, addrs[0])
            .unwrap()
            .unwrap()
            .storage_root;
        let empty_slot = H256::from_low_u64_be(50_001);
        let corrupt_slot = H256::from_low_u64_be(50_002);
        {
            let mut tx = store.backend.begin_write().unwrap();
            let empty_acc_key = account_leaf_key(&hash_address_fixed(&empty_addr));
            let corrupt_acc_key = account_leaf_key(&hash_address_fixed(&corrupt_addr));
            let empty_slot_key =
                prefixed_storage_leaf_key(&acc0_hash, &hash_key_fixed(&empty_slot));
            let corrupt_slot_key =
                prefixed_storage_leaf_key(&acc0_hash, &hash_key_fixed(&corrupt_slot));
            tx.put(ACCOUNT_FLATKEYVALUE, &empty_acc_key, &[]).unwrap();
            tx.put(ACCOUNT_FLATKEYVALUE, &corrupt_acc_key, &[0xff, 0xff])
                .unwrap();
            tx.put(STORAGE_FLATKEYVALUE, &empty_slot_key, &[]).unwrap();
            tx.put(STORAGE_FLATKEYVALUE, &corrupt_slot_key, &[0xff, 0xff])
                .unwrap();
            tx.commit().unwrap();
            store.backend.flush().unwrap();
        }
        assert_eq!(
            store
                .get_account_states_batch_by_root(state_root, &[empty_addr, empty_addr])
                .unwrap(),
            vec![None, None]
        );
        assert!(matches!(
            store.get_account_states_batch_by_root(state_root, &[addrs[0], corrupt_addr]),
            Err(StoreError::RLPDecode(_))
        ));
        assert_eq!(
            store
                .get_storage_values_batch_by_root(
                    state_root,
                    &[
                        (acc0_hash, acc0_storage_root, empty_slot),
                        (acc0_hash, acc0_storage_root, empty_slot),
                    ],
                )
                .unwrap(),
            vec![None, None]
        );
        assert!(matches!(
            store.get_storage_values_batch_by_root(
                state_root,
                &[
                    (acc0_hash, acc0_storage_root, H256::from_low_u64_be(10)),
                    (acc0_hash, acc0_storage_root, corrupt_slot),
                ],
            ),
            Err(StoreError::RLPDecode(_))
        ));
    }

    /// `get_account_codes_batch` on the sharded `multi_get_pinned_with` path SHALL decode
    /// blob-backed bytecodes, inline small bytecodes, legacy raw-RLP rows (without jumpdest
    /// bitmaps), duplicate hits, and duplicate misses identically to `get_account_code`.
    #[test]
    fn sharded_account_codes_batch_decodes_blobs_legacy_and_duplicates() {
        #[cfg(feature = "rocksdb")]
        let _serial = crate::backend::rocksdb::tests::RING_COUNT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        #[cfg(feature = "rocksdb")]
        let _dir = tempfile::tempdir().unwrap();
        #[cfg(feature = "rocksdb")]
        let mut store = Store::new(_dir.path(), EngineType::RocksDB).unwrap();
        #[cfg(not(feature = "rocksdb"))]
        let mut store = Store::new("", EngineType::InMemory).unwrap();

        let mut expected_codes: Vec<(H256, Code)> = Vec::new();
        {
            let mut tx = store.backend.begin_write().unwrap();
            // 1. Blob-backed (> 32 bytes) and inline (<= 32 bytes) modern encoded rows.
            // 150 distinct entries + empty + legacy rows ensures a multi-shard batch where
            // each shard carries > 64 keys (`SeenSlots::Heap`), exercising real RocksDB `.blob`
            // reads, heap-backed callback tracking, and cross-shard alignment together.
            for i in 0u16..150 {
                let mut raw = vec![0x5bu8; if i % 2 == 0 { 128 } else { 12 }];
                raw[0] = 0x61; // PUSH2
                raw[1] = (i >> 8) as u8;
                raw[2] = (i & 0xff) as u8;
                raw[3] = 0x5b;
                let code = Code::from_bytecode(Bytes::from(raw), &NativeCrypto);
                let encoded = encode_code(&code);
                tx.put(ACCOUNT_CODES, code.hash.as_bytes(), &encoded)
                    .unwrap();
                expected_codes.push((code.hash, code));
            }
            // 1b. Valid encoded empty contract (distinct from absent row or malformed zero-length row).
            {
                let empty_code = Code::from_bytecode(Bytes::new(), &NativeCrypto);
                let encoded = encode_code(&empty_code);
                tx.put(ACCOUNT_CODES, empty_code.hash.as_bytes(), &encoded)
                    .unwrap();
                expected_codes.push((empty_code.hash, empty_code));
            }
            // 2. Legacy RLP-list-of-u32 rows (before bitmap representation; recomputed on decode).
            for i in 0u8..4 {
                let mut raw = vec![0x60u8, i, 0x5b, 0x00];
                raw.extend(std::iter::repeat_n(0x5b, 64)); // > 32B so RocksDB stores in blob file
                let bytecode = Bytes::from(raw);
                let code = Code::from_bytecode(bytecode, &NativeCrypto);
                let offsets: Vec<u32> = (0..code.len())
                    .filter(|offset| code.is_valid_jumpdest(*offset))
                    .map(|offset| offset as u32)
                    .collect();
                let mut legacy_encoded = Vec::new();
                code.code().encode(&mut legacy_encoded);
                offsets.encode(&mut legacy_encoded);
                tx.put(ACCOUNT_CODES, code.hash.as_bytes(), &legacy_encoded)
                    .unwrap();
                expected_codes.push((code.hash, code));
            }
            tx.commit().unwrap();
            store.backend.flush().unwrap();
        }
        #[cfg(feature = "rocksdb")]
        {
            // Confirm RocksDB actually created at least one physical `.blob` file for the >32B
            // bytecode entries rather than storing all fixture values inline.
            let blob_bytes: u64 = std::fs::read_dir(_dir.path())
                .unwrap()
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "blob"))
                .map(|path| std::fs::metadata(path).unwrap().len())
                .sum();
            assert!(
                blob_bytes > 0,
                "ACCOUNT_CODES fixture must create non-empty RocksDB .blob file(s)"
            );
        }

        // Wrap the backend to verify that the sharded path invokes `multi_get_pinned_with`
        // across multiple >64-key shards (`SeenSlots::Heap`) and never falls back to copying `multi_get`.
        let call_counts = wrap_counting_backend(&mut store);

        let miss_a = H256::repeat_byte(0xee);
        let miss_b = H256::repeat_byte(0xef);
        let legacy_idx = expected_codes.len() - 1;
        let mut query: Vec<H256> = expected_codes.iter().map(|(h, _)| *h).collect();
        query.push(miss_a);
        query.push(expected_codes[0].0); // duplicate blob-backed hit
        query.push(expected_codes[legacy_idx].0); // duplicate legacy hit
        query.push(miss_b);
        query.push(miss_a); // duplicate miss
        query.reverse();

        struct ForceShardedGuard;
        impl Drop for ForceShardedGuard {
            fn drop(&mut self) {
                FORCE_CODE_SHARD_SIZE.set(None);
            }
        }
        FORCE_CODE_SHARD_SIZE.set(Some(80));
        let _guard = ForceShardedGuard;
        let (got, counts) = store.get_account_codes_batch_counted(&query).unwrap();
        drop(_guard);

        assert!(
            call_counts.pinned_multi_gets.load(Ordering::Acquire) >= 2,
            "sharded bytecode batch must invoke multi_get_pinned_with across >= 2 shards"
        );
        assert!(
            call_counts.max_pinned_multi_get_len.load(Ordering::Acquire) > 64,
            "sharded bytecode batch must exercise >64-key shards (SeenSlots::Heap) on real RocksDB blobs"
        );
        assert_eq!(
            call_counts.copying_multi_gets.load(Ordering::Acquire),
            0,
            "sharded bytecode batch must not fall back to copying multi_get"
        );

        assert_eq!(got.len(), query.len());
        // Distinct missing hashes queried against backend = all present + 2 misses.
        assert_eq!(counts.disk + counts.warm, expected_codes.len() + 2);
        let by_hash: HashMap<H256, Code> = expected_codes.into_iter().collect();
        for (hash, result) in query.iter().zip(got) {
            assert_eq!(
                result.as_ref().map(|c| (c.hash, c.code(), c.jumpdests())),
                by_hash.get(hash).map(|c| (c.hash, c.code(), c.jumpdests())),
                "code mismatch for {hash:?}"
            );
        }

        // Malformed bytecode bytes (both non-empty invalid RLP and zero-length stored rows) MUST
        // propagate `Err(StoreError::RLPDecode(_))` through the sharded pinned bytecode decoder.
        let corrupt_code_hash = H256::repeat_byte(0xdc);
        let zero_len_code_hash = H256::repeat_byte(0xdd);
        {
            let mut tx = store.backend.begin_write().unwrap();
            tx.put(ACCOUNT_CODES, corrupt_code_hash.as_bytes(), &[0xff, 0xff])
                .unwrap();
            tx.put(ACCOUNT_CODES, zero_len_code_hash.as_bytes(), &[])
                .unwrap();
            tx.commit().unwrap();
            store.backend.flush().unwrap();
        }
        FORCE_CODE_SHARD_SIZE.set(Some(2));
        let _guard = ForceShardedGuard;
        assert!(matches!(
            store.get_account_codes_batch_counted(&[miss_a, corrupt_code_hash, miss_b]),
            Err(StoreError::RLPDecode(_))
        ));
        assert!(matches!(
            store.get_account_codes_batch_counted(&[miss_a, zero_len_code_hash, miss_b]),
            Err(StoreError::RLPDecode(_))
        ));
        drop(_guard);
    }

    /// `timed_multi_get_pinned_decoded` SHALL deduplicate before calling the backend, base
    /// both latency classification and `disk`/`warm` weights on the exact distinct lookup
    /// count, exclude decode CPU time from I/O latency, and preserve hits, misses, and errors.
    #[test]
    fn batch_read_metrics_deterministic_distinct_lookups_and_decode_exclusion() {
        use std::sync::atomic::{AtomicU64, AtomicUsize};
        use std::time::Duration;

        struct MockClockView<'a> {
            clock_us: &'a AtomicU64,
            io_cost_us: u64,
            seen_keys: &'a AtomicUsize,
        }
        impl StorageReadView for MockClockView<'_> {
            fn get(
                &self,
                _table: &'static str,
                _key: &[u8],
            ) -> Result<Option<Vec<u8>>, StoreError> {
                Ok(None)
            }
            fn multi_get_pinned_with(
                &self,
                _table: &'static str,
                keys: &[&[u8]],
                f: &mut dyn FnMut(usize, crate::api::PinnedSliceResult<'_>),
            ) {
                self.seen_keys.store(keys.len(), Ordering::SeqCst);
                self.clock_us.fetch_add(self.io_cost_us, Ordering::SeqCst);
                // Deliver callbacks out of order (reversed) to exercise unordered delivery.
                for (idx, &k) in keys.iter().enumerate().rev() {
                    match k {
                        b"hit" => f(idx, Ok(Some(b"val"))),
                        b"err" => f(idx, Err(StoreError::Custom("io-err".to_string()))),
                        _ => f(idx, Ok(None)),
                    }
                }
            }
            fn prefix_iterator(
                &self,
                _table: &'static str,
                _prefix: &[u8],
            ) -> Result<Box<dyn Iterator<Item = crate::api::PrefixResult> + '_>, StoreError>
            {
                Ok(Box::new(std::iter::empty()))
            }
            fn first_key(&self, _table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
                Ok(None)
            }
            fn last_key(&self, _table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
                Ok(None)
            }
        }

        // Case 1: 16 copies of 1 distinct key at 150 us (> 120 us 1-key threshold, < 400 us
        // 16-key threshold). Backend must see 1 lookup, and ReadCounts must record weight 1
        // (not 16) as disk!
        let clock_us = AtomicU64::new(0);
        let seen_keys = AtomicUsize::new(0);
        let view = MockClockView {
            clock_us: &clock_us,
            io_cost_us: 150,
            seen_keys: &seen_keys,
        };
        let dup_keys: Vec<&[u8]> = vec![b"hit"; 16];
        let (vals, counts) = timed_multi_get_pinned_decoded_with_clock(
            &view,
            STORAGE_FLATKEYVALUE,
            &dup_keys,
            true,
            || Duration::from_micros(clock_us.load(Ordering::SeqCst)),
            |start, end| end.saturating_sub(start),
            |_, bytes| Ok(Some(bytes.to_vec())),
        );
        assert_eq!(seen_keys.load(Ordering::SeqCst), 1);
        assert_eq!(vals.len(), 16);
        assert!(vals.iter().all(|v| matches!(v, Ok(Some(b)) if b == b"val")));
        assert_eq!(counts.disk, 1);
        assert_eq!(counts.warm, 0);

        // Case 2: 16 distinct keys at the SAME 150 us (< 400 us 16-key threshold) => warm 16.
        let distinct_storage: Vec<[u8; 4]> = (0u32..16).map(|i| i.to_be_bytes()).collect();
        let distinct_keys: Vec<&[u8]> = distinct_storage.iter().map(|k| k.as_slice()).collect();
        clock_us.store(0, Ordering::SeqCst);
        seen_keys.store(0, Ordering::SeqCst);
        let (vals, counts) = timed_multi_get_pinned_decoded_with_clock(
            &view,
            STORAGE_FLATKEYVALUE,
            &distinct_keys,
            true,
            || Duration::from_micros(clock_us.load(Ordering::SeqCst)),
            |start, end| end.saturating_sub(start),
            |_, bytes| Ok(Some(bytes.to_vec())),
        );
        assert_eq!(seen_keys.load(Ordering::SeqCst), 16);
        assert_eq!(vals.len(), 16);
        assert_eq!(counts.disk, 0);
        assert_eq!(counts.warm, 16);

        // Case 3: Callback/decode-time exclusion + mixed hit, miss, and error with duplicates.
        // Backend I/O costs 50 us (warm for 3 distinct keys: threshold = 170 us), while
        // decode adds 2_000 us per hit -> must STILL classify as warm (weight 3)!
        let fast_view = MockClockView {
            clock_us: &clock_us,
            io_cost_us: 50,
            seen_keys: &seen_keys,
        };
        clock_us.store(0, Ordering::SeqCst);
        seen_keys.store(0, Ordering::SeqCst);
        let mixed: Vec<&[u8]> = vec![b"err", b"hit", b"miss", b"hit", b"err"];
        let (vals, counts) = timed_multi_get_pinned_decoded_with_clock(
            &fast_view,
            STORAGE_FLATKEYVALUE,
            &mixed,
            true,
            || Duration::from_micros(clock_us.load(Ordering::SeqCst)),
            |start, end| end.saturating_sub(start),
            |_, bytes| {
                clock_us.fetch_add(2_000, Ordering::SeqCst);
                Ok(Some(bytes.to_vec()))
            },
        );
        assert_eq!(seen_keys.load(Ordering::SeqCst), 3);
        assert_eq!(counts.disk, 0);
        assert_eq!(counts.warm, 3);
        assert!(vals[0].is_err());
        assert_eq!(
            vals[1].as_ref().unwrap().as_deref(),
            Some(b"val".as_slice())
        );
        assert_eq!(vals[2].as_ref().unwrap(), &None);
        assert_eq!(
            vals[3].as_ref().unwrap().as_deref(),
            Some(b"val".as_slice())
        );
        assert!(vals[4].is_err());

        // Case 4: Single-shard direct-write flat-KV path (`single_shard_flat_multi_get_into_with_clock`)
        // MUST exclude decode/callback CPU time from disk-vs-warm classification AND weight by
        // distinct lookups rather than duplicate multiplicity.
        {
            // 4a: 3 distinct keys (with duplicates -> 5 output slots), 50 us I/O (< 170 us
            // warm threshold) + 2_000 us decode per hit -> MUST still classify as warm (0 disk, 3 warm).
            let flat_keys: [[u8; 3]; 5] = [*b"hit", *b"hit", *b"k02", *b"k03", *b"k03"];
            let sorted_indices: [usize; 5] = [0, 1, 2, 3, 4];
            let (unique_indices, group_ends) =
                dedup_sorted_indices(&flat_keys, &sorted_indices).unwrap();
            let mut results: [Option<u8>; 5] = [None; 5];
            clock_us.store(0, Ordering::SeqCst);
            seen_keys.store(0, Ordering::SeqCst);
            let counts = single_shard_flat_multi_get_into_with_clock(
                &fast_view,
                STORAGE_FLATKEYVALUE,
                &flat_keys,
                &sorted_indices,
                &unique_indices,
                Some(&group_ends),
                &mut results,
                true,
                || Duration::from_micros(clock_us.load(Ordering::SeqCst)),
                |start, end| end.saturating_sub(start),
                |bytes| {
                    clock_us.fetch_add(2_000, Ordering::SeqCst);
                    Ok(bytes.first().copied())
                },
            )
            .unwrap();
            assert_eq!(seen_keys.load(Ordering::SeqCst), 3);
            assert_eq!(counts.disk, 0);
            assert_eq!(counts.warm, 3);
            assert_eq!(results, [Some(b'v'), Some(b'v'), None, None, None]);

            // 4b: 1 distinct key repeated 8 times at 150 us I/O (> 120 us 1-key threshold) ->
            // MUST classify as disk with weight 1 (0 warm, 1 disk).
            let dup_flat: [[u8; 3]; 8] = [*b"hit"; 8];
            let dup_sorted: [usize; 8] = [0, 1, 2, 3, 4, 5, 6, 7];
            let (dup_unique, dup_ends) = dedup_sorted_indices(&dup_flat, &dup_sorted).unwrap();
            let mut dup_results: [Option<u8>; 8] = [None; 8];
            clock_us.store(0, Ordering::SeqCst);
            seen_keys.store(0, Ordering::SeqCst);
            let counts = single_shard_flat_multi_get_into_with_clock(
                &view,
                STORAGE_FLATKEYVALUE,
                &dup_flat,
                &dup_sorted,
                &dup_unique,
                Some(&dup_ends),
                &mut dup_results,
                true,
                || Duration::from_micros(clock_us.load(Ordering::SeqCst)),
                |start, end| end.saturating_sub(start),
                |bytes| Ok(bytes.first().copied()),
            )
            .unwrap();
            assert_eq!(seen_keys.load(Ordering::SeqCst), 1);
            assert_eq!(counts.disk, 1);
            assert_eq!(counts.warm, 0);
            assert_eq!(dup_results, [Some(b'v'); 8]);
        }
    }

    /// `timed_multi_get_pinned_decoded` SHALL reject omitted, duplicate, and out-of-bounds
    /// `multi_get_pinned_with` callbacks as `StoreError` rather than silently returning `Ok(None)`,
    /// for both unique and deduplicated batches.
    #[test]
    fn timed_multi_get_pinned_decoded_rejects_omitted_duplicate_and_oob_callbacks() {
        #[derive(Clone, Copy)]
        enum Mode {
            OmitIndex1,
            DuplicateIndex0,
            OutOfBounds,
        }
        struct MisbehavingView(Mode);
        impl StorageReadView for MisbehavingView {
            fn get(
                &self,
                _table: &'static str,
                _key: &[u8],
            ) -> Result<Option<Vec<u8>>, StoreError> {
                Ok(None)
            }
            fn multi_get_pinned_with(
                &self,
                _table: &'static str,
                keys: &[&[u8]],
                f: &mut dyn FnMut(usize, crate::api::PinnedSliceResult<'_>),
            ) {
                match self.0 {
                    Mode::OmitIndex1 => {
                        for idx in (0..keys.len()).rev() {
                            if idx != 1 {
                                f(idx, Ok(Some(keys[idx])));
                            }
                        }
                    }
                    Mode::DuplicateIndex0 => {
                        for idx in (0..keys.len()).rev() {
                            f(idx, Ok(Some(keys[idx])));
                        }
                        f(0, Ok(Some(keys[0])));
                    }
                    Mode::OutOfBounds => {
                        for idx in (0..keys.len()).rev() {
                            f(idx, Ok(Some(keys[idx])));
                        }
                        f(keys.len(), Ok(None));
                    }
                }
            }
            fn prefix_iterator(
                &self,
                _table: &'static str,
                _prefix: &[u8],
            ) -> Result<Box<dyn Iterator<Item = crate::api::PrefixResult> + '_>, StoreError>
            {
                Ok(Box::new(std::iter::empty()))
            }
            fn first_key(&self, _table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
                Ok(None)
            }
            fn last_key(&self, _table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
                Ok(None)
            }
        }

        let unique_keys: [&[u8]; 3] = [b"k0", b"k1", b"k2"];
        let dup_keys: [&[u8]; 4] = [b"k0", b"k1", b"k2", b"k1"];

        // 1. Omitted callback: omitted unique index (and any duplicates of it) MUST return Err,
        // never silently `Ok(None)`, and zero the malformed shard's read counts.
        let (res_u, counts_u) = timed_multi_get_pinned_decoded(
            &MisbehavingView(Mode::OmitIndex1),
            STORAGE_FLATKEYVALUE,
            &unique_keys,
            true,
            |_, b| Ok(Some(b.to_vec())),
        );
        assert_eq!(counts_u.disk + counts_u.warm, 0);
        assert_eq!(
            res_u[0].as_ref().unwrap().as_deref(),
            Some(b"k0".as_slice())
        );
        assert!(matches!(
            &res_u[1],
            Err(StoreError::Custom(msg)) if msg.contains("omitted")
        ));
        assert_eq!(
            res_u[2].as_ref().unwrap().as_deref(),
            Some(b"k2".as_slice())
        );

        let (res_d, counts_d) = timed_multi_get_pinned_decoded(
            &MisbehavingView(Mode::OmitIndex1),
            STORAGE_FLATKEYVALUE,
            &dup_keys,
            true,
            |_, b| Ok(Some(b.to_vec())),
        );
        assert_eq!(counts_d.disk + counts_d.warm, 0);
        assert_eq!(
            res_d[0].as_ref().unwrap().as_deref(),
            Some(b"k0".as_slice())
        );
        assert!(matches!(
            &res_d[1],
            Err(StoreError::Custom(msg)) if msg.contains("omitted")
        ));
        assert_eq!(
            res_d[2].as_ref().unwrap().as_deref(),
            Some(b"k2".as_slice())
        );
        assert!(matches!(
            &res_d[3],
            Err(StoreError::Custom(msg)) if msg.contains("omitted")
        ));

        // 2. Duplicate callback index -> all slots return Err mentioning "duplicate" and ZERO counts.
        for keys in [unique_keys.as_slice(), dup_keys.as_slice()] {
            let (res, counts) = timed_multi_get_pinned_decoded(
                &MisbehavingView(Mode::DuplicateIndex0),
                STORAGE_FLATKEYVALUE,
                keys,
                true,
                |_, b| Ok(Some(b.to_vec())),
            );
            assert_eq!(counts.disk + counts.warm, 0);
            assert_eq!(res.len(), keys.len());
            assert!(res.iter().all(|r| matches!(
                r,
                Err(StoreError::Custom(msg)) if msg.contains("duplicate")
            )));
        }

        // 3. Out-of-bounds callback index -> all slots return Err mentioning "out-of-bounds" and ZERO counts.
        for keys in [unique_keys.as_slice(), dup_keys.as_slice()] {
            let (res, counts) = timed_multi_get_pinned_decoded(
                &MisbehavingView(Mode::OutOfBounds),
                STORAGE_FLATKEYVALUE,
                keys,
                true,
                |_, b| Ok(Some(b.to_vec())),
            );
            assert_eq!(counts.disk + counts.warm, 0);
            assert_eq!(res.len(), keys.len());
            assert!(res.iter().all(|r| matches!(
                r,
                Err(StoreError::Custom(msg)) if msg.contains("out-of-bounds")
            )));
        }

        // 4. Single-shard direct-write `sharded_flat_multi_get_into` rejects all three contract
        // violations identically (both unique and duplicate inputs).
        let fixed_keys: [[u8; 2]; 4] = [*b"k0", *b"k1", *b"k1", *b"k2"];
        for (mode, expected) in [
            (Mode::OmitIndex1, "omitted"),
            (Mode::DuplicateIndex0, "duplicate"),
            (Mode::OutOfBounds, "out-of-bounds"),
        ] {
            let view: Arc<dyn StorageReadView> = Arc::new(MisbehavingView(mode));
            for indices in [&[0usize, 1, 3][..], &[0usize, 1, 2, 3][..]] {
                let mut out: [Option<u8>; 4] = [None; 4];
                let err = sharded_flat_multi_get_into(
                    &view,
                    STORAGE_FLATKEYVALUE,
                    &fixed_keys,
                    indices,
                    &mut out,
                    true,
                    "test",
                    |b| Ok(b.first().copied()),
                )
                .unwrap_err();
                assert!(
                    matches!(&err, StoreError::Custom(msg) if msg.contains(expected)),
                    "expected {expected} error, got {err:?}"
                );
            }
        }

        // 5. Large shard (`70` distinct keys > 64) exercises `SeenSlots::Heap` for valid
        // delivery and for omitted, duplicate, and out-of-bounds callbacks at index >= 64.
        {
            #[derive(Clone, Copy)]
            enum HeapMode {
                Valid,
                OmitIndex(usize),
                DuplicateIndex(usize),
                OutOfBounds,
            }
            struct LargeShardView(HeapMode);
            impl StorageReadView for LargeShardView {
                fn get(
                    &self,
                    _table: &'static str,
                    _key: &[u8],
                ) -> Result<Option<Vec<u8>>, StoreError> {
                    Ok(None)
                }
                fn multi_get_pinned_with(
                    &self,
                    _table: &'static str,
                    keys: &[&[u8]],
                    f: &mut dyn FnMut(usize, crate::api::PinnedSliceResult<'_>),
                ) {
                    match self.0 {
                        HeapMode::Valid => {
                            for idx in (0..keys.len()).rev() {
                                f(idx, Ok(Some(keys[idx])));
                            }
                        }
                        HeapMode::OmitIndex(skip) => {
                            for idx in (0..keys.len()).rev() {
                                if idx != skip {
                                    f(idx, Ok(Some(keys[idx])));
                                }
                            }
                        }
                        HeapMode::DuplicateIndex(dup) => {
                            for idx in (0..keys.len()).rev() {
                                f(idx, Ok(Some(keys[idx])));
                            }
                            f(dup, Ok(Some(keys[dup])));
                        }
                        HeapMode::OutOfBounds => {
                            for idx in (0..keys.len()).rev() {
                                f(idx, Ok(Some(keys[idx])));
                            }
                            f(keys.len(), Ok(None));
                        }
                    }
                }
                fn prefix_iterator(
                    &self,
                    _table: &'static str,
                    _prefix: &[u8],
                ) -> Result<Box<dyn Iterator<Item = crate::api::PrefixResult> + '_>, StoreError>
                {
                    Ok(Box::new(std::iter::empty()))
                }
                fn first_key(&self, _table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
                    Ok(None)
                }
                fn last_key(&self, _table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
                    Ok(None)
                }
            }

            let heap_storage: Vec<[u8; 4]> = (0u32..70).map(|i| i.to_be_bytes()).collect();
            let heap_keys: Vec<&[u8]> = heap_storage.iter().map(|k| k.as_slice()).collect();

            let (ok_res, ok_counts) = timed_multi_get_pinned_decoded(
                &LargeShardView(HeapMode::Valid),
                ACCOUNT_CODES,
                &heap_keys,
                true,
                |_, b| Ok(Some(b.to_vec())),
            );
            assert_eq!(ok_counts.disk + ok_counts.warm, 70);
            assert_eq!(ok_res.len(), 70);
            for (idx, item) in ok_res.iter().enumerate() {
                assert_eq!(
                    item.as_ref().unwrap().as_deref(),
                    Some(heap_storage[idx].as_slice())
                );
            }

            let (omit_res, omit_counts) = timed_multi_get_pinned_decoded(
                &LargeShardView(HeapMode::OmitIndex(65)),
                ACCOUNT_CODES,
                &heap_keys,
                true,
                |_, b| Ok(Some(b.to_vec())),
            );
            assert_eq!(omit_counts.disk + omit_counts.warm, 0);
            assert!(matches!(
                &omit_res[65],
                Err(StoreError::Custom(msg)) if msg.contains("omitted")
            ));
            assert_eq!(
                omit_res[64].as_ref().unwrap().as_deref(),
                Some(heap_storage[64].as_slice())
            );
            assert_eq!(
                omit_res[69].as_ref().unwrap().as_deref(),
                Some(heap_storage[69].as_slice())
            );

            let (dup_res, dup_counts) = timed_multi_get_pinned_decoded(
                &LargeShardView(HeapMode::DuplicateIndex(65)),
                ACCOUNT_CODES,
                &heap_keys,
                true,
                |_, b| Ok(Some(b.to_vec())),
            );
            assert_eq!(dup_counts.disk + dup_counts.warm, 0);
            assert!(dup_res.iter().all(|r| matches!(
                r,
                Err(StoreError::Custom(msg)) if msg.contains("duplicate")
            )));

            let (oob_res, oob_counts) = timed_multi_get_pinned_decoded(
                &LargeShardView(HeapMode::OutOfBounds),
                ACCOUNT_CODES,
                &heap_keys,
                true,
                |_, b| Ok(Some(b.to_vec())),
            );
            assert_eq!(oob_counts.disk + oob_counts.warm, 0);
            assert!(oob_res.iter().all(|r| matches!(
                r,
                Err(StoreError::Custom(msg)) if msg.contains("out-of-bounds")
            )));
        }
    }

    /// Single-key pinned lookups (`get_code_metadata`, `get_canonical_block_hash_sync`,
    /// `load_canonical_block_hash`, `load_block_header_by_hash`) SHALL record backend read
    /// duration even when the backend returns an error.
    #[test]
    fn single_pinned_lookups_record_metrics_on_backend_error() {
        #[derive(Debug)]
        struct FailingBackend;
        impl StorageBackend for FailingBackend {
            fn clear_table(&self, _table: &'static str) -> Result<(), StoreError> {
                Err(StoreError::Custom("boom".to_string()))
            }
            fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
                Err(StoreError::Custom("boom".to_string()))
            }
            fn get_pinned_with(
                &self,
                _table: &'static str,
                _key: &[u8],
                _f: &mut dyn FnMut(&[u8]),
            ) -> Result<bool, StoreError> {
                Err(StoreError::Custom("boom".to_string()))
            }
            fn begin_write(
                &self,
            ) -> Result<Box<dyn crate::api::StorageWriteBatch + 'static>, StoreError> {
                Err(StoreError::Custom("boom".to_string()))
            }
            fn begin_locked(
                &self,
                _table_name: &'static str,
            ) -> Result<Box<dyn crate::api::StorageLockedView + 'static>, StoreError> {
                Err(StoreError::Custom("boom".to_string()))
            }
            fn create_checkpoint(&self, _path: &Path) -> Result<(), StoreError> {
                Err(StoreError::Custom("boom".to_string()))
            }
        }

        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.backend = Arc::new(FailingBackend);

        let scope = ethrex_common::utils::backend_read_metrics::Scope::enter();
        assert!(store.get_code_metadata(H256::repeat_byte(0x11)).is_err());
        assert!(store.get_canonical_block_hash_sync(42).is_err());
        assert!(store.load_canonical_block_hash(42).is_err());
        assert!(
            store
                .load_block_header_by_hash(H256::repeat_byte(0x22))
                .is_err()
        );
        let (_disk, total) = scope.take();
        assert_eq!(
            total, 4,
            "all 4 failing single-key lookups must record backend_read_metrics"
        );
    }

    #[test]
    fn trie_read_context_isolates_empty_tries_extends_empty_branch_and_tracks_commits() {
        use ethrex_common::constants::EMPTY_KECCAK_HASH;
        use ethrex_common::types::{AccountInfo, AccountUpdate, Block, BlockHeader};
        use ethrex_common::{Address, U256};

        let store = Store::new("", EngineType::InMemory).unwrap();
        let disk_addr = Address::from_low_u64_be(0x41);
        let disk_slot = H256::from_low_u64_be(0x07);
        let disk_hashed_addr = hash_address(&disk_addr);
        let disk_hashed_slot = hash_key(&disk_slot);

        // 1. Seed a non-empty state on disk and commit it all the way to disk.
        let mut init_trie = store.open_state_trie(EMPTY_TRIE_HASH).unwrap();
        let seed_batch = store
            .apply_account_updates_from_trie_batch(
                &mut init_trie,
                &[AccountUpdate {
                    address: disk_addr,
                    removed: false,
                    info: Some(AccountInfo {
                        code_hash: *EMPTY_KECCAK_HASH,
                        balance: U256::from(1234u64),
                        nonce: 3,
                    }),
                    code: None,
                    added_storage: [(disk_slot, U256::from(999u64))].into_iter().collect(),
                    removed_storage: false,
                }],
            )
            .unwrap();
        let disk_root = seed_batch.state_trie_hash;
        let header1 = BlockHeader {
            number: 1,
            state_root: disk_root,
            ..Default::default()
        };
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: seed_batch.state_updates,
                    storage_updates: seed_batch.storage_updates,
                    blocks: vec![Block::new(header1.clone(), Default::default())],
                    receipts: vec![],
                    code_updates: vec![],
                    commit_depth: Some(0),
                    wait_for_flush: true,
                },
                EMPTY_TRIE_HASH,
            )
            .unwrap();
        // Flush `disk_root` itself to disk via a follow-up batch whose parent is `disk_root`.
        let header2 = BlockHeader {
            number: 2,
            parent_hash: header1.hash(),
            state_root: disk_root,
            ..Default::default()
        };
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: vec![],
                    storage_updates: vec![],
                    blocks: vec![Block::new(header2, Default::default())],
                    receipts: vec![],
                    code_updates: vec![],
                    commit_depth: Some(0),
                    wait_for_flush: true,
                },
                disk_root,
            )
            .unwrap();

        // Populate `ACCOUNT_FLATKEYVALUE` and `STORAGE_FLATKEYVALUE` directly on disk and set
        // `last_written = [0xff]` so flat-KV reads cover every key.
        let acct_fkv_key: Vec<u8> = Nibbles::from_bytes(&disk_hashed_addr)
            .append_new(16)
            .into_vec();
        let mut slot_fkv_key = disk_hashed_addr.to_vec();
        slot_fkv_key.extend_from_slice(
            Nibbles::from_bytes(&disk_hashed_slot)
                .append_new(16)
                .as_ref(),
        );
        let disk_acct = store
            .open_direct_state_trie(disk_root)
            .unwrap()
            .get(&disk_hashed_addr)
            .unwrap()
            .expect("seeded account on disk");
        {
            let mut tx = store.backend.begin_write().unwrap();
            tx.put(ACCOUNT_FLATKEYVALUE, &acct_fkv_key, &disk_acct)
                .unwrap();
            tx.put(
                STORAGE_FLATKEYVALUE,
                &slot_fkv_key,
                &U256::from(999u64).encode_to_vec(),
            )
            .unwrap();
            tx.put(MISC_VALUES, b"last_written", &[0xff]).unwrap();
            tx.commit().unwrap();
        }
        *store.last_computed_flatkeyvalue.write().unwrap() = vec![0xff];
        // Verify the flat-KV rows genuinely exist on disk before testing isolation.
        {
            let rv = store.backend.begin_read().unwrap();
            assert!(
                rv.get(ACCOUNT_FLATKEYVALUE, &acct_fkv_key)
                    .unwrap()
                    .is_some()
            );
            assert!(
                rv.get(STORAGE_FLATKEYVALUE, &slot_fkv_key)
                    .unwrap()
                    .is_some()
            );
        }

        // 2. Empty state context on a populated disk hides BOTH account & storage flat-KV rows.
        let empty_ctx = store.open_trie_read_context(EMPTY_TRIE_HASH).unwrap();
        assert_eq!(
            empty_ctx
                .open_state_trie()
                .unwrap()
                .get(&disk_hashed_addr)
                .unwrap(),
            None
        );
        assert_eq!(
            empty_ctx
                .open_storage_trie(H256::from_slice(&disk_hashed_addr), EMPTY_TRIE_HASH)
                .unwrap()
                .get(&disk_hashed_slot)
                .unwrap(),
            None
        );

        // 3. Non-empty state context opening an EMPTY storage trie (`storage_root == EMPTY_TRIE_HASH`)
        // MUST NOT fall through to the surviving `STORAGE_FLATKEYVALUE` row on disk.
        let gen0 = store.trie_commit_generation();
        let disk_ctx = store.open_trie_read_context(disk_root).unwrap();
        assert!(disk_ctx.live_reads_consistent_since(gen0));
        assert!(!disk_ctx.live_reads_consistent_since(gen0 + 1));
        assert_eq!(
            disk_ctx
                .open_storage_trie(H256::from_slice(&disk_hashed_addr), EMPTY_TRIE_HASH)
                .unwrap()
                .get(&disk_hashed_slot)
                .unwrap(),
            None,
            "empty storage trie must never read surviving STORAGE_FLATKEYVALUE rows"
        );

        // 4. Branch starting from `EMPTY_TRIE_HASH` while disk holds `disk_root`:
        // build child `C1` (`parent = EMPTY_TRIE_HASH`) and grandchild `C2` (`parent = C1`),
        // verifying both open cleanly, read their own accounts, hide disk rows, and never trust
        // live disk flat-KV reads (`live_reads_consistent_since == false`).
        let branch_addr = Address::from_low_u64_be(0x42);
        let branch_hashed_addr = hash_address(&branch_addr);
        let mut empty_trie = empty_ctx.open_state_trie().unwrap();
        let c1_batch = store
            .apply_account_updates_from_trie_batch(
                &mut empty_trie,
                &[AccountUpdate {
                    address: branch_addr,
                    removed: false,
                    info: Some(AccountInfo {
                        code_hash: *EMPTY_KECCAK_HASH,
                        balance: U256::from(55u64),
                        nonce: 1,
                    }),
                    code: None,
                    added_storage: Default::default(),
                    removed_storage: false,
                }],
            )
            .unwrap();
        let c1_root = c1_batch.state_trie_hash;
        {
            let mut cache = store.trie_cache.write().unwrap();
            Arc::make_mut(&mut cache).put_batch(
                EMPTY_TRIE_HASH,
                c1_root,
                10,
                H256::repeat_byte(0x10),
                c1_batch.state_updates,
            );
        }
        let c1_gen = store.trie_commit_generation();
        let c1_ctx = store.open_trie_read_context(c1_root).unwrap();
        assert!(
            !c1_ctx.live_reads_consistent_since(c1_gen),
            "EMPTY_TRIE_HASH-rooted in-memory branch must not trust live disk flat-KV reads"
        );
        let mut c1_trie = c1_ctx.open_state_trie().unwrap();
        assert!(c1_trie.get(&branch_hashed_addr).unwrap().is_some());
        assert_eq!(
            c1_trie.get(&disk_hashed_addr).unwrap(),
            None,
            "EMPTY_TRIE_HASH-rooted child must never leak unrelated disk accounts"
        );
        // Also verify `unshared_state_view` (`PinnedReadBinding::EmptyRooted`) and its derived
        // `StateView::trie_read_context()` both bind cleanly and hide unrelated disk rows.
        let c1_view = store
            .unshared_state_view(c1_root)
            .unwrap()
            .expect("EMPTY_TRIE_HASH-rooted branch must pin even with unrelated disk state");
        assert_eq!(
            c1_view
                .account_state(branch_addr)
                .unwrap()
                .map(|a| a.balance),
            Some(U256::from(55u64))
        );
        assert_eq!(
            c1_view.account_state(disk_addr).unwrap(),
            None,
            "EmptyRooted StateView must never leak unrelated disk accounts"
        );
        assert_eq!(
            c1_view.storage_at(disk_addr, disk_slot).unwrap(),
            None,
            "EmptyRooted StateView must never leak unrelated disk storage"
        );
        let c1_view_ctx = c1_view.trie_read_context();
        assert!(
            !c1_view_ctx.live_reads_consistent_since(c1_gen),
            "EmptyRooted StateView::trie_read_context must not trust live disk flat-KV reads"
        );
        let c1_view_trie = c1_view_ctx.open_state_trie().unwrap();
        assert!(c1_view_trie.get(&branch_hashed_addr).unwrap().is_some());
        assert_eq!(c1_view_trie.get(&disk_hashed_addr).unwrap(), None);
        let c2_batch = store
            .apply_account_updates_from_trie_batch(
                &mut c1_trie,
                &[AccountUpdate {
                    address: branch_addr,
                    removed: false,
                    info: Some(AccountInfo {
                        code_hash: *EMPTY_KECCAK_HASH,
                        balance: U256::from(77u64),
                        nonce: 2,
                    }),
                    code: None,
                    added_storage: Default::default(),
                    removed_storage: false,
                }],
            )
            .unwrap();
        assert_ne!(c2_batch.state_trie_hash, c1_root);

        // 5. Commit generation invalidation: starting or finishing a commit invalidates
        // `live_reads_consistent_since(gen0)` on `disk_ctx`.
        {
            let _in_progress = store.trie_commits.begin(disk_root);
            assert!(
                !disk_ctx.live_reads_consistent_since(gen0),
                "in-progress commit must invalidate live_reads_consistent_since"
            );
        }
        assert!(
            !disk_ctx.live_reads_consistent_since(gen0),
            "completed commit must invalidate live_reads_consistent_since"
        );
    }
}

#[cfg(test)]
mod canonical_cache_tests {
    use super::*;

    /// Headers `from..=to` on top of `parent_hash`, made distinct from another chain's at
    /// the same heights by `salt`.
    fn chain(parent_hash: H256, from: BlockNumber, to: BlockNumber, salt: u8) -> Vec<BlockHeader> {
        let mut parent_hash = parent_hash;
        (from..=to)
            .map(|number| {
                let header = BlockHeader {
                    number,
                    parent_hash,
                    extra_data: Bytes::from(vec![salt]),
                    ..Default::default()
                };
                parent_hash = header.hash();
                header
            })
            .collect()
    }

    fn numbered(headers: &[BlockHeader]) -> Vec<(BlockNumber, BlockHash)> {
        headers
            .iter()
            .map(|header| (header.number, header.hash()))
            .collect()
    }

    /// A store whose canonical chain is `headers`, made so by one forkchoice update.
    async fn store_with_chain(headers: &[BlockHeader]) -> Store {
        let store = Store::new("", EngineType::InMemory).unwrap();
        store.add_block_headers(headers.to_vec()).await.unwrap();
        let head = headers.last().unwrap();
        store
            .forkchoice_update(numbered(headers), head.number, head.hash(), None, None)
            .await
            .unwrap();
        store
    }

    fn table_hash(store: &Store, number: BlockNumber) -> Option<BlockHash> {
        store
            .backend
            .begin_read()
            .unwrap()
            .get(CANONICAL_BLOCK_HASHES, &number.to_le_bytes())
            .unwrap()
            .map(|bytes| H256::decode(&bytes).unwrap())
    }

    fn delete_from_table(store: &Store, number: BlockNumber) {
        let mut txn = store.backend.begin_write().unwrap();
        txn.delete(CANONICAL_BLOCK_HASHES, &number.to_le_bytes())
            .unwrap();
        txn.commit().unwrap();
    }

    fn put_in_table(store: &Store, number: BlockNumber, hash: BlockHash) {
        let mut txn = store.backend.begin_write().unwrap();
        txn.put(
            CANONICAL_BLOCK_HASHES,
            &number.to_le_bytes(),
            &hash.encode_to_vec(),
        )
        .unwrap();
        txn.commit().unwrap();
    }

    fn stored_latest_number(store: &Store) -> Option<BlockNumber> {
        store
            .backend
            .begin_read()
            .unwrap()
            .get(
                CHAIN_DATA,
                &chain_data_key(ChainDataIndex::LatestBlockNumber),
            )
            .unwrap()
            .map(|bytes| decode_block_number(bytes).unwrap())
    }

    /// The heights a forkchoice update writes SHALL be answered from memory afterwards,
    /// without reading the canonical table.
    #[tokio::test]
    async fn heights_written_by_a_forkchoice_update_are_answered_from_memory() {
        let headers = chain(H256::zero(), 1, 6, 0xa);
        let store = store_with_chain(&headers).await;
        for header in &headers[..5] {
            delete_from_table(&store, header.number);
            assert_eq!(
                store.get_canonical_block_hash_sync(header.number).unwrap(),
                Some(header.hash())
            );
            assert_eq!(
                store.get_canonical_block_hash(header.number).await.unwrap(),
                Some(header.hash())
            );
        }
    }

    /// A height older than the last ones kept SHALL be read from the canonical table but
    /// not kept, so that it does not take the slot of a recent height; a recent one SHALL be
    /// kept.
    #[tokio::test]
    async fn an_old_height_read_is_not_kept() {
        let store = store_with_chain(&chain(H256::zero(), 1, 3, 0xa)).await;
        let head = BlockHeader {
            number: 10_000,
            parent_hash: H256::repeat_byte(0x10),
            ..Default::default()
        };
        store.add_block_headers(vec![head.clone()]).await.unwrap();
        store
            .forkchoice_update(vec![(10_000, head.hash())], 10_000, head.hash(), None, None)
            .await
            .unwrap();
        let (old, recent) = (H256::repeat_byte(0x01), H256::repeat_byte(0x02));
        let old_number = 10_000 - CANONICAL_HASH_SLOTS as u64;
        put_in_table(&store, old_number, old);
        put_in_table(&store, old_number + 1, recent);
        assert_eq!(
            store.get_canonical_block_hash_sync(old_number).unwrap(),
            Some(old)
        );
        assert_eq!(
            store.get_canonical_block_hash(old_number).await.unwrap(),
            Some(old)
        );
        assert_eq!(store.canonical.get(old_number), None);
        assert_eq!(
            store.get_canonical_block_hash_sync(old_number + 1).unwrap(),
            Some(recent)
        );
        assert_eq!(store.canonical.get(old_number + 1), Some(recent));
    }

    /// A header run read for a reader that knows some of its blocks SHALL hand those blocks'
    /// canonical hashes to it and read no header for them, read the others as the plain run
    /// does, and keep no canonical hash it read from the table.
    #[tokio::test]
    async fn a_header_run_skips_the_blocks_its_reader_knows() {
        let headers = chain(H256::zero(), 1, 8, 0xa);
        let store = store_with_chain(&headers).await;
        // Heights 2 and 3 only in the table, as an old height is.
        for number in [2, 3] {
            store.canonical.invalidate([number]);
            assert_eq!(store.canonical.get(number), None);
        }
        let mut known = Vec::new();
        let mut read = Vec::new();
        let (kept, missing) = store
            .get_block_headers_sync_skipping(
                1,
                8,
                |number, hash| {
                    known.push((number, hash));
                    number % 2 == 0
                },
                |header| {
                    read.push(header.number);
                    true
                },
            )
            .unwrap();
        assert_eq!(missing, None);
        assert_eq!(known, numbered(&headers));
        assert_eq!(read, vec![1, 3, 5, 7]);
        assert_eq!(
            kept,
            [0, 2, 4, 6]
                .iter()
                .map(|&index| headers[index].clone())
                .collect::<Vec<_>>()
        );
        for number in [2, 3] {
            assert_eq!(store.canonical.get(number), None);
        }
        // Stops at the first height without a canonical hash, known or not.
        delete_from_table(&store, 3);
        store.canonical.invalidate([3]);
        let (kept, missing) = store
            .get_block_headers_sync_skipping(1, 8, |_, _| true, |_| true)
            .unwrap();
        assert_eq!((kept, missing), (vec![], Some(3)));
    }

    /// A height not kept SHALL be read from the canonical table and kept.
    #[tokio::test]
    async fn a_missed_height_is_read_and_kept() {
        let headers = chain(H256::zero(), 1, 3, 0xa);
        let store = store_with_chain(&headers).await;
        let far = H256::repeat_byte(0xfa);
        put_in_table(&store, 10_000, far);
        assert_eq!(store.canonical.get(10_000), None);
        assert_eq!(
            store.get_canonical_block_hash_sync(10_000).unwrap(),
            Some(far)
        );
        assert_eq!(store.canonical.get(10_000), Some(far));

        let async_far = H256::repeat_byte(0xfb);
        put_in_table(&store, 20_000, async_far);
        assert_eq!(
            store.get_canonical_block_hash(20_000).await.unwrap(),
            Some(async_far)
        );
        assert_eq!(store.canonical.get(20_000), Some(async_far));
        assert_eq!(store.get_canonical_block_hash_sync(30_000).unwrap(), None);
    }

    /// A reorg SHALL replace the hashes of the heights it moves to another chain, and a
    /// forkchoice update to a lower head SHALL forget the heights above it, in memory as in
    /// the canonical table.
    #[tokio::test]
    async fn a_reorg_replaces_heights_and_a_lower_head_forgets_those_above() {
        let first = chain(H256::zero(), 1, 6, 0xa);
        let store = store_with_chain(&first).await;
        let second = chain(first[1].hash(), 3, 4, 0xb);
        store.add_block_headers(second.clone()).await.unwrap();
        let head = second.last().unwrap();
        store
            .forkchoice_update(numbered(&second), head.number, head.hash(), None, None)
            .await
            .unwrap();

        for header in &first[..2] {
            assert_eq!(
                store.get_canonical_block_hash_sync(header.number).unwrap(),
                Some(header.hash())
            );
        }
        for header in &second {
            assert_eq!(
                store.get_canonical_block_hash_sync(header.number).unwrap(),
                Some(header.hash())
            );
            assert_eq!(table_hash(&store, header.number), Some(header.hash()));
        }
        for number in 5..=6 {
            assert_eq!(store.canonical.get(number), None);
            assert_eq!(store.get_canonical_block_hash_sync(number).unwrap(), None);
            assert_eq!(table_hash(&store, number), None);
        }

        // Back to a canonical block below the head: the heights above it are forgotten.
        store
            .forkchoice_update(vec![], 2, first[1].hash(), None, None)
            .await
            .unwrap();
        for number in 3..=4 {
            assert_eq!(store.canonical.get(number), None);
            assert_eq!(store.get_canonical_block_hash_sync(number).unwrap(), None);
        }
        assert_eq!(
            store.get_canonical_block_hash_sync(1).unwrap(),
            Some(first[0].hash())
        );
    }

    /// Removing a block SHALL forget its height and its header.
    #[tokio::test]
    async fn removing_a_block_forgets_its_height() {
        let headers = chain(H256::zero(), 1, 4, 0xa);
        let store = store_with_chain(&headers).await;
        assert_eq!(store.canonical.get(2), Some(headers[1].hash()));
        let hash = headers[1].hash();
        assert!(store.get_block_header_by_hash(hash).unwrap().is_some());
        assert!(store.recent_headers.get_by_hash(&hash).is_some());
        store.remove_block(2).await.unwrap();
        assert_eq!(store.canonical.get(2), None);
        assert_eq!(store.get_canonical_block_hash_sync(2).unwrap(), None);
        assert!(store.recent_headers.get(2, &hash).is_none());
        assert_eq!(store.get_block_header_by_hash(hash).unwrap(), None);
    }

    fn delete_header(store: &Store, hash: BlockHash) {
        let mut txn = store.backend.begin_write().unwrap();
        txn.delete(HEADERS, &hash.encode_to_vec()).unwrap();
        txn.commit().unwrap();
    }

    /// A header read from the database SHALL be kept in memory when its height is among
    /// the recent ones, and SHALL NOT be when it is older, so that reads of old blocks do
    /// not take the slots of recent ones.
    #[tokio::test]
    async fn a_header_read_from_the_database_is_kept_only_if_recent() {
        let headers = chain(H256::zero(), 1, RECENT_HEADER_SLOTS as u64 + 100, 0xa);
        let store = store_with_chain(&headers).await;
        let old = &headers[49];
        let recent = &headers[headers.len() - 10];
        for header in [old, recent] {
            assert_eq!(
                store
                    .get_block_header_by_hash(header.hash())
                    .unwrap()
                    .as_ref(),
                Some(header)
            );
            delete_header(&store, header.hash());
        }
        assert_eq!(
            store
                .get_block_header_by_hash(recent.hash())
                .unwrap()
                .as_ref(),
            Some(recent)
        );
        assert_eq!(store.get_block_header_by_hash(old.hash()).unwrap(), None);
    }

    /// The blocks a flush writes SHALL have their headers kept in memory, so the block the
    /// forkchoice's commit threshold names, flushed that many blocks earlier, is read
    /// without the database.
    #[tokio::test]
    async fn the_commit_threshold_block_is_read_from_memory_after_its_flush() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let store = Store::from_backend(
            backend,
            dir.path().to_path_buf(),
            DB_COMMIT_THRESHOLD,
            DEFAULT_PERSIST_CHANNEL_CAPACITY,
        )
        .unwrap();
        let head_number = DB_COMMIT_THRESHOLD as u64 + 72;
        let mut parent_hash = H256::zero();
        let blocks: Vec<Block> = (1..=head_number)
            .map(|number| {
                let header = BlockHeader {
                    number,
                    parent_hash,
                    state_root: H256::from_low_u64_be(number),
                    ..Default::default()
                };
                parent_hash = header.hash();
                Block::new(header, Default::default())
            })
            .collect();
        for block in &blocks {
            store
                .block_data_buffer
                .write()
                .unwrap()
                .insert(block.clone(), vec![], vec![]);
            store.flush_block_data_for_test().unwrap();
        }
        // Gone from the database: the update below and the reads after it find the
        // headers in memory or not at all.
        for block in &blocks {
            delete_header(&store, block.hash());
        }
        let canonical: Vec<_> = blocks
            .iter()
            .map(|block| (block.header.number, block.hash()))
            .collect();
        let head = blocks.last().unwrap();
        store
            .forkchoice_update(canonical, head_number, head.hash(), None, None)
            .await
            .unwrap();
        let target = head_number - DB_COMMIT_THRESHOLD as u64;
        assert_eq!(
            store.compute_safe_commit_root(head_number).unwrap(),
            Some(H256::from_low_u64_be(target))
        );
    }

    /// A key of a table and its value.
    type TableEntry = (Box<[u8]>, Box<[u8]>);

    /// Every key and value of `table`.
    fn table_entries(store: &Store, table: &'static str) -> Vec<TableEntry> {
        let read = store.backend.begin_read().unwrap();
        read.prefix_iterator(table, &[])
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// A forkchoice update that takes the stored latest and finalized numbers from memory
    /// SHALL write exactly what one reading them from the database writes: the canonical
    /// table, the chain data and the pruned journal SHALL match after every update of a
    /// sequence that extends the chain, advances finality, keeps it, reorgs to a sibling
    /// chain and truncates to a lower head.
    #[tokio::test]
    async fn forkchoice_writes_match_whether_its_numbers_are_kept_or_read() {
        let main = chain(H256::zero(), 1, 10, 0xa);
        let side = chain(main[3].hash(), 5, 8, 0xb);
        let (kept, read) = (
            Store::new("", EngineType::InMemory).unwrap(),
            Store::new("", EngineType::InMemory).unwrap(),
        );
        for store in [&kept, &read] {
            store.add_block_headers(main.clone()).await.unwrap();
            store.add_block_headers(side.clone()).await.unwrap();
            let mut txn = store.backend.begin_write().unwrap();
            for number in 1..=10u64 {
                txn.put(STATE_HISTORY, &number.to_be_bytes(), &[number as u8])
                    .unwrap();
            }
            txn.commit().unwrap();
        }
        let head =
            |headers: &[BlockHeader], index: usize| (headers[index].number, headers[index].hash());
        // The blocks made canonical, the head, and the safe and finalized numbers.
        type Update = (
            Vec<(BlockNumber, BlockHash)>,
            (BlockNumber, BlockHash),
            Option<BlockNumber>,
            Option<BlockNumber>,
        );
        let updates: Vec<Update> = vec![
            (numbered(&main[..6]), head(&main, 5), Some(3), Some(2)),
            (numbered(&main[6..]), head(&main, 9), Some(5), Some(4)),
            (vec![], head(&main, 9), Some(6), Some(4)),
            (vec![], head(&main, 9), Some(6), Some(4)),
            (numbered(&side[..3]), head(&side, 2), Some(4), Some(4)),
            (vec![], head(&main, 2), None, None),
            (numbered(&main[3..]), head(&main, 9), Some(8), Some(6)),
            (vec![], head(&main, 9), Some(9), Some(3)),
        ];
        for (blocks, (number, hash), safe, finalized) in updates {
            read.canonical.forget_forkchoice();
            for store in [&kept, &read] {
                store
                    .forkchoice_update(blocks.clone(), number, hash, safe, finalized)
                    .await
                    .unwrap();
            }
            for table in [CANONICAL_BLOCK_HASHES, CHAIN_DATA, STATE_HISTORY] {
                assert_eq!(
                    table_entries(&kept, table),
                    table_entries(&read, table),
                    "{table} after the update to {number}"
                );
            }
        }
        assert_eq!(kept.canonical.committed_head_number(), Some(10));
        assert!(table_entries(&kept, STATE_HISTORY).len() < 10);
    }

    /// A forkchoice update repeating the last one this store committed SHALL write
    /// nothing and still signal the sync status; one that changes the safe or finalized
    /// block, or follows another write to the canonical table, SHALL write.
    #[tokio::test]
    async fn a_repeated_forkchoice_update_writes_nothing() {
        let headers = chain(H256::zero(), 1, 4, 0xa);
        let store = Store::new("", EngineType::InMemory).unwrap();
        store.add_block_headers(headers.clone()).await.unwrap();
        let head = headers.last().unwrap();
        let (number, hash) = (head.number, head.hash());
        store
            .forkchoice_update(numbered(&headers), number, hash, Some(3), Some(2))
            .await
            .unwrap();
        assert_eq!(stored_latest_number(&store), Some(number));

        // Marks the stored latest number so a write would show.
        let mut changes = store.sync_status_changes();
        changes.mark_unchanged();
        {
            let mut txn = store.backend.begin_write().unwrap();
            txn.put(
                CHAIN_DATA,
                &chain_data_key(ChainDataIndex::LatestBlockNumber),
                &999u64.to_le_bytes(),
            )
            .unwrap();
            txn.commit().unwrap();
        }
        for (safe, finalized) in [(Some(3), Some(2)), (None, None), (Some(3), None)] {
            store
                .forkchoice_update(vec![], number, hash, safe, finalized)
                .await
                .unwrap();
            assert_eq!(stored_latest_number(&store), Some(999));
            assert!(changes.has_changed().unwrap());
            changes.mark_unchanged();
        }

        // A new safe block is written.
        store
            .forkchoice_update(vec![], number, hash, Some(4), Some(2))
            .await
            .unwrap();
        assert_eq!(stored_latest_number(&store), Some(number));
        assert_eq!(store.get_safe_block_number().await.unwrap(), Some(4));

        // After another write to the canonical table, the same update writes again.
        {
            let mut txn = store.backend.begin_write().unwrap();
            txn.put(
                CHAIN_DATA,
                &chain_data_key(ChainDataIndex::LatestBlockNumber),
                &999u64.to_le_bytes(),
            )
            .unwrap();
            txn.commit().unwrap();
        }
        store.remove_block(1).await.unwrap();
        store
            .forkchoice_update(vec![], number, hash, Some(4), Some(2))
            .await
            .unwrap();
        assert_eq!(stored_latest_number(&store), Some(number));
    }

    /// The safe and finalized numbers SHALL be read once and then follow the forkchoice
    /// updates, a `None` leaving a number as it was.
    #[tokio::test]
    async fn safe_and_finalized_numbers_follow_the_forkchoice_updates() {
        let headers = chain(H256::zero(), 1, 4, 0xa);
        let store = Store::new("", EngineType::InMemory).unwrap();
        store.add_block_headers(headers.clone()).await.unwrap();
        assert_eq!(store.get_safe_block_number().await.unwrap(), None);
        assert_eq!(store.get_finalized_block_number().await.unwrap(), None);

        let head = headers.last().unwrap();
        store
            .forkchoice_update(
                numbered(&headers),
                head.number,
                head.hash(),
                Some(3),
                Some(1),
            )
            .await
            .unwrap();
        assert_eq!(store.get_safe_block_number().await.unwrap(), Some(3));
        assert_eq!(store.get_finalized_block_number().await.unwrap(), Some(1));

        store
            .forkchoice_update(vec![], head.number, head.hash(), None, Some(2))
            .await
            .unwrap();
        assert_eq!(store.get_safe_block_number().await.unwrap(), Some(3));
        assert_eq!(store.get_finalized_block_number().await.unwrap(), Some(2));
        assert_eq!(
            store
                .read_chain_data_block_number(ChainDataIndex::FinalizedBlockNumber)
                .await
                .unwrap(),
            Some(2)
        );
    }
}
