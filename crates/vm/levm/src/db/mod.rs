use crate::{errors::DatabaseError, precompiles::PrecompileCache};
use ethrex_common::seeded_hash::{SeededHashMap, SeededHashSet};
use ethrex_common::{
    Address, H256, U256,
    constants::EMPTY_KECCAK_HASH,
    types::{AccountState, AccountUpdate, ChainConfig, Code, CodeMetadata},
};
use std::sync::{
    Arc, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
    atomic::{AtomicU64, Ordering},
};

pub mod gen_db;

/// Distinct-cold-key count above which a prefetch routes to the sorted, sharded
/// batch read instead of per-key parallel point-gets. Shared by the account and
/// storage prefetch gates here and by the merkle trie-node prefetch gate in
/// `ethrex-blockchain`, so tuning it moves all three together. ~16384 cold
/// accesses is ~34M gas of cold reads: above ordinary cold blocks, below the
/// large-state blocks these paths target. Tunable.
pub const BLOATED_BATCH_THRESHOLD: usize = 16_384;

// Type aliases for cache storage maps, all seeded like `TransientStorage`: transactions
// choose which addresses and slots get cached, and which deployed code, whose hash its
// deployer can grind (see `ethrex_common::seeded_hash`).
type AccountCache = SeededHashMap<Address, AccountState>;
type StorageCache = SeededHashMap<(Address, H256), U256>;
type CodeCache = SeededHashMap<H256, Code>;
/// Number of independent RwLock shards for `CachingDatabase` accounts and storage delta maps.
/// Power of two; eliminates cross-thread RwLock contention between Core 0, Wave-1, Wave-2,
/// and prefetch workers.
const CACHE_SHARDS: usize = 16;
const CACHE_SHARD_MASK: u64 = 15;

fn shard_hash_seed() -> u64 {
    static SEED: OnceLock<u64> = OnceLock::new();
    *SEED.get_or_init(|| {
        use std::hash::{BuildHasher, Hasher};
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(0x9e37_79b9_7f4a_7c15);
        h.finish()
    })
}

#[inline]
fn account_shard_idx(addr: &Address) -> usize {
    let b = addr.as_fixed_bytes();
    let w0 = u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
    let w1 = u64::from_le_bytes([b[12], b[13], b[14], b[15], b[16], b[17], b[18], b[19]]);
    let mixed = (w0 ^ shard_hash_seed()).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ w1;
    usize::try_from((mixed ^ (mixed >> 32)) & CACHE_SHARD_MASK).unwrap_or(0)
}

#[inline]
fn storage_shard_idx(addr: &Address, key: &H256) -> usize {
    let a = addr.as_fixed_bytes();
    let k = key.as_fixed_bytes();
    let w0 = u64::from_le_bytes([a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]]);
    let w1 = u64::from_le_bytes([k[0], k[1], k[2], k[3], k[4], k[5], k[6], k[7]]);
    // Mix the trailing key word (where small sequential Solidity slot indices live)
    // BEFORE multiplying so consecutive slots spread uniformly across all shards.
    let w2 = u64::from_be_bytes([k[24], k[25], k[26], k[27], k[28], k[29], k[30], k[31]]);
    let mixed =
        (w0 ^ w1 ^ w2.rotate_left(17) ^ shard_hash_seed()).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    usize::try_from((mixed ^ (mixed >> 32)) & CACHE_SHARD_MASK).unwrap_or(0)
}

/// State a [`CachingDatabase`] held at the end of a block, moved out so the next block's
/// cache can start from it instead of empty.
#[derive(Default)]
pub struct CarriedEntries {
    pub accounts: AccountCache,
    pub storage: StorageCache,
    /// Additional non-empty sharded delta maps moved out of `CachingDatabase::take_entries`
    /// without flattening/rehashing on Core 0; merged off-thread in `carry_block_writes`.
    pub account_shards: Vec<AccountCache>,
    pub storage_shards: Vec<StorageCache>,
    pub code: CodeCache,
    /// Sum of [`Code::size`] over `code`.
    pub code_bytes: u64,
    /// The block's state changes, in execution order: what the entries above need
    /// applied to describe the state after the block instead of before it.
    pub writes: Vec<AccountUpdate>,
    /// Optional read-only carried base attached via `seed_entries`; merged in place off the
    /// critical path inside `carry_block_writes` when uniquely owned (`Arc::try_unwrap`).
    pub prev_carried: Option<Arc<CarriedEntries>>,
}

/// Touched-key snapshot returned by [`CachingDatabase::touched_keys_where`].
pub struct TouchedKeys {
    /// Touched accounts with their storage roots.
    pub accounts: Vec<(Address, H256)>,
    /// Touched storage slots as `(account address, slot key)`.
    pub slots: Vec<(Address, H256)>,
}

