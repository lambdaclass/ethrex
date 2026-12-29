use ahash::HashMap;
use alloy_primitives::U256;
use parking_lot::RwLock as PLRwLock;
use super::OrderId;
use revm::database::BundleState;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

/// An instance of a simulation result that has been cached.
#[derive(Debug, Clone)]
pub struct CachedSimulationState {
    pub bundle_state: BundleState,
    pub total_profit: U256,
    pub per_order_profits: Vec<(OrderId, U256)>,
}

/// An inner cache of simulation results, keyed by the ordering of the orders that produced the simulation state.
#[derive(Debug, Default)]
struct SimulationCache {
    inner_cache: HashMap<Vec<OrderId>, Arc<CachedSimulationState>>,
}

impl SimulationCache {
    /// Creates a new `SimulationCache`.
    pub fn new() -> Self {
        SimulationCache {
            inner_cache: HashMap::default(),
        }
    }
}

/// A shared instance of the simulation cache that can be used by many threads.
/// It provides thread-safe access and maintains statistics about cache usage.
#[derive(Debug, Clone)]
pub struct SharedSimulationCache {
    cache: Arc<PLRwLock<SimulationCache>>,
    cache_requests: Arc<AtomicUsize>,
    full_hits: Arc<AtomicUsize>,
    partial_hits: Arc<AtomicUsize>,
    number_of_order_simulations_saved: Arc<AtomicUsize>,
    number_of_order_simulations_requested: Arc<AtomicUsize>,
}

impl SharedSimulationCache {
    /// Creates a new `SharedSimulationCache`.
    pub fn new() -> Self {
        SharedSimulationCache {
            cache: Arc::new(PLRwLock::new(SimulationCache::new())),
            cache_requests: Arc::new(AtomicUsize::new(0)),
            full_hits: Arc::new(AtomicUsize::new(0)),
            partial_hits: Arc::new(AtomicUsize::new(0)),
            number_of_order_simulations_saved: Arc::new(AtomicUsize::new(0)),
            number_of_order_simulations_requested: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Retrieves the cached simulation state for the longest matching prefix of the given ordering.
    ///
    /// # Arguments
    ///
    /// * `ordering` - A reference to a vector of `OrderId`s representing the sequence of orders.
    ///
    /// # Returns
    ///
    /// A tuple containing:
    /// - An `Option` with the `Arc<CachedSimulationState>` if a matching prefix is found.
    /// - The index up to which the ordering was cached.
    pub fn get_cached_state(
        &self,
        ordering: &[OrderId],
    ) -> (Option<Arc<CachedSimulationState>>, usize) {
        let total_requested = ordering.len();
        self.number_of_order_simulations_requested
            .fetch_add(total_requested, Ordering::Relaxed);
        self.cache_requests.fetch_add(1, Ordering::Relaxed);

        let cache_lock = self.cache.read();
        let mut current_state: Option<Arc<CachedSimulationState>> = None;
        let mut last_cached_index = 0;

        let mut partial_key = ordering.to_owned();

        while !partial_key.is_empty() {
            if let Some(cached_result) = cache_lock.inner_cache.get(&partial_key) {
                current_state = Some(cached_result.clone());
                last_cached_index = partial_key.len();

                // Update statistics
                if last_cached_index == ordering.len() {
                    self.full_hits.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.partial_hits.fetch_add(1, Ordering::Relaxed);
                }
                self.number_of_order_simulations_saved
                    .fetch_add(last_cached_index, Ordering::Relaxed);

                break;
            }

            // Remove the last `OrderId` and try again with a shorter partial key
            partial_key.pop();
        }

        (current_state, last_cached_index)
    }

    /// Stores the simulation result for a given ordering in the shared cache.
    ///
    /// # Arguments
    ///
    /// * `ordering` - A reference to a vector of `OrderId`s representing the sequence of orders.
    /// * `cached_state` - The `CachedSimulationState` to store.
    pub fn store_cached_state(&self, ordering: &[OrderId], cached_state: CachedSimulationState) {
        let partial_key = ordering.to_owned();
        let new_state = Arc::new(cached_state);

        let mut cache_lock = self.cache.write();
        cache_lock.inner_cache.insert(partial_key, new_state);
    }

    /// Retrieves statistics about the cache usage.
    ///
    /// # Returns
    ///
    /// A tuple containing:
    /// - Number of full hits (complete ordering found in cache).
    /// - Number of partial hits (partial prefix found in cache).
    /// - Total number of order simulations saved.
    /// - Total number of order simulations requested.
    /// - Total number of cache requests.
    /// - Rate of full hits (%).
    /// - Rate of partial hits (%).
    /// - Cache efficiency (%).
    #[allow(dead_code)]
    pub fn stats(&self) -> (usize, usize, usize, usize, usize, f64, f64, f64) {
        let full_hits = self.full_hits.load(Ordering::Relaxed);
        let cache_requests = self.cache_requests.load(Ordering::Relaxed);
        let partial_hits = self.partial_hits.load(Ordering::Relaxed);
        let total_simulations_saved = self
            .number_of_order_simulations_saved
            .load(Ordering::Relaxed);
        let total_simulations_requested = self
            .number_of_order_simulations_requested
            .load(Ordering::Relaxed);

        let rate_of_full_hits = if total_simulations_requested > 0 {
            (full_hits as f64 / total_simulations_requested as f64) * 100.0
        } else {
            0.0
        };
        let rate_of_partial_hits = if total_simulations_requested > 0 {
            (partial_hits as f64 / total_simulations_requested as f64) * 100.0
        } else {
            0.0
        };
        let rate_of_cache_efficiency = if total_simulations_requested > 0 {
            (total_simulations_saved as f64 / total_simulations_requested as f64) * 100.0
        } else {
            0.0
        };

        (
            full_hits,
            partial_hits,
            total_simulations_saved,
            total_simulations_requested,
            cache_requests,
            rate_of_full_hits,
            rate_of_partial_hits,
            rate_of_cache_efficiency,
        )
    }
}

impl Default for SharedSimulationCache {
    fn default() -> Self {
        Self::new()
    }
}
