//! # Trie layering: in-memory diff-layers and deep-reorg overlay
//!
//! This module implements ethrex's two-tier in-memory trie cache that sits
//! between block execution and RocksDB. It is the read/write path for all
//! trie-node and flat-KV accesses during block execution and fork-choice
//! updates.
//!
//! ## Architecture overview
//!
//! ```text
//! ┌──────────────────────────────────────────────────────────┐
//! │  Block N+2  ──► Block N+1  ──► Block N (cache edge D)   │  TrieLayerCache
//! │  (newest layer)              (oldest cached layer)       │  (forward diff-layers)
//! └───────────────────────────┬──────────────────────────────┘
//!                             │ miss
//!                             ▼
//! ┌──────────────────────────────────────────────────────────┐
//! │  Overlay: reverse-diff [D..pivot+1] on the OLD chain     │  (installed only during
//! │  exposes the virtual state at `pivot` without touching   │   deep reorgs; None in
//! │  the on-disk trie.                                       │   steady state)
//! └───────────────────────────┬──────────────────────────────┘
//!                             │ miss (or no overlay)
//!                             ▼
//! ┌──────────────────────────────────────────────────────────┐
//! │  RocksDB on-disk state  (account/storage trie+flat KV)   │
//! └──────────────────────────────────────────────────────────┘
//! ```
//!
//! ## `TrieLayer` — one block's diff
//!
//! Each [`TrieLayer`] stores the trie-node writes produced by executing one
//! block (in regular sync) or one batch of ~1024 blocks (full sync / batch
//! mode). Layers are linked via a `parent` state-root field to form a
//! singly-linked chain from newest to oldest.
//!
//! ## `TrieLayerCache` — the forward cache
//!
//! [`TrieLayerCache`] is a `HashMap<state_root, Arc<TrieLayer>>` with an
//! index of which layers hold each key. When the chain reaches
//! `commit_threshold` layers the oldest eligible layer is flushed to
//! RocksDB and removed from the map. Two thresholds are used:
//! - **128** — regular block-by-block execution.
//! - **4** — full sync / batch mode (one layer ≈ 1 GB of state diffs).
//!
//! ## `Overlay` — the deep-reorg bridge
//!
//! When a fork-choice update targets a head whose ancestor state was flushed
//! past the layer-cache edge `D`, ethrex builds an [`Overlay`] by replaying
//! the [`STATE_HISTORY`](crate::api::tables::STATE_HISTORY) journal entries
//! for blocks `[D, D-1, ..., pivot+1]` in descending order.  The overlay
//! holds the accumulated reverse-diff, exposing the virtual state at `pivot`
//! without mutating RocksDB.
//!
//! ## `TrieWrapper::get` — the read cascade
//!
//! [`TrieWrapper`] is the [`ethrex_trie::TrieDB`] implementation used during
//! block execution. Its `get` method follows a strict priority order:
//!
//! 1. **Layer cache** — forward layers on the new chain (keyed by state-root
//!    chain from the executing block back to the oldest in-memory layer).
//! 2. **Overlay** — if installed, the reverse-diff that reconstructs the
//!    pivot state. A layer hit pre-empts the overlay; an overlay hit pre-empts
//!    disk. `Some(None)` from the overlay means the key was absent at the
//!    pivot (caller must treat as missing, not fall through to disk, because
//!    disk still holds the old chain's value).
//! 3. **Disk** — RocksDB, queried only when both cache and overlay miss.
//!
//! ## Cache swap on deep reorg
//!
//! [`Store::install_overlay_for_reorg`](crate::store::Store::install_overlay_for_reorg)
//! atomically replaces the layer cache with a fresh empty cache that has the
//! newly built overlay pre-installed. Side-chain blocks `[pivot+1 .. new_head]`
//! are then executed via the normal `add_block` path; each block's reads
//! cascade through the overlay and each commit adds a new forward layer.
//! On the first commit the reconciliation step folds the overlay entries and
//! the new layer together into a single atomic RocksDB write batch, then
//! clears the overlay.

use ethrex_common::{
    H256,
    seeded_hash::{SeededHashMap, SeededHashSet, SeededState},
    types::BlockNumber,
};
use fastbloom::AtomicBloomFilter;
use hashbrown::HashTable;
use rustc_hash::FxHashMap;
use std::{
    collections::{HashMap, hash_map::Entry},
    fmt,
    hash::{BuildHasher, BuildHasherDefault, Hasher},
    sync::{
        Arc, OnceLock, PoisonError, RwLock,
        atomic::{AtomicUsize, Ordering},
    },
};

use ethrex_rlp::decode::RLPDecode;
use ethrex_trie::{Nibbles, Node, TrieDB, TrieError};

use crate::{
    api::{StorageBackend, tables::STATE_HISTORY},
    error::StoreError,
    journal::{JournalDecodeError, JournalEntry},
    trie::classify_trie_key,
};

const FALSE_POSITIVE_RATE: f64 = 0.02;

/// Encoded trie node updates for a single trie (`(path, rlp_or_empty_tombstone)`).
pub type TrieNodeUpdates = Vec<(Nibbles, Vec<u8>)>;
/// Per-account storage trie updates (`(hashed_account_address, storage_node_updates)`).
pub type StorageTrieUpdates = Vec<(H256, TrieNodeUpdates)>;

/// Immutable per-layer node table indexed by a compact `hashbrown::HashTable<u32>` keyed with
/// the owning [`FlatIndex`]'s unmasked [`SeededState`] hash.
///
/// Storing `u32` positions keeps the probe table ~10x smaller than `HashMap<Vec<u8>, Vec<u8>>`
/// (fitting hot top-layer control bytes and indices in L2), lets lookups hash a key once across
/// the top layer, [`FlatIndex`], and candidate layers, and packs all deduplicated keys into one
/// contiguous `key_arena` to eliminate per-node key allocations during `apply_trie_phase1` and
/// eviction (`into_vec` materializes owned key buffers only when a layer commits to disk).
#[derive(Debug, Clone)]
struct LayerNodes {
    table: HashTable<u32>,
    /// Single contiguous arena holding all deduplicated node keys for this layer, eliminating
    /// thousands of per-node `Vec<u8>` heap allocations during `apply_trie_phase1` and frees
    /// on layer commit/eviction while keeping key probes cache-local.
    key_arena: Vec<u8>,
    entries: Vec<(usize, usize, Vec<u8>)>,
}

impl LayerNodes {
    /// Builds a deduplicated `LayerNodes` (last-write-wins for exact-key duplicates, including
    /// empty tombstones) and returns the deduplicated raw seeded hashes for [`FlatIndex`]
    /// indexing. Checked before index publication so an entry-count overflow or unwind never
    /// leaves orphaned index entries.
    #[cfg(test)]
    fn from_key_values(
        key_values: Vec<(Nibbles, Vec<u8>)>,
        hasher: &SeededState,
    ) -> (Self, Vec<u64>) {
        let len = key_values.len();
        let total_key_bytes: usize = key_values.iter().map(|(p, _)| p.len()).sum();
        let mut table: HashTable<u32> = HashTable::with_capacity(len);
        let mut key_arena: Vec<u8> = Vec::with_capacity(total_key_bytes);
        let mut entries: Vec<(usize, usize, Vec<u8>)> = Vec::with_capacity(len);
        let mut hashes: Vec<u64> = Vec::with_capacity(len);
        for (path, value) in key_values {
            Self::insert_entry(
                &mut table,
                &mut key_arena,
                &mut entries,
                &mut hashes,
                path.as_ref(),
                value,
                hasher,
            );
        }
        (
            Self {
                table,
                key_arena,
                entries,
            },
            hashes,
        )
    }

    /// Direct builder from `(account_updates, storage_updates)` that avoids allocating an
    /// intermediate `Vec<(Nibbles, Vec<u8>)>` or per-key `Vec<u8>` heap buffers. Preserves
    /// exact storage-then-account last-write-wins deduplication semantics.
    fn from_trie_updates(
        account_updates: TrieNodeUpdates,
        storage_updates: StorageTrieUpdates,
        hasher: &SeededState,
    ) -> (Self, Vec<u64>) {
        let mut len = account_updates.len();
        let mut total_key_bytes: usize = account_updates.iter().map(|(p, _)| p.len()).sum();
        for (_, nodes) in &storage_updates {
            len = len.saturating_add(nodes.len());
            for (path, _) in nodes {
                total_key_bytes =
                    total_key_bytes.saturating_add(66usize.saturating_add(path.len()));
            }
        }
        let mut table: HashTable<u32> = HashTable::with_capacity(len);
        let mut key_arena: Vec<u8> = Vec::with_capacity(total_key_bytes);
        let mut entries: Vec<(usize, usize, Vec<u8>)> = Vec::with_capacity(len);
        let mut hashes: Vec<u64> = Vec::with_capacity(len);
        let mut key_scratch: Vec<u8> = Vec::with_capacity(132);
        for (account_hash, nodes) in storage_updates {
            if nodes.is_empty() {
                continue;
            }
            let head = account_leaf_key(&account_hash);
            let mut prefix = [0u8; 66];
            prefix[..65].copy_from_slice(&head);
            prefix[65] = 17;
            for (path, value) in nodes {
                key_scratch.clear();
                key_scratch.extend_from_slice(&prefix);
                key_scratch.extend_from_slice(path.as_ref());
                Self::insert_entry(
                    &mut table,
                    &mut key_arena,
                    &mut entries,
                    &mut hashes,
                    key_scratch.as_slice(),
                    value,
                    hasher,
                );
            }
        }
        for (path, value) in account_updates {
            Self::insert_entry(
                &mut table,
                &mut key_arena,
                &mut entries,
                &mut hashes,
                path.as_ref(),
                value,
                hasher,
            );
        }
        (
            Self {
                table,
                key_arena,
                entries,
            },
            hashes,
        )
    }

    #[inline]
    fn insert_entry(
        table: &mut HashTable<u32>,
        key_arena: &mut Vec<u8>,
        entries: &mut Vec<(usize, usize, Vec<u8>)>,
        hashes: &mut Vec<u64>,
        key: &[u8],
        value: Vec<u8>,
        hasher: &SeededState,
    ) {
        let raw_hash = hasher.hash_one(key);
        match table.entry(
            raw_hash,
            |&idx| {
                usize::try_from(idx)
                    .ok()
                    .and_then(|i| entries.get(i))
                    .is_some_and(|&(start, len, _)| &key_arena[start..start + len] == key)
            },
            |&idx| {
                usize::try_from(idx)
                    .ok()
                    .and_then(|i| hashes.get(i).copied())
                    .unwrap_or(0)
            },
        ) {
            hashbrown::hash_table::Entry::Occupied(occ) => {
                let existing_idx = *occ.get();
                if let Ok(i) = usize::try_from(existing_idx)
                    && let Some((_, _, slot_val)) = entries.get_mut(i)
                {
                    *slot_val = value;
                }
            }
            hashbrown::hash_table::Entry::Vacant(vac) => {
                let pos = u32::try_from(entries.len())
                    .expect("TrieLayer node count exceeds u32::MAX entries");
                let key_start = key_arena.len();
                key_arena.extend_from_slice(key);
                entries.push((key_start, key.len(), value));
                hashes.push(raw_hash);
                vac.insert(pos);
            }
        }
    }

    #[inline]
    fn get_with_hash(&self, raw_hash: u64, key: &[u8]) -> Option<&Vec<u8>> {
        let entries = &self.entries;
        let key_arena = &self.key_arena;
        let &pos = self.table.find(raw_hash, |&idx| {
            usize::try_from(idx)
                .ok()
                .and_then(|i| entries.get(i))
                .is_some_and(|&(start, len, _)| &key_arena[start..start + len] == key)
        })?;
        let idx = usize::try_from(pos).ok()?;
        entries.get(idx).map(|(_, _, v)| v)
    }

    fn keys(&self) -> impl Iterator<Item = &[u8]> {
        self.entries
            .iter()
            .map(|&(start, len, _)| &self.key_arena[start..start + len])
    }

    fn into_vec(self) -> Vec<(Vec<u8>, Vec<u8>)> {
        let key_arena = &self.key_arena;
        self.entries
            .into_iter()
            .map(|(start, len, value)| (key_arena[start..start + len].to_vec(), value))
            .collect()
    }
}

#[derive(Debug, Clone)]
struct TrieLayer {
    /// Seeded via the owning [`FlatIndex`]'s [`SeededState`]: these are the paths a block's
    /// state writes touch, which contracts choose.
    nodes: LayerNodes,
    parent: H256,
    id: usize,
    /// Number of the block whose post-state this layer represents. Used by the
    /// journal write path so a commit can record the entry under the correct
    /// block number (not the in-flight block whose insertion triggered the commit).
    block_number: BlockNumber,
    /// Hash of the block whose post-state this layer represents.
    block_hash: H256,
    /// Sorted, deduplicated hashed account addresses whose storage trie was wiped in this
    /// layer (`removed || removed_storage`). Acts as a barrier stopping flat-KV storage
    /// lookups from seeing pre-wipe rows in older layers or on disk, and directs
    /// `commit_to_disk` to remove those stale `STORAGE_FLATKEYVALUE` rows (with journaling).
    wiped_storages: Vec<H256>,
}

/// The layers a lookup from one state root visits, newest to oldest: the layer at that root,
/// then each parent that is still a layer in the same cache.
type LayerChain = Arc<[Arc<TrieLayer>]>;

/// A [`LayerChain`] together with whether the parent walk it came from loops, and what a
/// lookup through the [`FlatIndex`] needs to know about its layer ids.
struct ResolvedChain {
    layers: LayerChain,
    /// The parent links loop back onto a layer already in `layers`, so a lookup that misses
    /// every layer would never reach the on-disk state.
    cyclic: bool,
    /// Layer ids strictly decrease along `layers`, so a higher id means a layer nearer the
    /// start of the chain and the layers with ids below any bound form a suffix of it.
    /// Layers inserted before their parent break this.
    monotonic: bool,
    /// Hashed account addresses whose storage trie was wiped in any layer of `layers`.
    /// Empty (zero heap allocation) in steady state on post-Cancun chains; even when non-empty,
    /// unrelated accounts still take the O(1) indexed fast path.
    wiped_accounts: SeededHashSet<H256>,
    /// Lowest layer id in `layers`.
    min_id: usize,
    /// For a monotonic chain, entry `id - min_id` is the position in `layers` of the layer
    /// with that id, or [`NOT_IN_CHAIN`]. Empty when the chain is not monotonic, or when its
    /// ids are too spread out for a table; ids are then found by binary search.
    positions: Box<[u32]>,
}

/// Marks an id of [`ResolvedChain::positions`] that belongs to no layer of the chain.
const NOT_IN_CHAIN: u32 = u32::MAX;

impl ResolvedChain {
    fn new(layers: Vec<Arc<TrieLayer>>, cyclic: bool) -> Self {
        let monotonic = layers.windows(2).all(|pair| pair[0].id > pair[1].id);
        let mut wiped_accounts = SeededHashSet::default();
        for layer in &layers {
            if !layer.wiped_storages.is_empty() {
                wiped_accounts.extend(layer.wiped_storages.iter().copied());
            }
        }
        let min_id = layers
            .iter()
            .map(|layer| layer.id)
            .min()
            .unwrap_or(usize::MAX);
        let max_id = layers.iter().map(|layer| layer.id).max().unwrap_or(0);
        // The ids of a monotonic chain are usually consecutive, or nearly so (other forks'
        // layers take the ids in between); a table far larger than the chain is not worth it.
        let span = max_id.saturating_sub(min_id).saturating_add(1);
        let table_fits = span <= layers.len().saturating_mul(4).saturating_add(64);
        let positions = if monotonic && table_fits {
            let mut positions = vec![NOT_IN_CHAIN; span];
            for (position, layer) in layers.iter().enumerate() {
                if let (Some(slot), Ok(position)) = (
                    positions.get_mut(layer.id - min_id),
                    u32::try_from(position),
                ) {
                    *slot = position;
                }
            }
            positions.into_boxed_slice()
        } else {
            Box::default()
        };
        Self {
            layers: layers.into(),
            cyclic,
            monotonic,
            wiped_accounts,
            min_id,
            positions,
        }
    }

    /// Incrementally prepends a newly inserted non-cyclic `new_layer` onto its already-resolved
    /// non-cyclic `parent` chain, avoiding an O(depth) HashMap walk on every forward append while
    /// producing an identical [`ResolvedChain`] to [`Self::new`].
    fn prepend(new_layer: Arc<TrieLayer>, parent: &Self) -> Self {
        debug_assert!(!parent.cyclic);
        let new_id = new_layer.id;
        let mut layers = Vec::with_capacity(parent.layers.len() + 1);
        layers.push(new_layer);
        layers.extend(parent.layers.iter().cloned());
        let monotonic = parent.monotonic && layers.get(1).is_none_or(|second| new_id > second.id);
        let wiped_accounts =
            if parent.wiped_accounts.is_empty() && layers[0].wiped_storages.is_empty() {
                SeededHashSet::default()
            } else {
                let mut set = parent.wiped_accounts.clone();
                set.extend(layers[0].wiped_storages.iter().copied());
                set
            };
        let min_id = parent.min_id.min(new_id);
        let max_id = if monotonic {
            new_id
        } else {
            layers.iter().map(|layer| layer.id).max().unwrap_or(0)
        };
        let span = max_id.saturating_sub(min_id).saturating_add(1);
        let table_fits = span <= layers.len().saturating_mul(4).saturating_add(64);
        let positions = if monotonic && table_fits {
            let mut positions = vec![NOT_IN_CHAIN; span];
            for (position, layer) in layers.iter().enumerate() {
                if let (Some(slot), Ok(position)) = (
                    positions.get_mut(layer.id - min_id),
                    u32::try_from(position),
                ) {
                    *slot = position;
                }
            }
            positions.into_boxed_slice()
        } else {
            Box::default()
        };
        Self {
            layers: layers.into(),
            cyclic: false,
            monotonic,
            wiped_accounts,
            min_id,
            positions,
        }
    }

    /// Whether lookups on this chain may go through the [`FlatIndex`]. They need the ids
    /// ordered along the chain, and a chain that loops has to be walked so that a miss
    /// still panics as the parent walk does.
    fn indexed(&self) -> bool {
        self.monotonic && !self.cyclic
    }

    /// The layer of this (monotonic) chain with id `id`, if any.
    #[inline]
    fn layer_with_id(&self, id: usize) -> Option<&TrieLayer> {
        let offset = id.checked_sub(self.min_id)?;
        if self.positions.is_empty() {
            // Ids decrease along the chain.
            let position = self
                .layers
                .binary_search_by(|layer| id.cmp(&layer.id))
                .ok()?;
            return self.layers.get(position).map(Arc::as_ref);
        }
        let position = *self.positions.get(offset)?;
        if position == NOT_IN_CHAIN {
            return None;
        }
        self.layers
            .get(usize::try_from(position).ok()?)
            .map(Arc::as_ref)
    }

    /// The layers of this (monotonic) chain with ids below `bound`: a suffix of the chain.
    #[inline]
    fn layers_below(&self, bound: usize) -> &[Arc<TrieLayer>] {
        if self.min_id >= bound {
            return &[];
        }
        let start = self.layers.partition_point(|layer| layer.id >= bound);
        self.layers.get(start..).unwrap_or_default()
    }

    /// The lookup without the index: the first layer along the chain that holds `key`.
    fn walk(&self, raw_hash: u64, key: &[u8]) -> Option<&Vec<u8>> {
        for layer in self.layers.iter() {
            if let Some(value) = layer.nodes.get_with_hash(raw_hash, key) {
                return Some(value);
            }
        }
        if self.cyclic {
            // TODO: check if this is possible in practice
            // This can't happen in L1, due to system contracts irreversibly modifying state
            // at each block.
            // On L2, if no transactions are included in a block, the state root remains the same,
            // but we handle that case in put_batch. It may happen, however, if someone modifies
            // state with a privileged tx and later reverts it (since it doesn't update nonce).
            panic!("State cycle found");
        }
        None
    }
}

/// Number of shards of a [`FlatIndex`]. Each has its own lock, so a lookup contends only
/// with the lookups and the writer that use the same shard.
const INDEX_SHARDS: usize = 256;

/// Hasher of the [`FlatIndex`] shard maps. Their keys are already seeded hashes, so they are
/// used as they are instead of being hashed again.
#[derive(Default)]
struct NoHashHasher(u64);

impl Hasher for NoHashHasher {
    fn write(&mut self, bytes: &[u8]) {
        // Shard maps only hash `u64` keys, which take `write_u64`. Anything else is folded in
        // so that it still hashes deterministically.
        for byte in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(*byte);
        }
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = value;
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

type BuildNoHash = BuildHasherDefault<NoHashHasher>;

/// Ids of the layers that hold a key with a given index hash, ascending and without repeats.
/// Up to 6 `u32` layer ids fit inline in the same 32 bytes as `One(usize) / Many(Vec<usize>)`,
/// eliminating heap allocations and pointer chases for keys touched by 1..=6 layers in the window
/// while preserving amortized O(1) appends on spilled hot paths.
#[derive(Debug)]
enum Versions {
    Inline { len: u8, ids: [u32; 6] },
    Many(Vec<usize>),
}

const _: () = assert!(std::mem::size_of::<Versions>() == 32);

impl Versions {
    #[inline]
    fn one(id: usize) -> Self {
        if let Ok(id32) = u32::try_from(id) {
            Self::Inline {
                len: 1,
                ids: [id32, 0, 0, 0, 0, 0],
            }
        } else {
            Self::Many(vec![id])
        }
    }

    fn insert(&mut self, id: usize) {
        match self {
            Versions::Inline { len, ids } => {
                let n = usize::from(*len).min(ids.len());
                if let Ok(id32) = u32::try_from(id) {
                    let used = &ids[..n];
                    let pos = if used.last().is_none_or(|&last| last < id32) {
                        n
                    } else {
                        match used.binary_search(&id32) {
                            Ok(_) => return,
                            Err(pos) => pos,
                        }
                    };
                    if n < ids.len() {
                        ids.copy_within(pos..n, pos + 1);
                        ids[pos] = id32;
                        *len = u8::try_from(n + 1).unwrap_or(6);
                        return;
                    }
                    // Spill 6 inline ids + 1 new id to heap.
                    let mut next = Vec::with_capacity(n + 1);
                    for &existing in &ids[..pos] {
                        next.push(existing as usize);
                    }
                    next.push(id);
                    for &existing in &ids[pos..n] {
                        next.push(existing as usize);
                    }
                    *self = Versions::Many(next);
                } else {
                    // `id > u32::MAX`: every inline `u32` is strictly smaller than `id`.
                    let mut next = Vec::with_capacity(n + 1);
                    for &existing in &ids[..n] {
                        next.push(existing as usize);
                    }
                    next.push(id);
                    *self = Versions::Many(next);
                }
            }
            // Layers are indexed in id order, so this is nearly always an O(1) amortized push.
            Versions::Many(ids) => match ids.last() {
                Some(&last) if last >= id => {
                    if let Err(pos) = ids.binary_search(&id) {
                        ids.insert(pos, id);
                    }
                }
                _ => ids.push(id),
            },
        }
    }

    /// Removes `id`, returning whether no id is left.
    fn remove(&mut self, id: usize) -> bool {
        match self {
            Versions::Inline { len, ids } => {
                let n = usize::from(*len).min(ids.len());
                let Ok(id32) = u32::try_from(id) else {
                    return n == 0;
                };
                if let Ok(pos) = ids[..n].binary_search(&id32) {
                    ids.copy_within(pos + 1..n, pos);
                    ids[n - 1] = 0;
                    *len = u8::try_from(n - 1).unwrap_or(0);
                }
                *len == 0
            }
            Versions::Many(ids) => {
                if let Ok(pos) = ids.binary_search(&id) {
                    ids.remove(pos);
                }
                if ids.is_empty() {
                    return true;
                }
                if ids.len() <= 6
                    && ids
                        .last()
                        .is_some_and(|&max_id| u32::try_from(max_id).is_ok())
                {
                    let mut inline = [0u32; 6];
                    for (dst, &src) in inline.iter_mut().zip(ids.iter()) {
                        if let Ok(v32) = u32::try_from(src) {
                            *dst = v32;
                        }
                    }
                    *self = Versions::Inline {
                        len: u8::try_from(ids.len()).unwrap_or(6),
                        ids: inline,
                    };
                }
                false
            }
        }
    }

