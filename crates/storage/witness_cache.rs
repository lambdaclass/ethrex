//! Execution witnesses kept serialized in memory, as the JSON `debug_executionWitness`
//! answers with, so a witness asked for again is served without reading, parsing or
//! serializing anything.
//!
//! A witness is fixed by its block's hash, so entries never go stale. The cache is held to a
//! byte budget and evicts its least recently used witnesses first; a witness larger than the
//! whole budget is served but not kept.
//!
//! A witness being built is registered under its block hash. A request for it then waits for
//! that build instead of starting its own, whether the build is a block import computing it in
//! the background or another request. When a build ends without a witness (it failed, was
//! dropped from a full queue, or its thread went away) its waiters are woken with nothing and
//! may build it themselves.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
};

use bytes::Bytes;
use ethrex_common::types::BlockHash;
use tokio::sync::watch;

/// Default byte budget: room for a few dozen large mainnet witnesses.
pub const DEFAULT_WITNESS_CACHE_BYTES: usize = 512 * 1024 * 1024;

/// Serialized witnesses by block hash, and the builds in flight.
#[derive(Debug)]
pub struct WitnessCache {
    budget: usize,
    state: Mutex<CacheState>,
}

#[derive(Debug, Default)]
struct CacheState {
    entries: HashMap<BlockHash, CachedWitness>,
    used_bytes: usize,
    /// Advances on every insert and hit; an entry's last value orders eviction.
    clock: u64,
    in_flight: HashMap<BlockHash, InFlight>,
    /// Tells builds apart, so an ended build never unregisters a later one for the same hash.
    next_build_id: u64,
}

#[derive(Debug)]
struct CachedWitness {
    json: Bytes,
    last_used: u64,
}

#[derive(Debug)]
struct InFlight {
    build_id: u64,
    receiver: watch::Receiver<Option<Bytes>>,
}

/// What a request for a witness finds in the cache.
#[derive(Debug)]
pub enum WitnessSlot {
    /// The witness, kept.
    Ready(Bytes),
    /// The witness is being built; wait for it.
    Pending(WitnessWaiter),
    /// Nothing kept or in flight: the caller builds it and publishes it through the guard.
    Build(WitnessPublisher),
}

/// What the cache holds for a witness, found without registering a build.
#[derive(Debug)]
pub enum WitnessLookup {
    /// The witness, kept.
    Ready(Bytes),
    /// The witness is being built; wait for it.
    Pending(WitnessWaiter),
    /// Nothing kept or in flight.
    Miss,
}

/// Waits for a witness another build is producing.
#[derive(Debug)]
pub struct WitnessWaiter {
    receiver: watch::Receiver<Option<Bytes>>,
}

impl WitnessWaiter {
    /// The witness, or `None` when its build ended without one.
    pub async fn wait(mut self) -> Option<Bytes> {
        self.receiver
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|json| json.clone())
    }
}

/// Owns a registered build. [`Self::publish`] keeps the witness and wakes the build's
/// waiters; dropping the guard without publishing unregisters the build and wakes them with
/// nothing.
#[derive(Debug)]
pub struct WitnessPublisher {
    cache: Arc<WitnessCache>,
    block_hash: BlockHash,
    build_id: u64,
    sender: watch::Sender<Option<Bytes>>,
}

impl WitnessPublisher {
    /// The block whose witness this build produces.
    pub fn block_hash(&self) -> BlockHash {
        self.block_hash
    }

    /// Keeps `json` and hands it to every request waiting for it.
    pub fn publish(self, json: Bytes) {
        {
            let mut state = self.cache.lock();
            self.unregister(&mut state);
            self.cache
                .insert_locked(&mut state, self.block_hash, json.clone());
        }
        self.sender.send_replace(Some(json));
        // `Drop` finds the build already unregistered.
    }

    fn unregister(&self, state: &mut CacheState) {
        if state
            .in_flight
            .get(&self.block_hash)
            .is_some_and(|in_flight| in_flight.build_id == self.build_id)
        {
            state.in_flight.remove(&self.block_hash);
        }
    }
}

impl Drop for WitnessPublisher {
    fn drop(&mut self) {
        let mut state = self.cache.lock();
        self.unregister(&mut state);
        // The sender drops after this, waking waiters that saw no witness.
    }
}

