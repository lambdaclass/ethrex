//! Parent-pinned, authenticated, owned decoded trie-node handoff.
//!
//! Populated strictly off the block-import critical path (during the idle inter-slot
//! `MempoolPrewarmer` window) against a non-blocking, materialized parent snapshot
//! (`reaches_disk_root && !overlay_serves`). Every admitted node is cryptographically
//! authenticated (`keccak256(rlp) == expected_hash`) while the backend RLP slice is
//! borrowed before RLP decoding and insertion into a strictly bounded, sharded pure-memory
//! structure holding **zero** database snapshots, `TrieLayerCache` pins, or `Store` handles.
//!
//! During streaming merkleization for the exact matching `parent_state_root` (when
//! `!collect_witness && !overlay_serves`), [`HandoffTrieDB`] probes the sealed handoff via
//! non-blocking `try_lock`/`try_read` before [`TrieWrapper`], checking `(owner, path,
//! expected_hash)` and moving each prepared [`Node`] out once with `Arc::strong_count == 1`.
//! Any miss, hash mismatch, seal contention, or absence falls through immediately to
//! [`TrieWrapper`] (`layer -> overlay -> disk`), keeping the authoritative trie cascade,
//! tombstones, inline children, witness logger, and durable RLP untouched.

use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use ethrex_common::H256;
use ethrex_common::types::AccountState;
use ethrex_crypto::keccak::keccak_hash;
use ethrex_rlp::decode::RLPDecode;
use ethrex_trie::{Nibbles, Node, NodeHash, NodeRef, TrieDB, TrieError};
use rustc_hash::FxHashMap;

use crate::layering::TrieWrapper;

/// Standard per-slot cap on admitted decoded trie nodes (~2x a 45M+ mainnet block).
pub const MAX_PREWARM_HANDOFF_NODES: usize = 24_576;

/// Standard per-slot cap on estimated heap bytes retained by admitted decoded trie nodes,
/// including `Box<BranchNode>`, path slices, and hash-table slot overhead (~1.6 KiB/node at
/// `MAX_PREWARM_HANDOFF_NODES`).
pub const MAX_PREWARM_HANDOFF_BYTES: usize = 40 * 1024 * 1024;

/// Constrained-RAM (`<= 32 GiB`) per-slot cap on admitted decoded trie nodes.
/// Kept at the full 24,576-node / 40 MiB budget (+24 MiB over the previous 16 MiB cap, <0.1% of
/// 32 GiB RAM) so 32 GiB hosts do not truncate inter-slot trie warming prematurely.
pub const CONSTRAINED_PREWARM_HANDOFF_NODES: usize = MAX_PREWARM_HANDOFF_NODES;

/// Constrained-RAM (`<= 32 GiB`) per-slot cap on estimated heap bytes retained by admitted
/// decoded trie nodes.
pub const CONSTRAINED_PREWARM_HANDOFF_BYTES: usize = MAX_PREWARM_HANDOFF_BYTES;

/// Maximum nibble depth of an unprefixed Ethereum MPT node key (`0..=64` nibbles; flat-KV
/// leaf keys of length 65/131 and leaf terminator `16` / separator `17` are never admitted).
pub(crate) const MAX_HANDOFF_PATH_LEN: usize = 64;

/// Maximum BFS depth during speculative preparation (defensive guard against cyclic/corrupt
/// extensions; valid Ethereum paths are at most 64 nibbles deep).
pub(crate) const MAX_HANDOFF_BFS_LEVELS: usize = 68;

/// Maximum local recursion depth when following embedded `NodeHash::Inline` children.
const MAX_INLINE_DEPTH: usize = 8;

/// Result of attempting to admit a single authenticated decoded [`Node`] into a
/// [`PrewarmedTrieHandoff`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffInsertOutcome {
    Inserted,
    AlreadyPresent,
    Sealed,
    BudgetFull,
    InvalidPath,
}

/// Outcome of a speculative authenticated BFS preparation pass against a pinned parent root.
#[derive(Debug, Default, Clone)]
pub struct TrieHandoffOutcome {
    /// Number of newly admitted authenticated decoded nodes in this pass.
    pub admitted_nodes: usize,
    /// Accounts whose full state-trie path reached a proven terminal state cleanly.
    pub walked_accounts: Vec<ethrex_common::Address>,
    /// Storage slots whose account + storage-trie path reached a proven terminal state cleanly.
    pub walked_slots: Vec<(ethrex_common::Address, H256)>,
    /// `true` when the handoff hit its strict node or byte budget cap (not a backend error;
    /// callers should not schedule backend retries).
    pub budget_exhausted: bool,
    /// `true` when the handoff was already sealed by block import (not a backend error).
    pub sealed: bool,
    /// `true` iff every requested key completed cleanly without cancellation, deadline expiry,
    /// seal, budget exhaustion, hash mismatch, or backend read error.
    pub completed: bool,
}

type RootMap = FxHashMap<Option<H256>, (H256, Node)>;
type StateShardMap = FxHashMap<Box<[u8]>, (H256, Node)>;
type StorageAccountMap = FxHashMap<Box<[u8]>, (H256, Node)>;
type StorageShardMap = FxHashMap<H256, StorageAccountMap>;

/// Per-bucket wrapper carrying a lock-protected `closed` latch so sealing and consumer
/// observation establish a hard publication boundary without blocking block import.
struct SealedBucket<T> {
    closed: bool,
    map: T,
}

impl<T: Default> Default for SealedBucket<T> {
    fn default() -> Self {
        Self {
            closed: false,
            map: T::default(),
        }
    }
}

/// Cache-line-padded wrapper (64-byte alignment) preventing false sharing across the 16
/// shard locks when all 16 Merkle workers consume decoded nodes concurrently.
#[repr(align(64))]
struct CachePadded<T>(T);

impl<T: Default> Default for CachePadded<T> {
    fn default() -> Self {
        Self(T::default())
    }
}

#[inline]
fn root_bucket(owner: Option<H256>) -> usize {
    owner.map_or(0, |h| usize::from(h.0[0] >> 4))
}

/// Pure-memory, sharded, parent-pinned container of cryptographically authenticated decoded
/// [`Node`]s handed off from `MempoolPrewarmer` to streaming merkleization.
///
/// Holds **zero** RocksDB snapshots, `StorageReadView` handles, `TrieLayerCache` pins, or
/// `Store` references, so offloading `Arc<PrewarmedTrieHandoff>` to a background drop queue
/// frees 100% of remaining maps/nodes off the critical path without retaining DB resources.
pub struct PrewarmedTrieHandoff {
    parent_state_root: H256,
    sealed: Arc<AtomicBool>,
    /// Buckets that were lock-contended when `seal()` ran are permanently disqualified for
    /// consumer reads so a producer paused after its under-lock seal check can never publish
    /// a consumer-visible node after `seal()` returns, without ever blocking `seal()`.
    disqualified_roots_mask: AtomicU16,
    disqualified_state_mask: AtomicU16,
    disqualified_storage_mask: AtomicU16,
    nodes_used: AtomicUsize,
    state_nodes: AtomicUsize,
    storage_nodes: AtomicUsize,
    bytes_used: AtomicUsize,
    /// Latched once any admission hits `HandoffInsertOutcome::BudgetFull` so `has_budget()`
    /// stops returning `true` when `bytes_used` sits slightly below `max_bytes` (e.g. `40,959 /
    /// 40,960 KiB`), stopping further trie-handoff sweeps cleanly without issuing wasted RocksDB
    /// reads.
    budget_exhausted: AtomicBool,
    max_nodes: usize,
    max_bytes: usize,
    /// Lock-free 16,384-bit (2 KiB, k=3 probes) Bloom filter of storage owners that have at
    /// least one admitted node (root or depth `>= 1`). Keeps false-positive rate `< 0.5%` up
    /// to 1,024 distinct warmed contracts while letting uncovered storage tries skip
    /// [`HandoffTrieDB`] in O(1) without touching any lock.
    storage_owner_bloom: Box<[AtomicU64; 256]>,
    /// Depth-0 root nodes (`path == ""`) keyed by `owner` (`None` = state trie in bucket 0,
    /// `Some(hashed_account)` = storage trie sharded by `hashed_account[0] >> 4`). Cache-line
    /// padded and sharded 16-way to eliminate cross-core `RwLock` contention on 16+ threads.
    roots: [CachePadded<RwLock<SealedBucket<RootMap>>>; 16],
    /// State-trie nodes at depth `>= 1` (`owner == None`), sharded by `path[0]` (`0..16`),
    /// matching Merkle shard ownership 1-to-1.
    state_shards: [CachePadded<RwLock<SealedBucket<StateShardMap>>>; 16],
    /// Storage-trie nodes at depth `>= 1` (`owner == Some(hashed_account)`), sharded by
    /// `path[0]` (`0..16`) with per-account inner maps. `RwLock` allows concurrent local
    /// storage tries (`destructive == false`) to share read access across all 16 cores while
    /// sharded workers (`destructive == true`) move owned nodes via `try_write()` with an
    /// immediate `try_read()` clone fallback instead of falling through to disk on contention.
    storage_shards: [CachePadded<RwLock<SealedBucket<StorageShardMap>>>; 16],
    #[cfg(test)]
    test_hits: AtomicUsize,
    #[cfg(test)]
    test_misses: AtomicUsize,
    #[cfg(test)]
    test_mismatches: AtomicUsize,
}

impl std::fmt::Debug for PrewarmedTrieHandoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrewarmedTrieHandoff")
            .field("parent_state_root", &self.parent_state_root)
            .field("sealed", &self.sealed.load(Ordering::Relaxed))
            .field("nodes_used", &self.nodes_used.load(Ordering::Relaxed))
            .field("bytes_used", &self.bytes_used.load(Ordering::Relaxed))
            .field("max_nodes", &self.max_nodes)
            .field("max_bytes", &self.max_bytes)
            .finish()
    }
}

#[inline]
fn alloc_size_bound(bytes: usize) -> usize {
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

/// Returns the exact `hashbrown` bucket count corresponding to a logical `capacity`.
#[inline]
fn map_buckets(capacity: usize) -> usize {
    if capacity == 0 {
        0
    } else if capacity <= 3 {
        4
    } else {
        // hashbrown sets capacity = buckets - buckets / 8 = buckets * 7 / 8 for buckets >= 8:
        // cap 7 -> 8 buckets, cap 14 -> 16 buckets, cap 28 -> 32 buckets.
        (capacity.saturating_mul(8) / 7)
            .checked_next_power_of_two()
            .unwrap_or(usize::MAX)
            .max(8)
    }
}

#[inline]
fn buckets_table_bytes<K, V>(buckets: usize) -> usize {
    if buckets == 0 {
        return 0;
    }
    let entry_bytes = std::mem::size_of::<(K, V)>();
    // Entry array + 1 control byte per bucket + 16-byte SIMD group width.
    let raw = buckets
        .saturating_mul(entry_bytes.saturating_add(1))
        .saturating_add(16);
    alloc_size_bound(raw)
}

/// Conservative upper bound on the backing allocation bytes of a `hashbrown`-backed
/// `FxHashMap<K, V>` at the given logical `capacity`.
#[inline]
fn map_table_bytes<K, V>(capacity: usize) -> usize {
    buckets_table_bytes::<K, V>(map_buckets(capacity))
}

/// Exact projected backing-table growth delta in bytes if one new entry is inserted into a
/// `FxHashMap<K, V>` currently at `(len, capacity)` (0 -> 4 buckets, else 2x buckets).
#[inline]
fn projected_table_growth_bytes<K, V>(len: usize, capacity: usize) -> usize {
    if len < capacity {
        return 0;
    }
    let old_buckets = map_buckets(capacity);
    let next_buckets = if old_buckets == 0 {
        4
    } else {
        old_buckets.saturating_mul(2)
    };
    buckets_table_bytes::<K, V>(next_buckets)
        .saturating_sub(buckets_table_bytes::<K, V>(old_buckets))
}

#[inline]
fn owner_bloom_indices(owner: H256) -> [(usize, u64); 3] {
    let b = owner.0;
    let w0 = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
    let w1 = u64::from_be_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]);
    let w2 = u64::from_be_bytes([b[16], b[17], b[18], b[19], b[20], b[21], b[22], b[23]]);
    let w3 = u64::from_be_bytes([b[24], b[25], b[26], b[27], b[28], b[29], b[30], b[31]]);
    let mut x = w0 ^ w1.rotate_left(13) ^ w2.rotate_left(29) ^ w3.rotate_left(47);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    let h1 = (x as usize) & 16_383;
    let h2 = ((x >> 16) as usize) & 16_383;
    let h3 = ((x >> 32) as usize) & 16_383;
    [
        (h1 >> 6, 1u64 << (h1 & 63)),
        (h2 >> 6, 1u64 << (h2 & 63)),
        (h3 >> 6, 1u64 << (h3 & 63)),
    ]
}

#[inline]
fn is_valid_shard_path(path: &[u8]) -> bool {
    !path.is_empty() && path.len() <= MAX_HANDOFF_PATH_LEN && path.iter().all(|&n| n < 16)
}

