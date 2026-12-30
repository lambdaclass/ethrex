#![forbid(unsafe_code)]

//! Out-of-process execution streaming hub (**Ethrex Streams** — Stage 1).
//!
//! Architecture & safety invariants:
//! - **Zero allocation/lock overhead when disabled:** [`crate::Blockchain`] holds
//!   `OnceLock<Arc<StreamHub>>`. When `--stream.enabled` is false (default), no [`StreamHub`] is
//!   installed and execution / fork-choice paths execute a single `OnceLock::get()` branch with
//!   zero allocations, clones, locks, or witness/BAL behavior changes.
//! - **Decoupled, cancellation-safe, non-blocking publisher:** Confirmed canonical transitions are
//!   enqueued from inside `Store`'s cancellation-safe blocking commit callback (while `fcu_guard`
//!   is still held) via a single O(1) non-blocking `try_send` into a bounded ingestion queue —
//!   never reading `Store` or contending on the subscriber mutex on the FCU thread. A dedicated
//!   ordered dispatcher offloads resolution to `spawn_blocking`, validates continuity fail-closed,
//!   and fans out to subscribers via bounded `try_send` channels with atomic pre-send byte
//!   reservation.
//! - **Fail-closed continuity & bounded memory:** Staging cache, canonical cache, replay ring,
//!   ingestion queue, and per-subscriber queues enforce strict block-count and conservative
//!   byte budgets (including `HashMap` capacity retention). Any missing storage data, external
//!   canonical mutation (e.g. full/snap sync), indeterminate commit, ingestion overflow, or
//!   oversized transition invalidates replay continuity and evicts live subscribers with `lagged`
//!   rather than emitting incomplete or inconsistent events.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ethrex_common::types::{AccountUpdate, Block, BlockHash, BlockNumber, Receipt};
use ethrex_common::{Address, H256};
use ethrex_storage::Store;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// Default number of recent canonical blocks kept in the in-memory replay ring buffer.
pub const DEFAULT_STREAM_BUFFER_BLOCKS: usize = 256;
/// Hard upper bound for `--stream.buffer-blocks` / `[stream].buffer_blocks`.
pub const MAX_STREAM_BUFFER_BLOCKS: usize = 4096;
/// Default maximum concurrent stream subscribers.
pub const DEFAULT_STREAM_MAX_SUBSCRIBERS: usize = 64;
/// Hard upper bound for `--stream.max-subscribers` / `[stream].max_subscribers`.
pub const MAX_STREAM_MAX_SUBSCRIBERS: usize = 1024;
/// Default per-subscriber bounded live event queue depth before lag eviction.
pub const DEFAULT_STREAM_SUBSCRIBER_QUEUE: usize = 64;
/// Hard upper bound on per-subscriber bounded live event queue depth (guards `mpsc::channel`).
pub const MAX_STREAM_SUBSCRIBER_QUEUE: usize = 1024;
/// Default cap on pre-FCU staged blocks retained in memory.
pub const DEFAULT_STREAM_MAX_STAGED_BLOCKS: usize = 128;
/// Default memory ceiling (conservative estimated heap bytes) for the replay ring and single
/// event fan-out budget (`256 MiB`).
pub const DEFAULT_STREAM_MAX_BUFFER_BYTES: usize = 256 * 1024 * 1024;
/// Default memory ceiling for the pre-FCU staged block cache (`128 MiB`).
pub const DEFAULT_STREAM_MAX_STAGED_BYTES: usize = 128 * 1024 * 1024;
/// Default per-subscriber queued-byte ceiling before lag eviction (`64 MiB`).
pub const DEFAULT_STREAM_MAX_SUBSCRIBER_QUEUED_BYTES: usize = 64 * 1024 * 1024;
/// Bounded ingestion queue capacity between FCU commit callbacks and the stream dispatcher.
pub const DEFAULT_STREAM_INGEST_QUEUE_CAPACITY: usize = 512;

/// Configuration for [`StreamHub`].
#[derive(Debug, Clone)]
pub struct StreamHubConfig {
    /// Maximum number of canonical blocks retained in the in-memory replay ring buffer AND
    /// maximum blocks allowed in a single emitted transition.
    pub buffer_blocks: usize,
    /// Maximum number of simultaneous live subscribers accepted by the hub.
    pub max_subscribers: usize,
    /// Per-subscriber bounded channel capacity (in events) before lag eviction.
    pub subscriber_queue_capacity: usize,
    /// Upper bound on pre-FCU staged blocks retained in memory.
    pub max_staged_blocks: usize,
    /// Upper bound on conservative estimated heap memory retained by the replay ring AND maximum
    /// single-event size allowed for live fan-out.
    pub max_buffer_bytes: usize,
    /// Upper bound on conservative estimated heap memory retained by pre-FCU staged blocks.
    pub max_staged_bytes: usize,
    /// Upper bound on conservative estimated heap memory queued for any single subscriber.
    pub max_subscriber_queued_bytes: usize,
    /// Bounded ingestion queue depth between FCU commit callbacks and the background dispatcher.
    pub ingest_queue_capacity: usize,
}

impl Default for StreamHubConfig {
    fn default() -> Self {
        Self {
            buffer_blocks: DEFAULT_STREAM_BUFFER_BLOCKS,
            max_subscribers: DEFAULT_STREAM_MAX_SUBSCRIBERS,
            subscriber_queue_capacity: DEFAULT_STREAM_SUBSCRIBER_QUEUE,
            max_staged_blocks: DEFAULT_STREAM_MAX_STAGED_BLOCKS,
            max_buffer_bytes: DEFAULT_STREAM_MAX_BUFFER_BYTES,
            max_staged_bytes: DEFAULT_STREAM_MAX_STAGED_BYTES,
            max_subscriber_queued_bytes: DEFAULT_STREAM_MAX_SUBSCRIBER_QUEUED_BYTES,
            ingest_queue_capacity: DEFAULT_STREAM_INGEST_QUEUE_CAPACITY,
        }
    }
}

/// Complete execution payload for one block emitted on an Ethrex Stream.
#[derive(Debug, Clone)]
pub struct StreamBlockData {
    pub number: BlockNumber,
    pub hash: BlockHash,
    pub parent_hash: BlockHash,
    pub state_root: H256,
    pub receipts_root: H256,
    pub timestamp: u64,
    pub gas_limit: u64,
    pub gas_used: u64,
    pub base_fee_per_gas: Option<u64>,
    pub coinbase: Address,
    pub transaction_hashes: Vec<H256>,
    pub receipts: Vec<Receipt>,
    /// Exact post-execution [`AccountUpdate`] state diffs when the block was executed locally with
    /// Streams enabled (`Some(...)`), or `None` when reconstructed via cold `Store` fallback
    /// (for example, reverting an older pre-restart canonical block).
    pub account_updates: Option<Vec<AccountUpdate>>,
    /// Conservative estimated heap footprint used to enforce byte caps.
    pub estimated_bytes: usize,
}

impl StreamBlockData {
    /// Construct [`StreamBlockData`] directly from an executed block and its execution outputs.
    /// Returns `None` if `receipts.len() != block.body.transactions.len()`, preserving the exact
    /// 1:1 transaction-to-receipt cardinality invariant enforced by [`Self::from_store_fallback`].
    pub fn from_executed(
        block: &Block,
        receipts: Vec<Receipt>,
        account_updates: Option<Vec<AccountUpdate>>,
    ) -> Option<Self> {
        if receipts.len() != block.body.transactions.len() {
            return None;
        }
        let hash = block.hash();
        let transaction_hashes: Vec<H256> = block
            .body
            .transactions
            .iter()
            .map(|tx| tx.hash(&ethrex_crypto::NativeCrypto))
            .collect();
        let estimated_bytes =
            estimate_block_bytes(&transaction_hashes, &receipts, account_updates.as_ref());
        Some(Self {
            number: block.header.number,
            hash,
            parent_hash: block.header.parent_hash,
            state_root: block.header.state_root,
            receipts_root: block.header.receipts_root,
            timestamp: block.header.timestamp,
            gas_limit: block.header.gas_limit,
            gas_used: block.header.gas_used,
            base_fee_per_gas: block.header.base_fee_per_gas,
            coinbase: block.header.coinbase,
            transaction_hashes,
            receipts,
            account_updates,
            estimated_bytes,
        })
    }

    /// Reconstruct [`StreamBlockData`] strictly from `Store` when a block was not present in the
    /// staged or canonical in-memory caches. Returns `None` if ANY required component (header,
    /// body, or complete receipt set matching body transaction count) is missing or fails to read.
    pub fn from_store_fallback(
        store: &Store,
        block_hash: BlockHash,
        account_updates: Option<Vec<AccountUpdate>>,
    ) -> Option<Self> {
        let header = store.get_block_header_by_hash(block_hash).ok().flatten()?;
        let body = store
            .get_block_body_by_hash_sync(block_hash)
            .ok()
            .flatten()?;
        let receipts = store.get_receipts_for_block_sync(&block_hash).ok()?;
        if receipts.len() != body.transactions.len() {
            return None;
        }
        let transaction_hashes: Vec<H256> = body
            .transactions
            .iter()
            .map(|tx| tx.hash(&ethrex_crypto::NativeCrypto))
            .collect();
        let estimated_bytes =
            estimate_block_bytes(&transaction_hashes, &receipts, account_updates.as_ref());
        Some(Self {
            number: header.number,
            hash: block_hash,
            parent_hash: header.parent_hash,
            state_root: header.state_root,
            receipts_root: header.receipts_root,
            timestamp: header.timestamp,
            gas_limit: header.gas_limit,
            gas_used: header.gas_used,
            base_fee_per_gas: header.base_fee_per_gas,
            coinbase: header.coinbase,
            transaction_hashes,
            receipts,
            account_updates,
            estimated_bytes,
        })
    }
}

/// Canonical chain event emitted in strict monotonic `seq` order.
#[derive(Debug, Clone)]
pub enum StreamEvent {
    /// One or more blocks were appended directly to the canonical chain (ascending block order).
    ChainCommitted {
        seq: u64,
        blocks: Vec<Arc<StreamBlockData>>,
    },
    /// Canonical chain reorged around `(common_ancestor_number, common_ancestor_hash)`:
    /// - `reverted`: blocks removed from canonical chain, **descending** (`[old_tip ..= ancestor+1]`).
    /// - `committed`: blocks appended to canonical chain, **ascending** (`[ancestor+1 ..= new_tip]`).
    ChainReorged {
        seq: u64,
        common_ancestor_number: BlockNumber,
        common_ancestor_hash: BlockHash,
        reverted: Vec<Arc<StreamBlockData>>,
        committed: Vec<Arc<StreamBlockData>>,
    },
}