    #[cfg(test)]
    fn push_all_into(&self, out: &mut Vec<usize>) {
        match self {
            Versions::Inline { len, ids } => {
                let n = usize::from(*len).min(ids.len());
                for &id in &ids[..n] {
                    out.push(id as usize);
                }
            }
            Versions::Many(ids) => out.extend_from_slice(ids),
        }
    }
}

/// One shard of a [`FlatIndex`], on a cache line of its own so that taking its lock does not
/// slow down the threads using the neighbouring shards.
#[repr(align(64))]
struct IndexShard(RwLock<HashMap<u64, Versions, BuildNoHash>>);

/// Maps the hash of every key held by a layer to the ids of the layers that hold it, so that a
/// lookup probes the layers that may hold the key instead of every layer of its chain.
///
/// One index is shared by a [`TrieLayerCache`] and all its clones, and so by every snapshot
/// readers hold while a writer changes a clone. An entry `(hash, id)` exists from before the
/// layer `id` can be seen (`put_batch` indexes a layer before inserting it, and other threads
/// see it only once the clone is published) until `commit` removes the layer from a clone,
/// while older snapshots may still hold it. Before removing any entry, `commit` raises
/// [`retired_below`](Self::retired_below) above the removed ids, so a lookup always knows which
/// layers of its snapshot it can no longer find through the index:
/// - a layer with an id at or above the watermark has every entry in the index;
/// - a layer with an id below it may have lost some or all of them, and is probed directly.
///
/// A hash names candidate layers only: two keys can share a 64-bit hash, so every candidate is
/// probed with the key itself, and lookups stay exact whatever the hashes are.
///
/// A shard whose lock was poisoned is still used: a panic during an insertion leaves entries
/// of a layer that is never published (the clone is dropped while unwinding), and one during a
/// removal leaves entries of layers already below the watermark. Lookups are exact either way.
struct FlatIndex {
    shards: Box<[IndexShard]>,
    /// Seeded like the layer maps: the keys are the paths a block's writes touch, which
    /// contracts choose.
    hasher: SeededState,
    /// The last layer id handed out, starting at 1. Shared by every clone, so an id is never
    /// given twice, not even after a clone that indexed a layer is dropped unpublished: an
    /// entry can never name a different layer than the one it was made for.
    last_id: AtomicUsize,
    /// Every layer whose entries `commit` has removed, or is removing, has an id below this.
    /// It only grows.
    retired_below: AtomicUsize,
    /// Mask applied to every hash, so tests can force collisions.
    #[cfg(test)]
    hash_mask: u64,
}

impl fmt::Debug for FlatIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlatIndex")
            .field("last_id", &self.last_id.load(Ordering::Relaxed))
            .field("retired_below", &self.retired_below.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl FlatIndex {
    fn new() -> Self {
        Self {
            shards: (0..INDEX_SHARDS)
                .map(|_| IndexShard(RwLock::default()))
                .collect(),
            hasher: SeededState::default(),
            last_id: AtomicUsize::new(0),
            retired_below: AtomicUsize::new(0),
            #[cfg(test)]
            hash_mask: u64::MAX,
        }
    }

    #[inline]
    fn raw_hash(&self, key: &[u8]) -> u64 {
        self.hasher.hash_one(key)
    }

    #[inline(always)]
    fn mask_hash(&self, raw_hash: u64) -> u64 {
        #[cfg(test)]
        let raw_hash = raw_hash & self.hash_mask;
        raw_hash
    }

    #[inline]
    fn hash(&self, key: &[u8]) -> u64 {
        self.mask_hash(self.raw_hash(key))
    }

    /// The shard of `hash`, picked from bits the shard maps do not use: they place an entry by
    /// the low bits of its hash and tag it with the top seven.
    #[inline]
    fn shard_index(hash: u64) -> usize {
        (hash >> 32) as usize % INDEX_SHARDS
    }

    #[inline]
    fn shard(&self, hash: u64) -> &RwLock<HashMap<u64, Versions, BuildNoHash>> {
        &self.shards[Self::shard_index(hash)].0
    }

    fn next_layer_id(&self) -> usize {
        // Reserve `usize::MAX` so `retired_below = highest_retired + 1` always stays exclusive.
        let prev = self.last_id.fetch_add(1, Ordering::Relaxed);
        assert!(prev < usize::MAX - 1, "FlatIndex layer id exhausted");
        prev + 1
    }

    /// The current watermark: layers with lower ids may be missing from the index.
    #[inline]
    fn retired_below(&self) -> usize {
        self.retired_below.load(Ordering::Acquire)
    }

    /// Groups precomputed index hashes by shard: shard `s` gets
    /// `grouped[bounds[s]..bounds[s + 1]]`. Runs inline on the caller (persist worker) so
    /// trie-layer publication never depends on the global Rayon pool.
    fn group_hashes_by_shard(hashes: Vec<u64>) -> (Vec<u64>, [usize; INDEX_SHARDS + 1]) {
        let mut bounds = [0usize; INDEX_SHARDS + 1];
        for hash in &hashes {
            bounds[Self::shard_index(*hash) + 1] += 1;
        }
        for shard in 0..INDEX_SHARDS {
            bounds[shard + 1] += bounds[shard];
        }
        let mut next = bounds;
        let mut grouped = vec![0u64; hashes.len()];
        for hash in hashes {
            let slot = &mut next[Self::shard_index(hash)];
            grouped[*slot] = hash;
            *slot += 1;
        }
        (grouped, bounds)
    }

    /// Runs `apply` on every shard that has hashes, holding that shard's write lock once for
    /// all of them. Runs inline on the caller (persist worker) so trie-layer publication never
    /// blocks on the global Rayon pool. When `shrink_excess` is true (retirement), shards whose
    /// capacity greatly exceeds their live entry count are compacted so post-sync memory is
    /// reclaimed.
    fn update_shards_hashed(
        &self,
        hashes: Vec<u64>,
        shrink_excess: bool,
        apply: impl Fn(&mut HashMap<u64, Versions, BuildNoHash>, u64),
    ) {
        let (grouped, bounds) = Self::group_hashes_by_shard(hashes);
        for shard in 0..INDEX_SHARDS {
            let shard_hashes = &grouped[bounds[shard]..bounds[shard + 1]];
            if shard_hashes.is_empty() {
                continue;
            }
            let mut map = self.shards[shard]
                .0
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            for hash in shard_hashes {
                apply(&mut map, *hash);
            }
            if shrink_excess && map.capacity() > 64 && map.capacity() > map.len().saturating_mul(4)
            {
                let target = map.len().saturating_mul(2);
                map.shrink_to(target);
            }
        }
    }

    /// Indexes the deduplicated keys of layer `id` from their precomputed raw seeded hashes.
    /// Must run before the layer can be seen.
    fn insert_layer_raw_hashes(&self, id: usize, raw_hashes: Vec<u64>) {
        #[cfg(test)]
        let index_hashes: Vec<u64> = raw_hashes.into_iter().map(|h| self.mask_hash(h)).collect();
        #[cfg(not(test))]
        let index_hashes = raw_hashes;
        self.update_shards_hashed(index_hashes, false, |map, hash| {
            map.entry(hash)
                .and_modify(|versions| versions.insert(id))
                .or_insert_with(|| Versions::one(id));
        });
    }

    /// Stops lookups from trusting the index for the layers `commit` removed: raises the
    /// watermark above every removed id first, then drops their entries.
    fn retire<'a>(&self, layers: impl Iterator<Item = &'a TrieLayer> + Clone) {
        let Some(highest) = layers.clone().map(|layer| layer.id).max() else {
            return;
        };
        self.raise_watermark(highest);
        for layer in layers {
            self.remove_layer(layer);
        }
    }

    /// Makes every layer with an id up to `highest_retired` count as retired. Must happen
    /// before any of their entries is removed.
    fn raise_watermark(&self, highest_retired: usize) {
        self.retired_below
            .fetch_max(highest_retired.saturating_add(1), Ordering::AcqRel);
    }

    /// Drops the entries of `layer`, which must already be below the watermark.
    fn remove_layer(&self, layer: &TrieLayer) {
        let hashes: Vec<u64> = layer.nodes.keys().map(|key| self.hash(key)).collect();
        self.update_shards_hashed(hashes, true, |map, hash| {
            if let Entry::Occupied(mut versions) = map.entry(hash)
                && versions.get_mut().remove(layer.id)
            {
                versions.remove();
            }
        });
    }

    /// An index that keeps only the hash bits in `mask`, so tests can make keys collide.
    #[cfg(test)]
    fn with_hash_mask(mask: u64) -> Self {
        Self {
            hash_mask: mask,
            ..Self::new()
        }
    }

    /// Every `(hash, id)` entry of the index.
    #[cfg(test)]
    fn entries(&self) -> std::collections::BTreeSet<(u64, usize)> {
        let mut entries = std::collections::BTreeSet::new();
        let mut ids = Vec::new();
        for shard in self.shards.iter() {
            let map = shard.0.read().unwrap_or_else(PoisonError::into_inner);
            for (hash, versions) in map.iter() {
                ids.clear();
                versions.push_all_into(&mut ids);
                for &id in &ids {
                    entries.insert((*hash, id));
                }
            }
        }
        entries
    }
}

/// Maximum number of fully materialized [`ResolvedChain`]s retained across clones and
/// appends in a [`TrieLayerCache`]. Bounding retained chains to a small constant keeps memory
/// strictly `O(depth)` (never quadratic `O(depth^2)`) on long uncommitted branches while still
/// keeping the active tip (and up to a few concurrent fork heads) resolved in O(1).
const MAX_CACHED_RESOLVED_CHAINS: usize = 4;

/// One layer as held by a [`TrieLayerCache`], plus the chain lookups from its root walk.
struct LayerEntry {
    layer: Arc<TrieLayer>,
    /// Resolved on the first lookup from this root (or incrementally prepended on forward
    /// append), against the `layers` map that holds this entry. Every mutation that removes
    /// layers, changes `overlay`, or inserts an out-of-order parent calls
    /// [`TrieLayerCache::clear_chains`], so a chain always matches the map it is read from and
    /// never keeps alive a layer that map dropped.
    chain: OnceLock<Arc<ResolvedChain>>,
    /// Memoized result of whether this layer's ancestry reaches the installed overlay's pivot
    /// (`Overlay::serves_root()`). Preserved on `Clone` and forward appends; cleared in
    /// [`TrieLayerCache::clear_chains`], `set_overlay`, and `clear_overlay` so `overlay_serves`
    /// is O(1) after the first read per layer.
    reaches_overlay: OnceLock<bool>,
}

impl LayerEntry {
    fn clone_without_chain(&self) -> Self {
        let reaches_overlay = OnceLock::new();
        if let Some(&reaches) = self.reaches_overlay.get() {
            let _ = reaches_overlay.set(reaches);
        }
        Self {
            layer: Arc::clone(&self.layer),
            chain: OnceLock::new(),
            reaches_overlay,
        }
    }

    fn clone_with_chain(&self, resolved: Arc<ResolvedChain>) -> Self {
        let chain = OnceLock::new();
        let _ = chain.set(resolved);
        let reaches_overlay = OnceLock::new();
        if let Some(&reaches) = self.reaches_overlay.get() {
            let _ = reaches_overlay.set(reaches);
        }
        Self {
            layer: Arc::clone(&self.layer),
            chain,
            reaches_overlay,
        }
    }
}

impl Clone for LayerEntry {
    fn clone(&self) -> Self {
        let chain = OnceLock::new();
        if let Some(resolved) = self.chain.get() {
            let _ = chain.set(Arc::clone(resolved));
        }
        let reaches_overlay = OnceLock::new();
        if let Some(&reaches) = self.reaches_overlay.get() {
            let _ = reaches_overlay.set(reaches);
        }
        Self {
            layer: Arc::clone(&self.layer),
            chain,
            reaches_overlay,
        }
    }
}

impl fmt::Debug for LayerEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.layer.fmt(f)
    }
}

/// Shared single-hash lookup below the already-probed top layer `top_id` of `chain`.
#[inline]
fn find_below_top<'a>(
    index: &FlatIndex,
    chain: &'a ResolvedChain,
    top_id: usize,
    raw_hash: u64,
    key: &[u8],
) -> Option<&'a Vec<u8>> {
    if chain.layers.len() <= 1 && !chain.cyclic {
        return None;
    }
    let index_hash = index.mask_hash(raw_hash);
    let shard = index
        .shard(index_hash)
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    let versions = shard.get(&index_hash);
    // Read after the shard: if `commit` removed an entry of a layer this chain still
    // holds before the shard was read, it raised the watermark above that layer before
    // removing the entry, so this value already counts the layer as retired.
    let retired_below = index.retired_below();
    // Every layer at or above the watermark has all its entries, so with no entry for the
    // hash and no layer below the watermark, no layer of the chain holds the key.
    if versions.is_none() && chain.min_id >= retired_below {
        return None;
    }
    if !chain.indexed() {
        drop(shard);
        return chain.walk(raw_hash, key);
    }
    // Candidates newest first, starting strictly below `top_id` (which was already
    // probed), skipping any layers newer than the requested historical root.
    if let Some(versions) = versions {
        match versions {
            Versions::Inline { len, ids } => {
                let len = usize::from(*len).min(ids.len());
                let inline_ids = *ids;
                // Copy the 20-byte inline array out and release the shard lock before
                // probing candidate layer tables.
                drop(shard);
                for &id32 in inline_ids[..len].iter().rev() {
                    let id = id32 as usize;
                    if id >= top_id {
                        continue;
                    }
                    if id < retired_below {
                        break;
                    }
                    if let Some(layer) = chain.layer_with_id(id)
                        && let Some(value) = layer.nodes.get_with_hash(raw_hash, key)
                    {
                        return Some(value);
                    }
                }
            }
            Versions::Many(ids) => {
                let slice: &[usize] = ids;
                let cut = if slice.last().is_some_and(|&last| last < top_id) {
                    slice.len()
                } else {
                    slice.partition_point(|&id| id < top_id)
                };
                for &id in slice[..cut].iter().rev() {
                    if id < retired_below {
                        break;
                    }
                    if let Some(layer) = chain.layer_with_id(id)
                        && let Some(value) = layer.nodes.get_with_hash(raw_hash, key)
                    {
                        return Some(value);
                    }
                }
                drop(shard);
            }
        }
    } else {
        drop(shard);
    }
    // No layer at or above the watermark holds the key. The ones below it, which the
    // index may no longer name, are the oldest of the chain: probe them in chain order.
    chain
        .layers_below(retired_below)
        .iter()
        .find_map(|layer| layer.nodes.get_with_hash(raw_hash, key))
}

/// Block-pinned lookup handle for one `(TrieLayerCache snapshot, state_root)` pair.
///
/// Resolves `layers.get(&state_root)`, the ancestor [`ResolvedChain`], and the deep-reorg
/// overlay gate once per block (in `TrieReadContext`, `PinnedState`, and [`TrieWrapper`]),
/// eliminating repeated root-map lookups, `OnceLock` checks, and redundant hashing during
/// merkleization and execution.
#[derive(Clone)]
pub struct PinnedTrieRoot {
    index: Arc<FlatIndex>,
    chain: Option<Arc<ResolvedChain>>,
    overlay: Option<Arc<Overlay>>,
}

impl PinnedTrieRoot {
    /// Whether this pinned root has neither resident diff-layers nor an active overlay.
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.chain.is_none() && self.overlay.is_none()
    }

    /// Whether this pinned root is served by an active deep-reorg overlay.
    #[inline]
    pub fn overlay_serves(&self) -> bool {
        self.overlay.is_some()
    }

    /// Looks up `key` in the pinned overlay, if this root is served by one.
    #[inline]
    pub fn lookup_overlay(&self, key: &[u8]) -> Option<Option<Vec<u8>>> {
        let overlay = self.overlay.as_ref()?;
        let cf = OverlayCf::classify_by_key_length(key.len());
        overlay.lookup(cf, key)
    }

    pub fn lookup_overlay_with<R>(
        &self,
        key: &[u8],
        f: impl FnOnce(Option<&[u8]>) -> R,
    ) -> Option<R> {
        let overlay = self.overlay.as_ref()?;
        let cf = OverlayCf::classify_by_key_length(key.len());
        overlay.lookup_with(cf, key, f)
    }

    #[inline]
    fn find(&self, key: &[u8]) -> Option<&Vec<u8>> {
        let chain = self.chain.as_ref()?;
        let top_layer = chain.layers.first()?;
        let raw_hash = self.index.raw_hash(key);
        if let Some(value) = top_layer.nodes.get_with_hash(raw_hash, key) {
            return Some(value);
        }
        find_below_top(&self.index, chain, top_layer.id, raw_hash, key)
    }

    /// Zero-copy lookup against the pinned chain.
    #[inline]
    pub fn get_with<R>(&self, key: &[u8], f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        self.find(key).map(|value| f(value))
    }

    /// Storage-slot lookup against the pinned chain respecting per-layer storage-wipe barriers.
    #[inline]
    pub fn get_storage_slot_with<R>(
        &self,
        account_hash: H256,
        leaf_key: &[u8],
        f: impl FnOnce(&[u8]) -> R,
    ) -> Option<R> {
        let chain = self.chain.as_ref()?;
        if chain.wiped_accounts.is_empty() || !chain.wiped_accounts.contains(&account_hash) {
            return self.get_with(leaf_key, f);
        }
        let raw_hash = self.index.raw_hash(leaf_key);
        for layer in chain.layers.iter() {
            if let Some(value) = layer.nodes.get_with_hash(raw_hash, leaf_key) {
                return Some(f(value));
            }
            if layer.wiped_storages.binary_search(&account_hash).is_ok() {
                return Some(f(&[]));
            }
        }
        None
    }
}
/// In-memory cache of trie diff-layers, one per block (or batch in full sync), forming a
/// newest->oldest chain via `parent` down to the on-disk state.
///
/// Disk commits are gated on a canonical safe-commit root (`safe_commit_root`): a layer is
/// flushed only when that root is canonical and deep enough that it lands on the ancestor
/// walk. `H256::zero()` means "no safe commit point yet", so nothing is flushed and the
/// on-disk genesis state is never pruned. A [`FlatIndex`] shared by all clones tells lookups
/// which layers hold a key, and short-circuits those for keys absent from every layer.
pub struct TrieLayerCache {
    /// Where every key of every layer is, shared with all clones. Also hands out layer ids.
    index: Arc<FlatIndex>,
    /// Number of layers after which we should commit to the database.
    pub(crate) commit_threshold: usize,
    layers: FxHashMap<H256, LayerEntry>,
    /// Optional in-memory overlay bridging on-disk state at the cache edge `D` to the
    /// virtual state at a deep-reorg pivot. When installed, reads that miss the layer
    /// chain consult the overlay before falling through to disk. `None` in steady state.
    overlay: Option<Arc<Overlay>>,
    /// The canonical safe-commit state root, computed by the Store after each forkchoice update.
    ///
    /// `H256::zero()` means "no safe commit point yet". Read by
    /// [`get_commitable`](Self::get_commitable) to gate disk commits.
    pub(crate) safe_commit_root: Arc<RwLock<H256>>,
    /// Block hashes whose post-state was persisted through `put_batch` (`block_hash -> state_root`),
    /// including root-preserving blocks (`parent == state_root`) and blocks colliding on an already
    /// cached `state_root`. Bounded in size so long-running nodes stay within a fixed memory cap.
    validated_blocks: SeededHashMap<H256, H256>,
    /// FIFO insertion order for `validated_blocks`, used to evict only the oldest entries
    /// instead of clearing the entire cache at rollover.
    validated_blocks_order: std::collections::VecDeque<H256>,
    /// Hashed account addresses whose storage trie was wiped in any currently resident layer.
    /// Empty in steady state on post-Cancun chains; even when non-empty, unrelated accounts
    /// take the O(1) fast path without walking the layer chain.
    wiped_accounts: SeededHashSet<H256>,
    /// Number of entries in `layers` whose `chain` `OnceLock` is currently populated.
    /// Strictly bounded to `<= MAX_CACHED_RESOLVED_CHAINS` at publication, append, and clone
    /// so retained chain metadata is always `O(depth)` (never quadratic `O(depth^2)`).
    cached_chain_count: AtomicUsize,
}

/// Returns `Some(cutoff_id)` when more than [`MAX_CACHED_RESOLVED_CHAINS`] entries currently hold
/// a materialized [`ResolvedChain`], where `cutoff_id` is the smallest `layer.id` among the
/// [`MAX_CACHED_RESOLVED_CHAINS`] newest populated entries. Because every layer id is unique,
/// keeping `entry.layer.id >= cutoff_id` retains at most [`MAX_CACHED_RESOLVED_CHAINS`] chains
/// with zero heap allocation.
fn excess_chain_cutoff_id(layers: &FxHashMap<H256, LayerEntry>) -> Option<usize> {
    let mut top = [0usize; MAX_CACHED_RESOLVED_CHAINS];
    let mut populated = 0usize;
    for entry in layers.values() {
        if entry.chain.get().is_none() {
            continue;
        }
        let id = entry.layer.id;
        if populated < MAX_CACHED_RESOLVED_CHAINS {
            top[populated] = id;
            populated += 1;
        } else {
            populated += 1;
            let mut min_idx = 0;
            for i in 1..MAX_CACHED_RESOLVED_CHAINS {
                if top[i] < top[min_idx] {
                    min_idx = i;
                }
            }
            if id > top[min_idx] {
                top[min_idx] = id;
            }
        }
    }
    if populated <= MAX_CACHED_RESOLVED_CHAINS {
        return None;
    }
    top.into_iter().min()
}

impl Clone for TrieLayerCache {
    fn clone(&self) -> Self {
        let cutoff_id = excess_chain_cutoff_id(&self.layers);
        let mut kept_chains = 0usize;
        let layers = self
            .layers
            .iter()
            .map(|(&root, entry)| {
                let can_keep = kept_chains < MAX_CACHED_RESOLVED_CHAINS
                    && cutoff_id.is_none_or(|cutoff| entry.layer.id >= cutoff);
                let cloned = if can_keep && let Some(resolved) = entry.chain.get() {
                    kept_chains += 1;
                    entry.clone_with_chain(Arc::clone(resolved))
                } else {
                    entry.clone_without_chain()
                };
                (root, cloned)
            })
            .collect();
        Self {
            index: Arc::clone(&self.index),
            commit_threshold: self.commit_threshold,
            layers,
            overlay: self.overlay.clone(),
            safe_commit_root: Arc::clone(&self.safe_commit_root),
            validated_blocks: self.validated_blocks.clone(),
            validated_blocks_order: self.validated_blocks_order.clone(),
            wiped_accounts: self.wiped_accounts.clone(),
            cached_chain_count: AtomicUsize::new(kept_chains),
        }
    }
}

impl fmt::Debug for TrieLayerCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let safe_commit = match self.safe_commit_root.read() {
            Ok(guard) => format!("{:?}", *guard),
            Err(_) => "<poisoned>".to_string(),
        };
        f.debug_struct("TrieLayerCache")
            .field("index", &self.index)
            .field("commit_threshold", &self.commit_threshold)
            .field("layers", &self.layers)
            .field("overlay", &self.overlay)
            .field("safe_commit_root", &safe_commit)
            .finish()
    }
}

impl TrieLayerCache {
    /// Creates a new cache with the given commit threshold and a shared safe-commit-root cell.
    ///
    /// The `safe_commit_root` Arc is shared with [`Store`](crate::Store) so that the Store
    /// can update the cell without replacing the cache Arc.
    /// `H256::zero()` in the cell means "no safe commit point yet".
    pub fn new_with_safe_commit(
        commit_threshold: usize,
        safe_commit_root: Arc<RwLock<H256>>,
    ) -> Self {
        Self {
            index: Arc::new(FlatIndex::new()),
            layers: Default::default(),
            commit_threshold,
            overlay: None,
            safe_commit_root,
            validated_blocks: Default::default(),
            validated_blocks_order: Default::default(),
            wiped_accounts: SeededHashSet::default(),
            cached_chain_count: AtomicUsize::new(0),
        }
    }

    /// Installs an overlay on this cache. Subsequent reads that miss the layer chain
    /// will consult the overlay before falling through to disk. Replaces any
    /// previously-installed overlay.
    pub fn set_overlay(&mut self, overlay: Arc<Overlay>) {
        self.clear_chains();
        self.overlay = Some(overlay);
    }

    /// Removes any installed overlay. Idempotent.
    pub fn clear_overlay(&mut self) {
        self.clear_chains();
        self.overlay = None;
    }

    /// Returns a reference to the installed overlay, if any.
    pub fn overlay(&self) -> Option<&Arc<Overlay>> {
        self.overlay.as_ref()
    }

    /// Whether a reader at `state_root` should consult the installed overlay.
    ///
    /// The overlay reconstructs the pivot's state ([`Overlay::serves_root`]); the
    /// new-chain layers built on top of it during replay descend from that pivot in
    /// `self.layers`. Only those "consuming" roots may see overlay values; every other
    /// reader (an eth_call/getProof at the old cache-edge `D`, a late disk-rooted layer
    /// whose ancestry does not pass through the pivot, or any unrelated historical root)
    /// must fall through to disk, which still holds that root's canonical state while
    /// the overlay is alive. Returns `false` when no overlay is installed.
    pub fn overlay_serves(&self, state_root: H256) -> bool {
        let Some(overlay) = self.overlay.as_ref() else {
            return false;
        };
        let pivot = overlay.serves_root();
        if state_root == pivot {
            return true;
        }
        let Some(entry) = self.layers.get(&state_root) else {
            return false;
        };
        *entry
            .reaches_overlay
            .get_or_init(|| self.chain_passes_through(entry.layer.parent, pivot))
    }

    /// Looks up `key` in the installed overlay. Three-state return:
    /// - `None` ; no overlay installed, or overlay does not contain the key. Caller
    ///   should fall through to disk.
    /// - `Some(None)` ; overlay says the key did not exist at the pivot. Caller
    ///   should treat as missing without consulting disk (disk still holds the OLD
    ///   chain's value).
    /// - `Some(Some(v))` ; overlay says the key had value `v` at the pivot. Caller
    ///   should return `v` without consulting disk.
    ///
    /// CF is determined by the key's length, matching `BackendTrieDB::table_for_key`.
    #[cfg(test)]
    pub fn lookup_overlay(&self, key: &[u8]) -> Option<Option<Vec<u8>>> {
        let overlay = self.overlay.as_ref()?;
        let cf = OverlayCf::classify_by_key_length(key.len());
        overlay.lookup(cf, key)
    }

    /// Returns true if a layer with the given `state_root` is present in the cache.
    /// Used by callers (engine API, deep-reorg orchestrator) to decide whether a
    /// parent state is reachable through forward execution or requires overlay
    /// construction.
    pub fn contains(&self, state_root: H256) -> bool {
        self.layers.contains_key(&state_root)
    }

    /// Returns true if `block_hash` was persisted with `state_root` via `put_batch` (covering
    /// cached layers, root-preserving blocks, and blocks sharing an existing `state_root`).
    pub fn contains_block(&self, state_root: H256, block_hash: H256) -> bool {
        self.validated_blocks.get(&block_hash) == Some(&state_root)
            || self
                .layers
                .get(&state_root)
                .is_some_and(|entry| entry.layer.block_hash == block_hash)
    }

    /// Returns true if `block_hash` was recorded as validated through `put_batch`.
    pub fn has_validated_block(&self, block_hash: H256) -> bool {
        self.validated_blocks.contains_key(&block_hash)
            || self
                .layers
                .values()
                .any(|entry| entry.layer.block_hash == block_hash)
    }

    /// Removes and retires a detached orphan layer AND any detached descendants whose ancestry
    /// passes through `state_root`, so a reachable replacement layer inserted with a newer ID
    /// never inherits lower-ID children that a later `commit` would prune.
    pub(crate) fn evict_layer(&mut self, state_root: H256) {
        self.clear_chains();
        let to_evict: Vec<H256> = self
            .layers
            .keys()
            .copied()
            .filter(|&root| self.chain_passes_through(root, state_root))
            .collect();
        let mut removed_layers = Vec::with_capacity(to_evict.len());
        for root in to_evict {
            if let Some(removed) = self.layers.remove(&root) {
                removed_layers.push(removed.layer);
            }
        }
        if !removed_layers.is_empty() {
            self.index.retire(removed_layers.iter().map(Arc::as_ref));
        }
    }

    fn record_validated_block(&mut self, block_hash: H256, state_root: H256) {
        const MAX_VALIDATED_BLOCKS: usize = 8192;
        if let Some(existing) = self.validated_blocks.get_mut(&block_hash) {
            *existing = state_root;
            return;
        }
        // Evict BEFORE inserting the newly validated block so the block just validated is
        // never discarded at rollover (even for root-preserving blocks on the current disk root).
        if self.validated_blocks.len() >= MAX_VALIDATED_BLOCKS {
            let layers = &self.layers;
            // First drop entries whose state_root is no longer cached.
            self.validated_blocks
                .retain(|_, root| layers.contains_key(root));
            self.validated_blocks_order
                .retain(|h| self.validated_blocks.contains_key(h));
            // If still at cap (e.g. many root-preserving blocks on a live root), evict only
            // the oldest entries FIFO so recently-validated blocks are never wiped at rollover.
            while self.validated_blocks.len() >= MAX_VALIDATED_BLOCKS {
                if let Some(oldest) = self.validated_blocks_order.pop_front() {
                    self.validated_blocks.remove(&oldest);
                } else {
                    break;
                }
            }
        }
        self.validated_blocks.insert(block_hash, state_root);
        self.validated_blocks_order.push_back(block_hash);
    }

    /// Returns this cache's commit threshold. Used by the deep-reorg path so a
    /// freshly-constructed replacement cache inherits the same threshold.
    pub fn commit_threshold(&self) -> usize {
        self.commit_threshold
    }

    /// Looks up a trie node `key` starting from the layer identified by `state_root`,
    /// walking the parent chain toward older layers.
    ///
    /// Returns `Some(value)` from the first (newest) layer that contains the key, or `None`
    /// if no layer has it (callers then fall through to the on-disk trie).
    ///
    /// The parent chain is resolved once per root and cache value (see [`LayerEntry::chain`]),
    /// and the [`FlatIndex`] names the layers of the chain that may hold the key, so a lookup
    /// usually probes one layer instead of every layer down to the one that holds it.
    #[cfg(test)]
    pub fn get(&self, state_root: H256, key: &[u8]) -> Option<Vec<u8>> {
        self.get_with(state_root, key, |v| v.to_vec())
    }

