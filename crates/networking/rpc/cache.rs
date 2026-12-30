//! Block, receipt, transaction and trace results kept serialized, so a block, a block's
//! receipts, one of its transactions or a trace asked for again are answered from memory,
//! for any request id, without reading, decoding, executing or serializing anything; each
//! block's fee history fields, so a fee history over blocks seen before reads nothing; and
//! what a log scan reads of each block, its header's logs bloom and its logs, so a scan
//! over blocks seen before reads nothing either. Each block's logs are summarized too, in a
//! few kilobytes, so a scan whose filter matches none of them answers it without its logs
//! long after the logs themselves are evicted.
//!
//! Entries are keyed by block hash. A hash fixes the block's header and body, and with
//! them its receipts, so a reorg changes which hash a block number resolves to but never
//! what a hash holds, and no entry can go stale. Only results the cold path served are
//! kept, and while the node runs it never deletes the body or the receipts of a block (a
//! forkchoice update drops canonical-number entries only, and history is only ever
//! backfilled), so a cached result is served exactly when the cold path would serve it.
//!
//! A transaction's location (its block's number and hash, and its index there) is the one
//! entry not fixed by a hash: a reorg can take its block off the canonical chain. It is
//! served only while the store still holds its block hash canonical at its number, and
//! looked up again otherwise.
//!
//! A block trace is keyed by the block hash and every tracer option that changes its
//! output, and a transaction trace by those and the transaction's hash. Re-executing a
//! block from its parent's state with the same tracer always gives the same result, so
//! only the time a request allows and how far back it lets the state be rebuilt are left
//! out: a trace kept answers any request for it, however short its timeout. Only complete
//! traces are kept, never a failed, timed-out or cancelled one.
//!
//! Each cache is held to a byte budget split into shards, each evicting its least recently
//! used results first; a result larger than a shard's part of the budget is served but not
//! kept. Requests for a result already being built wait for that build instead of starting
//! their own, and the builds themselves run off the async workers, a bounded number at once.

use std::{
    collections::HashMap,
    future::Future,
    hash::{BuildHasher, Hash, RandomState},
    ops::Range,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use bytes::Bytes;
use ethereum_types::Bloom;
use ethrex_common::{
    Address, H256, U256,
    types::{BlockHash, BlockHeader, BlockNumber, Log},
};
use lru::LruCache;
use rayon::prelude::*;
use serde::Serialize;
use tokio::sync::{OnceCell, OwnedSemaphorePermit, Semaphore};

use crate::utils::RpcErr;

/// Shards each cache is split into.
const SHARDS: usize = 16;
/// Byte budget of the serialized blocks, hydrated or not.
const BLOCK_CACHE_BYTES: usize = 128 * 1024 * 1024;
/// Byte budget of the serialized block receipts: a mainnet block's take about 0.8 MiB, so
/// this keeps the receipts of some 300 recent blocks.
const RECEIPTS_CACHE_BYTES: usize = 256 * 1024 * 1024;
/// Byte budget of the serialized block traces: a mainnet block's `prestateTracer` trace in
/// diff mode takes about 8 MiB, so this keeps some 30 of them.
const TRACE_CACHE_BYTES: usize = 256 * 1024 * 1024;
/// Shards the trace cache is split into: fewer than the others', so a trace of up to an
/// eighth of the budget can be kept.
const TRACE_CACHE_SHARDS: usize = 8;
/// Byte budget of the serialized transaction traces: a shard's share, 4 MiB, holds a
/// typical `callTracer` or `prestateTracer` trace of one transaction many times over.
const TX_TRACE_CACHE_BYTES: usize = 32 * 1024 * 1024;
/// Shards the transaction trace cache is split into, as many as the block trace cache's.
const TX_TRACE_CACHE_SHARDS: usize = 8;
/// Byte budget of the serialized transactions: a few hundred bytes each, so this keeps
/// those of some hundreds of recent blocks.
const TX_CACHE_BYTES: usize = 16 * 1024 * 1024;
/// Byte budget of the per-block fee history fields: some tens of bytes per block, and
/// eight per transaction once its rewards are asked for.
const FEE_HISTORY_CACHE_BYTES: usize = 16 * 1024 * 1024;
/// Byte budget of the serialized single-transaction receipts: about a kilobyte each, so
/// this keeps some ten thousand of them.
const TX_RECEIPT_CACHE_BYTES: usize = 16 * 1024 * 1024;
/// Byte budget of the transaction locations: about two hundred bytes each with their
/// overhead, so this keeps some forty thousand of them.
const TX_LOCATION_CACHE_BYTES: usize = 8 * 1024 * 1024;
/// Byte budget of the log headers: some four hundred bytes each with their overhead, so
/// this keeps those of some ten thousand blocks.
const LOG_HEADER_CACHE_BYTES: usize = 4 * 1024 * 1024;
/// Byte budget of the blocks' logs: a busy mainnet block's take a few hundred kilobytes,
/// so this keeps those of a few hundred blocks.
const BLOCK_LOGS_CACHE_BYTES: usize = 48 * 1024 * 1024;
/// Byte budget of the blocks' log summaries: four bytes per address and topic a block
/// logs, some thousands of them for a busy mainnet block, so this keeps the summaries of
/// thousands of blocks, many times the blocks whose logs are kept.
const LOG_SUMMARY_CACHE_BYTES: usize = 32 * 1024 * 1024;
/// Most fingerprints a block's log summary is built from, repeats included: as many as one
/// shard of the summaries' cache holds, past which no summary of the block is kept.
const MAX_LOG_SUMMARY_FINGERPRINTS: usize =
    LOG_SUMMARY_CACHE_BYTES / SHARDS / std::mem::size_of::<u32>();
/// Bytes charged per entry beyond its result: the key, the LRU node and its table slot.
const ENTRY_OVERHEAD: usize = 128;
/// Fewest transactions for which a build recovers senders and builds results in parallel.
/// Below it, waking the build pool's threads costs more than the work it would share.
pub(crate) const PARALLEL_BUILD_MIN_TXS: usize = 32;

/// The serialized results of `eth_getBlockByNumber`, `eth_getBlockByHash`,
/// `eth_getBlockReceipts`, `eth_getTransactionReceipt`, `eth_getTransactionByHash`,
/// `eth_getTransactionByBlockNumberAndIndex`, `eth_getTransactionByBlockHashAndIndex`,
/// `debug_traceBlockByNumber`, `debug_traceBlockByHash` and `debug_traceTransaction`, and
/// the per-block fields of `eth_feeHistory`. See the module docs.
pub struct RpcResultCache {
    blocks: ByteBoundedCache<(BlockHash, bool), Bytes>,
    receipts: ByteBoundedCache<BlockHash, Arc<BlockReceiptsJson>>,
    traces: ByteBoundedCache<TraceCacheKey, Bytes>,
    tx_traces: ByteBoundedCache<TxTraceCacheKey, Bytes>,
    /// Each transaction serialized as the transaction getters answer it, by its block's
    /// hash and its index there.
    transactions: ByteBoundedCache<(BlockHash, usize), Bytes>,
    /// Each transaction's receipt serialized as `eth_getTransactionReceipt` answers it, by
    /// its block's hash and its index there, for receipts of blocks whose receipts are not
    /// all kept.
    tx_receipts: ByteBoundedCache<(BlockHash, usize), Bytes>,
    /// Where each transaction looked up by hash was found: its block's number and hash, and
    /// its index there. See the module docs.
    tx_locations: ByteBoundedCache<H256, TxLocation>,
    fee_history: ByteBoundedCache<BlockHash, Arc<FeeHistoryBlockEntry>>,
    /// What a log scan reads of each block's header, by the block's hash.
    log_headers: ByteBoundedCache<BlockHash, LogHeader>,
    /// Each block's logs, by its hash, for blocks whose receipts are all stored.
    block_logs: ByteBoundedCache<BlockHash, Arc<BlockLogs>>,
    /// A summary of each block's logs, by its hash, for blocks whose receipts are all
    /// stored.
    log_summaries: ByteBoundedCache<BlockHash, Arc<BlockLogSummary>>,
    /// Blocks a log summary ruled out, counted so tests can tell that scans used them.
    #[cfg(test)]
    summary_rejections: std::sync::atomic::AtomicUsize,
    /// Run around each header run of a log scan reading through this cache, so tests can
    /// move the chain between runs.
    #[cfg(test)]
    header_run_hook: std::sync::Mutex<Option<HeaderRunHook>>,
    block_builds: SingleFlight<(BlockHash, bool), Outcome<Bytes>>,
    receipt_builds: SingleFlight<BlockHash, Outcome<Arc<BlockReceiptsJson>>>,
    trace_builds: SingleFlight<TraceCacheKey, Bytes>,
    tx_trace_builds: SingleFlight<TxTraceCacheKey, Bytes>,
    /// Bounds the single-block builds running at once (a block, its receipts, a
    /// transaction), so they cannot take more threads than the node has cores. Permits are
    /// owned, so a build's blocking work keeps its permit until it ends, even once the
    /// request that started it is gone.
    build_permits: Arc<Semaphore>,
    /// Bounds the scans over many blocks running at once (`eth_getLogs`, `eth_feeHistory`),
    /// with permits apart from the single-block builds', so scans never wait for a permit
    /// behind block reads nor block reads behind scans. A block read without full
    /// transactions is built off the build pool and never waits behind a scan at all; one
    /// with them still shares the build pool's threads with scans, which bound the cores
    /// all RPC reads and builds take. Owned like the build permits.
    scan_permits: Arc<Semaphore>,
}

impl std::fmt::Debug for RpcResultCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RpcResultCache").finish_non_exhaustive()
    }
}