pub trait Database: Send + Sync {
    fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError>;
    fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError>;
    fn get_block_hash(&self, block_number: u64) -> Result<H256, DatabaseError>;
    fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError>;
    fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError>;
    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError>;
    /// Access the precompile cache, if available at this database layer.
    fn precompile_cache(&self) -> Option<&PrecompileCache> {
        None
    }
    /// The account state this layer already holds in memory, without reading the backing
    /// store. Default: `None`, for layers that keep nothing.
    fn cached_account_state(&self, _address: Address) -> Option<AccountState> {
        None
    }
    /// Non-blocking variant of [`Self::cached_account_state`]: returns `None` if an internal
    /// cache lock is write-contended, or `Some(opt)` with the cached state (if present).
    fn try_cached_account_state(&self, address: Address) -> Option<Option<AccountState>> {
        Some(self.cached_account_state(address))
    }
    /// The storage value this layer already holds in memory, without reading the backing
    /// store. Default: `None`.
    fn cached_storage_value(&self, _address: Address, _key: H256) -> Option<U256> {
        None
    }
    /// Non-blocking variant of [`Self::cached_storage_value`]: returns `None` if an internal
    /// cache lock is write-contended, or `Some(opt)` with the cached value (if present).
    fn try_cached_storage_value(&self, address: Address, key: H256) -> Option<Option<U256>> {
        Some(self.cached_storage_value(address, key))
    }
    /// The bytecode this layer already holds in memory, without reading the backing store.
    /// Default: `None`.
    fn cached_account_code(&self, _code_hash: H256) -> Option<Code> {
        None
    }
    /// The code metadata (length) this layer already holds in memory, without reading the
    /// backing store. Default: `None`.
    fn cached_code_metadata(&self, _code_hash: H256) -> Option<CodeMetadata> {
        None
    }
    /// Records state changes the block's execution made, as it sends them to the
    /// merkleizer. Default: dropped.
    fn record_block_writes(&self, _updates: &[AccountUpdate]) {}
    /// Moves out everything this layer holds in memory, leaving it empty. Default: `None`,
    /// for layers that keep nothing.
    fn take_entries(&self) -> Option<CarriedEntries> {
        None
    }
    /// Adds `entries` this layer does not hold yet. They must describe the same state as
    /// this layer's backing store. Default: dropped.
    fn seed_entries(&self, _entries: CarriedEntries) {}
    /// Batch lookup. Default: loop. Backends with a batched read path (e.g. rocksdb
    /// `multi_get_cf` on the flat key-value table) should override this and the
    /// caching layer above will dispatch to it.
    fn get_account_states_batch(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<AccountState>, DatabaseError> {
        addresses
            .iter()
            .map(|a| self.get_account_state(*a))
            .collect()
    }
    /// Like [`Self::get_account_states_batch`], also returning classified backing-store read
    /// counts (excluding per-backend and trie-cache hits).
    fn get_account_states_batch_counted(
        &self,
        addresses: &[Address],
    ) -> Result<
        (
            Vec<AccountState>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        let start = std::time::Instant::now();
        let states = self.get_account_states_batch(addresses)?;
        Ok((
            states,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts::from_batch(
                start.elapsed(),
                addresses.len(),
            ),
        ))
    }
    /// Batch bytecode lookup, aligned to `code_hashes`. `None` means the hash is absent
    /// from the database. Default: loop. Backends with a batched read path (e.g. rocksdb
    /// `multi_get_cf` on the account-codes table) should override this; the caching layer
    /// above dispatches to it from [`Self::prefetch_codes`].
    fn get_account_codes_batch(
        &self,
        code_hashes: &[H256],
    ) -> Result<Vec<Option<Code>>, DatabaseError> {
        code_hashes
            .iter()
            .map(|h| self.get_account_code(*h).map(Some))
            .collect()
    }
    /// Like [`Self::get_account_codes_batch`], also returning classified backing-store read
    /// counts timed before bytecode/jumpdest decoding (excluding in-memory cache hits).
    fn get_account_codes_batch_counted(
        &self,
        code_hashes: &[H256],
    ) -> Result<
        (
            Vec<Option<Code>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        let scope = ethrex_common::utils::backend_read_metrics::Scope::enter();
        let codes = self.get_account_codes_batch(code_hashes)?;
        let (disk, total) = scope.take();
        Ok((
            codes,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts::from_point_reads(
                disk, total,
            ),
        ))
    }
    /// Batch storage-slot lookup. Default: loop. Backends with a batched read
    /// path (e.g. rocksdb `multi_get_cf` on the storage flat key-value table)
    /// should override this and the caching layer above will dispatch to it.
    fn get_storage_values_batch(
        &self,
        keys: &[(Address, H256)],
    ) -> Result<Vec<U256>, DatabaseError> {
        keys.iter()
            .map(|&(addr, key)| self.get_storage_value(addr, key))
            .collect()
    }
    /// Like [`Self::get_storage_values_batch`], also returning classified backing-store read
    /// counts (excluding skipped non-existent accounts, per-backend cache hits, and trie-cache hits).
    fn get_storage_values_batch_counted(
        &self,
        keys: &[(Address, H256)],
    ) -> Result<
        (
            Vec<U256>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        let start = std::time::Instant::now();
        let values = self.get_storage_values_batch(keys)?;
        Ok((
            values,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts::from_batch(
                start.elapsed(),
                keys.len(),
            ),
        ))
    }

    /// Byte budget for warming bytecode ahead of execution, as measured by [`Code::size`].
    ///
    /// Bounds the bytecode a block warm reads speculatively, since a block access list
    /// does not say which of its addresses were accessed for their code. Backends holding
    /// a bytecode cache report its capacity, which is how much the node was configured to
    /// keep resident; the default is the floor for a backend without one.
    fn code_cache_budget_bytes(&self) -> u64 {
        64 * 1024 * 1024
    }

    /// Prefetch a batch of bytecodes into the cache. Default: sequential fallback.
    ///
    /// Returns the total [`Code::size`] warmed, so a caller warming a whole block can
    /// hold itself to [`Self::code_cache_budget_bytes`]. An absent hash is not an error:
    /// warming has nothing to do for it and the executor reports it if reached.
    fn prefetch_codes(&self, code_hashes: &[H256]) -> Result<u64, DatabaseError> {
        let mut warmed = 0u64;
        for &hash in code_hashes {
            if let Ok(code) = self.get_account_code(hash) {
                warmed = warmed.saturating_add(u64::try_from(code.size()).unwrap_or(u64::MAX));
            }
        }
        Ok(warmed)
    }
    /// Like [`Self::prefetch_codes`], optionally measuring pure backing-store bytecode read
    /// counts (timed before jumpdest decoding, excluding cache hits).
    fn prefetch_codes_batched(
        &self,
        code_hashes: &[H256],
        measure_io: bool,
    ) -> Result<
        (
            u64,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        let scope = measure_io.then(ethrex_common::utils::backend_read_metrics::Scope::enter);
        let warmed = self.prefetch_codes(code_hashes)?;
        let counts = scope.map_or(
            ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
            |s| {
                let (disk, total) = s.take();
                ethrex_common::utils::backend_read_metrics::BatchReadCounts::from_point_reads(
                    disk, total,
                )
            },
        );
        Ok((warmed, counts))
    }
    /// Prefetch a batch of accounts into the cache. Default: sequential fallback.
    fn prefetch_accounts(&self, addresses: &[Address]) -> Result<(), DatabaseError> {
        for &addr in addresses {
            self.get_account_state(addr)?;
        }
        Ok(())
    }
    /// Prefetch a batch of storage slots into the cache. Default: sequential fallback.
    fn prefetch_storage(&self, keys: &[(Address, H256)]) -> Result<(), DatabaseError> {
        for &(addr, key) in keys {
            self.get_storage_value(addr, key)?;
        }
        Ok(())
    }
    /// Returns `true` only if `address` was already resident in the pre-block carried cache
    /// before this block's warming and execution began.
    fn has_carried_account(&self, _address: Address) -> bool {
        false
    }
    /// Returns `true` only if `(address, key)` was already resident in the pre-block carried
    /// cache before this block's warming and execution began.
    fn has_carried_storage(&self, _address: Address, _key: H256) -> bool {
        false
    }
    /// Returns `true` only if `code_hash` was already resident in the pre-block carried cache
    /// before this block's warming and execution began.
    fn has_carried_code(&self, _code_hash: H256) -> bool {
        false
    }
    /// Prefetch a batch of accounts directly through the backend's batched `multi_get`
    /// path (e.g. RocksDB sorted `batched_multi_get_cf_opt` + `io_uring`) regardless of
    /// [`BLOATED_BATCH_THRESHOLD`], returning `(code_hashes, read_counts)` where
    /// `read_counts` holds classified per-shard backing-store disk/warm counts (excluding cache hits).
    /// Default: falls back to [`Self::prefetch_accounts`].
    fn prefetch_accounts_batched(
        &self,
        addresses: &[Address],
        measure_io: bool,
    ) -> Result<
        (
            Vec<H256>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        let start = measure_io.then(std::time::Instant::now);
        self.prefetch_accounts(addresses)?;
        let counts = start.map_or(
            ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
            |t| {
                ethrex_common::utils::backend_read_metrics::BatchReadCounts::from_batch(
                    t.elapsed(),
                    addresses.len(),
                )
            },
        );
        let mut hashes = Vec::new();
        for &addr in addresses {
            if let Ok(state) = self.get_account_state(addr)
                && state.code_hash != *EMPTY_KECCAK_HASH
            {
                hashes.push(state.code_hash);
            }
        }
        Ok((hashes, counts))
    }
    /// Prefetch a batch of storage slots directly through the backend's batched `multi_get`
    /// path (e.g. RocksDB sorted `batched_multi_get_cf_opt` + `io_uring`) regardless of
    /// [`BLOATED_BATCH_THRESHOLD`], returning classified per-shard backing-store disk/warm counts
    /// (excluding cache hits). Default: falls back to [`Self::prefetch_storage`].
    fn prefetch_storage_batched(
        &self,
        keys: &[(Address, H256)],
        measure_io: bool,
    ) -> Result<ethrex_common::utils::backend_read_metrics::BatchReadCounts, DatabaseError> {
        let start = measure_io.then(std::time::Instant::now);
        self.prefetch_storage(keys)?;
        Ok(start.map_or(
            ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
            |t| {
                ethrex_common::utils::backend_read_metrics::BatchReadCounts::from_batch(
                    t.elapsed(),
                    keys.len(),
                )
            },
        ))
    }
}

/// A database wrapper that caches state lookups for parallel pre-warming.
///
/// This enables parallel warming workers to share cached data, and allows
/// the sequential execution phase to reuse warmed state. Reduces redundant
/// database/trie lookups when multiple transactions touch the same accounts.
///
/// Thread-safe via RwLock - optimized for read-heavy concurrent access.
///
/// This caching database is inspired by reth's overlay/proof worker cache.
///
/// Besides the per-block warmer/executor sharing above, the mempool
/// prewarmer builds one instance per slot and publishes it across the block
/// boundary: `execute_block_pipeline` seeds the *next* block's execution
/// with it when the parent state and fork match (see
/// `ethrex-blockchain::prewarm`).
///
/// # Invariant
///
/// Because one instance is shared across the block boundary (and the
/// prewarmer may still be filling it while the next block executes), every
/// cached entry must be a pure function of the parent state root. A cache
/// layer whose entries also depend on the executing block (fork, number,
/// timestamp, ...) needs a matching handoff guard in
/// `execute_block_pipeline` — see `precompile_cache`, whose fork-dependent
/// entries are covered by the fork-equality check there.
pub struct CachingDatabase {
    inner: Arc<dyn Database>,
    /// Immutable carried parent-state snapshot attached via `seed_entries` in O(1) without
    /// rehashing or locking on Core 0. Checked lock-free before the mutable delta shards.
    carried: OnceLock<Arc<CarriedEntries>>,
    /// Sharded delta cache for account states read during this slot/block.
    accounts: [RwLock<AccountCache>; CACHE_SHARDS],
    /// Sharded delta cache for storage slots read during this slot/block.
    storage: [RwLock<StorageCache>; CACHE_SHARDS],
    /// Cached contract code (delta over `carried`).
    code: RwLock<CodeCache>,
    /// Cached code lengths for accounts whose bytecode has not been loaded into `code`.
    code_metadata: RwLock<SeededHashMap<H256, CodeMetadata>>,
    /// Sum of [`Code::size`] over `code`. Nothing is evicted from the map, so a long-lived
    /// instance (the mempool prewarmer keeps one for a whole slot) uses this to bound
    /// how much bytecode it keeps.
    code_bytes: AtomicU64,
    /// Shared precompile result cache (warmer populates, executor reuses).
    /// `None` when the cache is disabled via `BlockchainOptions::precompile_cache_enabled = false`.
    precompile_cache: Option<PrecompileCache>,
    /// Cached chain config (constant for the lifetime of this database)
    chain_config: OnceLock<ChainConfig>,
    /// State changes the block's execution made, kept so the cache can be carried to the
    /// next block.
    block_writes: std::sync::Mutex<Vec<AccountUpdate>>,
}

impl CachingDatabase {
    pub fn new(inner: Arc<dyn Database>, precompile_cache_enabled: bool) -> Self {
        Self {
            inner,
            carried: OnceLock::new(),
            accounts: std::array::from_fn(|_| RwLock::new(AccountCache::default())),
            storage: std::array::from_fn(|_| RwLock::new(StorageCache::default())),
            code: RwLock::new(CodeCache::default()),
            code_metadata: RwLock::new(SeededHashMap::default()),
            code_bytes: AtomicU64::new(0),
            precompile_cache: precompile_cache_enabled.then(PrecompileCache::new),
            chain_config: OnceLock::new(),
            block_writes: std::sync::Mutex::new(Vec::new()),
        }
    }