impl WitnessCache {
    /// An empty cache holding at most `budget` bytes of witnesses.
    pub fn new(budget: usize) -> Self {
        Self {
            budget,
            state: Mutex::new(CacheState::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, CacheState> {
        // The state stays consistent between statements, so a panic elsewhere while
        // holding the lock leaves nothing half-done.
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The kept witness of `block_hash`, if any.
    pub fn get(&self, block_hash: &BlockHash) -> Option<Bytes> {
        let mut state = self.lock();
        state.clock += 1;
        let clock = state.clock;
        let entry = state.entries.get_mut(block_hash)?;
        entry.last_used = clock;
        Some(entry.json.clone())
    }

    /// The kept witness of `block_hash`, a wait on its build, or a guard to build it with.
    pub fn slot(self: &Arc<Self>, block_hash: BlockHash) -> WitnessSlot {
        let mut state = self.lock();
        state.clock += 1;
        let clock = state.clock;
        if let Some(entry) = state.entries.get_mut(&block_hash) {
            entry.last_used = clock;
            return WitnessSlot::Ready(entry.json.clone());
        }
        if let Some(in_flight) = state.in_flight.get(&block_hash) {
            return WitnessSlot::Pending(WitnessWaiter {
                receiver: in_flight.receiver.clone(),
            });
        }
        WitnessSlot::Build(self.register_locked(&mut state, block_hash))
    }

    /// The kept witness of `block_hash`, or a wait on its build, under one lock: a build
    /// publishing meanwhile is found either in flight or kept.
    pub fn lookup(&self, block_hash: &BlockHash) -> WitnessLookup {
        let mut state = self.lock();
        state.clock += 1;
        let clock = state.clock;
        if let Some(entry) = state.entries.get_mut(block_hash) {
            entry.last_used = clock;
            return WitnessLookup::Ready(entry.json.clone());
        }
        match state.in_flight.get(block_hash) {
            Some(in_flight) => WitnessLookup::Pending(WitnessWaiter {
                receiver: in_flight.receiver.clone(),
            }),
            None => WitnessLookup::Miss,
        }
    }

    /// A guard to build the witness of `block_hash` with, unless it is already kept or being
    /// built.
    pub fn begin(self: &Arc<Self>, block_hash: BlockHash) -> Option<WitnessPublisher> {
        let mut state = self.lock();
        if state.entries.contains_key(&block_hash) || state.in_flight.contains_key(&block_hash) {
            return None;
        }
        Some(self.register_locked(&mut state, block_hash))
    }

    fn register_locked(
        self: &Arc<Self>,
        state: &mut CacheState,
        block_hash: BlockHash,
    ) -> WitnessPublisher {
        let (sender, receiver) = watch::channel(None);
        state.next_build_id += 1;
        let build_id = state.next_build_id;
        state
            .in_flight
            .insert(block_hash, InFlight { build_id, receiver });
        WitnessPublisher {
            cache: self.clone(),
            block_hash,
            build_id,
            sender,
        }
    }

    /// Whether the witness of `block_hash` is being built.
    pub fn is_in_flight(&self, block_hash: &BlockHash) -> bool {
        self.lock().in_flight.contains_key(block_hash)
    }

    /// Keeps `json` as the witness of `block_hash`.
    pub fn insert(&self, block_hash: BlockHash, json: Bytes) {
        let mut state = self.lock();
        self.insert_locked(&mut state, block_hash, json);
    }

    fn insert_locked(&self, state: &mut CacheState, block_hash: BlockHash, json: Bytes) {
        let size = json.len();
        if size > self.budget {
            return;
        }
        state.clock += 1;
        let clock = state.clock;
        if let Some(old) = state.entries.insert(
            block_hash,
            CachedWitness {
                json,
                last_used: clock,
            },
        ) {
            state.used_bytes = state.used_bytes.saturating_sub(old.json.len());
        }
        state.used_bytes += size;
        while state.used_bytes > self.budget {
            // A few dozen entries at most: a scan costs less than keeping an order.
            let Some(oldest) = state
                .entries
                .iter()
                .filter(|(hash, _)| **hash != block_hash)
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(hash, _)| *hash)
            else {
                break;
            };
            if let Some(evicted) = state.entries.remove(&oldest) {
                state.used_bytes = state.used_bytes.saturating_sub(evicted.json.len());
            }
        }
    }

    /// Bytes of witnesses kept.
    pub fn used_bytes(&self) -> usize {
        self.lock().used_bytes
    }

    /// Witnesses kept.
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    /// Whether no witness is kept.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for WitnessCache {
    fn default() -> Self {
        Self::new(DEFAULT_WITNESS_CACHE_BYTES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(n: u8) -> BlockHash {
        BlockHash::repeat_byte(n)
    }

    fn json(len: usize, fill: u8) -> Bytes {
        Bytes::from(vec![fill; len])
    }

    #[test]
    fn keeps_witnesses_within_the_budget_evicting_the_least_recently_used() {
        let cache = Arc::new(WitnessCache::new(300));
        cache.insert(hash(1), json(100, 1));
        cache.insert(hash(2), json(100, 2));
        cache.insert(hash(3), json(100, 3));
        // A hit makes block 1 the most recently used.
        assert!(cache.get(&hash(1)).is_some());
        cache.insert(hash(4), json(100, 4));

        assert_eq!(cache.used_bytes(), 300);
        assert!(
            cache.get(&hash(2)).is_none(),
            "least recently used goes first"
        );
        for n in [1, 3, 4] {
            assert_eq!(cache.get(&hash(n)), Some(json(100, n)));
        }
    }

    #[test]
    fn a_witness_larger_than_the_budget_is_not_kept() {
        let cache = Arc::new(WitnessCache::new(100));
        cache.insert(hash(1), json(50, 1));
        cache.insert(hash(2), json(101, 2));
        assert!(cache.get(&hash(2)).is_none());
        assert_eq!(cache.get(&hash(1)), Some(json(50, 1)));
        assert_eq!(cache.used_bytes(), 50);
    }

    #[test]
    fn replacing_a_witness_accounts_its_bytes_once() {
        let cache = Arc::new(WitnessCache::new(1000));
        cache.insert(hash(1), json(100, 1));
        cache.insert(hash(1), json(200, 1));
        assert_eq!(cache.used_bytes(), 200);
        assert_eq!(cache.len(), 1);
    }

    #[tokio::test]
    async fn requests_for_a_witness_being_built_wait_for_that_build() {
        let cache = Arc::new(WitnessCache::new(1000));
        let WitnessSlot::Build(publisher) = cache.slot(hash(1)) else {
            panic!("the first request builds");
        };
        let waiters: Vec<_> = (0..8)
            .map(|_| match cache.slot(hash(1)) {
                WitnessSlot::Pending(waiter) => tokio::spawn(waiter.wait()),
                other => panic!("expected to wait for the build, got {other:?}"),
            })
            .collect();
        assert!(cache.begin(hash(1)).is_none(), "one build per block");

        publisher.publish(json(10, 7));
        for waiter in waiters {
            assert_eq!(waiter.await.unwrap(), Some(json(10, 7)));
        }
        assert!(!cache.is_in_flight(&hash(1)));
        assert!(matches!(cache.slot(hash(1)), WitnessSlot::Ready(_)));
    }

    #[tokio::test]
    async fn a_build_dropped_without_a_witness_wakes_its_waiters_with_nothing() {
        let cache = Arc::new(WitnessCache::new(1000));
        let publisher = cache.begin(hash(1)).expect("nothing kept or in flight");
        let WitnessSlot::Pending(waiter) = cache.slot(hash(1)) else {
            panic!("expected to wait for the build");
        };
        let waiting = tokio::spawn(waiter.wait());
        drop(publisher);
        assert_eq!(waiting.await.unwrap(), None);
        assert!(!cache.is_in_flight(&hash(1)));
        // The next request builds it again.
        assert!(matches!(cache.slot(hash(1)), WitnessSlot::Build(_)));
    }

    /// A lookup SHALL find a witness kept or being built, and register no build of its own.
    #[tokio::test]
    async fn a_lookup_finds_a_kept_or_pending_witness_and_registers_nothing() {
        let cache = Arc::new(WitnessCache::new(1000));
        assert!(matches!(cache.lookup(&hash(1)), WitnessLookup::Miss));
        assert!(!cache.is_in_flight(&hash(1)), "a miss registers no build");

        let publisher = cache.begin(hash(1)).expect("nothing kept or in flight");
        let WitnessLookup::Pending(waiter) = cache.lookup(&hash(1)) else {
            panic!("expected to wait for the build");
        };
        let waiting = tokio::spawn(waiter.wait());
        publisher.publish(json(10, 7));
        assert_eq!(waiting.await.unwrap(), Some(json(10, 7)));
        assert!(
            matches!(cache.lookup(&hash(1)), WitnessLookup::Ready(kept) if kept == json(10, 7))
        );
    }

    #[test]
    fn an_ended_build_leaves_a_later_build_for_the_same_block_registered() {
        let cache = Arc::new(WitnessCache::new(1000));
        let first = cache.begin(hash(1)).unwrap();
        // Unregister `first` by hand, as if it had ended, then register a second build.
        cache.lock().in_flight.remove(&hash(1));
        let second = cache.begin(hash(1)).unwrap();
        drop(first);
        assert!(cache.is_in_flight(&hash(1)));
        drop(second);
        assert!(!cache.is_in_flight(&hash(1)));
    }
}