    /// Zero-copy variant of [`get`](Self::get): passes the cached slice directly to `f`
    /// without cloning the underlying `Vec<u8>`.
    #[inline]
    pub fn get_with<R>(
        &self,
        state_root: H256,
        key: &[u8],
        f: impl FnOnce(&[u8]) -> R,
    ) -> Option<R> {
        let entry = self.layers.get(&state_root)?;
        let raw_hash = self.index.raw_hash(key);
        // The layer at the root holds every node on the paths its block rewrote, which the
        // lookups from that root traverse first, so it answers a large share of them, and every
        // lookup from the root probes it, so its map is likely in cache. Answering those from it
        // skips the index's reads (the shard, its entry, the ids of a key many layers wrote).
        // The walk starts at this layer too, so answering from it first returns what the walk
        // returns.
        if let Some(value) = entry.layer.nodes.get_with_hash(raw_hash, key) {
            return Some(f(value));
        }
        if let Some(chain) = entry.chain.get() {
            return find_below_top(&self.index, chain, entry.layer.id, raw_hash, key)
                .map(|value| f(value));
        }
        let chain = self.resolve_or_cache_chain(state_root, entry);
        find_below_top(&self.index, &chain, entry.layer.id, raw_hash, key).map(|value| f(value))
    }

    /// Pins `state_root` against this immutable cache snapshot so repeated lookups (e.g.
    /// across a block's execution and merkleization) skip `layers.get(&state_root)`,
    /// `OnceLock` chain resolution, and `overlay_serves` ancestry checks.
    pub fn pin_root(&self, state_root: H256) -> PinnedTrieRoot {
        let chain = self
            .layers
            .get(&state_root)
            .map(|entry| self.resolve_or_cache_chain(state_root, entry));
        let overlay = self
            .overlay_serves(state_root)
            .then(|| self.overlay.as_ref().map(Arc::clone))
            .flatten();
        PinnedTrieRoot {
            index: Arc::clone(&self.index),
            chain,
            overlay,
        }
    }

    /// Attempts to reserve one slot within [`MAX_CACHED_RESOLVED_CHAINS`] before publishing a
    /// newly resolved chain into an entry's `OnceLock`.
    fn try_reserve_cached_chain_slot(&self) -> bool {
        let mut current = self.cached_chain_count.load(Ordering::Acquire);
        while current < MAX_CACHED_RESOLVED_CHAINS {
            match self.cached_chain_count.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
        false
    }

    /// Returns `entry`'s resolved chain, caching it in `entry.chain` only while the cache holds
    /// fewer than [`MAX_CACHED_RESOLVED_CHAINS`] materialized chains. When the budget is already
    /// full (e.g. concurrent historical-root scans), resolves on demand without retaining the
    /// chain in `self.layers`, keeping retained metadata strictly `O(depth)`.
    fn resolve_or_cache_chain(&self, state_root: H256, entry: &LayerEntry) -> Arc<ResolvedChain> {
        if let Some(chain) = entry.chain.get() {
            return Arc::clone(chain);
        }
        let resolved = Arc::new(self.resolve_chain(state_root));
        if self.try_reserve_cached_chain_slot() {
            match entry.chain.set(Arc::clone(&resolved)) {
                Ok(()) => resolved,
                Err(_) => {
                    // Another reader published this exact entry concurrently; refund our slot.
                    self.cached_chain_count.fetch_sub(1, Ordering::AcqRel);
                    Arc::clone(
                        entry
                            .chain
                            .get()
                            .expect("OnceLock set failed because entry was already populated"),
                    )
                }
            }
        } else {
            resolved
        }
    }

    /// Collects the layers a lookup from `state_root` visits: the layer at `state_root`, then
    /// each parent while it is still a layer in this cache, newest to oldest.
    ///
    /// A walk that returns to `state_root`, or that would visit more layers than the cache
    /// holds (a loop further down the chain), stops there and is marked cyclic.
    fn resolve_chain(&self, state_root: H256) -> ResolvedChain {
        let mut layers = Vec::new();
        let mut cyclic = false;
        let mut current = state_root;
        while let Some(entry) = self.layers.get(&current) {
            if layers.len() == self.layers.len() {
                cyclic = true;
                break;
            }
            layers.push(Arc::clone(&entry.layer));
            current = entry.layer.parent;
            if current == state_root {
                cyclic = true;
                break;
            }
        }
        ResolvedChain::new(layers, cyclic)
    }

    /// Drops every resolved [`LayerChain`]. Each in-place change to `layers` calls this before
    /// any lookup can run again, since it may shorten or extend the chain of any root.
    fn clear_chains(&mut self) {
        for entry in self.layers.values_mut() {
            entry.chain.take();
            entry.reaches_overlay.take();
        }
        *self.cached_chain_count.get_mut() = 0;
    }

    /// Determines whether a disk commit should happen by checking whether the safe-commit root
    /// appears on the ancestor chain starting from `parent_state_root`.
    ///
    /// Returns `Some(safe_commit_root)` when the root is found on the ancestor walk; `None`
    /// when the cell is zero, poisoned, or the root is not on the walk. The bounded-walk
    /// cycle guard caps the walk at `layers.len()` steps to ensure termination.
    pub fn get_commitable(&self, parent_state_root: H256) -> Option<H256> {
        // (a) Read the safe-commit root; a poisoned lock is treated as "not ready".
        let safe_root = *self.safe_commit_root.read().ok()?;
        // (b) Zero means no safe commit point yet; commit nothing.
        if safe_root.is_zero() {
            return None;
        }
        // (c) The executed parent IS the safe-commit root. Still requires a layer: a
        // canonical root need not have one (`put_batch` skips blocks whose state root equals
        // their parent's, which on L2 is every empty block). Branch (d) gets this for free
        // by walking `layers`.
        if parent_state_root == safe_root {
            return self.has_layer(safe_root).then_some(safe_root);
        }
        // (d) Walk the layer parent-chain from parent_state_root looking for safe_root.
        let mut current = parent_state_root;
        let mut steps = 0usize;
        let max_steps = self.layers.len();
        while let Some(entry) = self.layers.get(&current) {
            if current == safe_root {
                return Some(safe_root);
            }
            let next = entry.layer.parent;
            // Cycle guard: if walking would return to the walk start, stop.
            if next == parent_state_root {
                return None;
            }
            steps += 1;
            // Bounded-walk safeguard: a mid-chain cycle (e.g. B→C→B) would not be
            // caught by the start-of-walk guard above. Capping at layers.len() steps
            // ensures the loop always terminates.
            if steps > max_steps {
                return None;
            }
            current = next;
        }
        // (e) Reached chain bottom (root not in layers / already on disk) without matching safe_root.
        None
    }

    /// Depth-only commit gate for single-canonical-chain re-execution (full sync, block
    /// import, startup state regeneration).
    ///
    /// Walks the parent chain from `state_root`, counting layers, and returns the state root of
    /// the layer that is `threshold` layers deep — committing purely by depth, ignoring the
    /// canonical [`safe_commit_root`](Self::safe_commit_root) cell.
    ///
    /// Used only where the node extends a single canonical chain (these paths never execute
    /// competing forks), so the non-canonical-commit hazard that the canonical gate guards
    /// against cannot occur. The canonical gate keys on the `head - 128` safe-commit root, which
    /// these paths never advance (nothing is canonicalized until a later forkchoice update), so
    /// it would never flush during re-execution; this depth gate bounds memory instead.
    pub(crate) fn get_commitable_by_depth(
        &self,
        mut state_root: H256,
        threshold: usize,
    ) -> Option<H256> {
        let mut counter = 0;
        while let Some(entry) = self.layers.get(&state_root) {
            counter += 1;
            if counter >= threshold {
                return Some(state_root);
            }
            state_root = entry.layer.parent;
        }
        None
    }

    /// Returns the layer `keep_depth` below `state_root` once at least `max_layers` layers sit
    /// at or below that depth, or those layers together hold at least `max_keys` entries.
    pub(crate) fn get_commitable_by_depth_batched(
        &self,
        mut state_root: H256,
        keep_depth: usize,
        max_layers: usize,
        max_keys: usize,
    ) -> Option<H256> {
        let keep_depth = keep_depth.max(1);
        let max_layers = max_layers.max(1);
        let mut depth = 0usize;
        let mut commit_root = None;
        let mut committable_layers = 0usize;
        let mut committable_keys = 0usize;
        while let Some(entry) = self.layers.get(&state_root) {
            depth += 1;
            if depth == keep_depth {
                commit_root = Some(state_root);
            }
            if depth >= keep_depth {
                committable_layers += 1;
                committable_keys = committable_keys.saturating_add(entry.layer.nodes.entries.len());
                if committable_layers >= max_layers || committable_keys >= max_keys {
                    return commit_root;
                }
            }
            state_root = entry.layer.parent;
        }
        None
    }

    /// Inserts a new diff-layer into the cache, keyed by `state_root` and pointing to `parent`.
    ///
    /// In regular sync each call adds one block's trie diffs. In full sync (batch mode), each
    /// call adds diffs for an entire batch of ~1024 blocks.
    ///
    /// Storage-slot lookup that respects per-layer storage-wipe barriers.
    ///
    /// When `account_hash` was not wiped by any resident layer (checked in O(1) via
    /// `wiped_accounts`), delegates directly to [`Self::get_with`]. Only for an account whose
    /// storage was wiped in a resident layer does it walk the layer chain newest-to-oldest: a
    /// slot write in a layer wins, while encountering a layer that wiped `account_hash` returns
    /// `Some(f(&[]))` (absent/zero) and stops before any older layer or on-disk stale row.
    pub fn get_storage_slot_with<R>(
        &self,
        state_root: H256,
        account_hash: H256,
        leaf_key: &[u8],
        f: impl FnOnce(&[u8]) -> R,
    ) -> Option<R> {
        if self.wiped_accounts.is_empty() || !self.wiped_accounts.contains(&account_hash) {
            return self.get_with(state_root, leaf_key, f);
        }
        let entry = self.layers.get(&state_root)?;
        let raw_hash = self.index.raw_hash(leaf_key);
        let search = |chain: &ResolvedChain| {
            for layer in chain.layers.iter() {
                if let Some(value) = layer.nodes.get_with_hash(raw_hash, leaf_key) {
                    return Some(f(value));
                }
                if layer.wiped_storages.binary_search(&account_hash).is_ok() {
                    return Some(f(&[]));
                }
            }
            None
        };
        if let Some(chain) = entry.chain.get() {
            return search(chain);
        }
        let chain = self.resolve_or_cache_chain(state_root, entry);
        search(&chain)
    }

    /// No-ops if `parent == state_root` (empty block with no state change), or if `state_root`
    /// is already present (duplicate insertion guard).
    #[cfg(test)]
    pub fn put_batch(
        &mut self,
        parent: H256,
        state_root: H256,
        block_number: BlockNumber,
        block_hash: H256,
        key_values: Vec<(Nibbles, Vec<u8>)>,
    ) {
        self.put_batch_with_wipes(
            parent,
            state_root,
            block_number,
            block_hash,
            key_values,
            Vec::new(),
        );
    }

    /// Like [`Self::put_batch`], also recording hashed account addresses whose storage trie was
    /// wiped in this layer so flat-KV readers observe an immediate wipe barrier and disk commits
    /// delete stale `STORAGE_FLATKEYVALUE` rows.
    #[cfg(test)]
    pub fn put_batch_with_wipes(
        &mut self,
        parent: H256,
        state_root: H256,
        block_number: BlockNumber,
        block_hash: H256,
        key_values: Vec<(Nibbles, Vec<u8>)>,
        wiped_storages: Vec<H256>,
    ) {
        let has_updates = !key_values.is_empty();
        self.put_layer_inner(
            parent,
            state_root,
            block_number,
            block_hash,
            has_updates,
            wiped_storages,
            |hasher| LayerNodes::from_key_values(key_values, hasher),
        );
    }

    /// Direct variant of [`Self::put_batch_with_wipes`] consuming `(account_updates, storage_updates)`
    /// without building an intermediate `Vec<(Nibbles, Vec<u8>)>`.
    #[allow(clippy::too_many_arguments)]
    pub fn put_trie_updates_with_wipes(
        &mut self,
        parent: H256,
        state_root: H256,
        block_number: BlockNumber,
        block_hash: H256,
        account_updates: TrieNodeUpdates,
        storage_updates: StorageTrieUpdates,
        wiped_storages: Vec<H256>,
    ) {
        let has_updates =
            !account_updates.is_empty() || storage_updates.iter().any(|(_, n)| !n.is_empty());
        self.put_layer_inner(
            parent,
            state_root,
            block_number,
            block_hash,
            has_updates,
            wiped_storages,
            |hasher| LayerNodes::from_trie_updates(account_updates, storage_updates, hasher),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn put_layer_inner(
        &mut self,
        parent: H256,
        state_root: H256,
        block_number: BlockNumber,
        block_hash: H256,
        has_updates: bool,
        mut wiped_storages: Vec<H256>,
        build_nodes: impl FnOnce(&SeededState) -> (LayerNodes, Vec<u64>),
    ) {
        self.record_validated_block(block_hash, state_root);
        if parent == state_root && !has_updates && wiped_storages.is_empty() {
            return;
        } else if parent == state_root {
            // L1 always changes the state root (system contracts run even on empty blocks), so
            // this should not happen there. L2 can legitimately keep the same root on empty blocks
            // because it has no system contract calls.
            tracing::trace!("parent == state_root but key_values not empty");
            return;
        }
        if self.layers.contains_key(&state_root) {
            tracing::warn!("tried to insert a state_root that's already inserted");
            return;
        }

        // Build and deduplicate `LayerNodes` first (computing each key's raw seeded hash once
        // and validating `u32` positions) before publishing to the shared `FlatIndex`. The index
        // still names the layer before any lookup can reach it via `self.layers.insert`.
        let (nodes, raw_hashes) = build_nodes(&self.index.hasher);
        let id = self.index.next_layer_id();
        self.index.insert_layer_raw_hashes(id, raw_hashes);

        wiped_storages.sort_unstable();
        wiped_storages.dedup();
        if !wiped_storages.is_empty() {
            self.wiped_accounts.extend(wiped_storages.iter().copied());
        }

        let layer = Arc::new(TrieLayer {
            nodes,
            parent,
            id,
            block_number,
            block_hash,
            wiped_storages,
        });
        // An existing entry's chain or `reaches_overlay` can change only if some resident layer
        // was waiting for `state_root` as its missing parent (out-of-order insertion). On the
        // normal forward-append path no existing chain is affected: move the parent's resolved
        // chain forward onto the new child (so linear branches retain only O(depth) metadata,
        // never O(depth^2)) and cap total cached chains at `MAX_CACHED_RESOLVED_CHAINS`.
        let has_waiting_child = self
            .layers
            .values()
            .any(|existing| existing.layer.parent == state_root);
        let (chain, reaches_overlay) = if has_waiting_child {
            self.clear_chains();
            (OnceLock::new(), OnceLock::new())
        } else {
            let chain = OnceLock::new();
            let reaches_overlay = OnceLock::new();
            if let Some(parent_entry) = self.layers.get_mut(&parent) {
                if let Some(parent_chain) = parent_entry.chain.take() {
                    let count = self.cached_chain_count.get_mut();
                    *count = count.saturating_sub(1);
                    if !parent_chain.cyclic {
                        let _ = chain.set(Arc::new(ResolvedChain::prepend(
                            Arc::clone(&layer),
                            &parent_chain,
                        )));
                    }
                } else {
                    // Fork off an ancestor whose chain was not cached: resolve the ancestor once
                    // so the new fork tip starts pre-resolved (bounded below to `<= MAX_CACHED_RESOLVED_CHAINS`).
                    let parent_chain = self.resolve_chain(parent);
                    if !parent_chain.cyclic {
                        let _ = chain.set(Arc::new(ResolvedChain::prepend(
                            Arc::clone(&layer),
                            &parent_chain,
                        )));
                    }
                }
                if let Some(overlay) = &self.overlay {
                    let pivot = overlay.serves_root();
                    if parent == pivot {
                        let _ = reaches_overlay.set(true);
                    } else if let Some(parent_entry) = self.layers.get(&parent)
                        && let Some(&reaches) = parent_entry.reaches_overlay.get()
                    {
                        let _ = reaches_overlay.set(reaches);
                    }
                }
            } else {
                // `parent` is not in `self.layers` and `parent != state_root`, so the chain has
                // length 1 and cannot be cyclic.
                let _ = chain.set(Arc::new(ResolvedChain::new(
                    vec![Arc::clone(&layer)],
                    false,
                )));
                if let Some(overlay) = &self.overlay {
                    let _ = reaches_overlay.set(parent == overlay.serves_root());
                }
            }
            (chain, reaches_overlay)
        };
        if chain.get().is_some() {
            // Ensure room for the newly appended tip chain while strictly preserving
            // `cached_chain_count <= MAX_CACHED_RESOLVED_CHAINS`.
            if *self.cached_chain_count.get_mut() >= MAX_CACHED_RESOLVED_CHAINS {
                let oldest_root = self
                    .layers
                    .iter()
                    .filter(|(_, entry)| entry.chain.get().is_some())
                    .min_by_key(|(_, entry)| entry.layer.id)
                    .map(|(&root, _)| root);
                if let Some(oldest_root) = oldest_root
                    && let Some(oldest_entry) = self.layers.get_mut(&oldest_root)
                    && oldest_entry.chain.take().is_some()
                {
                    let count = self.cached_chain_count.get_mut();
                    *count = count.saturating_sub(1);
                }
            }
            *self.cached_chain_count.get_mut() += 1;
        }
        self.layers.insert(
            state_root,
            LayerEntry {
                layer,
                chain,
                reaches_overlay,
            },
        );
    }

    /// Whether `ancestor` is `state_root` or one of the layers below it in this cache.
    pub(crate) fn chain_passes_through(&self, state_root: H256, ancestor: H256) -> bool {
        let mut current = state_root;
        for _ in 0..=self.layers.len() {
            if current == ancestor {
                return true;
            }
            match self.layers.get(&current) {
                Some(entry) => current = entry.layer.parent,
                None => return false,
            }
        }
        false
    }

    /// Whether `state_root` has a diff layer. Not every canonical root does: [`Self::put_batch`]
    /// skips blocks whose state root equals their parent's, and flushed roots are pruned. Callers
    /// holding a root from outside the cache must check this before treating it as committable.
    pub fn has_layer(&self, state_root: H256) -> bool {
        self.layers.contains_key(&state_root)
    }

    /// Number of diff layers held in memory. Diagnostic only: distinguishes a pruned root from
    /// an empty cache.
    pub fn layer_count(&self) -> usize {
        self.layers.len()
    }

    /// Returns `Some(oldest)` for the root of the oldest layer in the layer chain containing
    /// `root` — i.e. walks parents until reaching a layer whose parent is not itself a layer.
    /// Returns `Some(root)` unchanged if `root` has no layer, and `None` if the parent walk
    /// encounters a cycle.
    ///
    /// Used to force single-layer commits while a deep-reorg overlay is installed: the
    /// reconciliation in `commit_to_disk` is defined for exactly one layer at the pivot tip `T`,
    /// and a multi-layer sweep would journal upper layers' pre-images against the old-chain
    /// disk state instead of the new-chain/bridge state.
    pub(crate) fn bottom_layer_root(&self, root: H256) -> Option<H256> {
        let mut current = root;
        for _ in 0..=self.layers.len() {
            let Some(entry) = self.layers.get(&current) else {
                return Some(current);
            };
            if !self.layers.contains_key(&entry.layer.parent) {
                return Some(current);
            }
            current = entry.layer.parent;
        }
        None
    }

    /// Removes the layer at `state_root` and all its ancestors from the cache, returning
    /// one [`CommittedLayer`] per removed layer in oldest-first order (suitable for
    /// sequential disk write and per-block journaling).
    ///
    /// `state_root` must be a key in `self.layers` (as returned by
    /// [`get_commitable`](Self::get_commitable) /
    /// [`get_commitable_with_threshold`](Self::get_commitable_with_threshold)).
    /// If it isn't, the walk exits immediately and returns `None`.
    ///
    /// After removal, any orphaned layers (older than the committed ones) are pruned, and the
    /// [`FlatIndex`] retires every removed layer.
    ///
    /// Normal block-by-block sync commits exactly one layer per call. Multi-layer commits
    /// are legitimate for the forkchoice-driven flush of an accumulated backlog (e.g. block
    /// import, which executes many blocks and then advances the safe-commit root once): each
    /// committed layer keeps its own block identity and `parent_state_root`, so the caller can
    /// write one journal entry per block rather than merging diffs across blocks.
    pub fn commit(&mut self, state_root: H256) -> Option<Vec<CommittedLayer>> {
        // Resolved chains hold the layers about to be removed: drop them first, so they do not
        // outlive the removal or make `Arc::unwrap_or_clone` below copy a layer.
        self.clear_chains();
        let mut layers_to_commit = vec![];
        let mut current_state_root = state_root;
        while let Some(entry) = self.layers.remove(&current_state_root) {
            let layer_root = current_state_root;
            let layer = Arc::unwrap_or_clone(entry.layer);
            current_state_root = layer.parent;
            layers_to_commit.push((layer_root, layer));
        }
        // `layers_to_commit` is built by walking parent links from `state_root`,
        // so `.first()` is the newest layer (the one at `state_root` itself).
        let top_layer_id = layers_to_commit.first()?.1.id;
        // older layers are useless
        let mut orphans = Vec::new();
        self.layers.retain(|_, entry| {
            let keep = entry.layer.id > top_layer_id;
            if !keep {
                orphans.push(Arc::clone(&entry.layer));
            }
            keep
        });
        if !self.wiped_accounts.is_empty() {
            self.wiped_accounts.clear();
            for entry in self.layers.values() {
                if !entry.layer.wiped_storages.is_empty() {
                    self.wiped_accounts
                        .extend(entry.layer.wiped_storages.iter().copied());
                }
            }
        }
        // Snapshots taken before this commit, including the one still published while this
        // clone writes to disk, keep the removed layers: retiring them makes their lookups
        // probe those layers directly once the index no longer names them.
        self.index.retire(
            layers_to_commit
                .iter()
                .map(|(_, l)| l)
                .chain(orphans.iter().map(Arc::as_ref)),
        );
        drop(orphans);
        // Oldest-first: apply/journal in block order so per-block reverse diffs are
        // correct and newer writes overwrite older ones on disk.
        let committed = layers_to_commit
            .into_iter()
            .rev()
            .map(|(layer_root, layer)| CommittedLayer {
                block_number: layer.block_number,
                block_hash: layer.block_hash,
                state_root: layer_root,
                parent_state_root: layer.parent,
                nodes: layer.nodes.into_vec(),
                wiped_storages: layer.wiped_storages,
            })
            .collect();
        Some(committed)
    }
}

/// One committed layer produced by [`TrieLayerCache::commit`]: a single block's identity plus
/// the trie/flat-KV node diffs it wrote. Returned oldest-first so callers apply them in block
/// order and journal each block separately.
///
/// `parent_state_root` is the state we'd return to on rollback (this block's pre-state).
#[derive(Debug)]
pub struct CommittedLayer {
    /// Block number of the committed block.
    pub block_number: BlockNumber,
    /// Block hash of the committed block.
    pub block_hash: H256,
    /// Post-state root produced by this layer.
    pub state_root: H256,
    /// Pre-state root of the committed block (the state to return to on rollback).
    pub parent_state_root: H256,
    /// Merged trie node updates in oldest-first order, ready for a sequential disk write.
    pub nodes: Vec<(Vec<u8>, Vec<u8>)>,
    /// Hashed account addresses whose storage trie was wiped in this layer.
    pub wiped_storages: Vec<H256>,
}

/// [`TrieDB`] adapter that checks in-memory diff-layers ([`TrieLayerCache`]) first,
/// falling back to the on-disk trie only for keys not found in any layer.
///
/// Used by the EVM during block execution: reads see the latest uncommitted state without
/// waiting for a disk flush.
pub struct TrieWrapper {
    /// Block-pinned ancestor chain and overlay gate for `(TrieLayerCache snapshot, state_root)`.
    pinned: PinnedTrieRoot,
    /// The underlying on-disk trie, consulted only when both the layer cache and the overlay miss.
    pub db: Box<dyn TrieDB>,
    /// Pre-computed 66-byte storage prefix (`account_leaf_key(address) || [17]`), stored inline
    /// to avoid 2 heap allocations per `open_storage_trie`. `None` for state tries.
    prefix_bytes: Option<[u8; 66]>,
    /// Hashed account address when this wrapper serves a storage trie.
    prefix_account: Option<H256>,
}

impl TrieWrapper {
    /// Constructs a `TrieWrapper`. `prefix` is `Some(account_hash)` for storage tries;
    /// pass `None` for the state trie.
    pub fn new(
        state_root: H256,
        inner: Arc<TrieLayerCache>,
        db: Box<dyn TrieDB>,
        prefix: Option<H256>,
    ) -> Self {
        let pinned = inner.pin_root(state_root);
        Self::new_pinned(pinned, db, prefix)
    }

    /// Constructs a `TrieWrapper` reusing a [`PinnedTrieRoot`] already resolved for
    /// `(inner, state_root)`.
    pub fn new_pinned(pinned: PinnedTrieRoot, db: Box<dyn TrieDB>, prefix: Option<H256>) -> Self {
        let prefix_bytes = prefix.map(storage_trie_prefix);
        Self {
            pinned,
            db,
            prefix_bytes,
            prefix_account: prefix,
        }
    }

    #[inline]
    fn prefix_nibbles_owned(&self, key: Nibbles) -> Nibbles {
        match &self.prefix_bytes {
            Some(prefix) => {
                let mut buf = Vec::with_capacity(66 + key.len());
                buf.extend_from_slice(prefix);
                buf.extend_from_slice(key.as_ref());
                Nibbles::from_hex(buf)
            }
            None => key,
        }
    }

    #[inline]
    fn prefix_nibbles_ref(&self, key: &Nibbles) -> Nibbles {
        match &self.prefix_bytes {
            Some(prefix) => {
                let mut buf = Vec::with_capacity(66 + key.len());
                buf.extend_from_slice(prefix);
                buf.extend_from_slice(key.as_ref());
                Nibbles::from_hex(buf)
            }
            None => key.clone(),
        }
    }
}

/// Encodes a 32-byte hashed address as its 65-byte flat-KV / trie leaf nibble key
/// (64 nibbles + leaf terminator `16`) on the stack with zero heap allocations.
#[inline]
pub fn account_leaf_key(hashed_address: &H256) -> [u8; 65] {
    expand_32_to_leaf_nibbles(hashed_address.as_fixed_bytes())
}

#[inline]
fn expand_32_to_leaf_nibbles(bytes: &[u8; 32]) -> [u8; 65] {
    let mut out = [0u8; 65];
    for (i, &b) in bytes.iter().enumerate() {
        out[i * 2] = b >> 4;
        out[i * 2 + 1] = b & 0x0F;
    }
    out[64] = 16;
    out
}

/// Encodes a `(hashed_address, hashed_slot)` pair as its 131-byte prefixed flat-KV
/// storage leaf key (64 address nibbles + leaf flag `16` + separator `17` + 64 slot
/// nibbles + leaf flag `16`) on the stack with zero heap allocations.
/// Byte-identical to `apply_prefix(Some(*hashed_address), Nibbles::from_bytes(hashed_slot)).into_vec()`.
#[inline]
pub fn prefixed_storage_leaf_key(hashed_address: &H256, hashed_slot: &[u8; 32]) -> [u8; 131] {
    let mut out = [0u8; 131];
    let head = expand_32_to_leaf_nibbles(hashed_address.as_fixed_bytes());
    let tail = expand_32_to_leaf_nibbles(hashed_slot);
    out[..65].copy_from_slice(&head);
    out[65] = 17;
    out[66..131].copy_from_slice(&tail);
    out
}

/// Prepends an account address prefix (with an invalid nibble `17` as separator) to a
/// trie path, distinguishing storage trie entries from state trie entries in the flat
/// key-value namespace. Returns the path unchanged if `prefix` is `None` (state trie).
pub fn apply_prefix(prefix: Option<H256>, path: Nibbles) -> Nibbles {
    match prefix {
        Some(prefix) => {
            let head = account_leaf_key(&prefix);
            let mut buf = Vec::with_capacity(66 + path.len());
            buf.extend_from_slice(&head);
            buf.push(17);
            buf.extend_from_slice(path.as_ref());
            Nibbles::from_hex(buf)
        }
        None => path,
    }
}

/// Account prefix shared by all nodes of one storage trie.
#[inline]
pub(crate) fn storage_trie_prefix(account: H256) -> [u8; 66] {
    let mut prefix = [0; 66];
    prefix[..65].copy_from_slice(&account_leaf_key(&account));
    prefix[65] = 17;
    prefix
}

/// Assembles `prefix + key` into a stack buffer (up to 131 bytes, covering every valid
/// 66-byte storage prefix + 65-byte nibble path) without heap allocation.
#[inline]
pub(crate) fn with_prefixed_key<R>(
    prefix: Option<&[u8; 66]>,
    key: &[u8],
    f: impl FnOnce(&[u8]) -> R,
) -> R {
    let Some(prefix_bytes) = prefix else {
        return f(key);
    };
    let total = prefix_bytes.len().saturating_add(key.len());
    if total <= 131 {
        let mut buf = [0u8; 131];
        buf[..66].copy_from_slice(prefix_bytes);
        buf[66..total].copy_from_slice(key);
        f(&buf[..total])
    } else {
        let mut buf = Vec::with_capacity(total);
        buf.extend_from_slice(prefix_bytes);
        buf.extend_from_slice(key);
        f(&buf)
    }
}

#[inline]
fn decode_node_rlp(rlp: &[u8]) -> Result<Option<Node>, TrieError> {
    if rlp.is_empty() {
        return Ok(None);
    }
    Node::decode(rlp).map(Some).map_err(TrieError::RLPDecode)
}

/// Reusable per-thread scratch buffers for [`TrieWrapper::multi_get_decoded_slices`].
///
/// Cleared and capacity-capped by an RAII `Drop` guard so neither normal returns nor
/// unwinds retain unbounded heap allocations across calls.
struct TrieWrapperMissScratch {
    miss_indices: Vec<usize>,
    miss_arena: Vec<u8>,
    miss_ranges: Vec<(usize, usize)>,
}

impl TrieWrapperMissScratch {
    const MAX_INDICES_CAP: usize = 2048;
    const MAX_ARENA_CAP: usize = 64 * 1024;

    const fn new() -> Self {
        Self {
            miss_indices: Vec::new(),
            miss_arena: Vec::new(),
            miss_ranges: Vec::new(),
        }
    }

    fn reset_and_cap(&mut self) {
        self.miss_indices.clear();
        self.miss_arena.clear();
        self.miss_ranges.clear();
        if self.miss_indices.capacity() > Self::MAX_INDICES_CAP {
            self.miss_indices = Vec::new();
        }
        if self.miss_arena.capacity() > Self::MAX_ARENA_CAP {
            self.miss_arena = Vec::new();
        }
        if self.miss_ranges.capacity() > Self::MAX_INDICES_CAP {
            self.miss_ranges = Vec::new();
        }
    }
}

struct TrieWrapperMissScratchGuard<'a>(&'a mut TrieWrapperMissScratch);

impl Drop for TrieWrapperMissScratchGuard<'_> {
    fn drop(&mut self) {
        self.0.reset_and_cap();
    }
}

std::thread_local! {
    static TRIE_WRAPPER_MISS_SCRATCH: std::cell::RefCell<TrieWrapperMissScratch> =
        const { std::cell::RefCell::new(TrieWrapperMissScratch::new()) };
}

#[inline]
fn with_wrapper_miss_scratch<R>(f: impl FnOnce(&mut TrieWrapperMissScratch) -> R) -> R {
    let mut f = Some(f);
    if let Ok(Some(res)) = TRIE_WRAPPER_MISS_SCRATCH.try_with(|cell| {
        cell.try_borrow_mut().ok().map(|mut borrowed| {
            let guard = TrieWrapperMissScratchGuard(&mut borrowed);
            let func = f.take().expect("closure invoked once");
            func(guard.0)
        })
    }) {
        return res;
    }
    let mut local = TrieWrapperMissScratch::new();
    let guard = TrieWrapperMissScratchGuard(&mut local);
    let func = f.take().expect("closure invoked once");
    func(guard.0)
}

impl TrieDB for TrieWrapper {
    fn supports_flatkeyvalue(&self) -> bool {
        self.db.supports_flatkeyvalue()
    }