impl Default for RpcResultCache {
    fn default() -> Self {
        Self::new(BLOCK_CACHE_BYTES, RECEIPTS_CACHE_BYTES, TRACE_CACHE_BYTES)
    }
}

impl RpcResultCache {
    fn new(block_bytes: usize, receipt_bytes: usize, trace_bytes: usize) -> Self {
        Self::with_block_logs_bytes(
            block_bytes,
            receipt_bytes,
            trace_bytes,
            BLOCK_LOGS_CACHE_BYTES,
        )
    }

    /// The default cache, with no room for the blocks' logs, so log scans fall back on the
    /// log summaries alone.
    #[cfg(test)]
    pub(crate) fn without_block_logs() -> Self {
        Self::with_block_logs_bytes(
            BLOCK_CACHE_BYTES,
            RECEIPTS_CACHE_BYTES,
            TRACE_CACHE_BYTES,
            0,
        )
    }

    fn with_block_logs_bytes(
        block_bytes: usize,
        receipt_bytes: usize,
        trace_bytes: usize,
        block_logs_bytes: usize,
    ) -> Self {
        let cores = std::thread::available_parallelism().map_or(4, |cores| cores.get());
        Self {
            blocks: ByteBoundedCache::new(block_bytes),
            receipts: ByteBoundedCache::new(receipt_bytes),
            traces: ByteBoundedCache::with_shards(trace_bytes, TRACE_CACHE_SHARDS),
            tx_traces: ByteBoundedCache::with_shards(TX_TRACE_CACHE_BYTES, TX_TRACE_CACHE_SHARDS),
            transactions: ByteBoundedCache::new(TX_CACHE_BYTES),
            tx_receipts: ByteBoundedCache::new(TX_RECEIPT_CACHE_BYTES),
            tx_locations: ByteBoundedCache::new(TX_LOCATION_CACHE_BYTES),
            fee_history: ByteBoundedCache::new(FEE_HISTORY_CACHE_BYTES),
            log_headers: ByteBoundedCache::new(LOG_HEADER_CACHE_BYTES),
            block_logs: ByteBoundedCache::new(block_logs_bytes),
            log_summaries: ByteBoundedCache::new(LOG_SUMMARY_CACHE_BYTES),
            #[cfg(test)]
            summary_rejections: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            header_run_hook: std::sync::Mutex::new(None),
            block_builds: SingleFlight::default(),
            receipt_builds: SingleFlight::default(),
            trace_builds: SingleFlight::default(),
            tx_trace_builds: SingleFlight::default(),
            build_permits: Arc::new(Semaphore::new(cores)),
            scan_permits: Arc::new(Semaphore::new(cores)),
        }
    }

    /// The serialized block `hash`, with full transactions if `hydrated`, from the cache or
    /// from `build`. `None` (block not found) is not kept.
    pub(crate) async fn block(
        &self,
        hash: BlockHash,
        hydrated: bool,
        build: impl Future<Output = Result<Option<Bytes>, RpcErr>>,
    ) -> Result<Option<Bytes>, RpcErr> {
        get_or_build(
            &self.blocks,
            &self.block_builds,
            (hash, hydrated),
            build,
            |json| json.len(),
        )
        .await
    }

    /// The serialized block `hash`, with full transactions if `hydrated`, if kept.
    pub(crate) fn cached_block(&self, hash: &BlockHash, hydrated: bool) -> Option<Bytes> {
        self.blocks.get(&(*hash, hydrated))
    }

    /// The serialized receipts of block `hash`, if kept.
    pub(crate) fn cached_receipts(&self, hash: &BlockHash) -> Option<Arc<BlockReceiptsJson>> {
        self.receipts.get(hash)
    }

    /// The serialized receipts of block `hash`, from the cache or from `build`. `None`
    /// (block not found) is not kept.
    pub(crate) async fn block_receipts(
        &self,
        hash: BlockHash,
        build: impl Future<Output = Result<Option<Arc<BlockReceiptsJson>>, RpcErr>>,
    ) -> Result<Option<Arc<BlockReceiptsJson>>, RpcErr> {
        get_or_build(&self.receipts, &self.receipt_builds, hash, build, |json| {
            json.weight()
        })
        .await
    }

    /// The serialized block trace kept for `key`, if any.
    pub(crate) fn cached_trace(&self, key: &TraceCacheKey) -> Option<Bytes> {
        self.traces.get(key)
    }

    /// The serialized block trace for `key`, from the cache or from `build`, kept once
    /// built, for a request that has until `deadline`.
    ///
    /// Requests for a trace being built wait for that build. Only a build that succeeds is
    /// shared and kept: one that fails, times out or is dropped answers its own request
    /// alone, and a request waiting on it builds the trace in its place. A request waiting
    /// on another's build gives up at its deadline with `timed_out`, leaving the build to
    /// run on; a request building the trace itself is held to its deadline by `build`.
    pub(crate) async fn block_trace(
        &self,
        key: TraceCacheKey,
        deadline: Instant,
        timed_out: impl FnOnce() -> RpcErr,
        build: impl Future<Output = Result<Bytes, RpcErr>>,
    ) -> Result<Bytes, RpcErr> {
        get_or_build_by_deadline(
            &self.traces,
            &self.trace_builds,
            key,
            deadline,
            timed_out,
            build,
        )
        .await
    }

    /// The serialized transaction trace kept for `key`, if any.
    pub(crate) fn cached_transaction_trace(&self, key: &TxTraceCacheKey) -> Option<Bytes> {
        self.tx_traces.get(key)
    }

    /// The serialized transaction trace for `key`, from the cache or from `build`, kept
    /// once built, as [`Self::block_trace`] keeps a block trace: only a build that succeeds
    /// is shared and kept, and a request waiting on another's build gives up at its own
    /// `deadline`.
    pub(crate) async fn transaction_trace(
        &self,
        key: TxTraceCacheKey,
        deadline: Instant,
        timed_out: impl FnOnce() -> RpcErr,
        build: impl Future<Output = Result<Bytes, RpcErr>>,
    ) -> Result<Bytes, RpcErr> {
        get_or_build_by_deadline(
            &self.tx_traces,
            &self.tx_trace_builds,
            key,
            deadline,
            timed_out,
            build,
        )
        .await
    }

    /// The serialized transaction at `index` of block `block_hash`, if kept.
    pub(crate) fn cached_transaction(&self, block_hash: &BlockHash, index: usize) -> Option<Bytes> {
        self.transactions.get(&(*block_hash, index))
    }

    /// How many serialized transactions are kept.
    #[cfg(test)]
    pub(crate) fn kept_transactions(&self) -> usize {
        self.transactions
            .shards
            .iter()
            .map(|shard| shard.lock().map_or(0, |shard| shard.entries.len()))
            .sum()
    }

    /// Keeps `json`, the serialized transaction at `index` of block `block_hash`.
    pub(crate) fn insert_transaction(&self, block_hash: BlockHash, index: usize, json: Bytes) {
        let size = json.len();
        self.transactions.insert((block_hash, index), json, size);
    }

    /// The serialized receipt of the transaction at `index` of block `block_hash`, if kept.
    pub(crate) fn cached_tx_receipt(&self, block_hash: &BlockHash, index: usize) -> Option<Bytes> {
        self.tx_receipts.get(&(*block_hash, index))
    }

    /// Keeps `json`, the serialized receipt of the transaction at `index` of block
    /// `block_hash`.
    pub(crate) fn insert_tx_receipt(&self, block_hash: BlockHash, index: usize, json: Bytes) {
        let size = json.len();
        self.tx_receipts.insert((block_hash, index), json, size);
    }

    /// Where transaction `tx_hash` was last found, if kept. The block found may have left
    /// the canonical chain since: see [`TxLocation`].
    pub(crate) fn cached_tx_location(&self, tx_hash: &H256) -> Option<TxLocation> {
        self.tx_locations.get(tx_hash)
    }

    /// Keeps `location`, where transaction `tx_hash` was found, in place of any kept before.
    pub(crate) fn insert_tx_location(&self, tx_hash: H256, location: TxLocation) {
        self.tx_locations
            .insert(tx_hash, location, std::mem::size_of::<TxLocation>());
    }

    /// Forgets where transaction `tx_hash` was found.
    pub(crate) fn remove_tx_location(&self, tx_hash: &H256) {
        self.tx_locations.remove(tx_hash);
    }

    /// How many serialized transaction receipts are kept.
    #[cfg(test)]
    pub(crate) fn kept_tx_receipts(&self) -> usize {
        self.tx_receipts
            .shards
            .iter()
            .map(|shard| shard.lock().map_or(0, |shard| shard.entries.len()))
            .sum()
    }