    #[inline]
    fn read_account_shard(
        &self,
        addr: &Address,
    ) -> Result<RwLockReadGuard<'_, AccountCache>, DatabaseError> {
        #[expect(
            clippy::indexing_slicing,
            reason = "account_shard_idx masked to CACHE_SHARDS"
        )]
        self.accounts[account_shard_idx(addr)]
            .read()
            .map_err(poison_error_to_db_error)
    }

    #[inline]
    fn write_account_shard(
        &self,
        addr: &Address,
    ) -> Result<RwLockWriteGuard<'_, AccountCache>, DatabaseError> {
        #[expect(
            clippy::indexing_slicing,
            reason = "account_shard_idx masked to CACHE_SHARDS"
        )]
        self.accounts[account_shard_idx(addr)]
            .write()
            .map_err(poison_error_to_db_error)
    }

    #[inline]
    fn read_storage_shard(
        &self,
        addr: &Address,
        key: &H256,
    ) -> Result<RwLockReadGuard<'_, StorageCache>, DatabaseError> {
        #[expect(
            clippy::indexing_slicing,
            reason = "storage_shard_idx masked to CACHE_SHARDS"
        )]
        self.storage[storage_shard_idx(addr, key)]
            .read()
            .map_err(poison_error_to_db_error)
    }

    #[inline]
    fn write_storage_shard(
        &self,
        addr: &Address,
        key: &H256,
    ) -> Result<RwLockWriteGuard<'_, StorageCache>, DatabaseError> {
        #[expect(
            clippy::indexing_slicing,
            reason = "storage_shard_idx masked to CACHE_SHARDS"
        )]
        self.storage[storage_shard_idx(addr, key)]
            .write()
            .map_err(poison_error_to_db_error)
    }

    /// Total [`Code::size`] of the bytecode this cache holds in its mutable delta map
    /// (plus any carried snapshot, deduplicated when both exist).
    pub fn code_bytes(&self) -> u64 {
        let delta = self.code_bytes.load(Ordering::Relaxed);
        let Some(carried) = self.carried.get() else {
            return delta;
        };
        if delta == 0 {
            return carried.code_bytes;
        }
        // Only called in tests or prewarm budget checks; deduplicate exact overlap when both
        // layers contain code.
        let Ok(guard) = self.read_code() else {
            return carried.code_bytes.saturating_add(delta);
        };
        let mut total = carried.code_bytes;
        for (hash, code) in guard.iter() {
            if !carried.code.contains_key(hash) {
                total = total.saturating_add(u64::try_from(code.size()).unwrap_or(u64::MAX));
            }
        }
        total
    }

    /// Inserts `code` if absent and counts its size once.
    fn keep_code(&self, cache: &mut CodeCache, code_hash: H256, code: Code) {
        if let std::collections::hash_map::Entry::Vacant(entry) = cache.entry(code_hash) {
            let size = u64::try_from(code.size()).unwrap_or(u64::MAX);
            entry.insert(code);
            self.code_bytes.fetch_add(size, Ordering::Relaxed);
        }
    }

    fn read_code(&self) -> Result<RwLockReadGuard<'_, CodeCache>, DatabaseError> {
        self.code.read().map_err(poison_error_to_db_error)
    }

    fn write_code(&self) -> Result<RwLockWriteGuard<'_, CodeCache>, DatabaseError> {
        self.code.write().map_err(poison_error_to_db_error)
    }

    /// Per-slot parallel point-gets, in `missing` order. Warm-optimal fan-out
    /// for normal-sized prefetch batches; bloated batches use the sorted batch
    /// multi_get instead (see `prefetch_storage`).
    #[cfg(feature = "rayon")]
    fn point_get_storage_many(
        &self,
        missing: &[(Address, H256)],
    ) -> Result<Vec<U256>, DatabaseError> {
        use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
        missing
            .par_iter()
            .map(|&(addr, key)| self.inner.get_storage_value(addr, key))
            .collect()
    }

    #[cfg(not(feature = "rayon"))]
    fn point_get_storage_many(
        &self,
        missing: &[(Address, H256)],
    ) -> Result<Vec<U256>, DatabaseError> {
        missing
            .iter()
            .map(|&(addr, key)| self.inner.get_storage_value(addr, key))
            .collect()
    }

    /// Snapshot of the touched key sets matching the given filters: cached
    /// accounts (with their storage roots) and cached storage slot keys. The
    /// filters let a caller that tracks already-processed keys collect only
    /// the delta, keeping the per-call allocation O(new) while the scan
    /// stays O(cache).
    pub fn touched_keys_where(
        &self,
        account_filter: &dyn Fn(&Address) -> bool,
        slot_filter: &dyn Fn(&(Address, H256)) -> bool,
    ) -> TouchedKeys {
        let mut accounts = Vec::new();
        for shard in &self.accounts {
            if let Ok(a) = shard.read() {
                accounts.extend(
                    a.iter()
                        .filter(|(addr, _)| account_filter(addr))
                        .map(|(addr, st)| (*addr, st.storage_root)),
                );
            }
        }
        let mut storage = Vec::new();
        for shard in &self.storage {
            if let Ok(s) = shard.read() {
                storage.extend(s.keys().filter(|k| slot_filter(k)).copied());
            }
        }
        TouchedKeys {
            accounts,
            slots: storage,
        }
    }

    /// Per-account parallel point-gets, in `missing` order. Warm-optimal fan-out
    /// for normal-sized prefetch batches; large batches use the sorted sharded
    /// multi_get instead (see `prefetch_accounts`).
    #[cfg(feature = "rayon")]
    fn point_get_accounts_many(
        &self,
        missing: &[Address],
    ) -> Result<Vec<AccountState>, DatabaseError> {
        use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
        missing
            .par_iter()
            .map(|&addr| self.inner.get_account_state(addr))
            .collect()
    }

    #[cfg(not(feature = "rayon"))]
    fn point_get_accounts_many(
        &self,
        missing: &[Address],
    ) -> Result<Vec<AccountState>, DatabaseError> {
        missing
            .iter()
            .map(|&addr| self.inner.get_account_state(addr))
            .collect()
    }
}