    fn flatkeyvalue_computed(&self, key: Nibbles) -> bool {
        // While a deep-reorg overlay serves this root, flat-KV leaf reads must not
        // trust disk: journal entries written while the FKV generator was running
        // are permanently missing pre-images for keys past the generator frontier,
        // and disk flat-KV may hold the generator's value for the chain
        // being reorged away. Force the trie-node read path instead — trie nodes
        // are always journaled, so the overlay reconstructs them completely.
        if self.pinned.overlay_serves() {
            return false;
        }
        // NOTE: we apply the prefix here, since the underlying TrieDB should
        // always be for the state trie.
        let key = self.prefix_nibbles_owned(key);
        self.db.flatkeyvalue_computed(key)
    }

    fn get(&self, key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
        let in_mem = with_prefixed_key(self.prefix_bytes.as_ref(), key.as_ref(), |prefixed| {
            // Read cascade: forward layer cache (new-chain layers above the pivot) ->
            // overlay (reverse-diff bridge to disk during deep reorgs, if installed) ->
            // on-disk state. A layer-cache hit pre-empts the overlay because a
            // side-chain write at this key supersedes the pivot value the overlay holds.
            // An overlay hit pre-empts disk because disk still reflects the OLD chain's
            // edge `D`, not the pivot.
            if let Some(account_hash) = self.prefix_account
                && prefixed.len() == 131
            {
                if let Some(value) =
                    self.pinned
                        .get_storage_slot_with(account_hash, prefixed, |v| v.to_vec())
                {
                    return Some(Some(value));
                }
            } else if let Some(value) = self.pinned.get_with(prefixed, |v| v.to_vec()) {
                return Some(Some(value));
            }
            // Overlay gate: the overlay reconstructs the pivot's state and the new-chain
            // layers built on top of it. Only a reader at a consuming root (the pivot or one
            // of those layer roots) may see it; an eth_call/getProof at the old cache-edge
            // `D` or an unrelated historical root must fall through to disk, which is
            // unchanged during the overlay window. See [`TrieLayerCache::overlay_serves`].
            if let Some(overlay_result) = self.pinned.lookup_overlay(prefixed) {
                return Some(overlay_result);
            }
            None
        });
        if let Some(result) = in_mem {
            return Ok(result);
        }
        let key = self.prefix_nibbles_owned(key);
        self.db.get(key)
    }

    fn get_decoded(&self, key: &[u8]) -> Result<Option<Node>, TrieError> {
        with_prefixed_key(self.prefix_bytes.as_ref(), key, |prefixed| {
            if let Some(decoded) = self.pinned.get_with(prefixed, decode_node_rlp) {
                return decoded;
            }
            if let Some(overlay_result) = self
                .pinned
                .lookup_overlay_with(prefixed, |opt| opt.map_or(Ok(None), decode_node_rlp))
            {
                return overlay_result;
            }
            self.db.get_decoded(prefixed)
        })
    }

    fn multi_get_decoded(&self, keys: &[Nibbles]) -> Vec<Result<Option<Node>, TrieError>> {
        if keys.is_empty() {
            return Vec::new();
        }
        if keys.len() <= 64 {
            let mut stack_slices: [&[u8]; 64] = [&[]; 64];
            for (dst, key) in stack_slices[..keys.len()].iter_mut().zip(keys) {
                *dst = key.as_ref();
            }
            self.multi_get_decoded_slices(&stack_slices[..keys.len()])
        } else {
            let slices: Vec<&[u8]> = keys.iter().map(Nibbles::as_ref).collect();
            self.multi_get_decoded_slices(&slices)
        }
    }

    fn multi_get_decoded_slices(&self, keys: &[&[u8]]) -> Vec<Result<Option<Node>, TrieError>> {
        if keys.is_empty() {
            return Vec::new();
        }
        if self.pinned.is_empty() && self.prefix_bytes.is_none() {
            let db_results = self.db.multi_get_decoded_slices(keys);
            if db_results.len() != keys.len() {
                let got = db_results.len();
                let expected = keys.len();
                return (0..expected)
                    .map(|_| {
                        Err(TrieError::DbError(anyhow::anyhow!(
                            "Underlying TrieDB::multi_get_decoded returned {got} results for \
                             {expected} keys"
                        )))
                    })
                    .collect();
            }
            return db_results;
        }

        with_wrapper_miss_scratch(|scratch| {
            let mut results: Vec<Result<Option<Node>, TrieError>> =
                (0..keys.len()).map(|_| Ok(None)).collect();

            for (idx, &key) in keys.iter().enumerate() {
                let hit = with_prefixed_key(
                    self.prefix_bytes.as_ref(),
                    key,
                    |prefixed| -> Option<Result<Option<Node>, TrieError>> {
                        if let Some(decoded) = self.pinned.get_with(prefixed, decode_node_rlp) {
                            return Some(decoded);
                        }
                        self.pinned.lookup_overlay_with(prefixed, |opt| {
                            opt.map_or(Ok(None), decode_node_rlp)
                        })
                    },
                );
                if let Some(res) = hit {
                    results[idx] = res;
                } else {
                    scratch.miss_indices.push(idx);
                    if let Some(prefix) = &self.prefix_bytes {
                        let start = scratch.miss_arena.len();
                        scratch.miss_arena.extend_from_slice(prefix);
                        scratch.miss_arena.extend_from_slice(key);
                        scratch.miss_ranges.push((start, scratch.miss_arena.len()));
                    }
                }
            }

            let miss_count = scratch.miss_indices.len();
            if miss_count > 0 {
                let db_results = if self.prefix_bytes.is_none() {
                    if miss_count == keys.len() {
                        self.db.multi_get_decoded_slices(keys)
                    } else if miss_count <= 64 {
                        let mut stack_refs: [&[u8]; 64] = [&[]; 64];
                        for (dst, &idx) in stack_refs[..miss_count]
                            .iter_mut()
                            .zip(&scratch.miss_indices)
                        {
                            *dst = keys[idx];
                        }
                        self.db.multi_get_decoded_slices(&stack_refs[..miss_count])
                    } else {
                        let miss_refs: Vec<&[u8]> =
                            scratch.miss_indices.iter().map(|&idx| keys[idx]).collect();
                        self.db.multi_get_decoded_slices(&miss_refs)
                    }
                } else if miss_count <= 64 {
                    let mut stack_refs: [&[u8]; 64] = [&[]; 64];
                    for (dst, &(start, end)) in stack_refs[..miss_count]
                        .iter_mut()
                        .zip(&scratch.miss_ranges)
                    {
                        *dst = &scratch.miss_arena[start..end];
                    }
                    self.db.multi_get_decoded_slices(&stack_refs[..miss_count])
                } else {
                    let miss_refs: Vec<&[u8]> = scratch
                        .miss_ranges
                        .iter()
                        .map(|&(start, end)| &scratch.miss_arena[start..end])
                        .collect();
                    self.db.multi_get_decoded_slices(&miss_refs)
                };

                if db_results.len() != miss_count {
                    let got = db_results.len();
                    for &idx in &scratch.miss_indices {
                        results[idx] = Err(TrieError::DbError(anyhow::anyhow!(
                            "Underlying TrieDB::multi_get_decoded returned {got} results for \
                             {miss_count} keys"
                        )));
                    }
                } else {
                    for (&idx, decoded) in scratch.miss_indices.iter().zip(db_results) {
                        results[idx] = decoded;
                    }
                }
            }

            results
        })
    }

    fn multi_get(&self, keys: &[Nibbles]) -> Vec<Result<Option<Vec<u8>>, TrieError>> {
        // Walk the same cascade `get` does, per key: layer cache -> overlay ->
        // disk. Only the keys that miss both in-memory stages are batched into a
        // single `db.multi_get` call. Skipping the overlay stage here would serve
        // the OLD chain's disk nodes (and resurrect keys the overlay reports as
        // absent at the pivot) for every batched reader.
        let mut results: Vec<Option<Result<Option<Vec<u8>>, TrieError>>> =
            (0..keys.len()).map(|_| None).collect();
        let mut miss_indices = Vec::new();
        let mut miss_keys = Vec::new();

        for (idx, key) in keys.iter().enumerate() {
            let hit = with_prefixed_key(
                self.prefix_bytes.as_ref(),
                key.as_ref(),
                |prefixed| -> Option<Option<Vec<u8>>> {
                    if let Some(account_hash) = self.prefix_account
                        && prefixed.len() == 131
                    {
                        if let Some(value) =
                            self.pinned
                                .get_storage_slot_with(account_hash, prefixed, |v| v.to_vec())
                        {
                            return Some(Some(value));
                        }
                    } else if let Some(value) = self.pinned.get_with(prefixed, |v| v.to_vec()) {
                        return Some(Some(value));
                    }
                    if let Some(overlay_result) = self.pinned.lookup_overlay(prefixed) {
                        // `Some(None)` means absent at the pivot: disk still holds the old
                        // chain's value for this key, so it must not be consulted.
                        return Some(overlay_result);
                    }
                    None
                },
            );
            if let Some(value) = hit {
                results[idx] = Some(Ok(value));
            } else {
                let prefixed = self.prefix_nibbles_ref(key);
                miss_indices.push(idx);
                miss_keys.push(prefixed);
            }
        }

        if !miss_keys.is_empty() {
            let db_results = self.db.multi_get(&miss_keys);
            for (idx, res) in miss_indices.into_iter().zip(db_results) {
                results[idx] = Some(res);
            }
        }

        results
            .into_iter()
            .map(|r| r.expect("every key is resolved in-memory or batched as a db miss"))
            .collect()
    }

    fn put_batch(&self, _key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
        // TODO: Get rid of this.
        unimplemented!("This function should not be called");
    }
}

// ===========================================================================
// Overlay ; in-memory aggregated reverse-diff used during deep reorgs.
// ===========================================================================

/// Identifier of which on-disk column family an [`Overlay`] entry targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayCf {
    /// Non-leaf nodes of the account/state trie (`ACCOUNT_TRIE_NODES` CF, key length < 65).
    AccountTrie,
    /// Non-leaf nodes of storage tries (`STORAGE_TRIE_NODES` CF, key length 66-130).
    StorageTrie,
    /// Leaf entries of the account flat-KV table (`ACCOUNT_FLATKEYVALUE` CF, key length 65).
    AccountFlat,
    /// Leaf entries of the storage flat-KV table (`STORAGE_FLATKEYVALUE` CF, key length 131).
    StorageFlat,
}

impl OverlayCf {
    /// Classifies an on-disk key into its CF based on length, matching the rule in
    /// `BackendTrieDB::table_for_key` / `classify_trie_key`:
    /// - `len == 65` -> `AccountFlat` (account leaf)
    /// - `len == 131` -> `StorageFlat` (storage leaf, includes 32-byte account prefix)
    /// - `len < 65` -> `AccountTrie` (non-leaf state-trie node)
    /// - otherwise -> `StorageTrie` (non-leaf storage-trie node)
    pub fn classify_by_key_length(len: usize) -> Self {
        let (is_leaf, is_account) = classify_trie_key(len);
        match (is_leaf, is_account) {
            (true, true) => OverlayCf::AccountFlat,
            (true, false) => OverlayCf::StorageFlat,
            (false, true) => OverlayCf::AccountTrie,
            (false, false) => OverlayCf::StorageTrie,
        }
    }
}

/// Errors produced while constructing an [`Overlay`] from the on-disk journal.
#[derive(Debug, thiserror::Error)]
pub enum OverlayError {
    #[error("missing journal entry for block {0}")]
    MissingEntry(BlockNumber),
    #[error(
        "journal block_hash mismatch at block {block_number}: expected {expected:?}, found {found:?}"
    )]
    HashMismatch {
        block_number: BlockNumber,
        expected: H256,
        found: H256,
    },
    #[error("invalid overlay range: from_block ({from_block}) < to_block ({to_block})")]
    InvalidRange {
        from_block: BlockNumber,
        to_block: BlockNumber,
    },
    #[error("journal decode error: {0}")]
    Decode(#[from] JournalDecodeError),
    #[error("storage error: {0}")]
    Store(#[from] StoreError),
}

/// In-memory aggregated reverse-diff bridging the on-disk state at the cache edge `D`
/// to the virtual state at a deep-reorg pivot `T-1`.
///
/// Built once per deep reorg by replaying [`STATE_HISTORY`] entries for blocks
/// `D, D-1, ..., T` in descending order. Subsequent state reads during side-chain
/// execution cascade as: new layer cache -> overlay -> on-disk state. On-disk state
/// is NOT mutated while the overlay is alive; disk stays at `D` until the first
/// new-chain commit folds the overlay and the new layer together into a single
/// atomic write (the reconciliation step in `commit_to_disk`).
pub struct Overlay {
    /// Seeded, like the layer maps: the keys are the paths the reorged blocks wrote.
    account_trie: SeededHashMap<Vec<u8>, Option<Vec<u8>>>,
    storage_trie: SeededHashMap<Vec<u8>, Option<Vec<u8>>>,
    account_flat: SeededHashMap<Vec<u8>, Option<Vec<u8>>>,
    storage_flat: SeededHashMap<Vec<u8>, Option<Vec<u8>>>,
    /// Bloom filter shared across all four CFs. A miss here lets readers skip the
    /// overlay lookup and fall through to disk without touching any map.
    bloom: AtomicBloomFilter<SeededState>,
    /// Highest block number covered by the overlay (= cache edge `D` at install time).
    from_block: BlockNumber,
    /// Lowest block number covered by the overlay (= `pivot + 1`).
    to_block: BlockNumber,
    /// State root the overlay reconstructs: the state as of `to_block - 1` (the pivot).
    /// Captured from the `parent_state_root` of the journal entry at `to_block`. Used by
    /// the read cascade to gate overlay consultation to the pivot root (and, transitively,
    /// the new-chain layer roots built on top of it) so unrelated readers of the shared
    /// cache do not get pivot values in place of the on-disk canonical state.
    /// `H256::zero()` for a default/empty overlay (never a real reconstructed root).
    serves_root: H256,
}

impl fmt::Debug for Overlay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Overlay")
            .field("account_trie_len", &self.account_trie.len())
            .field("storage_trie_len", &self.storage_trie.len())
            .field("account_flat_len", &self.account_flat.len())
            .field("storage_flat_len", &self.storage_flat.len())
            .field("from_block", &self.from_block)
            .field("to_block", &self.to_block)
            .finish()
    }
}

impl Default for Overlay {
    fn default() -> Self {
        Self {
            account_trie: SeededHashMap::default(),
            storage_trie: SeededHashMap::default(),
            account_flat: SeededHashMap::default(),
            storage_flat: SeededHashMap::default(),
            bloom: AtomicBloomFilter::with_false_pos(FALSE_POSITIVE_RATE)
                .hasher(SeededState::default())
                .expected_items(Self::BLOOM_INITIAL_CAPACITY),
            from_block: 0,
            to_block: 0,
            serves_root: H256::zero(),
        }
    }
}

impl Overlay {
    /// Expected-items hint used to size the bloom filter at construction time.
    /// Sized for typical reorg depths (tens to low-hundreds of blocks); the filter
    /// will still function past this count, just with a higher false-positive rate.
    const BLOOM_INITIAL_CAPACITY: usize = 64 * 1024;

    /// Builds an overlay by replaying journal entries for blocks `[to_block, from_block]`
    /// (inclusive both ends) in descending order. Each loaded entry's `block_hash` is
    /// verified against `expected_hash(n)`; a mismatch aborts with
    /// [`OverlayError::HashMismatch`].
    ///
    /// `expected_hash` is a callback that maps a height to the hash of the canonical
    /// block at that height on the chain being unwound. Returning `None` skips
    /// verification at that height (useful for tests).
    ///
    /// Within a single key, the OLDEST recorded `prev` value wins ; later inserts
    /// during the descending walk overwrite earlier ones, so the value at `to_block - 1`
    /// (whatever the oldest in-range journal entry recorded as the pre-image) is what
    /// remains after the walk.
    pub fn from_journal(
        backend: &dyn StorageBackend,
        from_block: BlockNumber,
        to_block: BlockNumber,
        expected_hash: impl Fn(BlockNumber) -> Option<H256>,
    ) -> Result<Self, OverlayError> {
        // Hard guard (not debug-only): swapped arguments would underflow `n -= 1`
        // below in release builds and loop indefinitely.
        if from_block < to_block {
            return Err(OverlayError::InvalidRange {
                from_block,
                to_block,
            });
        }
        let mut overlay = Overlay {
            from_block,
            to_block,
            ..Default::default()
        };

        // SAFETY: `StorageReadView` does not guarantee snapshot isolation on RocksDB.
        // The only writer to STATE_HISTORY is `forkchoice_update_inner` (finality
        // pruning); a concurrent FCU `delete_range` between two `.get()` calls below
        // could cause a spurious `MissingEntry`. This is prevented by the
        // reorg-in-progress guard: `Blockchain::enter_reorg` holds
        // `Store::set_journal_pruning_paused(true)` for the whole apply pass, so
        // pruning is deferred while the overlay is constructed (it catches up on
        // the next finality advance after the pass).
        let read = backend.begin_read()?;
        let mut n = from_block;
        loop {
            let bytes = read
                .get(STATE_HISTORY, &n.to_be_bytes())?
                .ok_or(OverlayError::MissingEntry(n))?;
            let entry = JournalEntry::decode(&bytes)?;
            if let Some(expected) = expected_hash(n)
                && entry.block_hash != expected
            {
                return Err(OverlayError::HashMismatch {
                    block_number: n,
                    expected,
                    found: entry.block_hash,
                });
            }
            // The entry at `to_block` unwinds `to_block -> to_block - 1`, so its
            // `parent_state_root` is the state root the overlay reconstructs (the pivot).
            if n == to_block {
                overlay.serves_root = entry.parent_state_root;
            }
            overlay.absorb(entry);
            if n == to_block {
                break;
            }
            n -= 1;
        }
        Ok(overlay)
    }

    /// Absorbs one journal entry into the overlay. Later inserts overwrite earlier
    /// ones ; combined with a descending walk in [`Self::from_journal`], this makes
    /// the OLDEST in-range entry's `prev` value win, which is the correct value at
    /// the pivot.
    fn absorb(&mut self, entry: JournalEntry) {
        for (k, v) in entry.account_trie_diff {
            self.bloom.insert(&k);
            self.account_trie.insert(k, v);
        }
        for (k, v) in entry.storage_trie_diff {
            self.bloom.insert(&k);
            self.storage_trie.insert(k, v);
        }
        for (k, v) in entry.account_flat_diff {
            self.bloom.insert(&k);
            self.account_flat.insert(k, v);
        }
        for (k, v) in entry.storage_flat_diff {
            self.bloom.insert(&k);
            self.storage_flat.insert(k, v);
        }
    }

    /// Looks up `key` in the overlay's `cf` slot. Three-state return:
    /// - `None` ; key not in overlay (caller falls through to disk).
    /// - `Some(None)` ; key was overwritten and previously didn't exist on disk
    ///   (caller treats as absent ; a rollback would delete it).
    /// - `Some(Some(v))` ; key was overwritten and previously had value `v` on disk
    ///   (caller treats as `v` ; a rollback would restore it).
    pub fn lookup(&self, cf: OverlayCf, key: &[u8]) -> Option<Option<Vec<u8>>> {
        if !self.bloom.contains(key) {
            return None;
        }
        let map = match cf {
            OverlayCf::AccountTrie => &self.account_trie,
            OverlayCf::StorageTrie => &self.storage_trie,
            OverlayCf::AccountFlat => &self.account_flat,
            OverlayCf::StorageFlat => &self.storage_flat,
        };
        map.get(key).cloned()
    }

    /// Borrow-based equivalent of [`Self::lookup`] that lets callers inspect length or decode
    /// without cloning an oversized value first.
    pub fn lookup_with<R>(
        &self,
        cf: OverlayCf,
        key: &[u8],
        f: impl FnOnce(Option<&[u8]>) -> R,
    ) -> Option<R> {
        if !self.bloom.contains(key) {
            return None;
        }
        let map = match cf {
            OverlayCf::AccountTrie => &self.account_trie,
            OverlayCf::StorageTrie => &self.storage_trie,
            OverlayCf::AccountFlat => &self.account_flat,
            OverlayCf::StorageFlat => &self.storage_flat,
        };
        map.get(key).map(|entry| f(entry.as_deref()))
    }

    /// Total number of overlay entries across all four CFs.
    pub fn len(&self) -> usize {
        self.account_trie.len()
            + self.storage_trie.len()
            + self.account_flat.len()
            + self.storage_flat.len()
    }

    /// Whether the overlay holds any entries.
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Approximate byte size of the overlay's key+value data. O(N) over entries;
    /// intended for one-shot install-time metric emission, NOT per-lookup.
    pub fn byte_size(&self) -> usize {
        [
            &self.account_trie,
            &self.storage_trie,
            &self.account_flat,
            &self.storage_flat,
        ]
        .iter()
        .flat_map(|map| map.iter())
        .map(|(k, v)| k.len() + v.as_ref().map_or(0, |v| v.len()))
        .sum()
    }

    /// Highest block number covered by the overlay (= cache edge `D` at install time).
    #[allow(
        clippy::wrong_self_convention,
        reason = "field accessor: name matches struct field"
    )]
    pub fn from_block(&self) -> BlockNumber {
        self.from_block
    }

    /// State root the overlay reconstructs (the pivot's state, as of `to_block - 1`).
    /// The read cascade consults the overlay only for this root and the new-chain
    /// layer roots derived from it; see [`TrieWrapper::get`].
    pub fn serves_root(&self) -> H256 {
        self.serves_root
    }

    /// Lowest block number covered by the overlay (= `pivot + 1`).
    pub fn to_block(&self) -> BlockNumber {
        self.to_block
    }

    /// Iterates every overlay entry across the four CFs as `(cf, key, value)`. Used
    /// by the reconciliation step in `commit_to_disk` to fold overlay-only entries
    /// into the first new-chain commit.
    pub fn iter_all_entries(
        &self,
    ) -> impl Iterator<Item = (OverlayCf, &Vec<u8>, &Option<Vec<u8>>)> {
        self.account_trie
            .iter()
            .map(|(k, v)| (OverlayCf::AccountTrie, k, v))
            .chain(
                self.storage_trie
                    .iter()
                    .map(|(k, v)| (OverlayCf::StorageTrie, k, v)),
            )
            .chain(
                self.account_flat
                    .iter()
                    .map(|(k, v)| (OverlayCf::AccountFlat, k, v)),
            )
            .chain(
                self.storage_flat
                    .iter()
                    .map(|(k, v)| (OverlayCf::StorageFlat, k, v)),
            )
    }
}