    /// The fee history fields of block `hash`, if kept.
    pub(crate) fn cached_fee_history(&self, hash: &BlockHash) -> Option<Arc<FeeHistoryBlockEntry>> {
        self.fee_history.get(hash)
    }

    /// Keeps `entry`, the fee history fields of block `hash`, in place of any kept before.
    pub(crate) fn insert_fee_history(&self, hash: BlockHash, entry: Arc<FeeHistoryBlockEntry>) {
        let size = entry.weight();
        self.fee_history.insert(hash, entry, size);
    }

    /// What a log scan reads of block `hash`'s header, if kept.
    pub(crate) fn cached_log_header(&self, hash: &BlockHash) -> Option<LogHeader> {
        self.log_headers.get(hash)
    }

    /// Keeps what a log scan reads of `header`, the header of block `hash`.
    pub(crate) fn insert_log_header(&self, hash: BlockHash, header: &BlockHeader) {
        let entry = LogHeader {
            timestamp: header.timestamp,
            logs_bloom: header.logs_bloom,
        };
        self.log_headers
            .insert(hash, entry, std::mem::size_of::<LogHeader>());
    }

    /// The logs of block `hash`, if kept.
    pub(crate) fn cached_block_logs(&self, hash: &BlockHash) -> Option<Arc<BlockLogs>> {
        self.block_logs.get(hash)
    }

    /// Keeps `logs`, the logs of block `hash`, whose receipts are all stored.
    pub(crate) fn insert_block_logs(&self, hash: BlockHash, logs: Arc<BlockLogs>) {
        let size = logs.weight();
        self.block_logs.insert(hash, logs, size);
    }

    /// The summary of block `hash`'s logs, if kept.
    pub(crate) fn cached_log_summary(&self, hash: &BlockHash) -> Option<Arc<BlockLogSummary>> {
        self.log_summaries.get(hash)
    }

    /// Keeps `summary`, the summary of the logs of block `hash`, whose receipts are all
    /// stored.
    pub(crate) fn insert_log_summary(&self, hash: BlockHash, summary: BlockLogSummary) {
        let size = summary.weight();
        self.log_summaries.insert(hash, Arc::new(summary), size);
    }

    /// Counts a block a log summary ruled out.
    #[cfg(test)]
    pub(crate) fn note_summary_rejection(&self) {
        self.summary_rejections
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Blocks log summaries ruled out so far.
    #[cfg(test)]
    pub(crate) fn summary_rejections(&self) -> usize {
        self.summary_rejections
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Sets the hook run around each header run of the log scans reading through this
    /// cache.
    #[cfg(test)]
    pub(crate) fn set_header_run_hook(&self, hook: HeaderRunHook) {
        *self
            .header_run_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(hook);
    }

    /// The hook run around each header run, if set.
    #[cfg(test)]
    pub(crate) fn header_run_hook(&self) -> Option<HeaderRunHook> {
        self.header_run_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Waits for a turn to build a single-block result.
    pub(crate) async fn build_permit(&self) -> Result<OwnedSemaphorePermit, RpcErr> {
        Arc::clone(&self.build_permits)
            .acquire_owned()
            .await
            .map_err(|error| RpcErr::Internal(error.to_string()))
    }

    /// Waits for a turn to scan many blocks.
    pub(crate) async fn scan_permit(&self) -> Result<OwnedSemaphorePermit, RpcErr> {
        Arc::clone(&self.scan_permits)
            .acquire_owned()
            .await
            .map_err(|error| RpcErr::Internal(error.to_string()))
    }

    /// Build permits free now.
    #[cfg(test)]
    pub(crate) fn available_build_permits(&self) -> usize {
        self.build_permits.available_permits()
    }

    /// Scan permits free now.
    #[cfg(test)]
    pub(crate) fn available_scan_permits(&self) -> usize {
        self.scan_permits.available_permits()
    }

    /// Takes every build permit, as builds that never end would.
    #[cfg(test)]
    pub(crate) fn take_all_build_permits(&self) -> tokio::sync::SemaphorePermit<'_> {
        let all = u32::try_from(self.build_permits.available_permits()).unwrap_or(u32::MAX);
        self.build_permits
            .try_acquire_many(all)
            .expect("no build permit is taken yet")
    }

    /// Takes every scan permit, as scans that never end would.
    #[cfg(test)]
    pub(crate) fn take_all_scan_permits(&self) -> tokio::sync::SemaphorePermit<'_> {
        let all = u32::try_from(self.scan_permits.available_permits()).unwrap_or(u32::MAX);
        self.scan_permits
            .try_acquire_many(all)
            .expect("no scan permit is taken yet")
    }
}

/// Where a transaction is: its block's number and hash, and its index there. Kept by the
/// transaction's hash, it stays right only while that block is canonical at that number.
pub(crate) type TxLocation = (BlockNumber, BlockHash, u64);

/// What a block trace's output depends on besides the state it runs on: the block, whose
/// hash fixes its transactions and its parent's state, and the tracer with every option
/// that changes what it writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct TraceCacheKey {
    pub(crate) block: BlockHash,
    pub(crate) tracer: TracerCacheSpec,
}

/// What a transaction trace's output depends on besides the state it runs on: the block it
/// is in, whose hash fixes its parent's state and the transactions run before it, the
/// transaction, and the tracer with every option that changes what it writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct TxTraceCacheKey {
    pub(crate) block: BlockHash,
    pub(crate) tx_hash: H256,
    pub(crate) tracer: TracerCacheSpec,
}

/// What a log scan reads of a block's header besides its hash: its timestamp, which its
/// logs report, and its logs bloom, which tells whether its logs need reading.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LogHeader {
    pub(crate) timestamp: u64,
    pub(crate) logs_bloom: Bloom,
}

/// The logs of a block whose receipts are all stored, as a log scan reads them: every log
/// of its successful receipts, and the hashes of its transactions as scans need them.
#[derive(Debug)]
pub(crate) struct BlockLogs {
    /// The block's transactions, as many as its stored receipts.
    pub(crate) tx_count: usize,
    /// Each log with its transaction's index and its own index in the block, in order.
    pub(crate) logs: Vec<(usize, u64, Log)>,
    /// Each transaction's hash, by its index, once a scan needed it.
    pub(crate) tx_hashes: Box<[std::sync::OnceLock<H256>]>,
}

impl BlockLogs {
    fn weight(&self) -> usize {
        let logs: usize = self
            .logs
            .iter()
            .map(|(_, _, log)| {
                std::mem::size_of::<(usize, u64, Log)>()
                    + log.topics.len() * std::mem::size_of::<H256>()
                    + log.data.len()
            })
            .sum();
        std::mem::size_of::<Self>()
            .saturating_add(logs)
            .saturating_add(self.tx_hashes.len() * std::mem::size_of::<std::sync::OnceLock<H256>>())
    }
}

/// A hook run around a header run of a log scan, handed the run's first block and the read
/// of the run, which it calls once.
#[cfg(test)]
pub(crate) type HeaderRunHook = Arc<dyn Fn(BlockNumber, &mut dyn FnMut()) + Send + Sync>;

/// What a log scan needs to know of a block to rule it out: the addresses its logs come
/// from and the topics they hold at each position, as 32-bit fingerprints, and the most
/// topics a log holds. Built from all the logs of a block whose receipts are all stored, so
/// a block it rules out has no log a scan of its receipts would match.
///
/// A fingerprint names a value at its place (the address, or the topic at its position)
/// and nothing else, and the same value always gets the same one, so a value the block
/// logs is always found. Two values can share one, so a block the summary does not rule
/// out may still have no matching log: such a block is scanned in full.
#[derive(Debug, Default)]
pub(crate) struct BlockLogSummary {
    /// The fingerprints of every address that logged and of every topic at its position,
    /// sorted, without repeats.
    fingerprints: Box<[u32]>,
    /// The most topics a log of the block holds, `None` when the block has no log.
    most_topics: Option<usize>,
}

impl BlockLogSummary {
    /// The summary of a block whose logs are `logs`, each its address and topics, or `None`
    /// for a block of more than [`MAX_LOG_SUMMARY_FINGERPRINTS`] addresses and topics, whose
    /// summary the cache could not keep: it is not built past that many.
    pub(crate) fn of<'a>(
        logs: impl IntoIterator<Item = (&'a Address, &'a [H256])>,
    ) -> Option<Self> {
        let mut fingerprints = Vec::new();
        let mut most_topics = None;
        for (address, topics) in logs {
            if fingerprints.len().saturating_add(1 + topics.len()) > MAX_LOG_SUMMARY_FINGERPRINTS {
                return None;
            }
            fingerprints.push(LogFingerprint::address(address).0);
            fingerprints.extend(
                topics
                    .iter()
                    .enumerate()
                    .map(|(position, topic)| LogFingerprint::topic(position, topic).0),
            );
            // `None`, no log yet, orders below any count.
            most_topics = most_topics.max(Some(topics.len()));
        }
        fingerprints.sort_unstable();
        fingerprints.dedup();
        Some(Self {
            fingerprints: fingerprints.into_boxed_slice(),
            most_topics,
        })
    }

    /// Whether some log of the block may hold at least `topics` topics.
    pub(crate) fn may_have_log_with_topics(&self, topics: usize) -> bool {
        self.most_topics.is_some_and(|most| topics <= most)
    }

    /// Whether the block may have logged the value of `fingerprint` at its place.
    pub(crate) fn may_hold(&self, fingerprint: LogFingerprint) -> bool {
        self.fingerprints.binary_search(&fingerprint.0).is_ok()
    }

    fn weight(&self) -> usize {
        std::mem::size_of::<Self>() + std::mem::size_of_val(&*self.fingerprints)
    }
}