fn poison_error_to_db_error<T>(err: PoisonError<T>) -> DatabaseError {
    DatabaseError::Custom(format!("Cache lock poisoned: {err}"))
}

/// Adds the entries of `other` that `map` lacks. Walks whichever of the two is smaller, so
/// that a large carried set added to a small cache, or the reverse, costs the small one's
/// size. Both describe the same state, so which copy of a key is kept does not matter.
fn add_missing<K: Eq + std::hash::Hash, V>(
    map: &mut SeededHashMap<K, V>,
    mut other: SeededHashMap<K, V>,
) {
    if other.len() > map.len() {
        std::mem::swap(map, &mut other);
    }
    for (key, value) in other {
        map.entry(key).or_insert(value);
    }
}

impl Database for CachingDatabase {
    fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
        // Lock-free carried snapshot check first (hits 80-90% of hot state with zero locking).
        if let Some(carried) = self.carried.get()
            && let Some(&state) = carried.accounts.get(&address)
        {
            return Ok(state);
        }
        // Check sharded delta cache.
        if let Some(state) = self.read_account_shard(&address)?.get(&address).copied() {
            return Ok(state);
        }

        // Cache miss: query underlying database
        let state = self.inner.get_account_state(address)?;

        // Populate delta shard (AccountState is Copy, no clone needed)
        self.write_account_shard(&address)?.insert(address, state);

