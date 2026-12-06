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
type AccountCache = SeededHashMap<Address, AccountCacheEntry>;
type StorageCache = SeededHashMap<(Address, H256), CacheEntry<U256>>;
type CodeCache = SeededHashMap<H256, Code>;

/// An account state held by the per-block maps of a [`CachingDatabase`], preserving its
/// optional parent [`StorageRootHint`] (and `keccak(address)` when known) so cold storage
/// reads skip recomputing the hash without ever fabricating a root hint for synthetic layers.
#[derive(Debug, Clone, Copy)]
struct AccountCacheEntry {
    state: AccountState,
    /// Optional `(storage_root, Option<keccak(address)>)` hint valid at `inner`'s backing state.
    /// `None` when `inner` did not vouch for `state.storage_root` (e.g. an overlay layer that
    /// synthesizes sentinel storage roots).
    root_hint: Option<StorageRootHint>,
    /// Whether the attached [`FlatStateLayer`] answered it: the value was held by a cache
    /// that outlives the block, rather than read from the backing database by this cache.
    resident: bool,
}

impl AccountCacheEntry {
    fn from_flat(account: FlatAccount, certified_root: bool) -> Self {
        Self {
            state: account.state,
            root_hint: certified_root
                .then_some((account.state.storage_root, Some(account.hashed_address))),
            resident: true,
        }
    }

    fn from_below(state: AccountState, root_hint: Option<StorageRootHint>) -> Self {
        Self {
            state,
            root_hint,
            resident: false,
        }
    }
}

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
fn account_key_hash(addr: &Address) -> u64 {
    let b = addr.as_fixed_bytes();
    let w0 = u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
    let w1 = u64::from_le_bytes([b[12], b[13], b[14], b[15], b[16], b[17], b[18], b[19]]);
    let mixed = (w0 ^ shard_hash_seed()).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ w1;
    mixed ^ (mixed >> 32)
}

#[inline]
fn account_shard_idx(addr: &Address) -> usize {
    usize::try_from(account_key_hash(addr) & CACHE_SHARD_MASK).unwrap_or(0)
}

#[inline]
fn storage_key_hash(addr: &Address, key: &H256) -> u64 {
    let a = addr.as_fixed_bytes();
    let k = key.as_fixed_bytes();
    let w0 = u64::from_le_bytes([a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]]);
    let w1 = u64::from_le_bytes([k[0], k[1], k[2], k[3], k[4], k[5], k[6], k[7]]);
    // Mix the trailing key word (where small sequential Solidity slot indices live)
    // BEFORE multiplying so consecutive slots spread uniformly across all shards.
    let w2 = u64::from_be_bytes([k[24], k[25], k[26], k[27], k[28], k[29], k[30], k[31]]);
    let mixed =
        (w0 ^ w1 ^ w2.rotate_left(17) ^ shard_hash_seed()).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    mixed ^ (mixed >> 32)
}

#[inline]
fn storage_shard_idx(addr: &Address, key: &H256) -> usize {
    usize::try_from(storage_key_hash(addr, key) & CACHE_SHARD_MASK).unwrap_or(0)
}

/// Lock-free 4096-bit (512-byte) 2-probe Bloom filter tracking keys published as cold
/// backing-store misses (`resident: false`) during this block.
///
/// Writers set both bits with `Ordering::Release` AFTER inserting `resident: false` into the
/// per-block shard and BEFORE offering the fill to [`FlatStateLayer`]. Direct-mode residency
/// readers check both bits with `Ordering::Acquire` AFTER observing a flat hit: if either bit
/// is clear, no cold fill for that key can have preceded the flat hit, so the hit is returned
/// as `resident = true` without acquiring any per-block shard lock.
const COLD_FILTER_WORDS: usize = 64;
const COLD_FILTER_MASK: u64 = 4095;
const _: () = assert!(COLD_FILTER_WORDS * 64 == 4096);

struct ColdKeyFilter {
    words: [AtomicU64; COLD_FILTER_WORDS],
}

impl ColdKeyFilter {
    fn new() -> Self {
        Self {
            words: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    #[inline]
    fn probes(hash: u64) -> ((usize, u64), (usize, u64)) {
        let b1 = usize::try_from(hash & COLD_FILTER_MASK).unwrap_or(0);
        let b2 = usize::try_from((hash >> 16) & COLD_FILTER_MASK).unwrap_or(0);
        ((b1 >> 6, 1u64 << (b1 & 63)), (b2 >> 6, 1u64 << (b2 & 63)))
    }

    #[inline]
    fn insert(&self, hash: u64) {
        let ((w1, m1), (w2, m2)) = Self::probes(hash);
        #[expect(
            clippy::indexing_slicing,
            reason = "word index masked to COLD_FILTER_WORDS"
        )]
        if w1 == w2 {
            self.words[w1].fetch_or(m1 | m2, Ordering::Release);
        } else {
            self.words[w1].fetch_or(m1, Ordering::Release);
            self.words[w2].fetch_or(m2, Ordering::Release);
        }
    }

    #[inline]
    fn may_contain(&self, hash: u64) -> bool {
        let ((w1, m1), (w2, m2)) = Self::probes(hash);
        #[expect(
            clippy::indexing_slicing,
            reason = "word index masked to COLD_FILTER_WORDS"
        )]
        {
            (self.words[w1].load(Ordering::Acquire) & m1) != 0
                && (self.words[w2].load(Ordering::Acquire) & m2) != 0
        }
    }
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
    /// Like [`Self::fill_account`], also returning `keccak(address)` if the layer computed it
    /// while filling so callers can reuse it on subsequent cold storage reads.
    fn fill_account_with_hash(&self, address: Address, state: AccountState) -> Option<H256> {
        self.fill_account(address, state);
        None
    }
    /// Offers a slot value read from the backing database.
    fn fill_storage(&self, address: Address, key: H256, value: U256);
    /// Whether fills published through [`Self::fill_account`], [`Self::fill_account_with_hash`],
    /// and [`Self::fill_storage`] synchronize-with (Release/Acquire) any subsequent read that
    /// observes those fills.
    ///
    /// When `true`, [`DirectFlatView`]'s residency check may use its lock-free cold-key filter
    /// to avoid acquiring per-block shard locks on warm flat hits. Default: `false`, which
    /// conservatively consults the per-block shard on every flat hit.
    fn synchronized_fills(&self) -> bool {
        false
    }
}

/// Touched-key snapshot returned by [`CachingDatabase::touched_keys_where`].
pub struct TouchedKeys {
    /// Touched accounts with their storage roots.
    pub accounts: Vec<(Address, H256)>,
    /// Touched storage slots as `(account address, slot key)`.
    pub slots: Vec<(Address, H256)>,
}

#[cfg(test)]
thread_local! {
    /// Optional hook run right after a residency lookup misses its per-block shard (before
    /// probing the flat layer), so tests can interleave a concurrent cold fill in that window.
    static AFTER_RESIDENCY_SHARD_MISS: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

#[inline(always)]
fn pause_after_residency_shard_miss() {
    #[cfg(test)]
    AFTER_RESIDENCY_SHARD_MISS.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook();
        }
    });
}

/// Parent-state `(storage_root, optional keccak(address))` hint returned by
/// [`Database::get_account_state_with_root_hint`].
pub type StorageRootHint = (H256, Option<H256>);

/// An [`AccountState`] paired with its optional backing [`StorageRootHint`].
pub type AccountStateWithHint = (AccountState, Option<StorageRootHint>);