/// The fingerprint of an address or topic of a log, at its place, as [`BlockLogSummary`]
/// keeps them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LogFingerprint(u32);

impl LogFingerprint {
    /// The fingerprint of `address` as the address of a log.
    pub(crate) fn address(address: &Address) -> Self {
        Self::of(None, address.as_bytes())
    }

    /// The fingerprint of `topic` as the topic at `position` of a log.
    pub(crate) fn topic(position: usize, topic: &H256) -> Self {
        Self::of(Some(position), topic.as_bytes())
    }

    /// Hashed with keys drawn once per process, which every summary and filter shares, so
    /// no one can choose values whose fingerprints collide.
    fn of(position: Option<usize>, bytes: &[u8]) -> Self {
        static KEYS: OnceLock<RandomState> = OnceLock::new();
        let hash = KEYS
            .get_or_init(RandomState::new)
            .hash_one((position, bytes));
        // The high half: the hasher's output is uniform in every bit.
        Self((hash >> 32) as u32)
    }
}

/// What `eth_feeHistory` reports of one block, all of it fixed by the block's hash and, on
/// an L2, by the operator fee it was executed with. The fields projected for the block after
/// the range depend on the node's gas ceiling too, so they are not kept here.
#[derive(Debug, Clone)]
pub(crate) struct FeeHistoryBlockEntry {
    pub(crate) base_fee_per_gas: u64,
    pub(crate) base_fee_per_blob_gas: U256,
    pub(crate) gas_used_ratio: f64,
    pub(crate) blob_gas_used_ratio: f64,
    /// The block's [`sorted_priority_fees`](crate::sorted_priority_fees), once a fee history
    /// with rewards has read the block's body and receipts.
    pub(crate) sorted_priority_fees: Option<Arc<[(U256, u64)]>>,
}

impl FeeHistoryBlockEntry {
    fn weight(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(
            self.sorted_priority_fees
                .as_ref()
                .map_or(0, |fees| std::mem::size_of_val(fees.as_ref())),
        )
    }
}

/// A tracer and every one of its options that changes its output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum TracerCacheSpec {
    Call {
        only_top_call: bool,
        with_log: bool,
    },
    Prestate {
        diff_mode: bool,
        include_empty: bool,
    },
    Opcode {
        disable_stack: bool,
        enable_memory: bool,
        disable_storage: bool,
        enable_return_data: bool,
        limit: usize,
    },
}

/// A JSON array serialized once, with where each element lies in it, so the whole array
/// and any one element can be served as slices of the same bytes.
#[derive(Debug)]
pub(crate) struct BlockReceiptsJson {
    all: Bytes,
    receipts: Vec<Range<usize>>,
}

impl BlockReceiptsJson {
    /// Serializes `receipts` as `serde_json::to_vec` would serialize the slice.
    pub(crate) fn serialize<T: Serialize>(receipts: &[T]) -> Result<Self, RpcErr> {
        let receipts = receipts
            .iter()
            .map(|receipt| serde_json::to_vec(receipt).map_err(internal_error))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self::from_serialized(&receipts))
    }

    /// The array of `receipts`, each already serialized, as `serde_json::to_vec` would
    /// serialize the slice of them (see [`join_json_array`]).
    pub(crate) fn from_serialized(receipts: &[Vec<u8>]) -> Self {
        // Each element starts past the opening bracket, the ones before it and their commas.
        let mut start = 1;
        let ranges = receipts
            .iter()
            .map(|receipt| {
                let range = start..start + receipt.len();
                start = range.end + 1;
                range
            })
            .collect();
        Self {
            all: Bytes::from(join_json_array(receipts)),
            receipts: ranges,
        }
    }

    /// The whole array.
    pub(crate) fn all(&self) -> Bytes {
        self.all.clone()
    }

    /// The element at `index`, if any.
    pub(crate) fn receipt(&self, index: usize) -> Option<Bytes> {
        let range = self.receipts.get(index)?;
        Some(self.all.slice(range.clone()))
    }

    fn weight(&self) -> usize {
        self.all
            .len()
            .saturating_add(self.receipts.len() * std::mem::size_of::<Range<usize>>())
    }
}

fn internal_error(error: serde_json::Error) -> RpcErr {
    RpcErr::Internal(error.to_string())
}

/// The JSON array of `elements`, each already serialized, byte for byte as
/// `serde_json::to_vec` writes an array of them, in one buffer allocated at its exact
/// length: a cache charges a result by its length, so it must not keep spare capacity, and
/// shedding it would copy the result again.
pub(crate) fn join_json_array(elements: &[Vec<u8>]) -> Vec<u8> {
    // The brackets, and a comma between each two elements.
    let length = elements
        .iter()
        .map(Vec::len)
        .fold(2 + elements.len().saturating_sub(1), usize::saturating_add);
    let mut array = Vec::with_capacity(length);
    array.push(b'[');
    for (index, element) in elements.iter().enumerate() {
        if index > 0 {
            array.push(b',');
        }
        array.extend_from_slice(element);
    }
    array.push(b']');
    debug_assert_eq!(array.len(), length);
    array
}

/// The pool RPC responses are read and built on, apart from the global one, which block
/// execution relies on: half the cores, between two and six threads, so a cold block's
/// body and receipts are read side by side and its receipts built in parallel while the
/// other half of the cores stays free for block execution and the async workers. Reads of
/// the store run here too: served from its caches they cost as much CPU as building, and
/// the pool's size is what bounds the cores RPC work takes from block execution. `None`
/// when it cannot be built; callers then run on their own thread.
fn build_pool() -> Option<&'static rayon::ThreadPool> {
    static BUILD_POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    if let Some(pool) = BUILD_POOL.get() {
        return pool.as_ref();
    }
    ethrex_common::utils::try_with_unpinned_thread_affinity(|| {
        BUILD_POOL.get_or_init(|| {
            let cores = ethrex_common::utils::effective_fast_cpus();
            rayon::ThreadPoolBuilder::new()
                .num_threads((cores / 2).clamp(2, 6))
                .thread_name(|index| format!("rpc-build-{index}"))
                .build()
                .ok()
        })
    })?
    .as_ref()
}