impl StreamEvent {
    pub fn seq(&self) -> u64 {
        match self {
            Self::ChainCommitted { seq, .. } | Self::ChainReorged { seq, .. } => *seq,
        }
    }

    /// Number of block payloads retained in this event (sum of reverted + committed for reorgs).
    pub fn block_count(&self) -> usize {
        match self {
            Self::ChainCommitted { blocks, .. } => blocks.len(),
            Self::ChainReorged {
                reverted,
                committed,
                ..
            } => reverted.len().saturating_add(committed.len()),
        }
    }

    pub fn estimated_bytes(&self) -> usize {
        match self {
            Self::ChainCommitted { blocks, .. } => blocks
                .capacity()
                .saturating_mul(std::mem::size_of::<Arc<StreamBlockData>>())
                .saturating_add(
                    blocks
                        .iter()
                        .fold(0usize, |acc, b| acc.saturating_add(b.estimated_bytes)),
                ),
            Self::ChainReorged {
                reverted,
                committed,
                ..
            } => reverted
                .capacity()
                .saturating_add(committed.capacity())
                .saturating_mul(std::mem::size_of::<Arc<StreamBlockData>>())
                .saturating_add(
                    reverted
                        .iter()
                        .chain(committed.iter())
                        .fold(0usize, |acc, b| acc.saturating_add(b.estimated_bytes)),
                ),
        }
    }

    /// Resulting canonical tip `(number, hash)` after this event, if known from the event payload.
    pub fn resulting_head(&self) -> Option<(BlockNumber, BlockHash)> {
        match self {
            Self::ChainCommitted { blocks, .. } => blocks.last().map(|b| (b.number, b.hash)),
            Self::ChainReorged {
                common_ancestor_number,
                common_ancestor_hash,
                committed,
                ..
            } => committed
                .last()
                .map(|b| (b.number, b.hash))
                .or(Some((*common_ancestor_number, *common_ancestor_hash))),
        }
    }

    /// Resulting canonical head height after applying this event.
    pub fn resulting_head_number(&self) -> Option<BlockNumber> {
        self.resulting_head().map(|(n, _)| n)
    }

    /// Earliest block height that can be coherently replayed starting at this event.
    pub fn earliest_replay_block(&self) -> Option<BlockNumber> {
        match self {
            Self::ChainCommitted { blocks, .. } => blocks.first().map(|b| b.number),
            Self::ChainReorged {
                common_ancestor_number,
                reverted,
                committed,
                ..
            } => {
                if reverted.is_empty() && committed.is_empty() {
                    None
                } else {
                    Some(common_ancestor_number.saturating_add(1))
                }
            }
        }
    }

    /// Returns whether this event reaches or reverts height `from_block`.
    fn reaches_block(&self, from_block: BlockNumber) -> bool {
        match self {
            Self::ChainCommitted { blocks, .. } => {
                blocks.last().is_some_and(|b| b.number >= from_block)
            }
            Self::ChainReorged {
                reverted,
                committed,
                ..
            } => {
                reverted.iter().any(|b| b.number >= from_block)
                    || committed.iter().any(|b| b.number >= from_block)
            }
        }
    }
}

/// Lightweight canonical transition descriptor enqueued from inside `Store`'s cancellation-safe
/// commit callback (while `fcu_guard` is held) and resolved asynchronously by the stream
/// dispatcher.
#[derive(Debug, Clone)]
pub enum PendingStreamTransition {
    Commit {
        expected_prev_head: Option<(BlockNumber, BlockHash)>,
        committed: Vec<(BlockNumber, BlockHash)>,
    },
    Reorg {
        expected_prev_head: Option<(BlockNumber, BlockHash)>,
        common_ancestor_number: BlockNumber,
        common_ancestor_hash: BlockHash,
        reverted: Vec<(BlockNumber, BlockHash)>,
        committed: Vec<(BlockNumber, BlockHash)>,
    },
    Invalidate {
        new_head: Option<(BlockNumber, BlockHash)>,
        reason: &'static str,
    },
    /// Storage reported an indeterminate durable commit/pivot outcome: clear known head, clear
    /// replay continuity, evict all subscribers, and refuse new subscriptions until confirmed.
    Indeterminate { reason: &'static str },
}

impl PendingStreamTransition {
    fn target_head(&self) -> Option<(BlockNumber, BlockHash)> {
        match self {
            Self::Commit { committed, .. } => committed.last().copied(),
            Self::Reorg {
                common_ancestor_number,
                common_ancestor_hash,
                committed,
                ..
            } => committed
                .last()
                .copied()
                .or(Some((*common_ancestor_number, *common_ancestor_hash))),
            Self::Invalidate { new_head, .. } => *new_head,
            Self::Indeterminate { .. } => None,
        }
    }
}

/// Error returned when a client subscription request cannot be satisfied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamSubscribeError {
    /// Active subscribers already reached `max_subscribers`.
    MaxSubscribersReached { max_subscribers: usize },
    /// Requested `fromBlock` cannot be served coherently from the retained replay ring (either
    /// evicted/too old, or ahead of `head + 1`).
    FromBlockOutOfRange {
        requested: BlockNumber,
        earliest_buffered: Option<BlockNumber>,
        head: Option<BlockNumber>,
    },
    /// The stream dispatcher has not yet caught up to the latest committed canonical transition.
    CatchUpTimeout,
    /// Storage canonical state is indeterminate after an ambiguous commit; restart/recovery
    /// required before accepting stream subscribers.
    CanonicalStateIndeterminate,
}

impl std::fmt::Display for StreamSubscribeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MaxSubscribersReached { max_subscribers } => write!(
                f,
                "maximum concurrent stream subscribers reached ({max_subscribers})"
            ),
            Self::FromBlockOutOfRange {
                requested,
                earliest_buffered,
                head,
            } => write!(
                f,
                "requested fromBlock {requested} is outside retained replay buffer (earliest={earliest_buffered:?}, head={head:?})"
            ),
            Self::CatchUpTimeout => write!(
                f,
                "stream dispatcher is still catching up to recent canonical commits; retry shortly"
            ),
            Self::CanonicalStateIndeterminate => write!(
                f,
                "canonical storage state is indeterminate after an ambiguous commit; refusing stream subscription"
            ),
        }
    }
}

impl std::error::Error for StreamSubscribeError {}

/// Generation-tagged FIFO cache with strict block-count, estimated-byte, and ordering-metadata
/// bounds. Guarantees `order.len() <= max(max_blocks * 2, 16)` even under unbounded repeated
/// insert/take cycles of the exact same hash, and returns all rejected/evicted values for
/// destruction OUTSIDE the mutex lock.
struct BoundedBlockCache {
    next_gen: u64,
    entries: HashMap<BlockHash, (u64, Arc<StreamBlockData>)>,
    order: VecDeque<(u64, BlockHash)>,
    total_bytes: usize,
}

impl BoundedBlockCache {
    fn new() -> Self {
        Self {
            next_gen: 1,
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
        }
    }

    /// Inserts `data`, returning any rejected/evicted/replaced `Arc<StreamBlockData>` items so the
    /// caller always drops them OUTSIDE the mutex lock.
    fn insert(
        &mut self,
        data: Arc<StreamBlockData>,
        max_blocks: usize,
        max_bytes: usize,
    ) -> Vec<Arc<StreamBlockData>> {
        let mut evicted = Vec::new();
        if max_blocks == 0 || max_bytes == 0 || data.estimated_bytes > max_bytes {
            evicted.push(data);
            return evicted;
        }
        let hash = data.hash;
        let gen_id = self.next_gen;
        self.next_gen = self.next_gen.wrapping_add(1).max(1);
        if let Some((_, prev)) = self.entries.remove(&hash) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.estimated_bytes);
            evicted.push(prev);
        }
        self.total_bytes = self.total_bytes.saturating_add(data.estimated_bytes);
        self.entries.insert(hash, (gen_id, data));
        self.order.push_back((gen_id, hash));
        while self.entries.len() > max_blocks || self.total_bytes > max_bytes {
            let Some((old_gen, old_hash)) = self.order.pop_front() else {
                break;
            };
            let is_live = self
                .entries
                .get(&old_hash)
                .is_some_and(|(cur_gen, _)| *cur_gen == old_gen);
            if is_live && let Some((_, old)) = self.entries.remove(&old_hash) {
                self.total_bytes = self.total_bytes.saturating_sub(old.estimated_bytes);
                evicted.push(old);
            }
        }
        self.compact_order_if_needed(max_blocks);
        evicted
    }

    fn take(&mut self, hash: BlockHash) -> Option<Arc<StreamBlockData>> {
        let (_, removed) = self.entries.remove(&hash)?;
        self.total_bytes = self.total_bytes.saturating_sub(removed.estimated_bytes);
        Some(removed)
    }

    fn get(&self, hash: BlockHash) -> Option<Arc<StreamBlockData>> {
        self.entries.get(&hash).map(|(_, d)| Arc::clone(d))
    }

    fn clear(&mut self) -> Vec<Arc<StreamBlockData>> {
        self.order.clear();
        self.total_bytes = 0;
        self.entries.drain().map(|(_, (_, d))| d).collect()
    }

    fn compact_order_if_needed(&mut self, max_blocks: usize) {
        let cap = max_blocks.saturating_mul(2).max(16);
        if self.order.len() > cap {
            self.order.retain(|(gen_id, hash)| {
                self.entries
                    .get(hash)
                    .is_some_and(|(cur_gen, _)| *cur_gen == *gen_id)
            });
        }
    }
}