pub trait Database: Send + Sync {
    /// Whether every `AccountState::storage_root` returned by this layer (or served from an
    /// attached cross-block [`FlatStateLayer`] at the same state) is certified valid for
    /// [`Self::get_storage_value_with_root`]. Default: `false`.
    ///
    /// Layers whose [`Self::get_account_state_with_root_hint`] may return `None` (e.g.
    /// `OverlayDb`) or a root different from `state.storage_root` must keep the default `false`.
    fn certifies_storage_roots(&self) -> bool {
        false
    }
    /// Whether this layer may return synthetic (non-backing) [`AccountState`] values — such as
    /// intra-block overlay accounts with sentinel `storage_root`s — that must never be filled
    /// into an attached cross-block [`FlatStateLayer`]. Default: `false`.
    fn has_synthetic_accounts(&self) -> bool {
        false
    }
    fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError>;
    /// Like [`Self::get_account_state`], also returning an optional [`StorageRootHint`]
    /// valid at this layer's backing state so callers can pass it to
    /// [`Self::get_storage_value_with_root`] even if an intermediate flat cache evicts the account.
    ///
    /// Default: attaches `(state.storage_root, None)` only when [`Self::certifies_storage_roots`]
    /// is `true`, so overlay/override layers never supply a synthetic storage root to the backing
    /// store.
    fn get_account_state_with_root_hint(
        &self,
        address: Address,
    ) -> Result<(AccountState, Option<StorageRootHint>), DatabaseError> {
        let state = self.get_account_state(address)?;
        let hint = self
            .certifies_storage_roots()
            .then_some((state.storage_root, None));
        Ok((state, hint))
    }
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
    /// Like [`Self::cached_account_state`], also reporting whether the value was held by a
    /// cache that outlives the block (`resident`) in one lookup so concurrent eviction or
    /// epoch advances cannot split value and provenance.
    ///
    /// Default: conservatively reports `resident = false` without making a separate
    /// [`Self::has_resident_account`] call; layers that track residency should override this
    /// paired lookup.
    fn cached_account_state_with_residency(
        &self,
        address: Address,
    ) -> Option<(AccountState, bool)> {
        self.cached_account_state(address)
            .map(|state| (state, false))
    }
    /// The storage value this layer already holds in memory, without reading the backing
    /// store. Default: `None`.
    fn cached_storage_value(&self, _address: Address, _key: H256) -> Option<U256> {
        None
    }
    /// Like [`Self::cached_storage_value`], also reporting whether the value was held by a
    /// cache that outlives the block (`resident`) in one lookup.
    ///
    /// Default: conservatively reports `resident = false` without making a separate
    /// [`Self::has_resident_storage`] call; layers that track residency should override this
    /// paired lookup.
    fn cached_storage_value_with_residency(
        &self,
        address: Address,
        key: H256,
    ) -> Option<(U256, bool)> {
        self.cached_storage_value(address, key)
            .map(|value| (value, false))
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
    /// Like [`Self::get_account_states_batch`], also returning each account's optional backing
    /// [`StorageRootHint`]. Default: delegates to [`Self::get_account_states_batch`], attaching
    /// `(state.storage_root, None)` only when [`Self::certifies_storage_roots`] is `true` so
    /// backends overriding only the plain batch method keep their batch I/O path and
    /// overlay/override layers never fabricate hints for synthetic roots.
    fn get_account_states_batch_with_root_hints(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<AccountStateWithHint>, DatabaseError> {
        let certified = self.certifies_storage_roots();
        self.get_account_states_batch(addresses).map(|states| {
            states
                .into_iter()
                .map(|s| {
                    let hint = certified.then_some((s.storage_root, None));
                    (s, hint)
                })
                .collect()
        })
    }
    /// Like [`Self::get_account_states_batch_counted`], also returning each account's optional
    /// backing [`StorageRootHint`]. Default: delegates to [`Self::get_account_states_batch_counted`],
    /// attaching `(state.storage_root, None)` only when [`Self::certifies_storage_roots`] is
    /// `true` so overlay/override layers never fabricate hints for synthetic roots.
    fn get_account_states_batch_counted_with_root_hints(
        &self,
        addresses: &[Address],
    ) -> Result<
        (
            Vec<AccountStateWithHint>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        let certified = self.certifies_storage_roots();
        let (states, counts) = self.get_account_states_batch_counted(addresses)?;
        Ok((
            states
                .into_iter()
                .map(|s| {
                    let hint = certified.then_some((s.storage_root, None));
                    (s, hint)
                })
                .collect(),
            counts,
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
        let mut out = Vec::with_capacity(code_hashes.len());
        for &h in code_hashes {
            match self.get_account_code(h) {
                Ok(code) => out.push(Some(code)),
                Err(DatabaseError::CodeNotFound(_)) => out.push(None),
                Err(err) => return Err(err),
            }
        }
        Ok(out)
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
            match self.get_account_code(hash) {
                Ok(code) => {
                    warmed = warmed.saturating_add(u64::try_from(code.size()).unwrap_or(u64::MAX));
                }
                Err(DatabaseError::CodeNotFound(_)) => {}
                Err(err) => return Err(err),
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
    /// Lock-free filter of accounts published as cold misses (`resident: false`) so direct-mode
    /// residency checks skip acquiring `accounts` shard locks on warm flat hits.
    cold_accounts: ColdKeyFilter,
    /// Lock-free filter of storage slots published as cold misses (`resident: false`).
    cold_storage: ColdKeyFilter,
    /// Cached `inner.certifies_storage_roots()` (immutable for this cache's lifetime).
    /// Only when `true` may flat-layer hits derive a [`StorageRootHint`] from `hit.state.storage_root`.
    inner_certifies_roots: bool,
    /// Cached `inner.has_synthetic_accounts()` (immutable for this cache's lifetime).
    inner_synthetic_accounts: bool,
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
    /// State changes recorded via [`Database::record_block_writes`].
    block_writes: std::sync::Mutex<Vec<AccountUpdate>>,
}

/// A handle over a [`CachingDatabase`] that serves [`FlatStateLayer`] hits directly without
/// copying them into the per-block sharded maps.
///
/// The lookup policy is local to this handle: another holder of the underlying
/// [`CachingDatabase`] (such as the mempool prewarmer, which calls
/// [`CachingDatabase::touched_keys_where`]) continues copying its own flat hits into the
/// per-block maps undisturbed, while both holders share backing-store misses, code, and the
/// precompile cache.
pub struct DirectFlatView {
    cache: Arc<CachingDatabase>,
}

impl CachingDatabase {
    pub fn new(inner: Arc<dyn Database>, precompile_cache_enabled: bool) -> Self {
        let inner_certifies_roots = inner.certifies_storage_roots();
        let inner_synthetic_accounts = inner.has_synthetic_accounts();
        Self {
            inner,
            flat: OnceLock::new(),
            record_writes: AtomicBool::new(false),
            accounts: std::array::from_fn(|_| RwLock::new(AccountCache::default())),
            storage: std::array::from_fn(|_| RwLock::new(StorageCache::default())),
            cold_accounts: ColdKeyFilter::new(),
            cold_storage: ColdKeyFilter::new(),
            inner_certifies_roots,
            inner_synthetic_accounts,
            code: RwLock::new(CodeCache::default()),
            code_metadata: RwLock::new(SeededHashMap::default()),
            code_bytes: AtomicU64::new(0),
            precompile_cache: precompile_cache_enabled.then(PrecompileCache::new),
            chain_config: OnceLock::new(),
            block_writes: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Consumes a uniquely owned [`CachingDatabase`], dropping `inner` (and any pinned backing
    /// snapshot) synchronously while returning the potentially large per-block maps and caches
    /// so the caller can deallocate them off the critical path.
    pub fn into_caches_for_drop(self) -> impl Send + 'static {
        (
            self.accounts,
            self.storage,
            self.code,
            self.code_metadata,
            self.precompile_cache,
            self.block_writes,
        )
    }

    /// Returns a [`DirectFlatView`] sharing this cache whose reads return [`FlatStateLayer`]
    /// hits directly without touching the per-block shard locks.
    pub fn direct_flat_view(self: &Arc<Self>) -> DirectFlatView {
        DirectFlatView {
            cache: Arc::clone(self),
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

    /// Attaches `flat` below this cache.
    ///
    /// Returns `false` if a flat layer is attached already OR if the underlying database is
    /// synthetic or does not certify storage roots (`!can_fill_flat()`), so a shared base-state
    /// flat layer can neither shadow synthetic/override accounts nor be polluted by uncertified
    /// roots.
    pub fn attach_flat_state(&self, flat: Arc<dyn FlatStateLayer>) -> bool {
        if !self.can_fill_flat() {
            return false;
        }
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
    /// when `!DIRECT_FLAT` so later reads stay in this cache and appear in
    /// [`Self::touched_keys_where`].
    fn flat_account<const DIRECT_FLAT: bool>(&self, address: Address) -> Option<AccountState> {
        let hit = self.flat.get()?.account(address)?;
        if !DIRECT_FLAT && let Ok(mut shard) = self.write_account_shard(&address) {
            shard.entry(address).or_insert(AccountCacheEntry::from_flat(
                hit,
                self.inner_certifies_roots,
            ));
        }
        Some(hit.state)
    }

    /// The slot value held by the attached [`FlatStateLayer`], kept like [`Self::flat_account`].
    fn flat_storage<const DIRECT_FLAT: bool>(&self, address: Address, key: H256) -> Option<U256> {
        let value = self.flat.get()?.storage(address, key)?;
        if !DIRECT_FLAT && let Ok(mut shard) = self.write_storage_shard(&address, &key) {
            shard
                .entry((address, key))
                .or_insert(CacheEntry::from_flat(value));
        }
        Some(value)
    }

    /// Whether this cache is allowed to populate an attached shared [`FlatStateLayer`].
    ///
    /// Requires both a non-synthetic backend and explicit storage-root certification so an
    /// uncertified/legacy producer can never write an uncertified root into a shared flat layer
    /// that a later certified reader would promote into a trusted [`StorageRootHint`].
    #[inline]
    fn can_fill_flat(&self) -> bool {
        self.inner_certifies_roots && !self.inner_synthetic_accounts
    }

    fn fill_flat_account(&self, address: Address, state: AccountState) -> Option<H256> {
        if !self.can_fill_flat() {
            return None;
        }
        self.flat.get()?.fill_account_with_hash(address, state)
    }

    fn fill_flat_storage(&self, address: Address, key: H256, value: U256) {
        if !self.can_fill_flat() {
            return;
        }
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

    /// Returns the [`StorageRootHint`] for a [`FlatStateLayer`] hit.
    ///
    /// Only derives a hint when `inner` explicitly certifies that every `AccountState::storage_root`
    /// at this state is valid for [`Database::get_storage_value_with_root`], so a fresh cache
    /// reading an entry filled by an earlier cache over an uncertified/legacy backend can never
    /// promote an uncertified root into a trusted hint.
    #[inline]
    fn flat_hit_root_hint(&self, hit: FlatAccount) -> Option<StorageRootHint> {
        self.inner_certifies_roots
            .then_some((hit.state.storage_root, Some(hit.hashed_address)))
    }

    /// Reads a slot this cache misses from the layer below. When this cache or the flat layer
    /// holds the slot's account with a certified storage-root hint, it hands that root down with
    /// the read (and its hashed address when known); otherwise it falls back to a plain read.
    fn read_storage_below<const DIRECT_FLAT: bool>(
        &self,
        address: Address,
        key: H256,
    ) -> Result<U256, DatabaseError> {
        if DIRECT_FLAT && let Some(hit) = self.flat.get().and_then(|flat| flat.account(address)) {
            if let Some((storage_root, hashed_address)) = self.flat_hit_root_hint(hit) {
                return self.inner.get_storage_value_with_root(
                    address,
                    key,
                    storage_root,
                    hashed_address,
                );
            }
            return self.inner.get_storage_value(address, key);
        }
        // Copied out first, so the shard's read lock is released before the store read below
        // and never blocks a writer to that shard for the length of a disk read.
        let cached = self.read_account_shard(&address)?.get(&address).copied();
        if let Some(entry) = cached {
            if let Some((storage_root, hashed_address)) = entry.root_hint {
                return self.inner.get_storage_value_with_root(
                    address,
                    key,
                    storage_root,
                    hashed_address,
                );
            }
            return self.inner.get_storage_value(address, key);
        }
        if !DIRECT_FLAT && let Some(hit) = self.flat.get().and_then(|flat| flat.account(address)) {
            if let Some((storage_root, hashed_address)) = self.flat_hit_root_hint(hit) {
                return self.inner.get_storage_value_with_root(
                    address,
                    key,
                    storage_root,
                    hashed_address,
                );
            }
            return self.inner.get_storage_value(address, key);
        }
        self.inner.get_storage_value(address, key)
    }

    /// Per-slot parallel point-gets, in `missing` order. Warm-optimal fan-out
    /// for normal-sized prefetch batches; bloated batches use the sorted batch
    /// multi_get instead (see `prefetch_storage`).
    #[cfg(feature = "rayon")]
    fn point_get_storage_many<const DIRECT_FLAT: bool>(
        &self,
        missing: &[(Address, H256)],
    ) -> Result<Vec<U256>, DatabaseError> {
        use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
        missing
            .par_iter()
            .map(|&(addr, key)| self.read_storage_below::<DIRECT_FLAT>(addr, key))
            .collect()
    }

    #[cfg(not(feature = "rayon"))]
    fn point_get_storage_many<const DIRECT_FLAT: bool>(
        &self,
        missing: &[(Address, H256)],
    ) -> Result<Vec<U256>, DatabaseError> {
        missing
            .iter()
            .map(|&(addr, key)| self.read_storage_below::<DIRECT_FLAT>(addr, key))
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
                        .map(|(addr, entry)| (*addr, entry.state.storage_root)),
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
    ) -> Result<Vec<AccountStateWithHint>, DatabaseError> {
        use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
        missing
            .par_iter()
            .map(|&addr| self.inner.get_account_state_with_root_hint(addr))
            .collect()
    }

    #[cfg(not(feature = "rayon"))]
    fn point_get_accounts_many(
        &self,
        missing: &[Address],
    ) -> Result<Vec<AccountStateWithHint>, DatabaseError> {
        missing
            .iter()
            .map(|&addr| self.inner.get_account_state_with_root_hint(addr))
            .collect()
    }

    /// Publishes accounts read from the backing store into the per-block shards (`resident: false`)
    /// BEFORE offering them to the flat layer, so a concurrent residency check can never observe
    /// a newly filled cold read in the flat layer before its non-resident provenance is recorded.
    ///
    /// Only caches over certified, non-synthetic backends (`can_fill_flat()`) offer entries with a
    /// verified `root_hint` to the flat layer, so synthetic or uncertified roots can never enter
    /// a shared flat layer and be promoted into trusted hints by another reader. Any
    /// `hashed_address` computed during flat fill is written back into both `states` and the
    /// per-block shard entries.
    fn publish_accounts_from_below(
        &self,
        addresses: &[Address],
        states: &mut [AccountStateWithHint],
    ) -> Result<(), DatabaseError> {
        if states.len() != addresses.len() {
            return Err(DatabaseError::Custom(format!(
                "account batch length mismatch: expected {}, got {}",
                addresses.len(),
                states.len()
            )));
        }
        let mut by_shard: [Vec<(Address, AccountStateWithHint)>; CACHE_SHARDS] =
            std::array::from_fn(|_| Vec::new());
        for (&addr, &state_and_hint) in addresses.iter().zip(states.iter()) {
            #[expect(
                clippy::indexing_slicing,
                reason = "account_shard_idx masked to CACHE_SHARDS"
            )]
            by_shard[account_shard_idx(&addr)].push((addr, state_and_hint));
        }
        for (idx, entries) in by_shard.into_iter().enumerate() {
            if entries.is_empty() {
                continue;
            }
            #[expect(clippy::indexing_slicing, reason = "idx in 0..CACHE_SHARDS")]
            let mut shard = self.accounts[idx]
                .write()
                .map_err(poison_error_to_db_error)?;
            for (addr, (state, root_hint)) in entries {
                shard
                    .entry(addr)
                    .or_insert(AccountCacheEntry::from_below(state, root_hint));
                self.cold_accounts.insert(account_key_hash(&addr));
            }
        }
        if self.can_fill_flat()
            && let Some(flat) = self.flat.get()
        {
            let mut hashes_by_shard: [Vec<(Address, H256)>; CACHE_SHARDS] =
                std::array::from_fn(|_| Vec::new());
            let mut any_hash = false;
            for (&addr, (state, root_hint)) in addresses.iter().zip(states.iter_mut()) {
                if let Some((_, ref mut hint_hashed)) = *root_hint
                    && let Some(hashed) = flat.fill_account_with_hash(addr, *state)
                {
                    hint_hashed.get_or_insert(hashed);
                    #[expect(
                        clippy::indexing_slicing,
                        reason = "account_shard_idx masked to CACHE_SHARDS"
                    )]
                    hashes_by_shard[account_shard_idx(&addr)].push((addr, hashed));
                    any_hash = true;
                }
            }
            if any_hash {
                for (idx, entries) in hashes_by_shard.into_iter().enumerate() {
                    if entries.is_empty() {
                        continue;
                    }
                    #[expect(clippy::indexing_slicing, reason = "idx in 0..CACHE_SHARDS")]
                    let mut shard = self.accounts[idx]
                        .write()
                        .map_err(poison_error_to_db_error)?;
                    for (addr, hashed) in entries {
                        if let Some(entry) = shard.get_mut(&addr)
                            && let Some((_, ref mut hint_hashed)) = entry.root_hint
                        {
                            hint_hashed.get_or_insert(hashed);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Publishes slots read from the backing store into the per-block shards (`resident: false`)
    /// BEFORE offering them to the flat layer, preserving exact residency provenance.
    fn publish_storage_from_below(
        &self,
        keys: &[(Address, H256)],
        values: &[U256],
    ) -> Result<(), DatabaseError> {
        if values.len() != keys.len() {
            return Err(DatabaseError::Custom(format!(
                "storage batch length mismatch: expected {}, got {}",
                keys.len(),
                values.len()
            )));
        }
        let mut by_shard: [Vec<((Address, H256), U256)>; CACHE_SHARDS] =
            std::array::from_fn(|_| Vec::new());
        for (&(addr, key), &value) in keys.iter().zip(values) {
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
                self.cold_storage.insert(storage_key_hash(&k.0, &k.1));
            }
        }
        if self.can_fill_flat()
            && let Some(flat) = self.flat.get()
        {
            for (&(addr, key), &value) in keys.iter().zip(values) {
                flat.fill_storage(addr, key, value);
            }
        }
        Ok(())
    }

    /// Reads `missing` from the layer below, publishes non-resident provenance to the per-block
    /// map before offering each state to the flat layer, and returns the states in `missing` order.
    fn read_accounts_below(
        &self,
        missing: &[Address],
    ) -> Result<Vec<AccountStateWithHint>, DatabaseError> {
        let mut states = if missing.len() >= BLOATED_BATCH_THRESHOLD {
            self.inner
                .get_account_states_batch_with_root_hints(missing)?
        } else {
            self.point_get_accounts_many(missing)?
        };
        self.publish_accounts_from_below(missing, &mut states)?;
        Ok(states)
    }

    fn get_account_state_with_root_hint_impl<const DIRECT_FLAT: bool>(
        &self,
        address: Address,
    ) -> Result<AccountStateWithHint, DatabaseError> {
        if DIRECT_FLAT {
            if let Some(flat) = self.flat.get()
                && let Some(hit) = flat.account(address)
            {
                return Ok((hit.state, self.flat_hit_root_hint(hit)));
            }
            if let Some(entry) = self.read_account_shard(&address)?.get(&address).copied() {
                return Ok((entry.state, entry.root_hint));
            }
        } else {
            // Check sharded delta cache, then the flat layer, which keeps its hit there.
            let cached = self.read_account_shard(&address)?.get(&address).copied();
            if let Some(entry) = cached {
                return Ok((entry.state, entry.root_hint));
            }
            if let Some(hit) = self.flat.get().and_then(|flat| flat.account(address)) {
                if let Ok(mut shard) = self.write_account_shard(&address) {
                    let entry = shard.entry(address).or_insert(AccountCacheEntry::from_flat(
                        hit,
                        self.inner_certifies_roots,
                    ));
                    return Ok((entry.state, entry.root_hint));
                }
                return Ok((hit.state, self.flat_hit_root_hint(hit)));
            }
        }

        // Cache miss: query underlying database, preserving its optional storage-root hint
        // verbatim so synthetic/overlay layers never have a sentinel root turned into a hint.
        let (state, mut root_hint) = self.inner.get_account_state_with_root_hint(address)?;

        // Publish non-resident provenance and cold Bloom filter atomically under the shard
        // write lock BEFORE offering the fill to the flat layer, so neither a copying reader
        // nor a direct reader can observe an inconsistent state between shard and filter.
        {
            let mut shard = self.write_account_shard(&address)?;
            shard
                .entry(address)
                .or_insert(AccountCacheEntry::from_below(state, root_hint));
            self.cold_accounts.insert(account_key_hash(&address));
        }

        // Offer accounts to the flat layer only when the backing store is non-synthetic and
        // certified (`can_fill_flat()`) and vouched for a real `root_hint`, so uncertified or
        // synthetic sentinel roots can never pollute a shared flat layer.
        if let Some((_, ref mut hint_hashed)) = root_hint
            && let Some(hashed_address) = self.fill_flat_account(address, state)
        {
            hint_hashed.get_or_insert(hashed_address);
            if let Some(entry) = self.write_account_shard(&address)?.get_mut(&address)
                && let Some((_, ref mut shard_hashed)) = entry.root_hint
            {
                shard_hashed.get_or_insert(hashed_address);
            }
        }

        Ok((state, root_hint))
    }

    fn get_account_state_impl<const DIRECT_FLAT: bool>(
        &self,
        address: Address,
    ) -> Result<AccountState, DatabaseError> {
        self.get_account_state_with_root_hint_impl::<DIRECT_FLAT>(address)
            .map(|(state, _)| state)
    }

    fn get_storage_value_impl<const DIRECT_FLAT: bool>(
        &self,
        address: Address,
        key: H256,
    ) -> Result<U256, DatabaseError> {
        self.get_storage_value_with_known_root_impl::<DIRECT_FLAT>(address, key, None)
    }

    fn get_storage_value_with_known_root_impl<const DIRECT_FLAT: bool>(
        &self,
        address: Address,
        key: H256,
        known_root: Option<(H256, Option<H256>)>,
    ) -> Result<U256, DatabaseError> {
        if DIRECT_FLAT {
            if let Some(flat) = self.flat.get()
                && let Some(value) = flat.storage(address, key)
            {
                return Ok(value);
            }
            if let Some(entry) = self
                .read_storage_shard(&address, &key)?
                .get(&(address, key))
                .copied()
            {
                return Ok(entry.value);
            }
        } else {
            // Check sharded delta cache, then the flat layer, which keeps its hit there.
            let cached = self
                .read_storage_shard(&address, &key)?
                .get(&(address, key))
                .copied();
            if let Some(entry) = cached {
                return Ok(entry.value);
            }
            if let Some(value) = self.flat_storage::<false>(address, key) {
                return Ok(value);
            }
        }

        // Cache miss: query underlying database
        let value = match known_root {
            Some((storage_root, hashed_address)) => self.inner.get_storage_value_with_root(
                address,
                key,
                storage_root,
                hashed_address,
            )?,
            None => self.read_storage_below::<DIRECT_FLAT>(address, key)?,
        };

        // Publish non-resident provenance and set the cold Bloom filter atomically under the
        // shard write lock BEFORE offering the fill to the flat layer.
        {
            let mut shard = self.write_storage_shard(&address, &key)?;
            shard
                .entry((address, key))
                .or_insert(CacheEntry::from_below(value));
            self.cold_storage.insert(storage_key_hash(&address, &key));
        }
        self.fill_flat_storage(address, key, value);

        Ok(value)
    }

    fn cached_account_state_impl<const DIRECT_FLAT: bool>(
        &self,
        address: Address,
    ) -> Option<AccountState> {
        if DIRECT_FLAT {
            if let Some(flat) = self.flat.get()
                && let Some(hit) = flat.account(address)
            {
                return Some(hit.state);
            }
            return self
                .read_account_shard(&address)
                .ok()?
                .get(&address)
                .map(|entry| entry.state);
        }
        let cached = self
            .read_account_shard(&address)
            .ok()?
            .get(&address)
            .copied();
        match cached {
            Some(entry) => Some(entry.state),
            None => self.flat_account::<false>(address),
        }
    }

    fn cached_storage_value_impl<const DIRECT_FLAT: bool>(
        &self,
        address: Address,
        key: H256,
    ) -> Option<U256> {
        if DIRECT_FLAT {
            if let Some(flat) = self.flat.get()
                && let Some(value) = flat.storage(address, key)
            {
                return Some(value);
            }
            return self
                .read_storage_shard(&address, &key)
                .ok()?
                .get(&(address, key))
                .map(|entry| entry.value);
        }
        let cached = self
            .read_storage_shard(&address, &key)
            .ok()?
            .get(&(address, key))
            .copied();
        match cached {
            Some(entry) => Some(entry.value),
            None => self.flat_storage::<false>(address, key),
        }
    }

    fn cached_account_state_with_residency_impl<const DIRECT_FLAT: bool>(
        &self,
        address: Address,
    ) -> Option<(AccountState, bool)> {
        if DIRECT_FLAT {
            if let Some(flat) = self.flat.get()
                && let Some(hit) = flat.account(address)
            {
                pause_after_residency_shard_miss();
                // Lock-free fast path when `flat` provides Release/Acquire publication:
                // writers mark `cold_accounts` (Release) under the shard write lock before
                // filling `flat`. If the filter does not match, no cold fill for `address`
                // can have preceded this flat hit, so we skip acquiring the shard lock.
                if flat.synchronized_fills()
                    && !self.cold_accounts.may_contain(account_key_hash(&address))
                {
                    return Some((hit.state, true));
                }
                if let Some(entry) = self
                    .read_account_shard(&address)
                    .ok()?
                    .get(&address)
                    .copied()
                {
                    return Some((entry.state, entry.resident));
                }
                return Some((hit.state, true));
            }
            pause_after_residency_shard_miss();
            return self
                .read_account_shard(&address)
                .ok()?
                .get(&address)
                .map(|entry| (entry.state, entry.resident));
        }
        let cached = self
            .read_account_shard(&address)
            .ok()?
            .get(&address)
            .copied();
        if let Some(entry) = cached {
            return Some((entry.state, entry.resident));
        }
        pause_after_residency_shard_miss();
        let Some(hit) = self.flat.get().and_then(|flat| flat.account(address)) else {
            // Re-check the shard in case a concurrent cold read published the key into the
            // shard while the flat layer evicted it or moved to another epoch.
            return self
                .read_account_shard(&address)
                .ok()?
                .get(&address)
                .map(|entry| (entry.state, entry.resident));
        };
        // Resolve against the shard under its write lock: if a concurrent cold fill published
        // `resident: false` after our read lock missed and before our flat lookup hit,
        // `or_insert` keeps and returns that `resident: false` entry.
        if let Ok(mut shard) = self.write_account_shard(&address) {
            let entry = shard.entry(address).or_insert(AccountCacheEntry::from_flat(
                hit,
                self.inner_certifies_roots,
            ));
            return Some((entry.state, entry.resident));
        }
        Some((hit.state, true))
    }

    fn cached_storage_value_with_residency_impl<const DIRECT_FLAT: bool>(
        &self,
        address: Address,
        key: H256,
    ) -> Option<(U256, bool)> {
        if DIRECT_FLAT {
            if let Some(flat) = self.flat.get()
                && let Some(value) = flat.storage(address, key)
            {
                pause_after_residency_shard_miss();
                if flat.synchronized_fills()
                    && !self
                        .cold_storage
                        .may_contain(storage_key_hash(&address, &key))
                {
                    return Some((value, true));
                }
                if let Some(entry) = self
                    .read_storage_shard(&address, &key)
                    .ok()?
                    .get(&(address, key))
                    .copied()
                {
                    return Some((entry.value, entry.resident));
                }
                return Some((value, true));
            }
            pause_after_residency_shard_miss();
            return self
                .read_storage_shard(&address, &key)
                .ok()?
                .get(&(address, key))
                .map(|entry| (entry.value, entry.resident));
        }
        let cached = self
            .read_storage_shard(&address, &key)
            .ok()?
            .get(&(address, key))
            .copied();
        if let Some(entry) = cached {
            return Some((entry.value, entry.resident));
        }
        pause_after_residency_shard_miss();
        let Some(value) = self.flat.get().and_then(|flat| flat.storage(address, key)) else {
            return self
                .read_storage_shard(&address, &key)
                .ok()?
                .get(&(address, key))
                .map(|entry| (entry.value, entry.resident));
        };
        if let Ok(mut shard) = self.write_storage_shard(&address, &key) {
            let entry = shard
                .entry((address, key))
                .or_insert(CacheEntry::from_flat(value));
            return Some((entry.value, entry.resident));
        }
        Some((value, true))
    }

    /// Non-mutating lookup for batch account reads: returns `(entry, Some(hit))` when the answer
    /// came from `flat` in copying mode (`!DIRECT_FLAT`) so the caller can defer inserting the
    /// flat hit into per-block shards until any backend miss batch succeeds and passes length
    /// validation.
    fn peek_account_for_batch<const DIRECT_FLAT: bool>(
        &self,
        address: Address,
    ) -> Option<(AccountStateWithHint, Option<FlatAccount>)> {
        if DIRECT_FLAT {
            if let Some(flat) = self.flat.get()
                && let Some(hit) = flat.account(address)
            {
                return Some(((hit.state, self.flat_hit_root_hint(hit)), None));
            }
            return self
                .read_account_shard(&address)
                .ok()?
                .get(&address)
                .map(|entry| ((entry.state, entry.root_hint), None));
        }
        if let Some(entry) = self
            .read_account_shard(&address)
            .ok()?
            .get(&address)
            .copied()
        {
            return Some(((entry.state, entry.root_hint), None));
        }
        if let Some(hit) = self.flat.get().and_then(|flat| flat.account(address)) {
            return Some(((hit.state, self.flat_hit_root_hint(hit)), Some(hit)));
        }
        None
    }

    fn commit_deferred_flat_account_hits(&self, flat_hits: Vec<(Address, FlatAccount)>) {
        if flat_hits.is_empty() {
            return;
        }
        let mut by_shard: [Vec<(Address, FlatAccount)>; CACHE_SHARDS] =
            std::array::from_fn(|_| Vec::new());
        for (addr, hit) in flat_hits {
            #[expect(
                clippy::indexing_slicing,
                reason = "account_shard_idx masked to CACHE_SHARDS"
            )]
            by_shard[account_shard_idx(&addr)].push((addr, hit));
        }
        for (idx, entries) in by_shard.into_iter().enumerate() {
            if entries.is_empty() {
                continue;
            }
            #[expect(clippy::indexing_slicing, reason = "idx in 0..CACHE_SHARDS")]
            if let Ok(mut shard) = self.accounts[idx].write() {
                for (addr, hit) in entries {
                    shard.entry(addr).or_insert(AccountCacheEntry::from_flat(
                        hit,
                        self.inner_certifies_roots,
                    ));
                }
            }
        }
    }

    /// Non-mutating lookup for batch storage reads: returns `(value, true)` when the answer came
    /// from `flat` in copying mode (`!DIRECT_FLAT`) so the caller can defer inserting the flat hit
    /// into per-block shards until any backend miss batch succeeds and passes length validation.
    fn peek_storage_for_batch<const DIRECT_FLAT: bool>(
        &self,
        address: Address,
        key: H256,
    ) -> Option<(U256, bool)> {
        if DIRECT_FLAT {
            if let Some(flat) = self.flat.get()
                && let Some(value) = flat.storage(address, key)
            {
                return Some((value, false));
            }
            return self
                .read_storage_shard(&address, &key)
                .ok()?
                .get(&(address, key))
                .map(|entry| (entry.value, false));
        }
        if let Some(entry) = self
            .read_storage_shard(&address, &key)
            .ok()?
            .get(&(address, key))
            .copied()
        {
            return Some((entry.value, false));
        }
        if let Some(value) = self.flat.get().and_then(|flat| flat.storage(address, key)) {
            return Some((value, true));
        }
        None
    }

    fn commit_deferred_flat_storage_hits(&self, flat_hits: Vec<((Address, H256), U256)>) {
        if flat_hits.is_empty() {
            return;
        }
        let mut by_shard: [Vec<((Address, H256), U256)>; CACHE_SHARDS] =
            std::array::from_fn(|_| Vec::new());
        for ((addr, key), value) in flat_hits {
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
            if let Ok(mut shard) = self.storage[idx].write() {
                for (k, value) in entries {
                    shard.entry(k).or_insert(CacheEntry::from_flat(value));
                }
            }
        }
    }

    fn get_account_states_batch_counted_with_root_hints_impl<const DIRECT_FLAT: bool>(
        &self,
        addresses: &[Address],
    ) -> Result<
        (
            Vec<AccountStateWithHint>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        let mut found: SeededHashMap<Address, AccountStateWithHint> = Default::default();
        let mut seen: SeededHashSet<Address> = Default::default();
        let mut flat_hits: Vec<(Address, FlatAccount)> = Vec::new();
        let mut missing = Vec::new();
        for &addr in addresses {
            if !seen.insert(addr) {
                continue;
            }
            match self.peek_account_for_batch::<DIRECT_FLAT>(addr) {
                Some((entry, flat_hit)) => {
                    found.insert(addr, entry);
                    if let Some(hit) = flat_hit {
                        flat_hits.push((addr, hit));
                    }
                }
                None => missing.push(addr),
            }
        }
        let read_counts = if missing.is_empty() {
            ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO
        } else {
            let (mut read, counts) = self
                .inner
                .get_account_states_batch_counted_with_root_hints(&missing)?;
            self.publish_accounts_from_below(&missing, &mut read)?;
            found.extend(missing.into_iter().zip(read));
            counts
        };
        self.commit_deferred_flat_account_hits(flat_hits);
        let entries = addresses
            .iter()
            .map(|addr| {
                found.get(addr).copied().ok_or_else(|| {
                    DatabaseError::Custom(format!("account {addr:?} missing after its read"))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok((entries, read_counts))
    }

    fn get_account_states_batch_with_root_hints_impl<const DIRECT_FLAT: bool>(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<AccountStateWithHint>, DatabaseError> {
        // One lookup per distinct address: a hit is kept as the answer and never looked up
        // again, since the flat layer may evict it, or move to another state, before a second
        // look.
        let mut found: SeededHashMap<Address, AccountStateWithHint> = Default::default();
        let mut seen: SeededHashSet<Address> = Default::default();
        let mut flat_hits: Vec<(Address, FlatAccount)> = Vec::new();
        let mut missing = Vec::new();
        for &addr in addresses {
            if !seen.insert(addr) {
                continue;
            }
            match self.peek_account_for_batch::<DIRECT_FLAT>(addr) {
                Some((entry, flat_hit)) => {
                    found.insert(addr, entry);
                    if let Some(hit) = flat_hit {
                        flat_hits.push((addr, hit));
                    }
                }
                None => missing.push(addr),
            }
        }
        if !missing.is_empty() {
            let read = self.read_accounts_below(&missing)?;
            found.extend(missing.into_iter().zip(read));
        }
        self.commit_deferred_flat_account_hits(flat_hits);
        addresses
            .iter()
            .map(|addr| {
                found.get(addr).copied().ok_or_else(|| {
                    DatabaseError::Custom(format!("account {addr:?} missing after its read"))
                })
            })
            .collect()
    }

    fn get_storage_values_batch_impl<const DIRECT_FLAT: bool>(
        &self,
        keys: &[(Address, H256)],
        counted: bool,
    ) -> Result<
        (
            Vec<U256>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        use ethrex_common::utils::backend_read_metrics::BatchReadCounts;

        let mut found: SeededHashMap<(Address, H256), U256> = Default::default();
        let mut seen: SeededHashSet<(Address, H256)> = Default::default();
        let mut flat_hits: Vec<((Address, H256), U256)> = Vec::new();
        let mut missing = Vec::new();
        for &(addr, key) in keys {
            if !seen.insert((addr, key)) {
                continue;
            }
            match self.peek_storage_for_batch::<DIRECT_FLAT>(addr, key) {
                Some((value, from_flat)) => {
                    found.insert((addr, key), value);
                    if from_flat {
                        flat_hits.push(((addr, key), value));
                    }
                }
                None => missing.push((addr, key)),
            }
        }
        let read_counts = if missing.is_empty() {
            BatchReadCounts::ZERO
        } else {
            let (read, counts) = if counted {
                self.inner.get_storage_values_batch_counted(&missing)?
            } else {
                (
                    self.inner.get_storage_values_batch(&missing)?,
                    BatchReadCounts::ZERO,
                )
            };
            self.publish_storage_from_below(&missing, &read)?;
            found.extend(missing.into_iter().zip(read));
            counts
        };
        self.commit_deferred_flat_storage_hits(flat_hits);
        let values = keys
            .iter()
            .map(|k| {
                found.get(k).copied().ok_or_else(|| {
                    DatabaseError::Custom(format!("storage {k:?} missing after its read"))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok((values, read_counts))
    }

    fn get_account_codes_batch_impl(
        &self,
        code_hashes: &[H256],
        counted: bool,
    ) -> Result<
        (
            Vec<Option<Code>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        use ethrex_common::utils::backend_read_metrics::BatchReadCounts;

        let mut found: SeededHashMap<H256, Option<Code>> = Default::default();
        let mut seen: SeededHashSet<H256> = Default::default();
        let mut missing = Vec::new();
        {
            let cache = self.read_code()?;
            for &hash in code_hashes {
                if !seen.insert(hash) {
                    continue;
                }
                if hash == *EMPTY_KECCAK_HASH {
                    found.insert(hash, Some(Code::default()));
                } else if let Some(code) = cache.get(&hash) {
                    found.insert(hash, Some(code.clone()));
                } else {
                    missing.push(hash);
                }
            }
        }
        let read_counts = if missing.is_empty() {
            BatchReadCounts::ZERO
        } else {
            let (codes, counts) = if counted {
                self.inner.get_account_codes_batch_counted(&missing)?
            } else {
                (
                    self.inner.get_account_codes_batch(&missing)?,
                    BatchReadCounts::ZERO,
                )
            };
            if codes.len() != missing.len() {
                return Err(DatabaseError::Custom(format!(
                    "code batch length mismatch: expected {}, got {}",
                    missing.len(),
                    codes.len()
                )));
            }
            let mut cache = self.write_code()?;
            for (hash, code) in missing.into_iter().zip(codes) {
                if let Some(ref c) = code {
                    self.keep_code(&mut cache, hash, c.clone());
                }
                found.insert(hash, code);
            }
            counts
        };
        let out = code_hashes
            .iter()
            .map(|h| found.get(h).cloned().flatten())
            .collect();
        Ok((out, read_counts))
    }

    fn get_account_states_batch_impl<const DIRECT_FLAT: bool>(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<AccountState>, DatabaseError> {
        self.get_account_states_batch_with_root_hints_impl::<DIRECT_FLAT>(addresses)
            .map(|entries| entries.into_iter().map(|(state, _)| state).collect())
    }

    fn prefetch_accounts_impl<const DIRECT_FLAT: bool>(
        &self,
        addresses: &[Address],
    ) -> Result<(), DatabaseError> {
        let mut seen: SeededHashSet<Address> = Default::default();
        let mut missing = Vec::new();
        let mut flat_hits = Vec::new();
        for &a in addresses {
            if !seen.insert(a) {
                continue;
            }
            match self.peek_account_for_batch::<DIRECT_FLAT>(a) {
                Some((_, Some(hit))) => flat_hits.push((a, hit)),
                Some((_, None)) => {}
                None => missing.push(a),
            }
        }
        if !missing.is_empty() {
            self.read_accounts_below(&missing)?;
        }
        self.commit_deferred_flat_account_hits(flat_hits);
        Ok(())
    }

    fn prefetch_storage_impl<const DIRECT_FLAT: bool>(
        &self,
        keys: &[(Address, H256)],
    ) -> Result<(), DatabaseError> {
        let mut seen: SeededHashSet<(Address, H256)> = Default::default();
        let mut missing = Vec::new();
        let mut flat_hits = Vec::new();
        for &(addr, key) in keys {
            if !seen.insert((addr, key)) {
                continue;
            }
            match self.peek_storage_for_batch::<DIRECT_FLAT>(addr, key) {
                Some((value, true)) => flat_hits.push(((addr, key), value)),
                Some((_, false)) => {}
                None => missing.push((addr, key)),
            }
        }
        if !missing.is_empty() {
            let values = if missing.len() >= BLOATED_BATCH_THRESHOLD {
                self.inner.get_storage_values_batch(&missing)?
            } else {
                self.point_get_storage_many::<DIRECT_FLAT>(&missing)?
            };
            self.publish_storage_from_below(&missing, &values)?;
        }
        self.commit_deferred_flat_storage_hits(flat_hits);
        Ok(())
    }

    fn prefetch_accounts_batched_impl<const DIRECT_FLAT: bool>(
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
        let mut flat_hits: Vec<(Address, FlatAccount)> = Vec::new();
        for &addr in addresses {
            if !seen.insert(addr) {
                continue;
            }
            if let Some(((state, _), flat_hit)) = self.peek_account_for_batch::<DIRECT_FLAT>(addr) {
                if state.code_hash != *EMPTY_KECCAK_HASH {
                    code_hashes.push(state.code_hash);
                }
                if let Some(hit) = flat_hit {
                    flat_hits.push((addr, hit));
                }
            } else {
                missing.push(addr);
            }
        }
        let (mut states, read_counts) = match missing.as_slice() {
            [] => {
                self.commit_deferred_flat_account_hits(flat_hits);
                return Ok((
                    code_hashes,
                    ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
                ));
            }
            [addr] if !measure_io => (
                vec![self.inner.get_account_state_with_root_hint(*addr)?],
                ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
            ),
            addrs if !measure_io => (
                self.inner.get_account_states_batch_with_root_hints(addrs)?,
                ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
            ),
            addrs => self
                .inner
                .get_account_states_batch_counted_with_root_hints(addrs)?,
        };
        self.publish_accounts_from_below(&missing, &mut states)?;
        self.commit_deferred_flat_account_hits(flat_hits);
        for (state, _) in &states {
            if state.code_hash != *EMPTY_KECCAK_HASH {
                code_hashes.push(state.code_hash);
            }
        }
        Ok((code_hashes, read_counts))
    }

    fn prefetch_storage_batched_impl<const DIRECT_FLAT: bool>(
        &self,
        keys: &[(Address, H256)],
        measure_io: bool,
    ) -> Result<ethrex_common::utils::backend_read_metrics::BatchReadCounts, DatabaseError> {
        let mut seen: SeededHashSet<(Address, H256)> = Default::default();
        let mut missing = Vec::new();
        let mut flat_hits: Vec<((Address, H256), U256)> = Vec::new();
        for &(addr, key) in keys {
            if !seen.insert((addr, key)) {
                continue;
            }
            match self.peek_storage_for_batch::<DIRECT_FLAT>(addr, key) {
                Some((value, from_flat)) => {
                    if from_flat {
                        flat_hits.push(((addr, key), value));
                    }
                }
                None => missing.push((addr, key)),
            }
        }
        let (values, read_counts) = match missing.as_slice() {
            [] => {
                self.commit_deferred_flat_storage_hits(flat_hits);
                return Ok(ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO);
            }
            [(addr, slot)] if !measure_io => (
                vec![self.read_storage_below::<DIRECT_FLAT>(*addr, *slot)?],
                ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
            ),
            batch if !measure_io => (
                self.inner.get_storage_values_batch(batch)?,
                ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
            ),
            batch => self.inner.get_storage_values_batch_counted(batch)?,
        };
        self.publish_storage_from_below(&missing, &values)?;
        self.commit_deferred_flat_storage_hits(flat_hits);
        Ok(read_counts)
    }
}

fn poison_error_to_db_error<T>(err: PoisonError<T>) -> DatabaseError {
    DatabaseError::Custom(format!("Cache lock poisoned: {err}"))
}

impl Database for CachingDatabase {
    fn certifies_storage_roots(&self) -> bool {
        self.inner_certifies_roots
    }

    fn has_synthetic_accounts(&self) -> bool {
        self.inner_synthetic_accounts
    }

    fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
        self.get_account_state_impl::<false>(address)
    }

    fn get_account_state_with_root_hint(
        &self,
        address: Address,
    ) -> Result<(AccountState, Option<StorageRootHint>), DatabaseError> {
        self.get_account_state_with_root_hint_impl::<false>(address)
    }

    fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
        self.get_storage_value_impl::<false>(address, key)
    }

    fn get_storage_value_with_root(
        &self,
        address: Address,
        key: H256,
        storage_root: H256,
        hashed_address: Option<H256>,
    ) -> Result<U256, DatabaseError> {
        self.get_storage_value_with_known_root_impl::<false>(
            address,
            key,
            Some((storage_root, hashed_address)),
        )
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
        matches!(
            self.cached_account_state_with_residency_impl::<false>(address),
            Some((_, true))
        )
    }

    fn has_resident_storage(&self, address: Address, key: H256) -> bool {
        matches!(
            self.cached_storage_value_with_residency_impl::<false>(address, key),
            Some((_, true))
        )
    }

    fn has_resident_code(&self, code_hash: H256) -> bool {
        self.inner.peek_account_code(code_hash).is_some()
    }

    fn peek_account_code(&self, code_hash: H256) -> Option<Code> {
        self.inner.peek_account_code(code_hash)
    }

    fn cached_account_state(&self, address: Address) -> Option<AccountState> {
        self.cached_account_state_impl::<false>(address)
    }

    fn cached_account_state_with_residency(
        &self,
        address: Address,
    ) -> Option<(AccountState, bool)> {
        self.cached_account_state_with_residency_impl::<false>(address)
    }

    fn cached_storage_value(&self, address: Address, key: H256) -> Option<U256> {
        self.cached_storage_value_impl::<false>(address, key)
    }

    fn cached_storage_value_with_residency(
        &self,
        address: Address,
        key: H256,
    ) -> Option<(U256, bool)> {
        self.cached_storage_value_with_residency_impl::<false>(address, key)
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
        self.get_account_states_batch_impl::<false>(addresses)
    }

    fn get_account_states_batch_with_root_hints(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<AccountStateWithHint>, DatabaseError> {
        self.get_account_states_batch_with_root_hints_impl::<false>(addresses)
    }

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
        let (entries, counts) =
            self.get_account_states_batch_counted_with_root_hints_impl::<false>(addresses)?;
        Ok((
            entries.into_iter().map(|(state, _)| state).collect(),
            counts,
        ))
    }

    fn get_account_states_batch_counted_with_root_hints(
        &self,
        addresses: &[Address],
    ) -> Result<
        (
            Vec<AccountStateWithHint>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        self.get_account_states_batch_counted_with_root_hints_impl::<false>(addresses)
    }

    fn get_account_codes_batch(
        &self,
        code_hashes: &[H256],
    ) -> Result<Vec<Option<Code>>, DatabaseError> {
        self.get_account_codes_batch_impl(code_hashes, false)
            .map(|(codes, _)| codes)
    }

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
        self.get_account_codes_batch_impl(code_hashes, true)
    }

    fn get_storage_values_batch(
        &self,
        keys: &[(Address, H256)],
    ) -> Result<Vec<U256>, DatabaseError> {
        self.get_storage_values_batch_impl::<false>(keys, false)
            .map(|(values, _)| values)
    }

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
        self.get_storage_values_batch_impl::<false>(keys, true)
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
        if codes.len() != missing.len() {
            return Err(DatabaseError::Custom(format!(
                "code batch length mismatch: expected {}, got {}",
                missing.len(),
                codes.len()
            )));
        }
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
        self.prefetch_accounts_impl::<false>(addresses)
    }

    fn prefetch_storage(&self, keys: &[(Address, H256)]) -> Result<(), DatabaseError> {
        self.prefetch_storage_impl::<false>(keys)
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
        self.prefetch_accounts_batched_impl::<false>(addresses, measure_io)
    }

    fn prefetch_storage_batched(
        &self,
        keys: &[(Address, H256)],
        measure_io: bool,
    ) -> Result<ethrex_common::utils::backend_read_metrics::BatchReadCounts, DatabaseError> {
        self.prefetch_storage_batched_impl::<false>(keys, measure_io)
    }
}

impl Database for DirectFlatView {
    fn certifies_storage_roots(&self) -> bool {
        self.cache.certifies_storage_roots()
    }

    fn has_synthetic_accounts(&self) -> bool {
        self.cache.has_synthetic_accounts()
    }

    fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
        self.cache.get_account_state_impl::<true>(address)
    }

    fn get_account_state_with_root_hint(
        &self,
        address: Address,
    ) -> Result<(AccountState, Option<StorageRootHint>), DatabaseError> {
        self.cache
            .get_account_state_with_root_hint_impl::<true>(address)
    }

    fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
        self.cache.get_storage_value_impl::<true>(address, key)
    }

    fn get_storage_value_with_root(
        &self,
        address: Address,
        key: H256,
        storage_root: H256,
        hashed_address: Option<H256>,
    ) -> Result<U256, DatabaseError> {
        self.cache.get_storage_value_with_known_root_impl::<true>(
            address,
            key,
            Some((storage_root, hashed_address)),
        )
    }

    fn get_block_hash(&self, block_number: u64) -> Result<H256, DatabaseError> {
        self.cache.get_block_hash(block_number)
    }

    fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
        self.cache.get_chain_config()
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
        self.cache.get_account_code(code_hash)
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
        self.cache.get_code_metadata(code_hash)
    }

    fn precompile_cache(&self) -> Option<&PrecompileCache> {
        self.cache.precompile_cache()
    }

    fn has_resident_account(&self, address: Address) -> bool {
        matches!(
            self.cache
                .cached_account_state_with_residency_impl::<true>(address),
            Some((_, true))
        )
    }

    fn has_resident_storage(&self, address: Address, key: H256) -> bool {
        matches!(
            self.cache
                .cached_storage_value_with_residency_impl::<true>(address, key),
            Some((_, true))
        )
    }

    fn has_resident_code(&self, code_hash: H256) -> bool {
        self.cache.has_resident_code(code_hash)
    }

    fn peek_account_code(&self, code_hash: H256) -> Option<Code> {
        self.cache.peek_account_code(code_hash)
    }

    fn cached_account_state(&self, address: Address) -> Option<AccountState> {
        self.cache.cached_account_state_impl::<true>(address)
    }

    fn cached_account_state_with_residency(
        &self,
        address: Address,
    ) -> Option<(AccountState, bool)> {
        self.cache
            .cached_account_state_with_residency_impl::<true>(address)
    }

    fn cached_storage_value(&self, address: Address, key: H256) -> Option<U256> {
        self.cache.cached_storage_value_impl::<true>(address, key)
    }

    fn cached_storage_value_with_residency(
        &self,
        address: Address,
        key: H256,
    ) -> Option<(U256, bool)> {
        self.cache
            .cached_storage_value_with_residency_impl::<true>(address, key)
    }

    fn cached_account_code(&self, code_hash: H256) -> Option<Code> {
        self.cache.cached_account_code(code_hash)
    }

    fn cached_code_metadata(&self, code_hash: H256) -> Option<CodeMetadata> {
        self.cache.cached_code_metadata(code_hash)
    }

    fn record_block_writes(&self, updates: &[AccountUpdate]) {
        self.cache.record_block_writes(updates);
    }

    fn get_account_states_batch(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<AccountState>, DatabaseError> {
        self.cache.get_account_states_batch_impl::<true>(addresses)
    }

    fn get_account_states_batch_with_root_hints(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<AccountStateWithHint>, DatabaseError> {
        self.cache
            .get_account_states_batch_with_root_hints_impl::<true>(addresses)
    }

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
        let (entries, counts) = self
            .cache
            .get_account_states_batch_counted_with_root_hints_impl::<true>(addresses)?;
        Ok((
            entries.into_iter().map(|(state, _)| state).collect(),
            counts,
        ))
    }

    fn get_account_states_batch_counted_with_root_hints(
        &self,
        addresses: &[Address],
    ) -> Result<
        (
            Vec<AccountStateWithHint>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        self.cache
            .get_account_states_batch_counted_with_root_hints_impl::<true>(addresses)
    }

    fn get_account_codes_batch(
        &self,
        code_hashes: &[H256],
    ) -> Result<Vec<Option<Code>>, DatabaseError> {
        self.cache
            .get_account_codes_batch_impl(code_hashes, false)
            .map(|(codes, _)| codes)
    }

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
        self.cache.get_account_codes_batch_impl(code_hashes, true)
    }

    fn get_storage_values_batch(
        &self,
        keys: &[(Address, H256)],
    ) -> Result<Vec<U256>, DatabaseError> {
        self.cache
            .get_storage_values_batch_impl::<true>(keys, false)
            .map(|(values, _)| values)
    }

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
        self.cache.get_storage_values_batch_impl::<true>(keys, true)
    }

    fn code_cache_budget_bytes(&self) -> u64 {
        self.cache.code_cache_budget_bytes()
    }

    fn prefetch_codes(&self, code_hashes: &[H256]) -> Result<u64, DatabaseError> {
        self.cache.prefetch_codes(code_hashes)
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
        self.cache.prefetch_codes_batched(code_hashes, measure_io)
    }

    fn prefetch_accounts(&self, addresses: &[Address]) -> Result<(), DatabaseError> {
        self.cache.prefetch_accounts_impl::<true>(addresses)
    }

    fn prefetch_storage(&self, keys: &[(Address, H256)]) -> Result<(), DatabaseError> {
        self.cache.prefetch_storage_impl::<true>(keys)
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
        self.cache
            .prefetch_accounts_batched_impl::<true>(addresses, measure_io)
    }

    fn prefetch_storage_batched(
        &self,
        keys: &[(Address, H256)],
        measure_io: bool,
    ) -> Result<ethrex_common::utils::backend_read_metrics::BatchReadCounts, DatabaseError> {
        self.cache
            .prefetch_storage_batched_impl::<true>(keys, measure_io)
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
        fn certifies_storage_roots(&self) -> bool {
            true
        }
        fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
            self.account_reads.fetch_add(1, Ordering::Relaxed);
            Ok(AccountState {
                nonce: 1,
                storage_root: root_of(address),
                ..Default::default()
            })
        }
        fn get_account_state_with_root_hint(
            &self,
            address: Address,
        ) -> Result<AccountStateWithHint, DatabaseError> {
            let state = self.get_account_state(address)?;
            Ok((state, Some((state.storage_root, None))))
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
        fn certifies_storage_roots(&self) -> bool {
            true
        }
        fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
            Ok(AccountState {
                nonce: 1,
                storage_root: root_of(address),
                ..Default::default()
            })
        }
        fn get_account_state_with_root_hint(
            &self,
            address: Address,
        ) -> Result<AccountStateWithHint, DatabaseError> {
            let state = self.get_account_state(address)?;
            Ok((state, Some((state.storage_root, None))))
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
        fn certifies_storage_roots(&self) -> bool {
            true
        }
        fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
            *self.flat.account.lock().unwrap() = Some((address, self.held));
            let cache = self.cache.get().and_then(std::sync::Weak::upgrade).unwrap();
            assert!(cache.cached_account_state(address).is_some());
            assert!(cache.has_resident_account(address));
            Ok(self.held.state)
        }
        fn get_account_state_with_root_hint(
            &self,
            address: Address,
        ) -> Result<AccountStateWithHint, DatabaseError> {
            let state = self.get_account_state(address)?;
            Ok((state, Some((state.storage_root, None))))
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

    /// A flat layer that stores fills in its maps and returns a deterministic `hashed_address`,
    /// mirroring `FlatStateCache`.
    #[derive(Default)]
    struct FillingFlat {
        accounts: Mutex<std::collections::HashMap<Address, FlatAccount>>,
        slots: Mutex<std::collections::HashMap<(Address, H256), U256>>,
        active: AtomicBool,
    }

    impl FillingFlat {
        fn new() -> Self {
            Self {
                active: AtomicBool::new(true),
                ..Default::default()
            }
        }
    }

    impl FlatStateLayer for FillingFlat {
        fn synchronized_fills(&self) -> bool {
            true
        }
        fn account(&self, address: Address) -> Option<FlatAccount> {
            if !self.active.load(Ordering::Relaxed) {
                return None;
            }
            self.accounts.lock().unwrap().get(&address).copied()
        }
        fn storage(&self, address: Address, key: H256) -> Option<U256> {
            if !self.active.load(Ordering::Relaxed) {
                return None;
            }
            self.slots.lock().unwrap().get(&(address, key)).copied()
        }
        fn fill_account(&self, address: Address, state: AccountState) {
            let _ = self.fill_account_with_hash(address, state);
        }
        fn fill_account_with_hash(&self, address: Address, state: AccountState) -> Option<H256> {
            let h = H256::from_low_u64_be(address.to_low_u64_be() ^ 0xface);
            if self.active.load(Ordering::Relaxed) {
                self.accounts.lock().unwrap().insert(
                    address,
                    FlatAccount {
                        state,
                        hashed_address: h,
                    },
                );
            }
            Some(h)
        }
        fn fill_storage(&self, address: Address, key: H256, value: U256) {
            if self.active.load(Ordering::Relaxed) {
                self.slots.lock().unwrap().insert((address, key), value);
            }
        }
    }

    /// Via [`DirectFlatView`], flat hits return directly without inserting into the per-block
    /// sharded maps, while a sibling holder of the underlying [`CachingDatabase`] (such as the
    /// mempool prewarmer) keeps copying its own flat hits for [`CachingDatabase::touched_keys_where`].
    /// Backing-store misses stay in the per-block shards with `resident = false` so residency
    /// checks remain exact and survive the flat layer moving epochs.
    #[test]
    fn direct_flat_view_is_consumer_local_and_keeps_residency_exact() {
        let store = Arc::new(CountingStore::default());
        let cache = Arc::new(CachingDatabase::new(store.clone(), false));
        let flat = Arc::new(FillingFlat::new());
        let held1 = flat_account(H256::repeat_byte(0xc1), hashed(1));
        let held3 = flat_account(H256::repeat_byte(0xc3), hashed(3));
        {
            let mut accts = flat.accounts.lock().unwrap();
            accts.insert(address(1), held1);
            accts.insert(address(3), held3);
        }
        flat.slots
            .lock()
            .unwrap()
            .insert((address(1), key(1)), U256::from(77));
        assert!(cache.attach_flat_state(flat.clone()));
        let direct = cache.direct_flat_view();

        // DirectFlatView hits bypass per-block shards completely.
        assert_eq!(direct.get_account_state(address(1)).unwrap(), held1.state);
        assert_eq!(
            direct.get_storage_value(address(1), key(1)).unwrap(),
            U256::from(77)
        );
        assert_eq!(direct.cached_account_state(address(1)), Some(held1.state));
        assert_eq!(
            direct.cached_account_state_with_residency(address(1)),
            Some((held1.state, true))
        );
        assert_eq!(
            direct.cached_storage_value_with_residency(address(1), key(1)),
            Some((U256::from(77), true))
        );
        assert!(direct.has_resident_account(address(1)));
        assert!(direct.has_resident_storage(address(1), key(1)));
        assert_eq!(store.account_reads.load(Ordering::Relaxed), 0);
        let touched = cache.touched_keys_where(&|_| true, &|_| true);
        assert!(touched.accounts.is_empty());
        assert!(touched.slots.is_empty());

        // A sibling CachingDatabase holder (prewarmer) still records its own flat hits.
        assert_eq!(cache.get_account_state(address(3)).unwrap(), held3.state);
        let touched = cache.touched_keys_where(&|_| true, &|_| true);
        assert_eq!(
            touched.accounts,
            vec![(address(3), held3.state.storage_root)]
        );

        // Backing-store misses fill flat AND stay in per-block shards with resident = false.
        let cold_acct = direct.get_account_state(address(2)).unwrap();
        let cold_slot = direct.get_storage_value(address(2), key(2)).unwrap();
        assert_eq!(store.account_reads.load(Ordering::Relaxed), 1);
        assert_eq!(
            direct.cached_account_state_with_residency(address(2)),
            Some((cold_acct, false))
        );
        assert_eq!(
            direct.cached_storage_value_with_residency(address(2), key(2)),
            Some((cold_slot, false))
        );
        assert!(!direct.has_resident_account(address(2)));
        assert!(!direct.has_resident_storage(address(2), key(2)));

        // If the flat layer moves to another epoch (stops answering), backing-store misses are
        // still served from the per-block shards without re-reading the store, while evicted
        // flat hits cleanly fall back to the store.
        flat.active.store(false, Ordering::Relaxed);
        assert_eq!(direct.get_account_state(address(2)).unwrap(), cold_acct);
        assert_eq!(
            direct.get_storage_value(address(2), key(2)).unwrap(),
            cold_slot
        );
        assert_eq!(store.account_reads.load(Ordering::Relaxed), 1);
        assert_eq!(
            direct.get_account_state(address(1)).unwrap().storage_root,
            root_of(address(1))
        );
        assert_eq!(store.account_reads.load(Ordering::Relaxed), 2);
    }

    /// Reading an account first (as execution always does before SLOAD) preserves its
    /// `hashed_address` for subsequent cold storage reads on both `CachingDatabase` and
    /// `DirectFlatView`, as well as when `fill_account_with_hash` computes the hash on a cold
    /// account miss.
    #[test]
    fn hashed_address_is_preserved_after_account_read_in_both_modes() {
        for use_direct in [false, true] {
            let store = Arc::new(CountingStore::default());
            let cache = Arc::new(CachingDatabase::new(store.clone(), false));
            let flat = Arc::new(FillingFlat::new());
            let flat_root = H256::repeat_byte(0xd2);
            flat.accounts
                .lock()
                .unwrap()
                .insert(address(1), flat_account(flat_root, hashed(1)));
            assert!(cache.attach_flat_state(flat.clone()));
            let db: Arc<dyn Database> = if use_direct {
                Arc::new(cache.direct_flat_view())
            } else {
                cache
            };

            // Warm account read followed by cold storage read: hashed_address stays Some(hashed(1)).
            assert_eq!(
                db.get_account_state(address(1)).unwrap().storage_root,
                flat_root
            );
            assert_eq!(
                db.get_storage_value(address(1), key(10)).unwrap(),
                value(key(10), flat_root)
            );

            // Cold account read whose fill_account_with_hash returns Some(hashed_address), then
            // cold slot read after flat stops answering: per-block shard still supplies it.
            db.get_account_state(address(2)).unwrap();
            flat.active.store(false, Ordering::Relaxed);
            db.get_storage_value(address(2), key(20)).unwrap();

            let rooted = store.rooted_slot_reads.lock().unwrap().clone();
            assert_eq!(
                rooted,
                vec![
                    (address(1), key(10), flat_root, Some(hashed(1))),
                    (
                        address(2),
                        key(20),
                        root_of(address(2)),
                        Some(H256::from_low_u64_be(2 ^ 0xface)),
                    ),
                ]
            );
        }
    }

    /// A flat layer that pauses on a barrier right after inserting a fill, letting a second
    /// thread probe residency while the fill call is still in flight.
    struct BarrierFillingFlat {
        inner: FillingFlat,
        account_barrier: Option<Arc<std::sync::Barrier>>,
        slot_barrier: Option<Arc<std::sync::Barrier>>,
    }

    impl FlatStateLayer for BarrierFillingFlat {
        fn synchronized_fills(&self) -> bool {
            true
        }
        fn account(&self, address: Address) -> Option<FlatAccount> {
            self.inner.account(address)
        }
        fn storage(&self, address: Address, key: H256) -> Option<U256> {
            self.inner.storage(address, key)
        }
        fn fill_account(&self, address: Address, state: AccountState) {
            let _ = self.fill_account_with_hash(address, state);
        }
        fn fill_account_with_hash(&self, address: Address, state: AccountState) -> Option<H256> {
            let h = self.inner.fill_account_with_hash(address, state);
            if let Some(b) = &self.account_barrier {
                b.wait();
                b.wait();
            }
            h
        }
        fn fill_storage(&self, address: Address, key: H256, value: U256) {
            self.inner.fill_storage(address, key, value);
            if let Some(b) = &self.slot_barrier {
                b.wait();
                b.wait();
            }
        }
    }

    /// Both point reads and batched prefetches publish `resident: false` in the per-block shard
    /// BEFORE offering the value to the flat layer, so a concurrent discovery lookup during the
    /// flat fill never misclassifies a cold read as resident.
    #[test]
    fn cold_fills_publish_non_resident_provenance_before_flat_fill() {
        // Point reads (account & storage) on DirectFlatView and CachingDatabase.
        for use_direct in [false, true] {
            let acct_barrier = Arc::new(std::sync::Barrier::new(2));
            let slot_barrier = Arc::new(std::sync::Barrier::new(2));
            let flat = Arc::new(BarrierFillingFlat {
                inner: FillingFlat::new(),
                account_barrier: Some(Arc::clone(&acct_barrier)),
                slot_barrier: Some(Arc::clone(&slot_barrier)),
            });
            let store = Arc::new(CountingStore::default());
            let cache = Arc::new(CachingDatabase::new(store, false));
            assert!(cache.attach_flat_state(flat));
            let db: Arc<dyn Database> = if use_direct {
                Arc::new(cache.direct_flat_view())
            } else {
                cache
            };

            let db_bg = Arc::clone(&db);
            let reader = std::thread::spawn(move || {
                db_bg.get_account_state(address(1)).unwrap();
                db_bg.get_storage_value(address(1), key(1)).unwrap();
            });

            // Inside fill_account: flat already has address(1), per-block shard must already say
            // resident = false.
            acct_barrier.wait();
            let (state, resident) = db.cached_account_state_with_residency(address(1)).unwrap();
            assert_eq!(state.storage_root, root_of(address(1)));
            assert!(!resident, "cold account fill misclassified as resident");
            assert!(!db.has_resident_account(address(1)));
            acct_barrier.wait();

            // Inside fill_storage: flat already has (address(1), key(1)), per-block shard must
            // already say resident = false.
            slot_barrier.wait();
            let (val, resident) = db
                .cached_storage_value_with_residency(address(1), key(1))
                .unwrap();
            assert_eq!(val, value(key(1), root_of(address(1))));
            assert!(!resident, "cold slot fill misclassified as resident");
            assert!(!db.has_resident_storage(address(1), key(1)));
            slot_barrier.wait();

            reader.join().unwrap();
        }

        // Batched prefetches (`prefetch_accounts_batched` & `prefetch_storage_batched`).
        let acct_barrier = Arc::new(std::sync::Barrier::new(2));
        let slot_barrier = Arc::new(std::sync::Barrier::new(2));
        let flat = Arc::new(BarrierFillingFlat {
            inner: FillingFlat::new(),
            account_barrier: Some(Arc::clone(&acct_barrier)),
            slot_barrier: Some(Arc::clone(&slot_barrier)),
        });
        let store = Arc::new(CountingStore::default());
        let cache = Arc::new(CachingDatabase::new(store, false));
        assert!(cache.attach_flat_state(flat));
        let direct = Arc::new(cache.direct_flat_view());

        let direct_bg = Arc::clone(&direct);
        let prefetcher = std::thread::spawn(move || {
            direct_bg
                .prefetch_accounts_batched(&[address(7)], false)
                .unwrap();
            direct_bg
                .prefetch_storage_batched(&[(address(7), key(9))], false)
                .unwrap();
        });

        acct_barrier.wait();
        assert_eq!(
            direct.cached_account_state_with_residency(address(7)),
            Some((
                AccountState {
                    nonce: 1,
                    storage_root: root_of(address(7)),
                    ..Default::default()
                },
                false
            ))
        );
        acct_barrier.wait();

        slot_barrier.wait();
        assert_eq!(
            direct.cached_storage_value_with_residency(address(7), key(9)),
            Some((value(key(9), root_of(address(7))), false))
        );
        slot_barrier.wait();

        prefetcher.join().unwrap();
    }

    /// Single-lookup residency queries (`cached_account_state_with_residency`) return value and
    /// `resident = true` atomically even if the flat layer evicts the entry immediately after
    /// answering it (a second lookup would miss).
    #[test]
    fn residency_lookup_survives_flat_eviction_after_hit() {
        let store = Arc::new(CountingStore::default());
        let cache = Arc::new(CachingDatabase::new(store, false));
        let flat = Arc::new(OneShotFlat::default());
        let held = flat_account(H256::repeat_byte(0xc1), hashed(1));
        flat.accounts.lock().unwrap().insert(address(1), held);
        assert!(cache.attach_flat_state(flat));

        let direct = cache.direct_flat_view();
        assert_eq!(
            direct.cached_account_state_with_residency(address(1)),
            Some((held.state, true))
        );
        // OneShotFlat evicted it on that first read; a separate follow-up lookup misses.
        assert_eq!(direct.cached_account_state_with_residency(address(1)), None);
    }

    /// Even if a residency reader misses the per-block shard (or queries flat) and pauses while
    /// a concurrent cold fill publishes `resident: false` and fills the flat layer, resolving
    /// against the shard keeps `resident = false` in both copying and direct modes.
    #[test]
    fn residency_reader_paused_after_shard_miss_never_misclassifies_cold_fill() {
        struct HookGuard;
        impl Drop for HookGuard {
            fn drop(&mut self) {
                AFTER_RESIDENCY_SHARD_MISS.with(|slot| *slot.borrow_mut() = None);
            }
        }

        for use_direct in [false, true] {
            let store = Arc::new(CountingStore::default());
            let cache = Arc::new(CachingDatabase::new(store, false));
            let flat = Arc::new(FillingFlat::new());
            assert!(cache.attach_flat_state(flat));
            let db: Arc<dyn Database> = if use_direct {
                Arc::new(cache.direct_flat_view())
            } else {
                cache
            };

            // Account race: reader pauses after shard miss (copying mode) or flat check (direct
            // mode), writer runs a full cold get_account_state (publishing resident=false and
            // filling flat), then reader resumes and must observe resident=false.
            let enter = Arc::new(std::sync::Barrier::new(2));
            let resume = Arc::new(std::sync::Barrier::new(2));
            let enter_bg = Arc::clone(&enter);
            let resume_bg = Arc::clone(&resume);
            let db_reader = Arc::clone(&db);
            let reader = std::thread::spawn(move || {
                let _guard = HookGuard;
                AFTER_RESIDENCY_SHARD_MISS.with(|slot| {
                    *slot.borrow_mut() = Some(Box::new(move || {
                        enter_bg.wait();
                        resume_bg.wait();
                    }));
                });
                db_reader.cached_account_state_with_residency(address(9))
            });

            enter.wait();
            let cold_acct = db.get_account_state(address(9)).unwrap();
            resume.wait();
            assert_eq!(
                reader.join().unwrap(),
                Some((cold_acct, false)),
                "account cold fill misclassified as resident (use_direct={use_direct})"
            );

            // Storage race: identical interleaving for a cold slot fill.
            let enter = Arc::new(std::sync::Barrier::new(2));
            let resume = Arc::new(std::sync::Barrier::new(2));
            let enter_bg = Arc::clone(&enter);
            let resume_bg = Arc::clone(&resume);
            let db_reader = Arc::clone(&db);
            let reader = std::thread::spawn(move || {
                let _guard = HookGuard;
                AFTER_RESIDENCY_SHARD_MISS.with(|slot| {
                    *slot.borrow_mut() = Some(Box::new(move || {
                        enter_bg.wait();
                        resume_bg.wait();
                    }));
                });
                db_reader.cached_storage_value_with_residency(address(9), key(4))
            });

            enter.wait();
            let cold_slot = db.get_storage_value(address(9), key(4)).unwrap();
            resume.wait();
            assert_eq!(
                reader.join().unwrap(),
                Some((cold_slot, false)),
                "storage cold fill misclassified as resident (use_direct={use_direct})"
            );
        }
    }

    /// When a direct flat account hit is evicted from the flat layer before the first cold
    /// storage read for that account, `GeneralizedDatabase` carries the `(storage_root,
    /// hashed_address)` hint into `get_storage_value_with_root` so the backing store skips
    /// both re-fetching the account and re-hashing the address.
    #[test]
    fn direct_flat_eviction_between_account_and_slot_preserves_root_and_hash() {
        let store = Arc::new(CountingStore::default());
        let cache = Arc::new(CachingDatabase::new(store.clone(), false));
        let flat = Arc::new(OneShotFlat::default());
        let flat_root = H256::repeat_byte(0xe5);
        flat.accounts
            .lock()
            .unwrap()
            .insert(address(1), flat_account(flat_root, hashed(1)));
        assert!(cache.attach_flat_state(flat));

        let direct: Arc<dyn Database> = Arc::new(cache.direct_flat_view());
        let mut gen_db = super::gen_db::GeneralizedDatabase::new(direct);

        // Account read consumes the one-shot flat entry (simulating eviction right after).
        gen_db.get_account(address(1)).unwrap();
        assert!(cache.cached_account_state(address(1)).is_none());

        // Subsequent cold slot read still passes (flat_root, Some(hashed(1))) to the backing store.
        let slot_val = gen_db.storage_value(address(1), key(5)).unwrap();
        assert_eq!(slot_val, value(key(5), flat_root));
        assert_eq!(store.account_reads.load(Ordering::Relaxed), 0);
        assert_eq!(store.plain_slot_reads.load(Ordering::Relaxed), 0);
        assert_eq!(
            *store.rooted_slot_reads.lock().unwrap(),
            vec![(address(1), key(5), flat_root, Some(hashed(1)))]
        );
    }

    /// Direct-mode residency queries on genuine flat hits complete without acquiring the
    /// per-block shard lock (even when a writer holds that shard's write lock).
    #[test]
    fn direct_residency_flat_hits_take_no_per_block_shard_lock() {
        let store = Arc::new(CountingStore::default());
        let cache = Arc::new(CachingDatabase::new(store, false));
        let flat = Arc::new(FillingFlat::new());
        let held = flat_account(H256::repeat_byte(0xc1), hashed(1));
        flat.accounts.lock().unwrap().insert(address(1), held);
        flat.slots
            .lock()
            .unwrap()
            .insert((address(1), key(1)), U256::from(42));
        assert!(cache.attach_flat_state(flat));
        let direct = cache.direct_flat_view();

        // Hold both shard write locks on this thread: any attempt to lock either shard would
        // deadlock immediately.
        let _acct_guard = cache.accounts[account_shard_idx(&address(1))]
            .write()
            .unwrap();
        let _slot_guard = cache.storage[storage_shard_idx(&address(1), &key(1))]
            .write()
            .unwrap();

        assert_eq!(
            direct.cached_account_state_with_residency(address(1)),
            Some((held.state, true))
        );
        assert_eq!(
            direct.cached_storage_value_with_residency(address(1), key(1)),
            Some((U256::from(42), true))
        );
    }

    /// In copying mode, if the flat layer evicts or moves epochs while a concurrent cold fill
    /// publishes the key into the per-block shard after the reader's initial shard miss, the
    /// paired residency lookup re-checks the shard and returns `Some((val, false))` rather than
    /// returning `None`.
    #[test]
    fn copying_residency_lookup_rechecks_shard_after_flat_miss() {
        struct HookGuard;
        impl Drop for HookGuard {
            fn drop(&mut self) {
                AFTER_RESIDENCY_SHARD_MISS.with(|slot| *slot.borrow_mut() = None);
            }
        }

        let store = Arc::new(CountingStore::default());
        let cache = Arc::new(CachingDatabase::new(store, false));
        let flat = Arc::new(FillingFlat::new());
        assert!(cache.attach_flat_state(flat.clone()));

        let enter = Arc::new(std::sync::Barrier::new(2));
        let resume = Arc::new(std::sync::Barrier::new(2));
        let enter_bg = Arc::clone(&enter);
        let resume_bg = Arc::clone(&resume);
        let cache_reader = Arc::clone(&cache);
        let reader = std::thread::spawn(move || {
            let _guard = HookGuard;
            AFTER_RESIDENCY_SHARD_MISS.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    enter_bg.wait();
                    resume_bg.wait();
                }));
            });
            cache_reader.cached_account_state_with_residency(address(12))
        });

        enter.wait();
        let cold_acct = cache.get_account_state(address(12)).unwrap();
        // Flat layer moves epoch before reader probes flat; key is still in per-block shard.
        flat.active.store(false, Ordering::Relaxed);
        resume.wait();
        assert_eq!(reader.join().unwrap(), Some((cold_acct, false)));

        // Same check for storage.
        flat.active.store(true, Ordering::Relaxed);
        let enter = Arc::new(std::sync::Barrier::new(2));
        let resume = Arc::new(std::sync::Barrier::new(2));
        let enter_bg = Arc::clone(&enter);
        let resume_bg = Arc::clone(&resume);
        let cache_reader = Arc::clone(&cache);
        let reader = std::thread::spawn(move || {
            let _guard = HookGuard;
            AFTER_RESIDENCY_SHARD_MISS.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    enter_bg.wait();
                    resume_bg.wait();
                }));
            });
            cache_reader.cached_storage_value_with_residency(address(12), key(3))
        });

        enter.wait();
        let cold_slot = cache.get_storage_value(address(12), key(3)).unwrap();
        flat.active.store(false, Ordering::Relaxed);
        resume.wait();
        assert_eq!(reader.join().unwrap(), Some((cold_slot, false)));
    }

    /// Replacing `GeneralizedDatabase::store` with a different snapshot (both after
    /// `get_state_transitions()` and directly) never reuses a stale `StorageRootHint` from the
    /// previous store.
    #[test]
    fn storage_root_hints_never_survive_store_replacement() {
        let store_a = Arc::new(CountingStore::default());
        let cache_a = Arc::new(CachingDatabase::new(store_a, false));
        let flat_a = Arc::new(FillingFlat::new());
        // Snapshot A says address(1) has an empty storage root.
        let empty_root = *ethrex_common::constants::EMPTY_TRIE_HASH;
        flat_a
            .accounts
            .lock()
            .unwrap()
            .insert(address(1), flat_account(empty_root, hashed(1)));
        assert!(cache_a.attach_flat_state(flat_a));
        let direct_a: Arc<dyn Database> = Arc::new(cache_a.direct_flat_view());

        // Snapshot B is a CountingStore serving a non-empty root `root_of(address(1))`.
        let store_b = Arc::new(CountingStore::default());

        // Case 1: `get_state_transitions()` clears account caches and hints, then store is swapped.
        let mut gen_db = super::gen_db::GeneralizedDatabase::new(Arc::clone(&direct_a));
        gen_db.get_account(address(1)).unwrap();
        let _ = gen_db.get_state_transitions().unwrap();
        gen_db.store = store_b.clone();
        gen_db.get_account(address(1)).unwrap();
        let val_b = gen_db.storage_value(address(1), key(5)).unwrap();
        assert_eq!(val_b, value(key(5), root_of(address(1))));
        assert_eq!(
            *store_b.rooted_slot_reads.lock().unwrap(),
            vec![(address(1), key(5), root_of(address(1)), None)]
        );
        assert_eq!(store_b.plain_slot_reads.load(Ordering::Relaxed), 0);

        // Case 2: Store is swapped directly without calling `get_state_transitions()`.
        let store_b2 = Arc::new(CountingStore::default());
        let mut gen_db2 = super::gen_db::GeneralizedDatabase::new(direct_a);
        gen_db2.get_account(address(1)).unwrap();
        gen_db2.store = store_b2.clone();
        let val_b2 = gen_db2.storage_value(address(1), key(6)).unwrap();
        assert_eq!(val_b2, value(key(6), root_of(address(1))));
        assert!(store_b2.rooted_slot_reads.lock().unwrap().is_empty());
        assert_eq!(store_b2.plain_slot_reads.load(Ordering::Relaxed), 1);
    }

    /// A [`CachingDatabase`] layered above a database that returns synthetic storage roots
    /// (signalled by `None` from [`Database::get_account_state_with_root_hint`], such as
    /// `OverlayDb`) must preserve the `None` hint and fall back to plain storage reads rather
    /// than forwarding the sentinel root into [`Database::get_storage_value_with_root`].
    #[test]
    fn cache_above_synthetic_overlay_never_fabricates_storage_root_hint() {
        struct SyntheticOverlayDb {
            synthetic: bool,
            sentinel_root: H256,
            real_root: H256,
            plain_slot_reads: AtomicU64,
            rooted_slot_reads: AtomicU64,
        }
        impl Database for SyntheticOverlayDb {
            fn has_synthetic_accounts(&self) -> bool {
                self.synthetic
            }
            fn get_account_state(&self, _: Address) -> Result<AccountState, DatabaseError> {
                Ok(AccountState {
                    nonce: 2,
                    storage_root: self.sentinel_root,
                    ..Default::default()
                })
            }
            // Inherits default `get_account_state_with_root_hint` returning `None`.
            fn get_storage_value(&self, _: Address, key: H256) -> Result<U256, DatabaseError> {
                self.plain_slot_reads.fetch_add(1, Ordering::Relaxed);
                Ok(value(key, self.real_root))
            }
            fn get_storage_value_with_root(
                &self,
                _: Address,
                _: H256,
                storage_root: H256,
                _: Option<H256>,
            ) -> Result<U256, DatabaseError> {
                self.rooted_slot_reads.fetch_add(1, Ordering::Relaxed);
                assert_ne!(
                    storage_root, self.sentinel_root,
                    "synthetic sentinel storage_root must never reach rooted storage lookup"
                );
                Err(DatabaseError::Custom(
                    "unexpected rooted lookup".to_string(),
                ))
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

        let sentinel = H256::repeat_byte(1);
        let real = H256::repeat_byte(0x7a);
        // Test both `has_synthetic_accounts = true` (like `OverlayDb`) and
        // `has_synthetic_accounts = false` (legacy uncertified backend): `attach_flat_state`
        // refuses attachment so a shared base-state flat layer can neither shadow synthetic/override
        // values nor be polluted by uncertified roots.
        for synthetic in [true, false] {
            let overlay = Arc::new(SyntheticOverlayDb {
                synthetic,
                sentinel_root: sentinel,
                real_root: real,
                plain_slot_reads: AtomicU64::new(0),
                rooted_slot_reads: AtomicU64::new(0),
            });
            let cache = Arc::new(CachingDatabase::new(overlay.clone(), false));
            let flat = Arc::new(FillingFlat::new());
            assert!(!cache.attach_flat_state(flat.clone()));
            let direct = Arc::new(cache.direct_flat_view());

            let (state, hint) = cache.get_account_state_with_root_hint(address(1)).unwrap();
            assert_eq!(state.storage_root, sentinel);
            assert!(hint.is_none());
            assert!(flat.account(address(1)).is_none());
            let (direct_state, direct_hint) =
                direct.get_account_state_with_root_hint(address(1)).unwrap();
            assert_eq!(direct_state.storage_root, sentinel);
            assert!(direct_hint.is_none());
            assert_eq!(
                direct.get_storage_value(address(1), key(5)).unwrap(),
                value(key(5), real)
            );
            assert!(flat.storage(address(1), key(5)).is_none());
            // Batch-read path through CachingDatabase and DirectFlatView.
            let batch = cache
                .get_account_states_batch_with_root_hints(&[address(2)])
                .unwrap();
            assert_eq!(batch[0].0.storage_root, sentinel);
            assert!(batch[0].1.is_none());
            assert!(flat.account(address(2)).is_none());
            assert_eq!(
                direct.get_storage_value(address(2), key(6)).unwrap(),
                value(key(6), real)
            );
            // GeneralizedDatabase over DirectFlatView(CachingDatabase(db)).
            let mut gen_db = super::gen_db::GeneralizedDatabase::new(direct);
            gen_db.get_account(address(3)).unwrap();
            assert!(flat.account(address(3)).is_none());
            assert_eq!(
                gen_db.storage_value(address(3), key(7)).unwrap(),
                value(key(7), real)
            );

            // A subsequent CERTIFIED reader sharing the exact same `flat` layer never sees any
            // sentinel root from the uncertified producer and reads its real certified root.
            let certified_after = Arc::new(CountingStore::default());
            let cache_cert = Arc::new(CachingDatabase::new(certified_after, false));
            assert!(cache_cert.attach_flat_state(flat.clone()));
            let direct_cert = Arc::new(cache_cert.direct_flat_view());
            let (cs, ch) = direct_cert
                .get_account_state_with_root_hint(address(1))
                .unwrap();
            assert_eq!(cs.storage_root, root_of(address(1)));
            assert_eq!(ch.map(|(r, _)| r), Some(root_of(address(1))));

            // Even after `flat` holds a populated account for `address(1)`, an uncertified or
            // synthetic reader refuses attachment so the flat entry neither shadows `overlay`'s
            // own account state nor fabricates a root hint.
            let cache2 = Arc::new(CachingDatabase::new(overlay.clone(), false));
            assert!(!cache2.attach_flat_state(flat));
            let direct2 = Arc::new(cache2.direct_flat_view());
            let (s2, h2) = direct2
                .get_account_state_with_root_hint(address(1))
                .unwrap();
            assert_eq!(s2.storage_root, sentinel);
            assert!(h2.is_none());
            assert_eq!(
                direct2.get_storage_value(address(1), key(8)).unwrap(),
                value(key(8), real)
            );
            let (counted, _) = direct2
                .get_account_states_batch_counted_with_root_hints(&[address(1), address(4)])
                .unwrap();
            assert_eq!(counted[0].0.storage_root, sentinel);
            assert!(counted[0].1.is_none());
            assert_eq!(counted[1].0.storage_root, sentinel);
            assert!(counted[1].1.is_none());

            assert_eq!(overlay.rooted_slot_reads.load(Ordering::Relaxed), 0);
            assert_eq!(overlay.plain_slot_reads.load(Ordering::Relaxed), 4);
        }

        // Certified nested caches preserve root hints across counted batch calls too.
        let certified_store = Arc::new(CountingStore::default());
        let outer_cache = Arc::new(CachingDatabase::new(certified_store, false));
        let nested_direct = Arc::new(outer_cache.direct_flat_view());
        let (counted_certified, _) = nested_direct
            .get_account_states_batch_counted_with_root_hints(&[address(10)])
            .unwrap();
        assert_eq!(counted_certified[0].1, Some((root_of(address(10)), None)));
    }

    #[test]
    fn unsynchronized_flat_layer_still_checks_block_shard_for_residency() {
        // Custom FlatStateLayer that does NOT opt into `synchronized_fills()` (returns default
        // `false`). Even when `ColdKeyFilter` does NOT contain the key (simulating a cross-core
        // unsynchronized fill where the flat entry became visible before the filter bits),
        // `DirectFlatView` must consult the per-block shard when `synchronized_fills() == false`
        // rather than taking the filter-only shortcut.
        struct UnsynchronizedFlat {
            accounts: Mutex<std::collections::HashMap<Address, AccountState>>,
            slots: Mutex<std::collections::HashMap<(Address, H256), U256>>,
        }

        impl FlatStateLayer for UnsynchronizedFlat {
            fn account(&self, address: Address) -> Option<FlatAccount> {
                self.accounts
                    .lock()
                    .unwrap()
                    .get(&address)
                    .copied()
                    .map(|state| FlatAccount {
                        state,
                        hashed_address: H256::zero(),
                    })
            }
            fn storage(&self, address: Address, key: H256) -> Option<U256> {
                self.slots.lock().unwrap().get(&(address, key)).copied()
            }
            fn fill_account(&self, address: Address, state: AccountState) {
                self.accounts.lock().unwrap().insert(address, state);
            }
            fn fill_storage(&self, address: Address, key: H256, value: U256) {
                self.slots.lock().unwrap().insert((address, key), value);
            }
        }

        let store = Arc::new(CountingStore::default());
        let cache = Arc::new(CachingDatabase::new(store, false));
        let flat = Arc::new(UnsynchronizedFlat {
            accounts: Mutex::new(std::collections::HashMap::new()),
            slots: Mutex::new(std::collections::HashMap::new()),
        });
        assert!(!flat.synchronized_fills());
        assert!(cache.attach_flat_state(flat.clone()));
        let direct = cache.direct_flat_view();

        // Pre-populate address(1)/key(1) only in `flat` -> resident = true.
        let pre_state = AccountState {
            nonce: 1,
            storage_root: root_of(address(1)),
            ..Default::default()
        };
        let pre_val = value(key(1), root_of(address(1)));
        flat.fill_account(address(1), pre_state);
        flat.fill_storage(address(1), key(1), pre_val);
        assert_eq!(
            direct.cached_account_state_with_residency(address(1)),
            Some((pre_state, true))
        );
        assert_eq!(
            direct.cached_storage_value_with_residency(address(1), key(1)),
            Some((pre_val, true))
        );

        // Place a cold (`resident: false`) entry directly into the per-block shard AND into `flat`
        // WITHOUT inserting into `cold_accounts` / `cold_storage`. A filter-only fast path would
        // miss the filter and wrongly return `resident = true`; because `flat.synchronized_fills()`
        // is `false`, `DirectFlatView` must consult the per-block shard and return `false`.
        let cold_state = AccountState {
            nonce: 9,
            storage_root: root_of(address(2)),
            ..Default::default()
        };
        let cold_val = value(key(2), root_of(address(2)));
        flat.fill_account(address(2), cold_state);
        flat.fill_storage(address(2), key(2), cold_val);
        cache
            .write_account_shard(&address(2))
            .unwrap()
            .insert(address(2), AccountCacheEntry::from_below(cold_state, None));
        cache
            .write_storage_shard(&address(2), &key(2))
            .unwrap()
            .insert((address(2), key(2)), CacheEntry::from_below(cold_val));
        assert!(
            !cache
                .cold_accounts
                .may_contain(account_key_hash(&address(2)))
        );
        assert!(
            !cache
                .cold_storage
                .may_contain(storage_key_hash(&address(2), &key(2)))
        );
        assert_eq!(
            direct.cached_account_state_with_residency(address(2)),
            Some((cold_state, false))
        );
        assert_eq!(
            direct.cached_storage_value_with_residency(address(2), key(2)),
            Some((cold_val, false))
        );
    }

    #[test]
    fn batch_length_mismatch_errors_without_mutating_caches() {
        struct BadBatchStore {
            delta: isize,
        }

        impl Database for BadBatchStore {
            fn certifies_storage_roots(&self) -> bool {
                true
            }
            fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
                Ok(AccountState {
                    nonce: 1,
                    storage_root: root_of(address),
                    ..Default::default()
                })
            }
            fn get_account_states_batch(
                &self,
                addresses: &[Address],
            ) -> Result<Vec<AccountState>, DatabaseError> {
                let target_len = addresses.len().checked_add_signed(self.delta).unwrap();
                Ok((0..target_len)
                    .map(|i| {
                        let id = u64::try_from(i).unwrap() + 1;
                        AccountState {
                            nonce: id,
                            storage_root: root_of(address(id)),
                            ..Default::default()
                        }
                    })
                    .collect())
            }
            fn get_storage_value(
                &self,
                address: Address,
                key: H256,
            ) -> Result<U256, DatabaseError> {
                Ok(value(key, root_of(address)))
            }
            fn get_storage_values_batch(
                &self,
                keys: &[(Address, H256)],
            ) -> Result<Vec<U256>, DatabaseError> {
                let target_len = keys.len().checked_add_signed(self.delta).unwrap();
                Ok((0..target_len).map(|i| U256::from(i + 1)).collect())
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
            fn get_account_codes_batch(
                &self,
                code_hashes: &[H256],
            ) -> Result<Vec<Option<Code>>, DatabaseError> {
                let target_len = code_hashes.len().checked_add_signed(self.delta).unwrap();
                Ok((0..target_len).map(|_| Some(Code::default())).collect())
            }
            fn get_code_metadata(&self, _: H256) -> Result<CodeMetadata, DatabaseError> {
                Ok(CodeMetadata { length: 0 })
            }
        }

        for delta in [-1isize, 1isize] {
            let store = Arc::new(BadBatchStore { delta });
            let cache = Arc::new(CachingDatabase::new(store, false));
            let flat = Arc::new(FillingFlat::new());
            // Pre-populate address(0) / (address(0), key(0)) in `flat` so batches exercise a mix
            // of flat hits and backend misses: a malformed backend reply must NOT copy flat hits
            // into the copying cache's per-block shards either.
            let flat_state = AccountState {
                nonce: 42,
                storage_root: root_of(address(99)),
                ..Default::default()
            };
            let flat_val = U256::from(0xbeef);
            flat.fill_account(address(99), flat_state);
            flat.fill_storage(address(99), key(99), flat_val);
            assert!(cache.attach_flat_state(flat.clone()));
            let direct = cache.direct_flat_view();

            // Counted and uncounted account batch mismatches must error without mutating shards or flat.
            assert!(
                direct
                    .get_account_states_batch_counted_with_root_hints(&[
                        address(99),
                        address(1),
                        address(2)
                    ])
                    .is_err()
            );
            assert!(
                cache
                    .get_account_states_batch_counted_with_root_hints(&[
                        address(99),
                        address(1),
                        address(2)
                    ])
                    .is_err()
            );
            assert!(
                cache
                    .prefetch_accounts_batched(&[address(99), address(1), address(2)], false)
                    .is_err()
            );
            assert!(
                cache
                    .read_account_shard(&address(99))
                    .unwrap()
                    .get(&address(99))
                    .is_none()
            );
            assert!(cache.cached_account_state(address(1)).is_none());
            assert!(cache.cached_account_state(address(2)).is_none());
            assert!(flat.account(address(1)).is_none());
            assert!(flat.account(address(2)).is_none());

            // Storage batch mismatches must error without mutating shards or flat.
            assert!(
                cache
                    .get_storage_values_batch_counted(&[
                        (address(99), key(99)),
                        (address(1), key(1)),
                        (address(2), key(2)),
                    ])
                    .is_err()
            );
            assert!(
                cache
                    .prefetch_storage_batched(
                        &[
                            (address(99), key(99)),
                            (address(1), key(1)),
                            (address(2), key(2)),
                        ],
                        false
                    )
                    .is_err()
            );
            assert!(
                direct
                    .prefetch_storage_batched(&[(address(1), key(1)), (address(2), key(2))], true)
                    .is_err()
            );
            assert!(
                cache
                    .read_storage_shard(&address(99), &key(99))
                    .unwrap()
                    .get(&(address(99), key(99)))
                    .is_none()
            );
            assert!(cache.cached_storage_value(address(1), key(1)).is_none());
            assert!(flat.storage(address(1), key(1)).is_none());

            // All-cache-hit counted storage batch reports ZERO backing-store reads.
            let (vals, counts) = direct
                .get_storage_values_batch_counted(&[(address(99), key(99))])
                .unwrap();
            assert_eq!(vals, vec![flat_val]);
            assert_eq!(
                counts,
                ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO
            );
            let (vals, counts) = cache
                .get_storage_values_batch_counted(&[(address(99), key(99))])
                .unwrap();
            assert_eq!(vals, vec![flat_val]);
            assert_eq!(
                counts,
                ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO
            );

            // Direct code-batch mismatches must error without mutating the code cache.
            let h1 = H256::repeat_byte(0x11);
            let h2 = H256::repeat_byte(0x22);
            assert!(cache.get_account_codes_batch(&[h1, h2]).is_err());
            assert!(direct.get_account_codes_batch_counted(&[h1, h2]).is_err());
            assert!(cache.cached_account_code(h1).is_none());
            assert!(cache.cached_account_code(h2).is_none());
            // All-cache-hit counted code batch (EMPTY_KECCAK_HASH) reports ZERO reads.
            let (codes, code_counts) = direct
                .get_account_codes_batch_counted(&[*EMPTY_KECCAK_HASH])
                .unwrap();
            assert_eq!(codes.len(), 1);
            assert!(codes[0].is_some());
            assert_eq!(
                code_counts,
                ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO
            );
        }
    }
}