#[cfg(test)]
thread_local! {
    /// How many times this thread handed work to the build pool.
    static POOL_DISPATCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Counts, in tests, a hand-off of work to the build pool from this thread.
fn note_pool_dispatch() {
    #[cfg(test)]
    POOL_DISPATCHES.with(|dispatches| dispatches.set(dispatches.get() + 1));
}

/// How many times this thread handed work to the build pool.
#[cfg(test)]
pub(crate) fn pool_dispatches() -> usize {
    POOL_DISPATCHES.with(std::cell::Cell::get)
}

/// Runs `f` over `items` in order. Large batches run on a small pool of their own rather
/// than the global one, which block execution relies on. Call from a blocking context.
pub(crate) fn map_in_order<T, U, F>(items: Vec<T>, f: F) -> Result<Vec<U>, RpcErr>
where
    T: Send,
    U: Send,
    F: Fn(usize, T) -> Result<U, RpcErr> + Send + Sync,
{
    match build_pool() {
        Some(pool) if items.len() >= PARALLEL_BUILD_MIN_TXS => {
            note_pool_dispatch();
            pool.install(|| {
                items
                    .into_par_iter()
                    .enumerate()
                    .map(|(index, item)| f(index, item))
                    .collect()
            })
        }
        _ => items
            .into_iter()
            .enumerate()
            .map(|(index, item)| f(index, item))
            .collect(),
    }
}

/// Runs `f` on every item and returns every result in item order, on the build pool once
/// there are `min_parallel` items or more. Unlike [`map_in_order`], one item's failure
/// neither stops the others nor races them to be the one reported: the caller gets each
/// result where its item was and decides what the first failure is. Call from a blocking
/// context.
pub(crate) fn map_each_in_order<T, U, F>(items: &[T], min_parallel: usize, f: F) -> Vec<U>
where
    T: Sync,
    U: Send,
    F: Fn(&T) -> U + Send + Sync,
{
    match build_pool() {
        Some(pool) if items.len() >= min_parallel => {
            note_pool_dispatch();
            pool.install(|| items.par_iter().map(&f).collect())
        }
        _ => items.iter().map(f).collect(),
    }
}

/// Runs `a` and `b`, in parallel on the RPC build pool when it can be built, and returns
/// both results. Call from a blocking context.
pub(crate) fn join_on_build_pool<A, B, RA, RB>(a: A, b: B) -> (RA, RB)
where
    A: FnOnce() -> RA + Send,
    B: FnOnce() -> RB + Send,
    RA: Send,
    RB: Send,
{
    match build_pool() {
        Some(pool) => {
            note_pool_dispatch();
            pool.install(|| rayon::join(a, b))
        }
        None => (a(), b()),
    }
}

/// The serialized result kept for `key`, or the one `build` makes, kept once built, for a
/// request that has until `deadline`.
///
/// Requests for a result being built wait for that build. Only a build that succeeds is
/// shared and kept: one that fails, times out or is dropped answers its own request alone,
/// and a request waiting on it builds the result in its place. A request waiting on
/// another's build gives up at its deadline with `timed_out`, leaving the build to run on;
/// a request building the result itself is held to its deadline by `build`.
async fn get_or_build_by_deadline<K: Hash + Eq + Clone>(
    cache: &ByteBoundedCache<K, Bytes>,
    builds: &SingleFlight<K, Bytes>,
    key: K,
    deadline: Instant,
    timed_out: impl FnOnce() -> RpcErr,
    build: impl Future<Output = Result<Bytes, RpcErr>>,
) -> Result<Bytes, RpcErr> {
    if let Some(result) = cache.get(&key) {
        return Ok(result);
    }
    let building = AtomicBool::new(false);
    let shared = builds.run_sharing_success(key.clone(), async {
        building.store(true, Ordering::Relaxed);
        // A build that finished between the lookup above and this one kept its result.
        if let Some(result) = cache.get(&key) {
            return Ok(result);
        }
        let result = build.await?;
        cache.insert(key.clone(), result.clone(), result.len());
        Ok(result)
    });
    tokio::pin!(shared);
    match tokio::time::timeout_at(deadline.into(), &mut shared).await {
        Ok(result) => result,
        Err(_) if building.load(Ordering::Relaxed) => shared.await,
        Err(_) => Err(timed_out()),
    }
}

/// The cached value for `key`, or the one `build` makes, kept when found.
async fn get_or_build<K, V>(
    cache: &ByteBoundedCache<K, V>,
    builds: &SingleFlight<K, Outcome<V>>,
    key: K,
    build: impl Future<Output = Result<Option<V>, RpcErr>>,
    weight: impl FnOnce(&V) -> usize,
) -> Result<Option<V>, RpcErr>
where
    K: Hash + Eq + Clone,
    V: Clone,
{
    if let Some(value) = cache.get(&key) {
        return Ok(Some(value));
    }
    builds
        .run(key.clone(), async {
            // A build that finished between the lookup above and this one kept its result.
            if let Some(value) = cache.get(&key) {
                return Ok(Some(value));
            }
            let built = build.await?;
            if let Some(value) = &built {
                cache.insert(key.clone(), value.clone(), weight(value));
            }
            Ok::<_, RpcErr>(built)
        })
        .await
}

/// One build per key at a time: requests for a key being built wait for that build and
/// share what it gives, a `T`. A build whose request is dropped mid-way is taken over by
/// one of the requests waiting on it, and a key whose requests are all gone is forgotten,
/// built or not.
struct SingleFlight<K, T> {
    in_flight: Mutex<HashMap<K, Arc<OnceCell<T>>>>,
}

/// What a build of a result that may not exist gives, errors included.
type Outcome<V> = Result<Option<V>, RpcErr>;

impl<K, T> Default for SingleFlight<K, T> {
    fn default() -> Self {
        Self {
            in_flight: Mutex::new(HashMap::new()),
        }
    }
}

impl<K: Hash + Eq + Clone, T> SingleFlight<K, T> {
    /// This request's hold on the flight of `key`; `None` if the map cannot be locked,
    /// when building alone is always correct, only slower.
    fn join(&self, key: K) -> Option<FlightRequest<'_, K, T>> {
        let flight = self
            .in_flight
            .lock()
            .ok()
            .map(|mut in_flight| in_flight.entry(key.clone()).or_default().clone())?;
        // Leaves the map when this request ends, whether it finishes or is dropped mid-way.
        Some(FlightRequest {
            in_flight: &self.in_flight,
            key,
            flight: Some(flight),
        })
    }
}

impl<K: Hash + Eq + Clone, V: Clone> SingleFlight<K, Outcome<V>> {
    /// Builds `key` once for every request waiting on it, which share the outcome,
    /// whatever it is.
    async fn run(&self, key: K, build: impl Future<Output = Outcome<V>>) -> Outcome<V> {
        let Some(request) = self.join(key) else {
            return build.await;
        };
        match &request.flight {
            Some(flight) => flight.get_or_init(|| build).await.clone(),
            None => build.await,
        }
    }
}

impl<K: Hash + Eq + Clone, V: Clone> SingleFlight<K, V> {
    /// Builds `key` once for every request waiting on it while builds succeed: a build
    /// that fails answers its own request alone, and one of the requests waiting on it then
    /// builds in its place.
    async fn run_sharing_success(
        &self,
        key: K,
        build: impl Future<Output = Result<V, RpcErr>>,
    ) -> Result<V, RpcErr> {
        let Some(request) = self.join(key) else {
            return build.await;
        };
        match &request.flight {
            Some(flight) => flight.get_or_try_init(|| build).await.cloned(),
            None => build.await,
        }
    }
}

/// A request's hold on the flight of its key.
struct FlightRequest<'a, K: Hash + Eq, T> {
    in_flight: &'a Mutex<HashMap<K, Arc<OnceCell<T>>>>,
    key: K,
    /// Always `Some` until dropped.
    flight: Option<Arc<OnceCell<T>>>,
}

impl<K: Hash + Eq, T> Drop for FlightRequest<'_, K, T> {
    /// Removes the key's flight once it is built, since a later request reads the cache or
    /// builds anew if nothing was kept, or once no other request holds it, since a flight
    /// left unbuilt would otherwise stay in the map for good.
    fn drop(&mut self) {
        let Some(flight) = self.flight.take() else {
            return;
        };
        let Ok(mut in_flight) = self.in_flight.lock() else {
            return;
        };
        let ours = in_flight
            .get(&self.key)
            .is_some_and(|current| Arc::ptr_eq(current, &flight));
        let built = flight.initialized();
        // Let go under the lock, so of requests leaving at once the last one sees the map's
        // entry as the flight's only holder.
        drop(flight);
        let unheld = in_flight
            .get(&self.key)
            .is_some_and(|current| Arc::strong_count(current) == 1);
        if ours && (built || unheld) {
            in_flight.remove(&self.key);
        }
    }
}

/// An LRU held to a byte budget, split into shards that each hold an equal part of it.
struct ByteBoundedCache<K, V> {
    shards: Box<[Mutex<Shard<K, V>>]>,
    shard_hasher: RandomState,
}

struct Shard<K, V> {
    entries: LruCache<K, (V, usize)>,
    bytes: usize,
    max_bytes: usize,
}

impl<K: Hash + Eq, V: Clone> ByteBoundedCache<K, V> {
    fn new(max_bytes: usize) -> Self {
        Self::with_shards(max_bytes, SHARDS)
    }

    fn with_shards(max_bytes: usize, shards: usize) -> Self {
        let shards = shards.max(1);
        Self {
            shards: (0..shards)
                .map(|_| {
                    Mutex::new(Shard {
                        entries: LruCache::unbounded(),
                        bytes: 0,
                        max_bytes: max_bytes / shards,
                    })
                })
                .collect(),
            shard_hasher: RandomState::new(),
        }
    }

    fn shard(&self, key: &K) -> &Mutex<Shard<K, V>> {
        let hash = self.shard_hasher.hash_one(key);
        &self.shards[((u128::from(hash) * self.shards.len() as u128) >> 64) as usize]
    }

    /// A poisoned shard answers nothing and keeps nothing: it only caches.
    fn get(&self, key: &K) -> Option<V> {
        let mut shard = self.shard(key).lock().ok()?;
        shard.entries.get(key).map(|(value, _)| value.clone())
    }

    /// Forgets `key`'s entry, if any.
    fn remove(&self, key: &K) {
        let removed = {
            let Ok(mut shard) = self.shard(key).lock() else {
                return;
            };
            let removed = shard.entries.pop(key);
            if let Some((_, weight)) = &removed {
                shard.bytes = shard.bytes.saturating_sub(*weight);
            }
            removed
        };
        // Freed outside the lock.
        drop(removed);
    }