fn try_reserve_atomic_bytes(counter: &AtomicUsize, delta: usize, max_bytes: usize) -> bool {
    let mut cur = counter.load(Ordering::Acquire);
    loop {
        let Some(next) = cur.checked_add(delta) else {
            return false;
        };
        if next > max_bytes {
            return false;
        }
        match counter.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
}

fn release_atomic_bytes(counter: &AtomicUsize, delta: usize) {
    let mut cur = counter.load(Ordering::Acquire);
    loop {
        let next = cur.saturating_sub(delta);
        match counter.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

struct SubscriberSlot {
    id: u64,
    tx: mpsc::Sender<Arc<StreamEvent>>,
    lagged: Arc<AtomicBool>,
    queued_bytes: Arc<AtomicUsize>,
}

struct StreamHubState {
    next_seq: u64,
    latest_head: Option<(BlockNumber, BlockHash)>,
    canonical_indeterminate: bool,
    ring: VecDeque<Arc<StreamEvent>>,
    ring_blocks: usize,
    ring_bytes: usize,
    /// Recently committed canonical blocks indexed by hash (bounded by `buffer_blocks` and
    /// `max_buffer_bytes`) so subsequent reorgs include full receipts/logs/state diffs in their
    /// `reverted` list.
    canonical_cache: BoundedBlockCache,
    subscribers: Vec<SubscriberSlot>,
}

/// Active subscription handle returned by [`StreamHub::subscribe`]. Automatically unregisters
/// itself from [`StreamHub`] on drop.
pub struct StreamSubscription {
    pub subscriber_id: u64,
    pub head_block_number: Option<BlockNumber>,
    pub buffer_blocks: usize,
    pub replayed: Vec<Arc<StreamEvent>>,
    pub receiver: mpsc::Receiver<Arc<StreamEvent>>,
    pub lagged: Arc<AtomicBool>,
    queued_bytes: Arc<AtomicUsize>,
    hub: Arc<StreamHub>,
}

impl StreamSubscription {
    /// Receive the next live event and decrement this subscriber's pre-reserved queued-byte count.
    pub async fn recv(&mut self) -> Option<Arc<StreamEvent>> {
        let ev = self.receiver.recv().await?;
        release_atomic_bytes(&self.queued_bytes, ev.estimated_bytes());
        Some(ev)
    }

    /// Non-blocking receive for tests and lag draining.
    pub fn try_recv(&mut self) -> Result<Arc<StreamEvent>, mpsc::error::TryRecvError> {
        let ev = self.receiver.try_recv()?;
        release_atomic_bytes(&self.queued_bytes, ev.estimated_bytes());
        Ok(ev)
    }

    /// Current pre-reserved queued byte estimate for this subscriber.
    pub fn queued_bytes(&self) -> usize {
        self.queued_bytes.load(Ordering::Acquire)
    }
}

impl Drop for StreamSubscription {
    fn drop(&mut self) {
        self.hub.unsubscribe(self.subscriber_id);
    }
}

/// Atomic overflow watermark pairing the highest dropped `ingest_seq` with its associated head
/// or indeterminate latch, updated ONLY when `ingest_tx.try_send` returns `Full`.
#[derive(Debug, Clone)]
struct OverflowWatermark {
    seq: u64,
    last_head: Option<(BlockNumber, BlockHash)>,
    indeterminate: bool,
}

/// Thread-safe, bounded, non-blocking fan-out hub for canonical block & reorg execution streams.
pub struct StreamHub {
    config: StreamHubConfig,
    next_subscriber_id: AtomicU64,
    committed_ingest_seq: AtomicU64,
    processed_ingest_seq: AtomicU64,
    /// Sticky, persistently-notifying fail-closed token cancelled immediately when storage reports
    /// an indeterminate durable commit/pivot/trie state. Observable immediately by subscribers and
    /// dispatcher (and wakes idle `select!` loops immediately even if the dispatcher is stalled),
    /// and NEVER reset by ordinary queued transitions.
    indeterminate_token: CancellationToken,
    /// Lock-free mirror indicating whether `overflow_watermark` currently holds an unreconciled
    /// overflow boundary, plus whether the dispatcher is actively reconciling a taken boundary.
    has_overflow: AtomicBool,
    reconciling_overflow: AtomicBool,
    overflow_watermark: Mutex<Option<OverflowWatermark>>,
    overflow_notify: Notify,
    ingest_tx: mpsc::Sender<(u64, PendingStreamTransition)>,
    ingest_rx: Mutex<Option<mpsc::Receiver<(u64, PendingStreamTransition)>>>,
    processed_notify: Notify,
    staged: Mutex<BoundedBlockCache>,
    state: Mutex<StreamHubState>,
}

impl std::fmt::Debug for StreamHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (subs, ring_events, head, indeterminate) = match self.state.lock() {
            Ok(s) => (
                s.subscribers.len(),
                s.ring.len(),
                s.latest_head,
                s.canonical_indeterminate,
            ),
            Err(_) => (0, 0, None, true),
        };
        f.debug_struct("StreamHub")
            .field("config", &self.config)
            .field("active_subscribers", &subs)
            .field("buffered_events", &ring_events)
            .field("latest_head", &head)
            .field("canonical_indeterminate", &indeterminate)
            .finish()
    }
}

impl StreamHub {
    /// Construct a new [`StreamHub`] with validated bounds (never panics on extreme config values).
    pub fn new(mut config: StreamHubConfig) -> Self {
        config.buffer_blocks = config.buffer_blocks.clamp(1, MAX_STREAM_BUFFER_BLOCKS);
        config.max_subscribers = config.max_subscribers.clamp(1, MAX_STREAM_MAX_SUBSCRIBERS);
        config.subscriber_queue_capacity = config
            .subscriber_queue_capacity
            .clamp(1, MAX_STREAM_SUBSCRIBER_QUEUE);
        config.max_staged_blocks = config.max_staged_blocks.clamp(1, MAX_STREAM_BUFFER_BLOCKS);
        config.max_buffer_bytes = config.max_buffer_bytes.max(1);
        config.max_staged_bytes = config.max_staged_bytes.max(1);
        config.max_subscriber_queued_bytes = config.max_subscriber_queued_bytes.max(1);
        config.ingest_queue_capacity = config.ingest_queue_capacity.clamp(1, 4096);
        let (ingest_tx, ingest_rx) = mpsc::channel(config.ingest_queue_capacity);
        Self {
            config,
            next_subscriber_id: AtomicU64::new(1),
            committed_ingest_seq: AtomicU64::new(0),
            processed_ingest_seq: AtomicU64::new(0),
            indeterminate_token: CancellationToken::new(),
            has_overflow: AtomicBool::new(false),
            reconciling_overflow: AtomicBool::new(false),
            overflow_watermark: Mutex::new(None),
            overflow_notify: Notify::new(),
            ingest_tx,
            ingest_rx: Mutex::new(Some(ingest_rx)),
            processed_notify: Notify::new(),
            staged: Mutex::new(BoundedBlockCache::new()),
            state: Mutex::new(StreamHubState {
                next_seq: 1,
                latest_head: None,
                canonical_indeterminate: false,
                ring: VecDeque::new(),
                ring_blocks: 0,
                ring_bytes: 0,
                canonical_cache: BoundedBlockCache::new(),
                subscribers: Vec::new(),
            }),
        }
    }

    pub fn config(&self) -> &StreamHubConfig {
        &self.config
    }

    pub fn active_subscriber_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .subscribers
            .len()
    }

    pub fn buffered_event_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ring
            .len()
    }

    /// Returns true once storage or the stream dispatcher has latched indeterminate state.
    #[inline]
    pub fn is_indeterminate(&self) -> bool {
        self.indeterminate_token.is_cancelled()
    }

    /// Persistent async future that resolves immediately once indeterminate state is latched
    /// (waking idle RPC subscribers even if the dispatcher is stopped or stalled).
    pub fn indeterminate_cancelled(&self) -> tokio_util::sync::WaitForCancellationFuture<'_> {
        self.indeterminate_token.cancelled()
    }

    /// Seed the initial canonical head from `Store` after startup recovery completes.
    pub fn seed_initial_head(&self, head: Option<(BlockNumber, BlockHash)>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.latest_head.is_none() && !state.canonical_indeterminate {
            state.latest_head = head;
        }
    }

    /// Stage an executed block's receipts and [`AccountUpdate`] diffs in bounded memory so the
    /// subsequent canonical FCU dispatcher can publish them with zero `Store` reads. Never blocks.
    pub fn stage_executed_block(
        &self,
        block: &Block,
        receipts: Vec<Receipt>,
        account_updates: Option<Vec<AccountUpdate>>,
    ) {
        if let Some(data) = StreamBlockData::from_executed(block, receipts, account_updates) {
            self.stage_block_data(data);
        }
    }

    /// Stage pre-built [`StreamBlockData`] in bounded memory. Never blocks; drops rejected or
    /// evicted items strictly OUTSIDE the staging mutex.
    pub fn stage_block_data(&self, data: StreamBlockData) {
        let data = Arc::new(data);
        let evicted = {
            let mut staged = self.staged.lock().unwrap_or_else(|e| e.into_inner());
            staged.insert(
                data,
                self.config.max_staged_blocks,
                self.config.max_staged_bytes,
            )
        };
        drop(evicted);
    }

    /// Non-blocking O(1) commit-boundary enqueue called from inside `Store`'s cancellation-safe
    /// blocking commit callback while `fcu_guard` is held. Never acquires the subscriber/state
    /// mutex and never performs `Store` I/O.
    pub fn enqueue_transition(&self, transition: PendingStreamTransition) {
        let seq = self.committed_ingest_seq.fetch_add(1, Ordering::AcqRel) + 1;
        match self.ingest_tx.try_send((seq, transition)) {
            Ok(()) => {}
            Err(TrySendError::Full((lost_seq, lost_transition))) => {
                {
                    let mut guard = self
                        .overflow_watermark
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let is_indet = matches!(
                        lost_transition,
                        PendingStreamTransition::Indeterminate { .. }
                    );
                    let target = lost_transition.target_head();
                    match guard.as_mut() {
                        Some(wm) => {
                            if is_indet {
                                wm.indeterminate = true;
                                wm.last_head = None;
                            } else if !wm.indeterminate && lost_seq >= wm.seq && target.is_some() {
                                wm.last_head = target;
                            }
                            wm.seq = wm.seq.max(lost_seq);
                        }
                        None => {
                            *guard = Some(OverflowWatermark {
                                seq: lost_seq,
                                last_head: if is_indet { None } else { target },
                                indeterminate: is_indet,
                            });
                        }
                    }
                    self.has_overflow.store(true, Ordering::Release);
                }
                self.overflow_notify.notify_one();
                warn!(
                    ingest_seq = lost_seq,
                    "Ethrex Streams ingestion queue full; recorded overflow boundary fail-closed"
                );
            }
            Err(TrySendError::Closed(_)) => {
                self.processed_ingest_seq.fetch_max(seq, Ordering::AcqRel);
                self.processed_notify.notify_waiters();
            }
        }
    }

    /// Non-blocking O(1) invalidation enqueued when a confirmed external canonical mutation (e.g.
    /// full sync, snap sync, or raw `apply_fork_choice`) bypasses `Blockchain`-wired FCU.
    pub fn enqueue_external_invalidation(&self, head_number: BlockNumber, head_hash: BlockHash) {
        self.enqueue_transition(PendingStreamTransition::Invalidate {
            new_head: Some((head_number, head_hash)),
            reason: "external canonical head update",
        });
    }

    /// Non-blocking O(1) invalidation enqueued when storage reports an indeterminate durable
    /// commit/pivot/trie outcome. Immediately cancels `indeterminate_token` so existing idle
    /// subscribers wake up and new subscribers fail closed even if the dispatcher is stalled.
    pub fn enqueue_indeterminate_invalidation(&self) {
        self.indeterminate_token.cancel();
        self.enqueue_transition(PendingStreamTransition::Indeterminate {
            reason: "indeterminate durable canonical commit",
        });
    }

    /// Wait (bounded by `timeout`) until the background dispatcher has processed every transition
    /// already committed prior to this call AND reconciled any pending overflow watermark.
    /// Returns `Err(StreamSubscribeError::CatchUpTimeout)` if the deadline expires first.
    pub async fn wait_until_caught_up(
        &self,
        timeout: Duration,
    ) -> Result<(), StreamSubscribeError> {
        let target = self.committed_ingest_seq.load(Ordering::Acquire);
        let is_caught_up = || {
            self.processed_ingest_seq.load(Ordering::Acquire) >= target
                && !self.has_overflow.load(Ordering::Acquire)
                && !self.reconciling_overflow.load(Ordering::Acquire)
        };
        if is_caught_up() {
            return Ok(());
        }
        tokio::time::timeout(timeout, async {
            loop {
                let notified = self.processed_notify.notified();
                if is_caught_up() {
                    return;
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| StreamSubscribeError::CatchUpTimeout)
    }

    fn take_overflow_watermark(&self) -> Option<OverflowWatermark> {
        let mut guard = self
            .overflow_watermark
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let wm = guard.take();
        self.has_overflow.store(false, Ordering::Release);
        wm
    }

    async fn apply_transition_blocking(
        self: &Arc<Self>,
        store: &Store,
        seq: u64,
        transition: PendingStreamTransition,
    ) {
        let hub = Arc::clone(self);
        let store_clone = store.clone();
        match tokio::task::spawn_blocking(move || {
            hub.apply_transition(&store_clone, transition);
        })
        .await
        {
            Ok(()) => {
                self.processed_ingest_seq.fetch_max(seq, Ordering::AcqRel);
                self.processed_notify.notify_waiters();
            }
            Err(err) => {
                warn!(
                    ingest_seq = seq,
                    error = %err,
                    "Ethrex Streams dispatcher worker failed; latching indeterminate state fail-closed"
                );
                self.mark_indeterminate("stream dispatcher worker failed");
                self.processed_notify.notify_waiters();
            }
        }
    }

    /// Runs the single ordered background ingestion dispatcher until `cancel` fires or all senders
    /// close. Offloads transition resolution (including any cold `Store` fallback reads) to
    /// `spawn_blocking` so Tokio worker threads are never blocked.
    pub async fn run_dispatcher(self: Arc<Self>, store: Store, cancel: CancellationToken) {
        let rx_opt = {
            let mut guard = self.ingest_rx.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        let Some(mut rx) = rx_opt else {
            return;
        };
        loop {
            if self.has_overflow.load(Ordering::Acquire) {
                self.reconcile_overflow_async(&mut rx, &store).await;
                continue;
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = self.overflow_notify.notified() => {
                    if self.has_overflow.load(Ordering::Acquire) {
                        self.reconcile_overflow_async(&mut rx, &store).await;
                    }
                }
                maybe_item = rx.recv() => {
                    let Some((seq, transition)) = maybe_item else {
                        break;
                    };
                    if self.has_overflow.load(Ordering::Acquire) {
                        self.reconcile_overflow_with_item_async(
                            &mut rx,
                            &store,
                            Some((seq, transition)),
                        )
                        .await;
                        continue;
                    }
                    self.apply_transition_blocking(&store, seq, transition).await;
                }
            }
        }
    }

    async fn reconcile_overflow_async(
        self: &Arc<Self>,
        rx: &mut mpsc::Receiver<(u64, PendingStreamTransition)>,
        store: &Store,
    ) {
        self.reconcile_overflow_with_item_async(rx, store, None)
            .await;
    }

    async fn reconcile_overflow_with_item_async(
        self: &Arc<Self>,
        rx: &mut mpsc::Receiver<(u64, PendingStreamTransition)>,
        store: &Store,
        mut pending_post: Option<(u64, PendingStreamTransition)>,
    ) {
        struct ReconcileGuard<'a>(&'a AtomicBool);
        impl Drop for ReconcileGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }

        self.reconciling_overflow.store(true, Ordering::Release);
        let _guard = ReconcileGuard(&self.reconciling_overflow);

        while let Some(wm) = self.take_overflow_watermark() {
            if pending_post.as_ref().is_some_and(|(seq, _)| *seq <= wm.seq) {
                pending_post = None;
            }
            // Discard every queued transition at or before `wm.seq` so pre-overflow transitions
            // never repopulate the replay ring before the lost boundary is reconciled.
            if pending_post.is_none() {
                while let Ok((seq, transition)) = rx.try_recv() {
                    if seq > wm.seq {
                        pending_post = Some((seq, transition));
                        break;
                    }
                }
            }
            let hub = Arc::clone(self);
            let store_clone = store.clone();
            let wm_seq = wm.seq;
            match tokio::task::spawn_blocking(move || {
                hub.finalize_overflow_boundary_sync(wm, &store_clone);
            })
            .await
            {
                Ok(()) => {
                    self.processed_ingest_seq
                        .fetch_max(wm_seq, Ordering::AcqRel);
                    self.processed_notify.notify_waiters();
                }
                Err(err) => {
                    warn!(
                        overflow_seq = wm_seq,
                        error = %err,
                        "Ethrex Streams overflow reconciliation worker failed; latching indeterminate"
                    );
                    self.mark_indeterminate("stream overflow reconciliation worker failed");
                    self.processed_notify.notify_waiters();
                    return;
                }
            }
        }

        drop(_guard);
        self.processed_notify.notify_waiters();

        if let Some((seq, transition)) = pending_post {
            if self.has_overflow.load(Ordering::Acquire) {
                Box::pin(self.reconcile_overflow_with_item_async(
                    rx,
                    store,
                    Some((seq, transition)),
                ))
                .await;
            } else {
                self.apply_transition_blocking(store, seq, transition).await;
            }
        }
    }

    fn finalize_overflow_boundary_sync(&self, wm: OverflowWatermark, store: &Store) {
        if wm.indeterminate || self.indeterminate_token.is_cancelled() {
            self.mark_indeterminate("ingestion queue overflow during indeterminate commit");
        } else {
            let reconciled_head = wm.last_head.or_else(|| {
                store.get_latest_block_number().ok().and_then(|num| {
                    store
                        .get_canonical_block_hash_sync(num)
                        .ok()
                        .flatten()
                        .map(|hash| (num, hash))
                })
            });
            self.invalidate_continuity(reconciled_head, "ingestion queue overflow");
        }
    }

    /// Synchronously drains any currently queued ingestion transitions and overflow watermarks
    /// (for unit tests driving [`StreamHub`] without a background dispatcher task).
    pub fn drain_pending(&self, store: &Store) {
        let mut rx_guard = self.ingest_rx.lock().unwrap_or_else(|e| e.into_inner());
        let Some(rx) = rx_guard.as_mut() else {
            return;
        };
        let mut pending_post: Option<(u64, PendingStreamTransition)> = None;
        loop {
            while let Some(wm) = self.take_overflow_watermark() {
                if pending_post.as_ref().is_some_and(|(seq, _)| *seq <= wm.seq) {
                    pending_post = None;
                }
                if pending_post.is_none() {
                    while let Ok((seq, transition)) = rx.try_recv() {
                        if seq > wm.seq {
                            pending_post = Some((seq, transition));
                            break;
                        }
                    }
                }
                let wm_seq = wm.seq;
                self.finalize_overflow_boundary_sync(wm, store);
                self.processed_ingest_seq
                    .fetch_max(wm_seq, Ordering::AcqRel);
                self.processed_notify.notify_waiters();
            }
            if let Some((seq, transition)) = pending_post.take() {
                self.apply_transition(store, transition);
                self.processed_ingest_seq.fetch_max(seq, Ordering::AcqRel);
                self.processed_notify.notify_waiters();
                continue;
            }
            match rx.try_recv() {
                Ok((seq, transition)) => {
                    if self.has_overflow.load(Ordering::Acquire) {
                        pending_post = Some((seq, transition));
                        continue;
                    }
                    self.apply_transition(store, transition);
                    self.processed_ingest_seq.fetch_max(seq, Ordering::AcqRel);
                    self.processed_notify.notify_waiters();
                }
                Err(_) => break,
            }
        }
    }

    /// Apply one committed transition in exact commit order with incremental block-count and
    /// cumulative byte-budget enforcement during resolution.
    fn apply_transition(&self, store: &Store, transition: PendingStreamTransition) {
        if self.indeterminate_token.is_cancelled() {
            self.mark_indeterminate("storage canonical state is indeterminate");
            return;
        }
        match transition {
            PendingStreamTransition::Indeterminate { reason } => {
                self.mark_indeterminate(reason);
            }
            PendingStreamTransition::Invalidate { new_head, reason } => {
                self.invalidate_continuity(new_head, reason);
            }
            PendingStreamTransition::Commit {
                expected_prev_head,
                committed,
            } => {
                if committed.is_empty() {
                    return;
                }
                let new_head = committed.last().copied();
                if committed.len() > self.config.buffer_blocks {
                    self.invalidate_continuity(
                        new_head,
                        "commit block count exceeds stream buffer_blocks",
                    );
                    return;
                }
                let mut resolved = Vec::with_capacity(committed.len());
                let mut cumulative_bytes = 0usize;
                for &(num, hash) in &committed {
                    let Some(block) = self.resolve_block(store, hash, true) else {
                        self.invalidate_continuity(new_head, "missing committed block data");
                        return;
                    };
                    if block.number != num || block.hash != hash {
                        self.invalidate_continuity(new_head, "committed block identity mismatch");
                        return;
                    }
                    cumulative_bytes = cumulative_bytes.saturating_add(block.estimated_bytes);
                    if cumulative_bytes > self.config.max_buffer_bytes {
                        self.invalidate_continuity(
                            new_head,
                            "commit exceeded max_buffer_bytes during resolution",
                        );
                        return;
                    }
                    resolved.push(block);
                }
                self.publish_checked_commit(expected_prev_head, resolved);
            }
            PendingStreamTransition::Reorg {
                expected_prev_head,
                common_ancestor_number,
                common_ancestor_hash,
                reverted,
                committed,
            } => {
                let new_head = committed
                    .last()
                    .copied()
                    .or(Some((common_ancestor_number, common_ancestor_hash)));
                if reverted.len().saturating_add(committed.len()) > self.config.buffer_blocks {
                    self.invalidate_continuity(
                        new_head,
                        "reorg block count exceeds stream buffer_blocks",
                    );
                    return;
                }
                let mut resolved_reverted = Vec::with_capacity(reverted.len());
                let mut cumulative_bytes = 0usize;
                for &(num, hash) in &reverted {
                    let Some(block) = self.resolve_block(store, hash, false) else {
                        self.invalidate_continuity(new_head, "missing reverted block data");
                        return;
                    };
                    if block.number != num || block.hash != hash {
                        self.invalidate_continuity(new_head, "reverted block identity mismatch");
                        return;
                    }
                    cumulative_bytes = cumulative_bytes.saturating_add(block.estimated_bytes);
                    if cumulative_bytes > self.config.max_buffer_bytes {
                        self.invalidate_continuity(
                            new_head,
                            "reorg exceeded max_buffer_bytes during resolution",
                        );
                        return;
                    }
                    resolved_reverted.push(block);
                }
                let mut resolved_committed = Vec::with_capacity(committed.len());
                for &(num, hash) in &committed {
                    let Some(block) = self.resolve_block(store, hash, true) else {
                        self.invalidate_continuity(new_head, "missing reorg-committed block data");
                        return;
                    };
                    if block.number != num || block.hash != hash {
                        self.invalidate_continuity(
                            new_head,
                            "reorg-committed block identity mismatch",
                        );
                        return;
                    }
                    cumulative_bytes = cumulative_bytes.saturating_add(block.estimated_bytes);
                    if cumulative_bytes > self.config.max_buffer_bytes {
                        self.invalidate_continuity(
                            new_head,
                            "reorg exceeded max_buffer_bytes during resolution",
                        );
                        return;
                    }
                    resolved_committed.push(block);
                }
                self.publish_checked_reorg(
                    expected_prev_head,
                    common_ancestor_number,
                    common_ancestor_hash,
                    resolved_reverted,
                    resolved_committed,
                );
            }
        }
    }

    /// Atomically subscribe to live canonical stream events, optionally replaying buffered events
    /// from `from_block` onwards with zero dropped reorgs and zero duplicate/skipped `seq` across
    /// the replay-to-live boundary.
    ///
    /// Validates full `(BlockNumber, BlockHash)` equality against `store_head` so even a
    /// same-height reorg `(N, A) -> (N, B)` in the window between Store publication and stream
    /// ingestion cannot admit a stale subscription.
    pub fn subscribe(
        self: &Arc<Self>,
        from_block: Option<BlockNumber>,
        store_head: Option<(BlockNumber, BlockHash)>,
    ) -> Result<StreamSubscription, StreamSubscribeError> {
        if self.indeterminate_token.is_cancelled() {
            return Err(StreamSubscribeError::CanonicalStateIndeterminate);
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.canonical_indeterminate {
            return Err(StreamSubscribeError::CanonicalStateIndeterminate);
        }
        if let (Some(hub_head), Some(store_head)) = (state.latest_head, store_head)
            && hub_head != store_head
        {
            return Err(StreamSubscribeError::CatchUpTimeout);
        }
        state.subscribers.retain(|s| !s.tx.is_closed());
        if state.subscribers.len() >= self.config.max_subscribers {
            return Err(StreamSubscribeError::MaxSubscribersReached {
                max_subscribers: self.config.max_subscribers,
            });
        }

        let head_block_number = state.latest_head.or(store_head).map(|(n, _)| n);
        let replayed = if let Some(from) = from_block {
            // Reject future heights strictly above `head + 1` (or `> 1` if no head exists yet).
            let max_allowed = head_block_number.map_or(1, |h| h.saturating_add(1));
            if from > max_allowed {
                return Err(StreamSubscribeError::FromBlockOutOfRange {
                    requested: from,
                    earliest_buffered: state.ring.front().and_then(|e| e.earliest_replay_block()),
                    head: head_block_number,
                });
            }

            if head_block_number.is_some_and(|head| from == head.saturating_add(1)) {
                Vec::new()
            } else {
                let earliest_buffered = state.ring.front().and_then(|e| e.earliest_replay_block());
                let Some(earliest) = earliest_buffered else {
                    return Err(StreamSubscribeError::FromBlockOutOfRange {
                        requested: from,
                        earliest_buffered: None,
                        head: head_block_number,
                    });
                };
                if from < earliest {
                    return Err(StreamSubscribeError::FromBlockOutOfRange {
                        requested: from,
                        earliest_buffered: Some(earliest),
                        head: head_block_number,
                    });
                }

                // Locate the replay start position ONCE, slice only the initial commit if
                // appropriate, and preserve EVERY subsequent transition intact (zero dropped
                // reorgs and zero skipped sequence numbers).
                let Some(start_idx) = state.ring.iter().position(|ev| ev.reaches_block(from))
                else {
                    return Err(StreamSubscribeError::FromBlockOutOfRange {
                        requested: from,
                        earliest_buffered: Some(earliest),
                        head: head_block_number,
                    });
                };

                let mut out = Vec::with_capacity(state.ring.len().saturating_sub(start_idx));
                let first = &state.ring[start_idx];
                match first.as_ref() {
                    StreamEvent::ChainCommitted { seq, blocks } => {
                        if blocks.first().is_some_and(|b| b.number < from) {
                            let sliced: Vec<Arc<StreamBlockData>> = blocks
                                .iter()
                                .filter(|b| b.number >= from)
                                .cloned()
                                .collect();
                            if sliced.is_empty() {
                                return Err(StreamSubscribeError::FromBlockOutOfRange {
                                    requested: from,
                                    earliest_buffered: Some(earliest),
                                    head: head_block_number,
                                });
                            }
                            out.push(Arc::new(StreamEvent::ChainCommitted {
                                seq: *seq,
                                blocks: sliced,
                            }));
                        } else {
                            out.push(Arc::clone(first));
                        }
                    }
                    StreamEvent::ChainReorged { .. } => {
                        out.push(Arc::clone(first));
                    }
                }
                for ev in state.ring.iter().skip(start_idx + 1) {
                    out.push(Arc::clone(ev));
                }
                out
            }
        } else {
            Vec::new()
        };

        let subscriber_id = self.next_subscriber_id.fetch_add(1, Ordering::Relaxed);
        let (tx, receiver) = mpsc::channel(self.config.subscriber_queue_capacity);
        let lagged = Arc::new(AtomicBool::new(false));
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        state.subscribers.push(SubscriberSlot {
            id: subscriber_id,
            tx,
            lagged: Arc::clone(&lagged),
            queued_bytes: Arc::clone(&queued_bytes),
        });

        Ok(StreamSubscription {
            subscriber_id,
            head_block_number,
            buffer_blocks: self.config.buffer_blocks,
            replayed,
            receiver,
            lagged,
            queued_bytes,
            hub: Arc::clone(self),
        })
    }

    fn unsubscribe(&self, subscriber_id: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.subscribers.retain(|s| s.id != subscriber_id);
    }

    fn resolve_block(
        &self,
        store: &Store,
        hash: BlockHash,
        take_from_staged: bool,
    ) -> Option<Arc<StreamBlockData>> {
        {
            let mut staged = self.staged.lock().unwrap_or_else(|e| e.into_inner());
            let found = if take_from_staged {
                staged.take(hash)
            } else {
                staged.get(hash)
            };
            if let Some(data) = found {
                return Some(data);
            }
        }
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(data) = state.canonical_cache.get(hash) {
                return Some(data);
            }
        }
        StreamBlockData::from_store_fallback(store, hash, None).map(Arc::new)
    }

    /// Publish a pre-resolved canonical commit directly (primarily for unit/integration tests).
    pub fn publish_resolved_commit(&self, blocks: Vec<Arc<StreamBlockData>>) {
        if blocks.is_empty() {
            return;
        }
        self.publish_checked_commit(None, blocks);
    }

    /// Publish a pre-resolved canonical reorg directly (primarily for unit/integration tests).
    /// No-op when both `reverted` and `committed` are empty.
    pub fn publish_resolved_reorg(
        &self,
        common_ancestor_number: BlockNumber,
        common_ancestor_hash: BlockHash,
        reverted: Vec<Arc<StreamBlockData>>,
        committed: Vec<Arc<StreamBlockData>>,
    ) {
        if reverted.is_empty() && committed.is_empty() {
            return;
        }
        self.publish_checked_reorg(
            None,
            common_ancestor_number,
            common_ancestor_hash,
            reverted,
            committed,
        );
    }

    /// Fail-closed continuity invalidation: clears replay ring and canonical cache, updates
    /// `latest_head`, clears `canonical_indeterminate` when a confirmed head is provided, and
    /// evicts all live subscribers with `lagged = true` so they resynchronize.
    pub fn invalidate_continuity(
        &self,
        new_head: Option<(BlockNumber, BlockHash)>,
        reason: &'static str,
    ) {
        let dropped = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            self.invalidate_continuity_locked(&mut state, new_head, false, reason)
        };
        drop(dropped);
    }

    /// Latch indeterminate canonical state fail-closed: clears `latest_head`, replay ring, and
    /// canonical cache, evicts all live subscribers, and refuses new subscriptions until a
    /// confirmed canonical state is restored.
    pub fn mark_indeterminate(&self, reason: &'static str) {
        self.indeterminate_token.cancel();
        let dropped = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            self.invalidate_continuity_locked(&mut state, None, true, reason)
        };
        drop(dropped);
    }

    fn invalidate_continuity_locked(
        &self,
        state: &mut StreamHubState,
        new_head: Option<(BlockNumber, BlockHash)>,
        indeterminate: bool,
        reason: &'static str,
    ) -> (Vec<Arc<StreamEvent>>, Vec<Arc<StreamBlockData>>) {
        let sticky_indeterminate = indeterminate
            || state.canonical_indeterminate
            || self.indeterminate_token.is_cancelled();
        warn!(
            reason,
            new_head = ?new_head,
            indeterminate = sticky_indeterminate,
            active_subscribers = state.subscribers.len(),
            "Invalidating Ethrex Streams replay continuity and requesting subscriber resync"
        );
        let dropped_events: Vec<Arc<StreamEvent>> = state.ring.drain(..).collect();
        state.ring_blocks = 0;
        state.ring_bytes = 0;
        let dropped_blocks = state.canonical_cache.clear();
        if sticky_indeterminate {
            self.indeterminate_token.cancel();
            state.canonical_indeterminate = true;
            state.latest_head = None;
        } else if let Some(head) = new_head {
            state.latest_head = Some(head);
        }
        for sub in state.subscribers.drain(..) {
            sub.lagged.store(true, Ordering::Release);
        }
        (dropped_events, dropped_blocks)
    }

    fn publish_checked_commit(
        &self,
        expected_prev_head: Option<(BlockNumber, BlockHash)>,
        blocks: Vec<Arc<StreamBlockData>>,
    ) {
        let dropped = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let new_head = blocks.last().map(|b| (b.number, b.hash));
            if state.canonical_indeterminate
                || expected_prev_head.is_some()
                    && state.latest_head.is_some()
                    && expected_prev_head != state.latest_head
            {
                self.invalidate_continuity_locked(
                    &mut state,
                    new_head,
                    false,
                    "canonical head discontinuity before commit",
                )
            } else {
                let mut dropped_blocks = Vec::new();
                for block in &blocks {
                    dropped_blocks.extend(state.canonical_cache.insert(
                        Arc::clone(block),
                        self.config.buffer_blocks,
                        self.config.max_buffer_bytes,
                    ));
                }
                if let Some(head) = new_head {
                    state.latest_head = Some(head);
                }
                let seq = state.next_seq;
                state.next_seq = state.next_seq.saturating_add(1);
                let event = Arc::new(StreamEvent::ChainCommitted { seq, blocks });
                let (dropped_events, more_blocks) =
                    self.record_and_fanout_locked(&mut state, event, new_head);
                dropped_blocks.extend(more_blocks);
                (dropped_events, dropped_blocks)
            }
        };
        drop(dropped);
    }

    fn publish_checked_reorg(
        &self,
        expected_prev_head: Option<(BlockNumber, BlockHash)>,
        common_ancestor_number: BlockNumber,
        common_ancestor_hash: BlockHash,
        reverted: Vec<Arc<StreamBlockData>>,
        committed: Vec<Arc<StreamBlockData>>,
    ) {
        if reverted.is_empty() && committed.is_empty() {
            return;
        }
        let dropped = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let new_head = committed
                .last()
                .map(|b| (b.number, b.hash))
                .or(Some((common_ancestor_number, common_ancestor_hash)));
            if state.canonical_indeterminate
                || expected_prev_head.is_some()
                    && state.latest_head.is_some()
                    && expected_prev_head != state.latest_head
            {
                self.invalidate_continuity_locked(
                    &mut state,
                    new_head,
                    false,
                    "canonical head discontinuity before reorg",
                )
            } else {
                let mut dropped_blocks = Vec::new();
                for block in &reverted {
                    if let Some(old) = state.canonical_cache.take(block.hash) {
                        dropped_blocks.push(old);
                    }
                }
                for block in &committed {
                    dropped_blocks.extend(state.canonical_cache.insert(
                        Arc::clone(block),
                        self.config.buffer_blocks,
                        self.config.max_buffer_bytes,
                    ));
                }
                state.latest_head = new_head;
                let seq = state.next_seq;
                state.next_seq = state.next_seq.saturating_add(1);
                let event = Arc::new(StreamEvent::ChainReorged {
                    seq,
                    common_ancestor_number,
                    common_ancestor_hash,
                    reverted,
                    committed,
                });
                let (dropped_events, more_blocks) =
                    self.record_and_fanout_locked(&mut state, event, new_head);
                dropped_blocks.extend(more_blocks);
                (dropped_events, dropped_blocks)
            }
        };
        drop(dropped);
    }

    fn record_and_fanout_locked(
        &self,
        state: &mut StreamHubState,
        event: Arc<StreamEvent>,
        new_head: Option<(BlockNumber, BlockHash)>,
    ) -> (Vec<Arc<StreamEvent>>, Vec<Arc<StreamBlockData>>) {
        let ev_blocks = event.block_count();
        let ev_bytes = event.estimated_bytes();

        // Hard block-count AND byte caps BEFORE fan-out: if a single event exceeds either
        // `buffer_blocks` or `max_buffer_bytes`, fail closed instead of multiplying oversized
        // payloads across live subscribers or breaking replay retention invariants.
        if ev_blocks > self.config.buffer_blocks || ev_bytes > self.config.max_buffer_bytes {
            return self.invalidate_continuity_locked(
                state,
                new_head,
                false,
                "single event exceeded stream buffer_blocks or max_buffer_bytes",
            );
        }

        let mut evicted_events = Vec::new();
        state.ring.push_back(Arc::clone(&event));
        state.ring_blocks = state.ring_blocks.saturating_add(ev_blocks);
        state.ring_bytes = state.ring_bytes.saturating_add(ev_bytes);
        while !state.ring.is_empty()
            && (state.ring_blocks > self.config.buffer_blocks
                || state.ring_bytes > self.config.max_buffer_bytes)
        {
            let Some(evicted) = state.ring.pop_front() else {
                break;
            };
            state.ring_blocks = state.ring_blocks.saturating_sub(evicted.block_count());
            state.ring_bytes = state.ring_bytes.saturating_sub(evicted.estimated_bytes());
            evicted_events.push(evicted);
        }

        // Non-blocking fan-out: reserve queued bytes atomically BEFORE `try_send` so a concurrent
        // receiver can never decrement below zero before reservation, rolling back on send error.
        let max_sub_bytes = self.config.max_subscriber_queued_bytes;
        state.subscribers.retain(|sub| {
            if !try_reserve_atomic_bytes(&sub.queued_bytes, ev_bytes, max_sub_bytes) {
                sub.lagged.store(true, Ordering::Release);
                return false;
            }
            match sub.tx.try_send(Arc::clone(&event)) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    release_atomic_bytes(&sub.queued_bytes, ev_bytes);
                    sub.lagged.store(true, Ordering::Release);
                    false
                }
                Err(TrySendError::Closed(_)) => {
                    release_atomic_bytes(&sub.queued_bytes, ev_bytes);
                    false
                }
            }
        });

        (evicted_events, Vec::new())
    }
}