        Ok(state)
    }

    fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
        // Lock-free carried snapshot check first.
        if let Some(carried) = self.carried.get()
            && let Some(&value) = carried.storage.get(&(address, key))
        {
            return Ok(value);
        }
        // Check sharded delta cache.
        if let Some(value) = self
            .read_storage_shard(&address, &key)?
            .get(&(address, key))
            .copied()
        {
            return Ok(value);
        }

        // Cache miss: query underlying database
        let value = self.inner.get_storage_value(address, key)?;

        // Populate delta shard (U256 is Copy, no clone needed)
        self.write_storage_shard(&address, &key)?
            .insert((address, key), value);

        Ok(value)
    }

    fn get_block_hash(&self, block_number: u64) -> Result<H256, DatabaseError> {
        // Block hashes don't benefit much from caching here
        // (they're already cached in StoreVmDatabase)
        self.inner.get_block_hash(block_number)
    }

    fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
        if let Some(cfg) = self.chain_config.get() {
            return Ok(*cfg);
        }
        let cfg = self.inner.get_chain_config()?;
        // Ignore set error: another thread may have raced us; re-read the winner.
        let _ = self.chain_config.set(cfg);
        Ok(*self.chain_config.get().unwrap_or(&cfg))
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
        // Lock-free carried snapshot check first.
        if let Some(carried) = self.carried.get()
            && let Some(code) = carried.code.get(&code_hash)
        {
            return Ok(code.clone());
        }
        // Check delta cache.
        if let Some(code) = self.read_code()?.get(&code_hash).cloned() {
            return Ok(code);
        }

        // Cache miss: query underlying database
        let code = self.inner.get_account_code(code_hash)?;

        // Populate cache (Code contains Bytes which is ref-counted, clone is cheap)
        self.keep_code(&mut *self.write_code()?, code_hash, code.clone());

        Ok(code)
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
        if let Some(carried) = self.carried.get()
            && let Some(code) = carried.code.get(&code_hash)
        {
            return Ok(CodeMetadata {
                length: u64::try_from(code.len()).unwrap_or(u64::MAX),
            });
        }
        if let Some(code) = self.read_code()?.get(&code_hash) {
            return Ok(CodeMetadata {
                length: u64::try_from(code.len()).unwrap_or(u64::MAX),
            });
        }
        if let Some(meta) = self
            .code_metadata
            .read()
            .map_err(poison_error_to_db_error)?
            .get(&code_hash)
            .copied()
        {
            return Ok(meta);
        }
        let meta = self.inner.get_code_metadata(code_hash)?;
        if let Ok(mut guard) = self.code_metadata.write() {
            guard.insert(code_hash, meta);
        }
        Ok(meta)
    }

    fn precompile_cache(&self) -> Option<&PrecompileCache> {
        self.precompile_cache.as_ref()
    }

    fn has_carried_account(&self, address: Address) -> bool {
        self.carried
            .get()
            .is_some_and(|c| c.accounts.contains_key(&address))
    }

    fn has_carried_storage(&self, address: Address, key: H256) -> bool {
        self.carried
            .get()
            .is_some_and(|c| c.storage.contains_key(&(address, key)))
    }

    fn has_carried_code(&self, code_hash: H256) -> bool {
        self.carried
            .get()
            .is_some_and(|c| c.code.contains_key(&code_hash))
    }

    fn cached_account_state(&self, address: Address) -> Option<AccountState> {
        if let Some(carried) = self.carried.get()
            && let Some(&state) = carried.accounts.get(&address)
        {
            return Some(state);
        }
        self.read_account_shard(&address)
            .ok()?
            .get(&address)
            .copied()
    }

    fn try_cached_account_state(&self, address: Address) -> Option<Option<AccountState>> {
        if let Some(carried) = self.carried.get()
            && let Some(&state) = carried.accounts.get(&address)
        {
            return Some(Some(state));
        }
        #[expect(
            clippy::indexing_slicing,
            reason = "account_shard_idx masked to CACHE_SHARDS"
        )]
        match self.accounts[account_shard_idx(&address)].try_read() {
            Ok(guard) => Some(guard.get(&address).copied()),
            Err(std::sync::TryLockError::WouldBlock) => None,
            Err(std::sync::TryLockError::Poisoned(_)) => Some(None),
        }
    }

    fn cached_storage_value(&self, address: Address, key: H256) -> Option<U256> {
        if let Some(carried) = self.carried.get()
            && let Some(&value) = carried.storage.get(&(address, key))
        {
            return Some(value);
        }
        self.read_storage_shard(&address, &key)
            .ok()?
            .get(&(address, key))
            .copied()
    }

    fn try_cached_storage_value(&self, address: Address, key: H256) -> Option<Option<U256>> {
        if let Some(carried) = self.carried.get()
            && let Some(&value) = carried.storage.get(&(address, key))
        {
            return Some(Some(value));
        }
        #[expect(
            clippy::indexing_slicing,
            reason = "storage_shard_idx masked to CACHE_SHARDS"
        )]
        match self.storage[storage_shard_idx(&address, &key)].try_read() {
            Ok(guard) => Some(guard.get(&(address, key)).copied()),
            Err(std::sync::TryLockError::WouldBlock) => None,
            Err(std::sync::TryLockError::Poisoned(_)) => Some(None),
        }
    }

    fn cached_account_code(&self, code_hash: H256) -> Option<Code> {
        if let Some(carried) = self.carried.get()
            && let Some(code) = carried.code.get(&code_hash)
        {
            return Some(code.clone());
        }
        self.read_code().ok()?.get(&code_hash).cloned()
    }

    fn cached_code_metadata(&self, code_hash: H256) -> Option<CodeMetadata> {
        if let Some(carried) = self.carried.get()
            && let Some(code) = carried.code.get(&code_hash)
        {
            return Some(CodeMetadata {
                length: u64::try_from(code.len()).unwrap_or(u64::MAX),
            });
        }
        if let Some(code) = self.read_code().ok()?.get(&code_hash) {
            return Some(CodeMetadata {
                length: u64::try_from(code.len()).unwrap_or(u64::MAX),
            });
        }
        self.code_metadata.read().ok()?.get(&code_hash).copied()
    }

    fn record_block_writes(&self, updates: &[AccountUpdate]) {
        if let Ok(mut writes) = self.block_writes.lock() {
            writes.extend_from_slice(updates);
        }
    }

    fn take_entries(&self) -> Option<CarriedEntries> {
        let writes = std::mem::take(&mut *self.block_writes.lock().ok()?);
        let mut account_shards = Vec::new();
        for shard in &self.accounts {
            let taken = std::mem::take(&mut *shard.write().ok()?);
            if !taken.is_empty() {
                account_shards.push(taken);
            }
        }
        let accounts = account_shards.pop().unwrap_or_default();
        let mut storage_shards = Vec::new();
        for shard in &self.storage {
            let taken = std::mem::take(&mut *shard.write().ok()?);
            if !taken.is_empty() {
                storage_shards.push(taken);
            }
        }
        let storage = storage_shards.pop().unwrap_or_default();
        let (code, code_bytes) = {
            let mut code = self.write_code().ok()?;
            (
                std::mem::take(&mut *code),
                self.code_bytes.swap(0, Ordering::Relaxed),
            )
        };
        let prev_carried = self.carried.get().cloned();
        Some(CarriedEntries {
            accounts,
            storage,
            account_shards,
            storage_shards,
            code,
            code_bytes,
            writes,
            prev_carried,
        })
    }

    fn seed_entries(&self, mut entries: CarriedEntries) {
        // If a caller directly seeds raw `take_entries()` output without running
        // `carry_block_writes` (e.g. unit tests), flatten any extra shards first so
        // `carried.{accounts,storage}` holds the complete set.
        for shard in entries.account_shards.drain(..) {
            add_missing(&mut entries.accounts, shard);
        }
        for shard in entries.storage_shards.drain(..) {
            add_missing(&mut entries.storage, shard);
        }
        // Fast O(1) lock-free install on the standard single-seed path (zero Core-0 rehashing,
        // zero RwLock contention, zero synchronous map drops).
        if let Err(arc_entries) = self.carried.set(Arc::new(entries))
            && let Ok(entries) = Arc::try_unwrap(arc_entries)
        {
            // Fallback if `seed_entries` is ever called a second time on the same instance.
            for (addr, state) in entries.accounts {
                if let Ok(mut shard) = self.write_account_shard(&addr) {
                    shard.entry(addr).or_insert(state);
                }
            }
            for ((addr, key), value) in entries.storage {
                if let Ok(mut shard) = self.write_storage_shard(&addr, &key) {
                    shard.entry((addr, key)).or_insert(value);
                }
            }
            if let Ok(mut code) = self.write_code() {
                for (hash, bytecode) in entries.code {
                    self.keep_code(&mut code, hash, bytecode);
                }
            }
        }
    }

    fn get_account_states_batch(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<AccountState>, DatabaseError> {
        self.prefetch_accounts(addresses)?;
        addresses
            .iter()
            .map(|&addr| {
                self.cached_account_state(addr).ok_or_else(|| {
                    DatabaseError::Custom(format!("account {addr:?} missing after prefetch"))
                })
            })
            .collect()
    }

    fn code_cache_budget_bytes(&self) -> u64 {
        self.inner.code_cache_budget_bytes()
    }

    fn prefetch_codes(&self, code_hashes: &[H256]) -> Result<u64, DatabaseError> {
        self.prefetch_codes_batched(code_hashes, false)
            .map(|(warmed, _)| warmed)
    }

    fn prefetch_codes_batched(
        &self,
        code_hashes: &[H256],
        measure_io: bool,
    ) -> Result<
        (
            u64,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        use ethrex_common::utils::backend_read_metrics::BatchReadCounts;

        let carried = self.carried.get();
        let missing: Vec<H256> = {
            let cache = self.read_code()?;
            let mut seen: SeededHashSet<H256> = Default::default();
            code_hashes
                .iter()
                .copied()
                .filter(|h| {
                    seen.insert(*h)
                        && !carried.is_some_and(|c| c.code.contains_key(h))
                        && !cache.contains_key(h)
                })
                .collect()
        };

        if missing.is_empty() {
            return Ok((0, BatchReadCounts::ZERO));
        }

        let (codes, counts) = if measure_io {
            self.inner.get_account_codes_batch_counted(&missing)?
        } else {
            (
                self.inner.get_account_codes_batch(&missing)?,
                BatchReadCounts::ZERO,
            )
        };
        let mut warmed = 0u64;
        let mut cache = self.write_code()?;
        for (hash, code) in missing.into_iter().zip(codes) {
            // An absent hash has nothing to warm; the executor reports it if reached.
            if let Some(code) = code {
                warmed = warmed.saturating_add(u64::try_from(code.size()).unwrap_or(u64::MAX));
                self.keep_code(&mut cache, hash, code);
            }
        }
        Ok((warmed, counts))
    }

    fn prefetch_accounts(&self, addresses: &[Address]) -> Result<(), DatabaseError> {
        let missing: Vec<Address> = addresses
            .iter()
            .copied()
            .filter(|&a| self.cached_account_state(a).is_none())
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let states = if missing.len() >= BLOATED_BATCH_THRESHOLD {
            self.inner.get_account_states_batch(&missing)?
        } else {
            self.point_get_accounts_many(&missing)?
        };
        let mut by_shard: [Vec<(Address, AccountState)>; CACHE_SHARDS] =
            std::array::from_fn(|_| Vec::new());
        for (addr, state) in missing.into_iter().zip(states) {
            #[expect(
                clippy::indexing_slicing,
                reason = "account_shard_idx masked to CACHE_SHARDS"
            )]
            by_shard[account_shard_idx(&addr)].push((addr, state));
        }
        for (idx, entries) in by_shard.into_iter().enumerate() {
            if entries.is_empty() {
                continue;
            }
            #[expect(clippy::indexing_slicing, reason = "idx in 0..CACHE_SHARDS")]
            let mut shard = self.accounts[idx]
                .write()
                .map_err(poison_error_to_db_error)?;
            for (addr, state) in entries {
                shard.entry(addr).or_insert(state);
            }
        }
        Ok(())
    }

    fn prefetch_storage(&self, keys: &[(Address, H256)]) -> Result<(), DatabaseError> {
        let missing: Vec<(Address, H256)> = keys
            .iter()
            .copied()
            .filter(|&(addr, key)| self.cached_storage_value(addr, key).is_none())
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let values = if missing.len() >= BLOATED_BATCH_THRESHOLD {
            self.inner.get_storage_values_batch(&missing)?
        } else {
            self.point_get_storage_many(&missing)?
        };
        let mut by_shard: [Vec<((Address, H256), U256)>; CACHE_SHARDS] =
            std::array::from_fn(|_| Vec::new());
        for ((addr, key), value) in missing.into_iter().zip(values) {
            #[expect(
                clippy::indexing_slicing,
                reason = "storage_shard_idx masked to CACHE_SHARDS"
            )]
            by_shard[storage_shard_idx(&addr, &key)].push(((addr, key), value));
        }
        for (idx, entries) in by_shard.into_iter().enumerate() {
            if entries.is_empty() {
                continue;
            }
            #[expect(clippy::indexing_slicing, reason = "idx in 0..CACHE_SHARDS")]
            let mut shard = self.storage[idx]
                .write()
                .map_err(poison_error_to_db_error)?;
            for (k, value) in entries {
                shard.entry(k).or_insert(value);
            }
        }
        Ok(())
    }

    fn prefetch_accounts_batched(
        &self,
        addresses: &[Address],
        measure_io: bool,
    ) -> Result<
        (
            Vec<H256>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        let mut code_hashes = Vec::new();
        let mut seen: SeededHashSet<Address> = Default::default();
        let mut missing = Vec::new();
        for &addr in addresses {
            if !seen.insert(addr) {
                continue;
            }
            if let Some(state) = self.cached_account_state(addr) {
                if state.code_hash != *EMPTY_KECCAK_HASH {
                    code_hashes.push(state.code_hash);
                }
            } else {
                missing.push(addr);
            }
        }
        let (states, read_counts) = match missing.as_slice() {
            [] => {
                return Ok((
                    code_hashes,
                    ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
                ));
            }
            [addr] if !measure_io => (
                vec![self.inner.get_account_state(*addr)?],
                ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
            ),
            addrs if !measure_io => (
                self.inner.get_account_states_batch(addrs)?,
                ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
            ),
            addrs => self.inner.get_account_states_batch_counted(addrs)?,
        };
        let mut by_shard: [Vec<(Address, AccountState)>; CACHE_SHARDS] =
            std::array::from_fn(|_| Vec::new());
        for (addr, state) in missing.into_iter().zip(states) {
            if state.code_hash != *EMPTY_KECCAK_HASH {
                code_hashes.push(state.code_hash);
            }
            #[expect(
                clippy::indexing_slicing,
                reason = "account_shard_idx masked to CACHE_SHARDS"
            )]
            by_shard[account_shard_idx(&addr)].push((addr, state));
        }
        for (idx, entries) in by_shard.into_iter().enumerate() {
            if entries.is_empty() {
                continue;
            }
            #[expect(clippy::indexing_slicing, reason = "idx in 0..CACHE_SHARDS")]
            let mut shard = self.accounts[idx]
                .write()
                .map_err(poison_error_to_db_error)?;
            for (addr, state) in entries {
                shard.entry(addr).or_insert(state);
            }
        }
        Ok((code_hashes, read_counts))
    }

    fn prefetch_storage_batched(
        &self,
        keys: &[(Address, H256)],
        measure_io: bool,
    ) -> Result<ethrex_common::utils::backend_read_metrics::BatchReadCounts, DatabaseError> {
        let mut seen: SeededHashSet<(Address, H256)> = Default::default();
        let missing: Vec<(Address, H256)> = keys
            .iter()
            .copied()
            .filter(|&(addr, key)| {
                seen.insert((addr, key)) && self.cached_storage_value(addr, key).is_none()
            })
            .collect();
        let (values, read_counts) = match missing.as_slice() {
            [] => {
                return Ok(ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO);
            }
            [(addr, slot)] if !measure_io => (
                vec![self.inner.get_storage_value(*addr, *slot)?],
                ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
            ),
            batch if !measure_io => (
                self.inner.get_storage_values_batch(batch)?,
                ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
            ),
            batch => self.inner.get_storage_values_batch_counted(batch)?,
        };
        let mut by_shard: [Vec<((Address, H256), U256)>; CACHE_SHARDS] =
            std::array::from_fn(|_| Vec::new());
        for ((addr, key), value) in missing.into_iter().zip(values) {
            #[expect(
                clippy::indexing_slicing,
                reason = "storage_shard_idx masked to CACHE_SHARDS"
            )]
            by_shard[storage_shard_idx(&addr, &key)].push(((addr, key), value));
        }
        for (idx, entries) in by_shard.into_iter().enumerate() {
            if entries.is_empty() {
                continue;
            }
            #[expect(clippy::indexing_slicing, reason = "idx in 0..CACHE_SHARDS")]
            let mut shard = self.storage[idx]
                .write()
                .map_err(poison_error_to_db_error)?;
            for (k, value) in entries {
                shard.entry(k).or_insert(value);
            }
        }
        Ok(read_counts)
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]
mod code_bytes_tests {
    use super::*;
    use bytes::Bytes;