    fn insert(&self, key: K, value: V, size: usize) {
        let weight = size.saturating_add(ENTRY_OVERHEAD);
        let mut evicted = Vec::new();
        {
            let Ok(mut shard) = self.shard(&key).lock() else {
                return;
            };
            if weight > shard.max_bytes {
                return;
            }
            if let Some((_, (replaced, replaced_weight))) = shard.entries.push(key, (value, weight))
            {
                shard.bytes = shard.bytes.saturating_sub(replaced_weight);
                evicted.push(replaced);
            }
            shard.bytes = shard.bytes.saturating_add(weight);
            while shard.bytes > shard.max_bytes {
                let Some((_, (value, weight))) = shard.entries.pop_lru() else {
                    shard.bytes = 0;
                    break;
                };
                shard.bytes = shard.bytes.saturating_sub(weight);
                evicted.push(value);
            }
        }
        // Freed outside the lock.
        drop(evicted);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::H256;

    fn bytes(len: usize, fill: u8) -> Bytes {
        Bytes::from(vec![fill; len])
    }

    fn held<K: Hash + Eq, V: Clone>(cache: &ByteBoundedCache<K, V>) -> (usize, usize) {
        cache.shards.iter().fold((0, 0), |(bytes, entries), shard| {
            let shard = shard.lock().unwrap();
            (bytes + shard.bytes, entries + shard.entries.len())
        })
    }

    /// A block's log summary SHALL be built from up to as many addresses and topics as one
    /// shard of the summaries' cache holds, repeats included, and SHALL not be built at all
    /// past that, rather than kept without some of them.
    #[test]
    fn log_summaries_past_a_shard_of_fingerprints_are_not_built() {
        let address = Address::repeat_byte(1);
        let topics = [
            H256::repeat_byte(2),
            H256::repeat_byte(3),
            H256::repeat_byte(4),
        ];
        // An address and three topics per log.
        let logs_fitting = MAX_LOG_SUMMARY_FINGERPRINTS / 4;
        let logs = |count: usize| std::iter::repeat_n((&address, topics.as_slice()), count);
        let summary = BlockLogSummary::of(logs(logs_fitting)).unwrap();
        assert_eq!(summary.fingerprints.len(), 4);
        assert!(summary.may_hold(LogFingerprint::address(&address)));
        assert!(summary.weight() + ENTRY_OVERHEAD <= LOG_SUMMARY_CACHE_BYTES / SHARDS);
        assert!(BlockLogSummary::of(logs(logs_fitting + 1)).is_none());
        let cache = RpcResultCache::default();
        if let Some(summary) = BlockLogSummary::of(logs(logs_fitting + 1)) {
            cache.insert_log_summary(H256::zero(), summary);
        }
        assert!(cache.cached_log_summary(&H256::zero()).is_none());
    }

    /// Entries SHALL be found until evicted, the least recently used first, and a shard
    /// SHALL never hold more than its part of the budget.
    #[test]
    fn evicts_least_recently_used_down_to_the_budget() {
        let cache: ByteBoundedCache<u64, Bytes> = ByteBoundedCache::new(SHARDS * 4096);
        for key in 0..1000u64 {
            cache.insert(key, bytes(900, key as u8), 900);
            assert_eq!(cache.get(&key).unwrap()[0], key as u8);
            for shard in cache.shards.iter() {
                let shard = shard.lock().unwrap();
                assert!(shard.bytes <= shard.max_bytes);
                let sum: usize = shard.entries.iter().map(|(_, (_, weight))| weight).sum();
                assert_eq!(sum, shard.bytes);
            }
        }
        let (bytes_held, entries) = held(&cache);
        assert!(bytes_held <= SHARDS * 4096);
        assert!(entries >= SHARDS * 3, "{entries}");
        // The most recent key of each shard survives; the first keys were evicted.
        assert!(cache.get(&999).is_some());
        assert!((0..10).all(|key| cache.get(&key).is_none()));
    }

    /// A result larger than a shard's budget SHALL be served but not kept, and SHALL NOT
    /// evict what the shard holds.
    #[test]
    fn a_result_larger_than_a_shard_is_not_kept() {
        let cache: ByteBoundedCache<u64, Bytes> = ByteBoundedCache::new(SHARDS * 4096);
        for key in 0..64u64 {
            cache.insert(key, bytes(100, 1), 100);
        }
        let before = held(&cache);
        cache.insert(1000, bytes(8192, 2), 8192);
        assert!(cache.get(&1000).is_none());
        assert_eq!(held(&cache), before);
    }

    /// Replacing an entry SHALL charge only the new value.
    #[test]
    fn replacing_an_entry_charges_it_once() {
        let cache: ByteBoundedCache<u64, Bytes> = ByteBoundedCache::new(SHARDS * 4096);
        cache.insert(1, bytes(100, 1), 100);
        cache.insert(1, bytes(200, 2), 200);
        assert_eq!(held(&cache), (200 + ENTRY_OVERHEAD, 1));
        assert_eq!(cache.get(&1).unwrap().len(), 200);
    }

    /// Blocks of different hashes, or the same block with and without full transactions,
    /// SHALL never answer for one another.
    #[tokio::test]
    async fn blocks_are_kept_per_hash_and_form() {
        let cache = RpcResultCache::default();
        let (a, b) = (H256::repeat_byte(0xa), H256::repeat_byte(0xb));
        for (hash, hydrated, json) in [(a, false, "a"), (a, true, "a-full"), (b, false, "b")] {
            let built = cache
                .block(hash, hydrated, async {
                    Ok::<_, RpcErr>(Some(Bytes::from(json)))
                })
                .await
                .unwrap();
            assert_eq!(built.unwrap(), json);
        }
        for (hash, hydrated, json) in [(a, false, "a"), (a, true, "a-full"), (b, false, "b")] {
            let cached = cache
                .block(hash, hydrated, async {
                    Err(RpcErr::Internal(format!("{json} must be cached")))
                })
                .await
                .unwrap();
            assert_eq!(cached.unwrap(), json);
        }
        // Not found is not kept: the next request builds again.
        let c = H256::repeat_byte(0xc);
        let not_found = cache.block(c, false, async { Ok::<_, RpcErr>(None) });
        assert!(not_found.await.unwrap().is_none());
        let found = cache
            .block(c, false, async { Ok::<_, RpcErr>(Some(Bytes::from("c"))) })
            .await
            .unwrap();
        assert_eq!(found.unwrap(), "c");
        // Nor is an error.
        let failed = cache
            .block(H256::zero(), false, async {
                Err(RpcErr::Internal("boom".to_string()))
            })
            .await;
        assert!(failed.is_err());
        assert!(cache.blocks.get(&(H256::zero(), false)).is_none());
    }

    /// Concurrent requests for a result being built SHALL wait for that one build.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_requests_share_one_build() {
        let cache = Arc::new(RpcResultCache::default());
        let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hash = H256::repeat_byte(7);
        let requests: Vec<_> = (0..32)
            .map(|_| {
                let cache = cache.clone();
                let builds = builds.clone();
                tokio::spawn(async move {
                    cache
                        .block(hash, true, async move {
                            builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                            Ok::<_, RpcErr>(Some(Bytes::from("block")))
                        })
                        .await
                })
            })
            .collect();
        for request in requests {
            assert_eq!(request.await.unwrap().unwrap().unwrap(), "block");
        }
        assert_eq!(builds.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(cache.block_builds.in_flight.lock().unwrap().is_empty());
    }

    fn in_flight(cache: &RpcResultCache) -> usize {
        cache.block_builds.in_flight.lock().unwrap().len()
    }

    /// A request dropped mid-build with no other request waiting on it SHALL leave nothing
    /// in flight, and the next request for the key SHALL build it.
    #[tokio::test]
    async fn a_dropped_request_leaves_nothing_in_flight() {
        let cache = RpcResultCache::default();
        let hash = H256::repeat_byte(3);
        let dropped = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            cache.block(hash, false, std::future::pending()),
        )
        .await;
        assert!(dropped.is_err());
        assert_eq!(in_flight(&cache), 0);

        let built = cache
            .block(hash, false, async {
                Ok::<_, RpcErr>(Some(Bytes::from("x")))
            })
            .await
            .unwrap();
        assert_eq!(built.unwrap(), "x");
        assert_eq!(in_flight(&cache), 0);
    }

    /// A build whose request is dropped SHALL be taken over by a request waiting on it, and
    /// nothing SHALL be left in flight once both are gone, however they end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_waiting_request_takes_over_a_dropped_build() {
        let cache = Arc::new(RpcResultCache::default());
        let hash = H256::repeat_byte(4);
        // Signalled from inside the build, so the builder holds it before the waiter comes.
        let building = Arc::new(tokio::sync::Notify::new());
        let builder = {
            let cache = cache.clone();
            let building = building.clone();
            tokio::spawn(async move {
                let build = async move {
                    building.notify_one();
                    std::future::pending().await
                };
                cache.block(hash, true, build).await
            })
        };
        building.notified().await;
        let waiter = {
            let cache = cache.clone();
            tokio::spawn(async move {
                cache
                    .block(hash, true, async {
                        Ok::<_, RpcErr>(Some(Bytes::from("y")))
                    })
                    .await
            })
        };
        // The waiter cannot finish while the builder holds the build.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());
        builder.abort();
        assert!(builder.await.unwrap_err().is_cancelled());
        assert_eq!(waiter.await.unwrap().unwrap().unwrap(), "y");
        assert_eq!(in_flight(&cache), 0);

