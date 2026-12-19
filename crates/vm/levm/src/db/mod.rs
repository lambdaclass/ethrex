use crate::{errors::DatabaseError, precompiles::PrecompileCache};
use ethrex_common::seeded_hash::{SeededHashMap, SeededHashSet};
use ethrex_common::{
    Address, Bytes, H256, U256,
    constants::EMPTY_KECCAK_HASH,
    types::{
        AccountState, AccountUpdate, ChainConfig, Code, CodeMetadata, CompactAccountUpdateBatch,
    },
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
    fn from_flat(account: FlatAccount) -> Self {
        Self {
            state: account.state,
            root_hint: Some((account.state.storage_root, Some(account.hashed_address))),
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

/// Provenance of parent-block state reads served by a [`Database`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateRootProvenance {
    /// Every read is served from a snapshot pinned at `H256` (immune to concurrent FCU
    /// trie-layer disk commits while rejecting mismatched or reorged roots).
    Pinned(H256),
    /// Reads target `H256` through an unpinned live store; trustworthy only while no
    /// trie-layer disk commit overlapped (`TrieReadContext::live_reads_consistent_since`).
    Live(H256),
    /// Unknown, synthetic, overlaid, or mismatched-flat-layer source: never trusted as a
    /// canonical parent-state hint for merkleization.
    Unverified,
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
    /// State root certified for this flat-state view, when known. Default: `None` (unverified).
    fn state_root(&self) -> Option<H256> {
        None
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

/// Maximum deployed bytecode size across supported L1 forks (Amsterdam / EIP-7954: 64 KiB).
/// Used as the conservative uncached pre-load upper bound when metadata is not resident in memory.
const MAX_DEPLOYED_CODE_SIZE_BYTES: u64 = 65_536;

/// Conservative upper bound on `Code::size()` for a bytecode of logical length `logical_len`.
///
/// Accounts for:
/// - `33` bytes of `BYTECODE_PADDING` appended by `Code::from_parts_unchecked`,
/// - `ceil((logical_len + 33) / 8)` bytes for the jumpdest bitmap,
/// - `size_of::<H256>() + size_of::<Bytes>() + size_of::<Arc<[u8]>>()` struct overhead.
#[inline]
pub(crate) fn estimate_resident_code_size(logical_len: u64) -> u64 {
    const BYTECODE_PADDING_BYTES: u64 = 33;
    let padded = logical_len.saturating_add(BYTECODE_PADDING_BYTES);
    let header = u64::try_from(
        std::mem::size_of::<H256>()
            .saturating_add(std::mem::size_of::<Bytes>())
            .saturating_add(std::mem::size_of::<Arc<[u8]>>()),
    )
    .unwrap_or(128);
    padded
        .saturating_add(padded.div_ceil(8))
        .saturating_add(header)
}

pub trait Database: Send + Sync {
    /// Whether this layer may return synthetic (non-backing) [`AccountState`] values — such as
    /// intra-block overlay accounts with sentinel `storage_root`s — that must never be filled
    /// into an attached cross-block [`FlatStateLayer`]. Default: `false`.
    fn has_synthetic_accounts(&self) -> bool {
        false
    }
    fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError>;
    /// Whether the account is in the state at all. Only blocks from before the Merge
    /// ask: until EIP-161 cleared them, accounts could exist with no code, nonce or
    /// balance, which `get_account_state` cannot tell apart from absent ones. The
    /// default treats a default state as absent, which holds after the Merge (EIP-7523);
    /// layers over a store that keeps empty accounts must answer from it.
    fn account_exists(&self, address: Address) -> Result<bool, DatabaseError> {
        Ok(self.get_account_state(address)? != AccountState::default())
    }
    /// The account's state, or `None` when it is not in the state at all: what
    /// [`Self::get_account_state`] and [`Self::account_exists`] answer together. A layer
    /// whose backing store already tells an absent account from an empty one answers in one
    /// read instead of two.
    fn get_account_state_opt(
        &self,
        address: Address,
    ) -> Result<Option<AccountState>, DatabaseError> {
        let state = self.get_account_state(address)?;
        if state != AccountState::default() || self.account_exists(address)? {
            Ok(Some(state))
        } else {
            Ok(None)
        }
    }
    /// Like [`Self::get_account_state`], also returning an optional [`StorageRootHint`]
    /// valid at this layer's backing state so callers can pass it to
    /// [`Self::get_storage_value_with_root`] even if an intermediate flat cache evicts the account.
    ///
    /// Default: returns `None` for the hint so overlay/override layers never supply a synthetic
    /// storage root to the backing store.
    fn get_account_state_with_root_hint(
        &self,
        address: Address,
    ) -> Result<(AccountState, Option<StorageRootHint>), DatabaseError> {
        Ok((self.get_account_state(address)?, None))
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
    /// Reads a storage slot on behalf of an `SLOAD` instruction at `(code_hash, pc)` in
    /// `address`'s storage context. Default: delegates to [`Self::get_storage_value`], ignoring
    /// the instruction site (zero overhead for normal storage backends).
    #[inline(always)]
    fn get_storage_value_at_site(
        &self,
        address: Address,
        key: H256,
        _code_hash: H256,
        _pc: usize,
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
    /// Provenance of parent-block state reads served by this database layer.
    fn state_root_provenance(&self) -> StateRootProvenance {
        StateRootProvenance::Unverified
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
    /// Records compact flat-arena state changes without forcing callers on the default
    /// non-recording path to materialize per-account `SeededHashMap`s.
    ///
    /// Defaults to forwarding through [`Self::record_block_writes`] so custom `Database`
    /// implementations that only override `record_block_writes` keep receiving callbacks.
    /// Known non-recording implementations override this as a zero-allocation no-op.
    fn record_block_writes_compact(&self, batch: &CompactAccountUpdateBatch) {
        if !batch.is_empty() {
            self.record_block_writes(&batch.to_account_updates());
        }
    }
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
    /// [`StorageRootHint`]. Default: delegates to [`Self::get_account_states_batch`] with `None`
    /// hints so backends overriding only the plain batch method keep their batch I/O path and
    /// overlay/override layers never fabricate hints for synthetic roots.
    fn get_account_states_batch_with_root_hints(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<AccountStateWithHint>, DatabaseError> {
        self.get_account_states_batch(addresses)
            .map(|states| states.into_iter().map(|s| (s, None)).collect())
    }
    /// Like [`Self::get_account_states_batch_counted`], also returning each account's optional
    /// backing [`StorageRootHint`]. Default: delegates to [`Self::get_account_states_batch_counted`]
    /// with `None` hints so overlay/override layers never fabricate hints for synthetic roots.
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
        let (states, counts) = self.get_account_states_batch_counted(addresses)?;
        Ok((states.into_iter().map(|s| (s, None)).collect(), counts))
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
    /// Returns `true` when [`Self::prefetch_accounts_batched`] populates an in-memory cache via a
    /// batched backend read, so callers can prefetch chunks before reading states without issuing
    /// redundant point reads on uncached implementations.
    fn caches_prefetched_accounts(&self) -> bool {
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

    /// Prefetches bytecodes under a strict byte ceiling (`max_bytes`), enforcing the cap
    /// BEFORE loading bytecode from the backend AND before inserting into the cache so no
    /// oversized entry or final chunk can ever exceed `max_bytes`.
    ///
    /// Uses cached metadata (`cached_code_metadata`) when present (accounting for the 33-byte
    /// STOP padding, jumpdest bitmap, and struct header in `Code::size()`), and falls back to the
    /// conservative Amsterdam max deployed code size (`65_536` bytes -> `73_846` resident bytes)
    /// when metadata is uncached so the pre-check itself never triggers a hidden full-bytecode load.
    ///
    /// Returns `(charged_bytes, attempted_hashes, counts)` where `charged_bytes` accounts for all
    /// resident bytecode bytes loaded/warmed within the budget (and charges rejected oversized
    /// loads against the caller's remaining allowance so subsequent chunks cannot retry past the
    /// ceiling).
    fn prefetch_codes_batched_bounded(
        &self,
        code_hashes: &[H256],
        _measure_io: bool,
        max_bytes: u64,
    ) -> Result<
        (
            u64,
            usize,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        use ethrex_common::utils::backend_read_metrics::BatchReadCounts;
        if max_bytes == 0 || code_hashes.is_empty() {
            return Ok((0, 0, BatchReadCounts::ZERO));
        }
        let mut planned = 0u64;
        let mut attempted = 0usize;
        let mut charged = 0u64;
        for &h in code_hashes {
            attempted = attempted.saturating_add(1);
            let est = self.cached_code_metadata(h).map_or_else(
                || estimate_resident_code_size(MAX_DEPLOYED_CODE_SIZE_BYTES),
                |m| estimate_resident_code_size(m.length),
            );
            if planned.saturating_add(est) > max_bytes {
                continue;
            }
            let code = self.get_account_code(h)?;
            let sz = u64::try_from(code.size()).unwrap_or(u64::MAX);
            // Always charge `planned` and `charged` for the loaded entry so an oversized load
            // cannot leave budget unconsumed for subsequent retries.
            planned = planned.saturating_add(est.max(sz));
            if charged.saturating_add(sz) > max_bytes {
                charged = max_bytes;
                break;
            }
            charged = charged.saturating_add(sz);
        }
        Ok((charged, attempted, BatchReadCounts::ZERO))
    }

    /// Returns `true` iff the underlying store supports the Ira Shared Physical Read Arena.
    fn supports_ira_read_arena(&self) -> bool {
        false
    }

    fn ira_arena_recommended(&self) -> bool {
        false
    }

    /// Prepares the primary immutable wave of the Ira Shared Read Arena (via
    /// `EthrexStateView::prepare_reads`) for block-entry static keys.
    fn prepare_ira_primary(
        &self,
        _accounts: &[Address],
        _slots: &[(Address, H256)],
        _cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<ethrex_common::utils::backend_read_metrics::BatchReadCounts, DatabaseError> {
        Ok(ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO)
    }

    /// Prepares the primary immutable wave of the Ira Shared Read Arena directly from an
    /// EIP-7928 `BlockAccessList`.
    fn prepare_ira_from_bal(
        &self,
        _bal: &ethrex_common::types::block_access_list::BlockAccessList,
        _cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<bool, DatabaseError> {
        Ok(false)
    }

    /// Coalesced mixed account + storage batch lookup returning `(accounts_with_hints, slots, counts)`
    /// or `Ok(None)` if unsupported or cancelled.
    #[allow(clippy::type_complexity)]
    fn get_mixed_state_batch_counted_with_root_hints(
        &self,
        _accounts: &[Address],
        _slots: &[(Address, H256)],
        _measure_io: bool,
        _cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<
        Option<(
            Vec<(AccountState, Option<StorageRootHint>)>,
            Vec<U256>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        )>,
        DatabaseError,
    > {
        Ok(None)
    }

    /// Coalesced mixed account + storage prefetch into both the Ira Shared Read Arena and
    /// `CachingDatabase`, returning `(code_hashes, read_counts)`.
    fn prefetch_mixed_batched(
        &self,
        accounts: &[Address],
        slots: &[(Address, H256)],
        measure_io: bool,
        _cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<
        (
            Vec<H256>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        let (hashes, c1) = if !accounts.is_empty() {
            self.prefetch_accounts_batched(accounts, measure_io)?
        } else {
            (
                Vec::new(),
                ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
            )
        };
        let c2 = if !slots.is_empty() {
            self.prefetch_storage_batched(slots, measure_io)?
        } else {
            ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO
        };
        Ok((hashes, c1.merge(c2)))
    }

    /// Cancels in-flight Ira Read Arena preparation and releases prepared pins immediately.
    fn cancel_ira_arena(&self) {}

    fn is_ira_arena_cancelled(&self) -> bool {
        false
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
    /// Set (`Release`) if any `!DIRECT_FLAT` path copies a flat-state hit into the per-block
    /// `accounts` / `storage` shards. While `false`, every entry in a per-block shard is also
    /// recorded in `cold_accounts` / `cold_storage`, so `DIRECT_FLAT` misses skip acquiring the
    /// per-block shard `RwLock` whenever the corresponding lock-free Bloom filter misses.
    has_flat_copied_accounts: AtomicBool,
    has_flat_copied_storage: AtomicBool,
    /// Latched `true` (Release) if `inner` ever returned an uncertified account (`root_hint = None`),
    /// so `DirectFlatView` flat hits consult the shard before trusting `hit.state.storage_root`.
    /// Stays `false` on the production `StoreVmDatabase` path (zero shard locks on flat hits).
    has_unverified_roots: AtomicBool,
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

/// Estimated heap-byte charge for a requested `bytes` allocation: rounds up to the next power
/// of two (minimum 16 bytes) and adds allocator metadata/page headroom (32 bytes for small
/// chunks, 4096 bytes for large >= 64 KiB allocations to account for glibc `mmap` page headers
/// as well as jemalloc/mimalloc size classes). Returns `0` for zero-sized allocations.
#[inline]
pub fn alloc_size_bound(bytes: usize) -> usize {
    if bytes == 0 {
        0
    } else {
        let overhead = if bytes >= 64 * 1024 { 4096 } else { 32 };
        bytes
            .max(16)
            .checked_next_power_of_two()
            .unwrap_or(usize::MAX)
            .saturating_add(overhead)
    }
}

/// Estimated heap-byte charge for an owned/freshly-built [`Bytes`] value (such as copied
/// precompile calldata/output, EVM return data, or log payloads that are not small slices into
/// an unrelated large buffer), including its allocator-rounded backing buffer and shared/owned
/// control block.
#[inline]
pub fn bytes_heap_bytes(b: &Bytes) -> usize {
    const BYTES_CONTROL_OVERHEAD: usize = 64;
    if b.is_empty() {
        0
    } else {
        alloc_size_bound(b.len()).saturating_add(BYTES_CONTROL_OVERHEAD)
    }
}

/// Estimated heap-byte charge for a compact/deployed [`Code`] value (i.e. not an over-allocated
/// reusable `InitcodeBuffer` slice): its padded `bytecode` buffer + `Bytes` control block, plus
/// its `jumpdests` `Arc<[u8]>` refcount header + bitmap (always charging the `Arc` header even
/// for zero-length bitmaps because RocksDB decoding can allocate a fresh empty `Arc<[u8]>`).
#[inline]
pub fn code_heap_bytes(code: &Code) -> usize {
    const BYTES_CONTROL_OVERHEAD: usize = 64;
    const ARC_HEADER_BYTES: usize = 2 * core::mem::size_of::<usize>();
    let bytecode_bytes = {
        let len = code.dispatch_buf().len();
        if len == 0 {
            0
        } else {
            alloc_size_bound(len).saturating_add(BYTES_CONTROL_OVERHEAD)
        }
    };
    let lazy_wrapper_bytes = alloc_size_bound(code.lazy_jumpdests_wrapper_bytes());
    let jumpdests_bytes =
        alloc_size_bound(ARC_HEADER_BYTES.saturating_add(code.jumpdests_size_bound()));
    bytecode_bytes
        .saturating_add(lazy_wrapper_bytes)
        .saturating_add(jumpdests_bytes)
}

/// Conservative upper bound on allocator-rounded hashbrown table bytes (entries + control bytes +
/// alignment/group padding) for a `HashMap`/`HashSet` with capacity `cap`.
#[inline]
pub fn hash_map_table_bytes<K, V>(cap: usize) -> usize {
    if cap == 0 {
        return 0;
    }
    let buckets = if cap < 4 {
        4
    } else if cap < 8 {
        8
    } else {
        cap.saturating_mul(8)
            .saturating_div(7)
            .checked_next_power_of_two()
            .unwrap_or(usize::MAX / 2)
    };
    let raw = buckets
        .saturating_mul(core::mem::size_of::<(K, V)>().saturating_add(1))
        .saturating_add(16)
        .saturating_add(core::mem::align_of::<(K, V)>());
    alloc_size_bound(raw)
}

/// Owned in-memory caches extracted from a [`CachingDatabase`] for deferred deallocation.
///
/// Holds no [`Database`] or [`FlatStateLayer`] handles, so callers can safely offload its drop
/// to a background thread without keeping storage snapshots or flat-state views alive.
#[must_use]
pub struct DeferredCachingDatabaseCaches {
    accounts: [AccountCache; CACHE_SHARDS],
    storage: [StorageCache; CACHE_SHARDS],
    code: CodeCache,
    code_metadata: SeededHashMap<H256, CodeMetadata>,
    precompile_cache: Option<PrecompileCache>,
    block_writes: Vec<AccountUpdate>,
}

impl DeferredCachingDatabaseCaches {
    /// O(1) lower bound covering all shard hash tables, outer maps, `block_writes` backing array,
    /// and outer precompile-cache shard tables before walking per-entry payloads.
    pub fn fixed_table_bytes(&self) -> Option<usize> {
        let mut total = 0usize;
        for shard in &self.accounts {
            total = total.checked_add(hash_map_table_bytes::<Address, AccountCacheEntry>(
                shard.capacity(),
            ))?;
        }
        for shard in &self.storage {
            total = total.checked_add(
                hash_map_table_bytes::<(Address, H256), CacheEntry<U256>>(shard.capacity()),
            )?;
        }
        total = total
            .checked_add(hash_map_table_bytes::<H256, Code>(self.code.capacity()))?
            .checked_add(hash_map_table_bytes::<H256, CodeMetadata>(
                self.code_metadata.capacity(),
            ))?
            .checked_add(alloc_size_bound(
                self.block_writes
                    .capacity()
                    .saturating_mul(core::mem::size_of::<AccountUpdate>()),
            ))?;
        if let Some(precompile_cache) = &self.precompile_cache {
            total = total.checked_add(precompile_cache.fixed_table_bytes()?)?;
        }
        Some(total)
    }

    /// Estimates per-entry heap bytes (precompile entries, cached bytecodes, and `block_writes`
    /// storage/code), excluding [`Self::fixed_table_bytes`], stopping early once `budget` is
    /// exceeded.
    pub fn estimated_entries_bytes_bounded(&self, budget: usize) -> Option<usize> {
        let mut total = 0usize;
        if let Some(precompile_cache) = &self.precompile_cache {
            let pc_bytes =
                precompile_cache.estimated_entries_bytes_bounded(budget.checked_sub(total)?)?;
            total = total.checked_add(pc_bytes)?;
            if total > budget {
                return None;
            }
        }
        for cached_code in self.code.values() {
            total = total.checked_add(code_heap_bytes(cached_code))?;
            if total > budget {
                return None;
            }
        }
        for update in &self.block_writes {
            total = total
                .checked_add(hash_map_table_bytes::<H256, U256>(
                    update.added_storage.capacity(),
                ))?
                .checked_add(update.code.as_ref().map_or(0, code_heap_bytes))?;
            if total > budget {
                return None;
            }
        }
        Some(total)
    }

    /// O(1) lower bound on [`Self::estimated_entries_bytes_bounded`], derived from the atomic
    /// precompile-cache `used_bytes` counter so oversized caches reject before walking entries.
    pub fn min_entries_bytes(&self) -> usize {
        self.precompile_cache
            .as_ref()
            .map_or(0, PrecompileCache::min_entries_bytes)
    }

    /// Estimates heap bytes retained by these extracted caches (excluding `size_of::<Self>()`,
    /// which the enclosing drop queue charges once), stopping early and returning `None` as soon
    /// as the running total exceeds `budget`.
    pub fn estimated_bytes_bounded(&self, budget: usize) -> Option<usize> {
        let fixed = self.fixed_table_bytes()?;
        if fixed.checked_add(self.min_entries_bytes())? > budget {
            return None;
        }
        let entries = self.estimated_entries_bytes_bounded(budget.checked_sub(fixed)?)?;
        fixed.checked_add(entries)
    }

    /// Estimates heap bytes retained by these extracted caches (excluding `size_of::<Self>()`,
    /// which the enclosing drop queue charges once), computed on demand so inline fallbacks pay
    /// zero sizing overhead.
    pub fn estimated_bytes(&self) -> usize {
        self.estimated_bytes_bounded(usize::MAX)
            .unwrap_or(usize::MAX)
    }

    /// Clears all entries off the critical path and parks the empty, capacity-capped backing
    /// tables in the bounded global recycler for reuse by the next block's [`CachingDatabase`].
    ///
    /// Any container whose capacity exceeds its hard ceiling is dropped immediately so outlier
    /// blocks never pin large buffers. If the recycler is already full (or its lock is poisoned),
    /// `self` is simply dropped.
    pub fn recycle_or_drop(self) {
        let recycler = caching_db_recycler();
        let is_full = match recycler.lock() {
            Ok(guard) => guard.len() >= MAX_RECYCLED_CACHING_DBS,
            Err(_) => true,
        };
        if is_full {
            drop(self);
            return;
        }
        let Self {
            accounts,
            storage,
            mut code,
            mut code_metadata,
            precompile_cache,
            mut block_writes,
        } = self;

        let accounts = accounts.map(|mut shard| {
            if shard.capacity() > MAX_RECYCLED_ACCOUNT_SHARD_CAP {
                drop(shard);
                AccountCache::default()
            } else {
                shard.clear();
                shard
            }
        });
        let storage = storage.map(|mut shard| {
            if shard.capacity() > MAX_RECYCLED_STORAGE_SHARD_CAP {
                drop(shard);
                StorageCache::default()
            } else {
                shard.clear();
                shard
            }
        });
        if code.capacity() > MAX_RECYCLED_CODE_CAP {
            drop(code);
            code = CodeCache::default();
        } else {
            code.clear();
        }
        if code_metadata.capacity() > MAX_RECYCLED_CODE_CAP {
            drop(code_metadata);
            code_metadata = SeededHashMap::default();
        } else {
            code_metadata.clear();
        }
        let block_writes = if block_writes.capacity() > MAX_RECYCLED_BLOCK_WRITES_CAP {
            drop(block_writes);
            Vec::new()
        } else {
            block_writes.clear();
            block_writes
        };
        let precompile_cache = precompile_cache.map(PrecompileCache::clear_for_recycle);

        let recycled = RecycledCachingDatabaseCaches {
            accounts,
            storage,
            code,
            code_metadata,
            precompile_cache,
            block_writes,
        };
        debug_assert!(recycled.is_empty());

        if let Ok(mut guard) = recycler.lock()
            && guard.len() < MAX_RECYCLED_CACHING_DBS
        {
            guard.push(recycled);
        }
    }
}

/// Maximum cleared [`CachingDatabase`] table shells retained in the global recycler.
const MAX_RECYCLED_CACHING_DBS: usize = 2;
/// Hard per-shard account map capacity ceiling for recycled [`CachingDatabase`] shells.
const MAX_RECYCLED_ACCOUNT_SHARD_CAP: usize = 512;
/// Hard per-shard storage map capacity ceiling for recycled [`CachingDatabase`] shells.
const MAX_RECYCLED_STORAGE_SHARD_CAP: usize = 1_024;
/// Hard capacity ceiling for recycled `code` and `code_metadata` maps.
const MAX_RECYCLED_CODE_CAP: usize = 2_048;
/// Hard capacity ceiling for recycled `block_writes` vectors.
const MAX_RECYCLED_BLOCK_WRITES_CAP: usize = 2_048;

struct RecycledCachingDatabaseCaches {
    accounts: [AccountCache; CACHE_SHARDS],
    storage: [StorageCache; CACHE_SHARDS],
    code: CodeCache,
    code_metadata: SeededHashMap<H256, CodeMetadata>,
    precompile_cache: Option<PrecompileCache>,
    block_writes: Vec<AccountUpdate>,
}

impl RecycledCachingDatabaseCaches {
    fn is_empty(&self) -> bool {
        self.accounts.iter().all(SeededHashMap::is_empty)
            && self.storage.iter().all(SeededHashMap::is_empty)
            && self.code.is_empty()
            && self.code_metadata.is_empty()
            && self.block_writes.is_empty()
            && self
                .precompile_cache
                .as_ref()
                .is_none_or(|pc| pc.min_entries_bytes() == 0)
    }
}

fn caching_db_recycler() -> &'static std::sync::Mutex<Vec<RecycledCachingDatabaseCaches>> {
    static RECYCLER: std::sync::Mutex<Vec<RecycledCachingDatabaseCaches>> =
        std::sync::Mutex::new(Vec::new());
    &RECYCLER
}

const _: fn() = || {
    fn assert_send_static<T: Send + 'static>() {}
    assert_send_static::<DeferredCachingDatabaseCaches>();
    assert_send_static::<RecycledCachingDatabaseCaches>();
};

impl CachingDatabase {
    pub fn new(inner: Arc<dyn Database>, precompile_cache_enabled: bool) -> Self {
        Self {
            inner,
            flat: OnceLock::new(),
            record_writes: AtomicBool::new(false),
            accounts: std::array::from_fn(|_| RwLock::new(AccountCache::default())),
            storage: std::array::from_fn(|_| RwLock::new(StorageCache::default())),
            cold_accounts: ColdKeyFilter::new(),
            cold_storage: ColdKeyFilter::new(),
            has_flat_copied_accounts: AtomicBool::new(false),
            has_flat_copied_storage: AtomicBool::new(false),
            has_unverified_roots: AtomicBool::new(false),
            code: RwLock::new(CodeCache::default()),
            code_metadata: RwLock::new(SeededHashMap::default()),
            code_bytes: AtomicU64::new(0),
            precompile_cache: precompile_cache_enabled.then(PrecompileCache::new),
            chain_config: OnceLock::new(),
            block_writes: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Creates a [`CachingDatabase`] reusing pre-cleared, capacity-capped backing tables from
    /// the bounded recycler when available, falling back to [`Self::new`] when the pool is empty.
    ///
    /// All state, metadata, filters, and handles (`inner`, `flat`, `chain_config`, `cold_*`,
    /// `record_writes`, `code_bytes`) are freshly initialized with zero entries from prior blocks.
    pub fn new_pooled(inner: Arc<dyn Database>, precompile_cache_enabled: bool) -> Self {
        let recycled = caching_db_recycler()
            .try_lock()
            .ok()
            .and_then(|mut g| g.pop());
        let Some(recycled) = recycled else {
            return Self::new(inner, precompile_cache_enabled);
        };
        debug_assert!(recycled.is_empty());
        let RecycledCachingDatabaseCaches {
            accounts,
            storage,
            code,
            code_metadata,
            precompile_cache,
            block_writes,
        } = recycled;
        let precompile_cache = if precompile_cache_enabled {
            Some(precompile_cache.unwrap_or_else(PrecompileCache::new))
        } else {
            drop(precompile_cache);
            None
        };
        Self {
            inner,
            flat: OnceLock::new(),
            record_writes: AtomicBool::new(false),
            accounts: accounts.map(RwLock::new),
            storage: storage.map(RwLock::new),
            cold_accounts: ColdKeyFilter::new(),
            cold_storage: ColdKeyFilter::new(),
            has_flat_copied_accounts: AtomicBool::new(false),
            has_flat_copied_storage: AtomicBool::new(false),
            has_unverified_roots: AtomicBool::new(false),
            code: RwLock::new(code),
            code_metadata: RwLock::new(code_metadata),
            code_bytes: AtomicU64::new(0),
            precompile_cache,
            chain_config: OnceLock::new(),
            block_writes: std::sync::Mutex::new(block_writes),
        }
    }

    /// Returns a [`DirectFlatView`] sharing this cache whose reads return [`FlatStateLayer`]
    /// hits directly without touching the per-block shard locks.
    pub fn direct_flat_view(self: &Arc<Self>) -> DirectFlatView {
        DirectFlatView {
            cache: Arc::clone(self),
        }
    }

    /// Drops the backing [`Database`] and [`FlatStateLayer`] handles synchronously on the
    /// caller's thread and returns only the owned in-memory caches for deferred deallocation.
    ///
    /// Guarantees that any storage snapshot or flat-state view held by `self` is released
    /// inline before the returned heap maps are handed to a background drop queue.
    pub fn into_caches_for_drop(self) -> DeferredCachingDatabaseCaches {
        let Self {
            inner,
            flat,
            record_writes: _,
            accounts,
            storage,
            cold_accounts: _,
            cold_storage: _,
            has_flat_copied_accounts: _,
            has_flat_copied_storage: _,
            has_unverified_roots: _,
            code,
            code_metadata,
            code_bytes: _,
            precompile_cache,
            chain_config: _,
            block_writes,
        } = self;
        // Release backing store and flat-state view handles synchronously on this thread.
        drop(inner);
        drop(flat);

        let accounts = accounts.map(|lock| lock.into_inner().unwrap_or_else(|e| e.into_inner()));
        let storage = storage.map(|lock| lock.into_inner().unwrap_or_else(|e| e.into_inner()));
        let code = code.into_inner().unwrap_or_else(|e| e.into_inner());
        let code_metadata = code_metadata
            .into_inner()
            .unwrap_or_else(|e| e.into_inner());
        let block_writes = block_writes.into_inner().unwrap_or_else(|e| e.into_inner());

        DeferredCachingDatabaseCaches {
            accounts,
            storage,
            code,
            code_metadata,
            precompile_cache,
            block_writes,
        }
    }

    #[inline]
    fn read_account_shard(
        &self,
        addr: &Address,
    ) -> Result<RwLockReadGuard<'_, AccountCache>, DatabaseError> {
        self.read_account_shard_by_hash(account_key_hash(addr))
    }

    #[inline]
    fn read_account_shard_by_hash(
        &self,
        hash: u64,
    ) -> Result<RwLockReadGuard<'_, AccountCache>, DatabaseError> {
        let idx = usize::try_from(hash & CACHE_SHARD_MASK).unwrap_or(0);
        #[expect(clippy::indexing_slicing, reason = "idx masked to CACHE_SHARDS")]
        self.accounts[idx].read().map_err(poison_error_to_db_error)
    }

    #[inline]
    fn write_account_shard(
        &self,
        addr: &Address,
    ) -> Result<RwLockWriteGuard<'_, AccountCache>, DatabaseError> {
        self.write_account_shard_by_hash(account_key_hash(addr))
    }

    #[inline]
    fn write_account_shard_by_hash(
        &self,
        hash: u64,
    ) -> Result<RwLockWriteGuard<'_, AccountCache>, DatabaseError> {
        let idx = usize::try_from(hash & CACHE_SHARD_MASK).unwrap_or(0);
        #[expect(clippy::indexing_slicing, reason = "idx masked to CACHE_SHARDS")]
        self.accounts[idx].write().map_err(poison_error_to_db_error)
    }

    #[inline]
    fn read_storage_shard(
        &self,
        addr: &Address,
        key: &H256,
    ) -> Result<RwLockReadGuard<'_, StorageCache>, DatabaseError> {
        self.read_storage_shard_by_hash(storage_key_hash(addr, key))
    }

    #[inline]
    fn read_storage_shard_by_hash(
        &self,
        hash: u64,
    ) -> Result<RwLockReadGuard<'_, StorageCache>, DatabaseError> {
        let idx = usize::try_from(hash & CACHE_SHARD_MASK).unwrap_or(0);
        #[expect(clippy::indexing_slicing, reason = "idx masked to CACHE_SHARDS")]
        self.storage[idx].read().map_err(poison_error_to_db_error)
    }

    #[inline]
    fn write_storage_shard(
        &self,
        addr: &Address,
        key: &H256,
    ) -> Result<RwLockWriteGuard<'_, StorageCache>, DatabaseError> {
        self.write_storage_shard_by_hash(storage_key_hash(addr, key))
    }

    #[inline]
    fn write_storage_shard_by_hash(
        &self,
        hash: u64,
    ) -> Result<RwLockWriteGuard<'_, StorageCache>, DatabaseError> {
        let idx = usize::try_from(hash & CACHE_SHARD_MASK).unwrap_or(0);
        #[expect(clippy::indexing_slicing, reason = "idx masked to CACHE_SHARDS")]
        self.storage[idx].write().map_err(poison_error_to_db_error)
    }

    #[inline]
    fn account_shard_may_contain(&self, hash: u64) -> bool {
        self.has_flat_copied_accounts.load(Ordering::Acquire)
            || self.cold_accounts.may_contain(hash)
    }

    #[inline]
    fn storage_shard_may_contain(&self, hash: u64) -> bool {
        self.has_flat_copied_storage.load(Ordering::Acquire) || self.cold_storage.may_contain(hash)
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
    /// when `!DIRECT_FLAT` so later reads stay in this cache and appear in
    /// [`Self::touched_keys_where`].
    fn flat_account<const DIRECT_FLAT: bool>(&self, address: Address) -> Option<AccountState> {
        let hit = self.flat.get()?.account(address)?;
        if !DIRECT_FLAT
            && let Ok(mut shard) = self.write_account_shard(&address)
            && let std::collections::hash_map::Entry::Vacant(vac) = shard.entry(address)
        {
            vac.insert(AccountCacheEntry::from_flat(hit));
            self.has_flat_copied_accounts.store(true, Ordering::Release);
        }
        Some(hit.state)
    }

    /// The slot value held by the attached [`FlatStateLayer`], kept like [`Self::flat_account`].
    fn flat_storage<const DIRECT_FLAT: bool>(&self, address: Address, key: H256) -> Option<U256> {
        let value = self.flat.get()?.storage(address, key)?;
        if !DIRECT_FLAT
            && let Ok(mut shard) = self.write_storage_shard(&address, &key)
            && let std::collections::hash_map::Entry::Vacant(vac) = shard.entry((address, key))
        {
            vac.insert(CacheEntry::from_flat(value));
            self.has_flat_copied_storage.store(true, Ordering::Release);
        }
        Some(value)
    }

    fn fill_flat_account(&self, address: Address, state: AccountState) -> Option<H256> {
        self.flat.get()?.fill_account_with_hash(address, state)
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

    /// Returns the [`StorageRootHint`] for a [`FlatStateLayer`] hit.
    ///
    /// On the certified backing-store path (`has_unverified_roots == false`), this is a single
    /// Acquire load with zero shard lock acquisitions. Only when `inner` previously returned an
    /// uncertified account (`root_hint = None`) do we consult the shard so an uncertified or
    /// synthetic account offered to the flat layer can never be promoted into a trusted hint.
    #[inline]
    fn flat_hit_root_hint(&self, address: Address, hit: FlatAccount) -> Option<StorageRootHint> {
        if !self.has_unverified_roots.load(Ordering::Acquire) {
            return Some((hit.state.storage_root, Some(hit.hashed_address)));
        }
        if let Ok(shard) = self.read_account_shard(&address)
            && let Some(entry) = shard.get(&address)
        {
            return entry.root_hint;
        }
        Some((hit.state.storage_root, Some(hit.hashed_address)))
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
            if let Some((storage_root, hashed_address)) = self.flat_hit_root_hint(address, hit) {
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
            if let Some((storage_root, hashed_address)) = self.flat_hit_root_hint(address, hit) {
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
    /// Only accounts whose backing layer vouched for a real storage root (`root_hint.is_some()`)
    /// are offered to the flat layer, so synthetic/overlay sentinel roots can never enter flat
    /// state and be promoted into trusted hints. Any `hashed_address` computed during flat fill
    /// is written back into both `states` and the per-block shard entries.
    fn publish_accounts_from_below(
        &self,
        addresses: &[Address],
        states: &mut [AccountStateWithHint],
    ) -> Result<(), DatabaseError> {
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
                if root_hint.is_none() {
                    self.has_unverified_roots.store(true, Ordering::Release);
                }
            }
        }
        if let Some(flat) = self.flat.get()
            && !self.inner.has_synthetic_accounts()
        {
            let mut hashes_by_shard: [Vec<(Address, H256)>; CACHE_SHARDS] =
                std::array::from_fn(|_| Vec::new());
            let mut any_hash = false;
            for (&addr, (state, root_hint)) in addresses.iter().zip(states.iter_mut()) {
                if let Some(hashed) = flat.fill_account_with_hash(addr, *state)
                    && let Some((_, ref mut hint_hashed @ None)) = *root_hint
                {
                    *hint_hashed = Some(hashed);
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
        if let Some(flat) = self.flat.get() {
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
        let acct_hash = if DIRECT_FLAT {
            if let Some(flat) = self.flat.get()
                && let Some(hit) = flat.account(address)
            {
                return Ok((hit.state, self.flat_hit_root_hint(address, hit)));
            }
            let h = account_key_hash(&address);
            if self.account_shard_may_contain(h)
                && let Some(entry) = self.read_account_shard_by_hash(h)?.get(&address).copied()
            {
                return Ok((entry.state, entry.root_hint));
            }
            h
        } else {
            let h = account_key_hash(&address);
            // Check sharded delta cache, then the flat layer, which keeps its hit there.
            let cached = self.read_account_shard_by_hash(h)?.get(&address).copied();
            if let Some(entry) = cached {
                return Ok((entry.state, entry.root_hint));
            }
            if let Some(hit) = self.flat.get().and_then(|flat| flat.account(address)) {
                if let Ok(mut shard) = self.write_account_shard_by_hash(h) {
                    let res = match shard.entry(address) {
                        std::collections::hash_map::Entry::Occupied(occ) => {
                            let entry = occ.get();
                            (entry.state, entry.root_hint)
                        }
                        std::collections::hash_map::Entry::Vacant(vac) => {
                            let entry = vac.insert(AccountCacheEntry::from_flat(hit));
                            let res = (entry.state, entry.root_hint);
                            self.has_flat_copied_accounts.store(true, Ordering::Release);
                            res
                        }
                    };
                    return Ok(res);
                }
                return Ok((hit.state, self.flat_hit_root_hint(address, hit)));
            }
            h
        };

        // Cache miss: query underlying database, preserving its optional storage-root hint
        // verbatim so synthetic/overlay layers never have a sentinel root turned into a hint.
        let (state, mut root_hint) = self.inner.get_account_state_with_root_hint(address)?;

        // Publish non-resident provenance, cold Bloom filter, and unverified-root latch
        // atomically under the shard write lock BEFORE offering the fill to the flat layer,
        // so neither a copying reader nor a direct reader can observe an inconsistent state
        // between shard, filter, and root-hint provenance.
        {
            let mut shard = self.write_account_shard_by_hash(acct_hash)?;
            shard
                .entry(address)
                .or_insert(AccountCacheEntry::from_below(state, root_hint));
            self.cold_accounts.insert(acct_hash);
            if root_hint.is_none() {
                self.has_unverified_roots.store(true, Ordering::Release);
            }
        }

        // Offer non-synthetic accounts to the flat layer (keeping cross-block account fills
        // active for legacy backends that do not implement root certification). If `root_hint`
        // was `None`, `has_unverified_roots` ensures flat hits still consult the shard and
        // never promote an uncertified root into a trusted hint.
        if !self.inner.has_synthetic_accounts()
            && let Some(hashed_address) = self.fill_flat_account(address, state)
            && let Some((_, ref mut hint_hashed @ None)) = root_hint
        {
            *hint_hashed = Some(hashed_address);
            if let Some(entry) = self
                .write_account_shard_by_hash(acct_hash)?
                .get_mut(&address)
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
        let slot_hash = if DIRECT_FLAT {
            if let Some(flat) = self.flat.get()
                && let Some(value) = flat.storage(address, key)
            {
                return Ok(value);
            }
            let h = storage_key_hash(&address, &key);
            if self.storage_shard_may_contain(h)
                && let Some(entry) = self
                    .read_storage_shard_by_hash(h)?
                    .get(&(address, key))
                    .copied()
            {
                return Ok(entry.value);
            }
            h
        } else {
            let h = storage_key_hash(&address, &key);
            // Check sharded delta cache, then the flat layer, which keeps its hit there.
            let cached = self
                .read_storage_shard_by_hash(h)?
                .get(&(address, key))
                .copied();
            if let Some(entry) = cached {
                return Ok(entry.value);
            }
            if let Some(value) = self.flat_storage::<false>(address, key) {
                return Ok(value);
            }
            h
        };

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
            let mut shard = self.write_storage_shard_by_hash(slot_hash)?;
            shard
                .entry((address, key))
                .or_insert(CacheEntry::from_below(value));
            self.cold_storage.insert(slot_hash);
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
            let h = account_key_hash(&address);
            if !self.account_shard_may_contain(h) {
                return None;
            }
            return self
                .read_account_shard_by_hash(h)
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
            let h = storage_key_hash(&address, &key);
            if !self.storage_shard_may_contain(h) {
                return None;
            }
            return self
                .read_storage_shard_by_hash(h)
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
            if let Some(hit) = self.flat.get().and_then(|flat| flat.account(address)) {
                pause_after_residency_shard_miss();
                // Lock-free fast path: writers mark `cold_accounts` (Release) after publishing
                // `resident: false` to the shard and before filling flat. If the filter does not
                // match, no cold fill for `address` can have preceded this flat hit, so we skip
                // acquiring the per-block shard lock completely.
                let h = account_key_hash(&address);
                if !self.cold_accounts.may_contain(h) {
                    return Some((hit.state, true));
                }
                if let Some(entry) = self
                    .read_account_shard_by_hash(h)
                    .ok()?
                    .get(&address)
                    .copied()
                {
                    return Some((entry.state, entry.resident));
                }
                return Some((hit.state, true));
            }
            pause_after_residency_shard_miss();
            let h = account_key_hash(&address);
            if !self.account_shard_may_contain(h) {
                return None;
            }
            return self
                .read_account_shard_by_hash(h)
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
            let res = match shard.entry(address) {
                std::collections::hash_map::Entry::Occupied(occ) => {
                    let entry = occ.get();
                    (entry.state, entry.resident)
                }
                std::collections::hash_map::Entry::Vacant(vac) => {
                    let entry = vac.insert(AccountCacheEntry::from_flat(hit));
                    let res = (entry.state, entry.resident);
                    self.has_flat_copied_accounts.store(true, Ordering::Release);
                    res
                }
            };
            return Some(res);
        }
        Some((hit.state, true))
    }

    fn cached_storage_value_with_residency_impl<const DIRECT_FLAT: bool>(
        &self,
        address: Address,
        key: H256,
    ) -> Option<(U256, bool)> {
        if DIRECT_FLAT {
            if let Some(value) = self.flat.get().and_then(|flat| flat.storage(address, key)) {
                pause_after_residency_shard_miss();
                let h = storage_key_hash(&address, &key);
                if !self.cold_storage.may_contain(h) {
                    return Some((value, true));
                }
                if let Some(entry) = self
                    .read_storage_shard_by_hash(h)
                    .ok()?
                    .get(&(address, key))
                    .copied()
                {
                    return Some((entry.value, entry.resident));
                }
                return Some((value, true));
            }
            pause_after_residency_shard_miss();
            let h = storage_key_hash(&address, &key);
            if !self.storage_shard_may_contain(h) {
                return None;
            }
            return self
                .read_storage_shard_by_hash(h)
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
            let res = match shard.entry((address, key)) {
                std::collections::hash_map::Entry::Occupied(occ) => {
                    let entry = occ.get();
                    (entry.value, entry.resident)
                }
                std::collections::hash_map::Entry::Vacant(vac) => {
                    let entry = vac.insert(CacheEntry::from_flat(value));
                    let res = (entry.value, entry.resident);
                    self.has_flat_copied_storage.store(true, Ordering::Release);
                    res
                }
            };
            return Some(res);
        }
        Some((value, true))
    }

    fn cached_account_state_with_root_hint_impl<const DIRECT_FLAT: bool>(
        &self,
        address: Address,
    ) -> Option<AccountStateWithHint> {
        if DIRECT_FLAT {
            if let Some(flat) = self.flat.get()
                && let Some(hit) = flat.account(address)
            {
                return Some((hit.state, self.flat_hit_root_hint(address, hit)));
            }
            let h = account_key_hash(&address);
            if !self.account_shard_may_contain(h) {
                return None;
            }
            return self
                .read_account_shard_by_hash(h)
                .ok()?
                .get(&address)
                .map(|entry| (entry.state, entry.root_hint));
        }
        let cached = self
            .read_account_shard(&address)
            .ok()?
            .get(&address)
            .copied();
        if let Some(entry) = cached {
            return Some((entry.state, entry.root_hint));
        }
        if let Some(hit) = self.flat.get().and_then(|flat| flat.account(address)) {
            if let Ok(mut shard) = self.write_account_shard(&address) {
                let res = match shard.entry(address) {
                    std::collections::hash_map::Entry::Occupied(occ) => {
                        let entry = occ.get();
                        (entry.state, entry.root_hint)
                    }
                    std::collections::hash_map::Entry::Vacant(vac) => {
                        let entry = vac.insert(AccountCacheEntry::from_flat(hit));
                        let res = (entry.state, entry.root_hint);
                        self.has_flat_copied_accounts.store(true, Ordering::Release);
                        res
                    }
                };
                return Some(res);
            }
            return Some((hit.state, self.flat_hit_root_hint(address, hit)));
        }
        None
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
        let mut missing = Vec::new();
        for &addr in addresses {
            if !seen.insert(addr) {
                continue;
            }
            match self.cached_account_state_with_root_hint_impl::<DIRECT_FLAT>(addr) {
                Some(entry) => {
                    found.insert(addr, entry);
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
        let missing: Vec<Address> = addresses
            .iter()
            .copied()
            .filter(|&a| self.cached_account_state_impl::<DIRECT_FLAT>(a).is_none())
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        self.read_accounts_below(&missing).map(|_| ())
    }

    fn prefetch_storage_impl<const DIRECT_FLAT: bool>(
        &self,
        keys: &[(Address, H256)],
    ) -> Result<(), DatabaseError> {
        let missing: Vec<(Address, H256)> = keys
            .iter()
            .copied()
            .filter(|&(addr, key)| {
                self.cached_storage_value_impl::<DIRECT_FLAT>(addr, key)
                    .is_none()
            })
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let values = if missing.len() >= BLOATED_BATCH_THRESHOLD {
            self.inner.get_storage_values_batch(&missing)?
        } else {
            self.point_get_storage_many::<DIRECT_FLAT>(&missing)?
        };
        self.publish_storage_from_below(&missing, &values)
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
        for &addr in addresses {
            if !seen.insert(addr) {
                continue;
            }
            if let Some(state) = self.cached_account_state_impl::<DIRECT_FLAT>(addr) {
                if state.code_hash != *EMPTY_KECCAK_HASH {
                    code_hashes.push(state.code_hash);
                }
            } else {
                missing.push(addr);
            }
        }
        let (mut states, read_counts) = match missing.as_slice() {
            [] => {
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
        for (state, _) in &states {
            if state.code_hash != *EMPTY_KECCAK_HASH {
                code_hashes.push(state.code_hash);
            }
        }
        self.publish_accounts_from_below(&missing, &mut states)?;
        Ok((code_hashes, read_counts))
    }

    fn prefetch_storage_batched_impl<const DIRECT_FLAT: bool>(
        &self,
        keys: &[(Address, H256)],
        measure_io: bool,
    ) -> Result<ethrex_common::utils::backend_read_metrics::BatchReadCounts, DatabaseError> {
        let mut seen: SeededHashSet<(Address, H256)> = Default::default();
        let missing: Vec<(Address, H256)> = keys
            .iter()
            .copied()
            .filter(|&(addr, key)| {
                seen.insert((addr, key))
                    && self
                        .cached_storage_value_impl::<DIRECT_FLAT>(addr, key)
                        .is_none()
            })
            .collect();
        let (values, read_counts) = match missing.as_slice() {
            [] => {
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
        Ok(read_counts)
    }

    fn prefetch_mixed_batched_impl<const DIRECT_FLAT: bool>(
        &self,
        accounts: &[Address],
        slots: &[(Address, H256)],
        measure_io: bool,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<
        (
            Vec<H256>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        let mut code_hashes = Vec::new();
        let mut seen_a: SeededHashSet<Address> = Default::default();
        let mut miss_a = Vec::new();
        for &addr in accounts {
            if !seen_a.insert(addr) {
                continue;
            }
            if let Some(state) = self.cached_account_state_impl::<DIRECT_FLAT>(addr) {
                if state.code_hash != *EMPTY_KECCAK_HASH {
                    code_hashes.push(state.code_hash);
                }
            } else {
                miss_a.push(addr);
            }
        }
        let mut seen_s: SeededHashSet<(Address, H256)> = Default::default();
        let miss_s: Vec<(Address, H256)> = slots
            .iter()
            .copied()
            .filter(|&(addr, key)| {
                seen_s.insert((addr, key))
                    && self
                        .cached_storage_value_impl::<DIRECT_FLAT>(addr, key)
                        .is_none()
            })
            .collect();
        if miss_a.is_empty() && miss_s.is_empty() {
            return Ok((
                code_hashes,
                ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
            ));
        }
        if let Some((mut acct_states, slot_vals, counts)) = self
            .inner
            .get_mixed_state_batch_counted_with_root_hints(&miss_a, &miss_s, measure_io, cancel)?
        {
            for (state, _) in &acct_states {
                if state.code_hash != *EMPTY_KECCAK_HASH {
                    code_hashes.push(state.code_hash);
                }
            }
            if !miss_a.is_empty() {
                self.publish_accounts_from_below(&miss_a, &mut acct_states)?;
            }
            if !miss_s.is_empty() {
                self.publish_storage_from_below(&miss_s, &slot_vals)?;
            }
            return Ok((code_hashes, counts));
        }
        if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire))
            || self.inner.is_ira_arena_cancelled()
        {
            return Ok((
                code_hashes,
                ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
            ));
        }
        let (h2, c1) = if !miss_a.is_empty() {
            self.prefetch_accounts_batched_impl::<DIRECT_FLAT>(&miss_a, measure_io)?
        } else {
            (
                Vec::new(),
                ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
            )
        };
        code_hashes.extend(h2);
        let c2 = if !miss_s.is_empty() {
            self.prefetch_storage_batched_impl::<DIRECT_FLAT>(&miss_s, measure_io)?
        } else {
            ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO
        };
        Ok((code_hashes, c1.merge(c2)))
    }
}

fn poison_error_to_db_error<T>(err: PoisonError<T>) -> DatabaseError {
    DatabaseError::Custom(format!("Cache lock poisoned: {err}"))
}

impl Database for CachingDatabase {
    fn has_synthetic_accounts(&self) -> bool {
        self.inner.has_synthetic_accounts()
    }

    fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
        self.get_account_state_impl::<false>(address)
    }

    fn account_exists(&self, address: Address) -> Result<bool, DatabaseError> {
        if self.get_account_state_impl::<false>(address)? != AccountState::default() {
            Ok(true)
        } else {
            self.inner.account_exists(address)
        }
    }

    fn get_account_state_opt(
        &self,
        address: Address,
    ) -> Result<Option<AccountState>, DatabaseError> {
        let state = self.get_account_state_impl::<false>(address)?;
        if state != AccountState::default() {
            Ok(Some(state))
        } else {
            self.inner.get_account_state_opt(address)
        }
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

    fn state_root_provenance(&self) -> StateRootProvenance {
        let inner = self.inner.state_root_provenance();
        if let Some(flat) = self.flat.get() {
            let inner_root = match inner {
                StateRootProvenance::Pinned(r) | StateRootProvenance::Live(r) => r,
                StateRootProvenance::Unverified => return StateRootProvenance::Unverified,
            };
            if flat.state_root() != Some(inner_root) {
                return StateRootProvenance::Unverified;
            }
        }
        inner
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

    fn record_block_writes_compact(&self, batch: &CompactAccountUpdateBatch) {
        if self.record_writes.load(Ordering::Relaxed)
            && !batch.is_empty()
            && let Ok(mut writes) = self.block_writes.lock()
        {
            writes.extend(batch.to_account_updates());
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

    fn prefetch_codes_batched_bounded(
        &self,
        code_hashes: &[H256],
        measure_io: bool,
        max_bytes: u64,
    ) -> Result<
        (
            u64,
            usize,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        use ethrex_common::utils::backend_read_metrics::BatchReadCounts;

        if max_bytes == 0 || code_hashes.is_empty() {
            return Ok((0, 0, BatchReadCounts::ZERO));
        }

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
            return Ok((0, 0, BatchReadCounts::ZERO));
        }

        // Pre-load ceiling check: use cached metadata (O(1), zero I/O) when available, else
        // fall back to the conservative Amsterdam max deployed code size (64 KiB + 33B padding
        // + bitmap + header = 73,846B) so the pre-check itself NEVER triggers a hidden
        // full-bytecode load on a missing metadata row, and over-budget tail contracts are never
        // loaded on any supported fork.
        let mut admitted: Vec<H256> = Vec::with_capacity(missing.len());
        let mut planned_bytes = 0u64;
        let mut attempted = 0usize;
        for hash in missing {
            attempted = attempted.saturating_add(1);
            let est_resident = self.cached_code_metadata(hash).map_or_else(
                || estimate_resident_code_size(MAX_DEPLOYED_CODE_SIZE_BYTES),
                |meta| estimate_resident_code_size(meta.length),
            );
            if planned_bytes.saturating_add(est_resident) > max_bytes {
                continue;
            }
            planned_bytes = planned_bytes.saturating_add(est_resident);
            admitted.push(hash);
        }

        if admitted.is_empty() {
            return Ok((0, attempted, BatchReadCounts::ZERO));
        }

        let (codes, counts) = if measure_io {
            self.inner.get_account_codes_batch_counted(&admitted)?
        } else {
            (
                self.inner.get_account_codes_batch(&admitted)?,
                BatchReadCounts::ZERO,
            )
        };

        // Pre-insert ceiling check: re-verify actual loaded bytecode size BEFORE inserting into
        // the cache so even stale or under-reported metadata can never cause an insertion above
        // `max_bytes`. Rejected oversized loads still consume the caller's remaining budget so
        // subsequent chunks cannot repeat over-budget loads.
        let mut warmed = 0u64;
        let mut charged = 0u64;
        let mut cache = self.write_code()?;
        for (hash, code) in admitted.into_iter().zip(codes) {
            if let Some(code) = code {
                let sz = u64::try_from(code.size()).unwrap_or(u64::MAX);
                if warmed.saturating_add(sz) > max_bytes {
                    charged = max_bytes;
                    continue;
                }
                warmed = warmed.saturating_add(sz);
                charged = charged.saturating_add(sz).min(max_bytes);
                self.keep_code(&mut cache, hash, code);
            }
        }
        Ok((charged, attempted, counts))
    }

    fn caches_prefetched_accounts(&self) -> bool {
        true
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

    fn supports_ira_read_arena(&self) -> bool {
        self.inner.supports_ira_read_arena()
    }

    fn ira_arena_recommended(&self) -> bool {
        self.inner.ira_arena_recommended()
    }

    fn prepare_ira_primary(
        &self,
        accounts: &[Address],
        slots: &[(Address, H256)],
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<ethrex_common::utils::backend_read_metrics::BatchReadCounts, DatabaseError> {
        self.inner.prepare_ira_primary(accounts, slots, cancel)
    }

    fn prepare_ira_from_bal(
        &self,
        bal: &ethrex_common::types::block_access_list::BlockAccessList,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<bool, DatabaseError> {
        self.inner.prepare_ira_from_bal(bal, cancel)
    }

    fn prefetch_mixed_batched(
        &self,
        accounts: &[Address],
        slots: &[(Address, H256)],
        measure_io: bool,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<
        (
            Vec<H256>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        self.prefetch_mixed_batched_impl::<false>(accounts, slots, measure_io, cancel)
    }

    fn cancel_ira_arena(&self) {
        self.inner.cancel_ira_arena();
    }

    fn is_ira_arena_cancelled(&self) -> bool {
        self.inner.is_ira_arena_cancelled()
    }
}

impl Database for DirectFlatView {
    fn has_synthetic_accounts(&self) -> bool {
        self.cache.has_synthetic_accounts()
    }

    fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
        self.cache.get_account_state_impl::<true>(address)
    }

    fn account_exists(&self, address: Address) -> Result<bool, DatabaseError> {
        if self.cache.get_account_state_impl::<true>(address)? != AccountState::default() {
            Ok(true)
        } else {
            self.cache.inner.account_exists(address)
        }
    }

    fn get_account_state_opt(
        &self,
        address: Address,
    ) -> Result<Option<AccountState>, DatabaseError> {
        let state = self.cache.get_account_state_impl::<true>(address)?;
        if state != AccountState::default() {
            Ok(Some(state))
        } else {
            self.cache.inner.get_account_state_opt(address)
        }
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

    fn state_root_provenance(&self) -> StateRootProvenance {
        self.cache.state_root_provenance()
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

    fn record_block_writes_compact(&self, batch: &CompactAccountUpdateBatch) {
        self.cache.record_block_writes_compact(batch);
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

    fn caches_prefetched_accounts(&self) -> bool {
        true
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

    fn prefetch_codes_batched_bounded(
        &self,
        code_hashes: &[H256],
        measure_io: bool,
        max_bytes: u64,
    ) -> Result<
        (
            u64,
            usize,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        self.cache
            .prefetch_codes_batched_bounded(code_hashes, measure_io, max_bytes)
    }

    fn supports_ira_read_arena(&self) -> bool {
        self.cache.supports_ira_read_arena()
    }

    fn ira_arena_recommended(&self) -> bool {
        self.cache.ira_arena_recommended()
    }

    fn prepare_ira_primary(
        &self,
        accounts: &[Address],
        slots: &[(Address, H256)],
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<ethrex_common::utils::backend_read_metrics::BatchReadCounts, DatabaseError> {
        self.cache.prepare_ira_primary(accounts, slots, cancel)
    }

    fn prepare_ira_from_bal(
        &self,
        bal: &ethrex_common::types::block_access_list::BlockAccessList,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<bool, DatabaseError> {
        self.cache.prepare_ira_from_bal(bal, cancel)
    }

    fn prefetch_mixed_batched(
        &self,
        accounts: &[Address],
        slots: &[(Address, H256)],
        measure_io: bool,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<
        (
            Vec<H256>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        self.cache
            .prefetch_mixed_batched_impl::<true>(accounts, slots, measure_io, cancel)
    }

    fn cancel_ira_arena(&self) {
        self.cache.cancel_ira_arena();
    }

    fn is_ira_arena_cancelled(&self) -> bool {
        self.cache.is_ira_arena_cancelled()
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
        // Test both `has_synthetic_accounts = true` (like `OverlayDb`: never fills flat)
        // and `has_synthetic_accounts = false` (legacy uncertified backend: still fills flat
        // for cross-block reuse, yet `has_unverified_roots` prevents `DirectFlatView` from
        // promoting the uncertified root into a trusted hint).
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
            assert!(cache.attach_flat_state(flat.clone()));
            let direct = Arc::new(cache.direct_flat_view());

            let (state, hint) = cache.get_account_state_with_root_hint(address(1)).unwrap();
            assert_eq!(state.storage_root, sentinel);
            assert!(hint.is_none());
            assert_eq!(flat.account(address(1)).is_some(), !synthetic);
            let (direct_state, direct_hint) =
                direct.get_account_state_with_root_hint(address(1)).unwrap();
            assert_eq!(direct_state.storage_root, sentinel);
            assert!(direct_hint.is_none());
            assert_eq!(
                direct.get_storage_value(address(1), key(5)).unwrap(),
                value(key(5), real)
            );
            // Batch-read path through CachingDatabase and DirectFlatView.
            let batch = cache
                .get_account_states_batch_with_root_hints(&[address(2)])
                .unwrap();
            assert_eq!(batch[0].0.storage_root, sentinel);
            assert!(batch[0].1.is_none());
            assert_eq!(flat.account(address(2)).is_some(), !synthetic);
            assert_eq!(
                direct.get_storage_value(address(2), key(6)).unwrap(),
                value(key(6), real)
            );
            // GeneralizedDatabase over DirectFlatView(CachingDatabase(db) + Flat).
            let mut gen_db = super::gen_db::GeneralizedDatabase::new(direct);
            gen_db.get_account(address(3)).unwrap();
            assert_eq!(flat.account(address(3)).is_some(), !synthetic);
            assert_eq!(
                gen_db.storage_value(address(3), key(7)).unwrap(),
                value(key(7), real)
            );

            assert_eq!(overlay.rooted_slot_reads.load(Ordering::Relaxed), 0);
            assert_eq!(overlay.plain_slot_reads.load(Ordering::Relaxed), 3);
        }
    }

    #[test]
    fn caching_database_into_caches_for_drop_releases_inner_and_flat_synchronously() {
        use std::sync::atomic::AtomicBool;

        struct SentinelDb {
            dropped: Arc<AtomicBool>,
        }

        impl Drop for SentinelDb {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
            }
        }

        impl Database for SentinelDb {
            fn get_account_state(&self, _address: Address) -> Result<AccountState, DatabaseError> {
                Ok(AccountState::default())
            }
            fn get_storage_value(
                &self,
                _address: Address,
                _key: H256,
            ) -> Result<U256, DatabaseError> {
                Ok(U256::zero())
            }
            fn get_block_hash(&self, _block_number: u64) -> Result<H256, DatabaseError> {
                Ok(H256::zero())
            }
            fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
                Ok(ChainConfig::default())
            }
            fn get_account_code(&self, _code_hash: H256) -> Result<Code, DatabaseError> {
                Ok(Code::default())
            }
            fn get_code_metadata(&self, _code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
                Ok(CodeMetadata { length: 0 })
            }
        }

        struct SentinelFlat {
            dropped: Arc<AtomicBool>,
        }

        impl Drop for SentinelFlat {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
            }
        }

        impl FlatStateLayer for SentinelFlat {
            fn account(&self, _address: Address) -> Option<FlatAccount> {
                None
            }
            fn storage(&self, _address: Address, _key: H256) -> Option<U256> {
                None
            }
            fn fill_account(&self, _address: Address, _state: AccountState) {}
            fn fill_storage(&self, _address: Address, _key: H256, _value: U256) {}
        }

        let db_dropped = Arc::new(AtomicBool::new(false));
        let flat_dropped = Arc::new(AtomicBool::new(false));
        let cache = CachingDatabase::new(
            Arc::new(SentinelDb {
                dropped: Arc::clone(&db_dropped),
            }),
            true,
        );
        assert!(cache.attach_flat_state(Arc::new(SentinelFlat {
            dropped: Arc::clone(&flat_dropped),
        })));
        let _ = cache.get_account_state(address(1)).unwrap();
        let _ = cache.get_storage_value(address(1), key(2)).unwrap();
        let precompile_addr = Address::from_low_u64_be(4);
        let precompile = cache.precompile_cache().unwrap();
        let empty_pc_bytes = precompile.estimated_bytes();
        precompile.insert(
            precompile_addr,
            ethrex_common::types::Fork::Prague,
            &[0x01],
            &[0x02],
            15,
        );
        // Cloning via `get` promotes the cached `Bytes` to a shared refcounted header.
        let hit = precompile
            .get(
                &precompile_addr,
                ethrex_common::types::Fork::Prague,
                &[0x01],
            )
            .unwrap();
        assert_eq!(hit.0.as_ref(), &[0x02]);
        let populated_pc_bytes = precompile.estimated_bytes();
        assert!(
            populated_pc_bytes >= empty_pc_bytes + 128,
            "precompile estimate must include outer/inner tables and shared Bytes header overhead"
        );
        assert!(!db_dropped.load(Ordering::SeqCst));
        assert!(!flat_dropped.load(Ordering::SeqCst));

        let expected_account_table = hash_map_table_bytes::<Address, AccountCacheEntry>(
            cache
                .accounts
                .iter()
                .map(|s| s.read().unwrap().capacity())
                .max()
                .unwrap(),
        );
        let deferred = cache.into_caches_for_drop();
        assert!(
            db_dropped.load(Ordering::SeqCst),
            "CachingDatabase::into_caches_for_drop must drop inner Database inline"
        );
        assert!(
            flat_dropped.load(Ordering::SeqCst),
            "CachingDatabase::into_caches_for_drop must drop FlatStateLayer inline"
        );
        assert!(
            deferred.estimated_bytes() >= populated_pc_bytes + expected_account_table,
            "deferred cache byte charge must size account shards with AccountCacheEntry"
        );
        drop(deferred);
    }

    static TEST_CACHING_DB_RECYCLER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn recycled_caching_db_zero_state_leakage_sync_drop_and_bounds() {
        struct DropFlagDb {
            dropped: Arc<AtomicBool>,
        }
        impl Drop for DropFlagDb {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
            }
        }
        impl Database for DropFlagDb {
            fn get_account_state(&self, _address: Address) -> Result<AccountState, DatabaseError> {
                Ok(AccountState::default())
            }
            fn get_storage_value(
                &self,
                _address: Address,
                _key: H256,
            ) -> Result<U256, DatabaseError> {
                Ok(U256::zero())
            }
            fn get_block_hash(&self, _block_number: u64) -> Result<H256, DatabaseError> {
                Ok(H256::zero())
            }
            fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
                Ok(ChainConfig::default())
            }
            fn get_account_code(&self, _code_hash: H256) -> Result<Code, DatabaseError> {
                Ok(Code::default())
            }
            fn get_code_metadata(&self, _code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
                Ok(CodeMetadata { length: 0 })
            }
        }

        struct DropFlagFlat {
            dropped: Arc<AtomicBool>,
        }
        impl Drop for DropFlagFlat {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
            }
        }
        impl FlatStateLayer for DropFlagFlat {
            fn account(&self, _address: Address) -> Option<FlatAccount> {
                None
            }
            fn storage(&self, _address: Address, _key: H256) -> Option<U256> {
                None
            }
            fn fill_account(&self, _address: Address, _state: AccountState) {}
            fn fill_storage(&self, _address: Address, _key: H256, _value: U256) {}
        }

        let _guard = TEST_CACHING_DB_RECYCLER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Ok(mut pool) = caching_db_recycler().lock() {
            pool.clear();
        }

        let db_dropped = Arc::new(AtomicBool::new(false));
        let flat_dropped = Arc::new(AtomicBool::new(false));
        let store1 = Arc::new(DropFlagDb {
            dropped: Arc::clone(&db_dropped),
        });
        let cache1 = CachingDatabase::new_pooled(store1, true);
        cache1.attach_flat_state(Arc::new(DropFlagFlat {
            dropped: Arc::clone(&flat_dropped),
        }));
        let _ = cache1.get_account_state(address(1)).unwrap();
        let _ = cache1.get_storage_value(address(1), key(2)).unwrap();
        let precompile_addr = Address::from_low_u64_be(4);
        cache1.precompile_cache().unwrap().insert(
            precompile_addr,
            ethrex_common::types::Fork::Prague,
            &[0xAA],
            &[0xBB],
            15,
        );

        let deferred = cache1.into_caches_for_drop();
        assert!(
            db_dropped.load(Ordering::SeqCst),
            "inner Database must drop synchronously before recycle_or_drop"
        );
        assert!(
            flat_dropped.load(Ordering::SeqCst),
            "FlatStateLayer must drop synchronously before recycle_or_drop"
        );
        deferred.recycle_or_drop();

        // Pop recycled shell for a fresh store: zero stale state/precompiles/filters.
        let store2: Arc<dyn Database> = Arc::new(CountingStore::default());
        let cache2 = CachingDatabase::new_pooled(Arc::clone(&store2), true);
        assert!(cache2.accounts.iter().all(|s| s.read().unwrap().is_empty()));
        assert!(cache2.storage.iter().all(|s| s.read().unwrap().is_empty()));
        assert!(
            cache2
                .accounts
                .iter()
                .any(|s| s.read().unwrap().capacity() > 0),
            "recycled account shard capacity must be preserved"
        );
        let pc2 = cache2.precompile_cache().unwrap();
        assert_eq!(pc2.min_entries_bytes(), 0);
        assert!(
            pc2.get(
                &precompile_addr,
                ethrex_common::types::Fork::Prague,
                &[0xAA]
            )
            .is_none(),
            "cleared precompile cache must not leak entries across blocks"
        );
        assert!(cache2.flat.get().is_none());

        // Oversized shards must be dropped rather than pinned, and global slot cap enforced.
        let outlier = CachingDatabase::new(Arc::new(CountingStore::default()), false);
        outlier.accounts[0]
            .write()
            .unwrap()
            .reserve(MAX_RECYCLED_ACCOUNT_SHARD_CAP + 256);
        outlier.code.write().unwrap().reserve(64);
        outlier.into_caches_for_drop().recycle_or_drop();

        let reused = CachingDatabase::new_pooled(Arc::new(CountingStore::default()), false);
        assert_eq!(
            reused.accounts[0].read().unwrap().capacity(),
            0,
            "oversized account shard must be dropped"
        );
        assert!(
            reused.code.read().unwrap().capacity() >= 64,
            "in-bound code map still recycles"
        );

        for _ in 0..(MAX_RECYCLED_CACHING_DBS + 4) {
            CachingDatabase::new(Arc::new(CountingStore::default()), false)
                .into_caches_for_drop()
                .recycle_or_drop();
        }
        assert_eq!(
            caching_db_recycler().lock().unwrap().len(),
            MAX_RECYCLED_CACHING_DBS
        );
    }

    #[test]
    fn prefetch_codes_batched_bounded_enforces_hard_precheck_ceiling() -> Result<(), DatabaseError>
    {
        use std::collections::HashMap;
        use std::sync::atomic::AtomicUsize;

        struct BoundedCodeMockDb {
            codes: HashMap<H256, Code>,
            meta_override: HashMap<H256, u64>,
            code_loads: AtomicUsize,
            uncached_meta_calls: AtomicUsize,
        }

        impl Database for BoundedCodeMockDb {
            fn get_account_state(&self, _address: Address) -> Result<AccountState, DatabaseError> {
                Ok(AccountState::default())
            }
            fn get_storage_value(
                &self,
                _address: Address,
                _key: H256,
            ) -> Result<U256, DatabaseError> {
                Ok(U256::zero())
            }
            fn get_block_hash(&self, _block_number: u64) -> Result<H256, DatabaseError> {
                Ok(H256::zero())
            }
            fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
                Ok(ChainConfig::default())
            }
            fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
                self.code_loads.fetch_add(1, Ordering::Relaxed);
                Ok(self.codes.get(&code_hash).cloned().unwrap_or_default())
            }
            fn get_account_codes_batch(
                &self,
                code_hashes: &[H256],
            ) -> Result<Vec<Option<Code>>, DatabaseError> {
                self.code_loads
                    .fetch_add(code_hashes.len(), Ordering::Relaxed);
                Ok(code_hashes
                    .iter()
                    .map(|h| self.codes.get(h).cloned())
                    .collect())
            }
            fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
                self.uncached_meta_calls.fetch_add(1, Ordering::Relaxed);
                if let Some(&len) = self.meta_override.get(&code_hash) {
                    return Ok(CodeMetadata { length: len });
                }
                let len = self
                    .codes
                    .get(&code_hash)
                    .map_or(0, |c| u64::try_from(c.code().len()).unwrap_or(u64::MAX));
                Ok(CodeMetadata { length: len })
            }
        }

        // Case 1a & 1b: Oversized 64 KiB entry rejected BEFORE loading under 32 KiB cap,
        // BOTH with cached metadata AND WITHOUT priming metadata!
        let oversized_hash = H256::from_low_u64_be(1);
        for prime_meta in [true, false] {
            let mut map = HashMap::new();
            map.insert(
                oversized_hash,
                Code::from_bytecode(
                    Bytes::from(vec![0x00u8; 65_536]),
                    &ethrex_crypto::NativeCrypto,
                ),
            );
            let mock = Arc::new(BoundedCodeMockDb {
                codes: map,
                meta_override: HashMap::new(),
                code_loads: AtomicUsize::new(0),
                uncached_meta_calls: AtomicUsize::new(0),
            });
            let cache = CachingDatabase::new(mock.clone(), false);
            if prime_meta {
                let _ = cache.get_code_metadata(oversized_hash)?;
            }
            let (charged, attempted, _) =
                cache.prefetch_codes_batched_bounded(&[oversized_hash], false, 32_768)?;
            assert_eq!(charged, 0);
            assert_eq!(attempted, 1);
            assert_eq!(
                mock.code_loads.load(Ordering::Relaxed),
                0,
                "oversized entry must be rejected at pre-check BEFORE loading bytecode (prime_meta={prime_meta})"
            );
            assert!(!cache.read_code()?.contains_key(&oversized_hash));
            assert_eq!(cache.code_bytes.load(Ordering::Relaxed), 0);
        }

        // Case 2: Adversarial under-reported metadata (reports 10 bytes, actual is 64 KiB) under 32 KiB cap.
        // Pre-insert check rejects insertion AND saturates charged budget to cap so caller stops retrying.
        let mut meta_ov = HashMap::new();
        meta_ov.insert(oversized_hash, 10u64);
        let mut map2 = HashMap::new();
        map2.insert(
            oversized_hash,
            Code::from_bytecode(
                Bytes::from(vec![0x00u8; 65_536]),
                &ethrex_crypto::NativeCrypto,
            ),
        );
        let mock2 = Arc::new(BoundedCodeMockDb {
            codes: map2,
            meta_override: meta_ov,
            code_loads: AtomicUsize::new(0),
            uncached_meta_calls: AtomicUsize::new(0),
        });
        let cache2 = CachingDatabase::new(mock2, false);
        let _ = cache2.get_code_metadata(oversized_hash)?;
        let (charged2, _, _) =
            cache2.prefetch_codes_batched_bounded(&[oversized_hash], false, 32_768)?;
        assert_eq!(
            charged2, 32_768,
            "oversized load must exhaust caller budget"
        );
        assert!(!cache2.read_code()?.contains_key(&oversized_hash));
        assert_eq!(cache2.code_bytes.load(Ordering::Relaxed), 0);

        // Case 3: Exact 4 MiB boundary across:
        // - Uncached 65,536B Amsterdam max contracts (0 hidden metadata calls, 0 overshoot!)
        // - Cached 24,576B EIP-170 max contracts (0 overshoot!)
        // - Cached 22,772B padded boundary fixture (0 overshoot!)
        const CAP_4MIB: u64 = 4 * 1024 * 1024;
        for (logical_len, prime_meta) in [
            (65_536usize, false),
            (24_576usize, true),
            (22_772usize, true),
        ] {
            let mut map3 = HashMap::with_capacity(200);
            let mut hashes3 = Vec::with_capacity(200);
            for i in 1u64..=200 {
                let h = H256::from_low_u64_be(10_000u64.saturating_add(i));
                let mut bytes = vec![0x5bu8; logical_len];
                if let Some(first) = bytes.first_mut() {
                    *first = u8::try_from(i & 0xff).unwrap_or(0);
                }
                map3.insert(
                    h,
                    Code::from_bytecode(Bytes::from(bytes), &ethrex_crypto::NativeCrypto),
                );
                hashes3.push(h);
            }
            let mock3 = Arc::new(BoundedCodeMockDb {
                codes: map3,
                meta_override: HashMap::new(),
                code_loads: AtomicUsize::new(0),
                uncached_meta_calls: AtomicUsize::new(0),
            });
            let cache3 = CachingDatabase::new(mock3.clone(), false);
            if prime_meta {
                for &h in &hashes3 {
                    let _ = cache3.get_code_metadata(h)?;
                }
            }
            let meta_calls_before = mock3.uncached_meta_calls.load(Ordering::Relaxed);
            let mut total_charged = 0u64;
            for chunk in hashes3.chunks(16) {
                let rem = CAP_4MIB.saturating_sub(total_charged);
                if rem == 0 {
                    break;
                }
                let (c, _, _) = cache3.prefetch_codes_batched_bounded(chunk, false, rem)?;
                total_charged = total_charged.saturating_add(c);
                assert!(
                    total_charged <= CAP_4MIB,
                    "charged {total_charged} exceeded hard 4 MiB ceiling {CAP_4MIB}"
                );
            }
            assert_eq!(
                mock3.uncached_meta_calls.load(Ordering::Relaxed),
                meta_calls_before,
                "pre-check must never invoke uncached get_code_metadata"
            );
            let per_code_size = u64::try_from(
                Code::from_bytecode(
                    Bytes::from(vec![0x5bu8; logical_len]),
                    &ethrex_crypto::NativeCrypto,
                )
                .size(),
            )
            .unwrap_or(u64::MAX);
            let expected_fit = CAP_4MIB.checked_div(per_code_size).unwrap_or(0);
            let expected_fit_usize = usize::try_from(expected_fit).unwrap_or(0);
            assert!(expected_fit > 0);
            assert_eq!(total_charged, expected_fit.saturating_mul(per_code_size));
            assert!(total_charged <= CAP_4MIB);
            assert_eq!(
                mock3.code_loads.load(Ordering::Relaxed),
                expected_fit_usize,
                "first contract exceeding remaining 4 MiB ceiling must never be loaded (len={logical_len})"
            );
            assert_eq!(cache3.code_bytes.load(Ordering::Relaxed), total_charged);
            let c3 = cache3.read_code()?;
            if let Some(&h_last_fit) = hashes3.get(expected_fit_usize.saturating_sub(1)) {
                assert!(c3.contains_key(&h_last_fit));
            }
            if let Some(&h_first_over) = hashes3.get(expected_fit_usize) {
                assert!(!c3.contains_key(&h_first_over));
            }
        }

        // Case 4: Exercise Database trait default directly (uncached 64 KiB under 32 KiB cap -> 0 loads,
        // and multi-chunk 64 KiB Amsterdam under 200 KiB cap -> exact 2 loads, 0 overshoot).
        let h_a = H256::from_low_u64_be(9001);
        let h_b = H256::from_low_u64_be(9002);
        let h_c = H256::from_low_u64_be(9003);
        let mut map4 = HashMap::new();
        for &h in &[h_a, h_b, h_c] {
            map4.insert(
                h,
                Code::from_bytecode(
                    Bytes::from(vec![0x5bu8; 65_536]),
                    &ethrex_crypto::NativeCrypto,
                ),
            );
        }
        let mock4 = BoundedCodeMockDb {
            codes: map4,
            meta_override: HashMap::new(),
            code_loads: AtomicUsize::new(0),
            uncached_meta_calls: AtomicUsize::new(0),
        };
        let (c0, _, _) = Database::prefetch_codes_batched_bounded(&mock4, &[h_a], false, 32_768)?;
        assert_eq!(c0, 0);
        assert_eq!(mock4.code_loads.load(Ordering::Relaxed), 0);

        let (c2, _, _) =
            Database::prefetch_codes_batched_bounded(&mock4, &[h_a, h_b, h_c], false, 200_000)?;
        assert!(c2 <= 200_000);
        assert_eq!(mock4.code_loads.load(Ordering::Relaxed), 2);
        Ok(())
    }

    #[test]
    fn direct_flat_gating_respects_cold_bloom_and_flat_copied_entries() {
        // 1. Fresh DIRECT_FLAT cache: cold miss populates `cold_storage` + shard; subsequent
        //    read after flat eviction still hits the shard without re-reading `inner`.
        let store = Arc::new(CountingStore::default());
        let flat = Arc::new(FillingFlat::new());
        let cache = Arc::new(CachingDatabase::new(store.clone(), false));
        assert!(cache.attach_flat_state(flat.clone()));
        let direct = cache.direct_flat_view();

        let v1 = direct.get_storage_value(address(1), key(10)).unwrap();
        assert_eq!(store.plain_slot_reads.load(Ordering::Relaxed), 1);
        assert!(!cache.has_flat_copied_storage.load(Ordering::Acquire));

        // Evict flat completely: `cold_storage` Bloom is set, so `direct` still probes the
        // shard and avoids hitting `store` a second time.
        flat.slots.lock().unwrap().clear();
        let v2 = direct.get_storage_value(address(1), key(10)).unwrap();
        assert_eq!(v1, v2);
        assert_eq!(store.plain_slot_reads.load(Ordering::Relaxed), 1);

        // 2. Shared cache where `!DIRECT_FLAT` (e.g. mempool prewarmer) copied a flat hit
        //    into the shard: `has_flat_copied_*` flips true so `direct` still finds the entry
        //    even if `flat` subsequently evicts it.
        let store2 = Arc::new(CountingStore::default());
        let flat2 = Arc::new(FillingFlat::new());
        let warm_val = U256::from(0xCAFE_BABEu64);
        flat2
            .slots
            .lock()
            .unwrap()
            .insert((address(2), key(20)), warm_val);
        let cache2 = Arc::new(CachingDatabase::new(store2.clone(), false));
        assert!(cache2.attach_flat_state(flat2.clone()));
        let direct2 = cache2.direct_flat_view();

        assert_eq!(
            cache2.get_storage_value(address(2), key(20)).unwrap(),
            warm_val
        );
        assert!(cache2.has_flat_copied_storage.load(Ordering::Acquire));
        assert_eq!(store2.plain_slot_reads.load(Ordering::Relaxed), 0);

        flat2.slots.lock().unwrap().clear();
        assert_eq!(
            direct2.get_storage_value(address(2), key(20)).unwrap(),
            warm_val
        );
        assert_eq!(
            direct2.cached_storage_value(address(2), key(20)),
            Some(warm_val)
        );
        assert_eq!(store2.plain_slot_reads.load(Ordering::Relaxed), 0);
    }
}
