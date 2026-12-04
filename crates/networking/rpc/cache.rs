//! Block and receipt results kept serialized, so a block or a block's receipts asked for
//! again are answered from memory, for any request id, without reading, decoding or
//! serializing anything.
//!
//! Entries are keyed by block hash. A hash fixes the block's header and body, and with
//! them its receipts, so a reorg changes which hash a block number resolves to but never
//! what a hash holds, and no entry can go stale. Only results the cold path served are
//! kept, and while the node runs it never deletes the body or the receipts of a block (a
//! forkchoice update drops canonical-number entries only, and history is only ever
//! backfilled), so a cached result is served exactly when the cold path would serve it.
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
    sync::{Arc, LazyLock, Mutex},
};

use bytes::Bytes;
use ethrex_common::types::BlockHash;
use lru::LruCache;
use rayon::prelude::*;
use serde::Serialize;
use tokio::sync::{OnceCell, Semaphore, SemaphorePermit};

use crate::utils::RpcErr;

/// Shards each cache is split into.
const SHARDS: usize = 16;
/// Byte budget of the serialized blocks, hydrated or not.
const BLOCK_CACHE_BYTES: usize = 128 * 1024 * 1024;
/// Byte budget of the serialized block receipts.
const RECEIPTS_CACHE_BYTES: usize = 128 * 1024 * 1024;
/// Bytes charged per entry beyond its result: the key, the LRU node and its table slot.
const ENTRY_OVERHEAD: usize = 128;
/// Fewest transactions for which a build recovers senders and builds results in parallel.
pub(crate) const PARALLEL_BUILD_MIN_TXS: usize = 8;

/// The serialized results of `eth_getBlockByNumber`, `eth_getBlockByHash`,
/// `eth_getBlockReceipts` and `eth_getTransactionReceipt`. See the module docs.
pub struct RpcResultCache {
    blocks: ByteBoundedCache<(BlockHash, bool), Bytes>,
    receipts: ByteBoundedCache<BlockHash, Arc<BlockReceiptsJson>>,
    block_builds: SingleFlight<(BlockHash, bool), Bytes>,
    receipt_builds: SingleFlight<BlockHash, Arc<BlockReceiptsJson>>,
    /// Bounds the builds running at once, so a scan over cold blocks cannot take more
    /// threads than the node has cores.
    build_permits: Semaphore,
}

impl std::fmt::Debug for RpcResultCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RpcResultCache").finish_non_exhaustive()
    }
}

impl Default for RpcResultCache {
    fn default() -> Self {
        Self::new(BLOCK_CACHE_BYTES, RECEIPTS_CACHE_BYTES)
    }
}

impl RpcResultCache {
    fn new(block_bytes: usize, receipt_bytes: usize) -> Self {
        let cores = std::thread::available_parallelism().map_or(4, |cores| cores.get());
        Self {
            blocks: ByteBoundedCache::new(block_bytes),
            receipts: ByteBoundedCache::new(receipt_bytes),
            block_builds: SingleFlight::default(),
            receipt_builds: SingleFlight::default(),
            build_permits: Semaphore::new(cores),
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

    /// Waits for a turn to build a result.
    pub(crate) async fn build_permit(&self) -> Result<SemaphorePermit<'_>, RpcErr> {
        self.build_permits
            .acquire()
            .await
            .map_err(|error| RpcErr::Internal(error.to_string()))
    }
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
        let mut all = Vec::with_capacity(receipts.len().saturating_mul(1024).saturating_add(2));
        let mut ranges = Vec::with_capacity(receipts.len());
        all.push(b'[');
        for (index, receipt) in receipts.iter().enumerate() {
            if index > 0 {
                all.push(b',');
            }
            let start = all.len();
            serde_json::to_writer(&mut all, receipt)
                .map_err(|error| RpcErr::Internal(error.to_string()))?;
            ranges.push(start..all.len());
        }
        all.push(b']');
        // The budget charges the length, so the cache must not keep spare capacity.
        all.shrink_to_fit();
        Ok(Self {
            all: Bytes::from(all),
            receipts: ranges,
        })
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

/// The small pool RPC responses are built on, apart from the global one, which block
/// execution relies on. `None` when it cannot be built; callers then run on their own thread.
fn build_pool() -> Option<&'static rayon::ThreadPool> {
    static BUILD_POOL: LazyLock<Option<rayon::ThreadPool>> = LazyLock::new(|| {
        let cores = std::thread::available_parallelism().map_or(4, |cores| cores.get());
        rayon::ThreadPoolBuilder::new()
            .num_threads((cores / 4).clamp(1, 4))
            .thread_name(|index| format!("rpc-build-{index}"))
            .build()
            .ok()
    });
    BUILD_POOL.as_ref()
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
        Some(pool) if items.len() >= PARALLEL_BUILD_MIN_TXS => pool.install(|| {
            items
                .into_par_iter()
                .enumerate()
                .map(|(index, item)| f(index, item))
                .collect()
        }),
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
            pool.install(|| items.par_iter().map(&f).collect())
        }
        _ => items.iter().map(f).collect(),
    }
}

/// The cached value for `key`, or the one `build` makes, kept when found.
async fn get_or_build<K, V>(
    cache: &ByteBoundedCache<K, V>,
    builds: &SingleFlight<K, V>,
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
/// share its outcome. A build whose request is dropped mid-way is taken over by one of the
/// requests waiting on it, and a key whose requests are all gone is forgotten, built or not.
struct SingleFlight<K, V> {
    in_flight: Mutex<HashMap<K, Arc<Flight<V>>>>,
}

type Flight<V> = OnceCell<Result<Option<V>, RpcErr>>;

impl<K, V> Default for SingleFlight<K, V> {
    fn default() -> Self {
        Self {
            in_flight: Mutex::new(HashMap::new()),
        }
    }
}

impl<K: Hash + Eq + Clone, V: Clone> SingleFlight<K, V> {
    async fn run(
        &self,
        key: K,
        build: impl Future<Output = Result<Option<V>, RpcErr>>,
    ) -> Result<Option<V>, RpcErr> {
        let flight = self
            .in_flight
            .lock()
            .ok()
            .map(|mut in_flight| in_flight.entry(key.clone()).or_default().clone());
        let Some(flight) = flight else {
            // Building alone is always correct, only slower.
            return build.await;
        };
        // Leaves the map when this request ends, whether it finishes or is dropped mid-way.
        let request = FlightRequest {
            in_flight: &self.in_flight,
            key,
            flight: Some(flight),
        };
        match &request.flight {
            Some(flight) => flight.get_or_init(|| build).await.clone(),
            None => build.await,
        }
    }
}

/// A request's hold on the flight of its key.
struct FlightRequest<'a, K: Hash + Eq, V> {
    in_flight: &'a Mutex<HashMap<K, Arc<Flight<V>>>>,
    key: K,
    /// Always `Some` until dropped.
    flight: Option<Arc<Flight<V>>>,
}

impl<K: Hash + Eq, V> Drop for FlightRequest<'_, K, V> {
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
        Self {
            shards: (0..SHARDS)
                .map(|_| {
                    Mutex::new(Shard {
                        entries: LruCache::unbounded(),
                        bytes: 0,
                        max_bytes: max_bytes / SHARDS,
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
}