#[cfg(test)]
mod overlay_tests {
    use super::*;
    use crate::backend::in_memory::InMemoryBackend;
    use crate::journal::FlatDiff;

    fn h(b: u8) -> H256 {
        H256::repeat_byte(b)
    }

    /// Seeds N journal entries directly into STATE_HISTORY so tests can drive overlay
    /// construction without going through the full block-execution path.
    fn seed(backend: &Arc<dyn StorageBackend>, per_block: &[(BlockNumber, H256, FlatDiff)]) {
        let mut tx = backend.begin_write().unwrap();
        for (n, block_hash, diff) in per_block {
            let entry = JournalEntry {
                block_hash: *block_hash,
                parent_state_root: H256::zero(),
                account_trie_diff: diff.clone(),
                storage_trie_diff: vec![],
                account_flat_diff: vec![],
                storage_flat_diff: vec![],
            };
            tx.put(STATE_HISTORY, &n.to_be_bytes(), &entry.encode())
                .unwrap();
        }
        tx.commit().unwrap();
    }

    #[test]
    fn from_journal_loads_descending_range() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        seed(
            &backend,
            &[
                (3, h(0x03), vec![(vec![0xa], Some(vec![0x33]))]),
                (4, h(0x04), vec![(vec![0xb], Some(vec![0x44]))]),
                (5, h(0x05), vec![(vec![0xc], Some(vec![0x55]))]),
            ],
        );
        let overlay =
            Overlay::from_journal(backend.as_ref(), 5, 3, |n| Some(H256::repeat_byte(n as u8)))
                .unwrap();
        assert_eq!(overlay.len(), 3);
        assert_eq!(overlay.from_block(), 5);
        assert_eq!(overlay.to_block(), 3);
        assert_eq!(
            overlay.lookup(OverlayCf::AccountTrie, &[0xa]),
            Some(Some(vec![0x33]))
        );
        assert_eq!(
            overlay.lookup(OverlayCf::AccountTrie, &[0xb]),
            Some(Some(vec![0x44]))
        );
        assert_eq!(
            overlay.lookup(OverlayCf::AccountTrie, &[0xc]),
            Some(Some(vec![0x55]))
        );
    }

    /// Block 3 (oldest) recorded K=X. Block 5 (newest) recorded K=Y4. After
    /// descending walk, the overlay must expose K=X ; the value at the pivot
    /// (= to_block - 1 = 2).
    #[test]
    fn older_entry_wins_when_key_repeats() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        seed(
            &backend,
            &[
                (3, h(0x03), vec![(vec![0xaa], Some(b"X".to_vec()))]),
                (4, h(0x04), vec![(vec![0xaa], Some(b"Y3".to_vec()))]),
                (5, h(0x05), vec![(vec![0xaa], Some(b"Y4".to_vec()))]),
            ],
        );
        let overlay =
            Overlay::from_journal(backend.as_ref(), 5, 3, |n| Some(H256::repeat_byte(n as u8)))
                .unwrap();
        assert_eq!(
            overlay.lookup(OverlayCf::AccountTrie, &[0xaa]),
            Some(Some(b"X".to_vec())),
            "oldest reverse-diff value should win after descending walk"
        );
    }

    #[test]
    fn absent_key_passes_through_bloom() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        seed(
            &backend,
            &[(3, h(0x03), vec![(vec![0xaa], Some(vec![0x11]))])],
        );
        let overlay =
            Overlay::from_journal(backend.as_ref(), 3, 3, |n| Some(H256::repeat_byte(n as u8)))
                .unwrap();
        assert_eq!(overlay.lookup(OverlayCf::AccountTrie, &[0xff]), None);
    }

    #[test]
    fn hash_mismatch_aborts() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        seed(&backend, &[(7, h(0x07), vec![(vec![0xaa], None)])]);
        // Caller supplies the WRONG expected hash for height 7.
        let err = Overlay::from_journal(backend.as_ref(), 7, 7, |_| Some(h(0xff))).unwrap_err();
        match err {
            OverlayError::HashMismatch { block_number, .. } => assert_eq!(block_number, 7),
            other => panic!("expected HashMismatch, got {other:?}"),
        }
    }

    #[test]
    fn missing_entry_aborts() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        // Seed only block 5; ask for [5, 3] ; blocks 4 and 3 are missing.
        seed(&backend, &[(5, h(0x05), vec![])]);
        let err = Overlay::from_journal(backend.as_ref(), 5, 3, |_| None).unwrap_err();
        match err {
            OverlayError::MissingEntry(n) => assert_eq!(n, 4),
            other => panic!("expected MissingEntry, got {other:?}"),
        }
    }

    #[test]
    fn skip_verification_when_callback_returns_none() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        seed(&backend, &[(7, h(0xab), vec![(vec![0x01], None)])]);
        let overlay = Overlay::from_journal(backend.as_ref(), 7, 7, |_| None).unwrap();
        assert_eq!(overlay.lookup(OverlayCf::AccountTrie, &[0x01]), Some(None));
    }

    #[test]
    fn classify_by_key_length_matches_backend_table_routing() {
        // Spot-check the boundaries. These must agree with `classify_trie_key`
        // (account leaf at 65, storage leaf at 131, anything else routed by length).
        assert_eq!(OverlayCf::classify_by_key_length(0), OverlayCf::AccountTrie);
        assert_eq!(
            OverlayCf::classify_by_key_length(64),
            OverlayCf::AccountTrie
        );
        assert_eq!(
            OverlayCf::classify_by_key_length(65),
            OverlayCf::AccountFlat
        );
        assert_eq!(
            OverlayCf::classify_by_key_length(66),
            OverlayCf::StorageTrie
        );
        assert_eq!(
            OverlayCf::classify_by_key_length(130),
            OverlayCf::StorageTrie
        );
        assert_eq!(
            OverlayCf::classify_by_key_length(131),
            OverlayCf::StorageFlat
        );
        assert_eq!(
            OverlayCf::classify_by_key_length(132),
            OverlayCf::StorageTrie
        );
    }

    /// `serves_root` is the reconstructed pivot root, taken from the `parent_state_root`
    /// of the entry at `to_block` (the deepest in-range entry) ; NOT the `from_block`
    /// entry. Proves the capture picks the right end of the descending walk.
    #[test]
    fn from_journal_captures_serves_root_from_to_block_entry() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let pivot = h(0x77);
        let mut tx = backend.begin_write().unwrap();
        for (n, psr) in [(3u64, pivot), (4, h(0x44)), (5, h(0x55))] {
            let entry = JournalEntry {
                block_hash: h(n as u8),
                parent_state_root: psr,
                account_trie_diff: vec![(vec![n as u8], Some(vec![n as u8]))],
                storage_trie_diff: vec![],
                account_flat_diff: vec![],
                storage_flat_diff: vec![],
            };
            tx.put(STATE_HISTORY, &n.to_be_bytes(), &entry.encode())
                .unwrap();
        }
        tx.commit().unwrap();
        // Range [to_block=3, from_block=5]; serves_root must be entry-3's parent root.
        let overlay = Overlay::from_journal(backend.as_ref(), 5, 3, |_| None).unwrap();
        assert_eq!(overlay.serves_root(), pivot);
    }

    /// The overlay must only be consulted by readers at a "consuming" root ; the pivot
    /// (`serves_root`) or a new-chain layer root present in the cache. Unrelated roots
    /// (old-chain edge `D`, historical/RPC reads) must fall through to disk. Regression
    /// for the review finding "Overlay Applies Across Roots".
    #[test]
    fn overlay_serves_only_consuming_roots() {
        let pivot = h(0xaa);
        let new_chain = h(0xbb);
        let unrelated = h(0xcc);
        let disk_root = h(0xdd);
        let disk_child = h(0xee);

        let mut cache =
            TrieLayerCache::new_with_safe_commit(128, Arc::new(RwLock::new(H256::zero())));

        // No overlay installed -> never serves.
        assert!(!cache.overlay_serves(pivot));

        // Register a new-chain layer (simulating a replay commit) and a stale disk-rooted layer
        // whose ancestry does NOT pass through `pivot`.
        cache.put_batch(
            pivot,
            new_chain,
            1,
            h(0xb1),
            vec![(Nibbles::from_bytes(&[0x01]), vec![0x02])],
        );
        cache.put_batch(
            disk_root,
            disk_child,
            2,
            h(0xe1),
            vec![(Nibbles::from_bytes(&[0x03]), vec![0x04])],
        );

        // Install an overlay reconstructing the pivot state.
        let overlay = Overlay {
            serves_root: pivot,
            from_block: 5,
            to_block: 3,
            ..Default::default()
        };
        cache.set_overlay(Arc::new(overlay));

        assert!(
            cache.overlay_serves(pivot),
            "pivot root must consume the overlay"
        );
        assert!(
            cache.overlay_serves(new_chain),
            "new-chain layer root must consume the overlay"
        );
        assert!(
            !cache.overlay_serves(unrelated),
            "unrelated root must NOT see the overlay (would leak pivot state over disk)"
        );
        assert!(
            !cache.overlay_serves(disk_child),
            "disk-rooted cached layer not descending from pivot must NOT see the overlay"
        );

        // Clearing the overlay disables consumption for every root.
        cache.clear_overlay();
        assert!(!cache.overlay_serves(pivot));
        assert!(!cache.overlay_serves(new_chain));

        // `contains_block` records validated blocks even for root-preserving (`parent == root`)
        // and colliding-root (`layers.contains_key(&root)`) `put_batch` calls.
        let same_root_hash = h(0xf1);
        let colliding_hash = h(0xf2);
        cache.put_batch(new_chain, new_chain, 3, same_root_hash, vec![]);
        cache.put_batch(pivot, new_chain, 4, colliding_hash, vec![]);
        assert!(cache.contains_block(new_chain, h(0xb1)));
        assert!(cache.contains_block(new_chain, same_root_hash));
        assert!(cache.contains_block(new_chain, colliding_hash));
        assert!(!cache.contains_block(new_chain, h(0xf9)));
    }

    /// While an overlay serves the read's state root, `flatkeyvalue_computed`
    /// must return false so `Trie::get` walks the (always journaled) trie nodes
    /// instead of trusting disk flat-KV, which may hold the generator's stale,
    /// unjournaled values. Roots the overlay does not serve must be unaffected.
    #[test]
    fn flatkeyvalue_computed_is_disabled_while_overlay_serves() {
        struct AlwaysComputedDb;
        impl TrieDB for AlwaysComputedDb {
            fn supports_flatkeyvalue(&self) -> bool {
                true
            }
            fn flatkeyvalue_computed(&self, _key: Nibbles) -> bool {
                true
            }
            fn get(&self, _key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
                Ok(None)
            }
            fn put_batch(&self, _key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
                unimplemented!()
            }
        }

        let pivot = h(0xaa);
        let unrelated = h(0xcc);
        let key = Nibbles::from_bytes(&[0x01; 32]);

        let mut cache =
            TrieLayerCache::new_with_safe_commit(128, Arc::new(RwLock::new(H256::zero())));
        cache.set_overlay(Arc::new(Overlay {
            serves_root: pivot,
            ..Default::default()
        }));
        let cache = Arc::new(cache);

        let served = TrieWrapper::new(pivot, cache.clone(), Box::new(AlwaysComputedDb), None);
        assert!(
            !served.flatkeyvalue_computed(key.clone()),
            "served root must not trust disk flat-KV"
        );

        let unserved = TrieWrapper::new(unrelated, cache.clone(), Box::new(AlwaysComputedDb), None);
        assert!(
            unserved.flatkeyvalue_computed(key.clone()),
            "unserved root must keep the flat-KV fast path"
        );

        // Same for storage tries (prefixed wrapper).
        let served_storage =
            TrieWrapper::new(pivot, cache, Box::new(AlwaysComputedDb), Some(h(0x01)));
        assert!(
            !served_storage.flatkeyvalue_computed(key),
            "served storage root must not trust disk flat-KV"
        );
    }

    /// `multi_get` must resolve every key through the same cascade as `get`: layer
    /// cache -> overlay -> disk.
    ///
    /// While an overlay serves the read's state root, disk still holds the old chain's
    /// edge `D`, so a batched read that skips the overlay answers with nodes from the
    /// chain that was reorged away, and reports keys the overlay knows were absent at
    /// the pivot as present. `Trie::prefetch_sorted` installs whatever it reads into
    /// the trie arena under the hash the reference already carried, so those nodes are
    /// merkleized without complaint and the block's state root comes out wrong.
    #[test]
    fn multi_get_walks_the_same_cascade_as_get() {
        struct DiskDb;
        impl TrieDB for DiskDb {
            fn get(&self, key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
                Ok(Some([b"disk-".as_slice(), key.as_ref()].concat()))
            }
            fn put_batch(&self, _key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
                unimplemented!()
            }
        }

        let pivot = h(0xaa);
        let unrelated = h(0xcc);
        // 4-nibble paths land in the account-trie CF (see `classify_by_key_length`).
        let overlay_hit = Nibbles::from_raw(&[0xab, 0xcd], false);
        let absent_at_pivot = Nibbles::from_raw(&[0x12, 0x34], false);
        let overlay_miss = Nibbles::from_raw(&[0x56, 0x78], false);

        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        seed(
            &backend,
            &[(
                1,
                h(0x01),
                vec![
                    (overlay_hit.as_ref().to_vec(), Some(b"pivot-value".to_vec())),
                    (absent_at_pivot.as_ref().to_vec(), None),
                ],
            )],
        );
        let mut overlay = Overlay::from_journal(backend.as_ref(), 1, 1, |_| None).unwrap();
        overlay.serves_root = pivot;

        let mut cache =
            TrieLayerCache::new_with_safe_commit(128, Arc::new(RwLock::new(H256::zero())));
        cache.set_overlay(Arc::new(overlay));
        let cache = Arc::new(cache);

        let keys = [overlay_hit, absent_at_pivot, overlay_miss.clone()];

        let served = TrieWrapper::new(pivot, cache.clone(), Box::new(DiskDb), None);
        let batched: Vec<_> = served
            .multi_get(&keys)
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        let serial: Vec<_> = keys
            .iter()
            .map(|k| served.get(k.clone()).unwrap())
            .collect();
        assert_eq!(batched, serial, "batched reads must match serial reads");
        assert_eq!(batched[0], Some(b"pivot-value".to_vec()));
        assert_eq!(
            batched[1], None,
            "absent at pivot must not fall through to the old chain's disk node"
        );
        assert_eq!(
            batched[2],
            Some([b"disk-".as_slice(), overlay_miss.as_ref()].concat()),
            "overlay miss falls through to disk"
        );

        // A root the overlay does not serve reads disk for every key, batched or not.
        let unserved = TrieWrapper::new(unrelated, cache, Box::new(DiskDb), None);
        let batched: Vec<_> = unserved
            .multi_get(&keys)
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        let serial: Vec<_> = keys
            .iter()
            .map(|k| unserved.get(k.clone()).unwrap())
            .collect();
        assert_eq!(batched, serial);
        assert!(
            batched
                .iter()
                .all(|v| v.as_ref().is_some_and(|b| b.starts_with(b"disk-"))),
            "unserved root must not see overlay values"
        );
    }

    /// `lookup_overlay` is the entry point from the read cascade. It must short-circuit
    /// to `None` when no overlay is installed, regardless of key length.
    #[test]
    fn overlay_lookup_returns_none_when_no_overlay_installed() {
        let cache = TrieLayerCache::new_with_safe_commit(1, Arc::new(RwLock::new(H256::zero())));
        for key_len in [4usize, 65, 67, 131] {
            let key = vec![0xab; key_len];
            assert_eq!(
                cache.lookup_overlay(&key),
                None,
                "no overlay installed -> outer None at length {key_len}"
            );
        }
    }

    /// Installs an overlay with one entry per CF (each at the canonical length) and
    /// confirms `lookup_overlay` routes to the right map.
    #[test]
    fn overlay_lookup_classifies_cf_by_key_length() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let entry = JournalEntry {
            block_hash: h(0x01),
            parent_state_root: H256::zero(),
            account_trie_diff: vec![(vec![0x10; 4], Some(b"acct-trie".to_vec()))],
            storage_trie_diff: vec![(vec![0x20; 67], Some(b"stor-trie".to_vec()))],
            account_flat_diff: vec![(vec![0x30; 65], Some(b"acct-flat".to_vec()))],
            storage_flat_diff: vec![(vec![0x40; 131], None)],
        };
        let mut tx = backend.begin_write().unwrap();
        tx.put(STATE_HISTORY, &1u64.to_be_bytes(), &entry.encode())
            .unwrap();
        tx.commit().unwrap();
        let overlay = Overlay::from_journal(backend.as_ref(), 1, 1, |_| None).unwrap();

        let mut cache =
            TrieLayerCache::new_with_safe_commit(1, Arc::new(RwLock::new(H256::zero())));
        cache.set_overlay(Arc::new(overlay));

        assert_eq!(
            cache.lookup_overlay(&[0x10; 4]),
            Some(Some(b"acct-trie".to_vec()))
        );
        assert_eq!(
            cache.lookup_overlay(&[0x20; 67]),
            Some(Some(b"stor-trie".to_vec()))
        );
        assert_eq!(
            cache.lookup_overlay(&[0x30; 65]),
            Some(Some(b"acct-flat".to_vec()))
        );
        assert_eq!(
            cache.lookup_overlay(&[0x40; 131]),
            Some(None),
            "overlay with None means key was absent at pivot"
        );
        // Same length but different bytes ; bloom miss.
        assert_eq!(cache.lookup_overlay(&[0xee; 4]), None);
    }

    #[test]
    fn set_and_clear_overlay_round_trips() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        seed(&backend, &[(1, h(0x01), vec![(vec![0xaa], None)])]);
        let overlay = Overlay::from_journal(backend.as_ref(), 1, 1, |_| None).unwrap();

        let mut cache =
            TrieLayerCache::new_with_safe_commit(1, Arc::new(RwLock::new(H256::zero())));
        assert!(cache.overlay().is_none());
        cache.set_overlay(Arc::new(overlay));
        assert!(cache.overlay().is_some());
        cache.clear_overlay();
        assert!(cache.overlay().is_none());
        // Idempotent.
        cache.clear_overlay();
        assert!(cache.overlay().is_none());
    }

    /// `from_block == to_block == 0` is a legitimate single-block-at-genesis case
    /// and must not underflow the descending loop.
    #[test]
    fn single_entry_at_genesis() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        seed(
            &backend,
            &[(0, h(0x00), vec![(vec![0xaa], Some(vec![0x11]))])],
        );
        let overlay = Overlay::from_journal(backend.as_ref(), 0, 0, |_| None).unwrap();
        assert_eq!(overlay.len(), 1);
        assert_eq!(overlay.from_block(), 0);
        assert_eq!(overlay.to_block(), 0);
        assert_eq!(
            overlay.lookup(OverlayCf::AccountTrie, &[0xaa]),
            Some(Some(vec![0x11]))
        );
    }

    /// Swapped `from_block < to_block` must be a hard error (not a debug-only
    /// assert) so a caller mistake fires in release too. Pin the variant to guard
    /// against future error-text changes.
    #[test]
    fn swapped_args_returns_error() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let err = Overlay::from_journal(backend.as_ref(), 3, 5, |_| None).unwrap_err();
        match err {
            OverlayError::InvalidRange {
                from_block,
                to_block,
            } => {
                assert_eq!(from_block, 3);
                assert_eq!(to_block, 5);
            }
            other => panic!("expected InvalidRange, got {other:?}"),
        }
    }

    /// `Some(Some(vec![]))` (an empty-but-present pre-image) must round-trip
    /// through `absorb`/`lookup` without being confused with `Some(None)`
    /// (absent at pivot). The journal codec handles this correctly; this test
    /// guards a future codec change.
    #[test]
    fn empty_but_present_round_trips() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        seed(&backend, &[(1, h(0x01), vec![(vec![0xaa], Some(vec![]))])]);
        let overlay = Overlay::from_journal(backend.as_ref(), 1, 1, |_| None).unwrap();
        assert_eq!(
            overlay.lookup(OverlayCf::AccountTrie, &[0xaa]),
            Some(Some(vec![])),
            "empty-but-present value must NOT degrade to Some(None)"
        );
    }

    #[test]
    fn iter_all_entries_visits_each_cf() {
        // Sanity check for the reconciliation path: every CF an entry was inserted
        // into must show up in iter_all_entries, with the right CF tag.
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::open().unwrap());
        let entry = JournalEntry {
            block_hash: h(0x01),
            parent_state_root: H256::zero(),
            account_trie_diff: vec![(vec![0x10; 4], Some(b"at".to_vec()))],
            storage_trie_diff: vec![(vec![0x20; 67], Some(b"st".to_vec()))],
            account_flat_diff: vec![(vec![0x30; 65], None)],
            storage_flat_diff: vec![(vec![0x40; 131], Some(b"sf".to_vec()))],
        };
        let mut tx = backend.begin_write().unwrap();
        tx.put(STATE_HISTORY, &1u64.to_be_bytes(), &entry.encode())
            .unwrap();
        tx.commit().unwrap();
        let overlay = Overlay::from_journal(backend.as_ref(), 1, 1, |_| None).unwrap();

        let mut cfs: Vec<OverlayCf> = overlay.iter_all_entries().map(|(cf, _, _)| cf).collect();
        cfs.sort_by_key(|cf| match cf {
            OverlayCf::AccountTrie => 0,
            OverlayCf::StorageTrie => 1,
            OverlayCf::AccountFlat => 2,
            OverlayCf::StorageFlat => 3,
        });
        assert_eq!(
            cfs,
            vec![
                OverlayCf::AccountTrie,
                OverlayCf::StorageTrie,
                OverlayCf::AccountFlat,
                OverlayCf::StorageFlat,
            ]
        );
        assert_eq!(overlay.len(), 4);
        assert!(!overlay.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, HashSet};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, RwLock};

    use ethrex_common::H256;
    use ethrex_trie::{Nibbles, TrieDB, TrieError};

    use super::{FlatIndex, Overlay, TrieLayer, TrieLayerCache, TrieWrapper};
    use crate::journal::JournalEntry;

    /// Build an `H256` from a single byte, all other bytes zero.
    fn h256(b: u8) -> H256 {
        let mut bytes = [0u8; 32];
        bytes[31] = b;
        H256(bytes)
    }

    /// A dummy trie key, distinct per layer so `put_batch`'s empty-block guard does not skip it.
    fn key(b: u8) -> Nibbles {
        Nibbles::from_bytes(&[b; 32])
    }

    /// `chain_passes_through` SHALL hold exactly for a root itself and the roots its layers
    /// descend from, including a parent that is no longer a layer once it was committed.
    #[test]
    fn chain_passes_through_a_root_and_its_ancestors() {
        let mut cache =
            TrieLayerCache::new_with_safe_commit(128, Arc::new(RwLock::new(H256::zero())));
        let roots = build_chain(&mut cache, 3);
        let (first, middle, top) = (roots[0], roots[1], roots[2]);
        assert!(cache.chain_passes_through(top, top));
        assert!(cache.chain_passes_through(top, middle));
        assert!(cache.chain_passes_through(top, first));
        assert!(cache.chain_passes_through(top, H256::zero()));
        assert!(!cache.chain_passes_through(first, middle));
        assert!(!cache.chain_passes_through(top, h256(0xee)));
        assert!(!cache.chain_passes_through(h256(0xee), top));

        cache.commit(middle).expect("middle is a layer");
        assert!(!cache.has_layer(middle));
        assert!(cache.chain_passes_through(top, middle));
        assert!(!cache.chain_passes_through(top, first));
    }

    /// Build a linear chain of N layers on top of an on-disk floor (`H256::zero()`),
    /// returning the roots in order `[root_1, ..., root_n]` with `root_{i+1}.parent == root_i`.
    fn build_chain(cache: &mut TrieLayerCache, n: u8) -> Vec<H256> {
        let mut roots = Vec::with_capacity(n as usize);
        let mut parent = H256::zero();
        for i in 1..=n {
            let root = h256(i);
            cache.put_batch(parent, root, i as u64, root, vec![(key(i), vec![i])]);
            roots.push(root);
            parent = root;
        }
        roots
    }

    fn cache_with_cell(threshold: usize, root: H256) -> (TrieLayerCache, Arc<RwLock<H256>>) {
        let cell = Arc::new(RwLock::new(root));
        let cache = TrieLayerCache::new_with_safe_commit(threshold, Arc::clone(&cell));
        (cache, cell)
    }

    /// Reference lookup: the parent walk through the `layers` map, one map lookup per layer.
    /// [`TrieLayerCache::get`] must return what this returns for every root and key.
    fn walk_get(cache: &TrieLayerCache, state_root: H256, key: &[u8]) -> Option<Vec<u8>> {
        let mut current = state_root;
        let raw_hash = cache.index.raw_hash(key);
        while let Some(entry) = cache.layers.get(&current) {
            if let Some(value) = entry.layer.nodes.get_with_hash(raw_hash, key) {
                return Some(value.clone());
            }
            current = entry.layer.parent;
            if current == state_root {
                panic!("State cycle found");
            }
        }
        None
    }

    /// Asserts `get` agrees with [`walk_get`] for every pair of `roots` and `keys`.
    #[track_caller]
    fn assert_matches_walk(cache: &TrieLayerCache, roots: &[H256], keys: &[Nibbles]) {
        for root in roots {
            for key in keys {
                assert_eq!(
                    cache.get(*root, key.as_ref()),
                    walk_get(cache, *root, key.as_ref()),
                    "root {root:?}, key {key:?}"
                );
            }
        }
    }

    /// Random forests of layers, inserted in random order (so children can arrive before their
    /// parents) with commits in between. As in the store, every change is made to a clone; all
    /// of the clone's chains are resolved first, so the change has to invalidate them. After
    /// each change `get` must agree with the parent walk for every root, including committed
    /// roots and roots that never had a layer, and the value the clone was taken from must
    /// still agree with its own walk.
    #[test]
    fn chain_lookup_matches_parent_walk_on_random_layer_sets() {
        use proptest::collection::vec;
        use proptest::option::weighted;
        use proptest::prelude::*;
        use proptest::sample::Index;

        // Per layer: whether its parent is a root on disk, otherwise which lower layer it
        // builds on; the keys it writes, from a small set so layers overwrite each other; and
        // an optional layer to commit right after inserting it.
        let case = vec(
            (
                any::<bool>(),
                any::<Index>(),
                vec(0u8..10, 0..4),
                weighted(0.2, any::<Index>()),
            ),
            1..16,
        )
        .prop_flat_map(|layers| {
            let order: Vec<usize> = (0..layers.len()).collect();
            (Just(layers), Just(order).prop_shuffle())
        });

        proptest!(|((layers, order) in case)| {
            let n = layers.len();
            let root = |i: usize| h256(i as u8 + 1);
            let disk_root = |i: usize| h256(i as u8 + 100);
            let parent = |i: usize| {
                let (on_disk, lower, _, _) = &layers[i];
                if i == 0 || *on_disk {
                    disk_root(i)
                } else {
                    root(lower.index(i))
                }
            };
            let mut roots: Vec<H256> = (0..n).map(root).collect();
            roots.extend((0..n).map(disk_root));
            roots.push(H256::zero());
            // Keys 10 and 11 are never written, so the index rules them out before any walk.
            let keys: Vec<Nibbles> = (0..12).map(key).collect();

            let (mut cache, _cell) = cache_with_cell(128, H256::zero());
            for i in order {
                let (_, _, layer_keys, commit) = &layers[i];
                let mut next = cache.clone();
                assert_matches_walk(&next, &roots, &keys);

                let key_values = layer_keys
                    .iter()
                    .map(|k| (key(*k), vec![i as u8, *k]))
                    .collect();
                next.put_batch(parent(i), root(i), i as u64, root(i), key_values);
                assert_matches_walk(&next, &roots, &keys);

                if let Some(target) = commit {
                    next.commit(root(target.index(n)));
                    assert_matches_walk(&next, &roots, &keys);
                }

                assert_matches_walk(&cache, &roots, &keys);
                cache = next;
            }
        });
    }

    /// A layer inserted after its child must join the child's already-resolved chain, and a
    /// layer inserted on top must see the chain below it.
    #[test]
    fn insert_extends_resolved_chains() {
        let (mut cache, _cell) = cache_with_cell(128, H256::zero());
        let (parent, child, top) = (h256(1), h256(2), h256(3));

        // The child arrives first, while its parent is not a layer yet.
        cache.put_batch(parent, child, 2, child, vec![(key(2), vec![2])]);
        assert_eq!(cache.get(child, key(2).as_ref()), Some(vec![2]));

        cache.put_batch(H256::zero(), parent, 1, parent, vec![(key(1), vec![1])]);
        assert_eq!(
            cache.get(child, key(1).as_ref()),
            Some(vec![1]),
            "the late parent must join the child's chain"
        );

        cache.put_batch(child, top, 3, top, vec![(key(3), vec![3])]);
        assert_eq!(cache.get(top, key(1).as_ref()), Some(vec![1]));
        assert_matches_walk(&cache, &[parent, child, top], &[key(1), key(2), key(3)]);
    }

    /// Committing the oldest layer must take it out of every resolved chain and out of the
    /// index, and must free it: no chain keeps it alive.
    #[test]
    fn commit_removes_layers_from_resolved_chains() {
        let (mut cache, _cell) = cache_with_cell(128, H256::zero());
        let roots = build_chain(&mut cache, 10);
        let tip = roots[9];
        let keys: Vec<Nibbles> = (1..=10).map(key).collect();
        assert_eq!(cache.get(tip, key(1).as_ref()), Some(vec![1]));
        let oldest = Arc::downgrade(&cache.layers[&roots[0]].layer);

        cache
            .commit(roots[0])
            .expect("the oldest layer is committed");
        assert!(
            cache.index.entries().iter().all(|(_, id)| *id != 1),
            "the committed layer has no entry left"
        );
        assert_eq!(cache.index.retired_below(), 2);
        assert_eq!(cache.get(tip, key(1).as_ref()), None);
        assert_eq!(cache.get(tip, key(2).as_ref()), Some(vec![2]));
        assert!(
            oldest.upgrade().is_none(),
            "a resolved chain must not keep a committed layer alive"
        );
        assert_matches_walk(&cache, &roots, &keys);
    }

    /// The store changes a clone of the cache while readers keep using the value it was cloned
    /// from: that value must keep answering from its own layers, and a layer the clone
    /// committed must live exactly as long as that value does.
    #[test]
    fn mutating_a_clone_leaves_the_original_unaffected() {
        let (mut original, _cell) = cache_with_cell(128, H256::zero());
        let roots = build_chain(&mut original, 4);
        let tip = roots[3];
        let new_tip = h256(5);
        let mut all_roots = roots.clone();
        all_roots.push(new_tip);
        let keys: Vec<Nibbles> = (1..=5).map(key).collect();
        assert_eq!(original.get(tip, key(1).as_ref()), Some(vec![1]));
        let oldest = Arc::downgrade(&original.layers[&roots[0]].layer);

        let mut clone = original.clone();
        assert_eq!(clone.get(tip, key(1).as_ref()), Some(vec![1]));
        clone
            .commit(roots[0])
            .expect("the oldest layer is committed");
        clone.put_batch(tip, new_tip, 5, new_tip, vec![(key(5), vec![5])]);

        assert_eq!(original.get(tip, key(1).as_ref()), Some(vec![1]));
        assert_eq!(original.get(new_tip, key(5).as_ref()), None);
        assert_eq!(clone.get(tip, key(1).as_ref()), None);
        assert_eq!(clone.get(new_tip, key(2).as_ref()), Some(vec![2]));
        assert_matches_walk(&original, &all_roots, &keys);
        assert_matches_walk(&clone, &all_roots, &keys);

        assert!(
            oldest.upgrade().is_some(),
            "the original still holds the layer its clone committed"
        );
        drop(original);
        assert!(
            oldest.upgrade().is_none(),
            "the clone's chains must not hold the layer it committed"
        );
    }

    /// Forward appends (with RCU `clone()` between every block, mirroring `apply_trie_phase1`)
    /// must preserve existing `ResolvedChain`s, incrementally prepend the new tip chain, stay
    /// bit-for-bit equivalent with a full walk across forks/reorgs/wipes, and strictly clear
    /// chains on commit/evict/out-of-order parent insertion with zero layer leaks.
    #[test]
    fn incremental_resolved_chain_matches_walk_across_append_fork_wipe_and_prune() {
        use super::MAX_CACHED_RESOLVED_CHAINS;
        let (mut cache, _cell) = cache_with_cell(128, H256::zero());
        let mut all_roots = Vec::new();
        let mut all_keys = Vec::new();

        // 1. Linear forward appends with `clone()` between each block (mirroring `apply_trie_phase1`).
        let mut parent = H256::zero();
        for i in 1u8..=16 {
            let root = h256(i);
            let k = key(i);
            let mut next = cache.clone();
            next.put_batch(parent, root, u64::from(i), root, vec![(k.clone(), vec![i])]);
            // Forward append on a resolved parent must move/prepend the chain onto the new tip
            // immediately while keeping total retained chains strictly bounded (O(depth), never O(depth^2)).
            assert!(
                next.layers[&root].chain.get().is_some(),
                "forward append at block {i} should incrementally resolve its chain"
            );
            let cached_chains = next
                .layers
                .values()
                .filter(|entry| entry.chain.get().is_some())
                .count();
            assert!(
                cached_chains <= MAX_CACHED_RESOLVED_CHAINS,
                "retained resolved chains ({cached_chains}) must stay <= {MAX_CACHED_RESOLVED_CHAINS}"
            );
            all_roots.push(root);
            all_keys.push(k);
            assert_matches_walk(&next, &all_roots, &all_keys);
            cache = next;
            parent = root;
        }

        // Reading EVERY historical root (via `pin_root`, `get_with`, and wiped-account
        // `get_storage_slot_with`) must enforce `MAX_CACHED_RESOLVED_CHAINS` immediately at
        // publication time — BEFORE any further mutation or `clone()` — so retained chain
        // metadata is always O(depth).
        let probe_wiped = H256::from_low_u64_be(0x7777);
        cache.wiped_accounts.insert(probe_wiped);
        for &hist_root in &all_roots {
            let _ = cache.pin_root(hist_root);
            let _ = cache.get_with(hist_root, key(1).as_ref(), |v| v.to_vec());
            let _ = cache
                .get_storage_slot_with(hist_root, probe_wiped, key(1).as_ref(), |v| v.to_vec());
        }
        cache.wiped_accounts.remove(&probe_wiped);
        let retained_before_clone = cache
            .layers
            .values()
            .filter(|entry| entry.chain.get().is_some())
            .count();
        assert!(
            retained_before_clone <= MAX_CACHED_RESOLVED_CHAINS,
            "retained chains immediately after historical reads ({retained_before_clone}) must stay <= {MAX_CACHED_RESOLVED_CHAINS}"
        );
        assert_eq!(
            retained_before_clone,
            cache.cached_chain_count.load(Ordering::Acquire),
            "cached_chain_count must track exact populated chains"
        );

        let pruned_clone = cache.clone();
        let clone_cached_chains = pruned_clone
            .layers
            .values()
            .filter(|entry| entry.chain.get().is_some())
            .count();
        assert!(
            clone_cached_chains <= MAX_CACHED_RESOLVED_CHAINS,
            "cloned cache must retain at most {MAX_CACHED_RESOLVED_CHAINS} chains, got {clone_cached_chains}"
        );
        assert_eq!(
            clone_cached_chains,
            pruned_clone.cached_chain_count.load(Ordering::Acquire)
        );
        assert!(
            pruned_clone.layers[&h256(16)].chain.get().is_some(),
            "newest tip chain must survive clone"
        );
        assert_matches_walk(&pruned_clone, &all_roots, &all_keys);
        drop(pruned_clone);

        // 2. Fork/reorg branch off block 8 with a storage wipe on account `wiped_acct`.
        let fork_parent = h256(8);
        let fork_a = h256(101);
        let fork_b = h256(102);
        let wiped_acct = H256::from_low_u64_be(0x9999);
        let slot_key = key(200);
        cache.put_batch_with_wipes(
            fork_parent,
            fork_a,
            9,
            fork_a,
            vec![(key(101), vec![101])],
            vec![wiped_acct],
        );
        // Resolve `fork_a` once, then verify forward append to `fork_b` prepends incrementally.
        let _ = cache.get_with(fork_a, key(101).as_ref(), |v| v.to_vec());
        assert!(cache.layers[&fork_a].chain.get().is_some());
        cache.put_batch(fork_a, fork_b, 10, fork_b, vec![(key(102), vec![102])]);
        assert!(cache.layers[&fork_b].chain.get().is_some());
        assert!(
            cache.layers[&fork_a].chain.get().is_none(),
            "parent chain must be moved onto child to avoid quadratic retention"
        );
        all_roots.extend([fork_a, fork_b]);
        all_keys.extend([key(101), key(102), slot_key.clone()]);
        assert_matches_walk(&cache, &all_roots, &all_keys);

        // Wiped account barrier must be present on both `fork_a` and its descendant `fork_b`,
        // and absent on the unaffected canonical tip `h256(16)`.
        assert_eq!(
            cache.get_storage_slot_with(fork_b, wiped_acct, slot_key.as_ref(), |v| v.to_vec()),
            Some(Vec::new()),
            "descendant of wiping layer must observe empty wipe barrier"
        );
        assert_eq!(
            cache.get_storage_slot_with(h256(16), wiped_acct, slot_key.as_ref(), |v| v.to_vec()),
            None,
            "sibling canonical branch must not observe fork's wipe barrier"
        );
        let pinned_fork_b = cache.pin_root(fork_b);
        assert_eq!(
            pinned_fork_b.get_storage_slot_with(wiped_acct, slot_key.as_ref(), |v| v.to_vec()),
            Some(Vec::new())
        );

        // 3. Evicting `fork_a` must drop `fork_a` and `fork_b` and clear stale chains cleanly.
        let weak_fork_a = Arc::downgrade(&cache.layers[&fork_a].layer);
        drop(pinned_fork_b);
        cache.evict_layer(fork_a);
        assert!(weak_fork_a.upgrade().is_none());
        assert!(!cache.contains(fork_a));
        assert!(!cache.contains(fork_b));
        assert_matches_walk(&cache, &all_roots, &all_keys);

        // 4. Committing block 4 must prune blocks 1..=4 with zero Arc retention in remaining chains.
        let weak_oldest = Arc::downgrade(&cache.layers[&h256(1)].layer);
        let committed = cache.commit(h256(4)).expect("commit blocks 1..=4");
        assert_eq!(committed.len(), 4);
        assert!(
            weak_oldest.upgrade().is_none(),
            "committed layer must not be retained by any cached ResolvedChain"
        );
        assert_matches_walk(&cache, &all_roots, &all_keys);
    }

    /// With a deep-reorg overlay installed, layer lookups are unchanged: a layer hit wins over
    /// the overlay, a layer miss falls through to the overlay, and an overlay miss to disk.
    #[test]
    fn overlay_does_not_change_layer_lookups() {
        struct DiskDb;
        impl TrieDB for DiskDb {
            fn get(&self, _key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
                Ok(Some(b"disk".to_vec()))
            }
            fn put_batch(&self, _key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
                unimplemented!()
            }
        }

        let pivot = h256(50);
        let (first, tip) = (h256(51), h256(52));
        let roots = [pivot, first, tip];
        let keys: Vec<Nibbles> = (1..=4).map(key).collect();
        let mut overlay = Overlay {
            serves_root: pivot,
            ..Default::default()
        };
        overlay.absorb(JournalEntry {
            block_hash: h256(60),
            parent_state_root: pivot,
            account_trie_diff: vec![],
            storage_trie_diff: vec![],
            account_flat_diff: vec![
                (key(1).as_ref().to_vec(), Some(b"pivot-1".to_vec())),
                (key(2).as_ref().to_vec(), Some(b"pivot-2".to_vec())),
            ],
            storage_flat_diff: vec![],
        });

        // As after a deep reorg: a fresh cache with the overlay, then new-chain layers on top
        // of the pivot, which has no layer of its own.
        let (mut cache, _cell) = cache_with_cell(128, H256::zero());
        cache.set_overlay(Arc::new(overlay));
        cache.put_batch(pivot, first, 51, first, vec![(key(1), vec![51])]);
        assert_matches_walk(&cache, &roots, &keys);
        cache.put_batch(first, tip, 52, tip, vec![(key(3), vec![52])]);
        assert_matches_walk(&cache, &roots, &keys);

        let reader = TrieWrapper::new(tip, Arc::new(cache), Box::new(DiskDb), None);
        assert_eq!(
            reader.get(key(1)).unwrap(),
            Some(vec![51]),
            "a layer hit wins over the overlay"
        );
        assert_eq!(
            reader.get(key(2)).unwrap(),
            Some(b"pivot-2".to_vec()),
            "a layer miss reads the overlay"
        );
        assert_eq!(reader.get(key(3)).unwrap(), Some(vec![52]));
        assert_eq!(
            reader.get(key(4)).unwrap(),
            Some(b"disk".to_vec()),
            "an overlay miss reads disk"
        );
    }

    /// A root with no layer has no chain: `get` returns `None` even for keys a live layer
    /// holds, so the caller falls through to the overlay or disk. That includes a root whose
    /// layer was committed after its chain had been resolved.
    #[test]
    fn root_without_layer_returns_none() {
        let (mut cache, _cell) = cache_with_cell(128, H256::zero());
        let roots = build_chain(&mut cache, 10);
        let missing = h256(99);
        assert_eq!(cache.get(missing, key(1).as_ref()), None);
        assert_eq!(cache.get(roots[0], key(1).as_ref()), Some(vec![1]));

        cache
            .commit(roots[0])
            .expect("the oldest layer is committed");
        assert_eq!(cache.get(roots[0], key(1).as_ref()), None);
        assert_eq!(cache.get(roots[1], key(2).as_ref()), Some(vec![2]));
        assert_eq!(
            cache.get(roots[0], key(2).as_ref()),
            None,
            "a key a live layer holds"
        );

        let mut all_roots = roots;
        all_roots.push(missing);
        let keys: Vec<Nibbles> = (1..=10).map(key).collect();
        assert_matches_walk(&cache, &all_roots, &keys);
    }

    /// Two layers whose parents point at each other: B <-> C.
    fn cycle_cache() -> (TrieLayerCache, H256, H256) {
        let (b, c) = (h256(20), h256(21));
        let (mut cache, _cell) = cache_with_cell(4, H256::zero());
        cache.put_batch(b, c, 21, c, vec![(key(21), vec![21])]);
        cache.put_batch(c, b, 20, b, vec![(key(20), vec![20])]);
        // A layer off the cycle puts key 30 in the index, so a lookup of it walks the cycle.
        cache.put_batch(
            H256::zero(),
            h256(30),
            30,
            h256(30),
            vec![(key(30), vec![30])],
        );
        (cache, b, c)
    }

    /// On a parent cycle through the start, a key held by a layer on the cycle is found.
    #[test]
    fn cycle_lookup_finds_keys_on_the_cycle() {
        let (cache, b, c) = cycle_cache();
        assert_eq!(cache.get(c, key(20).as_ref()), Some(vec![20]));
        assert_eq!(cache.get(b, key(21).as_ref()), Some(vec![21]));
        assert_matches_walk(&cache, &[b, c], &[key(20), key(21)]);
    }

    /// On a parent cycle through the start, a key no layer on the cycle holds panics.
    #[test]
    #[should_panic(expected = "State cycle found")]
    fn cycle_lookup_miss_panics() {
        let (cache, _, c) = cycle_cache();
        cache.get(c, key(30).as_ref());
    }

    /// A loop below the start (Z -> B <-> C) never comes back to Z: keys on the loop are still
    /// found, and a miss panics once the walk has visited as many layers as the cache holds.
    #[test]
    #[should_panic(expected = "State cycle found")]
    fn loop_below_the_start_panics_on_miss() {
        let (mut cache, b, _) = cycle_cache();
        let z = h256(22);
        cache.put_batch(b, z, 22, z, vec![(key(22), vec![22])]);
        assert_eq!(cache.get(z, key(21).as_ref()), Some(vec![21]));
        cache.get(z, key(30).as_ref());
    }

    /// (a) Zero cell means "no safe commit point yet" -> get_commitable returns None.
    #[test]
    fn zero_cell_yields_none() {
        let (mut cache, _cell) = cache_with_cell(4, H256::zero());
        let roots = build_chain(&mut cache, 5);
        assert_eq!(cache.get_commitable(*roots.last().unwrap()), None);
    }

    /// (b) Safe root on the parent walk -> get_commitable returns Some(safe_root).
    #[test]
    fn safe_root_on_walk_yields_some() {
        let safe = h256(2);
        let (mut cache, _cell) = cache_with_cell(4, safe);
        let roots = build_chain(&mut cache, 4);
        // Walk from L4: L4 -> L3 -> L2 (== safe) -> Some(L2).
        assert_eq!(cache.get_commitable(roots[3]), Some(safe));
    }

    /// (c) parent_state_root == safe root -> immediate Some, no walk needed.
    #[test]
    fn parent_equals_safe_root_yields_some() {
        let roots = {
            let (mut cache, _cell) = cache_with_cell(4, H256::zero());
            build_chain(&mut cache, 3)
        };
        let l3 = roots[2];
        let (mut cache, _cell) = cache_with_cell(4, l3);
        build_chain(&mut cache, 3);
        assert_eq!(cache.get_commitable(l3), Some(l3));
    }

    /// (c2) Regression: `parent_state_root == safe_root` but that root has no layer, the steady
    /// state on L2 where empty blocks keep their parent's root. Branch (c) used to match on the
    /// root value alone and hand `commit_to_disk` something it could not commit.
    #[test]
    fn parent_equals_safe_root_without_layer_yields_none() {
        let orphan = h256(7);
        let (mut cache, _cell) = cache_with_cell(4, orphan);
        // An empty block: parent == state_root, so `put_batch` inserts nothing.
        cache.put_batch(orphan, orphan, 7, orphan, vec![]);
        assert!(
            !cache.has_layer(orphan),
            "empty-block root must not create a layer"
        );
        assert_eq!(
            cache.get_commitable(orphan),
            None,
            "a safe root with no layer is not committable, even when it equals the parent"
        );
    }

    /// (c3) A flushed root is pruned by `commit`, so it must not be offered again.
    #[test]
    fn already_committed_safe_root_yields_none() {
        let safe = h256(2);
        let (mut cache, _cell) = cache_with_cell(4, safe);
        build_chain(&mut cache, 3);
        assert_eq!(cache.get_commitable(safe), Some(safe));
        cache.commit(safe).expect("first commit flushes the layer");
        assert!(!cache.has_layer(safe), "commit prunes the flushed layer");
        assert_eq!(
            cache.get_commitable(safe),
            None,
            "re-committing an already-flushed root must not be offered again"
        );
    }

    /// (d) Safe root not an ancestor (never inserted as a layer) -> None, regardless of depth.
    #[test]
    fn safe_root_not_ancestor_yields_none() {
        let (mut cache, _cell) = cache_with_cell(4, h256(99));
        // 6 layers (> threshold) so an old depth-only path would have fired.
        let roots = build_chain(&mut cache, 6);
        assert_eq!(cache.get_commitable(*roots.last().unwrap()), None);
    }

    /// (e) Cycle guard: a B -> C -> B link must terminate and return None.
    #[test]
    fn cycle_guard_terminates() {
        let b = h256(20);
        let c = h256(21);
        let (mut cache, _cell) = cache_with_cell(4, h256(99));
        // Insert C (parent B) then B (parent C); neither key pre-exists, so both insert,
        // forming the cycle B <-> C. The safe root (h256(99)) is absent on purpose.
        cache.put_batch(b, c, 21, c, vec![(key(21), vec![21])]);
        cache.put_batch(c, b, 20, b, vec![(key(20), vec![20])]);
        // Walking from C must terminate (start-of-walk + bounded-walk guards) and yield None.
        assert_eq!(cache.get_commitable(c), None);
    }

    /// (f) commit(safe_root) removes the safe layer and all older ones, retaining layers above it.
    #[test]
    fn commit_retains_layers_above_safe_root() {
        let safe = h256(2);
        let (mut cache, _cell) = cache_with_cell(4, safe);
        let roots = build_chain(&mut cache, 4);
        let (l3, l4) = (roots[2], roots[3]);
        assert_eq!(cache.get_commitable(roots[3]), Some(safe));

        cache.commit(safe);
        let remaining: HashSet<H256> = cache.layers.keys().copied().collect();
        let expected: HashSet<H256> = [l3, l4].into_iter().collect();
        assert_eq!(
            remaining, expected,
            "commit(safe) must retain only the layers above it"
        );
    }

    /// Each commit takes its layers' keys out of the index at once: lookups never find a key in
    /// a removed layer, and the index holds exactly the entries of the layers left.
    #[test]
    fn committed_keys_leave_the_index_at_once() {
        let (mut cache, _cell) = cache_with_cell(16, H256::zero());
        let roots = build_chain(&mut cache, 10);
        let tip = roots[9];
        let assert_index_holds_the_live_layers = |cache: &TrieLayerCache| {
            let layers = cache.layers.values().map(|entry| entry.layer.as_ref());
            assert_eq!(cache.index.entries(), index_entries_of(cache, layers));
        };

        cache.commit(roots[1]);
        assert_eq!(cache.index.retired_below(), 3);
        assert_index_holds_the_live_layers(&cache);
        assert_eq!(cache.get(tip, key(1).as_ref()), None);
        assert_eq!(cache.get(tip, key(2).as_ref()), None);
        assert_eq!(cache.get(tip, key(5).as_ref()), Some(vec![5]));

        cache.commit(roots[3]);
        assert_eq!(cache.index.retired_below(), 5);
        assert_index_holds_the_live_layers(&cache);
        assert_eq!(cache.get(tip, key(4).as_ref()), None);
        assert_eq!(cache.get(tip, key(10).as_ref()), Some(vec![10]));
    }

    /// (g) Memory bound: after building > threshold layers and committing at a safe root that
    /// keeps the chain bounded, the retained layer count stays <= commit_threshold + 1.
    #[test]
    fn memory_bound_after_commit() {
        let threshold = 4usize;
        // Build threshold + 3 = 7 layers; set the safe root `threshold` below the tip.
        let n = (threshold + 3) as u8;
        let safe = h256(n - threshold as u8); // h256(3): leaves layers 4..=7 above it
        let (mut cache, _cell) = cache_with_cell(threshold, safe);
        let roots = build_chain(&mut cache, n);
        let tip = *roots.last().unwrap();

        let commitable = cache.get_commitable(tip).expect("safe root on the walk");
        cache.commit(commitable);
        assert!(
            cache.layers.len() <= threshold + 1,
            "retained layers ({}) must stay within commit_threshold + 1 ({})",
            cache.layers.len(),
            threshold + 1
        );
    }

    /// Why live block-by-block execution must NOT use the depth gate: with nothing canonicalized
    /// (safe_commit cell ZERO), the depth gate would flush a non-canonical layer and prune genesis
    /// -> the "post-state for block 0 absent" wedge. The canonical gate commits nothing instead.
    ///
    /// Wedge simulation: non-canonical newPayload layers pile up but nothing is canonicalized,
    /// so the safe_commit cell stays ZERO and never advances.
    #[test]
    fn live_canonical_gate_holds_while_depth_gate_would_commit() {
        // threshold = 4, safe_commit cell = ZERO (nothing canonicalized).
        let (mut cache, _cell) = cache_with_cell(4, H256::zero());
        // Linear chain L1 <- L2 <- L3 <- L4 <- L5 (distinct keys so guards pass).
        let roots = build_chain(&mut cache, 5);
        let l5 = *roots.last().unwrap();

        // Depth gate: commits a layer at depth 4 -> would prune genesis on the path-keyed disk
        // root if used in live mode. This is why live mode uses the canonical gate below.
        assert!(
            cache.get_commitable_by_depth(l5, 4).is_some(),
            "depth-only gate commits at depth 4 regardless of canonicality"
        );

        // Canonical gate (live mode): safe_commit cell is zero, so nothing is committed and
        // genesis is preserved.
        assert_eq!(
            cache.get_commitable(l5),
            None,
            "canonical gate must commit nothing while safe_commit is zero (the wedge fix)"
        );
    }

    /// Batch execution (full sync / import) must still flush even when no FCU has advanced the
    /// safe-commit cell. The canonical gate stays parked at zero (import does not FCU until the
    /// end; full sync's `head - 128` root never lands on a ~1024-block batch boundary), so batch
    /// mode commits by depth instead -> memory stays bounded and state is durable across restart.
    #[test]
    fn batch_depth_gate_flushes_without_safe_commit() {
        // safe_commit cell = ZERO, as during bulk import before the terminal FCU.
        let (mut cache, _cell) = cache_with_cell(4, H256::zero());
        // Five batch layers stacked (each stands in for ~1024 blocks in real batch mode).
        let roots = build_chain(&mut cache, 5);
        let tip = *roots.last().unwrap();

        // Canonical gate would never flush here -> unbounded memory (the regression iovoid flagged).
        assert_eq!(
            cache.get_commitable(tip),
            None,
            "canonical gate never flushes batch layers while safe_commit is zero"
        );

        // Depth gate (batch mode) flushes the layer BATCH_COMMIT_THRESHOLD deep: root_2 sits 4
        // layers below the tip (tip=root_5).
        assert_eq!(
            cache.get_commitable_by_depth(tip, 4),
            Some(roots[1]),
            "batch depth gate must flush the layer 4 deep, bounding memory"
        );
    }

    /// What the parent walk through the `layers` map finds, the semantics `get` keeps.
    #[derive(Debug, PartialEq)]
    enum Walk {
        Found(Vec<u8>),
        Missing,
        /// The walk loops without finding the key: it would never reach the on-disk state.
        Cycle,
    }

    /// The parent walk, one map lookup per layer, without the index. A walk that visits as
    /// many layers as the cache holds and can still go on is looping.
    fn reference_walk(cache: &TrieLayerCache, state_root: H256, key: &[u8]) -> Walk {
        let mut current = state_root;
        let raw_hash = cache.index.raw_hash(key);
        for _ in 0..cache.layers.len() {
            let Some(entry) = cache.layers.get(&current) else {
                return Walk::Missing;
            };
            if let Some(value) = entry.layer.nodes.get_with_hash(raw_hash, key) {
                return Walk::Found(value.clone());
            }
            current = entry.layer.parent;
        }
        if cache.layers.contains_key(&current) {
            Walk::Cycle
        } else {
            Walk::Missing
        }
    }

    /// Asserts `get` returns what the parent walk finds on the same cache value. Where the
    /// walk loops, `get` panics as it always has, or returns `None` when the key is ruled out
    /// before the walk.
    #[track_caller]
    fn assert_lookup_matches_walk(cache: &TrieLayerCache, state_root: H256, key: &[u8]) {
        let found = catch_unwind(AssertUnwindSafe(|| cache.get(state_root, key)));
        match reference_walk(cache, state_root, key) {
            Walk::Found(value) => assert_eq!(
                found.ok(),
                Some(Some(value)),
                "root {state_root:?}, key {key:?}"
            ),
            Walk::Missing => assert_eq!(found.ok(), Some(None), "root {state_root:?}, key {key:?}"),
            Walk::Cycle => match found {
                Ok(value) => assert_eq!(value, None, "root {state_root:?}, key {key:?}"),
                Err(payload) => assert_eq!(
                    payload.downcast_ref::<&str>(),
                    Some(&"State cycle found"),
                    "root {state_root:?}, key {key:?}"
                ),
            },
        }
    }

    /// The `(hash, id)` entries the index must hold for `layers`.
    fn index_entries_of<'a>(
        cache: &TrieLayerCache,
        layers: impl Iterator<Item = &'a TrieLayer>,
    ) -> BTreeSet<(u64, usize)> {
        layers
            .flat_map(|layer| {
                layer
                    .nodes
                    .keys()
                    .map(move |key| (cache.index.hash(key), layer.id))
            })
            .collect()
    }

    fn layer_ids(cache: &TrieLayerCache) -> BTreeSet<usize> {
        cache.layers.values().map(|entry| entry.layer.id).collect()
    }

    fn masked_cache(mask: u64) -> TrieLayerCache {
        let (mut cache, _cell) = cache_with_cell(128, H256::zero());
        cache.index = Arc::new(FlatIndex::with_hash_mask(mask));
        cache
    }

    /// One step of [`lookups_match_the_walk_on_every_snapshot`].
    #[derive(Debug, Clone)]
    enum Step {
        /// Insert a layer at root `root` on top of `parent` (a layer root, or past the layer
        /// roots an on-disk root) writing `keys`, and publish it.
        Put { root: u8, parent: u8, keys: Vec<u8> },
        /// Commit at `root`; publish the result, or drop it as after a failed disk write.
        Commit { root: u8, publish: bool },
        /// A reader starts holding the published snapshot.
        Hold,
        /// A reader drops its snapshot.
        Release(proptest::sample::Index),
    }

    /// Random layer sets built as the store builds them: each change is made to a clone of
    /// the published value, which readers may keep using. Layers arrive before their
    /// parents, fork, reuse committed roots and form parent cycles; commits land at any root
    /// and some are never published. After every step, every snapshot still held answers
    /// every root and key as its own parent walk does, with full and with 2-bit index hashes
    /// (which collide constantly). The index holds exactly the entries of the layers indexed
    /// and not yet retired, and every one of them is a layer of the published value: nothing
    /// leaks.
    #[test]
    fn lookups_match_the_walk_on_every_snapshot() {
        use proptest::bool::weighted;
        use proptest::collection::vec;
        use proptest::prelude::*;
        use proptest::sample::Index;

        const ROOTS: u8 = 10;
        let step = prop_oneof![
            4 => (0..ROOTS, 0..ROOTS + 3, vec(0u8..8, 0..4))
                .prop_map(|(root, parent, keys)| Step::Put { root, parent, keys }),
            2 => (0..ROOTS, weighted(0.75)).prop_map(|(root, publish)| Step::Commit { root, publish }),
            1 => Just(Step::Hold),
            1 => any::<Index>().prop_map(Step::Release),
        ];
        let case = (vec(step, 1..40), prop_oneof![Just(u64::MAX), Just(0b11)]);

        proptest!(|((steps, mask) in case)| {
            let root = |i: u8| h256(i + 1);
            let parent_root = |i: u8| if i < ROOTS { root(i) } else { h256(i + 100) };
            let mut lookup_roots: Vec<H256> = (0..ROOTS + 3).map(parent_root).collect();
            lookup_roots.push(H256::zero());
            // Keys 8 and 9 are never written.
            let keys: Vec<Nibbles> = (0..10).map(key).collect();
            let check = |cache: &TrieLayerCache| {
                for state_root in &lookup_roots {
                    for key in &keys {
                        assert_lookup_matches_walk(cache, *state_root, key.as_ref());
                    }
                }
            };

            let mut published = Arc::new(masked_cache(mask));
            let mut held: Vec<Arc<TrieLayerCache>> = Vec::new();
            // Keys of every layer indexed and not yet retired, by id.
            let mut indexed: BTreeMap<usize, Vec<Vec<u8>>> = BTreeMap::new();
            let mut failed_commits = false;
            for (n, step) in steps.into_iter().enumerate() {
                match step {
                    Step::Put { root: at, parent, keys } => {
                        let mut next = (*published).clone();
                        let key_values: Vec<(Nibbles, Vec<u8>)> = keys
                            .iter()
                            .map(|k| (key(*k), vec![at, *k, n as u8]))
                            .collect();
                        let before = layer_ids(&next);
                        next.put_batch(parent_root(parent), root(at), n as u64, root(at), key_values);
                        for id in layer_ids(&next).difference(&before) {
                            indexed.insert(*id, keys.iter().map(|k| key(*k).as_ref().to_vec()).collect());
                        }
                        published = Arc::new(next);
                    }
                    Step::Commit { root: at, publish } => {
                        let mut next = (*published).clone();
                        let before = layer_ids(&next);
                        next.commit(root(at));
                        for id in before.difference(&layer_ids(&next)) {
                            indexed.remove(id);
                        }
                        if publish {
                            published = Arc::new(next);
                        } else {
                            check(&next);
                            failed_commits |= before != layer_ids(&next);
                        }
                    }
                    Step::Hold => held.push(Arc::clone(&published)),
                    Step::Release(index) => {
                        if !held.is_empty() {
                            held.remove(index.index(held.len()));
                        }
                    }
                }

                check(&published);
                for snapshot in &held {
                    check(snapshot);
                }

                let expected: BTreeSet<(u64, usize)> = indexed
                    .iter()
                    .flat_map(|(id, keys)| keys.iter().map(|k| (published.index.hash(k), *id)))
                    .collect();
                prop_assert_eq!(published.index.entries(), expected);
                let live = layer_ids(&published);
                let indexed_ids: BTreeSet<usize> = indexed.keys().copied().collect();
                prop_assert!(indexed_ids.is_subset(&live), "the index names a layer no snapshot will publish");
                let retired_below = published.index.retired_below();
                prop_assert!(live.difference(&indexed_ids).all(|id| *id < retired_below));
                if !failed_commits {
                    prop_assert_eq!(&indexed_ids, &live);
                    let layers = published.layers.values().map(|entry| entry.layer.as_ref());
                    prop_assert_eq!(
                        published.index.entries().len(),
                        index_entries_of(&published, layers).len()
                    );
                }
            }
        });
    }

    /// Out-of-order layers: 3 is inserted before its parent 7, so the chain from 3 reads
    /// 3 <- 7 <- 2 and 9 (on 7) reads 9 <- 7 <- 2. Committing at 3 removes 3, 7 and 2 plus
    /// the older orphan 1, so the watermark has to clear 7, not just 3. A snapshot from before
    /// the commit must keep reading every key from those layers, through chains resolved before
    /// and after the commit, also once later layers go in on top.
    #[test]
    fn retired_layers_stay_readable_from_older_snapshots() {
        let (mut cache, _cell) = cache_with_cell(128, H256::zero());
        let disk = h256(100);
        let r = h256;
        let kv = |pairs: &[(u8, &str)]| -> Vec<(Nibbles, Vec<u8>)> {
            pairs
                .iter()
                .map(|(k, v)| (key(*k), v.as_bytes().to_vec()))
                .collect()
        };
        // Ids follow insertion order: layer `i` below gets id `i`.
        cache.put_batch(disk, r(1), 1, r(1), kv(&[(1, "1a")]));
        cache.put_batch(disk, r(2), 2, r(2), kv(&[(1, "2a"), (2, "2b"), (5, "2e")]));
        cache.put_batch(r(7), r(3), 3, r(3), kv(&[(4, "3d")]));
        cache.put_batch(disk, r(4), 4, r(4), kv(&[(20, "4")]));
        cache.put_batch(r(2), r(5), 5, r(5), kv(&[(5, "5e")]));
        cache.put_batch(disk, r(6), 6, r(6), kv(&[(21, "6")]));
        cache.put_batch(r(2), r(7), 7, r(7), kv(&[(2, "7b"), (3, "7c"), (6, "7f")]));
        cache.put_batch(r(7), r(8), 8, r(8), kv(&[(22, "8")]));
        cache.put_batch(r(7), r(9), 9, r(9), kv(&[(3, "9c")]));
        for (root, id) in (1..=9).map(|i| (r(i), usize::from(i))) {
            assert_eq!(cache.layers[&root].layer.id, id);
        }
        let roots: Vec<H256> = (1..=10).map(r).chain([disk]).collect();
        let keys: Vec<Nibbles> = [1, 2, 3, 4, 5, 6, 20, 21, 22, 23].map(key).to_vec();
        let check = |cache: &TrieLayerCache| {
            for root in &roots {
                for key in &keys {
                    assert_lookup_matches_walk(cache, *root, key.as_ref());
                }
            }
        };

        // One reader resolves its chains before the commit, the other only after it.
        let resolved = Arc::new(cache);
        check(&resolved);
        let unresolved = Arc::new((*resolved).clone());

        let mut committed = (*resolved).clone();
        let removed = committed.commit(r(3)).expect("3 is a layer");
        assert_eq!(removed.len(), 3, "3, 7 and 2 are committed");
        assert_eq!(
            layer_ids(&committed),
            BTreeSet::from([4, 5, 6, 8, 9]),
            "the orphan 1 is pruned"
        );
        assert_eq!(committed.index.retired_below(), 8);

        for old in [&resolved, &unresolved] {
            check(old);
            assert_eq!(old.get(r(9), key(6).as_ref()), Some(b"7f".to_vec()));
            assert_eq!(old.get(r(9), key(3).as_ref()), Some(b"9c".to_vec()));
            assert_eq!(old.get(r(9), key(2).as_ref()), Some(b"7b".to_vec()));
            assert_eq!(old.get(r(9), key(1).as_ref()), Some(b"2a".to_vec()));
            assert_eq!(old.get(r(3), key(4).as_ref()), Some(b"3d".to_vec()));
            assert_eq!(old.get(r(5), key(5).as_ref()), Some(b"5e".to_vec()));
            assert_eq!(old.get(r(1), key(1).as_ref()), Some(b"1a".to_vec()));
        }
        check(&committed);
        assert_eq!(committed.get(r(9), key(6).as_ref()), None);
        assert_eq!(committed.get(r(9), key(3).as_ref()), Some(b"9c".to_vec()));
        assert_eq!(committed.get(r(5), key(1).as_ref()), None);

        let mut next = committed.clone();
        next.put_batch(r(9), r(10), 10, r(10), kv(&[(6, "10f"), (23, "10")]));
        check(&next);
        assert_eq!(next.get(r(10), key(6).as_ref()), Some(b"10f".to_vec()));
        assert_eq!(next.get(r(10), key(3).as_ref()), Some(b"9c".to_vec()));
        for old in [&resolved, &unresolved] {
            check(old);
            assert_eq!(old.get(r(9), key(6).as_ref()), Some(b"7f".to_vec()));
        }
        let layers = next.layers.values().map(|entry| entry.layer.as_ref());
        assert_eq!(next.index.entries(), index_entries_of(&next, layers));
    }

    /// A commit raises the watermark and then removes the removed layers' entries one layer
    /// at a time, while readers keep looking keys up. With a key in both removed layers, a
    /// reader on the snapshot from before must get the newer value at every step, whichever
    /// layer's entries go first: an entry left by the older layer must not be trusted.
    #[test]
    fn partially_retired_layers_stay_readable() {
        for newer_first in [true, false] {
            let (mut cache, _cell) = cache_with_cell(128, H256::zero());
            let (r1, r2, r3) = (h256(1), h256(2), h256(3));
            cache.put_batch(H256::zero(), r1, 1, r1, vec![(key(1), b"old".to_vec())]);
            cache.put_batch(r1, r2, 2, r2, vec![(key(1), b"new".to_vec())]);
            cache.put_batch(r2, r3, 3, r3, vec![(key(3), b"top".to_vec())]);
            let reader = Arc::new(cache);
            let assert_reads = |step: &str| {
                assert_eq!(
                    reader.get(r3, key(1).as_ref()),
                    Some(b"new".to_vec()),
                    "{step}, newer layer's entries removed first: {newer_first}"
                );
                assert_eq!(reader.get(r1, key(1).as_ref()), Some(b"old".to_vec()));
                assert_eq!(reader.get(r3, key(3).as_ref()), Some(b"top".to_vec()));
                assert_eq!(reader.get(r3, key(9).as_ref()), None);
            };
            assert_reads("before the commit");

            // What committing at r2 does to the shared index, one step at a time.
            let older = Arc::clone(&reader.layers[&r1].layer);
            let newer = Arc::clone(&reader.layers[&r2].layer);
            reader.index.raise_watermark(newer.id);
            assert_reads("watermark raised");
            let (first, second) = if newer_first {
                (&newer, &older)
            } else {
                (&older, &newer)
            };
            reader.index.remove_layer(first);
            assert_reads("one layer's entries removed");
            reader.index.remove_layer(second);
            assert_reads("both layers' entries removed");
        }
    }

    /// With every key hashing alike, each layer of a chain is a candidate for every key: a
    /// lookup must go past candidates that lack the key down to the one that holds it.
    #[test]
    fn colliding_hashes_fall_through_to_older_candidates() {
        let mut cache = masked_cache(0);
        let roots = build_chain(&mut cache, 6);
        let tip = roots[5];
        for i in 1..=6 {
            assert_eq!(cache.get(tip, key(i).as_ref()), Some(vec![i]));
        }
        assert_eq!(cache.get(tip, key(7).as_ref()), None);
        assert_eq!(cache.get(roots[2], key(5).as_ref()), None);
        let keys: Vec<Nibbles> = (1..=7).map(key).collect();
        for root in &roots {
            for key in &keys {
                assert_lookup_matches_walk(&cache, *root, key.as_ref());
            }
        }
        assert_eq!(cache.index.entries().len(), 6, "one hash, six layer ids");
    }

    /// A chain whose ids are far apart (other layers took the ids in between) has no position
    /// table and finds its layers by id with a binary search.
    #[test]
    fn chains_with_wide_id_gaps_find_layers_by_id() {
        let (mut cache, _cell) = cache_with_cell(128, H256::zero());
        let (bottom, top) = (h256(1), h256(2));
        cache.put_batch(H256::zero(), bottom, 1, bottom, vec![(key(1), vec![1])]);
        for i in 0..200u64 {
            let root = H256::from_low_u64_be(1000 + i);
            cache.put_batch(H256::zero(), root, 0, root, vec![(key(3), vec![3])]);
        }
        cache.put_batch(bottom, top, 2, top, vec![(key(2), vec![2])]);
        assert_eq!(cache.get(top, key(1).as_ref()), Some(vec![1]));
        let chain = cache.layers[&top].chain.get().expect("resolved");
        assert!(chain.indexed() && chain.positions.is_empty());

        assert_eq!(cache.get(top, key(2).as_ref()), Some(vec![2]));
        assert_eq!(cache.get(top, key(3).as_ref()), None);
        for k in 1..=4 {
            assert_lookup_matches_walk(&cache, top, key(k).as_ref());
        }
    }

    /// Committed layers and pruned orphans leave the index; nothing else does.
    #[test]
    fn commit_removes_exactly_the_removed_layers_from_the_index() {
        let (mut cache, _cell) = cache_with_cell(128, H256::zero());
        let put = |cache: &mut TrieLayerCache, parent: H256, root: H256, k: u8| {
            cache.put_batch(
                parent,
                root,
                0,
                root,
                vec![(key(k), vec![k]), (key(99), vec![k])],
            );
        };
        // Chain 1..=10 (ids 1, 2, 3, 5, ..., 11), a fork off 2 with id 4 that a commit at 5
        // prunes, and a fork off 3 with id 12 that outlives it.
        put(&mut cache, H256::zero(), h256(1), 1);
        put(&mut cache, h256(1), h256(2), 2);
        put(&mut cache, h256(2), h256(3), 3);
        put(&mut cache, h256(2), h256(60), 60);
        for i in 4..=10 {
            put(&mut cache, h256(i - 1), h256(i), i);
        }
        put(&mut cache, h256(3), h256(50), 50);
        assert_eq!(cache.layers[&h256(50)].layer.id, 12);

        let mut next = cache.clone();
        next.commit(h256(5)).expect("layer 5 is committed");
        assert!(!next.has_layer(h256(60)), "the old fork is pruned");
        assert!(next.has_layer(h256(50)), "the late fork has a higher id");
        assert_eq!(next.index.retired_below(), 7, "layer 5 has id 6");
        let layers = next.layers.values().map(|entry| entry.layer.as_ref());
        assert_eq!(next.index.entries(), index_entries_of(&next, layers));
        assert_eq!(next.get(h256(50), key(50).as_ref()), Some(vec![50]));
        assert_eq!(next.get(h256(50), key(3).as_ref()), None);
        assert_eq!(next.get(h256(10), key(99).as_ref()), Some(vec![10]));

        next.commit(h256(10)).expect("the tip is committed");
        assert_eq!(layer_ids(&next), BTreeSet::from([12]));
        next.commit(h256(50)).expect("the late fork is committed");
        assert!(
            next.index.entries().is_empty(),
            "every layer left the index"
        );
        // The value it was cloned from still reads its own layers.
        assert_eq!(cache.get(h256(10), key(1).as_ref()), Some(vec![1]));
        assert_eq!(cache.get(h256(60), key(1).as_ref()), Some(vec![1]));
    }

    /// Small deterministic generator for the concurrency test.
    struct SplitMix(u64);
    impl SplitMix {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// Sixteen readers look keys up on the snapshots they hold while a writer publishes
    /// clones that add layers (some forked), commit the bottom layer, or fail a commit and
    /// drop it. Every read must match the parent walk on the reader's own snapshot, with full
    /// and with 3-bit index hashes. Afterwards the index holds every entry of each published
    /// layer above the watermark and nothing that is not an entry of a published layer.
    #[test]
    fn concurrent_lookups_match_the_walk_of_their_snapshot() {
        for mask in [u64::MAX, 0b111] {
            let published = RwLock::new(Arc::new(masked_cache(mask)));
            let done = AtomicBool::new(false);
            std::thread::scope(|scope| {
                for reader in 0..16u64 {
                    let (published, done) = (&published, &done);
                    scope.spawn(move || {
                        let mut rng = SplitMix(reader);
                        while !done.load(Ordering::Relaxed) {
                            let snapshot = Arc::clone(&published.read().unwrap());
                            let mut roots: Vec<H256> = snapshot.layers.keys().copied().collect();
                            roots.push(h256(255));
                            for _ in 0..64 {
                                let root = roots[rng.below(roots.len())];
                                let key = key(rng.below(64) as u8);
                                assert_lookup_matches_walk(&snapshot, root, key.as_ref());
                            }
                        }
                    });
                }

                let mut rng = SplitMix(1000);
                let mut tip = H256::zero();
                let mut parent_of_tip = H256::zero();
                for step in 1..=3000u64 {
                    let mut next = (**published.read().unwrap()).clone();
                    let root = H256::from_low_u64_be(step + 1000);
                    // One layer in ten forks off the tip's parent.
                    let (parent, forked) = if rng.below(10) == 0 {
                        (parent_of_tip, true)
                    } else {
                        (tip, false)
                    };
                    let key_values = (0..4 + rng.below(12))
                        .map(|_| {
                            let k = rng.below(64) as u8;
                            (key(k), step.to_be_bytes().to_vec())
                        })
                        .collect();
                    next.put_batch(parent, root, step, root, key_values);
                    if !forked {
                        parent_of_tip = tip;
                        tip = root;
                    }
                    *published.write().unwrap() = Arc::new(next);

                    let current = Arc::clone(&published.read().unwrap());
                    if current.layer_count() > 8
                        && let Some(bottom) = current.bottom_layer_root(tip)
                    {
                        let mut next = (*current).clone();
                        next.commit(bottom);
                        // One commit in ten fails to reach the disk and is dropped.
                        if rng.below(10) != 0 {
                            *published.write().unwrap() = Arc::new(next);
                        }
                    }
                }
                done.store(true, Ordering::Relaxed);
            });

            let cache = published.into_inner().unwrap();
            let retired_below = cache.index.retired_below();
            let all = index_entries_of(&cache, cache.layers.values().map(|e| e.layer.as_ref()));
            let above = index_entries_of(
                &cache,
                cache
                    .layers
                    .values()
                    .map(|e| e.layer.as_ref())
                    .filter(|layer| layer.id >= retired_below),
            );
            let entries = cache.index.entries();
            assert!(entries.is_subset(&all), "an entry outlived its layer");
            assert!(above.is_subset(&entries), "a live layer lost an entry");
        }
    }
}

