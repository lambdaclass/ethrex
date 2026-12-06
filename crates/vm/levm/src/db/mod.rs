use crate::{errors::DatabaseError, precompiles::PrecompileCache};
use ethrex_common::seeded_hash::{SeededHashMap, SeededHashSet};
use ethrex_common::{
    Address, H256, U256,
    constants::EMPTY_KECCAK_HASH,
    types::{AccountState, AccountUpdate, ChainConfig, Code, CodeMetadata},
};
use std::sync::{
    Arc, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
    atomic::{AtomicBool, AtomicU64, Ordering},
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
type AccountCache = SeededHashMap<Address, CacheEntry<AccountState>>;
type StorageCache = SeededHashMap<(Address, H256), CacheEntry<U256>>;
type CodeCache = SeededHashMap<H256, Code>;

/// A value the per-block maps of a [`CachingDatabase`] hold, with where it came from.
#[derive(Debug, Clone, Copy)]
struct CacheEntry<T> {
    value: T,
    /// Whether the attached [`FlatStateLayer`] answered it: the value was held by a cache
    /// that outlives the block, rather than read from the backing database by this cache.
    resident: bool,
}

impl<T> CacheEntry<T> {
    fn from_flat(value: T) -> Self {
        Self {
            value,
            resident: true,
        }
    }

    fn from_below(value: T) -> Self {
        Self {
            value,
            resident: false,
        }
    }
}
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

/// An account state a [`FlatStateLayer`] holds, with the hash of its address.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlatAccount {
    pub state: AccountState,
    /// `keccak(address)`: the account's path in the state trie.
    pub hashed_address: H256,
}