    /// Serves a distinct 4 KiB contract for every code hash.
    struct BigCodeStore;

    fn code_for(hash: H256) -> Code {
        let mut bytecode = vec![0x5b; 4096];
        bytecode[..32].copy_from_slice(hash.as_bytes());
        Code::from_bytecode_unchecked(Bytes::from(bytecode), hash)
    }

    impl Database for BigCodeStore {
        fn get_account_state(&self, _: Address) -> Result<AccountState, DatabaseError> {
            Ok(AccountState::default())
        }
        fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
            Ok(U256::zero())
        }
        fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
            Ok(H256::zero())
        }
        fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
            Ok(ChainConfig::default())
        }
        fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
            Ok(code_for(code_hash))
        }
        fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
            Ok(CodeMetadata {
                length: code_for(code_hash).len() as u64,
            })
        }
    }

    /// `code_bytes` SHALL count every distinct code once, whether it was read on demand
    /// or prefetched, so the prewarmer's stop condition sees what the map really holds.
    #[test]
    fn code_bytes_counts_each_distinct_code_once() {
        let cache = CachingDatabase::new(Arc::new(BigCodeStore), false);
        let size = code_for(H256::zero()).size() as u64;
        let hashes: Vec<H256> = (1..=4u64).map(H256::from_low_u64_be).collect();

        cache.get_account_code(hashes[0]).unwrap();
        cache.get_account_code(hashes[0]).unwrap();
        assert_eq!(cache.code_bytes(), size);

        cache.prefetch_codes(&hashes).unwrap();
        cache.prefetch_codes(&hashes).unwrap();
        assert_eq!(cache.code_bytes(), 4 * size);
        assert_eq!(cache.read_code().unwrap().len(), 4);
    }

    /// Seeding SHALL leave the union of both entry sets, whichever of the two is larger,
    /// and `code_bytes` SHALL still count every distinct code once.
    #[test]
    fn seeding_keeps_the_union_and_counts_code_once() {
        let size = code_for(H256::zero()).size() as u64;
        let hash = H256::from_low_u64_be;
        let address = Address::from_low_u64_be;
        for (carried_codes, cached_codes) in [(1..=5u64, 5..=6u64), (5..=6u64, 1..=5u64)] {
            let previous = CachingDatabase::new(Arc::new(BigCodeStore), false);
            for i in carried_codes {
                previous.get_account_code(hash(i)).unwrap();
                previous.get_account_state(address(i)).unwrap();
                previous.get_storage_value(address(i), hash(i)).unwrap();
            }
            let entries = previous.take_entries().unwrap();
            assert_eq!(previous.code_bytes(), 0);
            assert_eq!(entries.code_bytes, entries.code.len() as u64 * size);

            let cache = CachingDatabase::new(Arc::new(BigCodeStore), false);
            for i in cached_codes {
                cache.get_account_code(hash(i)).unwrap();
                cache.get_account_state(address(i)).unwrap();
                cache.get_storage_value(address(i), hash(i)).unwrap();
            }
            cache.seed_entries(entries);

            assert_eq!(cache.code_bytes(), 6 * size);
            for i in 1..=6u64 {
                assert!(cache.cached_account_code(hash(i)).is_some());
                assert!(cache.cached_account_state(address(i)).is_some());
                assert!(cache.cached_storage_value(address(i), hash(i)).is_some());
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod seeded_cache_tests {
    use super::*;
    use std::hash::BuildHasher;

    /// Fails if `state` hashes a key like a fresh instance of its type does, as every
    /// instance of an unseeded hasher does.
    #[track_caller]
    fn assert_seeded<S: BuildHasher + Default>(state: &S) {
        let key = H256::repeat_byte(0x5a);
        assert_ne!(state.hash_one(key), S::default().hash_one(key));
    }

    struct EmptyStore;

    impl Database for EmptyStore {
        fn get_account_state(&self, _: Address) -> Result<AccountState, DatabaseError> {
            Ok(AccountState::default())
        }
        fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
            Ok(U256::zero())
        }
        fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
            Ok(H256::zero())
        }
        fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
            Ok(ChainConfig::default())
        }
        fn get_account_code(&self, _: H256) -> Result<Code, DatabaseError> {
            Ok(Code::default())
        }
        fn get_code_metadata(&self, _: H256) -> Result<CodeMetadata, DatabaseError> {
            Ok(CodeMetadata { length: 0 })
        }
    }

    /// Transactions choose which accounts and slots the warming cache holds, and which
    /// deployed code it loads, so none of its maps may hash without a seed.
    #[test]
    fn warming_caches_are_seeded() {
        let cache = CachingDatabase::new(Arc::new(EmptyStore), false);
        assert_seeded(
            cache.accounts[0]
                .read()
                .expect("account cache lock")
                .hasher(),
        );
        assert_seeded(
            cache.storage[0]
                .read()
                .expect("storage cache lock")
                .hasher(),
        );
        assert_seeded(cache.read_code().expect("code cache lock").hasher());
    }
}