impl PrewarmedTrieHandoff {
    /// Creates an empty handoff container scoped to `parent_state_root` with explicit strict
    /// node and heap-byte ceilings.
    pub fn with_limits(parent_state_root: H256, max_nodes: usize, max_bytes: usize) -> Self {
        Self {
            parent_state_root,
            sealed: Arc::new(AtomicBool::new(false)),
            disqualified_roots_mask: AtomicU16::new(0),
            disqualified_state_mask: AtomicU16::new(0),
            disqualified_storage_mask: AtomicU16::new(0),
            nodes_used: AtomicUsize::new(0),
            state_nodes: AtomicUsize::new(0),
            storage_nodes: AtomicUsize::new(0),
            bytes_used: AtomicUsize::new(0),
            budget_exhausted: AtomicBool::new(false),
            max_nodes,
            max_bytes,
            storage_owner_bloom: Box::new(std::array::from_fn(|_| AtomicU64::new(0))),
            roots: std::array::from_fn(|_| CachePadded(RwLock::new(SealedBucket::default()))),
            state_shards: std::array::from_fn(|_| {
                CachePadded(RwLock::new(SealedBucket::default()))
            }),
            storage_shards: std::array::from_fn(|_| {
                CachePadded(RwLock::new(SealedBucket::default()))
            }),
            #[cfg(test)]
            test_hits: AtomicUsize::new(0),
            #[cfg(test)]
            test_misses: AtomicUsize::new(0),
            #[cfg(test)]
            test_mismatches: AtomicUsize::new(0),
        }
    }

    /// Creates an empty handoff container sized for the current host memory class.
    pub fn for_host(parent_state_root: H256, constrained_memory: bool) -> Self {
        if constrained_memory {
            Self::with_limits(
                parent_state_root,
                CONSTRAINED_PREWARM_HANDOFF_NODES,
                CONSTRAINED_PREWARM_HANDOFF_BYTES,
            )
        } else {
            Self::with_limits(
                parent_state_root,
                MAX_PREWARM_HANDOFF_NODES,
                MAX_PREWARM_HANDOFF_BYTES,
            )
        }
    }

    #[inline]
    pub fn parent_state_root(&self) -> H256 {
        self.parent_state_root
    }