        // Two requests dropped while one builds and the other waits.
        let hash = H256::repeat_byte(5);
        let requests: Vec<_> = (0..2)
            .map(|_| {
                let cache = cache.clone();
                tokio::spawn(async move { cache.block(hash, true, std::future::pending()).await })
            })
            .collect();
        // The map and both requests hold the flight.
        let holders = || {
            let in_flight = cache.block_builds.in_flight.lock().unwrap();
            in_flight.get(&(hash, true)).map_or(0, Arc::strong_count)
        };
        while holders() < 3 {
            tokio::task::yield_now().await;
        }
        for request in &requests {
            request.abort();
        }
        for request in requests {
            assert!(request.await.unwrap_err().is_cancelled());
        }
        assert_eq!(in_flight(&cache), 0);
    }

    const TRACERS: [TracerCacheSpec; 12] = [
        TracerCacheSpec::Call {
            only_top_call: false,
            with_log: false,
        },
        TracerCacheSpec::Call {
            only_top_call: true,
            with_log: false,
        },
        TracerCacheSpec::Call {
            only_top_call: false,
            with_log: true,
        },
        TracerCacheSpec::Prestate {
            diff_mode: false,
            include_empty: false,
        },
        TracerCacheSpec::Prestate {
            diff_mode: true,
            include_empty: false,
        },
        TracerCacheSpec::Prestate {
            diff_mode: false,
            include_empty: true,
        },
        TracerCacheSpec::Opcode {
            disable_stack: false,
            enable_memory: false,
            disable_storage: false,
            enable_return_data: false,
            limit: 0,
        },
        TracerCacheSpec::Opcode {
            disable_stack: true,
            enable_memory: false,
            disable_storage: false,
            enable_return_data: false,
            limit: 0,
        },
        TracerCacheSpec::Opcode {
            disable_stack: false,
            enable_memory: true,
            disable_storage: false,
            enable_return_data: false,
            limit: 0,
        },
        TracerCacheSpec::Opcode {
            disable_stack: false,
            enable_memory: false,
            disable_storage: true,
            enable_return_data: false,
            limit: 0,
        },
        TracerCacheSpec::Opcode {
            disable_stack: false,
            enable_memory: false,
            disable_storage: false,
            enable_return_data: true,
            limit: 0,
        },
        TracerCacheSpec::Opcode {
            disable_stack: false,
            enable_memory: false,
            disable_storage: false,
            enable_return_data: false,
            limit: 10,
        },
    ];

    fn trace_key(block: u8, tracer: TracerCacheSpec) -> TraceCacheKey {
        TraceCacheKey {
            block: H256::repeat_byte(block),
            tracer,
        }
    }

    fn later() -> Instant {
        Instant::now() + std::time::Duration::from_secs(60)
    }

    fn timed_out() -> RpcErr {
        RpcErr::Internal("Tracing Timeout".to_string())
    }

    fn traces_in_flight(cache: &RpcResultCache) -> usize {
        cache.trace_builds.in_flight.lock().unwrap().len()
    }

    /// Traces of different blocks, or of one block with tracers or options that differ,
    /// SHALL never answer for one another; a kept trace SHALL be answered without
    /// building, however little time the request has left; a failed trace SHALL NOT be
    /// kept.
    #[tokio::test]
    async fn traces_are_kept_per_block_and_tracer() {
        let cache = RpcResultCache::default();
        for block in [1, 2] {
            for (index, tracer) in TRACERS.into_iter().enumerate() {
                let trace = format!("{block}-{index}");
                let built = cache
                    .block_trace(trace_key(block, tracer), later(), timed_out, async {
                        Ok(Bytes::from(trace.clone()))
                    })
                    .await
                    .unwrap();
                assert_eq!(built, trace);
            }
        }
        for block in [1, 2] {
            for (index, tracer) in TRACERS.into_iter().enumerate() {
                let kept = cache
                    .block_trace(trace_key(block, tracer), Instant::now(), timed_out, async {
                        Err(RpcErr::Internal("must be kept".to_string()))
                    })
                    .await
                    .unwrap();
                assert_eq!(kept, format!("{block}-{index}"));
            }
        }
        let key = trace_key(3, TRACERS[0]);
        let failed = cache
            .block_trace(key, later(), timed_out, async {
                Err(RpcErr::Internal("boom".to_string()))
            })
            .await;
        assert!(failed.is_err());
        assert!(cache.cached_trace(&key).is_none());
        let built = cache
            .block_trace(key, later(), timed_out, async { Ok(Bytes::from("3")) })
            .await
            .unwrap();
        assert_eq!(built, "3");
        assert_eq!(traces_in_flight(&cache), 0);
    }

    /// Concurrent requests for a trace SHALL wait for one build.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_trace_requests_share_one_build() {
        let cache = Arc::new(RpcResultCache::default());
        let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let key = trace_key(7, TRACERS[3]);
        let requests: Vec<_> = (0..32)
            .map(|_| {
                let (cache, builds) = (cache.clone(), builds.clone());
                tokio::spawn(async move {
                    cache
                        .block_trace(key, later(), timed_out, async move {
                            builds.fetch_add(1, Ordering::SeqCst);
                            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                            Ok(Bytes::from("trace"))
                        })
                        .await
                })
            })
            .collect();
        for request in requests {
            assert_eq!(request.await.unwrap().unwrap(), "trace");
        }
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        assert_eq!(traces_in_flight(&cache), 0);
    }

    /// A trace build that fails SHALL answer its own request alone: a request waiting on
    /// it SHALL build the trace itself, and that trace SHALL be kept.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_trace_build_is_not_shared() {
        let cache = Arc::new(RpcResultCache::default());
        let key = trace_key(8, TRACERS[6]);
        let building = Arc::new(tokio::sync::Notify::new());
        let (fail, failed) = tokio::sync::oneshot::channel::<()>();
        let leader = {
            let (cache, building) = (cache.clone(), building.clone());
            tokio::spawn(async move {
                cache
                    .block_trace(key, later(), timed_out, async move {
                        building.notify_one();
                        let _ = failed.await;
                        Err(RpcErr::Internal("Tracing Timeout".to_string()))
                    })
                    .await
            })
        };
        building.notified().await;
        let waiter = {
            let cache = cache.clone();
            tokio::spawn(async move {
                cache
                    .block_trace(key, later(), timed_out, async {
                        Ok(Bytes::from("rebuilt"))
                    })
                    .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());
        fail.send(()).unwrap();
        assert!(leader.await.unwrap().is_err());
        assert_eq!(waiter.await.unwrap().unwrap(), "rebuilt");
        assert_eq!(cache.cached_trace(&key).unwrap(), "rebuilt");
        assert_eq!(traces_in_flight(&cache), 0);
    }

    /// A request waiting on another's build SHALL give up at its own deadline without
    /// stopping that build, whose trace SHALL be kept; a request building the trace
    /// itself SHALL get it even past its deadline, its build being what holds it to it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_waiting_request_gives_up_at_its_deadline() {
        let cache = Arc::new(RpcResultCache::default());
        let key = trace_key(9, TRACERS[1]);
        let building = Arc::new(tokio::sync::Notify::new());
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let leader = {
            let (cache, building) = (cache.clone(), building.clone());
            tokio::spawn(async move {
                cache
                    .block_trace(key, later(), timed_out, async move {
                        building.notify_one();
                        let _ = released.await;
                        Ok(Bytes::from("slow"))
                    })
                    .await
            })
        };
        building.notified().await;
        let started = Instant::now();
        let waiter = cache
            .block_trace(
                key,
                Instant::now() + std::time::Duration::from_millis(30),
                timed_out,
                async { Err(RpcErr::Internal("the waiter must not build".to_string())) },
            )
            .await;
        assert!(matches!(waiter, Err(RpcErr::Internal(message)) if message == "Tracing Timeout"));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert!(!leader.is_finished());
        release.send(()).unwrap();
        assert_eq!(leader.await.unwrap().unwrap(), "slow");
        assert_eq!(cache.cached_trace(&key).unwrap(), "slow");

        let late = cache
            .block_trace(
                trace_key(10, TRACERS[1]),
                Instant::now(),
                timed_out,
                async {
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                    Ok(Bytes::from("late"))
                },
            )
            .await;
        assert_eq!(late.unwrap(), "late");
        assert_eq!(traces_in_flight(&cache), 0);
    }

    /// A trace up to a shard's share of the budget SHALL be kept, and a larger one served
    /// but not kept.
    #[tokio::test]
    async fn traces_up_to_a_shards_share_of_the_budget_are_kept() {
        let budget = TRACE_CACHE_SHARDS * 64 * 1024;
        let cache = RpcResultCache::new(SHARDS * 4096, SHARDS * 4096, budget);
        let fits = budget / TRACE_CACHE_SHARDS - ENTRY_OVERHEAD;
        for (block, len, kept) in [(1, fits, true), (2, fits + 1, false)] {
            let key = trace_key(block, TRACERS[0]);
            let trace = cache
                .block_trace(key, later(), timed_out, async { Ok(bytes(len, block)) })
                .await
                .unwrap();
            assert_eq!(trace.len(), len);
            assert_eq!(cache.cached_trace(&key).is_some(), kept, "{len}");
        }
    }

    fn tx_trace_key(block: u8, tx: u8, tracer: TracerCacheSpec) -> TxTraceCacheKey {
        TxTraceCacheKey {
            block: H256::repeat_byte(block),
            tx_hash: H256::repeat_byte(tx),
            tracer,
        }
    }

    /// Transaction traces of different blocks, transactions or tracer configurations
    /// SHALL never answer for one another; a kept one SHALL be answered without building,
    /// whatever time is left; a failed one SHALL NOT be kept; a request waiting on another's
    /// build SHALL give up at its own deadline, the build's trace being kept; and a trace
    /// larger than a shard's share of the budget SHALL be served but not kept.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transaction_traces_are_kept_per_block_transaction_and_tracer() {
        let cache = Arc::new(RpcResultCache::default());
        let keys: Vec<TxTraceCacheKey> = [1, 2]
            .into_iter()
            .flat_map(|block| {
                [1, 2].into_iter().flat_map(move |tx| {
                    TRACERS
                        .into_iter()
                        .map(move |tracer| tx_trace_key(block, tx, tracer))
                })
            })
            .collect();
        for (index, key) in keys.iter().enumerate() {
            let built = cache
                .transaction_trace(*key, later(), timed_out, async {
                    Ok(Bytes::from(index.to_string()))
                })
                .await
                .unwrap();
            assert_eq!(built, index.to_string());
        }
        for (index, key) in keys.iter().enumerate() {
            let kept = cache
                .transaction_trace(*key, Instant::now(), timed_out, async {
                    Err(RpcErr::Internal("must be kept".to_string()))
                })
                .await
                .unwrap();
            assert_eq!(kept, index.to_string());
            assert_eq!(cache.cached_transaction_trace(key).unwrap(), kept);
        }
        // Block traces are kept apart.
        assert!(cache.cached_trace(&trace_key(1, TRACERS[0])).is_none());

        let failed_key = tx_trace_key(3, 3, TRACERS[0]);
        let failed = cache
            .transaction_trace(failed_key, later(), timed_out, async {
                Err(RpcErr::Internal("boom".to_string()))
            })
            .await;
        assert!(failed.is_err());
        assert!(cache.cached_transaction_trace(&failed_key).is_none());

        let slow_key = tx_trace_key(4, 4, TRACERS[3]);
        let building = Arc::new(tokio::sync::Notify::new());
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let leader = {
            let (cache, building) = (cache.clone(), building.clone());
            tokio::spawn(async move {
                cache
                    .transaction_trace(slow_key, later(), timed_out, async move {
                        building.notify_one();
                        let _ = released.await;
                        Ok(Bytes::from("slow"))
                    })
                    .await
            })
        };
        building.notified().await;
        let waiter = cache
            .transaction_trace(
                slow_key,
                Instant::now() + std::time::Duration::from_millis(30),
                timed_out,
                async { Err(RpcErr::Internal("the waiter must not build".to_string())) },
            )
            .await;
        assert!(matches!(waiter, Err(RpcErr::Internal(message)) if message == "Tracing Timeout"));
        release.send(()).unwrap();
        assert_eq!(leader.await.unwrap().unwrap(), "slow");
        assert_eq!(cache.cached_transaction_trace(&slow_key).unwrap(), "slow");
        assert!(cache.tx_trace_builds.in_flight.lock().unwrap().is_empty());

        let fits = TX_TRACE_CACHE_BYTES / TX_TRACE_CACHE_SHARDS - ENTRY_OVERHEAD;
        for (tx, len, kept) in [(5, fits, true), (6, fits + 1, false)] {
            let key = tx_trace_key(5, tx, TRACERS[0]);
            let trace = cache
                .transaction_trace(key, later(), timed_out, async { Ok(bytes(len, tx)) })
                .await
                .unwrap();
            assert_eq!(trace.len(), len);
            assert_eq!(
                cache.cached_transaction_trace(&key).is_some(),
                kept,
                "{len}"
            );
        }
    }

    /// Transactions SHALL be kept per block hash and index, and fee history entries per
    /// block hash, an entry kept again replacing the one before.
    #[test]
    fn transactions_and_fee_history_entries_are_kept_per_block() {
        let cache = RpcResultCache::default();
        let (a, b) = (H256::repeat_byte(0xa), H256::repeat_byte(0xb));
        cache.insert_transaction(a, 0, Bytes::from("a0"));
        cache.insert_transaction(a, 1, Bytes::from("a1"));
        cache.insert_transaction(b, 0, Bytes::from("b0"));
        assert_eq!(cache.cached_transaction(&a, 0).unwrap(), "a0");
        assert_eq!(cache.cached_transaction(&a, 1).unwrap(), "a1");
        assert_eq!(cache.cached_transaction(&b, 0).unwrap(), "b0");
        assert!(cache.cached_transaction(&b, 1).is_none());

        let entry = |base_fee_per_gas, fees: Option<Vec<(U256, u64)>>| {
            Arc::new(FeeHistoryBlockEntry {
                base_fee_per_gas,
                base_fee_per_blob_gas: U256::from(base_fee_per_gas),
                gas_used_ratio: 0.5,
                blob_gas_used_ratio: 0.25,
                sorted_priority_fees: fees.map(Arc::from),
            })
        };
        cache.insert_fee_history(a, entry(1, None));
        cache.insert_fee_history(
            b,
            entry(2, Some(vec![(1.into(), 21_000), (2.into(), 42_000)])),
        );
        assert!(
            cache
                .cached_fee_history(&a)
                .unwrap()
                .sorted_priority_fees
                .is_none()
        );
        cache.insert_fee_history(a, entry(1, Some(vec![(4.into(), 21_000)])));
        let upgraded = cache.cached_fee_history(&a).unwrap();
        assert_eq!(
            upgraded.sorted_priority_fees.as_deref(),
            Some(&[(U256::from(4), 21_000)][..])
        );
        assert_eq!(cache.cached_fee_history(&b).unwrap().base_fee_per_gas, 2);
        // An entry is charged for its fees.
        assert_eq!(
            entry(0, Some(vec![(U256::zero(), 0); 10])).weight(),
            entry(0, None).weight() + 10 * std::mem::size_of::<(U256, u64)>()
        );
    }

    /// The array SHALL be byte for byte what serializing the slice gives, and each element
    /// SHALL be byte for byte what serializing it alone gives.
    #[test]
    fn receipts_array_and_elements_match_their_own_serialization() {
        let items = vec![
            serde_json::json!({"a": 1, "b": [1, 2, {"c": "x,]"}]}),
            serde_json::json!("plain"),
            serde_json::json!({}),
        ];
        let json = BlockReceiptsJson::serialize(&items).unwrap();
        assert_eq!(json.all(), serde_json::to_vec(&items).unwrap());
        for (index, item) in items.iter().enumerate() {
            assert_eq!(
                json.receipt(index).unwrap(),
                serde_json::to_vec(item).unwrap()
            );
        }
        assert!(json.receipt(items.len()).is_none());
        let empty = BlockReceiptsJson::serialize::<serde_json::Value>(&[]).unwrap();
        assert_eq!(empty.all(), "[]");
    }

    /// An array joined from serialized elements SHALL be byte for byte what
    /// `serde_json::to_vec` gives, in a buffer with no spare capacity, for no element, one,
    /// and many.
    #[test]
    fn exact_serializations_match_serde_json_without_spare_capacity() {
        let item = |index: usize| serde_json::json!({"i": index, "s": "a,]\"}", "n": null});
        for len in [0, 1, 2, PARALLEL_BUILD_MIN_TXS, 300] {
            let items: Vec<serde_json::Value> = (0..len).map(item).collect();
            let elements: Vec<Vec<u8>> = items
                .iter()
                .map(|item| serde_json::to_vec(item).unwrap())
                .collect();
            let expected = serde_json::to_vec(&items).unwrap();
            let json = join_json_array(&elements);
            assert_eq!(json, expected, "{len} elements");
            assert_eq!(json.len(), json.capacity(), "{len} elements");
            let receipts = BlockReceiptsJson::from_serialized(&elements);
            assert_eq!(receipts.all(), expected);
            for (index, element) in elements.iter().enumerate() {
                assert_eq!(receipts.receipt(index).unwrap(), element.as_slice());
            }
        }
    }

    /// Building in parallel SHALL keep the items' order and report the first failure.
    #[test]
    fn map_in_order_keeps_order() {
        for len in [0, 3, PARALLEL_BUILD_MIN_TXS, 500] {
            let items: Vec<usize> = (0..len).collect();
            let mapped = map_in_order(items, |index, item| {
                assert_eq!(index, item);
                Ok(item * 2)
            })
            .unwrap();
            assert_eq!(mapped, (0..len).map(|item| item * 2).collect::<Vec<_>>());
        }
        let failed = map_in_order((0..100).collect(), |_, item: usize| {
            if item == 50 {
                Err(RpcErr::Internal("bad".to_string()))
            } else {
                Ok(item)
            }
        });
        assert!(failed.is_err());
    }

    /// Joining two calls SHALL give each one's result, in order.
    #[test]
    fn joined_calls_give_both_results() {
        let (a, b) = join_on_build_pool(|| (0..100u64).sum::<u64>(), || "b".to_string());
        assert_eq!((a, b.as_str()), (4950, "b"));
    }
}