#[allow(clippy::ptr_arg)]
fn estimate_block_bytes(
    tx_hashes: &Vec<H256>,
    receipts: &Vec<Receipt>,
    account_updates: Option<&Vec<AccountUpdate>>,
) -> usize {
    let mut bytes = std::mem::size_of::<StreamBlockData>()
        .saturating_add(tx_hashes.capacity().saturating_mul(32))
        .saturating_add(
            receipts
                .capacity()
                .saturating_mul(std::mem::size_of::<Receipt>()),
        );
    for receipt in receipts {
        bytes = bytes.saturating_add(
            receipt
                .logs
                .capacity()
                .saturating_mul(std::mem::size_of::<ethrex_common::types::Log>()),
        );
        for log in &receipt.logs {
            bytes = bytes
                .saturating_add(log.topics.capacity().saturating_mul(32))
                .saturating_add(log.data.len());
        }
        if let Some(frames) = &receipt.frame_receipts {
            bytes = bytes.saturating_add(frames.capacity().saturating_mul(64));
            for frame in frames {
                bytes = bytes.saturating_add(
                    frame
                        .logs
                        .capacity()
                        .saturating_mul(std::mem::size_of::<ethrex_common::types::Log>()),
                );
                for log in &frame.logs {
                    bytes = bytes
                        .saturating_add(log.topics.capacity().saturating_mul(32))
                        .saturating_add(log.data.len());
                }
            }
        }
    }
    if let Some(updates) = account_updates {
        bytes = bytes.saturating_add(
            updates
                .capacity()
                .saturating_mul(std::mem::size_of::<AccountUpdate>()),
        );
        for upd in updates {
            // Account conservatively for retained HashMap bucket allocation even after `.clear()`
            // during account-update merges (capacity * 128 bytes/bucket).
            let storage_slots = upd.added_storage.capacity().max(upd.added_storage.len());
            bytes = bytes
                .saturating_add(128)
                .saturating_add(storage_slots.saturating_mul(128));
            if let Some(code) = &upd.code {
                // Account conservatively for both raw bytecode and jumpdest analysis metadata.
                bytes = bytes.saturating_add(code.code().len().saturating_mul(2));
            }
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::types::{Block, BlockBody, BlockHeader};
    use ethrex_storage::EngineType;

    fn dummy_block_data(number: u64, byte_tag: u8, payload_bytes: usize) -> StreamBlockData {
        let mut header = BlockHeader {
            number,
            timestamp: 1_700_000_000 + number * 12,
            parent_hash: H256::repeat_byte(byte_tag.saturating_sub(1)),
            ..Default::default()
        };
        header.extra_data = bytes::Bytes::from(vec![byte_tag; 4]);
        let (body, receipt) = if payload_bytes > 0 {
            (
                BlockBody {
                    transactions: vec![ethrex_common::types::Transaction::EIP1559Transaction(
                        ethrex_common::types::EIP1559Transaction::default(),
                    )],
                    ..BlockBody::empty()
                },
                vec![Receipt {
                    tx_type: ethrex_common::types::TxType::EIP1559,
                    succeeded: true,
                    cumulative_gas_used: 21_000,
                    logs: vec![ethrex_common::types::Log {
                        address: ethrex_common::Address::repeat_byte(byte_tag),
                        topics: vec![],
                        data: bytes::Bytes::from(vec![0xab; payload_bytes]),
                    }],
                    frame_receipts: None,
                    payer: None,
                }],
            )
        } else {
            (BlockBody::empty(), Vec::new())
        };
        let block = Block::new(header, body);
        StreamBlockData::from_executed(&block, receipt, None).expect("matching tx/receipt count")
    }

    #[test]
    fn ring_eviction_singleton_cap_and_oversized_event_fail_closed() {
        let hub = Arc::new(StreamHub::new(StreamHubConfig {
            buffer_blocks: 3,
            max_subscribers: 4,
            subscriber_queue_capacity: 8,
            max_staged_blocks: 8,
            max_buffer_bytes: 8_192,
            max_staged_bytes: 8_192,
            max_subscriber_queued_bytes: 8_192,
            ..StreamHubConfig::default()
        }));

        for n in 1..=5u64 {
            hub.publish_resolved_commit(vec![Arc::new(dummy_block_data(n, n as u8, 64))]);
        }

        // Only the last 3 blocks (3, 4, 5) remain in the ring.
        assert!(matches!(
            hub.subscribe(Some(2), None),
            Err(StreamSubscribeError::FromBlockOutOfRange {
                requested: 2,
                earliest_buffered: Some(3),
                head: Some(5),
            })
        ));
        // Future height > head + 1 must be rejected fail-closed!
        assert!(matches!(
            hub.subscribe(Some(7), None),
            Err(StreamSubscribeError::FromBlockOutOfRange {
                requested: 7,
                earliest_buffered: Some(3),
                head: Some(5),
            })
        ));
        // Same-height reorg mismatch `(5, wrong_hash)` MUST fail closed with `CatchUpTimeout`!
        assert_eq!(
            hub.subscribe(None, Some((5, H256::repeat_byte(0xff))))
                .err(),
            Some(StreamSubscribeError::CatchUpTimeout)
        );
        // `head + 1` is accepted with empty replay (live-from-next-block).
        let live_next = hub.subscribe(Some(6), None).expect("from head+1");
        assert!(live_next.replayed.is_empty());
        drop(live_next);

        let sub = hub.subscribe(Some(3), None).expect("replay from 3");
        assert_eq!(sub.head_block_number, Some(5));
        assert_eq!(sub.replayed.len(), 3);
        drop(sub);

        // Single commit exceeding `buffer_blocks` (4 > 3) must fail closed (clear ring + evict
        // live subscribers without dispatching oversized transition).
        let mut live = hub.subscribe(None, None).expect("live sub");
        hub.publish_resolved_commit(vec![
            Arc::new(dummy_block_data(6, 6, 0)),
            Arc::new(dummy_block_data(7, 7, 0)),
            Arc::new(dummy_block_data(8, 8, 0)),
            Arc::new(dummy_block_data(9, 9, 0)),
        ]);
        assert!(live.lagged.load(Ordering::Acquire));
        assert!(live.try_recv().is_err());
        assert_eq!(hub.buffered_event_count(), 0);

        // Oversized event (> max_buffer_bytes) must also fail closed and not dispatch.
        let mut live2 = hub.subscribe(None, None).expect("live sub 2");
        hub.publish_resolved_commit(vec![Arc::new(dummy_block_data(10, 10, 16_384))]);
        assert!(live2.lagged.load(Ordering::Acquire));
        assert!(live2.try_recv().is_err());
        assert_eq!(hub.active_subscriber_count(), 0);
        assert_eq!(hub.buffered_event_count(), 0);
    }

    #[test]
    fn replay_preserves_shortening_reorg_without_dropping_or_skipping_seq() {
        let hub = Arc::new(StreamHub::new(StreamHubConfig::default()));
        let a1 = Arc::new(dummy_block_data(1, 0x11, 0));
        let a2 = Arc::new(dummy_block_data(2, 0x12, 0));
        let a3 = Arc::new(dummy_block_data(3, 0x13, 0));
        let b2 = Arc::new(dummy_block_data(2, 0x22, 0));
        let b3 = Arc::new(dummy_block_data(3, 0x23, 0));

        hub.publish_resolved_commit(vec![Arc::clone(&a1), Arc::clone(&a2), Arc::clone(&a3)]);
        hub.publish_resolved_reorg(
            a1.number,
            a1.hash,
            vec![Arc::clone(&a3), Arc::clone(&a2)],
            vec![],
        );
        hub.publish_resolved_commit(vec![Arc::clone(&b2), Arc::clone(&b3)]);

        let sub = hub
            .subscribe(Some(3), Some((b3.number, b3.hash)))
            .expect("replay from 3");
        assert_eq!(sub.replayed.len(), 3);
        assert_eq!(sub.replayed[0].seq(), 1);
        assert_eq!(sub.replayed[1].seq(), 2);
        assert_eq!(sub.replayed[2].seq(), 3);
        match sub.replayed[0].as_ref() {
            StreamEvent::ChainCommitted { blocks, .. } => {
                assert_eq!(blocks.len(), 1);
                assert_eq!(blocks[0].hash, a3.hash);
            }
            _ => panic!("expected sliced ChainCommitted at seq 1"),
        }
        assert!(matches!(
            sub.replayed[1].as_ref(),
            StreamEvent::ChainReorged {
                common_ancestor_number: 1,
                reverted,
                committed,
                ..
            } if reverted.len() == 2 && committed.is_empty()
        ));
        assert!(matches!(
            sub.replayed[2].as_ref(),
            StreamEvent::ChainCommitted { blocks, .. } if blocks.len() == 2 && blocks[1].hash == b3.hash
        ));
    }

    #[test]
    fn staging_cache_bounds_entries_bytes_and_order_metadata_under_churn() {
        let hub = StreamHub::new(StreamHubConfig {
            buffer_blocks: 8,
            max_subscribers: 4,
            subscriber_queue_capacity: 8,
            max_staged_blocks: 4,
            max_buffer_bytes: 64 * 1024,
            max_staged_bytes: 8_192,
            max_subscriber_queued_bytes: 64 * 1024,
            ..StreamHubConfig::default()
        });

        let repeated = dummy_block_data(1, 1, 32);
        let hash = repeated.hash;
        for _ in 0..10_000 {
            hub.stage_block_data(repeated.clone());
            let mut staged = hub.staged.lock().unwrap_or_else(|e| e.into_inner());
            let _ = staged.take(hash);
        }
        {
            let staged = hub.staged.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(staged.entries.len(), 0);
            assert!(
                staged.order.len() <= 16,
                "order metadata must remain strictly bounded, got {}",
                staged.order.len()
            );
        }

        hub.stage_block_data(dummy_block_data(4, 4, 16_384));
        {
            let staged = hub.staged.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(staged.entries.len(), 0);
            assert_eq!(staged.total_bytes, 0);
        }
    }

    #[test]
    fn cleared_storage_map_capacity_is_charged_conservatively() {
        let mut upd = AccountUpdate::new(Address::repeat_byte(0x77));
        upd.added_storage.reserve(4096);
        upd.added_storage.clear();
        assert_eq!(upd.added_storage.len(), 0);
        assert!(upd.added_storage.capacity() >= 4096);

        let block = Block::new(BlockHeader::default(), BlockBody::empty());
        let data = StreamBlockData::from_executed(&block, Vec::new(), Some(vec![upd]))
            .expect("empty block valid");
        assert!(
            data.estimated_bytes >= 4096 * 128,
            "cleared HashMap capacity must still be charged conservatively, got {}",
            data.estimated_bytes
        );

        // Mismatched receipt vs transaction cardinality MUST return `None` (P2-05).
        let mismatch_receipt = vec![Receipt {
            tx_type: ethrex_common::types::TxType::EIP1559,
            succeeded: true,
            cumulative_gas_used: 21_000,
            logs: Vec::new(),
            frame_receipts: None,
            payer: None,
        }];
        assert!(
            StreamBlockData::from_executed(&block, mismatch_receipt, None).is_none(),
            "from_executed must reject mismatched receipt/transaction cardinality"
        );

        // Empty no-op reorg MUST NOT enter the replay ring (P2-02).
        let hub = Arc::new(StreamHub::new(StreamHubConfig::default()));
        hub.publish_resolved_reorg(0, H256::zero(), Vec::new(), Vec::new());
        let sub = hub.subscribe(None, None).expect("subscribe");
        assert!(sub.replayed.is_empty());
        assert_eq!(sub.head_block_number, None);
    }

    #[tokio::test]
    async fn async_dispatcher_reconciles_overflow_once_and_preserves_post_overflow_replay() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let hub = Arc::new(StreamHub::new(StreamHubConfig {
            buffer_blocks: 16,
            max_subscribers: 4,
            subscriber_queue_capacity: 8,
            ingest_queue_capacity: 1,
            ..StreamHubConfig::default()
        }));

        // Fill the 1-slot queue with transition #1 and overflow transition #2 BEFORE starting the
        // actual asynchronous `run_dispatcher`.
        let b1 = dummy_block_data(1, 1, 0);
        let b2 = dummy_block_data(2, 2, 0);
        let b3 = dummy_block_data(3, 3, 0);
        let h1 = b1.hash;
        let h2 = b2.hash;
        let h3 = b3.hash;
        hub.stage_block_data(b1);
        hub.stage_block_data(b2);
        hub.stage_block_data(b3);

        hub.enqueue_transition(PendingStreamTransition::Commit {
            expected_prev_head: None,
            committed: vec![(1, h1)],
        });
        hub.enqueue_transition(PendingStreamTransition::Commit {
            expected_prev_head: Some((1, h1)),
            committed: vec![(2, h2)],
        });
        assert!(hub.has_overflow.load(Ordering::Acquire));

        let cancel = CancellationToken::new();
        let disp = tokio::spawn(Arc::clone(&hub).run_dispatcher(store.clone(), cancel.clone()));

        hub.wait_until_caught_up(Duration::from_secs(2))
            .await
            .expect("dispatcher must reconcile overflow cleanly");
        assert!(!hub.has_overflow.load(Ordering::Acquire));
        assert_eq!(hub.processed_ingest_seq.load(Ordering::Acquire), 2);
        assert_eq!(hub.buffered_event_count(), 0);

        // Now enqueue post-overflow transition #3 and verify it populates the replay ring cleanly
        // without being erased by a re-observed overflow watermark (regression for R3-P1-01).
        hub.enqueue_transition(PendingStreamTransition::Commit {
            expected_prev_head: Some((2, h2)),
            committed: vec![(3, h3)],
        });
        hub.wait_until_caught_up(Duration::from_secs(2))
            .await
            .expect("dispatcher processes post-overflow transition #3");
        assert_eq!(hub.buffered_event_count(), 1);
        let sub = hub
            .subscribe(Some(3), Some((3, h3)))
            .expect("post-overflow block 3 replayable");
        assert_eq!(sub.replayed.len(), 1);
        drop(sub);

        // Now enqueue a burst of 4 transitions on the 1-slot queue to exercise a pending
        // post-overflow transition racing a second overflow, followed by a clean post-overflow
        // commit that must remain replayable.
        for n in 4..=7u64 {
            let b = dummy_block_data(n, n as u8, 0);
            let h = b.hash;
            hub.stage_block_data(b);
            hub.enqueue_transition(PendingStreamTransition::Commit {
                expected_prev_head: None,
                committed: vec![(n, h)],
            });
        }
        hub.wait_until_caught_up(Duration::from_secs(2))
            .await
            .expect("dispatcher must reconcile chained overflows cleanly");

        let b8 = dummy_block_data(8, 8, 0);
        let h8 = b8.hash;
        hub.stage_block_data(b8);
        hub.enqueue_transition(PendingStreamTransition::Commit {
            expected_prev_head: None,
            committed: vec![(8, h8)],
        });
        hub.wait_until_caught_up(Duration::from_secs(2))
            .await
            .expect("dispatcher processes clean block 8 after chained overflows");
        let sub8 = hub
            .subscribe(Some(8), Some((8, h8)))
            .expect("block 8 replayable after chained overflows");
        assert_eq!(sub8.replayed.len(), 1);
        drop(sub8);

        cancel.cancel();
        disp.await.expect("dispatcher join");
    }

    #[tokio::test]
    async fn pending_post_overflow_transition_is_discarded_when_second_overflow_supersedes_it() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let hub = Arc::new(StreamHub::new(StreamHubConfig {
            buffer_blocks: 16,
            max_subscribers: 4,
            subscriber_queue_capacity: 8,
            ingest_queue_capacity: 1,
            ..StreamHubConfig::default()
        }));
        let mut rx = hub
            .ingest_rx
            .lock()
            .unwrap()
            .take()
            .expect("ingest_rx available");

        let b5 = dummy_block_data(5, 5, 0);
        let b6 = dummy_block_data(6, 6, 0);
        let h5 = b5.hash;
        let h6 = b6.hash;
        hub.stage_block_data(b5);
        hub.stage_block_data(b6);

        // Deterministically inject the exact interleaving: a pending post-overflow transition
        // (seq 5) while a newer overflow watermark (seq 6) is already present!
        {
            let mut wm = hub.overflow_watermark.lock().unwrap();
            *wm = Some(OverflowWatermark {
                seq: 6,
                last_head: Some((6, h6)),
                indeterminate: false,
            });
            hub.has_overflow.store(true, Ordering::Release);
        }
        hub.reconcile_overflow_with_item_async(
            &mut rx,
            &store,
            Some((
                5,
                PendingStreamTransition::Commit {
                    expected_prev_head: None,
                    committed: vec![(5, h5)],
                },
            )),
        )
        .await;

        // Seq 5 MUST be discarded (not repopulating the ring), seq 6 reconciled, head = 6!
        assert!(!hub.has_overflow.load(Ordering::Acquire));
        assert_eq!(hub.processed_ingest_seq.load(Ordering::Acquire), 6);
        assert_eq!(hub.buffered_event_count(), 0);
        let sub = hub
            .subscribe(None, Some((6, h6)))
            .expect("head reconciled to 6");
        assert_eq!(sub.head_block_number, Some(6));
    }

    #[test]
    fn sticky_indeterminate_latch_survives_earlier_queued_commit_and_stalled_dispatcher() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let hub = Arc::new(StreamHub::new(StreamHubConfig::default()));
        let b1 = dummy_block_data(1, 1, 0);
        let b2 = dummy_block_data(2, 2, 0);
        let h1 = b1.hash;
        let h2 = b2.hash;
        hub.stage_block_data(b1);
        hub.stage_block_data(b2);
        hub.publish_resolved_commit(vec![Arc::new(dummy_block_data(1, 1, 0))]);
        let sub = hub.subscribe(None, Some((1, h1))).expect("live sub");

        // Enqueue `Indeterminate` BEFORE an earlier FCU's confirmed commit callback runs, AND
        // verify `subscribe` rejects immediately even before the dispatcher drains!
        hub.enqueue_indeterminate_invalidation();
        assert!(hub.is_indeterminate());
        assert_eq!(
            hub.subscribe(None, None).err(),
            Some(StreamSubscribeError::CanonicalStateIndeterminate)
        );

        hub.enqueue_transition(PendingStreamTransition::Commit {
            expected_prev_head: Some((1, h1)),
            committed: vec![(2, h2)],
        });
        hub.drain_pending(&store);

        // Sticky indeterminate latch MUST remain set and NEVER be cleared by the queued commit.
        assert!(hub.is_indeterminate());
        assert!(sub.lagged.load(Ordering::Acquire));
        assert_eq!(hub.buffered_event_count(), 0);
        assert_eq!(
            hub.subscribe(None, None).err(),
            Some(StreamSubscribeError::CanonicalStateIndeterminate)
        );
    }

    #[test]
    fn indeterminate_state_clears_head_evicts_subscribers_and_refuses_subscribe() {
        let hub = Arc::new(StreamHub::new(StreamHubConfig::default()));
        let b1 = Arc::new(dummy_block_data(1, 1, 0));
        hub.publish_resolved_commit(vec![Arc::clone(&b1)]);
        let sub = hub
            .subscribe(None, Some((b1.number, b1.hash)))
            .expect("live sub");

        hub.mark_indeterminate("ambiguous durable commit");
        assert!(sub.lagged.load(Ordering::Acquire));
        assert_eq!(hub.buffered_event_count(), 0);
        assert_eq!(
            hub.subscribe(None, None).err(),
            Some(StreamSubscribeError::CanonicalStateIndeterminate)
        );
    }

    #[tokio::test]
    async fn wait_until_caught_up_fails_closed_when_dispatcher_stalled() {
        let hub = Arc::new(StreamHub::new(StreamHubConfig::default()));
        hub.enqueue_transition(PendingStreamTransition::Invalidate {
            new_head: Some((1, H256::repeat_byte(1))),
            reason: "pending test transition",
        });
        assert_eq!(
            hub.wait_until_caught_up(Duration::from_millis(30)).await,
            Err(StreamSubscribeError::CatchUpTimeout)
        );
    }

    #[test]
    fn concurrent_publish_and_recv_byte_accounting_returns_to_zero() {
        let hub = Arc::new(StreamHub::new(StreamHubConfig {
            buffer_blocks: 256,
            max_subscribers: 4,
            subscriber_queue_capacity: 256,
            max_buffer_bytes: 16 * 1024 * 1024,
            max_staged_bytes: 16 * 1024 * 1024,
            max_subscriber_queued_bytes: 16 * 1024 * 1024,
            ..StreamHubConfig::default()
        }));
        let mut sub = hub.subscribe(None, None).expect("sub");

        let hub_pub = Arc::clone(&hub);
        let producer_done = Arc::new(AtomicBool::new(false));
        let producer_done_bg = Arc::clone(&producer_done);
        let producer = std::thread::spawn(move || {
            for n in 1..=200u64 {
                hub_pub.publish_resolved_commit(vec![Arc::new(dummy_block_data(
                    n,
                    (n % 250) as u8 + 1,
                    128,
                ))]);
            }
            producer_done_bg.store(true, Ordering::Release);
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut received = 0usize;
        while received < 200 {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for event {received}/200 (producer_done={})",
                producer_done.load(Ordering::Acquire)
            );
            match sub.try_recv() {
                Ok(_) => received += 1,
                Err(mpsc::error::TryRecvError::Empty) => std::thread::yield_now(),
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    panic!("subscriber unexpectedly disconnected after {received} events")
                }
            }
        }
        producer.join().expect("producer join");
        assert!(!sub.lagged.load(Ordering::Acquire));
        assert_eq!(
            sub.queued_bytes(),
            0,
            "pre-reserved queued_bytes must return strictly to 0 after draining"
        );
    }

    #[test]
    fn subscribe_drop_releases_slot_and_lagged_subscriber_eviction_isolates_healthy() {
        let hub = Arc::new(StreamHub::new(StreamHubConfig {
            buffer_blocks: 16,
            max_subscribers: 2,
            subscriber_queue_capacity: 2,
            max_staged_blocks: 8,
            max_buffer_bytes: 64 * 1024,
            max_staged_bytes: 64 * 1024,
            max_subscriber_queued_bytes: 64 * 1024,
            ..StreamHubConfig::default()
        }));

        let slow = hub.subscribe(None, None).expect("sub 1");
        let mut fast = hub.subscribe(None, None).expect("sub 2");
        assert!(matches!(
            hub.subscribe(None, None),
            Err(StreamSubscribeError::MaxSubscribersReached { max_subscribers: 2 })
        ));

        for n in 1..=4u64 {
            hub.publish_resolved_commit(vec![Arc::new(dummy_block_data(n, n as u8, 32))]);
            let ev = fast.try_recv().expect("fast receives every event");
            assert_eq!(ev.seq(), n);
        }

        assert!(slow.lagged.load(Ordering::Acquire));
        let sub3 = hub
            .subscribe(None, None)
            .expect("slot freed after lag eviction");
        drop(slow);
        drop(fast);
        drop(sub3);
        assert_eq!(hub.active_subscriber_count(), 0);
    }

    #[test]
    fn per_subscriber_byte_cap_evicts_slow_subscriber_before_event_count_cap() {
        let hub = Arc::new(StreamHub::new(StreamHubConfig {
            buffer_blocks: 16,
            max_subscribers: 4,
            subscriber_queue_capacity: 64,
            max_staged_blocks: 8,
            max_buffer_bytes: 64 * 1024,
            max_staged_bytes: 64 * 1024,
            max_subscriber_queued_bytes: 2_048,
            ..StreamHubConfig::default()
        }));

        let slow = hub.subscribe(None, None).expect("slow sub");
        let mut fast = hub.subscribe(None, None).expect("fast sub");
        for n in 1..=5u64 {
            hub.publish_resolved_commit(vec![Arc::new(dummy_block_data(n, n as u8, 600))]);
            let _ = fast.try_recv().expect("fast drains promptly");
        }
        assert!(
            slow.lagged.load(Ordering::Acquire),
            "byte cap must evict slow subscriber well before 64-event queue fills"
        );
        assert!(!fast.lagged.load(Ordering::Acquire));
    }
}