#[cfg(test)]
mod seeded_map_tests {
    use super::*;
    use std::hash::BuildHasher;

    /// Fails if `state` hashes a key like a fresh instance of its type does, as every
    /// instance of an unseeded hasher does.
    #[track_caller]
    fn assert_seeded<S: BuildHasher + Default>(state: &S) {
        let path = vec![0x5au8; 65];
        assert_ne!(state.hash_one(&path), S::default().hash_one(&path));
    }

    /// Contracts choose the slots and accounts a block writes, so the paths a layer and the
    /// overlay hold are theirs to pick.
    #[test]
    fn layer_and_overlay_maps_are_seeded() {
        let cache = TrieLayerCache::new_with_safe_commit(128, Arc::new(RwLock::new(H256::zero())));
        // `TrieLayer::nodes` is indexed using `FlatIndex::hasher`.
        assert_seeded(&cache.index.hasher);

        let overlay = Overlay::default();
        assert_seeded(overlay.account_trie.hasher());
        assert_seeded(overlay.storage_trie.hasher());
        assert_seeded(overlay.account_flat.hasher());
        assert_seeded(overlay.storage_flat.hasher());
    }

    #[test]
    fn stack_leaf_keys_match_apply_prefix() {
        let addr_hash = H256::from_slice(&[0xAB; 32]);
        let slot_hash = [0xCD; 32];
        assert_eq!(
            account_leaf_key(&addr_hash).as_slice(),
            Nibbles::from_bytes(addr_hash.as_bytes()).as_ref()
        );
        let expected_storage =
            apply_prefix(Some(addr_hash), Nibbles::from_bytes(&slot_hash)).into_vec();
        assert_eq!(
            prefixed_storage_leaf_key(&addr_hash, &slot_hash).as_slice(),
            expected_storage.as_slice()
        );
        // Verify apply_prefix single-alloc matches manual concat
        let manual = Nibbles::from_bytes(addr_hash.as_bytes())
            .append_new(17)
            .concat(&Nibbles::from_bytes(&slot_hash))
            .into_vec();
        assert_eq!(expected_storage, manual);
    }