/// A state cache kept below a [`CachingDatabase`] and across blocks, pinned at the state the
/// block cache's backing database reads.
///
/// It answers what it holds at that state and nothing once it has moved to another one, so a
/// miss is always safe. Fills are values read from the backing database at that state; the
/// layer may drop any of them.
pub trait FlatStateLayer: Send + Sync {
    /// The account state held for `address`.
    fn account(&self, address: Address) -> Option<FlatAccount>;
    /// The value held for the slot `key` of `address`.
    fn storage(&self, address: Address, key: H256) -> Option<U256>;
    /// Offers an account state read from the backing database.
    fn fill_account(&self, address: Address, state: AccountState);
    /// Offers a slot value read from the backing database.
    fn fill_storage(&self, address: Address, key: H256, value: U256);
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
    /// Reads a slot of an account whose storage root at this layer's state the caller
    /// already knows, with the account's hashed address when the caller has it, so a
    /// backend can skip looking the account up again. Default: a plain
    /// [`Self::get_storage_value`], which ignores both.
    fn get_storage_value_with_root(
        &self,
        address: Address,
        key: H256,
        _storage_root: H256,
        _hashed_address: Option<H256>,
    ) -> Result<U256, DatabaseError> {
        self.get_storage_value(address, key)
    }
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
    /// The storage value this layer already holds in memory, without reading the backing
    /// store. Default: `None`.
    fn cached_storage_value(&self, _address: Address, _key: H256) -> Option<U256> {
        None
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
    /// The bytecode the backing store keeps in memory for `code_hash`, without a disk read.
    /// Default: `None`, for layers that keep none or must see every read.
    fn peek_account_code(&self, _code_hash: H256) -> Option<Code> {
        None
    }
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
    /// Returns `true` only if `address` was held by a cache that outlives the block when
    /// this one first read it, so reading it cost no disk read.
    fn has_resident_account(&self, _address: Address) -> bool {
        false
    }
    /// Returns `true` only if `(address, key)` was held by a cache that outlives the block
    /// when this one first read it.
    fn has_resident_storage(&self, _address: Address, _key: H256) -> bool {
        false
    }
    /// Returns `true` only if `code_hash` is held by a cache that outlives the block.
    fn has_resident_code(&self, _code_hash: H256) -> bool {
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
/// A [`FlatStateLayer`] attached with [`Self::attach_flat_state`] sits between this cache
/// and the backing database: it answers what the per-block maps miss, and an account or slot
/// read it answers is kept in them, so later reads of that key stay here. Only the account
/// lookup that hands a missed slot its storage root may reach it again while the maps lack
/// that account. What the backing database answers is offered to it as well as kept here.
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
    /// State cache that outlives the block, at the same state as `inner`.
    flat: OnceLock<Arc<dyn FlatStateLayer>>,
    /// Whether [`Database::record_block_writes`] keeps what it is given.
    record_writes: AtomicBool,
    /// Sharded delta cache for account states read during this slot/block.
    accounts: [RwLock<AccountCache>; CACHE_SHARDS],
    /// Sharded delta cache for storage slots read during this slot/block.
    storage: [RwLock<StorageCache>; CACHE_SHARDS],
    /// Cached contract code.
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
    /// State changes the block's execution made, kept while `record_writes` is set.
    block_writes: std::sync::Mutex<Vec<AccountUpdate>>,
}

impl CachingDatabase {
    pub fn new(inner: Arc<dyn Database>, precompile_cache_enabled: bool) -> Self {
        Self {
            inner,
            flat: OnceLock::new(),
            record_writes: AtomicBool::new(false),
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

    /// Total [`Code::size`] of the bytecode this cache holds.
    pub fn code_bytes(&self) -> u64 {
        self.code_bytes.load(Ordering::Relaxed)
    }

    /// Attaches `flat` below this cache. Returns `false` if one is attached already.
    pub fn attach_flat_state(&self, flat: Arc<dyn FlatStateLayer>) -> bool {
        self.flat.set(flat).is_ok()
    }

    /// Makes [`Database::record_block_writes`] keep the state changes it is given.
    pub fn set_record_block_writes(&self, record: bool) {
        self.record_writes.store(record, Ordering::Relaxed);
    }

    /// Moves out the state changes recorded so far, in execution order.
    pub fn take_block_writes(&self) -> Vec<AccountUpdate> {
        self.block_writes
            .lock()
            .map(|mut writes| std::mem::take(&mut *writes))
            .unwrap_or_default()
    }

    /// The account state held by the attached [`FlatStateLayer`], kept in the per-block map
    /// too, so later reads of it never leave this cache. Only for an address that map misses.
    fn flat_account(&self, address: Address) -> Option<AccountState> {
        let state = self.flat.get()?.account(address)?.state;
        if let Ok(mut shard) = self.write_account_shard(&address) {
            shard.entry(address).or_insert(CacheEntry::from_flat(state));
        }
        Some(state)
    }

    /// The slot value held by the attached [`FlatStateLayer`], kept like [`Self::flat_account`].
    fn flat_storage(&self, address: Address, key: H256) -> Option<U256> {
        let value = self.flat.get()?.storage(address, key)?;
        if let Ok(mut shard) = self.write_storage_shard(&address, &key) {
            shard
                .entry((address, key))
                .or_insert(CacheEntry::from_flat(value));
        }
        Some(value)
    }

    fn fill_flat_account(&self, address: Address, state: AccountState) {
        if let Some(flat) = self.flat.get() {
            flat.fill_account(address, state);
        }
    }

    fn fill_flat_storage(&self, address: Address, key: H256, value: U256) {
        if let Some(flat) = self.flat.get() {
            flat.fill_storage(address, key, value);
        }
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

    /// Reads a slot this cache misses from the layer below. When this cache or the flat layer
    /// holds the slot's account, it hands the account's storage root down with the read, and
    /// its hashed address when the flat layer answered: every cached account is at the state
    /// the layer below reads, so that root is the one an account lookup there would find.
    fn read_storage_below(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
        // Copied out first, so the shard's read lock is released before the store read below
        // and never blocks a writer to that shard for the length of a disk read.
        let cached = self.read_account_shard(&address)?.get(&address).copied();
        if let Some(entry) = cached {
            return self.inner.get_storage_value_with_root(
                address,
                key,
                entry.value.storage_root,
                None,
            );
        }
        match self.flat.get().and_then(|flat| flat.account(address)) {
            Some(hit) => self.inner.get_storage_value_with_root(
                address,
                key,
                hit.state.storage_root,
                Some(hit.hashed_address),
            ),
            None => self.inner.get_storage_value(address, key),
        }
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
            .map(|&(addr, key)| self.read_storage_below(addr, key))
            .collect()
    }

    #[cfg(not(feature = "rayon"))]
    fn point_get_storage_many(
        &self,
        missing: &[(Address, H256)],
    ) -> Result<Vec<U256>, DatabaseError> {
        missing
            .iter()
            .map(|&(addr, key)| self.read_storage_below(addr, key))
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
                        .map(|(addr, entry)| (*addr, entry.value.storage_root)),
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

    /// Reads `missing` from the layer below, offers each state to the flat layer, keeps it in
    /// the per-block map, and returns the states in `missing` order.
    fn read_accounts_below(&self, missing: &[Address]) -> Result<Vec<AccountState>, DatabaseError> {
        let states = if missing.len() >= BLOATED_BATCH_THRESHOLD {
            self.inner.get_account_states_batch(missing)?
        } else {
            self.point_get_accounts_many(missing)?
        };
        let mut by_shard: [Vec<(Address, AccountState)>; CACHE_SHARDS] =
            std::array::from_fn(|_| Vec::new());
        for (&addr, &state) in missing.iter().zip(&states) {
            self.fill_flat_account(addr, state);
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
                shard.entry(addr).or_insert(CacheEntry::from_below(state));
            }
        }
        Ok(states)
    }
}

fn poison_error_to_db_error<T>(err: PoisonError<T>) -> DatabaseError {
    DatabaseError::Custom(format!("Cache lock poisoned: {err}"))
}

impl Database for CachingDatabase {
    fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
        // Check sharded delta cache, then the flat layer, which keeps its hit there.
        let cached = self.read_account_shard(&address)?.get(&address).copied();
        if let Some(entry) = cached {
            return Ok(entry.value);
        }
        if let Some(state) = self.flat_account(address) {
            return Ok(state);
        }

        // Cache miss: query underlying database
        let state = self.inner.get_account_state(address)?;
        self.fill_flat_account(address, state);

        // Populate delta shard (AccountState is Copy, no clone needed). An entry another
        // reader kept meanwhile holds the same value and stays, with its resident flag.
        self.write_account_shard(&address)?
            .entry(address)
            .or_insert(CacheEntry::from_below(state));

        Ok(state)
    }

    fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
        // Check sharded delta cache, then the flat layer, which keeps its hit there.
        let cached = self
            .read_storage_shard(&address, &key)?
            .get(&(address, key))
            .copied();
        if let Some(entry) = cached {
            return Ok(entry.value);
        }
        if let Some(value) = self.flat_storage(address, key) {
            return Ok(value);
        }

        // Cache miss: query underlying database
        let value = self.read_storage_below(address, key)?;
        self.fill_flat_storage(address, key, value);

        // Populate delta shard (U256 is Copy, no clone needed), keeping an entry another
        // reader kept meanwhile, like an account.
        self.write_storage_shard(&address, &key)?
            .entry((address, key))
            .or_insert(CacheEntry::from_below(value));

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

    fn has_resident_account(&self, address: Address) -> bool {
        let cached = self
            .read_account_shard(&address)
            .ok()
            .and_then(|shard| shard.get(&address).copied());
        match cached {
            Some(entry) => entry.resident,
            None => self.flat_account(address).is_some(),
        }
    }

    fn has_resident_storage(&self, address: Address, key: H256) -> bool {
        let cached = self
            .read_storage_shard(&address, &key)
            .ok()
            .and_then(|shard| shard.get(&(address, key)).copied());
        match cached {
            Some(entry) => entry.resident,
            None => self.flat_storage(address, key).is_some(),
        }
    }

    fn has_resident_code(&self, code_hash: H256) -> bool {
        self.inner.peek_account_code(code_hash).is_some()
    }

    fn peek_account_code(&self, code_hash: H256) -> Option<Code> {
        self.inner.peek_account_code(code_hash)
    }

    fn cached_account_state(&self, address: Address) -> Option<AccountState> {
        let cached = self
            .read_account_shard(&address)
            .ok()?
            .get(&address)
            .copied();
        match cached {
            Some(entry) => Some(entry.value),
            None => self.flat_account(address),
        }
    }

    fn cached_storage_value(&self, address: Address, key: H256) -> Option<U256> {
        let cached = self
            .read_storage_shard(&address, &key)
            .ok()?
            .get(&(address, key))
            .copied();
        match cached {
            Some(entry) => Some(entry.value),
            None => self.flat_storage(address, key),
        }
    }

    fn cached_account_code(&self, code_hash: H256) -> Option<Code> {
        if let Some(code) = self.read_code().ok()?.get(&code_hash).cloned() {
            return Some(code);
        }
        self.inner.peek_account_code(code_hash)
    }

    fn cached_code_metadata(&self, code_hash: H256) -> Option<CodeMetadata> {
        if let Some(code) = self.read_code().ok()?.get(&code_hash) {
            return Some(CodeMetadata {
                length: u64::try_from(code.len()).unwrap_or(u64::MAX),
            });
        }
        if let Some(meta) = self.code_metadata.read().ok()?.get(&code_hash).copied() {
            return Some(meta);
        }
        self.inner
            .peek_account_code(code_hash)
            .map(|code| CodeMetadata {
                length: u64::try_from(code.len()).unwrap_or(u64::MAX),
            })
    }

    fn record_block_writes(&self, updates: &[AccountUpdate]) {
        if self.record_writes.load(Ordering::Relaxed)
            && let Ok(mut writes) = self.block_writes.lock()
        {
            writes.extend_from_slice(updates);
        }
    }

    fn get_account_states_batch(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<AccountState>, DatabaseError> {
        // One lookup per distinct address: a hit is kept as the answer and never looked up
        // again, since the flat layer may evict it, or move to another state, before a second
        // look.
        let mut found: SeededHashMap<Address, AccountState> = Default::default();
        let mut seen: SeededHashSet<Address> = Default::default();
        let mut missing = Vec::new();
        for &addr in addresses {
            if !seen.insert(addr) {
                continue;
            }
            match self.cached_account_state(addr) {
                Some(state) => {
                    found.insert(addr, state);
                }
                None => missing.push(addr),
            }
        }
        if !missing.is_empty() {
            let read = self.read_accounts_below(&missing)?;
            found.extend(missing.into_iter().zip(read));
        }
        addresses
            .iter()
            .map(|addr| {
                found.get(addr).copied().ok_or_else(|| {
                    DatabaseError::Custom(format!("account {addr:?} missing after its read"))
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

        let missing: Vec<H256> = {
            let cache = self.read_code()?;
            let mut seen: SeededHashSet<H256> = Default::default();
            code_hashes
                .iter()
                .copied()
                .filter(|h| seen.insert(*h) && !cache.contains_key(h))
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
        self.read_accounts_below(&missing).map(|_| ())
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
            self.fill_flat_storage(addr, key, value);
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
                shard.entry(k).or_insert(CacheEntry::from_below(value));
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
            self.fill_flat_account(addr, state);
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
                shard.entry(addr).or_insert(CacheEntry::from_below(state));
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
                vec![self.read_storage_below(*addr, *slot)?],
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
            self.fill_flat_storage(addr, key, value);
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
                shard.entry(k).or_insert(CacheEntry::from_below(value));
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

    /// A cache keeps no bytecode across blocks: a fresh one counts only what it reads.
    #[test]
    fn a_fresh_cache_counts_only_its_own_code() {
        let size = code_for(H256::zero()).size() as u64;
        let cache = CachingDatabase::new(Arc::new(BigCodeStore), false);
        for i in 1..=3u64 {
            cache.get_account_code(H256::from_low_u64_be(i)).unwrap();
        }
        assert_eq!(cache.code_bytes(), 3 * size);
        assert!(cache.peek_account_code(H256::from_low_u64_be(9)).is_none());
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

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]
mod rooted_read_tests {
    use super::*;
    use std::sync::Mutex;

    /// Serves slot `key` of an account as `key + storage root`, so a value tells which root
    /// a read used, and counts every read by kind.
    /// A slot read handed a storage root: address, key, root and hashed address.
    type RootedRead = (Address, H256, H256, Option<H256>);

    #[derive(Default)]
    struct CountingStore {
        account_reads: AtomicU64,
        plain_slot_reads: AtomicU64,
        rooted_slot_reads: Mutex<Vec<RootedRead>>,
    }

    fn root_of(address: Address) -> H256 {
        H256::from_low_u64_be(address.to_low_u64_be() * 1000)
    }

    fn value(key: H256, root: H256) -> U256 {
        U256::from_big_endian(key.as_bytes()) + U256::from_big_endian(root.as_bytes())
    }

    impl Database for CountingStore {
        fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
            self.account_reads.fetch_add(1, Ordering::Relaxed);
            Ok(AccountState {
                nonce: 1,
                storage_root: root_of(address),
                ..Default::default()
            })
        }
        fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
            self.plain_slot_reads.fetch_add(1, Ordering::Relaxed);
            Ok(value(key, root_of(address)))
        }
        fn get_storage_value_with_root(
            &self,
            address: Address,
            key: H256,
            storage_root: H256,
            hashed_address: Option<H256>,
        ) -> Result<U256, DatabaseError> {
            self.rooted_slot_reads.lock().unwrap().push((
                address,
                key,
                storage_root,
                hashed_address,
            ));
            Ok(value(key, storage_root))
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

    /// A flat layer over two maps that counts its lookups and records what it is offered.
    #[derive(Default)]
    struct MapFlat {
        accounts: Mutex<std::collections::HashMap<Address, FlatAccount>>,
        slots: Mutex<std::collections::HashMap<(Address, H256), U256>>,
        account_lookups: AtomicU64,
        slot_lookups: AtomicU64,
        account_fills: Mutex<Vec<Address>>,
        slot_fills: Mutex<Vec<(Address, H256, U256)>>,
    }

    impl FlatStateLayer for MapFlat {
        fn account(&self, address: Address) -> Option<FlatAccount> {
            self.account_lookups.fetch_add(1, Ordering::Relaxed);
            self.accounts.lock().unwrap().get(&address).copied()
        }
        fn storage(&self, address: Address, key: H256) -> Option<U256> {
            self.slot_lookups.fetch_add(1, Ordering::Relaxed);
            self.slots.lock().unwrap().get(&(address, key)).copied()
        }
        fn fill_account(&self, address: Address, _state: AccountState) {
            self.account_fills.lock().unwrap().push(address);
        }
        fn fill_storage(&self, address: Address, key: H256, value: U256) {
            self.slot_fills.lock().unwrap().push((address, key, value));
        }
    }

    fn address(n: u64) -> Address {
        Address::from_low_u64_be(n)
    }

    fn key(n: u64) -> H256 {
        H256::from_low_u64_be(n)
    }

    fn hashed(n: u8) -> H256 {
        H256::repeat_byte(n)
    }

    fn flat_account(root: H256, hashed_address: H256) -> FlatAccount {
        FlatAccount {
            state: AccountState {
                storage_root: root,
                ..Default::default()
            },
            hashed_address,
        }
    }

    /// A slot the cache misses, of an account the flat layer holds or read earlier in this
    /// block, is read with that account's storage root (and, from the flat layer, its hashed
    /// address) and without reading the account below again; the empty root of an account
    /// without storage goes down the same way, for the store to answer. Prefetched slots take
    /// the same path.
    #[test]
    fn a_slot_miss_hands_down_the_cached_storage_root() {
        let store = Arc::new(CountingStore::default());
        let cache = CachingDatabase::new(store.clone(), false);
        let flat_root = H256::repeat_byte(0xc1);
        let empty_root = *ethrex_common::constants::EMPTY_TRIE_HASH;
        let flat = Arc::new(MapFlat::default());
        {
            let mut accounts = flat.accounts.lock().unwrap();
            accounts.insert(address(1), flat_account(flat_root, hashed(1)));
            accounts.insert(address(3), flat_account(empty_root, hashed(3)));
        }
        assert!(cache.attach_flat_state(flat));
        cache.get_account_state(address(2)).unwrap();
        assert_eq!(store.account_reads.load(Ordering::Relaxed), 1);

        assert_eq!(
            cache.get_storage_value(address(1), key(5)).unwrap(),
            value(key(5), flat_root)
        );
        assert_eq!(
            cache.get_storage_value(address(2), key(6)).unwrap(),
            value(key(6), root_of(address(2)))
        );
        cache.get_storage_value(address(3), key(7)).unwrap();
        cache
            .prefetch_storage(&[(address(1), key(8)), (address(2), key(9))])
            .unwrap();

        assert_eq!(store.account_reads.load(Ordering::Relaxed), 1);
        assert_eq!(store.plain_slot_reads.load(Ordering::Relaxed), 0);
        let mut rooted = store.rooted_slot_reads.lock().unwrap().clone();
        rooted.sort();
        assert_eq!(
            rooted,
            vec![
                (address(1), key(5), flat_root, Some(hashed(1))),
                (address(1), key(8), flat_root, Some(hashed(1))),
                (address(2), key(6), root_of(address(2)), None),
                (address(2), key(9), root_of(address(2)), None),
                (address(3), key(7), empty_root, Some(hashed(3))),
            ]
        );
    }

    /// A flat layer that answers each account once, as one that evicts an entry, or moves to
    /// another state, right after answering it.
    #[derive(Default)]
    struct OneShotFlat {
        accounts: Mutex<std::collections::HashMap<Address, FlatAccount>>,
    }

    impl FlatStateLayer for OneShotFlat {
        fn account(&self, address: Address) -> Option<FlatAccount> {
            self.accounts.lock().unwrap().remove(&address)
        }
        fn storage(&self, _: Address, _: H256) -> Option<U256> {
            None
        }
        fn fill_account(&self, _: Address, _: AccountState) {}
        fn fill_storage(&self, _: Address, _: H256, _: U256) {}
    }

    /// A batch read keeps what the flat layer answered as the answer, so a hit the layer loses
    /// before the batch ends neither fails the batch nor is read from the store again; only
    /// the misses are.
    #[test]
    fn a_batch_keeps_a_flat_hit_the_layer_loses_before_it_ends() {
        let store = Arc::new(CountingStore::default());
        let cache = CachingDatabase::new(store.clone(), false);
        let flat = Arc::new(OneShotFlat::default());
        let held = flat_account(H256::repeat_byte(0xc1), hashed(1));
        flat.accounts.lock().unwrap().insert(address(1), held);
        assert!(cache.attach_flat_state(flat));

        let states = cache
            .get_account_states_batch(&[address(1), address(2), address(2)])
            .unwrap();
        assert_eq!(states[0], held.state);
        assert_eq!(states[1].storage_root, root_of(address(2)));
        assert_eq!(states[2], states[1]);
        assert_eq!(store.account_reads.load(Ordering::Relaxed), 1);
    }

    /// Answers accounts like [`CountingStore`] and holds every slot read handed a storage root
    /// until the test has looked at the cache twice: once to learn the read began, once to let
    /// it finish.
    struct HeldStore {
        inside: std::sync::Barrier,
    }

    impl Database for HeldStore {
        fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
            Ok(AccountState {
                nonce: 1,
                storage_root: root_of(address),
                ..Default::default()
            })
        }
        fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
            Ok(value(key, root_of(address)))
        }
        fn get_storage_value_with_root(
            &self,
            _: Address,
            key: H256,
            storage_root: H256,
            _: Option<H256>,
        ) -> Result<U256, DatabaseError> {
            self.inside.wait();
            self.inside.wait();
            Ok(value(key, storage_root))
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

    /// While a slot the cache missed is read from the store with the storage root of an
    /// account the per-block map holds, that map's shard stays free to write.
    #[test]
    fn a_store_read_holds_no_account_shard_lock() {
        let store = Arc::new(HeldStore {
            inside: std::sync::Barrier::new(2),
        });
        let cache = Arc::new(CachingDatabase::new(store.clone(), false));
        cache.get_account_state(address(1)).unwrap();
        let reader = {
            let cache = Arc::clone(&cache);
            std::thread::spawn(move || cache.get_storage_value(address(1), key(5)).unwrap())
        };
        store.inside.wait();
        let shard_free = cache.accounts[account_shard_idx(&address(1))]
            .try_write()
            .is_ok();
        store.inside.wait();
        assert_eq!(reader.join().unwrap(), value(key(5), root_of(address(1))));
        assert!(
            shard_free,
            "the account shard stayed locked across the store read"
        );
    }

    /// A slot of an account the cache does not hold is read plainly, and its account is
    /// left for the layer below to resolve.
    #[test]
    fn a_slot_of_an_uncached_account_is_read_plainly() {
        let store = Arc::new(CountingStore::default());
        let cache = CachingDatabase::new(store.clone(), false);
        assert_eq!(
            cache.get_storage_value(address(4), key(1)).unwrap(),
            value(key(1), root_of(address(4)))
        );
        assert_eq!(store.plain_slot_reads.load(Ordering::Relaxed), 1);
        assert!(store.rooted_slot_reads.lock().unwrap().is_empty());
        assert!(cache.cached_account_state(address(4)).is_none());
    }

    /// What the flat layer holds is answered without a store read and kept in the per-block
    /// maps as resident; what it misses is read once, offered to it, and kept in the per-block
    /// maps as not resident. Point reads and prefetches offer alike.
    #[test]
    fn flat_hits_skip_the_store_and_misses_are_offered_to_it() {
        let store = Arc::new(CountingStore::default());
        let cache = CachingDatabase::new(store.clone(), false);
        let flat = Arc::new(MapFlat::default());
        let held = FlatAccount {
            state: AccountState {
                nonce: 7,
                ..Default::default()
            },
            hashed_address: hashed(1),
        };
        flat.accounts.lock().unwrap().insert(address(1), held);
        flat.slots
            .lock()
            .unwrap()
            .insert((address(1), key(1)), U256::from(11));
        cache.attach_flat_state(flat.clone());

        assert_eq!(cache.get_account_state(address(1)).unwrap(), held.state);
        assert_eq!(
            cache.get_storage_value(address(1), key(1)).unwrap(),
            U256::from(11)
        );
        assert!(cache.has_resident_account(address(1)));
        assert!(cache.has_resident_storage(address(1), key(1)));
        assert_eq!(store.account_reads.load(Ordering::Relaxed), 0);
        let touched = cache.touched_keys_where(&|_| true, &|_| true);
        assert_eq!(
            touched.accounts,
            vec![(address(1), held.state.storage_root)]
        );
        assert_eq!(touched.slots, vec![(address(1), key(1))]);

        cache.get_account_state(address(2)).unwrap();
        cache.get_account_state(address(2)).unwrap();
        cache.prefetch_accounts(&[address(5)]).unwrap();
        cache.get_storage_value(address(2), key(3)).unwrap();
        cache.prefetch_storage(&[(address(5), key(4))]).unwrap();
        assert_eq!(store.account_reads.load(Ordering::Relaxed), 2);
        assert_eq!(
            *flat.account_fills.lock().unwrap(),
            vec![address(2), address(5)]
        );
        assert_eq!(
            *flat.slot_fills.lock().unwrap(),
            vec![
                (address(2), key(3), value(key(3), root_of(address(2)))),
                (address(5), key(4), value(key(4), root_of(address(5)))),
            ]
        );
        assert!(!cache.has_resident_account(address(2)));
        assert!(!cache.has_resident_storage(address(2), key(3)));
        assert!(!cache.has_resident_storage(address(5), key(4)));
        assert!(cache.cached_account_state(address(2)).is_some());
    }

    /// Point reads, cached reads, prefetch filters, batch reads and residency checks look a
    /// key up in the flat layer at most once per cache: the first answer, a hit or a value
    /// read from the store, is kept in the per-block maps and answers every later read.
    #[test]
    fn a_key_reaches_the_flat_layer_at_most_once() {
        let store = Arc::new(CountingStore::default());
        let cache = CachingDatabase::new(store.clone(), false);
        let flat = Arc::new(MapFlat::default());
        flat.accounts
            .lock()
            .unwrap()
            .insert(address(1), flat_account(H256::repeat_byte(0xc1), hashed(1)));
        flat.slots
            .lock()
            .unwrap()
            .insert((address(1), key(1)), U256::from(11));
        cache.attach_flat_state(flat.clone());

        for _ in 0..3 {
            // Held by the flat layer.
            cache.get_account_state(address(1)).unwrap();
            cache.cached_account_state(address(1)).unwrap();
            assert!(cache.has_resident_account(address(1)));
            cache.prefetch_accounts(&[address(1)]).unwrap();
            cache.get_account_states_batch(&[address(1)]).unwrap();
            cache.get_storage_value(address(1), key(1)).unwrap();
            cache.cached_storage_value(address(1), key(1)).unwrap();
            assert!(cache.has_resident_storage(address(1), key(1)));
            cache.prefetch_storage(&[(address(1), key(1))]).unwrap();
            // Missed by the flat layer, read from the store.
            cache.get_account_state(address(2)).unwrap();
            cache.cached_account_state(address(2)).unwrap();
            assert!(!cache.has_resident_account(address(2)));
            cache.prefetch_accounts(&[address(2)]).unwrap();
            cache.get_storage_value(address(2), key(2)).unwrap();
            cache.cached_storage_value(address(2), key(2)).unwrap();
            assert!(!cache.has_resident_storage(address(2), key(2)));
            cache.prefetch_storage(&[(address(2), key(2))]).unwrap();
        }

        assert_eq!(flat.account_lookups.load(Ordering::Relaxed), 2);
        assert_eq!(flat.slot_lookups.load(Ordering::Relaxed), 2);
        assert_eq!(store.account_reads.load(Ordering::Relaxed), 1);
    }

    /// A value the flat layer answers shows among the touched keys.
    #[test]
    fn flat_hits_are_touched_keys() {
        let cache = CachingDatabase::new(Arc::new(CountingStore::default()), false);
        let flat = Arc::new(MapFlat::default());
        flat.accounts.lock().unwrap().insert(
            address(1),
            flat_account(*ethrex_common::constants::EMPTY_TRIE_HASH, hashed(1)),
        );
        flat.slots
            .lock()
            .unwrap()
            .insert((address(1), key(2)), U256::one());
        cache.attach_flat_state(flat);
        cache.get_account_state(address(1)).unwrap();
        cache.get_storage_value(address(1), key(2)).unwrap();
        let touched = cache.touched_keys_where(&|_| true, &|_| true);
        assert_eq!(touched.accounts.len(), 1);
        assert_eq!(touched.slots, vec![(address(1), key(2))]);
    }

    /// A flat layer holding at most one account, set while a test runs.
    #[derive(Default)]
    struct LateFlat {
        account: Mutex<Option<(Address, FlatAccount)>>,
    }

    impl FlatStateLayer for LateFlat {
        fn account(&self, address: Address) -> Option<FlatAccount> {
            self.account
                .lock()
                .unwrap()
                .filter(|(held, _)| *held == address)
                .map(|(_, account)| account)
        }
        fn storage(&self, _: Address, _: H256) -> Option<U256> {
            None
        }
        fn fill_account(&self, _: Address, _: AccountState) {}
        fn fill_storage(&self, _: Address, _: H256, _: U256) {}
    }

    /// Answers an account read only after the flat layer has come to hold the account and
    /// another reader of `cache` has kept it from there: what a point read that missed both
    /// meets when a concurrent reader finds the account filled in the meantime.
    struct RacedStore {
        flat: Arc<LateFlat>,
        held: FlatAccount,
        cache: OnceLock<std::sync::Weak<CachingDatabase>>,
    }

    impl Database for RacedStore {
        fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
            *self.flat.account.lock().unwrap() = Some((address, self.held));
            let cache = self.cache.get().and_then(std::sync::Weak::upgrade).unwrap();
            assert!(cache.cached_account_state(address).is_some());
            assert!(cache.has_resident_account(address));
            Ok(self.held.state)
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

    /// A point read that missed both the per-block map and the flat layer keeps the entry
    /// another reader kept meanwhile, so the resident flag that reader recorded stays.
    #[test]
    fn a_point_read_keeps_the_resident_entry_kept_while_it_read() {
        let flat = Arc::new(LateFlat::default());
        let held = flat_account(H256::repeat_byte(0xc1), hashed(1));
        let store = Arc::new(RacedStore {
            flat: flat.clone(),
            held,
            cache: OnceLock::new(),
        });
        let cache = Arc::new(CachingDatabase::new(store.clone(), false));
        store.cache.set(Arc::downgrade(&cache)).unwrap();
        assert!(cache.attach_flat_state(flat));

        assert_eq!(cache.get_account_state(address(1)).unwrap(), held.state);
        assert!(cache.has_resident_account(address(1)));
    }

    /// Block writes are kept only once recording is on, and taken out in order.
    #[test]
    fn block_writes_are_kept_only_while_recording() {
        let cache = CachingDatabase::new(Arc::new(CountingStore::default()), false);
        cache.record_block_writes(&[AccountUpdate::new(address(1))]);
        assert!(cache.take_block_writes().is_empty());
        cache.set_record_block_writes(true);
        cache.record_block_writes(&[AccountUpdate::new(address(1))]);
        cache.record_block_writes(&[AccountUpdate::new(address(2))]);
        let taken: Vec<Address> = cache
            .take_block_writes()
            .into_iter()
            .map(|update| update.address)
            .collect();
        assert_eq!(taken, vec![address(1), address(2)]);
        assert!(cache.take_block_writes().is_empty());
    }
}