    /// Returns a clone of the shared seal flag so speculative read jobs in `Store` abort
    /// immediately once block import seals this handoff.
    #[inline]
    pub(crate) fn sealed_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.sealed)
    }

    /// Seals this handoff for consumption without blocking block import.
    ///
    /// Sets the global seal flag with `SeqCst` ordering and non-blockingly closes every
    /// uncontended bucket (`try_write` / `try_lock`). Any bucket currently lock-contended by a
    /// finishing producer is permanently disqualified in the corresponding atomic mask so no
    /// post-`seal()` insertion can ever become visible to consumers.
    pub fn seal(&self) {
        self.sealed.store(true, Ordering::SeqCst);
        let mut bad_roots = 0u16;
        for (i, shard) in self.roots.iter().enumerate() {
            if let Ok(mut guard) = shard.0.try_write() {
                guard.closed = true;
            } else {
                bad_roots |= 1u16 << i;
            }
        }
        if bad_roots != 0 {
            self.disqualified_roots_mask
                .fetch_or(bad_roots, Ordering::Release);
        }
        let mut bad_state = 0u16;
        for (i, shard) in self.state_shards.iter().enumerate() {
            if let Ok(mut guard) = shard.0.try_write() {
                guard.closed = true;
            } else {
                bad_state |= 1u16 << i;
            }
        }
        if bad_state != 0 {
            self.disqualified_state_mask
                .fetch_or(bad_state, Ordering::Release);
        }
        let mut bad_storage = 0u16;
        for (i, shard) in self.storage_shards.iter().enumerate() {
            if let Ok(mut guard) = shard.0.try_write() {
                guard.closed = true;
            } else {
                bad_storage |= 1u16 << i;
            }
        }
        if bad_storage != 0 {
            self.disqualified_storage_mask
                .fetch_or(bad_storage, Ordering::Release);
        }
    }

    #[inline]
    fn is_root_disqualified(&self, rbucket: usize) -> bool {
        (self.disqualified_roots_mask.load(Ordering::Acquire) & (1u16 << rbucket)) != 0
    }

    #[inline]
    fn is_bucket_disqualified(&self, owner: Option<H256>, bucket: usize) -> bool {
        let bit = 1u16 << bucket;
        match owner {
            None => (self.disqualified_state_mask.load(Ordering::Acquire) & bit) != 0,
            Some(_) => (self.disqualified_storage_mask.load(Ordering::Acquire) & bit) != 0,
        }
    }

    #[inline]
    pub fn is_sealed(&self) -> bool {
        self.sealed.load(Ordering::Acquire)
    }

    #[inline]
    pub fn nodes_used(&self) -> usize {
        self.nodes_used.load(Ordering::Acquire)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.nodes_used.load(Ordering::Acquire) == 0
    }

    #[inline]
    pub fn has_state_nodes(&self) -> bool {
        self.state_nodes.load(Ordering::Acquire) > 0
    }

    #[inline]
    pub fn may_have_storage_owner(&self, owner: H256) -> bool {
        if self.storage_nodes.load(Ordering::Acquire) == 0 {
            return false;
        }
        for (w, b) in owner_bloom_indices(owner) {
            if (self.storage_owner_bloom[w].load(Ordering::Acquire) & b) == 0 {
                return false;
            }
        }
        true
    }

    #[inline]
    fn record_owner_admitted(&self, owner: Option<H256>) {
        match owner {
            None => {
                self.state_nodes.fetch_add(1, Ordering::Release);
            }
            Some(acct) => {
                for (w, b) in owner_bloom_indices(acct) {
                    self.storage_owner_bloom[w].fetch_or(b, Ordering::Release);
                }
                self.storage_nodes.fetch_add(1, Ordering::Release);
            }
        }
    }

    /// Conservative upper bound on heap bytes retained by this handoff (including backing
    /// hash-table capacity, `Box<BranchNode>`, path slices, and leaf/extension buffers).
    #[inline]
    pub fn estimated_bytes(&self) -> usize {
        self.bytes_used.load(Ordering::Acquire)
    }

    #[inline]
    pub fn has_budget(&self) -> bool {
        !self.budget_exhausted.load(Ordering::Acquire)
            && self.nodes_used.load(Ordering::Relaxed) < self.max_nodes
            && self.bytes_used.load(Ordering::Relaxed) < self.max_bytes
    }

    #[cfg(test)]
    pub fn test_stats(&self) -> (usize, usize, usize) {
        (
            self.test_hits.load(Ordering::Relaxed),
            self.test_misses.load(Ordering::Relaxed),
            self.test_mismatches.load(Ordering::Relaxed),
        )
    }

    /// Heap bytes owned by `node` outside its inline `size_of::<Node>()` footprint (which is
    /// already accounted for inside the containing hash table's `(K, V)` slot array).
    #[inline]
    fn estimate_node_heap_bytes(node: &Node) -> Option<usize> {
        let total = node.estimated_in_memory_bytes()?;
        Some(total.saturating_sub(std::mem::size_of::<Node>()))
    }

    fn try_reserve_budget(&self, add_bytes: usize) -> bool {
        let mut cur_nodes = self.nodes_used.load(Ordering::Acquire);
        loop {
            let Some(next) = cur_nodes.checked_add(1).filter(|&n| n <= self.max_nodes) else {
                self.budget_exhausted.store(true, Ordering::Release);
                return false;
            };
            match self.nodes_used.compare_exchange_weak(
                cur_nodes,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => cur_nodes = actual,
            }
        }
        let mut cur_bytes = self.bytes_used.load(Ordering::Acquire);
        loop {
            let Some(next) = cur_bytes
                .checked_add(add_bytes)
                .filter(|&b| b <= self.max_bytes)
            else {
                self.nodes_used.fetch_sub(1, Ordering::AcqRel);
                self.budget_exhausted.store(true, Ordering::Release);
                return false;
            };
            match self.bytes_used.compare_exchange_weak(
                cur_bytes,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => cur_bytes = actual,
            }
        }
    }

    /// Reconciles actual post-insert table capacity against the pre-reserved projection.
    #[inline]
    fn reconcile_table_bytes(&self, projected_growth: usize, actual_growth: usize) {
        if projected_growth > actual_growth {
            self.bytes_used
                .fetch_sub(projected_growth - actual_growth, Ordering::AcqRel);
        } else if actual_growth > projected_growth {
            self.bytes_used
                .fetch_add(actual_growth - projected_growth, Ordering::AcqRel);
        }
    }

    /// Admits an authenticated depth-0 root node (`path == ""`) for `owner`.
    pub(crate) fn insert_root(
        &self,
        owner: Option<H256>,
        auth_node: AuthenticatedDecodedNode,
    ) -> HandoffInsertOutcome {
        if self.is_sealed() {
            return HandoffInsertOutcome::Sealed;
        }
        let Some(node_heap) = Self::estimate_node_heap_bytes(&auth_node.node) else {
            return HandoffInsertOutcome::BudgetFull;
        };
        let rbucket = root_bucket(owner);
        let Ok(mut guard) = self.roots[rbucket].0.write() else {
            return HandoffInsertOutcome::Sealed;
        };
        if guard.closed || self.sealed.load(Ordering::SeqCst) {
            guard.closed = true;
            return HandoffInsertOutcome::Sealed;
        }
        if guard.map.contains_key(&owner) {
            return HandoffInsertOutcome::AlreadyPresent;
        }
        let old_cap = guard.map.capacity();
        let projected_growth =
            projected_table_growth_bytes::<Option<H256>, (H256, Node)>(guard.map.len(), old_cap);
        let Some(cost) = node_heap.checked_add(projected_growth) else {
            return HandoffInsertOutcome::BudgetFull;
        };
        if !self.try_reserve_budget(cost) {
            return HandoffInsertOutcome::BudgetFull;
        }
        let old_table = map_table_bytes::<Option<H256>, (H256, Node)>(old_cap);
        guard
            .map
            .insert(owner, (auth_node.expected_hash, auth_node.node));
        let actual_growth = map_table_bytes::<Option<H256>, (H256, Node)>(guard.map.capacity())
            .saturating_sub(old_table);
        self.reconcile_table_bytes(projected_growth, actual_growth);
        self.record_owner_admitted(owner);
        drop(guard);
        HandoffInsertOutcome::Inserted
    }

    /// Admits an authenticated state-trie or storage-trie node at unprefixed `path` (depth
    /// `0..=64`, all nibbles `< 16`).
    pub(crate) fn insert_node(
        &self,
        owner: Option<H256>,
        path: &[u8],
        auth_node: AuthenticatedDecodedNode,
    ) -> HandoffInsertOutcome {
        self.insert_node_with_hooks(owner, path, auth_node, || {}, || {})
    }

    /// Internal admission path with optional hooks (before bucket lock and after the
    /// under-lock seal check) for deterministic concurrency tests.
    fn insert_node_with_hooks(
        &self,
        owner: Option<H256>,
        path: &[u8],
        auth_node: AuthenticatedDecodedNode,
        before_lock: impl FnOnce(),
        after_under_lock_check: impl FnOnce(),
    ) -> HandoffInsertOutcome {
        if path.is_empty() {
            before_lock();
            return self.insert_root(owner, auth_node);
        }
        if !is_valid_shard_path(path) {
            return HandoffInsertOutcome::InvalidPath;
        }
        if self.is_sealed() {
            return HandoffInsertOutcome::Sealed;
        }
        let Some(node_heap) = Self::estimate_node_heap_bytes(&auth_node.node) else {
            return HandoffInsertOutcome::BudgetFull;
        };
        let path_heap = alloc_size_bound(path.len());
        let Some(base_heap) = node_heap.checked_add(path_heap) else {
            return HandoffInsertOutcome::BudgetFull;
        };
        before_lock();
        let bucket = usize::from(path[0]);
        match owner {
            None => {
                let Ok(mut guard) = self.state_shards[bucket].0.write() else {
                    return HandoffInsertOutcome::Sealed;
                };
                if guard.closed || self.sealed.load(Ordering::SeqCst) {
                    guard.closed = true;
                    return HandoffInsertOutcome::Sealed;
                }
                after_under_lock_check();
                if guard.map.contains_key(path) {
                    return HandoffInsertOutcome::AlreadyPresent;
                }
                let old_cap = guard.map.capacity();
                let projected_growth = projected_table_growth_bytes::<Box<[u8]>, (H256, Node)>(
                    guard.map.len(),
                    old_cap,
                );
                let Some(cost) = base_heap.checked_add(projected_growth) else {
                    return HandoffInsertOutcome::BudgetFull;
                };
                if !self.try_reserve_budget(cost) {
                    return HandoffInsertOutcome::BudgetFull;
                }
                let old_table = map_table_bytes::<Box<[u8]>, (H256, Node)>(old_cap);
                guard.map.insert(
                    path.to_vec().into_boxed_slice(),
                    (auth_node.expected_hash, auth_node.node),
                );
                let actual_growth =
                    map_table_bytes::<Box<[u8]>, (H256, Node)>(guard.map.capacity())
                        .saturating_sub(old_table);
                self.reconcile_table_bytes(projected_growth, actual_growth);
                self.record_owner_admitted(None);
                drop(guard);
                HandoffInsertOutcome::Inserted
            }
            Some(acct) => {
                let Ok(mut guard) = self.storage_shards[bucket].0.write() else {
                    return HandoffInsertOutcome::Sealed;
                };
                if guard.closed || self.sealed.load(Ordering::SeqCst) {
                    guard.closed = true;
                    return HandoffInsertOutcome::Sealed;
                }
                after_under_lock_check();
                let outer_old_cap = guard.map.capacity();
                let outer_old_table = map_table_bytes::<H256, StorageAccountMap>(outer_old_cap);
                let (projected_outer, projected_inner, inner_old_table) =
                    if let Some(acct_map) = guard.map.get(&acct) {
                        if acct_map.contains_key(path) {
                            return HandoffInsertOutcome::AlreadyPresent;
                        }
                        let icap = acct_map.capacity();
                        (
                            0usize,
                            projected_table_growth_bytes::<Box<[u8]>, (H256, Node)>(
                                acct_map.len(),
                                icap,
                            ),
                            map_table_bytes::<Box<[u8]>, (H256, Node)>(icap),
                        )
                    } else {
                        (
                            projected_table_growth_bytes::<H256, StorageAccountMap>(
                                guard.map.len(),
                                outer_old_cap,
                            ),
                            projected_table_growth_bytes::<Box<[u8]>, (H256, Node)>(0, 0),
                            0usize,
                        )
                    };
                let Some(projected_growth) = projected_outer.checked_add(projected_inner) else {
                    return HandoffInsertOutcome::BudgetFull;
                };
                let Some(cost) = base_heap.checked_add(projected_growth) else {
                    return HandoffInsertOutcome::BudgetFull;
                };
                if !self.try_reserve_budget(cost) {
                    return HandoffInsertOutcome::BudgetFull;
                }
                let acct_map = guard.map.entry(acct).or_default();
                acct_map.insert(
                    path.to_vec().into_boxed_slice(),
                    (auth_node.expected_hash, auth_node.node),
                );
                let inner_new_table =
                    map_table_bytes::<Box<[u8]>, (H256, Node)>(acct_map.capacity());
                let outer_new_table =
                    map_table_bytes::<H256, StorageAccountMap>(guard.map.capacity());
                let actual_growth = outer_new_table
                    .saturating_sub(outer_old_table)
                    .saturating_add(inner_new_table.saturating_sub(inner_old_table));
                self.reconcile_table_bytes(projected_growth, actual_growth);
                self.record_owner_admitted(Some(acct));
                drop(guard);
                HandoffInsertOutcome::Inserted
            }
        }
    }

    /// Producer-side read-only peek so later delta ticks in the same slot reuse already
    /// authenticated upper-trie branches without re-reading RocksDB or `TrieLayerCache`.
    pub(crate) fn with_present_node<R>(
        &self,
        owner: Option<H256>,
        path: &[u8],
        expected_hash: H256,
        f: impl FnOnce(&Node) -> R,
    ) -> Option<R> {
        if path.is_empty() {
            let guard = self.roots[root_bucket(owner)].0.read().ok()?;
            let (stored_hash, node) = guard.map.get(&owner)?;
            return (*stored_hash == expected_hash).then(|| f(node));
        }
        if !is_valid_shard_path(path) {
            return None;
        }
        let bucket = usize::from(path[0]);
        match owner {
            None => {
                let guard = self.state_shards[bucket].0.read().ok()?;
                let (stored_hash, node) = guard.map.get(path)?;
                (*stored_hash == expected_hash).then(|| f(node))
            }
            Some(acct) => {
                let guard = self.storage_shards[bucket].0.read().ok()?;
                let (stored_hash, node) = guard.map.get(&acct)?.get(path)?;
                (*stored_hash == expected_hash).then(|| f(node))
            }
        }
    }

    /// Non-blocking consumer lookup for a single `(owner, path, expected_hash)`.
    ///
    /// Uses `try_read` / `try_lock` so an overlapping prewarmer writer can never stall
    /// block import; contention falls through immediately to `TrieWrapper`.
    /// When `destructive == true` and `path` is depth `>= 1`, moves the owned [`Node`] out
    /// of the shard map (zero cloning, `Arc::strong_count == 1`). Depth-0 roots are cloned
    /// so all shards can open the same root.
    pub fn take_or_clone_node(
        &self,
        owner: Option<H256>,
        path: &[u8],
        expected_hash: H256,
        destructive: bool,
    ) -> Option<Node> {
        if path.is_empty() {
            let rbucket = root_bucket(owner);
            if self.is_root_disqualified(rbucket) {
                #[cfg(test)]
                self.test_misses.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            let Ok(guard) = self.roots[rbucket].0.try_read() else {
                #[cfg(test)]
                self.test_misses.fetch_add(1, Ordering::Relaxed);
                return None;
            };
            if self.is_root_disqualified(rbucket) {
                #[cfg(test)]
                self.test_misses.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            let Some((stored_hash, node)) = guard.map.get(&owner) else {
                #[cfg(test)]
                self.test_misses.fetch_add(1, Ordering::Relaxed);
                return None;
            };
            if *stored_hash != expected_hash {
                #[cfg(test)]
                self.test_mismatches.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            #[cfg(test)]
            self.test_hits.fetch_add(1, Ordering::Relaxed);
            return Some(node.clone());
        }
        if !is_valid_shard_path(path) {
            #[cfg(test)]
            self.test_misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let bucket = usize::from(path[0]);
        if self.is_bucket_disqualified(owner, bucket) {
            #[cfg(test)]
            self.test_misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        match owner {
            None => {
                if destructive && let Ok(mut guard) = self.state_shards[bucket].0.try_write() {
                    if self.is_bucket_disqualified(owner, bucket) {
                        #[cfg(test)]
                        self.test_misses.fetch_add(1, Ordering::Relaxed);
                        return None;
                    }
                    if self.is_sealed() {
                        guard.closed = true;
                    }
                    let Some((stored_hash, _)) = guard.map.get(path) else {
                        #[cfg(test)]
                        self.test_misses.fetch_add(1, Ordering::Relaxed);
                        return None;
                    };
                    if *stored_hash != expected_hash {
                        #[cfg(test)]
                        self.test_mismatches.fetch_add(1, Ordering::Relaxed);
                        return None;
                    }
                    #[cfg(test)]
                    self.test_hits.fetch_add(1, Ordering::Relaxed);
                    return guard.map.remove(path).map(|(_, n)| n);
                }
                let Ok(guard) = self.state_shards[bucket].0.try_read() else {
                    #[cfg(test)]
                    self.test_misses.fetch_add(1, Ordering::Relaxed);
                    return None;
                };
                if self.is_bucket_disqualified(owner, bucket) {
                    #[cfg(test)]
                    self.test_misses.fetch_add(1, Ordering::Relaxed);
                    return None;
                }
                let Some((stored_hash, node)) = guard.map.get(path) else {
                    #[cfg(test)]
                    self.test_misses.fetch_add(1, Ordering::Relaxed);
                    return None;
                };
                if *stored_hash != expected_hash {
                    #[cfg(test)]
                    self.test_mismatches.fetch_add(1, Ordering::Relaxed);
                    return None;
                }
                #[cfg(test)]
                self.test_hits.fetch_add(1, Ordering::Relaxed);
                Some(node.clone())
            }
            Some(acct) => {
                if destructive && let Ok(mut guard) = self.storage_shards[bucket].0.try_write() {
                    if self.is_bucket_disqualified(owner, bucket) {
                        #[cfg(test)]
                        self.test_misses.fetch_add(1, Ordering::Relaxed);
                        return None;
                    }
                    if self.is_sealed() {
                        guard.closed = true;
                    }
                    let Some(acct_map) = guard.map.get_mut(&acct) else {
                        #[cfg(test)]
                        self.test_misses.fetch_add(1, Ordering::Relaxed);
                        return None;
                    };
                    let Some((stored_hash, _)) = acct_map.get(path) else {
                        #[cfg(test)]
                        self.test_misses.fetch_add(1, Ordering::Relaxed);
                        return None;
                    };
                    if *stored_hash != expected_hash {
                        #[cfg(test)]
                        self.test_mismatches.fetch_add(1, Ordering::Relaxed);
                        return None;
                    }
                    #[cfg(test)]
                    self.test_hits.fetch_add(1, Ordering::Relaxed);
                    return acct_map.remove(path).map(|(_, n)| n);
                }
                let Ok(guard) = self.storage_shards[bucket].0.try_read() else {
                    #[cfg(test)]
                    self.test_misses.fetch_add(1, Ordering::Relaxed);
                    return None;
                };
                if self.is_bucket_disqualified(owner, bucket) {
                    #[cfg(test)]
                    self.test_misses.fetch_add(1, Ordering::Relaxed);
                    return None;
                }
                let Some(acct_map) = guard.map.get(&acct) else {
                    #[cfg(test)]
                    self.test_misses.fetch_add(1, Ordering::Relaxed);
                    return None;
                };
                let Some((stored_hash, node)) = acct_map.get(path) else {
                    #[cfg(test)]
                    self.test_misses.fetch_add(1, Ordering::Relaxed);
                    return None;
                };
                if *stored_hash != expected_hash {
                    #[cfg(test)]
                    self.test_mismatches.fetch_add(1, Ordering::Relaxed);
                    return None;
                }
                #[cfg(test)]
                self.test_hits.fetch_add(1, Ordering::Relaxed);
                Some(node.clone())
            }
        }
    }

    /// Batched, non-blocking consumer lookup for `keys`, grouping by shard bucket so sharded
    /// `prefetch_sorted` batches acquire at most one uncontended `try_lock` per BFS level and
    /// probe each storage account map once per bucket.
    ///
    /// Returns `None` without allocating a hits vector when zero keys matched (fast all-miss
    /// fallback). Otherwise returns `Some(hits)` with `hits.len() == keys.len()`.
    pub fn take_or_clone_batch(
        &self,
        owner: Option<H256>,
        keys: &[(Nibbles, H256)],
        destructive: bool,
    ) -> Option<Vec<Option<Node>>> {
        self.take_or_clone_batch_inner(owner, keys, destructive)
    }

    pub(crate) fn take_or_clone_batch_slices(
        &self,
        owner: Option<H256>,
        keys: &[(&[u8], H256)],
        destructive: bool,
    ) -> Option<Vec<Option<Node>>> {
        self.take_or_clone_batch_inner(owner, keys, destructive)
    }

    fn take_or_clone_batch_inner<P: AsRef<[u8]>>(
        &self,
        owner: Option<H256>,
        keys: &[(P, H256)],
        destructive: bool,
    ) -> Option<Vec<Option<Node>>> {
        if keys.is_empty() {
            return None;
        }
        // Single pass computes `any_root`, `bucket_mask`, and whether all keys are valid paths
        // in one single shard bucket (order-independent!).
        let mut any_root = false;
        let mut any_invalid = false;
        let mut bucket_mask = 0u16;
        for (path, _) in keys {
            let slice = path.as_ref();
            if slice.is_empty() {
                any_root = true;
            } else if is_valid_shard_path(slice) {
                bucket_mask |= 1u16 << slice[0];
            } else {
                any_invalid = true;
            }
        }

        let mut out: Option<Vec<Option<Node>>> = None;

        if !any_root && !any_invalid && bucket_mask.count_ones() == 1 {
            let bucket = bucket_mask.trailing_zeros() as usize;
            self.take_or_clone_single_bucket(owner, bucket, keys, destructive, &mut out);
            return out;
        }

        let rbucket = root_bucket(owner);
        if any_root
            && !self.is_root_disqualified(rbucket)
            && let Ok(guard) = self.roots[rbucket].0.try_read()
            && !self.is_root_disqualified(rbucket)
            && let Some((stored_hash, node)) = guard.map.get(&owner)
        {
            for (idx, (path, expected_hash)) in keys.iter().enumerate() {
                if path.as_ref().is_empty() {
                    if *stored_hash == *expected_hash {
                        #[cfg(test)]
                        self.test_hits.fetch_add(1, Ordering::Relaxed);
                        out.get_or_insert_with(|| vec![None; keys.len()])[idx] = Some(node.clone());
                    } else {
                        #[cfg(test)]
                        self.test_mismatches.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }

        let mut rem_mask = bucket_mask;
        while rem_mask != 0 {
            let bucket = rem_mask.trailing_zeros() as usize;
            rem_mask &= rem_mask - 1;
            self.take_or_clone_bucket_filtered(owner, bucket, keys, destructive, &mut out);
        }

        #[cfg(test)]
        {
            let misses = match &out {
                Some(v) => v.iter().filter(|n| n.is_none()).count(),
                None => keys.len(),
            };
            if misses > 0 {
                self.test_misses.fetch_add(misses, Ordering::Relaxed);
            }
        }
        out
    }

    fn take_or_clone_single_bucket<P: AsRef<[u8]>>(
        &self,
        owner: Option<H256>,
        bucket: usize,
        keys: &[(P, H256)],
        destructive: bool,
        out: &mut Option<Vec<Option<Node>>>,
    ) {
        let len = keys.len();
        if self.is_bucket_disqualified(owner, bucket) {
            #[cfg(test)]
            self.test_misses.fetch_add(len, Ordering::Relaxed);
            return;
        }
        match owner {
            None => {
                if destructive && let Ok(mut guard) = self.state_shards[bucket].0.try_write() {
                    if self.is_bucket_disqualified(owner, bucket) {
                        #[cfg(test)]
                        self.test_misses.fetch_add(len, Ordering::Relaxed);
                        return;
                    }
                    if self.is_sealed() {
                        guard.closed = true;
                    }
                    if guard.map.is_empty() {
                        #[cfg(test)]
                        self.test_misses.fetch_add(len, Ordering::Relaxed);
                        return;
                    }
                    for (idx, (path, expected_hash)) in keys.iter().enumerate() {
                        let slice = path.as_ref();
                        match guard.map.get(slice) {
                            Some((stored_hash, _)) if *stored_hash == *expected_hash => {
                                #[cfg(test)]
                                self.test_hits.fetch_add(1, Ordering::Relaxed);
                                if let Some((_, node)) = guard.map.remove(slice) {
                                    out.get_or_insert_with(|| vec![None; len])[idx] = Some(node);
                                }
                            }
                            Some(_) => {
                                #[cfg(test)]
                                self.test_mismatches.fetch_add(1, Ordering::Relaxed);
                            }
                            None => {
                                #[cfg(test)]
                                self.test_misses.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                    return;
                }
                let Ok(guard) = self.state_shards[bucket].0.try_read() else {
                    #[cfg(test)]
                    self.test_misses.fetch_add(len, Ordering::Relaxed);
                    return;
                };
                if self.is_bucket_disqualified(owner, bucket) {
                    #[cfg(test)]
                    self.test_misses.fetch_add(len, Ordering::Relaxed);
                    return;
                }
                if guard.map.is_empty() {
                    #[cfg(test)]
                    self.test_misses.fetch_add(len, Ordering::Relaxed);
                    return;
                }
                for (idx, (path, expected_hash)) in keys.iter().enumerate() {
                    let slice = path.as_ref();
                    match guard.map.get(slice) {
                        Some((stored_hash, node)) if *stored_hash == *expected_hash => {
                            #[cfg(test)]
                            self.test_hits.fetch_add(1, Ordering::Relaxed);
                            out.get_or_insert_with(|| vec![None; len])[idx] = Some(node.clone());
                        }
                        Some(_) => {
                            #[cfg(test)]
                            self.test_mismatches.fetch_add(1, Ordering::Relaxed);
                        }
                        None => {
                            #[cfg(test)]
                            self.test_misses.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
            Some(acct) => {
                if destructive && let Ok(mut guard) = self.storage_shards[bucket].0.try_write() {
                    if self.is_bucket_disqualified(owner, bucket) {
                        #[cfg(test)]
                        self.test_misses.fetch_add(len, Ordering::Relaxed);
                        return;
                    }
                    if self.is_sealed() {
                        guard.closed = true;
                    }
                    let Some(acct_map) = guard.map.get_mut(&acct) else {
                        #[cfg(test)]
                        self.test_misses.fetch_add(len, Ordering::Relaxed);
                        return;
                    };
                    if acct_map.is_empty() {
                        #[cfg(test)]
                        self.test_misses.fetch_add(len, Ordering::Relaxed);
                        return;
                    }
                    for (idx, (path, expected_hash)) in keys.iter().enumerate() {
                        let slice = path.as_ref();
                        match acct_map.get(slice) {
                            Some((stored_hash, _)) if *stored_hash == *expected_hash => {
                                #[cfg(test)]
                                self.test_hits.fetch_add(1, Ordering::Relaxed);
                                if let Some((_, node)) = acct_map.remove(slice) {
                                    out.get_or_insert_with(|| vec![None; len])[idx] = Some(node);
                                }
                            }
                            Some(_) => {
                                #[cfg(test)]
                                self.test_mismatches.fetch_add(1, Ordering::Relaxed);
                            }
                            None => {
                                #[cfg(test)]
                                self.test_misses.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                    return;
                }
                let Ok(guard) = self.storage_shards[bucket].0.try_read() else {
                    #[cfg(test)]
                    self.test_misses.fetch_add(len, Ordering::Relaxed);
                    return;
                };
                if self.is_bucket_disqualified(owner, bucket) {
                    #[cfg(test)]
                    self.test_misses.fetch_add(len, Ordering::Relaxed);
                    return;
                }
                let Some(acct_map) = guard.map.get(&acct) else {
                    #[cfg(test)]
                    self.test_misses.fetch_add(len, Ordering::Relaxed);
                    return;
                };
                if acct_map.is_empty() {
                    #[cfg(test)]
                    self.test_misses.fetch_add(len, Ordering::Relaxed);
                    return;
                }
                for (idx, (path, expected_hash)) in keys.iter().enumerate() {
                    let slice = path.as_ref();
                    match acct_map.get(slice) {
                        Some((stored_hash, node)) if *stored_hash == *expected_hash => {
                            #[cfg(test)]
                            self.test_hits.fetch_add(1, Ordering::Relaxed);
                            out.get_or_insert_with(|| vec![None; len])[idx] = Some(node.clone());
                        }
                        Some(_) => {
                            #[cfg(test)]
                            self.test_mismatches.fetch_add(1, Ordering::Relaxed);
                        }
                        None => {
                            #[cfg(test)]
                            self.test_misses.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
    }

    fn take_or_clone_bucket_filtered<P: AsRef<[u8]>>(
        &self,
        owner: Option<H256>,
        bucket: usize,
        keys: &[(P, H256)],
        destructive: bool,
        out: &mut Option<Vec<Option<Node>>>,
    ) {
        let len = keys.len();
        if self.is_bucket_disqualified(owner, bucket) {
            return;
        }
        let bucket_u8 = bucket as u8;
        match owner {
            None => {
                if destructive && let Ok(mut guard) = self.state_shards[bucket].0.try_write() {
                    if self.is_bucket_disqualified(owner, bucket) {
                        return;
                    }
                    if self.is_sealed() {
                        guard.closed = true;
                    }
                    if guard.map.is_empty() {
                        return;
                    }
                    for (idx, (path, expected_hash)) in keys.iter().enumerate() {
                        let slice = path.as_ref();
                        if slice.first().copied() != Some(bucket_u8) || !is_valid_shard_path(slice)
                        {
                            continue;
                        }
                        match guard.map.get(slice) {
                            Some((stored_hash, _)) if *stored_hash == *expected_hash => {
                                #[cfg(test)]
                                self.test_hits.fetch_add(1, Ordering::Relaxed);
                                if let Some((_, node)) = guard.map.remove(slice) {
                                    out.get_or_insert_with(|| vec![None; len])[idx] = Some(node);
                                }
                            }
                            Some(_) => {
                                #[cfg(test)]
                                self.test_mismatches.fetch_add(1, Ordering::Relaxed);
                            }
                            None => {}
                        }
                    }
                    return;
                }
                let Ok(guard) = self.state_shards[bucket].0.try_read() else {
                    return;
                };
                if self.is_bucket_disqualified(owner, bucket) {
                    return;
                }
                if guard.map.is_empty() {
                    return;
                }
                for (idx, (path, expected_hash)) in keys.iter().enumerate() {
                    let slice = path.as_ref();
                    if slice.first().copied() != Some(bucket_u8) || !is_valid_shard_path(slice) {
                        continue;
                    }
                    match guard.map.get(slice) {
                        Some((stored_hash, node)) if *stored_hash == *expected_hash => {
                            #[cfg(test)]
                            self.test_hits.fetch_add(1, Ordering::Relaxed);
                            out.get_or_insert_with(|| vec![None; len])[idx] = Some(node.clone());
                        }
                        Some(_) => {
                            #[cfg(test)]
                            self.test_mismatches.fetch_add(1, Ordering::Relaxed);
                        }
                        None => {}
                    }
                }
            }
            Some(acct) => {
                if destructive && let Ok(mut guard) = self.storage_shards[bucket].0.try_write() {
                    if self.is_bucket_disqualified(owner, bucket) {
                        return;
                    }
                    if self.is_sealed() {
                        guard.closed = true;
                    }
                    let Some(acct_map) = guard.map.get_mut(&acct) else {
                        return;
                    };
                    if acct_map.is_empty() {
                        return;
                    }
                    for (idx, (path, expected_hash)) in keys.iter().enumerate() {
                        let slice = path.as_ref();
                        if slice.first().copied() != Some(bucket_u8) || !is_valid_shard_path(slice)
                        {
                            continue;
                        }
                        match acct_map.get(slice) {
                            Some((stored_hash, _)) if *stored_hash == *expected_hash => {
                                #[cfg(test)]
                                self.test_hits.fetch_add(1, Ordering::Relaxed);
                                if let Some((_, node)) = acct_map.remove(slice) {
                                    out.get_or_insert_with(|| vec![None; len])[idx] = Some(node);
                                }
                            }
                            Some(_) => {
                                #[cfg(test)]
                                self.test_mismatches.fetch_add(1, Ordering::Relaxed);
                            }
                            None => {}
                        }
                    }
                    return;
                }
                let Ok(guard) = self.storage_shards[bucket].0.try_read() else {
                    return;
                };
                if self.is_bucket_disqualified(owner, bucket) {
                    return;
                }
                let Some(acct_map) = guard.map.get(&acct) else {
                    return;
                };
                if acct_map.is_empty() {
                    return;
                }
                for (idx, (path, expected_hash)) in keys.iter().enumerate() {
                    let slice = path.as_ref();
                    if slice.first().copied() != Some(bucket_u8) || !is_valid_shard_path(slice) {
                        continue;
                    }
                    match acct_map.get(slice) {
                        Some((stored_hash, node)) if *stored_hash == *expected_hash => {
                            #[cfg(test)]
                            self.test_hits.fetch_add(1, Ordering::Relaxed);
                            out.get_or_insert_with(|| vec![None; len])[idx] = Some(node.clone());
                        }
                        Some(_) => {
                            #[cfg(test)]
                            self.test_mismatches.fetch_add(1, Ordering::Relaxed);
                        }
                        None => {}
                    }
                }
            }
        }
    }
}

/// [`TrieDB`] adapter that probes a sealed [`PrewarmedTrieHandoff`] on expected-hash decoded
/// reads before falling through to the authoritative [`TrieWrapper`].
///
/// Only constructed for non-witness streaming merkle tries whose parent root matches the
/// handoff and where no deep-reorg overlay is active.
pub struct HandoffTrieDB {
    inner: TrieWrapper,
    handoff: Arc<PrewarmedTrieHandoff>,
    owner: Option<H256>,
    destructive: bool,
}

impl HandoffTrieDB {
    pub(crate) fn new(
        inner: TrieWrapper,
        handoff: Arc<PrewarmedTrieHandoff>,
        owner: Option<H256>,
        destructive: bool,
    ) -> Self {
        Self {
            inner,
            handoff,
            owner,
            destructive,
        }
    }
}

impl TrieDB for HandoffTrieDB {
    #[inline]
    fn supports_flatkeyvalue(&self) -> bool {
        self.inner.supports_flatkeyvalue()
    }

    #[inline]
    fn flatkeyvalue_computed(&self, key: Nibbles) -> bool {
        self.inner.flatkeyvalue_computed(key)
    }

    #[inline]
    fn get(&self, key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
        self.inner.get(key)
    }

    #[inline]
    fn multi_get(&self, keys: &[Nibbles]) -> Vec<Result<Option<Vec<u8>>, TrieError>> {
        self.inner.multi_get(keys)
    }

    #[inline]
    fn get_decoded(&self, key: &[u8]) -> Result<Option<Node>, TrieError> {
        self.inner.get_decoded(key)
    }

    #[inline]
    fn multi_get_decoded(&self, keys: &[Nibbles]) -> Vec<Result<Option<Node>, TrieError>> {
        self.inner.multi_get_decoded(keys)
    }

    #[inline]
    fn multi_get_decoded_slices(&self, keys: &[&[u8]]) -> Vec<Result<Option<Node>, TrieError>> {
        self.inner.multi_get_decoded_slices(keys)
    }

    #[inline]
    fn wants_expected_hashes(&self) -> bool {
        true
    }

    #[inline]
    fn get_decoded_expected(
        &self,
        key: &[u8],
        expected_hash: H256,
    ) -> Result<Option<Node>, TrieError> {
        if let Some(node) =
            self.handoff
                .take_or_clone_node(self.owner, key, expected_hash, self.destructive)
        {
            return Ok(Some(node));
        }
        self.inner.get_decoded(key)
    }

    fn multi_get_decoded_expected(
        &self,
        keys: &[(Nibbles, H256)],
    ) -> Vec<Result<Option<Node>, TrieError>> {
        if keys.is_empty() {
            return Vec::new();
        }
        if keys.len() <= 64 {
            let mut stack_keys: [(&[u8], H256); 64] = [(&[], H256::zero()); 64];
            for (dst, (k, h)) in stack_keys[..keys.len()].iter_mut().zip(keys) {
                *dst = (k.as_ref(), *h);
            }
            self.multi_get_decoded_expected_slices(&stack_keys[..keys.len()])
        } else {
            let slice_keys: Vec<(&[u8], H256)> =
                keys.iter().map(|(k, h)| (k.as_ref(), *h)).collect();
            self.multi_get_decoded_expected_slices(&slice_keys)
        }
    }

    fn multi_get_decoded_expected_slices(
        &self,
        keys: &[(&[u8], H256)],
    ) -> Vec<Result<Option<Node>, TrieError>> {
        if keys.is_empty() {
            return Vec::new();
        }
        let Some(hits) = self
            .handoff
            .take_or_clone_batch_inner(self.owner, keys, self.destructive)
        else {
            // Fast direct fallback when zero keys matched: avoids hits/miss-indices/results
            // intermediate allocations and clones zero `Nibbles`.
            let db_results = if keys.len() <= 64 {
                let mut stack_slices: [&[u8]; 64] = [&[]; 64];
                for (dst, &(k, _)) in stack_slices[..keys.len()].iter_mut().zip(keys) {
                    *dst = k;
                }
                self.inner
                    .multi_get_decoded_slices(&stack_slices[..keys.len()])
            } else {
                let raw_keys: Vec<&[u8]> = keys.iter().map(|&(k, _)| k).collect();
                self.inner.multi_get_decoded_slices(&raw_keys)
            };
            if db_results.len() != keys.len() {
                let got = db_results.len();
                let expected = keys.len();
                return (0..expected)
                    .map(|_| {
                        Err(TrieError::DbError(anyhow::anyhow!(
                            "TrieWrapper::multi_get_decoded returned {got} results for {expected} keys"
                        )))
                    })
                    .collect();
            }
            return db_results;
        };

        let mut miss_indices = Vec::new();
        let mut results: Vec<Result<Option<Node>, TrieError>> = Vec::with_capacity(keys.len());
        for (idx, hit) in hits.into_iter().enumerate() {
            match hit {
                Some(node) => results.push(Ok(Some(node))),
                None => {
                    miss_indices.push(idx);
                    results.push(Ok(None));
                }
            }
        }

        let miss_count = miss_indices.len();
        if miss_count > 0 {
            let db_results = if miss_count <= 64 {
                let mut stack_slices: [&[u8]; 64] = [&[]; 64];
                for (dst, &idx) in stack_slices[..miss_count].iter_mut().zip(&miss_indices) {
                    *dst = keys[idx].0;
                }
                self.inner
                    .multi_get_decoded_slices(&stack_slices[..miss_count])
            } else {
                let miss_keys: Vec<&[u8]> = miss_indices.iter().map(|&idx| keys[idx].0).collect();
                self.inner.multi_get_decoded_slices(&miss_keys)
            };
            if db_results.len() != miss_count {
                let got = db_results.len();
                for idx in miss_indices {
                    results[idx] = Err(TrieError::DbError(anyhow::anyhow!(
                        "TrieWrapper::multi_get_decoded returned {got} results for {miss_count} keys"
                    )));
                }
            } else {
                for (idx, decoded) in miss_indices.into_iter().zip(db_results) {
                    results[idx] = decoded;
                }
            }
        }

        results
    }

    fn put_batch(&self, key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
        self.inner.put_batch(key_values)
    }
}

/// Decoded single-level [`Node`] whose RLP encoding has been cryptographically verified
/// against `expected_hash` by [`authenticate_and_decode_rlp`].
///
/// Because this type has no public constructor outside [`authenticate_and_decode_rlp`],
/// callers cannot inject unauthenticated `(hash, Node)` pairs or pre-resolved subtrees into
/// [`PrewarmedTrieHandoff`].
pub(crate) struct AuthenticatedDecodedNode {
    expected_hash: H256,
    node: Node,
}

impl AuthenticatedDecodedNode {
    #[inline]
    pub(crate) fn node(&self) -> &Node {
        &self.node
    }
}

/// Cryptographic authentication + RLP decode result for a single fetched trie node slice.
pub(crate) enum AuthenticatedNode {
    /// Row is absent or empty tombstone.
    Absent,
    /// Row's `keccak256(rlp)` matched `expected_hash` and decoded cleanly.
    Valid(AuthenticatedDecodedNode),
    /// Row failed hash authentication, length invariant, or RLP decode (stale/corrupt row).
    Invalid,
}

/// Authenticates raw RLP bytes against `expected_hash` while borrowed (zero copy) and decodes
/// into an owned [`AuthenticatedDecodedNode`].
///
/// - For depth 0 (`is_root == true`): Ethereum finalizes even `< 32`-byte root nodes by
///   keccak-hashing their RLP, so `keccak256(rlp) == expected_hash` is authoritative.
/// - For depth `>= 1` (`is_root == false`): a `NodeHash::Hashed` child must have
///   `rlp.len() >= 32` and `keccak256(rlp) == expected_hash`.
#[inline]
pub(crate) fn authenticate_and_decode_rlp(
    rlp: &[u8],
    expected_hash: H256,
    is_root: bool,
) -> AuthenticatedNode {
    if rlp.is_empty() {
        return AuthenticatedNode::Absent;
    }
    if !is_root && rlp.len() < 32 {
        return AuthenticatedNode::Invalid;
    }
    if keccak_hash(rlp) != expected_hash.0 {
        return AuthenticatedNode::Invalid;
    }
    match Node::decode(rlp) {
        Ok(node) => AuthenticatedNode::Valid(AuthenticatedDecodedNode {
            expected_hash,
            node,
        }),
        Err(_) => AuthenticatedNode::Invalid,
    }
}

/// Next-level BFS frontier child discovered from an authenticated parent [`Node`].
pub(crate) struct ChildFrontier {
    pub(crate) path: Nibbles,
    pub(crate) expected_hash: H256,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

#[inline]
fn matching_prefix_range(
    sorted_keys: &[Nibbles],
    start: usize,
    end: usize,
    depth: usize,
    prefix: &[u8],
) -> Option<(usize, usize)> {
    let slice = &sorted_keys[start..end];
    let first = slice.partition_point(|k| {
        let s = k.as_ref();
        let rem = if depth < s.len() { &s[depth..] } else { &[] };
        let cmp_len = rem.len().min(prefix.len());
        rem[..cmp_len] < prefix[..cmp_len]
            || (rem.len() < prefix.len() && rem == &prefix[..rem.len()])
    });
    let mut last = first;
    while last < slice.len() {
        let s = slice[last].as_ref();
        if s.len() >= depth + prefix.len() && &s[depth..depth + prefix.len()] == prefix {
            last += 1;
        } else {
            break;
        }
    }
    (first < last).then_some((start + first, start + last))
}

#[inline]
fn strip_leaf_flag(nibbles: &[u8]) -> &[u8] {
    if nibbles.last() == Some(&16) {
        &nibbles[..nibbles.len() - 1]
    } else {
        nibbles
    }
}

/// Expands an authenticated `node` at `path` against `sorted_keys[start..end]`, pushing
/// unresolved `NodeHash::Hashed` children to `out_children`, marking proven terminal keys in
/// `terminal[idx] = true`, and (when `on_leaf_match` is provided) decoding matched leaf values
/// (e.g. parent `AccountState::storage_root`).
///
/// Embedded `NodeHash::Inline` children are followed locally in memory (bounded by
/// `MAX_INLINE_DEPTH`) and never emitted to `out_children` or admitted to the handoff.
#[allow(clippy::too_many_arguments)]
pub(crate) fn expand_authenticated_node<F>(
    node: &Node,
    path: &Nibbles,
    sorted_keys: &[Nibbles],
    start: usize,
    end: usize,
    inline_depth: usize,
    terminal: &mut [bool],
    failed: &mut [bool],
    out_children: &mut Vec<ChildFrontier>,
    on_leaf_match: &mut F,
) where
    F: FnMut(usize, &[u8]) -> bool,
{
    if start >= end {
        return;
    }
    let depth = path.len();
    match node {
        Node::Branch(branch) => {
            let mut idx = start;
            while idx < end && sorted_keys[idx].as_ref().len() <= depth {
                terminal[idx] = true;
                idx += 1;
            }
            while idx < end {
                let nibble = sorted_keys[idx].as_ref()[depth];
                let mut group_end = idx + 1;
                while group_end < end && sorted_keys[group_end].as_ref()[depth] == nibble {
                    group_end += 1;
                }
                if nibble >= 16 {
                    for slot in &mut terminal[idx..group_end] {
                        *slot = true;
                    }
                    idx = group_end;
                    continue;
                }
                let child = &branch.choices[usize::from(nibble)];
                if !child.is_valid() {
                    for slot in &mut terminal[idx..group_end] {
                        *slot = true;
                    }
                } else {
                    let child_path = path.append_new(nibble);
                    if child_path.len() > MAX_HANDOFF_PATH_LEN {
                        for slot in &mut failed[idx..group_end] {
                            *slot = true;
                        }
                    } else {
                        match child {
                            NodeRef::Hash(NodeHash::Hashed(child_hash)) => {
                                out_children.push(ChildFrontier {
                                    path: child_path,
                                    expected_hash: *child_hash,
                                    start: idx,
                                    end: group_end,
                                });
                            }
                            NodeRef::Hash(inline @ NodeHash::Inline(_)) => {
                                if inline_depth >= MAX_INLINE_DEPTH {
                                    for slot in &mut failed[idx..group_end] {
                                        *slot = true;
                                    }
                                } else if let Ok(inline_node) = Node::decode(inline.as_ref()) {
                                    expand_authenticated_node(
                                        &inline_node,
                                        &child_path,
                                        sorted_keys,
                                        idx,
                                        group_end,
                                        inline_depth + 1,
                                        terminal,
                                        failed,
                                        out_children,
                                        on_leaf_match,
                                    );
                                } else {
                                    for slot in &mut failed[idx..group_end] {
                                        *slot = true;
                                    }
                                }
                            }
                            NodeRef::Node(child_node, _) => {
                                if inline_depth >= MAX_INLINE_DEPTH {
                                    for slot in &mut failed[idx..group_end] {
                                        *slot = true;
                                    }
                                } else {
                                    expand_authenticated_node(
                                        child_node,
                                        &child_path,
                                        sorted_keys,
                                        idx,
                                        group_end,
                                        inline_depth + 1,
                                        terminal,
                                        failed,
                                        out_children,
                                        on_leaf_match,
                                    );
                                }
                            }
                        }
                    }
                }
                idx = group_end;
            }
        }
        Node::Extension(ext) => {
            let prefix = ext.prefix.as_ref();
            let invalid_empty_child = matches!(
                &ext.child,
                NodeRef::Hash(inline @ NodeHash::Inline(_)) if !inline.is_valid()
            );
            if prefix.is_empty()
                || prefix.iter().any(|&n| n >= 16)
                || depth.saturating_add(prefix.len()) > MAX_HANDOFF_PATH_LEN
                || invalid_empty_child
            {
                for slot in &mut failed[start..end] {
                    *slot = true;
                }
                return;
            }
            let matched = matching_prefix_range(sorted_keys, start, end, depth, prefix);
            let (m_start, m_end) = match matched {
                Some((ms, me)) => (ms, me),
                None => {
                    for slot in &mut terminal[start..end] {
                        *slot = true;
                    }
                    return;
                }
            };
            // Keys outside [m_start..m_end] diverge from this extension: proven absent/terminal.
            for slot in &mut terminal[start..m_start] {
                *slot = true;
            }
            for slot in &mut terminal[m_end..end] {
                *slot = true;
            }
            let child_path = path.concat(&ext.prefix);
            match &ext.child {
                NodeRef::Hash(NodeHash::Hashed(child_hash)) => {
                    out_children.push(ChildFrontier {
                        path: child_path,
                        expected_hash: *child_hash,
                        start: m_start,
                        end: m_end,
                    });
                }
                NodeRef::Hash(inline @ NodeHash::Inline(_)) => {
                    if !inline.is_valid() {
                        // A valid extension node cannot point to an empty child; treat as failed
                        // so normal trie traversal handles it rather than marking terminal.
                        for slot in &mut failed[m_start..m_end] {
                            *slot = true;
                        }
                    } else if inline_depth >= MAX_INLINE_DEPTH {
                        for slot in &mut failed[m_start..m_end] {
                            *slot = true;
                        }
                    } else if let Ok(inline_node) = Node::decode(inline.as_ref()) {
                        expand_authenticated_node(
                            &inline_node,
                            &child_path,
                            sorted_keys,
                            m_start,
                            m_end,
                            inline_depth + 1,
                            terminal,
                            failed,
                            out_children,
                            on_leaf_match,
                        );
                    } else {
                        for slot in &mut failed[m_start..m_end] {
                            *slot = true;
                        }
                    }
                }
                NodeRef::Node(child_node, _) => {
                    if inline_depth >= MAX_INLINE_DEPTH {
                        for slot in &mut failed[m_start..m_end] {
                            *slot = true;
                        }
                    } else {
                        expand_authenticated_node(
                            child_node,
                            &child_path,
                            sorted_keys,
                            m_start,
                            m_end,
                            inline_depth + 1,
                            terminal,
                            failed,
                            out_children,
                            on_leaf_match,
                        );
                    }
                }
            }
        }
        Node::Leaf(leaf) => {
            let partial = strip_leaf_flag(leaf.partial.as_ref());
            for (offset, key) in sorted_keys[start..end].iter().enumerate() {
                let idx = start + offset;
                let key_slice = key.as_ref();
                if depth <= key_slice.len()
                    && strip_leaf_flag(&key_slice[depth..]) == partial
                    && !on_leaf_match(idx, &leaf.value)
                {
                    failed[idx] = true;
                }
                terminal[idx] = true;
            }
        }
    }
}

/// Decodes an authenticated state-trie leaf's `AccountState` to extract its exact parent
/// `storage_root`.
#[inline]
pub(crate) fn decode_authenticated_storage_root(leaf_rlp: &[u8]) -> Option<H256> {
    AccountState::decode(leaf_rlp)
        .ok()
        .map(|acct| acct.storage_root)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::api::tables::{ACCOUNT_TRIE_NODES, STORAGE_TRIE_NODES};
    use crate::{EngineType, Store};
    use bytes::Bytes;
    use ethrex_common::constants::EMPTY_TRIE_HASH;
    use ethrex_common::types::{AccountInfo, AccountUpdate, Genesis, GenesisAccount};
    use ethrex_common::{Address, U256};
    use ethrex_crypto::NativeCrypto;
    use ethrex_rlp::encode::RLPEncode;
    use ethrex_trie::node::LeafNode;
    use std::collections::BTreeMap;

    async fn make_populated_store() -> (Store, H256, H256, Address, Vec<H256>) {
        let mut alloc = BTreeMap::new();
        let main_contract = Address::from_low_u64_be(0x1001);
        let mut storage = BTreeMap::new();
        let mut slots = Vec::new();
        for i in 1u64..=48 {
            let k = H256::from_low_u64_be(i);
            storage.insert(U256::from(i), U256::from(i * 100));
            slots.push(k);
        }
        alloc.insert(
            main_contract,
            GenesisAccount {
                code: Bytes::new(),
                storage,
                balance: U256::from(1_000_000u64),
                nonce: 5,
            },
        );
        // Add 32 other accounts so the state trie has multi-level branches.
        for i in 2u64..=33 {
            alloc.insert(
                Address::from_low_u64_be(0x1000 + i),
                GenesisAccount {
                    code: Bytes::new(),
                    storage: BTreeMap::new(),
                    balance: U256::from(i * 10),
                    nonce: i,
                },
            );
        }
        let genesis = Genesis {
            alloc,
            ..Default::default()
        };
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        let state_root = genesis.compute_state_root();
        let genesis_hash = genesis.get_block().hash();
        store.add_initial_state(genesis).await.unwrap();
        (store, genesis_hash, state_root, main_contract, slots)
    }

    fn make_auth_node(node: &Node, is_root: bool) -> (H256, AuthenticatedDecodedNode) {
        let rlp = node.encode_to_vec();
        let hash = H256::from(keccak_hash(&rlp));
        match authenticate_and_decode_rlp(&rlp, hash, is_root) {
            AuthenticatedNode::Valid(auth) => (hash, auth),
            _ => panic!("test node failed authentication"),
        }
    }

    #[tokio::test]
    async fn handoff_prepare_and_consume_hits_state_and_storage_and_skips_mismatches() {
        let (store, _genesis_hash, state_root, contract, slots) = make_populated_store().await;
        let handoff = Arc::new(PrewarmedTrieHandoff::for_host(state_root, false));
        let dirty_slots: Vec<(Address, H256)> = slots.iter().map(|&s| (contract, s)).collect();
        let dirty_accounts = vec![contract, Address::from_low_u64_be(0x1005)];

        let outcome = store
            .prepare_decoded_trie_handoff(
                state_root,
                &handoff,
                &dirty_slots,
                &dirty_accounts,
                None,
                None,
            )
            .unwrap();
        assert!(outcome.completed);
        assert!(!outcome.budget_exhausted);
        assert!(!outcome.sealed);
        assert!(outcome.admitted_nodes > 0);
        assert_eq!(outcome.walked_accounts.len(), 2);
        assert_eq!(outcome.walked_slots.len(), slots.len());

        handoff.seal();
        // Sealing rejects any further insertions and preserves byte/node accounting.
        let before_nodes = handoff.nodes_used();
        let before_bytes = handoff.estimated_bytes();
        let dummy = Node::Leaf(LeafNode::new(Nibbles::from_bytes(&[1u8; 32]), vec![1; 40]));
        let (_, auth_dummy) = make_auth_node(&dummy, false);
        assert_eq!(
            handoff.insert_node(None, &[0, 1, 2], auth_dummy),
            HandoffInsertOutcome::Sealed
        );
        assert_eq!(handoff.nodes_used(), before_nodes);
        assert_eq!(handoff.estimated_bytes(), before_bytes);

        let trie_ctx = store.open_trie_read_context(state_root).unwrap();
        let mut state_trie = trie_ctx.open_state_trie_with_handoff(&handoff).unwrap();
        let mut paths: Vec<Nibbles> = dirty_accounts
            .iter()
            .map(|a| Nibbles::from_bytes(&keccak_hash(a.to_fixed_bytes())))
            .collect();
        paths.sort();
        state_trie.prefetch_sorted(&paths).unwrap();
        let (hits_after_state, _, mismatches) = handoff.test_stats();
        assert!(hits_after_state > 0, "expected state trie handoff hits");
        assert_eq!(mismatches, 0);

        // Wrong expected hash falls through cleanly without returning a mismatched node.
        assert!(
            handoff
                .take_or_clone_node(None, &[], H256::from_low_u64_be(0xdeadbeef), false)
                .is_none()
        );
        let (_, _, mismatches_after) = handoff.test_stats();
        assert_eq!(mismatches_after, 1);

        // Storage trie consumes prepared nodes cleanly and matches canonical state.
        let acct_rlp = state_trie
            .get(&keccak_hash(contract.to_fixed_bytes()))
            .unwrap()
            .unwrap();
        let acct_state = AccountState::decode(&acct_rlp).unwrap();
        let hashed_contract = H256::from(keccak_hash(contract.to_fixed_bytes()));
        let mut storage_trie = trie_ctx
            .open_storage_trie_with_handoff(
                hashed_contract,
                acct_state.storage_root,
                &handoff,
                true,
            )
            .unwrap();
        let mut slot_paths: Vec<Nibbles> = slots
            .iter()
            .map(|s| Nibbles::from_bytes(&keccak_hash(s.to_fixed_bytes())))
            .collect();
        slot_paths.sort();
        storage_trie.prefetch_sorted(&slot_paths).unwrap();
        let (hits_after_storage, _, _) = handoff.test_stats();
        assert!(
            hits_after_storage > hits_after_state,
            "expected storage trie handoff hits"
        );
        // Verify root hash is completely unchanged after hash-preserving prefetch.
        assert_eq!(
            storage_trie.hash_no_commit(&NativeCrypto),
            acct_state.storage_root
        );
    }

    #[tokio::test]
    async fn handoff_rejects_stale_decodable_row_with_mismatched_keccak() {
        let (store, _genesis_hash, state_root, contract, slots) = make_populated_store().await;
        // Corrupt the storage trie root row on disk with a different valid, decodable RLP node.
        let hashed_contract = H256::from(keccak_hash(contract.to_fixed_bytes()));
        let phys_root = crate::layering::apply_prefix(Some(hashed_contract), Nibbles::default());
        let fake_node = Node::Leaf(LeafNode::new(
            Nibbles::from_bytes(&[0xABu8; 32]),
            vec![0x80; 40],
        ));
        let fake_rlp = fake_node.encode_to_vec();
        assert!(fake_rlp.len() >= 32);
        {
            let mut tx = store.backend_for_integrity().begin_write().unwrap();
            tx.put(STORAGE_TRIE_NODES, phys_root.as_ref(), &fake_rlp)
                .unwrap();
            tx.commit().unwrap();
        }

        let handoff = Arc::new(PrewarmedTrieHandoff::for_host(state_root, false));
        let outcome = store
            .prepare_decoded_trie_handoff(
                state_root,
                &handoff,
                &[(contract, slots[0])],
                &[contract],
                None,
                None,
            )
            .unwrap();
        // Account walk succeeded, but corrupted storage root must fail authentication and
        // NEVER be admitted or marked walked!
        assert!(!outcome.completed);
        assert_eq!(outcome.walked_accounts, vec![contract]);
        assert!(outcome.walked_slots.is_empty());
        let expected_sr = {
            let trie_ctx = store.open_trie_read_context(state_root).unwrap();
            let st = trie_ctx.open_state_trie().unwrap();
            let rlp = st
                .get(&keccak_hash(contract.to_fixed_bytes()))
                .unwrap()
                .unwrap();
            AccountState::decode(&rlp).unwrap().storage_root
        };
        assert!(
            handoff
                .take_or_clone_node(Some(hashed_contract), &[], expected_sr, false)
                .is_none(),
            "stale/corrupt row must never be admitted"
        );
    }

    #[tokio::test]
    async fn handoff_enforces_strict_node_and_byte_caps_and_nonblocking_try_lock() {
        let (store, _genesis_hash, state_root, contract, slots) = make_populated_store().await;
        // Tight node cap = 2: stops early, marks budget_exhausted, never exceeds cap.
        let handoff = Arc::new(PrewarmedTrieHandoff::with_limits(
            state_root,
            2,
            1024 * 1024,
        ));
        let dirty_slots: Vec<(Address, H256)> = slots.iter().map(|&s| (contract, s)).collect();
        let outcome = store
            .prepare_decoded_trie_handoff(
                state_root,
                &handoff,
                &dirty_slots,
                &[contract],
                None,
                None,
            )
            .unwrap();
        assert!(outcome.budget_exhausted);
        assert!(!outcome.completed);
        assert!(handoff.nodes_used() <= 2);

        // Tight byte cap = 100 bytes: cannot admit even one branch node.
        let tiny = Arc::new(PrewarmedTrieHandoff::with_limits(state_root, 100, 100));
        let outcome_tiny = store
            .prepare_decoded_trie_handoff(state_root, &tiny, &[], &[contract], None, None)
            .unwrap();
        assert!(outcome_tiny.budget_exhausted);
        assert_eq!(tiny.nodes_used(), 0);
        assert_eq!(tiny.estimated_bytes(), 0);

        // Non-blocking try_lock: holding a bucket lock causes immediate fallback (`None`),
        // never deadlocking or blocking import.
        let full = Arc::new(PrewarmedTrieHandoff::for_host(state_root, false));
        let leaf = Node::Leaf(LeafNode::new(
            Nibbles::from_bytes(&[0x11u8; 32]),
            vec![9; 40],
        ));
        let (h, auth_leaf) = make_auth_node(&leaf, false);
        assert_eq!(
            full.insert_node(None, &[3, 1], auth_leaf),
            HandoffInsertOutcome::Inserted
        );
        let _held = full.state_shards[3].0.write().unwrap();
        assert!(full.take_or_clone_node(None, &[3, 1], h, true).is_none());
        drop(_held);
        assert!(full.take_or_clone_node(None, &[3, 1], h, true).is_some());
    }

    #[tokio::test]
    async fn handoff_batch_handles_duplicates_mixed_hits_and_layer_cascade() {
        use crate::UpdateBatch;
        use ethrex_common::types::{Block, BlockBody, BlockHeader};

        let (store, genesis_hash, state_root, contract, slots) = make_populated_store().await;
        // Add an in-memory layer on top of genesis so preparation traverses TrieLayerCache + disk.
        let mut updates = AccountUpdate::new(contract);
        updates.info = Some(AccountInfo {
            balance: U256::from(2_000_000u64),
            nonce: 6,
            ..Default::default()
        });
        updates.added_storage.insert(slots[0], U256::from(9999));
        let applied = store
            .apply_account_updates_batch(genesis_hash, &[updates])
            .unwrap()
            .unwrap();
        let parent_root = applied.state_trie_hash;
        assert_ne!(parent_root, *EMPTY_TRIE_HASH);
        assert_ne!(parent_root, state_root);
        let b1 = Block::new(
            BlockHeader {
                parent_hash: genesis_hash,
                number: 1,
                state_root: parent_root,
                ..Default::default()
            },
            BlockBody::default(),
        );
        let b1_hash = b1.hash();
        store
            .store_block_updates(UpdateBatch {
                account_updates: applied.state_updates,
                storage_updates: applied.storage_updates,
                wiped_storages: applied.wiped_storages,
                receipts: vec![(b1_hash, vec![])],
                blocks: vec![b1],
                code_updates: applied.code_updates,
                commit_depth: Some(128),
                wait_for_flush: true,
            })
            .unwrap();

        // Prepare handoff from the layered parent root (layers + disk).
        let handoff = Arc::new(PrewarmedTrieHandoff::for_host(parent_root, false));
        let outcome = store
            .prepare_decoded_trie_handoff(
                parent_root,
                &handoff,
                &[(contract, slots[0]), (contract, slots[1])],
                &[contract],
                None,
                None,
            )
            .unwrap();
        assert!(outcome.completed);
        assert!(outcome.admitted_nodes > 0);
        handoff.seal();

        // Consumer runs duplicate + mixed hit/miss batch through HandoffTrieDB.
        let trie_ctx = store.open_trie_read_context(parent_root).unwrap();
        let db = HandoffTrieDB::new(
            TrieWrapper::new_pinned(
                trie_ctx.pinned_root_for_test(),
                Box::new(
                    crate::trie::BackendTrieDB::new_for_accounts_with_view(
                        store.backend_for_integrity().clone(),
                        trie_ctx.read_view_for_test(),
                        Vec::new(),
                    )
                    .unwrap(),
                ),
                None,
            ),
            Arc::clone(&handoff),
            None,
            true,
        );
        assert!(
            store
                .backend_for_integrity()
                .begin_read()
                .unwrap()
                .get(ACCOUNT_TRIE_NODES, &[])
                .unwrap()
                .is_some()
        );
        let batch = vec![
            (Nibbles::default(), parent_root),
            (Nibbles::default(), parent_root), // duplicate root
            (
                Nibbles::from_hex(vec![15, 15, 15, 15]),
                H256::from_low_u64_be(1),
            ), // miss
        ];
        let res = db.multi_get_decoded_expected(&batch);
        assert_eq!(res.len(), 3);
        assert!(res[0].as_ref().unwrap().is_some());
        assert!(res[1].as_ref().unwrap().is_some());
        assert!(res[2].as_ref().unwrap().is_none());
    }

    #[tokio::test]
    async fn handoff_survives_disk_commit_advancement_between_prepare_and_consume() {
        use crate::UpdateBatch;
        use ethrex_common::types::{Block, BlockBody, BlockHeader};

        let (store, genesis_hash, _genesis_root, contract, slots) = make_populated_store().await;
        // Block 1 stays in layer cache (commit_depth: Some(128)).
        let mut u1 = AccountUpdate::new(contract);
        u1.info = Some(AccountInfo {
            balance: U256::from(2_000_000u64),
            nonce: 6,
            ..Default::default()
        });
        u1.added_storage.insert(slots[0], U256::from(11_111));
        let applied1 = store
            .apply_account_updates_batch(genesis_hash, &[u1])
            .unwrap()
            .unwrap();
        let b1_root = applied1.state_trie_hash;
        let b1 = Block::new(
            BlockHeader {
                parent_hash: genesis_hash,
                number: 1,
                state_root: b1_root,
                ..Default::default()
            },
            BlockBody::default(),
        );
        let b1_hash = b1.hash();
        store
            .store_block_updates(UpdateBatch {
                account_updates: applied1.state_updates,
                storage_updates: applied1.storage_updates,
                wiped_storages: applied1.wiped_storages,
                receipts: vec![(b1_hash, vec![])],
                blocks: vec![b1],
                code_updates: applied1.code_updates,
                commit_depth: Some(128),
                wait_for_flush: true,
            })
            .unwrap();

        // Prepare decoded handoff while block 1 is still an in-memory layer.
        let gen_before = store.trie_commit_generation();
        let handoff = Arc::new(PrewarmedTrieHandoff::for_host(b1_root, false));
        let prep = store
            .prepare_decoded_trie_handoff(
                b1_root,
                &handoff,
                &[(contract, slots[0]), (contract, slots[1])],
                &[contract],
                None,
                None,
            )
            .unwrap();
        assert!(prep.completed);
        assert!(prep.admitted_nodes > 0);
        handoff.seal();

        // Force block 1 + block 2 to commit to disk, advancing `trie_commit_generation`.
        let mut u2 = AccountUpdate::new(contract);
        u2.info = Some(AccountInfo {
            balance: U256::from(3_000_000u64),
            nonce: 7,
            ..Default::default()
        });
        u2.added_storage.insert(slots[2], U256::from(22_222));
        let applied2 = store
            .apply_account_updates_batch(b1_hash, &[u2])
            .unwrap()
            .unwrap();
        let b2_root = applied2.state_trie_hash;
        let b2 = Block::new(
            BlockHeader {
                parent_hash: b1_hash,
                number: 2,
                state_root: b2_root,
                ..Default::default()
            },
            BlockBody::default(),
        );
        let b2_hash = b2.hash();
        store
            .store_block_updates(UpdateBatch {
                account_updates: applied2.state_updates,
                storage_updates: applied2.storage_updates,
                wiped_storages: applied2.wiped_storages,
                receipts: vec![(b2_hash, vec![])],
                blocks: vec![b2],
                code_updates: applied2.code_updates,
                commit_depth: Some(0),
                wait_for_flush: true,
            })
            .unwrap();
        assert!(
            store.trie_commit_generation() > gen_before,
            "expected disk commit to advance trie_commit_generation"
        );

        // 1) Consuming the block-1 handoff against block-1's root AFTER block 1 moved from
        //    an in-memory layer to disk MUST still produce real hits and identical state!
        //    (Block 1 is now the committed disk root while block 2 sits in the layer above it.)
        let ctx_b1 = store.open_trie_read_context(b1_root).unwrap();
        let mut st_b1 = ctx_b1.open_state_trie_with_handoff(&handoff).unwrap();
        let mut paths = vec![Nibbles::from_bytes(&keccak_hash(contract.to_fixed_bytes()))];
        paths.sort();
        st_b1.prefetch_sorted(&paths).unwrap();
        assert_eq!(st_b1.hash_no_commit(&NativeCrypto), b1_root);
        let acct_b1_rlp = st_b1
            .get(&keccak_hash(contract.to_fixed_bytes()))
            .unwrap()
            .unwrap();
        let acct_b1 = AccountState::decode(&acct_b1_rlp).unwrap();
        assert_eq!(acct_b1.nonce, 6);
        let (hits_b1, _, mismatches_b1) = handoff.test_stats();
        assert!(
            hits_b1 > 0,
            "handoff for block 1 must still hit after block 1 commits from layer to disk"
        );
        assert_eq!(mismatches_b1, 0);

        // 2) Consuming the block-1 handoff against block-2's root MUST NOT attach any stale
        //    block-1 node to block 2!
        let ctx_b2 = store.open_trie_read_context(b2_root).unwrap();
        let mut st_b2 = ctx_b2.open_state_trie_with_handoff(&handoff).unwrap();
        st_b2.prefetch_sorted(&paths).unwrap();
        assert_eq!(st_b2.hash_no_commit(&NativeCrypto), b2_root);
        let acct_b2_rlp = st_b2
            .get(&keccak_hash(contract.to_fixed_bytes()))
            .unwrap()
            .unwrap();
        let acct_b2 = AccountState::decode(&acct_b2_rlp).unwrap();
        assert_eq!(acct_b2.nonce, 7);
        let (hits_after_b2, _, _) = handoff.test_stats();
        assert_eq!(
            hits_after_b2, hits_b1,
            "handoff for block 1 must never match block 2's root"
        );
    }

    #[tokio::test]
    async fn handoff_follows_inline_children_locally_without_admitting_them() {
        // Construct a contract with two storage slots whose leaf encodings are < 32 bytes
        // when nested under a branch/extension (common for short shared-prefix suffixes),
        // AND explicitly verify `expand_authenticated_node` traverses `NodeHash::Inline`
        // without emitting a child frontier or admitting an inline node.
        let mut branch_choices = std::array::from_fn(|_| NodeRef::default());
        // Leaf with tiny suffix + 1-byte value -> RLP length < 32 bytes (inline child!).
        let inline_leaf = Node::Leaf(LeafNode::new(Nibbles::from_hex(vec![16]), vec![0x07]));
        let inline_rlp = inline_leaf.encode_to_vec();
        assert!(inline_rlp.len() < 32, "leaf must be inline (< 32 bytes)");
        let inline_hash = NodeHash::from_encoded(&inline_rlp, &NativeCrypto);
        assert!(matches!(inline_hash, NodeHash::Inline(_)));
        branch_choices[0] = NodeRef::Hash(inline_hash);

        let branch = Node::Branch(Box::new(ethrex_trie::node::BranchNode {
            choices: branch_choices,
            value: Vec::new(),
        }));
        let key = Nibbles::from_hex(vec![0, 16]);
        let sorted_keys = vec![key];
        let mut terminal = vec![false];
        let mut failed = vec![false];
        let mut out_children = Vec::new();
        let mut seen_leaf_val: Option<Vec<u8>> = None;

        expand_authenticated_node(
            &branch,
            &Nibbles::default(),
            &sorted_keys,
            0,
            1,
            0,
            &mut terminal,
            &mut failed,
            &mut out_children,
            &mut |_idx, val| {
                seen_leaf_val = Some(val.to_vec());
                true
            },
        );
        assert!(
            out_children.is_empty(),
            "inline child must be followed locally, not queued for DB fetch or admission"
        );
        assert_eq!(terminal, vec![true]);
        assert_eq!(failed, vec![false]);
        assert_eq!(seen_leaf_val.as_deref(), Some(&[0x07][..]));
    }

    #[tokio::test]
    async fn handoff_bypasses_prepare_and_consume_when_reorg_overlay_active() {
        use crate::UpdateBatch;
        use ethrex_common::types::{Block, BlockBody, BlockHeader};

        let (store, genesis_hash, genesis_root, contract, slots) = make_populated_store().await;
        // Pre-build a real authenticated handoff for genesis BEFORE advancing disk past genesis
        // so we can verify the consumer-side `overlay_serves()` gate rejects it once the overlay
        // is installed.
        let stale_handoff = Arc::new(PrewarmedTrieHandoff::for_host(genesis_root, false));
        let root_rlp = store
            .open_trie_read_context(genesis_root)
            .unwrap()
            .open_state_trie()
            .unwrap()
            .db()
            .get(Nibbles::default())
            .unwrap()
            .unwrap();
        let AuthenticatedNode::Valid(auth_root) =
            authenticate_and_decode_rlp(&root_rlp, genesis_root, true)
        else {
            panic!("genesis root must authenticate");
        };
        assert_eq!(
            stale_handoff.insert_node(None, &[], auth_root),
            HandoffInsertOutcome::Inserted
        );
        stale_handoff.seal();

        // Commit block 1 to disk (writes undo journal for block 1).
        let mut u1 = AccountUpdate::new(contract);
        u1.info = Some(AccountInfo {
            balance: U256::from(5_000_000u64),
            nonce: 9,
            ..Default::default()
        });
        u1.added_storage.insert(slots[0], U256::from(77_777));
        let applied1 = store
            .apply_account_updates_batch(genesis_hash, &[u1])
            .unwrap()
            .unwrap();
        let b1_root = applied1.state_trie_hash;
        let b1 = Block::new(
            BlockHeader {
                parent_hash: genesis_hash,
                number: 1,
                state_root: b1_root,
                ..Default::default()
            },
            BlockBody::default(),
        );
        let b1_hash = b1.hash();
        store
            .store_block_updates(UpdateBatch {
                account_updates: applied1.state_updates,
                storage_updates: applied1.storage_updates,
                wiped_storages: applied1.wiped_storages,
                receipts: vec![(b1_hash, vec![])],
                blocks: vec![b1],
                code_updates: applied1.code_updates,
                commit_depth: Some(0),
                wait_for_flush: true,
            })
            .unwrap();
        // Store block 2 with `commit_depth: Some(0)` so block 1 (parent of block 2) is
        // committed to disk AND journaled into `STATE_HISTORY`.
        let mut u2 = AccountUpdate::new(contract);
        u2.info = Some(AccountInfo {
            balance: U256::from(6_000_000u64),
            nonce: 10,
            ..Default::default()
        });
        let applied2 = store
            .apply_account_updates_batch(b1_hash, &[u2])
            .unwrap()
            .unwrap();
        let b2_root = applied2.state_trie_hash;
        let b2 = Block::new(
            BlockHeader {
                parent_hash: b1_hash,
                number: 2,
                state_root: b2_root,
                ..Default::default()
            },
            BlockBody::default(),
        );
        let b2_hash = b2.hash();
        store
            .store_block_updates(UpdateBatch {
                account_updates: applied2.state_updates,
                storage_updates: applied2.storage_updates,
                wiped_storages: applied2.wiped_storages,
                receipts: vec![(b2_hash, vec![])],
                blocks: vec![b2],
                code_updates: applied2.code_updates,
                commit_depth: Some(0),
                wait_for_flush: false,
            })
            .unwrap();

        // Install a deep-reorg overlay reverting block 1 back to genesis_root.
        store
            .install_overlay_for_reorg(1, 1, |_| None, false)
            .expect("install overlay");

        // Producer side MUST skip population while overlay serves `genesis_root`.
        let prep_handoff = Arc::new(PrewarmedTrieHandoff::for_host(genesis_root, false));
        let prep = store
            .prepare_decoded_trie_handoff(
                genesis_root,
                &prep_handoff,
                &[(contract, slots[0])],
                &[contract],
                None,
                None,
            )
            .unwrap();
        assert!(!prep.completed);
        assert_eq!(prep.admitted_nodes, 0);
        assert_eq!(prep_handoff.nodes_used(), 0);

        // Consumer side MUST detect `overlay_serves() == true`, bypass the handoff completely,
        // and read the exact canonical genesis state through the overlay.
        let ctx = store.open_trie_read_context(genesis_root).unwrap();
        assert!(ctx.overlay_serves());
        let st = ctx.open_state_trie_with_handoff(&stale_handoff).unwrap();
        let acct_rlp = st
            .get(&keccak_hash(contract.to_fixed_bytes()))
            .unwrap()
            .unwrap();
        let acct = AccountState::decode(&acct_rlp).unwrap();
        assert_eq!(acct.nonce, 5);
        assert_eq!(acct.balance, U256::from(1_000_000u64));
        let (hits, misses, mismatches) = stale_handoff.test_stats();
        assert_eq!((hits, misses, mismatches), (0, 0, 0));
    }

    #[test]
    fn handoff_byte_budget_charges_sparse_tables_and_resize_headroom() {
        let root = H256::from_low_u64_be(1);
        let leaf = Node::Leaf(LeafNode::new(
            Nibbles::from_bytes(&[0x33u8; 32]),
            vec![7; 40],
        ));

        // First insert into a fresh map must charge the full initial 4-bucket backing table.
        let first_table = map_table_bytes::<Box<[u8]>, (H256, Node)>(3);
        let tiny_limit = first_table / 2;
        let tiny = PrewarmedTrieHandoff::with_limits(root, 64, tiny_limit);
        let (_, auth1) = make_auth_node(&leaf, false);
        assert_eq!(
            tiny.insert_node(None, &[1, 2], auth1),
            HandoffInsertOutcome::BudgetFull,
            "initial backing table allocation must not bypass tight byte budget"
        );
        assert_eq!(tiny.nodes_used(), 0);
        assert_eq!(tiny.estimated_bytes(), 0);

        // Sparse multi-account storage maps: each new account allocates a new inner table;
        // enforce strict bound across growth boundaries.
        let sparse_limit = 8 * 1024;
        let sparse = PrewarmedTrieHandoff::with_limits(root, 1024, sparse_limit);
        let mut inserted = 0usize;
        let mut hit_cap = false;
        for i in 0u64..128 {
            let acct = H256::from_low_u64_be(i + 1);
            let (_, auth) = make_auth_node(&leaf, false);
            match sparse.insert_node(Some(acct), &[0, (i % 16) as u8], auth) {
                HandoffInsertOutcome::Inserted => inserted += 1,
                HandoffInsertOutcome::BudgetFull => {
                    hit_cap = true;
                    break;
                }
                other => panic!("unexpected outcome: {other:?}"),
            }
        }
        assert!(inserted > 0 && hit_cap);
        assert!(
            sparse.estimated_bytes() <= sparse_limit,
            "estimated_bytes {} exceeded max_bytes {sparse_limit}",
            sparse.estimated_bytes()
        );
    }

    #[test]
    fn handoff_seal_race_blocks_late_producer_between_check_and_lock() {
        use std::sync::Barrier;

        let handoff = Arc::new(PrewarmedTrieHandoff::for_host(
            H256::from_low_u64_be(9),
            false,
        ));
        let leaf = Node::Leaf(LeafNode::new(
            Nibbles::from_bytes(&[0x44u8; 32]),
            vec![5; 40],
        ));
        let (h, auth_leaf) = make_auth_node(&leaf, false);

        let before_lock_reached = Arc::new(Barrier::new(2));
        let seal_done = Arc::new(Barrier::new(2));

        let h_prod = Arc::clone(&handoff);
        let b1 = Arc::clone(&before_lock_reached);
        let b2 = Arc::clone(&seal_done);
        let producer = std::thread::spawn(move || {
            h_prod.insert_node_with_hooks(
                None,
                &[2, 5],
                auth_leaf,
                || {
                    b1.wait();
                    b2.wait();
                },
                || {},
            )
        });

        // Wait until producer has already passed the outer `is_sealed()` check.
        before_lock_reached.wait();
        // Consumer seals the handoff and observes bucket 2 before producer acquires the lock.
        handoff.seal();
        assert!(handoff.take_or_clone_node(None, &[2, 5], h, true).is_none());
        // Release producer: it MUST observe `guard.closed || sealed` under lock and return Sealed.
        seal_done.wait();
        assert_eq!(producer.join().unwrap(), HandoffInsertOutcome::Sealed);
        assert_eq!(handoff.nodes_used(), 0);
        assert!(handoff.take_or_clone_node(None, &[2, 5], h, true).is_none());
    }

    #[test]
    fn handoff_batch_hits_root_after_multiple_shard_keys_and_skips_uncovered_owners() {
        let root_hash = H256::from_low_u64_be(0xabc);
        let handoff = PrewarmedTrieHandoff::for_host(root_hash, false);
        assert!(handoff.is_empty());
        assert!(!handoff.has_state_nodes());

        let leaf_root = Node::Leaf(LeafNode::new(
            Nibbles::from_bytes(&[0x55u8; 32]),
            vec![3; 40],
        ));
        let (rh, auth_root) = make_auth_node(&leaf_root, true);
        let leaf_s0 = Node::Leaf(LeafNode::new(
            Nibbles::from_bytes(&[0x66u8; 32]),
            vec![4; 40],
        ));
        let (h0, auth_s0) = make_auth_node(&leaf_s0, false);

        assert_eq!(
            handoff.insert_node(None, &[], auth_root),
            HandoffInsertOutcome::Inserted
        );
        assert_eq!(
            handoff.insert_node(None, &[0, 1], auth_s0),
            HandoffInsertOutcome::Inserted
        );
        assert!(handoff.has_state_nodes());
        // No storage owners admitted -> Bloom filter rejects any storage owner in O(1).
        let acct_a = H256::from_low_u64_be(0x111);
        let acct_b = H256::from_low_u64_be(0x222);
        assert!(!handoff.may_have_storage_owner(acct_a));
        let (_, auth_acct_a) = make_auth_node(&leaf_s0, false);
        assert_eq!(
            handoff.insert_node(Some(acct_a), &[1, 2], auth_acct_a),
            HandoffInsertOutcome::Inserted
        );
        assert!(handoff.may_have_storage_owner(acct_a));
        assert!(!handoff.may_have_storage_owner(acct_b));

        // Order-independent batch: `[shard-0 key, shard-1 key, root]` MUST still hit root!
        let batch = vec![
            (Nibbles::from_hex(vec![0, 1]), h0),
            (Nibbles::from_hex(vec![1, 2]), H256::from_low_u64_be(999)),
            (Nibbles::default(), rh),
        ];
        let hits = handoff
            .take_or_clone_batch(None, &batch, true)
            .expect("expected hits for shard-0 and trailing root");
        assert!(hits[0].is_some(), "shard-0 key should hit");
        assert!(hits[1].is_none(), "shard-1 key should miss");
        assert!(
            hits[2].is_some(),
            "trailing root key must hit regardless of input order"
        );

        // All-miss batch returns `None` directly without allocating hits vector.
        let miss_batch = vec![
            (Nibbles::from_hex(vec![4, 1]), H256::from_low_u64_be(1)),
            (Nibbles::from_hex(vec![4, 2]), H256::from_low_u64_be(2)),
        ];
        assert!(
            handoff
                .take_or_clone_batch(None, &miss_batch, true)
                .is_none()
        );
    }

    #[test]
    fn handoff_seal_disqualifies_bucket_paused_after_under_lock_check() {
        use std::sync::Barrier;

        let handoff = Arc::new(PrewarmedTrieHandoff::for_host(
            H256::from_low_u64_be(11),
            false,
        ));
        let leaf_ok = Node::Leaf(LeafNode::new(
            Nibbles::from_bytes(&[0x77u8; 32]),
            vec![8; 40],
        ));
        let (h_ok, auth_ok) = make_auth_node(&leaf_ok, false);
        assert_eq!(
            handoff.insert_node(None, &[1, 0], auth_ok),
            HandoffInsertOutcome::Inserted
        );

        let leaf_late = Node::Leaf(LeafNode::new(
            Nibbles::from_bytes(&[0x88u8; 32]),
            vec![9; 40],
        ));
        let (h_late, auth_late) = make_auth_node(&leaf_late, false);

        let under_lock_reached = Arc::new(Barrier::new(2));
        let seal_returned = Arc::new(Barrier::new(2));

        let h_prod = Arc::clone(&handoff);
        let b1 = Arc::clone(&under_lock_reached);
        let b2 = Arc::clone(&seal_returned);
        let producer = std::thread::spawn(move || {
            h_prod.insert_node_with_hooks(
                None,
                &[3, 7],
                auth_late,
                || {},
                || {
                    b1.wait();
                    b2.wait();
                },
            )
        });

        // Producer is now holding bucket 3's lock AFTER its under-lock seal check.
        under_lock_reached.wait();
        // `seal()` MUST NOT block on bucket 3; it disqualifies bucket 3 and returns immediately.
        handoff.seal();
        seal_returned.wait();
        let _ = producer.join().unwrap();

        // Even after producer finishes inserting into bucket 3, consumers NEVER see a
        // post-`seal()` publication from bucket 3, while uncontended bucket 1 still hits!
        assert!(
            handoff
                .take_or_clone_node(None, &[3, 7], h_late, true)
                .is_none(),
            "contended bucket at seal() must remain permanently disqualified for consumers"
        );
        assert!(
            handoff
                .take_or_clone_batch(None, &[(Nibbles::from_hex(vec![3, 7]), h_late)], true)
                .is_none(),
            "batch read must also skip disqualified bucket"
        );
        assert!(
            handoff
                .take_or_clone_node(None, &[1, 0], h_ok, true)
                .is_some(),
            "uncontended bucket 1 must continue serving hits normally"
        );
    }

    #[test]
    fn handoff_byte_budget_accepts_exact_resize_from_8_to_16_buckets() {
        let leaf = Node::Leaf(LeafNode::new(
            Nibbles::from_bytes(&[0x99u8; 32]),
            vec![6; 40],
        ));
        let per_entry_heap =
            PrewarmedTrieHandoff::estimate_node_heap_bytes(&leaf).unwrap() + alloc_size_bound(2);
        let table_16 = buckets_table_bytes::<Box<[u8]>, (H256, Node)>(16);
        let table_32 = buckets_table_bytes::<Box<[u8]>, (H256, Node)>(32);
        assert!(table_32 > table_16);
        // Set budget strictly between the 16-bucket requirement (8 entries) and the old
        // over-projected 32-bucket cost so the 8th entry (at cap == 7 -> 16 buckets) MUST fit!
        let exact_budget_for_8 = 8 * per_entry_heap + table_16;
        assert!(exact_budget_for_8 < 8 * per_entry_heap + table_32);

        let handoff =
            PrewarmedTrieHandoff::with_limits(H256::from_low_u64_be(12), 64, exact_budget_for_8);
        for i in 0u8..8 {
            let (_, auth) = make_auth_node(&leaf, false);
            assert_eq!(
                handoff.insert_node(None, &[0, i], auth),
                HandoffInsertOutcome::Inserted,
                "entry #{i} must fit under exact 16-bucket resize accounting"
            );
        }
        assert_eq!(handoff.nodes_used(), 8);
        assert!(handoff.estimated_bytes() <= exact_budget_for_8);
    }

    #[test]
    fn handoff_malformed_empty_child_extension_fails_even_for_diverging_keys() {
        let ext = Node::Extension(ethrex_trie::node::ExtensionNode {
            prefix: Nibbles::from_hex(vec![1, 2]),
            child: NodeRef::Hash(NodeHash::default()),
        });
        // Key diverges from prefix `[1, 2]`: malformed empty child MUST still mark failed,
        // never clean terminal!
        let keys = vec![Nibbles::from_hex(vec![9, 9, 16])];
        let mut terminal = vec![false];
        let mut failed = vec![false];
        let mut out_children = Vec::new();
        expand_authenticated_node(
            &ext,
            &Nibbles::default(),
            &keys,
            0,
            1,
            0,
            &mut terminal,
            &mut failed,
            &mut out_children,
            &mut |_, _| true,
        );
        assert_eq!(failed, vec![true]);
        assert_eq!(terminal, vec![false]);
        assert!(out_children.is_empty());
    }

    #[test]
    fn budget_exhausted_latch_prevents_has_budget_spin_below_byte_cap() {
        let leaf = Node::Leaf(ethrex_trie::node::LeafNode::new(
            Nibbles::from_hex(vec![1, 2, 16]),
            vec![0xAB; 256],
        ));
        let (_, auth0) = make_auth_node(&leaf, false);
        let (_, auth1) = make_auth_node(&leaf, false);
        let per_entry_heap = PrewarmedTrieHandoff::estimate_node_heap_bytes(auth0.node()).unwrap()
            + alloc_size_bound(2);
        let table_4 = buckets_table_bytes::<Box<[u8]>, (H256, Node)>(4);
        // Leave `per_entry_heap - 1` slack bytes after inserting 1 node so `bytes_used < max_bytes`
        // yet a 2nd node cannot fit.
        let tight_bytes = table_4 + per_entry_heap + (per_entry_heap - 1);
        let handoff = PrewarmedTrieHandoff::with_limits(H256::from_low_u64_be(99), 64, tight_bytes);

        assert_eq!(
            handoff.insert_node(None, &[0, 0], auth0),
            HandoffInsertOutcome::Inserted
        );
        assert!(handoff.has_budget());
        assert!(handoff.estimated_bytes() < tight_bytes);

        assert_eq!(
            handoff.insert_node(None, &[0, 1], auth1),
            HandoffInsertOutcome::BudgetFull
        );
        assert!(
            handoff.estimated_bytes() < tight_bytes,
            "rejected insert must not inflate bytes_used"
        );
        assert!(
            !handoff.has_budget(),
            "budget_exhausted latch must flip has_budget() false immediately after BudgetFull"
        );
    }

    #[test]
    fn constrained_host_handoff_uses_full_slot_budget() {
        let root = H256::from_low_u64_be(42);
        let constrained = PrewarmedTrieHandoff::for_host(root, true);
        let unconstrained = PrewarmedTrieHandoff::for_host(root, false);
        assert_eq!(CONSTRAINED_PREWARM_HANDOFF_NODES, 24_576);
        assert_eq!(CONSTRAINED_PREWARM_HANDOFF_BYTES, 40 * 1024 * 1024);
        assert_eq!(constrained.max_nodes, CONSTRAINED_PREWARM_HANDOFF_NODES);
        assert_eq!(constrained.max_bytes, CONSTRAINED_PREWARM_HANDOFF_BYTES);
        assert_eq!(constrained.max_nodes, unconstrained.max_nodes);
        assert_eq!(constrained.max_bytes, unconstrained.max_bytes);
    }
}