    #[test]
    fn get_decoded_and_multi_get_decoded_follow_layer_overlay_db_cascade() {
        use ethrex_trie::{Node, Trie};

        struct MapDb(HashMap<Vec<u8>, Vec<u8>>);
        impl TrieDB for MapDb {
            fn get(&self, key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
                Ok(self.0.get(key.as_ref()).cloned())
            }
            fn get_decoded(&self, key: &[u8]) -> Result<Option<Node>, TrieError> {
                match self.0.get(key) {
                    Some(rlp) if !rlp.is_empty() => {
                        Node::decode(rlp).map(Some).map_err(TrieError::RLPDecode)
                    }
                    _ => Ok(None),
                }
            }
            fn put_batch(&self, _kv: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
                Ok(())
            }
        }

        let make_leaf_rlp = |val_byte: u8| {
            let mut t = Trie::new_temp();
            t.insert(vec![0x11; 32], vec![val_byte; 40])
                .expect("insert");
            t.commit_without_storing_sequential(&ethrex_crypto::NativeCrypto)
                .into_iter()
                .find(|(nib, _)| nib.as_ref().is_empty())
                .expect("root node")
                .1
        };

        let rlp_layer = make_leaf_rlp(0xAA);
        let rlp_overlay = make_leaf_rlp(0xBB);
        let rlp_disk = make_leaf_rlp(0xCC);
        let pivot = H256::from_low_u64_be(10);
        let head = H256::from_low_u64_be(11);

        let mut cache =
            TrieLayerCache::new_with_safe_commit(128, Arc::new(RwLock::new(H256::zero())));
        let mut overlay = Overlay {
            serves_root: pivot,
            ..Overlay::default()
        };
        overlay.bloom.insert(&[2u8]);
        overlay
            .account_trie
            .insert(vec![2], Some(rlp_overlay.clone()));
        overlay.bloom.insert(&[3u8]);
        overlay.account_trie.insert(vec![3], None);
        cache.set_overlay(Arc::new(overlay));
        cache.put_batch(
            pivot,
            head,
            1,
            H256::from_low_u64_be(1),
            vec![(Nibbles::from_hex(vec![1]), rlp_layer.clone())],
        );

        let mut disk = HashMap::new();
        disk.insert(vec![1], rlp_disk.clone());
        disk.insert(vec![2], rlp_disk.clone());
        disk.insert(vec![3], rlp_disk.clone());
        disk.insert(vec![4], rlp_disk.clone());

        let wrapper = TrieWrapper::new(head, Arc::new(cache), Box::new(MapDb(disk)), None);
        let expected_layer = Node::decode(&rlp_layer).expect("decode");
        let expected_overlay = Node::decode(&rlp_overlay).expect("decode");
        let expected_disk = Node::decode(&rlp_disk).expect("decode");

        assert_eq!(
            wrapper.get_decoded(&[1]).expect("k1"),
            Some(expected_layer.clone())
        );
        assert_eq!(
            wrapper.get_decoded(&[2]).expect("k2"),
            Some(expected_overlay.clone())
        );
        assert_eq!(wrapper.get_decoded(&[3]).expect("k3"), None);
        assert_eq!(
            wrapper.get_decoded(&[4]).expect("k4"),
            Some(expected_disk.clone())
        );
        assert_eq!(wrapper.get_decoded(&[5]).expect("k5"), None);

        let batch = wrapper.multi_get_decoded(&[
            Nibbles::from_hex(vec![1]),
            Nibbles::from_hex(vec![2]),
            Nibbles::from_hex(vec![3]),
            Nibbles::from_hex(vec![4]),
            Nibbles::from_hex(vec![5]),
        ]);
        let batch_nodes: Vec<Option<Node>> = batch.into_iter().map(|r| r.expect("ok")).collect();
        assert_eq!(
            batch_nodes,
            vec![
                Some(expected_layer),
                Some(expected_overlay),
                None,
                Some(expected_disk),
                None,
            ]
        );
    }

    #[test]
    fn trie_wrapper_multi_get_decoded_reports_short_backend_as_db_error() {
        struct ShortBatchDb;
        impl TrieDB for ShortBatchDb {
            fn get(&self, _key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
                Ok(None)
            }
            fn multi_get_decoded(&self, keys: &[Nibbles]) -> Vec<Result<Option<Node>, TrieError>> {
                // Deliberately omit the last result.
                (0..keys.len().saturating_sub(1))
                    .map(|_| Ok(None))
                    .collect()
            }
            fn put_batch(&self, _key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
                Ok(())
            }
        }

        let cache = TrieLayerCache::new_with_safe_commit(1, Arc::new(RwLock::new(H256::zero())));
        let wrapper = TrieWrapper::new(H256::zero(), Arc::new(cache), Box::new(ShortBatchDb), None);
        let res =
            wrapper.multi_get_decoded(&[Nibbles::from_hex(vec![1]), Nibbles::from_hex(vec![2])]);
        assert_eq!(res.len(), 2);
        assert!(
            res.iter().all(|r| matches!(r, Err(TrieError::DbError(_)))),
            "short backend response must fail with DbError instead of silent Ok(None)"
        );
    }

    #[test]
    fn versions_inline_many_u32_boundary_and_shrink_roundtrip() {
        let mut v = Versions::one(10);
        // Duplicate insert is a no-op.
        v.insert(10);
        // Out-of-order and ascending inserts up to inline capacity (6).
        v.insert(30);
        v.insert(20);
        v.insert(50);
        v.insert(40);
        v.insert(60);
        assert!(matches!(v, Versions::Inline { len: 6, .. }));
        let mut collected = Vec::new();
        v.push_all_into(&mut collected);
        assert_eq!(collected, vec![10, 20, 30, 40, 50, 60]);

        // 7th id spills to Many.
        v.insert(70);
        assert!(matches!(v, Versions::Many(_)));
        collected.clear();
        v.push_all_into(&mut collected);
        assert_eq!(collected, vec![10, 20, 30, 40, 50, 60, 70]);

        // Removing 1 id shrinks back to Inline (6 elements).
        assert!(!v.remove(30));
        assert!(matches!(v, Versions::Inline { len: 6, .. }));
        collected.clear();
        v.push_all_into(&mut collected);
        assert_eq!(collected, vec![10, 20, 40, 50, 60, 70]);

        // Inserting an id > u32::MAX spills to Many and stays Many until removed.
        let high_id = (u32::MAX as usize).saturating_add(7);
        v.insert(high_id);
        assert!(matches!(v, Versions::Many(_)));
        assert!(!v.remove(10));
        assert!(matches!(v, Versions::Many(_)));
        // Once the > u32::MAX id is removed, remaining 5 u32 ids shrink back to Inline.
        assert!(!v.remove(high_id));
        assert!(matches!(v, Versions::Inline { len: 5, .. }));
        collected.clear();
        v.push_all_into(&mut collected);
        assert_eq!(collected, vec![20, 40, 50, 60, 70]);

        // Removing all remaining ids returns true (empty).
        assert!(!v.remove(20));
        assert!(!v.remove(40));
        assert!(!v.remove(50));
        assert!(!v.remove(60));
        assert!(v.remove(70));
    }

    #[test]
    fn bottom_layer_root_detects_cycles_and_finds_oldest_ancestor() {
        let mut cache =
            TrieLayerCache::new_with_safe_commit(128, Arc::new(RwLock::new(H256::zero())));
        let disk = H256::from_low_u64_be(1);
        let a = H256::from_low_u64_be(2);
        let b = H256::from_low_u64_be(3);
        let c = H256::from_low_u64_be(4);
        assert_eq!(cache.bottom_layer_root(disk), Some(disk));
        cache.put_batch(disk, a, 1, a, vec![(Nibbles::from_hex(vec![1]), vec![1])]);
        cache.put_batch(a, b, 2, b, vec![(Nibbles::from_hex(vec![2]), vec![2])]);
        cache.put_batch(b, c, 3, c, vec![(Nibbles::from_hex(vec![3]), vec![3])]);
        assert_eq!(cache.bottom_layer_root(c), Some(a));

        // Now build a 2-layer cycle `x <-> y`.
        let mut cyclic =
            TrieLayerCache::new_with_safe_commit(128, Arc::new(RwLock::new(H256::zero())));
        let x = H256::from_low_u64_be(10);
        let y = H256::from_low_u64_be(11);
        cyclic.put_batch(y, x, 1, x, vec![(Nibbles::from_hex(vec![1]), vec![1])]);
        cyclic.put_batch(x, y, 2, y, vec![(Nibbles::from_hex(vec![2]), vec![2])]);
        assert_eq!(cyclic.bottom_layer_root(x), None);
        assert_eq!(cyclic.bottom_layer_root(y), None);
    }

    #[test]
    fn pinned_root_matches_find_across_chain_tombstones_wipes_duplicates_and_retirement() {
        struct DiskFallback(HashMap<Vec<u8>, Vec<u8>>);
        impl TrieDB for DiskFallback {
            fn get(&self, key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
                Ok(self.0.get(key.as_ref()).cloned())
            }
            fn multi_get(&self, keys: &[Nibbles]) -> Vec<Result<Option<Vec<u8>>, TrieError>> {
                keys.iter().map(|k| self.get(k.clone())).collect()
            }
            fn put_batch(&self, _key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
                Ok(())
            }
        }

        let mut cache =
            TrieLayerCache::new_with_safe_commit(128, Arc::new(RwLock::new(H256::zero())));
        let acct_a = H256::from_low_u64_be(0xAA);
        let acct_b = H256::from_low_u64_be(0xBB);
        let slot1 = [0x11u8; 32];
        let slot2 = [0x22u8; 32];
        let leaf_a1 = prefixed_storage_leaf_key(&acct_a, &slot1);
        let leaf_a2 = prefixed_storage_leaf_key(&acct_a, &slot2);
        let leaf_b1 = prefixed_storage_leaf_key(&acct_b, &slot1);
        let hot_key = Nibbles::from_hex(vec![1, 2, 3]);
        let tomb_key = Nibbles::from_hex(vec![4, 5, 6]);
        let dup_key = Nibbles::from_hex(vec![7, 8, 9]);

        // Build 9 layers so `hot_key` exceeds inline Versions (5) -> Many, while other keys
        // stay inline; layer 5 wipes acct_a and layer 7 writes a new value for acct_a/slot1.
        let mut roots = Vec::new();
        let mut parent = H256::from_low_u64_be(1);
        for step in 1u64..=9 {
            let root = H256::from_low_u64_be(step + 1);
            let mut kvs = vec![(hot_key.clone(), vec![step as u8])];
            let mut wipes = Vec::new();
            if step == 1 {
                kvs.push((Nibbles::from_hex(leaf_a1.to_vec()), vec![0xA1]));
                kvs.push((Nibbles::from_hex(leaf_a2.to_vec()), vec![0xA2]));
                kvs.push((Nibbles::from_hex(leaf_b1.to_vec()), vec![0xB1]));
                kvs.push((tomb_key.clone(), vec![0x77]));
                // Exact-key duplicates: last write (including empty tombstone) must win
                // AND never emit duplicate entries on commit.
                kvs.push((dup_key.clone(), vec![0x01]));
                kvs.push((dup_key.clone(), vec![0x02]));
            }
            if step == 4 {
                kvs.push((tomb_key.clone(), Vec::new())); // tombstone
                kvs.push((dup_key.clone(), vec![0x03]));
                kvs.push((dup_key.clone(), Vec::new())); // duplicate ending in tombstone
            }
            if step == 5 {
                wipes.push(acct_a);
            }
            if step == 7 {
                kvs.push((Nibbles::from_hex(leaf_a1.to_vec()), vec![0xF1]));
            }
            cache.put_batch_with_wipes(parent, root, step, root, kvs, wipes);
            roots.push(root);
            parent = root;
        }

        let snap = Arc::new(cache.clone());
        let tip = *roots.last().unwrap();
        let pinned_tip = snap.pin_root(tip);
        let pinned_mid = snap.pin_root(roots[3]); // layer 4, before wipe

        // Verify pinned lookups match TrieLayerCache::get on every key across tip & mid.
        for key in [
            hot_key.as_ref(),
            tomb_key.as_ref(),
            dup_key.as_ref(),
            leaf_a1.as_slice(),
            leaf_a2.as_slice(),
            leaf_b1.as_slice(),
            &[9, 9, 9][..],
        ] {
            assert_eq!(pinned_tip.get_with(key, |v| v.to_vec()), snap.get(tip, key));
            assert_eq!(
                pinned_mid.get_with(key, |v| v.to_vec()),
                snap.get(roots[3], key)
            );
        }
        assert_eq!(
            pinned_tip.get_with(tomb_key.as_ref(), |v| v.to_vec()),
            Some(Vec::new())
        );
        assert_eq!(
            pinned_tip.get_with(dup_key.as_ref(), |v| v.to_vec()),
            Some(Vec::new())
        );

        // Verify storage wipe barrier on pinned_tip AND TrieWrapper::multi_get:
        // acct_a/slot1 was rewritten after wipe -> 0xF1;
        // acct_a/slot2 was NOT rewritten after wipe -> Some([]) barrier (never leaks layer 1 or disk!);
        // acct_b/slot1 was NOT wiped -> 0xB1.
        let mut disk = HashMap::new();
        disk.insert(leaf_a2.to_vec(), vec![0xDE, 0xAD]);
        let wrapper_a = TrieWrapper::new_pinned(
            pinned_tip.clone(),
            Box::new(DiskFallback(disk)),
            Some(acct_a),
        );
        let slot1_nib = Nibbles::from_bytes(&slot1);
        let slot2_nib = Nibbles::from_bytes(&slot2);
        assert_eq!(wrapper_a.get(slot1_nib.clone()).unwrap(), Some(vec![0xF1]));
        assert_eq!(wrapper_a.get(slot2_nib.clone()).unwrap(), Some(Vec::new()));
        let multi = wrapper_a.multi_get(&[slot1_nib, slot2_nib]);
        assert_eq!(multi[0].as_ref().unwrap(), &Some(vec![0xF1]));
        assert_eq!(multi[1].as_ref().unwrap(), &Some(Vec::new()));
        assert_eq!(
            pinned_tip.get_storage_slot_with(acct_b, &leaf_b1, |v| v.to_vec()),
            Some(vec![0xB1])
        );

        // Now commit layers 1..=6 on a cloned cache (retiring them from shared FlatIndex)
        // and verify `pinned_tip` & `pinned_mid` still return the exact same values!
        let mut writer = (*snap).clone();
        let committed = writer.commit(roots[5]).expect("commit 1..=6");
        assert_eq!(committed.len(), 6);
        // Layer 1's committed nodes must have deduplicated `dup_key` to a single entry (0x02).
        let dup_entries_l1: Vec<&Vec<u8>> = committed[0]
            .nodes
            .iter()
            .filter(|(k, _)| k.as_slice() == dup_key.as_ref())
            .map(|(_, v)| v)
            .collect();
        assert_eq!(dup_entries_l1, vec![&vec![0x02]]);
        // Layer 4's committed nodes must have deduplicated `dup_key` to a single tombstone entry.
        let dup_entries_l4: Vec<&Vec<u8>> = committed[3]
            .nodes
            .iter()
            .filter(|(k, _)| k.as_slice() == dup_key.as_ref())
            .map(|(_, v)| v)
            .collect();
        assert_eq!(dup_entries_l4, vec![&Vec::<u8>::new()]);

        // Pinned snapshots taken before commit must remain exact after FlatIndex retirement.
        assert_eq!(
            pinned_tip.get_with(hot_key.as_ref(), |v| v.to_vec()),
            Some(vec![9])
        );
        assert_eq!(
            pinned_mid.get_with(hot_key.as_ref(), |v| v.to_vec()),
            Some(vec![4])
        );
        assert_eq!(
            pinned_mid.get_with(leaf_a2.as_slice(), |v| v.to_vec()),
            Some(vec![0xA2])
        );
        assert_eq!(
            pinned_tip.get_storage_slot_with(acct_a, &leaf_a2, |v| v.to_vec()),
            Some(Vec::new())
        );
        assert_eq!(
            pinned_tip.get_storage_slot_with(acct_b, &leaf_b1, |v| v.to_vec()),
            Some(vec![0xB1])
        );

        // Also verify an overlay pivot with `chain == None` serves overlay values and tombstones
        // through `PinnedTrieRoot` and `TrieWrapper`.
        let pivot = H256::from_low_u64_be(999);
        let mut ov_cache =
            TrieLayerCache::new_with_safe_commit(128, Arc::new(RwLock::new(H256::zero())));
        let mut ov = Overlay {
            serves_root: pivot,
            ..Overlay::default()
        };
        ov.bloom.insert(&[1u8]);
        ov.account_trie.insert(vec![1], Some(vec![0xC1]));
        ov.bloom.insert(&[2u8]);
        ov.account_trie.insert(vec![2], None);
        ov_cache.set_overlay(Arc::new(ov));
        let ov_arc = Arc::new(ov_cache);
        let ov_pin = ov_pin_check(&ov_arc, pivot);
        let mut ov_disk = HashMap::new();
        ov_disk.insert(vec![2], vec![0x99]); // masked by overlay tombstone
        ov_disk.insert(vec![3], vec![0x88]); // falls through to disk
        let ov_wrapper = TrieWrapper::new_pinned(ov_pin, Box::new(DiskFallback(ov_disk)), None);
        assert_eq!(
            ov_wrapper.get(Nibbles::from_hex(vec![1])).unwrap(),
            Some(vec![0xC1])
        );
        assert_eq!(ov_wrapper.get(Nibbles::from_hex(vec![2])).unwrap(), None);
        assert_eq!(
            ov_wrapper.get(Nibbles::from_hex(vec![3])).unwrap(),
            Some(vec![0x88])
        );
        let ov_multi = ov_wrapper.multi_get(&[
            Nibbles::from_hex(vec![1]),
            Nibbles::from_hex(vec![2]),
            Nibbles::from_hex(vec![3]),
        ]);
        assert_eq!(ov_multi[0].as_ref().unwrap(), &Some(vec![0xC1]));
        assert_eq!(ov_multi[1].as_ref().unwrap(), &None);
        assert_eq!(ov_multi[2].as_ref().unwrap(), &Some(vec![0x88]));
    }

    fn ov_pin_check(cache: &Arc<TrieLayerCache>, pivot: H256) -> PinnedTrieRoot {
        let pin = cache.pin_root(pivot);
        assert!(pin.chain.is_none());
        assert!(pin.overlay_serves());
        pin
    }

    #[test]
    fn put_trie_updates_with_wipes_matches_put_batch_with_wipes() {
        use std::collections::{BTreeMap, BTreeSet};

        let make_key = |b: u8| Nibbles::from_bytes(&[b; 32]);
        let acct_a = H256::from_low_u64_be(0xA1);
        let acct_b = H256::from_low_u64_be(0xB2);
        let acct_empty = H256::from_low_u64_be(0xC3);
        let wiped_acct = H256::from_low_u64_be(0xD4);
        let parent = H256::from_low_u64_be(1);
        let child = H256::from_low_u64_be(2);
        let block_hash = H256::from_low_u64_be(3);

        // Long path (> 132 bytes when prefixed with 66-byte storage head) to exercise scratch growth.
        let long_path = Nibbles::from_hex(vec![7u8; 90]);
        let dup_path = Nibbles::from_hex(vec![1u8, 2, 3, 4]);
        let acct_override_key = {
            let mut buf = super::account_leaf_key(&acct_a).to_vec();
            buf.push(17);
            buf.extend_from_slice(&[5u8, 6]);
            Nibbles::from_hex(buf)
        };

        let storage_updates = vec![
            (acct_empty, Vec::new()),
            (
                acct_a,
                vec![
                    (dup_path.clone(), vec![0x01]),
                    (dup_path, vec![0x02]), // duplicate within same contract: last-write-wins
                    (Nibbles::from_hex(vec![5u8, 6]), vec![0x10]), // overridden by account_updates
                    (long_path, vec![0xEE; 16]),
                ],
            ),
            (
                acct_b,
                vec![
                    (Nibbles::from_hex(vec![9u8]), Vec::new()), // empty tombstone
                    (Nibbles::from_hex(vec![8u8, 7]), vec![0x77]),
                ],
            ),
        ];
        let account_updates = vec![
            (make_key(10), vec![0xAA]),
            (make_key(10), vec![0xBB]), // duplicate account key: last-write-wins
            (make_key(11), Vec::new()), // account tombstone
            (acct_override_key.clone(), vec![0x20]), // account update applied after storage updates
        ];
        let wipes = vec![wiped_acct];

        // Build legacy flattened batch via the original storage-then-account ordering.
        let mut legacy_batch = Vec::new();
        for (account_hash, nodes) in &storage_updates {
            let head = super::account_leaf_key(account_hash);
            for (path, node) in nodes {
                let mut buf = Vec::with_capacity(66 + path.len());
                buf.extend_from_slice(&head);
                buf.push(17);
                buf.extend_from_slice(path.as_ref());
                legacy_batch.push((Nibbles::from_hex(buf), node.clone()));
            }
        }
        legacy_batch.extend(account_updates.clone());

        let mut cache_legacy =
            TrieLayerCache::new_with_safe_commit(128, Arc::new(RwLock::new(H256::zero())));
        cache_legacy.put_batch_with_wipes(
            parent,
            child,
            1,
            block_hash,
            legacy_batch.clone(),
            wipes.clone(),
        );

        let mut cache_direct =
            TrieLayerCache::new_with_safe_commit(128, Arc::new(RwLock::new(H256::zero())));
        cache_direct.put_trie_updates_with_wipes(
            parent,
            child,
            1,
            block_hash,
            account_updates,
            storage_updates,
            wipes,
        );

        let layer_legacy = &cache_legacy.layers.get(&child).expect("legacy layer").layer;
        let layer_direct = &cache_direct.layers.get(&child).expect("direct layer").layer;

        let legacy_keys: BTreeSet<Vec<u8>> =
            layer_legacy.nodes.keys().map(|k| k.to_vec()).collect();
        let direct_keys: BTreeSet<Vec<u8>> =
            layer_direct.nodes.keys().map(|k| k.to_vec()).collect();
        assert_eq!(direct_keys, legacy_keys);

        for k in &legacy_keys {
            assert_eq!(
                cache_direct.get(child, k.as_slice()),
                cache_legacy.get(child, k.as_slice())
            );
            let direct_raw = cache_direct.index.hasher.hash_one(k.as_slice());
            let legacy_raw = cache_legacy.index.hasher.hash_one(k.as_slice());
            assert_eq!(
                layer_direct.nodes.get_with_hash(direct_raw, k.as_slice()),
                layer_legacy.nodes.get_with_hash(legacy_raw, k.as_slice()),
            );
        }
        assert_eq!(
            cache_direct.get(child, make_key(10).as_ref()),
            Some(vec![0xBB])
        );
        assert_eq!(
            cache_direct.get(child, make_key(11).as_ref()),
            Some(Vec::new())
        );
        assert_eq!(
            cache_direct.get(child, acct_override_key.as_ref()),
            Some(vec![0x20])
        );
        assert_eq!(layer_direct.wiped_storages, layer_legacy.wiped_storages);

        let direct_map: BTreeMap<Vec<u8>, Vec<u8>> =
            layer_direct.nodes.clone().into_vec().into_iter().collect();
        let legacy_map: BTreeMap<Vec<u8>, Vec<u8>> =
            layer_legacy.nodes.clone().into_vec().into_iter().collect();
        assert_eq!(direct_map, legacy_map);

        // Verify empty-storage-slice no-op guard when parent == state_root and wipes is empty.
        let mut cache_noop =
            TrieLayerCache::new_with_safe_commit(128, Arc::new(RwLock::new(H256::zero())));
        cache_noop.put_trie_updates_with_wipes(
            parent,
            parent,
            2,
            H256::from_low_u64_be(4),
            Vec::new(),
            vec![(acct_empty, Vec::new())],
            Vec::new(),
        );
        assert!(
            !cache_noop.layers.contains_key(&parent),
            "empty storage slices with parent == state_root must not insert an empty layer"
        );
    }

    #[test]
    fn arena_layer_nodes_torture_dedup_tombstones_and_chain_parity() {
        let hasher = SeededState::default();
        let make_nibbles = |bytes: &[u8]| Nibbles::from_raw(bytes, false);

        // 1. Empty inputs produce an empty arena and empty hashes.
        let (empty_nodes, empty_hashes) =
            LayerNodes::from_trie_updates(Vec::new(), Vec::new(), &hasher);
        assert!(empty_hashes.is_empty());
        assert_eq!(empty_nodes.keys().count(), 0);
        assert!(empty_nodes.into_vec().is_empty());

        // 2. Duplicate storage keys, empty storage lists, tombstones (empty Vec<u8>),
        //    overwrite tombstone -> value and value -> tombstone, and storage-then-account
        //    last-write-wins deduplication verified against a reference BTreeMap.
        let acct1 = H256::from_low_u64_be(0x1111);
        let acct2 = H256::from_low_u64_be(0x2222);
        let acct_empty = H256::from_low_u64_be(0x3333);

        let storage_updates: StorageTrieUpdates = vec![
            (acct_empty, Vec::new()),
            (
                acct1,
                vec![
                    (make_nibbles(&[1, 2]), vec![0xAA]),
                    (make_nibbles(&[1, 2]), Vec::new()), // overwrite with tombstone
                    (make_nibbles(&[3, 4]), Vec::new()), // tombstone first
                    (make_nibbles(&[3, 4]), vec![0xBB, 0xCC]), // resurrect with value
                    (make_nibbles(&[5]), vec![0x01]),
                    (make_nibbles(&[5]), vec![0x02]),
                ],
            ),
            (
                acct2,
                (0u8..32)
                    .map(|i| {
                        (
                            make_nibbles(&[i & 0x0F, (i >> 4) & 0x0F]),
                            vec![i, i ^ 0xFF],
                        )
                    })
                    .collect(),
            ),
        ];

        // Also craft an account key that collides verbatim with the already-nibble-encoded
        // composite storage key `(account_leaf_key(acct1) || [17] || make_nibbles(&[5]))` to
        // test strict storage-then-account precedence (`account_updates` wins over `storage_updates`).
        let mut colliding_storage_key = Vec::with_capacity(68);
        colliding_storage_key.extend_from_slice(&account_leaf_key(&acct1));
        colliding_storage_key.push(17);
        colliding_storage_key.extend_from_slice(make_nibbles(&[5]).as_ref());

        let account_updates: TrieNodeUpdates = vec![
            (make_nibbles(&[0x0A, 0x0B]), vec![0x10]),
            (make_nibbles(&[0x0A, 0x0B]), vec![0x20, 0x21]),
            (make_nibbles(&[0x0C]), vec![0x30]),
            (make_nibbles(&[0x0C]), Vec::new()), // tombstone
            (Nibbles::from_slice(&colliding_storage_key), vec![0x99]),
        ];

        // Build reference map with identical storage-then-account last-write-wins order.
        let mut expected_map: std::collections::BTreeMap<Vec<u8>, Vec<u8>> =
            std::collections::BTreeMap::new();
        for (acct, nodes) in &storage_updates {
            if nodes.is_empty() {
                continue;
            }
            let head = account_leaf_key(acct);
            for (path, val) in nodes {
                let mut key = Vec::with_capacity(66 + path.len());
                key.extend_from_slice(&head);
                key.push(17);
                key.extend_from_slice(path.as_ref());
                expected_map.insert(key, val.clone());
            }
        }
        assert_eq!(
            expected_map.get(&colliding_storage_key),
            Some(&vec![0x02]),
            "fixture must actually collide with the storage composite key"
        );
        for (path, val) in &account_updates {
            expected_map.insert(path.as_ref().to_vec(), val.clone());
        }

        let (arena_nodes, hashes) =
            LayerNodes::from_trie_updates(account_updates, storage_updates, &hasher);
        assert_eq!(hashes.len(), expected_map.len());
        assert_eq!(arena_nodes.keys().count(), expected_map.len());
        assert_eq!(
            arena_nodes.get_with_hash(
                hasher.hash_one(colliding_storage_key.as_slice()),
                &colliding_storage_key,
            ),
            Some(&vec![0x99]),
            "account_updates must override colliding storage_updates"
        );
        for (key, &raw_hash) in arena_nodes.keys().zip(&hashes) {
            assert_eq!(raw_hash, hasher.hash_one(key));
        }

        for (k, expected_val) in &expected_map {
            let h = hasher.hash_one(k.as_slice());
            assert_eq!(
                arena_nodes.get_with_hash(h, k.as_slice()),
                Some(expected_val)
            );
        }
        // Missing key probe must return None.
        let missing = vec![0x0F, 0x0E, 0x0D, 0x0C, 0x0B];
        assert_eq!(
            arena_nodes.get_with_hash(hasher.hash_one(missing.as_slice()), &missing),
            None
        );

        let materialized: std::collections::BTreeMap<Vec<u8>, Vec<u8>> =
            arena_nodes.clone().into_vec().into_iter().collect();
        assert_eq!(materialized, expected_map);

        // 3. `ResolvedChain::prepend` must match `ResolvedChain::new` across monotonic,
        //    wiped-storage, and non-monotonic layer chains.
        let make_layer = |id: usize, parent: H256, wiped: Vec<H256>| -> Arc<TrieLayer> {
            Arc::new(TrieLayer {
                nodes: arena_nodes.clone(),
                parent,
                id,
                block_number: id as u64,
                block_hash: H256::from_low_u64_be(id as u64),
                wiped_storages: wiped,
            })
        };
        let l1 = make_layer(1, H256::zero(), Vec::new());
        let l2 = make_layer(2, H256::from_low_u64_be(1), vec![acct1]);
        let l3 = make_layer(5, H256::from_low_u64_be(2), vec![acct2]);
        let l4_non_mono = make_layer(3, H256::from_low_u64_be(5), Vec::new());

        let c1 = ResolvedChain::new(vec![Arc::clone(&l1)], false);
        let c2_prep = ResolvedChain::prepend(Arc::clone(&l2), &c1);
        let c2_new = ResolvedChain::new(vec![Arc::clone(&l2), Arc::clone(&l1)], false);
        assert_eq!(c2_prep.monotonic, c2_new.monotonic);
        assert_eq!(c2_prep.min_id, c2_new.min_id);
        assert_eq!(c2_prep.positions, c2_new.positions);
        assert_eq!(c2_prep.wiped_accounts, c2_new.wiped_accounts);

        let c3_prep = ResolvedChain::prepend(Arc::clone(&l3), &c2_prep);
        let c3_new = ResolvedChain::new(
            vec![Arc::clone(&l3), Arc::clone(&l2), Arc::clone(&l1)],
            false,
        );
        assert_eq!(c3_prep.monotonic, c3_new.monotonic);
        assert_eq!(c3_prep.min_id, c3_new.min_id);
        assert_eq!(c3_prep.positions, c3_new.positions);
        assert_eq!(c3_prep.wiped_accounts, c3_new.wiped_accounts);

        let c4_prep = ResolvedChain::prepend(Arc::clone(&l4_non_mono), &c3_prep);
        let c4_new = ResolvedChain::new(
            vec![
                Arc::clone(&l4_non_mono),
                Arc::clone(&l3),
                Arc::clone(&l2),
                Arc::clone(&l1),
            ],
            false,
        );
        assert!(!c4_prep.monotonic);
        assert_eq!(c4_prep.monotonic, c4_new.monotonic);
        assert_eq!(c4_prep.min_id, c4_new.min_id);
        assert_eq!(c4_prep.positions, c4_new.positions);
        assert_eq!(c4_prep.wiped_accounts, c4_new.wiped_accounts);
    }
}
