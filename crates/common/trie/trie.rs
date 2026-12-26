#![cfg_attr(not(feature = "std"), no_std)]
// Tests may panic: the crate's panic lints (see Cargo.toml) apply to the code they test.
#![cfg_attr(
    test,
    allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used,
    )
)]
// In no_std builds the per-node hash cache (`OnceLock`) is a non-atomic, `!Sync`
// cell (see `node::OnceLock`), which makes `Node` `!Sync` and trips
// `arc_with_non_send_sync` on the `Arc<Node>` in `NodeRef`. The `Arc` is
// deliberate: the type is shared with the std build, where `Node` is `Send + Sync`
// and nodes are handed across rayon workers during parallel merkleization. The
// single-threaded no_std consumer (the zkVM guest) never shares across threads, so
// the atomic refcount is harmless here and keeps a single unified node type across
// both builds.
#![cfg_attr(not(feature = "std"), allow(clippy::arc_with_non_send_sync))]
// Every `unsafe` block in this crate states the invariant it relies on and is
// exercised under Miri (see `.github/workflows/pr-main_miri.yaml`).
#![deny(clippy::undocumented_unsafe_blocks)]

#[macro_use]
extern crate alloc;

pub mod db;
pub mod error;
// Witness recording (Arc<Mutex>) is host-only; the guest verifies against a witness.
#[cfg(feature = "std")]
pub mod logger;
mod nibbles;
pub mod node;
mod node_hash;
mod ordered;
pub mod rkyv_utils;
mod rlp;
#[cfg(test)]
mod test_utils;
// Parallel merkleization (std threads + crossbeam) is host-only.
#[cfg(feature = "std")]
pub mod threadpool;
mod trie_iter;
#[cfg(feature = "std")]
pub mod trie_sorted;
mod verify_range;

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
#[cfg(not(feature = "std"))]
use alloc::{boxed::Box, vec::Vec};
use ethereum_types::H256;
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_rlp::constants::RLP_NULL;
use ethrex_rlp::encode::RLPEncode;
use ethrex_rlp::error::RLPDecodeError;

#[cfg(feature = "std")]
use rustc_hash::FxHashSet;
// `FxHashMap` is part of the public API (`get_embedded_root_committed`). Its concrete
// type is build-dependent, so callers that build this crate `no_std` (e.g. the guest
// via `ethrex-common`) must name it through this re-export to stay type-compatible.
#[cfg(feature = "std")]
pub use rustc_hash::FxHashMap;
// rustc-hash's map/set aliases require std; use hashbrown with the Fx hasher otherwise.
#[cfg(not(feature = "std"))]
pub type FxHashMap<K, V> = hashbrown::HashMap<K, V, rustc_hash::FxBuildHasher>;
#[cfg(not(feature = "std"))]
type FxHashSet<K> = hashbrown::HashSet<K, rustc_hash::FxBuildHasher>;

pub use self::db::{InMemoryTrieDB, TrieDB};
#[cfg(feature = "std")]
pub use self::logger::{TrieLogger, TrieWitness};
pub use self::nibbles::Nibbles;
pub use self::ordered::OrderedTrie;
#[cfg(feature = "std")]
pub use self::threadpool::ThreadPool;
pub use self::verify_range::{verify_complete_range, verify_range, verify_range_with_nodes};
pub use self::{
    node::{Node, NodeRef, OnceLock},
    node_hash::NodeHash,
};

pub use self::error::{ExtensionNodeErrorData, InconsistentTreeError, TrieError};
use self::node::{BranchNode, ExtensionNode, LeafNode};
pub use self::trie_iter::TrieIterator;

use ethrex_rlp::decode::RLPDecode;

/// Hash of an empty trie: `keccak256(RLP_NULL)`, a well-known Ethereum constant.
/// Hardcoded so it needs no lazy initialization, works in `const` contexts, and
/// pulls no lazy-cell dependency into `no_std` builds. The
/// `empty_trie_hash_matches_keccak` test pins it to the computed value.
pub const EMPTY_TRIE_HASH: H256 = H256([
    0x56, 0xe8, 0x1f, 0x17, 0x1b, 0xcc, 0x55, 0xa6, 0xff, 0x83, 0x45, 0xe6, 0x92, 0xc0, 0xf8, 0x6e,
    0x5b, 0x48, 0xe0, 0x1b, 0x99, 0x6c, 0xad, 0xc0, 0x01, 0x62, 0x2f, 0xb5, 0xe3, 0x63, 0xb4, 0x21,
]);

/// RLP-encoded trie path
pub type PathRLP = Vec<u8>;
/// RLP-encoded trie value
pub type ValueRLP = Vec<u8>;
/// RLP-encoded trie node
pub type NodeRLP = Vec<u8>;
/// Represents a node in the Merkle Patricia Trie.
pub type TrieNode = (Nibbles, NodeRLP);

/// Owned pure-memory structures extracted from a [`Trie`] for bounded deferred deallocation.
///
/// Holds no [`TrieDB`] handle, so on `std` builds (where [`NodeRef`] is `Send`) callers can
/// safely offload its drop to a background thread without keeping database snapshots alive.
#[must_use]
pub struct DeferredTrieNodes {
    root: NodeRef,
    pending_removal: FxHashSet<Nibbles>,
    /// High-water mark of `pending_removal.capacity()` recorded before deletions so hashbrown
    /// tombstones cannot understate the allocated bucket table.
    pending_removal_peak_cap: usize,
    dirty: FxHashSet<Nibbles>,
}

impl DeferredTrieNodes {
    /// Returns whether the detached trie root holds an in-memory or hashed node reference.
    #[inline]
    pub fn has_root(&self) -> bool {
        self.root.is_valid()
    }

    /// Estimates the heap bytes retained by `self` (path sets, all [`Nibbles`] buffers, and
    /// in-memory [`NodeRef::Node`] subtrees, with allocator size-class + metadata headroom),
    /// excluding `size_of::<Self>()` (which the caller accounts for once when boxing). Stops
    /// early and returns `None` as soon as the running total exceeds `budget`.
    #[allow(clippy::arithmetic_side_effects)]
    pub fn estimated_bytes_bounded(&self, budget: usize) -> Option<usize> {
        #[inline]
        fn alloc_bound(bytes: usize) -> usize {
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
        #[inline]
        fn hash_set_table_bytes<T>(cap: usize) -> usize {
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
            alloc_bound(
                buckets
                    .saturating_mul(core::mem::size_of::<T>().saturating_add(1))
                    .saturating_add(16)
                    .saturating_add(core::mem::align_of::<T>()),
            )
        }

        let pending_cap = self
            .pending_removal_peak_cap
            .max(self.pending_removal.capacity());
        let root_min = self.root.root_self_in_memory_bytes()?;
        let mut total = hash_set_table_bytes::<Nibbles>(pending_cap)
            .checked_add(hash_set_table_bytes::<Nibbles>(self.dirty.capacity()))?;
        if total.checked_add(root_min).is_none_or(|n| n > budget) {
            return None;
        }
        let path_budget = budget - root_min;
        for nib in &self.pending_removal {
            total = total.checked_add(nib.heap_bytes())?;
            if total > path_budget {
                return None;
            }
        }
        for nib in &self.dirty {
            total = total.checked_add(nib.heap_bytes())?;
            if total > path_budget {
                return None;
            }
        }
        let root_bytes = self
            .root
            .estimated_in_memory_bytes_bounded(budget - total)?;
        total.checked_add(root_bytes)
    }
}

/// Ethereum-compatible Merkle Patricia Trie
pub struct Trie {
    db: Box<dyn TrieDB>,
    pub root: NodeRef,
    pending_removal: FxHashSet<Nibbles>,
    pending_removal_peak_cap: usize,
    dirty: FxHashSet<Nibbles>,
}

// `Default` builds an in-memory (InMemoryTrieDB) trie.
impl Default for Trie {
    fn default() -> Self {
        Self::new_temp()
    }
}

/// Nodes embedded by [`Trie::get_embedded_root_committed_cached`], by hash and
/// the number of key nibbles left below them, with the visits each one took.
#[derive(Default)]
pub struct EmbeddedNodeCache(FxHashMap<(H256, usize), (NodeRef, usize)>);

impl Trie {
    /// Estimates the heap bytes retained by this [`Trie`] (struct size, `dirty` and
    /// `pending_removal` hash sets with their [`Nibbles`] buffers, in-memory [`NodeRef::Node`]
    /// subtrees, and conservative backing `TrieDB` allocation overhead), stopping early and
    /// returning `None` if the running total exceeds `budget`.
    #[allow(clippy::arithmetic_side_effects)]
    pub fn estimated_bytes_bounded(&self, budget: usize) -> Option<usize> {
        #[inline]
        fn alloc_bound(bytes: usize) -> usize {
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
        #[inline]
        fn hash_set_table_bytes<T>(cap: usize) -> usize {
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
            alloc_bound(
                buckets
                    .saturating_mul(core::mem::size_of::<T>().saturating_add(1))
                    .saturating_add(16)
                    .saturating_add(core::mem::align_of::<T>()),
            )
        }

        let pending_cap = self
            .pending_removal_peak_cap
            .max(self.pending_removal.capacity());
        // Include struct size + conservative per-trie boxed `InMemoryTrieDB` overhead.
        let base_overhead = core::mem::size_of::<Self>().saturating_add(256);
        let root_min = self.root.root_self_in_memory_bytes()?;
        let mut total = base_overhead
            .checked_add(hash_set_table_bytes::<Nibbles>(pending_cap))?
            .checked_add(hash_set_table_bytes::<Nibbles>(self.dirty.capacity()))?;
        if total.checked_add(root_min).is_none_or(|n| n > budget) {
            return None;
        }
        let path_budget = budget - root_min;
        for nib in &self.pending_removal {
            total = total.checked_add(nib.heap_bytes())?;
            if total > path_budget {
                return None;
            }
        }
        for nib in &self.dirty {
            total = total.checked_add(nib.heap_bytes())?;
            if total > path_budget {
                return None;
            }
        }
        let root_bytes = self
            .root
            .estimated_in_memory_bytes_bounded(budget - total)?;
        total.checked_add(root_bytes)
    }

    /// Validates an already-constructed embedded [`Node`] tree against canonical secured-MPT
    /// structural invariants (exact `key_nibbles` depth at every leaf, valid nibble domains `< 16`,
    /// mandatory leaf terminator `16` on `LeafNode` and absence on `ExtensionNode`, branch empty
    /// value and `>= 2` valid children, extension non-empty prefix with branch child, and valid
    /// inline children) strictly read-only while enforcing a bounded byte budget BEFORE any
    /// copy-on-write traversal. Returns `Ok(Some(bytes))` if valid and within `max_bytes`,
    /// `Ok(None)` if valid so far but exceeding `max_bytes`, or `Err(TrieError)` if malformed.
    #[allow(clippy::arithmetic_side_effects)]
    pub fn validate_embedded_secured_node(
        root: &Node,
        key_nibbles: usize,
        max_bytes: usize,
    ) -> Result<Option<usize>, TrieError> {
        fn check_leaf_nibbles(leaf: &LeafNode, remaining: usize) -> Result<(), TrieError> {
            let slice = leaf.partial.as_ref();
            let Some((&_term, key_part)) = slice.split_last() else {
                return Err(TrieError::MalformedNode("leaf path missing terminator"));
            };
            if !leaf.partial.is_leaf() {
                return Err(TrieError::MalformedNode("leaf path missing terminator"));
            }
            if key_part.iter().any(|&n| n >= 16) {
                return Err(TrieError::MalformedNode("leaf nibble out of range"));
            }
            if key_part.len() != remaining {
                return Err(TrieError::KeyLengthMismatch);
            }
            Ok(())
        }

        fn check_inline_length(node_ref: &NodeRef) -> Result<(), TrieError> {
            if let NodeRef::Hash(NodeHash::Inline((slice, len))) = node_ref
                && usize::from(*len) > slice.len()
            {
                return Err(TrieError::MalformedNode(
                    "inline node hash length exceeds 31 bytes",
                ));
            }
            Ok(())
        }

        fn check_branch(branch: &BranchNode, remaining: usize) -> Result<(), TrieError> {
            if remaining == 0 {
                return Err(TrieError::KeyLengthMismatch);
            }
            if !branch.value.is_empty() {
                return Err(TrieError::MalformedNode("branch holds a value"));
            }
            for choice in &branch.choices {
                check_inline_length(choice)?;
            }
            if branch.choices.iter().filter(|c| c.is_valid()).count() < 2 {
                return Err(TrieError::MalformedNode(
                    "branch has fewer than two children",
                ));
            }
            Ok(())
        }

        fn check_extension(ext: &ExtensionNode, remaining: usize) -> Result<usize, TrieError> {
            let slice = ext.prefix.as_ref();
            if slice.is_empty() {
                return Err(TrieError::MalformedNode("extension has an empty path"));
            }
            if ext.prefix.is_leaf() || slice.iter().any(|&n| n >= 16) {
                return Err(TrieError::MalformedNode(
                    "extension path contains leaf terminator or invalid nibble",
                ));
            }
            if slice.len() >= remaining {
                return Err(TrieError::KeyLengthMismatch);
            }
            check_inline_length(&ext.child)?;
            if !ext.child.is_valid() {
                return Err(TrieError::MalformedNode("extension has no child"));
            }
            Ok(remaining - slice.len())
        }

        #[cold]
        fn check_inline(encoded: &NodeHash, remaining: usize) -> Result<bool, TrieError> {
            let Some(raw) = encoded.inline_bytes_checked() else {
                return Err(TrieError::MalformedNode("invalid inline node hash length"));
            };
            let decoded = Node::decode(raw)?;
            let reencoded = decoded.encode_to_vec();
            if reencoded.len() >= 32 || reencoded.as_slice() != raw {
                return Err(TrieError::MalformedNode(
                    "non-canonical inline node encoding",
                ));
            }
            match decoded {
                Node::Leaf(leaf) => {
                    check_leaf_nibbles(&leaf, remaining)?;
                    Ok(false)
                }
                Node::Extension(ext) => {
                    let next_rem = check_extension(&ext, remaining)?;
                    if let NodeRef::Hash(child @ NodeHash::Inline(_)) = ext.child {
                        if !check_inline(&child, next_rem)? {
                            return Err(TrieError::MalformedNode(
                                "extension child is not a branch",
                            ));
                        }
                    } else if matches!(ext.child, NodeRef::Hash(NodeHash::Hashed(_))) {
                        return Err(TrieError::MalformedNode(
                            "inline extension references non-inline child",
                        ));
                    }
                    Ok(false)
                }
                Node::Branch(branch) => {
                    check_branch(&branch, remaining)?;
                    for choice in &branch.choices {
                        if let NodeRef::Hash(child @ NodeHash::Inline(_)) = *choice
                            && child.is_valid()
                        {
                            check_inline(&child, remaining - 1)?;
                        }
                    }
                    Ok(true)
                }
            }
        }

        let mut total_bytes = 0usize;
        let mut stack: Vec<(&Node, usize, bool)> = vec![(root, key_nibbles, false)];
        while let Some((node, remaining, must_be_branch)) = stack.pop() {
            if must_be_branch && !matches!(node, Node::Branch(_)) {
                return Err(TrieError::MalformedNode("extension child is not a branch"));
            }
            let Some(node_bytes) = NodeRef::single_node_in_memory_bytes(node) else {
                return Ok(None);
            };
            total_bytes = match total_bytes.checked_add(node_bytes) {
                Some(n) if n <= max_bytes => n,
                _ => return Ok(None),
            };
            match node {
                Node::Leaf(leaf) => {
                    check_leaf_nibbles(leaf, remaining)?;
                }
                Node::Extension(ext) => {
                    let next_rem = check_extension(ext, remaining)?;
                    match &ext.child {
                        NodeRef::Node(child, _) => {
                            stack.push((child.as_ref(), next_rem, true));
                        }
                        NodeRef::Hash(child @ NodeHash::Inline(_)) => {
                            if !check_inline(child, next_rem)? {
                                return Err(TrieError::MalformedNode(
                                    "extension child is not a branch",
                                ));
                            }
                        }
                        NodeRef::Hash(NodeHash::Hashed(_)) => {}
                    }
                }
                Node::Branch(branch) => {
                    check_branch(branch, remaining)?;
                    for choice in &branch.choices {
                        match choice {
                            NodeRef::Node(child, _) => {
                                stack.push((child.as_ref(), remaining - 1, false));
                            }
                            NodeRef::Hash(child @ NodeHash::Inline(_)) if child.is_valid() => {
                                check_inline(child, remaining - 1)?;
                            }
                            NodeRef::Hash(_) => {}
                        }
                    }
                }
            }
        }
        Ok(Some(total_bytes))
    }

    /// Creates a new Trie from a clean DB
    pub fn new(db: Box<dyn TrieDB>) -> Self {
        Self {
            db,
            root: NodeRef::default(),
            pending_removal: Default::default(),
            pending_removal_peak_cap: 0,
            dirty: Default::default(),
        }
    }

    /// Creates a trie from an already-initialized DB and sets root as the root node of the trie
    pub fn open(db: Box<dyn TrieDB>, root: H256) -> Self {
        Self {
            db,
            root: if root != EMPTY_TRIE_HASH {
                NodeHash::from(root).into()
            } else {
                Default::default()
            },
            pending_removal: Default::default(),
            pending_removal_peak_cap: 0,
            dirty: Default::default(),
        }
    }

    /// Return a reference to the internal database.
    ///
    /// Warning: All changes made to the db will bypass the trie and may cause the trie to suddenly
    ///   become inconsistent.
    pub fn db(&self) -> &dyn TrieDB {
        self.db.as_ref()
    }

    /// The database the trie reads its nodes from, giving up the trie and anything it holds in
    /// memory.
    pub fn into_db(self) -> Box<dyn TrieDB> {
        self.db
    }

    /// Drops the backing [`TrieDB`] synchronously on the caller's thread and returns only the
    /// owned in-memory trie structures (`root`, `pending_removal`, `dirty`) for bounded deferred
    /// deallocation.
    ///
    /// Guarantees that any storage snapshot or DB view held inside `self.db` is released before
    /// the returned values can be handed to a background drop queue.
    pub fn into_nodes_for_drop(self) -> DeferredTrieNodes {
        let Self {
            db,
            root,
            pending_removal,
            pending_removal_peak_cap,
            dirty,
        } = self;
        drop(db);
        DeferredTrieNodes {
            pending_removal_peak_cap: pending_removal_peak_cap.max(pending_removal.capacity()),
            root,
            pending_removal,
            dirty,
        }
    }

    /// Retrieve an RLP-encoded value from the trie given its RLP-encoded path.
    #[allow(clippy::indexing_slicing)]
    pub fn get(&self, pathrlp: &[u8]) -> Result<Option<ValueRLP>, TrieError> {
        if self.db.supports_flatkeyvalue() {
            let path = Nibbles::from_bytes(pathrlp);
            if !self.dirty.contains(&path) && self.db().flatkeyvalue_computed(path.clone()) {
                let Some(value_rlp) = self.db.get(path)? else {
                    return Ok(None);
                };
                if value_rlp.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(value_rlp));
            }
            let slice = path.as_ref();
            return Ok(match self.root {
                NodeRef::Node(ref node, _) => node.get_slice(self.db.as_ref(), slice, 0)?,
                NodeRef::Hash(hash) if hash.is_valid() => self
                    .db
                    .get_decoded(&[])?
                    .ok_or_else(|| {
                        TrieError::InconsistentTree(Box::new(InconsistentTreeError::RootNotFound(
                            hash.finalize(&NativeCrypto),
                        )))
                    })?
                    .get_slice(self.db.as_ref(), slice, 0)?,
                _ => None,
            });
        }

        let mut stack_nibbles = [0u8; 65];
        let heap_nibbles;
        let slice: &[u8] =
            if let Some(len) = Nibbles::expand_bytes_into_stack(pathrlp, &mut stack_nibbles) {
                &stack_nibbles[..len]
            } else {
                heap_nibbles = Nibbles::from_bytes(pathrlp);
                heap_nibbles.as_ref()
            };

        Ok(match self.root {
            NodeRef::Node(ref node, _) => node.get_slice(self.db.as_ref(), slice, 0)?,
            NodeRef::Hash(hash) if hash.is_valid() => self
                .db
                .get_decoded(&[])?
                .ok_or_else(|| {
                    TrieError::InconsistentTree(Box::new(InconsistentTreeError::RootNotFound(
                        hash.finalize(&NativeCrypto),
                    )))
                })?
                .get_slice(self.db.as_ref(), slice, 0)?,
            _ => None,
        })
    }

    /// Insert an RLP-encoded value into the trie.
    #[allow(clippy::indexing_slicing)]
    pub fn insert(&mut self, path: PathRLP, value: ValueRLP) -> Result<(), TrieError> {
        let mut stack_nibbles = [0u8; 65];
        let heap_nibbles;
        let slice: &[u8] =
            if let Some(len) = Nibbles::expand_bytes_into_stack(&path, &mut stack_nibbles) {
                &stack_nibbles[..len]
            } else {
                heap_nibbles = Nibbles::from_bytes(&path);
                heap_nibbles.as_ref()
            };

        if !self.pending_removal.is_empty() {
            let nib = Nibbles::from_slice(slice);
            self.pending_removal_peak_cap = self
                .pending_removal_peak_cap
                .max(self.pending_removal.capacity());
            self.pending_removal.remove(&nib);
            if self.db.supports_flatkeyvalue() {
                self.dirty.insert(nib);
            }
        } else if self.db.supports_flatkeyvalue() {
            self.dirty.insert(Nibbles::from_slice(slice));
        }

        self.insert_slice_root(slice, value)
    }

    /// Inserts an RLP-encoded value into the trie without populating `self.dirty` or
    /// `self.pending_removal`.
    ///
    /// Intended for callers (such as the streaming merkleizer's shard workers) that track
    /// tombstones externally in a bounded-growth ordered set and never read back mutated keys
    /// through `Trie::get`, avoiding internal `FxHashSet` resize/rehash spikes on hot workers.
    #[allow(clippy::indexing_slicing)]
    pub fn insert_untracked(&mut self, path: PathRLP, value: ValueRLP) -> Result<(), TrieError> {
        let mut stack_nibbles = [0u8; 65];
        let heap_nibbles;
        let slice: &[u8] =
            if let Some(len) = Nibbles::expand_bytes_into_stack(&path, &mut stack_nibbles) {
                &stack_nibbles[..len]
            } else {
                heap_nibbles = Nibbles::from_bytes(&path);
                heap_nibbles.as_ref()
            };
        self.insert_slice_root(slice, value)
    }

    fn insert_slice_root(&mut self, slice: &[u8], value: ValueRLP) -> Result<(), TrieError> {
        if self.root.is_valid() {
            // If the trie is not empty, call the root node's insertion logic.
            self.root
                .get_node_mut_slice(self.db.as_ref(), &[])?
                .ok_or_else(|| {
                    TrieError::InconsistentTree(Box::new(InconsistentTreeError::RootNotFoundNoHash))
                })?
                .insert_slice(self.db.as_ref(), slice, 0, value.into())?
        } else {
            // If the trie is empty, just add a leaf.
            self.root = Node::from(LeafNode::new(Nibbles::from_slice(slice), value)).into()
        };
        self.root.clear_hash();

        Ok(())
    }

    /// Returns `Ok(true)` if `try_update_branch_buckets_parallel` can run on this trie
    /// (non-flat-KV DB, no pending removals, and resolved root is a `BranchNode`).
    #[cfg(all(feature = "std", not(target_os = "zkvm")))]
    pub fn can_update_branch_buckets_parallel(&mut self) -> Result<bool, TrieError> {
        if self.db.supports_flatkeyvalue()
            || !self.pending_removal.is_empty()
            || !self.root.is_valid()
        {
            return Ok(false);
        }
        let Some(root_node) = self.root.get_node_mut_slice(self.db.as_ref(), &[])? else {
            return Err(TrieError::InconsistentTree(Box::new(
                InconsistentTreeError::RootNotFoundNoHash,
            )));
        };
        Ok(matches!(root_node, Node::Branch(_)))
    }

    /// Applies `transform` to each `(key_bytes, payload)` in parallel across the 16 top-level
    /// subtrees of a resolved root `BranchNode`.
    ///
    /// Dirty child subtrees intentionally remain unmemoized so both `hash_no_commit`
    /// (which parallelizes `memoize_hashes`) and DB-backed `commit` / `commit_without_storing`
    /// observe all modified nodes.
    ///
    /// Returns `Ok(true)` if applied in parallel, or `Ok(false)` when prerequisites aren't met
    /// (flat-KV DB, pending removals, or root is not a `BranchNode`), allowing callers to fall
    /// back to sequential `get`/`insert`.
    #[cfg(all(feature = "std", not(target_os = "zkvm")))]
    #[allow(clippy::as_conversions, clippy::expect_used, clippy::indexing_slicing)]
    pub fn try_update_branch_buckets_parallel<T, E, F>(
        &mut self,
        entries: &[([u8; 32], T)],
        crypto: &(impl Crypto + ?Sized),
        transform: F,
    ) -> Result<bool, E>
    where
        T: Sync,
        E: Send + From<TrieError>,
        F: Fn(Option<ValueRLP>, &T) -> Result<ValueRLP, E> + Sync,
    {
        if self.db.supports_flatkeyvalue()
            || !self.pending_removal.is_empty()
            || !self.root.is_valid()
        {
            return Ok(false);
        }

        // Ensure root is resolved and is a BranchNode.
        let root_node = match self.root.get_node_mut_slice(self.db.as_ref(), &[]) {
            Ok(Some(node)) => node,
            Ok(None) => {
                return Err(TrieError::InconsistentTree(Box::new(
                    InconsistentTreeError::RootNotFoundNoHash,
                ))
                .into());
            }
            Err(e) => return Err(e.into()),
        };

        let Node::Branch(root_branch) = root_node else {
            return Ok(false);
        };

        // Bucket entry indices by first nibble (top 4 bits of hashed key).
        let mut buckets: [Vec<usize>; 16] = Default::default();
        for (idx, (key, _)) in entries.iter().enumerate() {
            buckets[usize::from(key[0] >> 4)].push(idx);
        }

        let db = self.db.as_ref();
        use rayon::prelude::*;
        let res: Result<(), E> = root_branch
            .choices
            .par_iter_mut()
            .zip(buckets.par_iter())
            .enumerate()
            .try_for_each(|(choice, (choice_ref, bucket))| {
                if bucket.is_empty() {
                    return Ok(());
                }
                let mut stack_nibbles = [0u8; 65];
                for &idx in bucket {
                    let (key, payload) = &entries[idx];
                    let len = Nibbles::expand_bytes_into_stack(key, &mut stack_nibbles)
                        .expect("32-byte key always fits in 65 nibbles");
                    let full_path = &stack_nibbles[..len];

                    // Read existing value from choice_ref starting at nibble pos 1.
                    let existing = if !choice_ref.is_valid() {
                        None
                    } else {
                        match &*choice_ref {
                            NodeRef::Node(node, _) => node.get_slice(db, full_path, 1)?,
                            NodeRef::Hash(hash @ NodeHash::Inline(_)) => {
                                Node::decode(hash.as_ref())
                                    .map_err(TrieError::RLPDecode)?
                                    .get_slice(db, full_path, 1)?
                            }
                            NodeRef::Hash(_) => {
                                let choice_byte = [choice as u8];
                                let Some(child) = db.get_decoded(&choice_byte)? else {
                                    return Err(TrieError::InconsistentTree(Box::new(
                                        InconsistentTreeError::NodeNotFoundOnBranchNode(
                                            choice_ref.compute_hash(crypto).finalize(crypto),
                                            NodeHash::default().finalize(crypto),
                                            Nibbles::from_slice(&choice_byte),
                                        ),
                                    ))
                                    .into());
                                };
                                child.get_slice(db, full_path, 1)?
                            }
                        }
                    };

                    let new_value = transform(existing, payload)?;

                    // Insert into choice_ref starting at nibble pos 1.
                    if !choice_ref.is_valid() {
                        let new_leaf =
                            LeafNode::new(Nibbles::from_slice(&full_path[1..]), new_value);
                        *choice_ref = Node::from(new_leaf).into();
                    } else {
                        let choice_byte = [choice as u8];
                        let Some(choice_node) = choice_ref.get_node_mut_slice(db, &choice_byte)?
                        else {
                            return Err(TrieError::InconsistentTree(Box::new(
                                InconsistentTreeError::NodeNotFoundOnBranchNode(
                                    choice_ref.compute_hash(crypto).finalize(crypto),
                                    NodeHash::default().finalize(crypto),
                                    Nibbles::from_slice(&choice_byte),
                                ),
                            ))
                            .into());
                        };
                        choice_node.insert_slice(db, full_path, 1, new_value.into())?;
                        choice_ref.clear_hash();
                    }
                }

                Ok(())
            });
        // Always invalidate root hash even on error, because an earlier entry may
        // have mutated a child bucket before a later entry returned an error.
        self.root.clear_hash();
        res?;
        Ok(true)
    }

    /// Pre-resolves, via breadth-first batched reads, every trie node that the
    /// upcoming serial `insert`/`remove` loop over `sorted_paths` would
    /// otherwise resolve one at a time (one `db.get` per level per key).
    ///
    /// Nodes are installed into the in-memory arena exactly the way lazy
    /// resolution does it (see [`NodeRef::get_node_mut`]): the decoded node
    /// replaces the `NodeRef::Hash` with a `NodeRef::Node` that keeps the SAME
    /// memoized hash (`OnceLock::from(hash)`). This is purely a caching step:
    /// it never modifies any node's content, never marks anything dirty, and
    /// is therefore transparent to the resulting root hash and to the
    /// persisted node set produced by `collect_changes_since_last_hash`
    /// (verified by the `trie_prefetch` equivalence test). Prefetching extra
    /// nodes for keys that later diverge during insert is safe for the same
    /// reason: an unmodified, hash-preserved node is never re-emitted.
    ///
    /// No-op if `sorted_paths` is empty or if the trie's root is empty/inline.
    /// Continues batch-fetching unresolved descendants even when `self.root` is
    /// already resolved by an earlier streaming batch.
    #[allow(clippy::indexing_slicing)]
    pub fn prefetch_sorted(&mut self, sorted_paths: &[Nibbles]) -> Result<(), TrieError> {
        if sorted_paths.is_empty() {
            return Ok(());
        }
        // `collect_prefetch_targets` / `install_prefetch_targets` rely on lexicographic ordering
        // to align `multi_get` results with trie branches; enforce it defensively for `pub` callers.
        let owned_sorted;
        let paths = if sorted_paths.windows(2).all(|w| w[0] <= w[1]) {
            sorted_paths
        } else {
            owned_sorted = {
                let mut v = sorted_paths.to_vec();
                v.sort_unstable();
                v
            };
            owned_sorted.as_slice()
        };
        match &self.root {
            NodeRef::Hash(NodeHash::Hashed(_)) => {
                // Resolve the root itself first, exactly like the first `insert`
                // would (a single `db.get_decoded_expected`).
                if self
                    .root
                    .get_node_mut_slice(self.db.as_ref(), &[])?
                    .is_none()
                {
                    // Root hash points to a node that isn't in the DB. Let the real
                    // insert/remove loop hit (and report) this inconsistency;
                    // prefetching can't fix it and shouldn't hide it.
                    return Ok(());
                }
            }
            NodeRef::Node(_, _) => {}
            _ => return Ok(()),
        }

        with_prefetch_scratch(|scratch| {
            // Defensive guard against a malformed/cyclic trie: legitimate paths
            // are at most 65 nibbles (64 nibbles + leaf terminator) deep.
            const MAX_LEVELS: usize = 68;
            let wants_expected = self.db.wants_expected_hashes();

            for _ in 0..MAX_LEVELS {
                // Clone the root's Arc (cheap refcount bump) so the following
                // immutable scan doesn't hold a borrow of `self.root`, freeing it
                // up for the later mutable install pass without any `&mut`
                // reference held across the `multi_get` call in between.
                let root_node = match &self.root {
                    NodeRef::Node(node, _) => node.clone(),
                    _ => break,
                };

                scratch.clear_level();
                let mut results = if wants_expected {
                    collect_prefetch_targets_expected(
                        &root_node,
                        paths,
                        &mut scratch.cur_path,
                        &mut scratch.path_arena,
                        &mut scratch.expected_ranges,
                    );
                    // Release the extra strong ref to the root before the mutable
                    // install pass, so `Arc::make_mut` below sees strong count 1 (the
                    // common single-owner case) and does not clone the resolved path.
                    drop(root_node);
                    let expected_len = scratch.expected_ranges.len();
                    if expected_len == 0 {
                        break;
                    }
                    if expected_len == 1 {
                        let (start, end, expected) = scratch.expected_ranges[0];
                        let res = self
                            .db
                            .get_decoded_expected(&scratch.path_arena[start..end], expected);
                        PrefetchResults::Single(Some(res))
                    } else {
                        let fetched = if expected_len <= 64 {
                            let mut stack_keys: [(&[u8], H256); 64] = [(&[], H256::zero()); 64];
                            for (dst, &(start, end, hash)) in stack_keys[..expected_len]
                                .iter_mut()
                                .zip(&scratch.expected_ranges)
                            {
                                *dst = (&scratch.path_arena[start..end], hash);
                            }
                            self.db
                                .multi_get_decoded_expected_slices(&stack_keys[..expected_len])
                        } else {
                            let mut heap_keys: Vec<(&[u8], H256)> =
                                Vec::with_capacity(expected_len);
                            for &(start, end, hash) in &scratch.expected_ranges {
                                heap_keys.push((&scratch.path_arena[start..end], hash));
                            }
                            self.db.multi_get_decoded_expected_slices(&heap_keys)
                        };
                        if fetched.len() != expected_len {
                            return Err(TrieError::DbError(anyhow::anyhow!(
                                "TrieDB::multi_get_decoded_expected returned {} results for {} keys",
                                fetched.len(),
                                expected_len
                            )));
                        }
                        PrefetchResults::Batch(fetched.into_iter())
                    }
                } else {
                    collect_prefetch_targets(
                        &root_node,
                        paths,
                        &mut scratch.cur_path,
                        &mut scratch.path_arena,
                        &mut scratch.plain_ranges,
                    );
                    // Release the extra strong ref to the root before the mutable
                    // install pass, so `Arc::make_mut` below sees strong count 1 (the
                    // common single-owner case) and does not clone the resolved path.
                    drop(root_node);
                    let expected_len = scratch.plain_ranges.len();
                    if expected_len == 0 {
                        break;
                    }
                    if expected_len == 1 {
                        let (start, end) = scratch.plain_ranges[0];
                        let res = self.db.get_decoded(&scratch.path_arena[start..end]);
                        PrefetchResults::Single(Some(res))
                    } else {
                        let fetched = if expected_len <= 64 {
                            let mut stack_keys: [&[u8]; 64] = [&[]; 64];
                            for (dst, &(start, end)) in stack_keys[..expected_len]
                                .iter_mut()
                                .zip(&scratch.plain_ranges)
                            {
                                *dst = &scratch.path_arena[start..end];
                            }
                            self.db
                                .multi_get_decoded_slices(&stack_keys[..expected_len])
                        } else {
                            let mut heap_keys: Vec<&[u8]> = Vec::with_capacity(expected_len);
                            for &(start, end) in &scratch.plain_ranges {
                                heap_keys.push(&scratch.path_arena[start..end]);
                            }
                            self.db.multi_get_decoded_slices(&heap_keys)
                        };
                        if fetched.len() != expected_len {
                            return Err(TrieError::DbError(anyhow::anyhow!(
                                "TrieDB::multi_get_decoded returned {} results for {} keys",
                                fetched.len(),
                                expected_len
                            )));
                        }
                        PrefetchResults::Batch(fetched.into_iter())
                    }
                };

                let NodeRef::Node(root_arc, _) = &mut self.root else {
                    break;
                };
                let root_mut = Arc::make_mut(root_arc);
                let mut installed = 0usize;
                install_prefetch_targets(root_mut, 0, paths, &mut results, &mut installed)?;
                if installed == 0 {
                    break;
                }
            }

            Ok(())
        })
    }

    /// Appends all unresolved `(path_start, path_end, expected_hash)` BFS frontier targets
    /// along `sorted_paths` (which must be sorted in ascending lexicographic order) into
    /// `path_arena` and `out_ranges`, using `cur_path` as scratch space.
    ///
    /// If `self.root` is still an unresolved `NodeRef::Hash(NodeHash::Hashed(expected))`,
    /// emits a single empty root path `""` with `expected`. If `self.root` is empty/inline or
    /// `sorted_paths` is empty, emits nothing.
    ///
    /// Pairs with [`Trie::install_prefetch_nodes`] to support cross-trie level-batched BFS
    /// prefetching across multiple tries in a single storage `multi_get` per level.
    pub fn collect_prefetch_targets_into(
        &self,
        sorted_paths: &[Nibbles],
        cur_path: &mut Vec<u8>,
        path_arena: &mut Vec<u8>,
        out_ranges: &mut Vec<(usize, usize, H256)>,
    ) {
        if sorted_paths.is_empty() {
            return;
        }
        match &self.root {
            NodeRef::Hash(NodeHash::Hashed(expected)) => {
                let pos = path_arena.len();
                out_ranges.push((pos, pos, *expected));
            }
            NodeRef::Node(root_node, _) => {
                cur_path.clear();
                collect_prefetch_targets_expected(
                    root_node,
                    sorted_paths,
                    cur_path,
                    path_arena,
                    out_ranges,
                );
            }
            _ => {}
        }
    }

    /// Installs `nodes` (in the exact order emitted by [`Trie::collect_prefetch_targets_into`]
    /// for the same `sorted_paths`) hash-preservingly into `self`.
    ///
    /// Callers MUST authenticate every `Some(node)` against the `expected_hash` emitted by
    /// [`Trie::collect_prefetch_targets_into`] before passing it here, because each installed
    /// node populates `OnceLock::from(hash)` directly without re-hashing.
    ///
    /// Returns `Ok(true)` if at least one `NodeRef::Hash` was resolved into a `NodeRef::Node`
    /// (meaning another BFS level may expose deeper unresolved children), or `Ok(false)` if no
    /// node was installed (e.g. every fetched target was `None`/absent on disk or `nodes` was
    /// empty).
    pub fn install_prefetch_nodes(
        &mut self,
        sorted_paths: &[Nibbles],
        mut nodes: impl ExactSizeIterator<Item = Result<Option<Node>, TrieError>>,
    ) -> Result<bool, TrieError> {
        if sorted_paths.is_empty() || nodes.len() == 0 {
            return Ok(false);
        }
        match &mut self.root {
            NodeRef::Hash(hash @ NodeHash::Hashed(_)) => {
                let hash = *hash;
                let decoded = nodes.next().ok_or_else(|| {
                    TrieError::DbError(anyhow::anyhow!(
                        "install_prefetch_nodes: missing root result"
                    ))
                })??;
                if let Some(decoded) = decoded {
                    self.root = NodeRef::Node(Arc::new(decoded), OnceLock::from(hash));
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            NodeRef::Node(root_arc, _) => {
                let root_mut = Arc::make_mut(root_arc);
                let mut installed = 0usize;
                install_prefetch_targets(root_mut, 0, sorted_paths, &mut nodes, &mut installed)?;
                Ok(installed > 0)
            }
            _ => Ok(false),
        }
    }

    /// Remove a value from the trie given its RLP-encoded path.
    /// Returns the value if it was succesfully removed or None if it wasn't part of the trie
    pub fn remove(&mut self, path: &[u8]) -> Result<Option<ValueRLP>, TrieError> {
        let nibbles = Nibbles::from_bytes(path);
        self.dirty.insert(nibbles.clone());
        if !self.root.is_valid() {
            return Ok(None);
        }
        self.pending_removal.insert(nibbles.clone());

        self.remove_nibbles_root(nibbles)
    }

    /// Removes a value from the trie without populating `self.dirty` or `self.pending_removal`.
    ///
    /// Intended for callers that track tombstones externally and never read back mutated keys
    /// through `Trie::get`, avoiding internal `FxHashSet` resize/rehash spikes on hot workers.
    pub fn remove_untracked(&mut self, path: &[u8]) -> Result<Option<ValueRLP>, TrieError> {
        if !self.root.is_valid() {
            return Ok(None);
        }
        self.remove_nibbles_root(Nibbles::from_bytes(path))
    }

    fn remove_nibbles_root(&mut self, nibbles: Nibbles) -> Result<Option<ValueRLP>, TrieError> {
        // If the trie is not empty, call the root node's removal logic.
        let (is_trie_empty, value) = self
            .root
            .get_node_mut(self.db.as_ref(), Nibbles::default())?
            .ok_or_else(|| {
                TrieError::InconsistentTree(Box::new(InconsistentTreeError::RootNotFoundNoHash))
            })?
            .remove(self.db.as_ref(), nibbles)?;
        if is_trie_empty {
            self.root = NodeRef::default();
        } else {
            self.root.clear_hash();
        }

        Ok(value)
    }

    /// Return the hash of the trie's root node.
    /// Returns keccak(RLP_NULL) if the trie is empty
    /// Also commits changes to the DB
    pub fn hash(&mut self, crypto: &(impl Crypto + ?Sized)) -> Result<H256, TrieError> {
        self.commit(crypto)?;
        Ok(self.hash_no_commit(crypto))
    }

    /// Return the hash of the trie's root node.
    /// Returns keccak(RLP_NULL) if the trie is empty
    pub fn hash_no_commit(&self, crypto: &(impl Crypto + ?Sized)) -> H256 {
        if self.root.is_valid() {
            // 512 is the maximum size of an encoded node
            let mut buf = Vec::with_capacity(512);
            self.root
                .compute_hash_no_alloc(&mut buf, crypto)
                .finalize(crypto)
        } else {
            EMPTY_TRIE_HASH
        }
    }

    /// Computes the trie root hash strictly on the calling thread (using single-threaded
    /// SIMD batch hashing when supported, without spawning onto the global Rayon pool).
    pub fn hash_no_commit_sequential(&self, crypto: &(impl Crypto + ?Sized)) -> H256 {
        if self.root.is_valid() {
            let mut buf = Vec::with_capacity(512);
            self.root.memoize_hashes_sequential(&mut buf, crypto);
            self.root
                .compute_hash_no_alloc(&mut buf, crypto)
                .finalize(crypto)
        } else {
            EMPTY_TRIE_HASH
        }
    }

    pub fn get_root_node(&self, path: Nibbles) -> Result<Arc<Node>, TrieError> {
        self.root
            .get_node_checked(self.db.as_ref(), path)?
            .ok_or_else(|| {
                TrieError::InconsistentTree(Box::new(InconsistentTreeError::RootNotFound(
                    self.root
                        .compute_hash(&NativeCrypto)
                        .finalize(&NativeCrypto),
                )))
            })
    }

    /// Returns a list of changes in a TrieNode format since last root hash processed.
    ///
    /// # Returns
    ///
    /// A tuple containing the hash and the list of changes.
    pub fn collect_changes_since_last_hash(
        &mut self,
        crypto: &(impl Crypto + ?Sized),
    ) -> (H256, Vec<TrieNode>) {
        let updates = self.commit_without_storing(crypto);
        let ret_hash = self.hash_no_commit(crypto);
        (ret_hash, updates)
    }

    /// Single-threaded variant of [`Self::collect_changes_since_last_hash`] for callers
    /// already running inside a parallel shard worker.
    pub fn collect_changes_since_last_hash_sequential(
        &mut self,
        crypto: &(impl Crypto + ?Sized),
    ) -> (H256, Vec<TrieNode>) {
        let updates = self.commit_without_storing_sequential(crypto);
        let ret_hash = self.hash_no_commit(crypto);
        (ret_hash, updates)
    }

    /// Compute the hash of the root node and flush any changes into the database.
    ///
    /// This method will also compute the hash of all internal nodes indirectly. It will not clear
    /// the cached nodes.
    pub fn commit(&mut self, crypto: &(impl Crypto + ?Sized)) -> Result<(), TrieError> {
        let acc = self.commit_without_storing(crypto);
        self.db.put_batch(acc)?;

        // Commit the underlying transaction
        self.db.commit()?;

        Ok(())
    }

    /// Computes the nodes that would be added if updating the trie.
    /// Nodes are given with their hash pre-calculated.
    pub fn commit_without_storing(&mut self, crypto: &(impl Crypto + ?Sized)) -> Vec<TrieNode> {
        let mut acc = Vec::new();
        if self.root.is_valid() {
            self.root.commit(Nibbles::default(), &mut acc, crypto);
        }
        if self.root.compute_hash(crypto) == NodeHash::Hashed(EMPTY_TRIE_HASH) {
            acc.push((Nibbles::default(), vec![RLP_NULL]))
        }
        acc.extend(self.pending_removal.drain().map(|nib| (nib, vec![])));

        acc
    }

    /// Single-threaded variant of [`Self::commit_without_storing`] for callers already
    /// parallelized across subtrie shards.
    pub fn commit_without_storing_sequential(
        &mut self,
        crypto: &(impl Crypto + ?Sized),
    ) -> Vec<TrieNode> {
        let mut acc = Vec::new();
        if self.root.is_valid() {
            self.root
                .commit_sequential(Nibbles::default(), &mut acc, crypto);
        }
        if self.root.compute_hash(crypto) == NodeHash::Hashed(EMPTY_TRIE_HASH) {
            acc.push((Nibbles::default(), vec![RLP_NULL]))
        }
        acc.extend(self.pending_removal.drain().map(|nib| (nib, vec![])));

        acc
    }

    /// Record a flat-KV leaf removal tombstone for `path` even if the trie root is currently
    /// empty (e.g., when an earlier removal in the same block emptied the trie before a later
    /// non-zero insert made it non-empty again). Re-inserting `path` clears this tombstone.
    pub fn record_pending_removal(&mut self, path: &[u8]) {
        self.pending_removal.insert(Nibbles::from_bytes(path));
    }

    /// Drains all `pending_removal` tombstones into `acc` as `(nib, vec![])`.
    pub fn drain_pending_removals(&mut self, acc: &mut Vec<TrieNode>) {
        acc.extend(self.pending_removal.drain().map(|nib| (nib, Vec::new())));
    }

    /// Drains any `pending_removal` tombstones belonging to top-level nibble shard `index`
    /// into `acc` as `(nib, vec![])`, leaving tombstones of other shards untouched.
    pub fn drain_pending_removals_for_shard(&mut self, index: u8, acc: &mut Vec<TrieNode>) {
        if self.pending_removal.is_empty() {
            return;
        }
        self.pending_removal_peak_cap = self
            .pending_removal_peak_cap
            .max(self.pending_removal.capacity());
        self.pending_removal.retain(|nib| {
            if nib.as_ref().first() == Some(&index) {
                acc.push((nib.clone(), Vec::new()));
                false
            } else {
                true
            }
        });
    }

    /// Obtain a merkle proof for the given path.
    /// The proof will contain all the encoded nodes traversed until reaching the node where the path is stored (including this last node).
    /// The proof will still be constructed even if the path is not stored in the trie, proving its absence.
    ///
    /// Note: This method has a different behavior in regard to non-existent trie root nodes. Normal
    ///   behavior is to return `Err(InconsistentTrie)`, but this method will return
    ///   `Ok(Vec::new())` instead.
    #[allow(clippy::as_conversions, clippy::indexing_slicing)]
    pub fn get_proof(&self, path: &[u8]) -> Result<Vec<NodeRLP>, TrieError> {
        if self.root.is_valid() {
            let hash = self.root.compute_hash(&NativeCrypto);

            let mut node_path = Vec::new();
            if let NodeHash::Inline((data, len)) = hash {
                node_path.push(data[..len as usize].to_vec());
            }

            let root = match self
                .root
                .get_node_checked(self.db.as_ref(), Nibbles::default())?
            {
                Some(x) => x,
                None => return Ok(Vec::new()),
            };
            root.get_path(self.db.as_ref(), Nibbles::from_bytes(path), &mut node_path)?;

            Ok(node_path)
        } else {
            Ok(Vec::new())
        }
    }

    /// Obtains all encoded nodes traversed until reaching the node where every path is stored.
    /// The list doesn't include the root node, this is returned separately.
    /// Will still be constructed even if some path is not stored in the trie.
    pub fn get_proofs(
        &self,
        paths: &[PathRLP],
    ) -> Result<(Option<NodeRLP>, Vec<NodeRLP>), TrieError> {
        if self.root.is_valid() {
            let encoded_root = self.get_root_node(Nibbles::default())?.encode_to_vec();

            let mut node_path: FxHashSet<_> = Default::default();
            for path in paths {
                let mut nodes = self.get_proof(path)?.into_iter();
                // The root comes first, unless it left the database since it was read above:
                // a proof without it would be incomplete.
                if nodes.next().is_none() {
                    return Err(TrieError::InconsistentTree(Box::new(
                        InconsistentTreeError::RootNotFoundNoHash,
                    )));
                }
                node_path.extend(nodes);
            }

            Ok((Some(encoded_root), node_path.into_iter().collect()))
        } else {
            Ok((None, Vec::new()))
        }
    }

    #[cfg(feature = "std")]
    pub fn empty_in_memory() -> Self {
        Self::new(Box::new(InMemoryTrieDB::new(Arc::new(
            std::sync::Mutex::new(BTreeMap::new()),
        ))))
    }

    /// Gets node with embedded references to child nodes, all in just one `Node`.
    pub fn get_embedded_root(
        all_nodes: &BTreeMap<H256, Node>,
        root_hash: H256,
    ) -> Result<NodeRef, TrieError> {
        // If the root hash is of the empty trie then we can get away by setting the NodeRef to default
        if root_hash == EMPTY_TRIE_HASH {
            return Ok(NodeRef::default());
        }

        let root_rlp = all_nodes.get(&root_hash).ok_or_else(|| {
            TrieError::InconsistentTree(Box::new(InconsistentTreeError::RootNotFound(root_hash)))
        })?;

        fn get_embedded_node(
            all_nodes: &BTreeMap<H256, Node>,
            cur_node: &Node,
        ) -> Result<Node, TrieError> {
            Ok(match cur_node.clone() {
                Node::Branch(mut node) => {
                    for choice in &mut node.choices {
                        let NodeRef::Hash(hash) = *choice else {
                            continue;
                        };

                        if hash.is_valid() {
                            *choice = match all_nodes.get(&hash.finalize(&NativeCrypto)) {
                                Some(node) => get_embedded_node(all_nodes, node)?.into(),
                                None => hash.into(),
                            };
                        }
                    }

                    (*node).into()
                }
                Node::Extension(mut node) => {
                    let NodeRef::Hash(hash) = node.child else {
                        return Ok(node.into());
                    };

                    node.child = match all_nodes.get(&hash.finalize(&NativeCrypto)) {
                        Some(node) => get_embedded_node(all_nodes, node)?.into(),
                        None => hash.into(),
                    };

                    node.into()
                }
                Node::Leaf(node) => node.into(),
            })
        }

        let root = get_embedded_node(all_nodes, root_rlp)?;
        Ok(root.into())
    }

    /// Gets node with embedded references to child nodes, all in just one `Node`.
    ///
    /// Every key in the trie must be `key_nibbles` long, as in the state and
    /// storage tries, whose keys are 64-nibble keccak256 hashes. A decoded node
    /// that cannot be part of such a trie is rejected, as EELS
    /// `_check_secured_path` and `_decode_witness_node` do (execution-specs
    /// #3193, #3934): a leaf path must end exactly at the key length, an
    /// extension must stop short of it and a branch must sit above it. A branch
    /// must also have at least two children and no value, since no key ends at
    /// a branch, and an extension needs a non-empty path and a branch as its
    /// child. A child referenced only by hash is not in `all_nodes`, so it has
    /// nothing decoded to check. The checks run while embedding because a
    /// separate walk over every child slot cost the zkVM guest about eight
    /// times as much.
    ///
    /// The spec checks a node only when a trie operation reaches it, so it
    /// accepts a malformed node off the block's path that this rejects. Upstream
    /// allows a guest to check every node up front: a real state has no
    /// malformed nodes, so the two only disagree on a parent state built by hand.
    ///
    /// Embedding fails after visiting twice as many nodes as `all_nodes` holds.
    /// Without a limit, 64 branches that each reference the next one from all 16
    /// slots would embed as 16^64 nodes. A real trie needs one visit per node: a
    /// node fixes the rest of every key below it, so two positions of a trie of
    /// hashed keys never share one. The second visit leaves room for a small
    /// parent state built by hand that does share one, which the spec accepts.
    /// Embedding a shared node once and reusing it would not be enough, because
    /// callers walk the embedded trie position by position.
    ///
    /// To embed several tries from the same nodes, such as the storage tries of
    /// a witness, use [`Trie::get_embedded_root_committed_cached`], which embeds
    /// each node once for all of them.
    ///
    /// `all_nodes` must not hold nodes whose encoding is shorter than 32 bytes:
    /// such a node is embedded in its parent, so a hash reference to it is
    /// malformed, and leaving it out makes that reference fail like any other
    /// missing node once the block reaches it.
    ///
    /// Note that this method caches the hash of each node, so it assumes the provided `all_nodes` are well-formed.
    pub fn get_embedded_root_committed(
        all_nodes: &FxHashMap<H256, Node>,
        root_hash: H256,
        crypto: &(impl Crypto + ?Sized),
        key_nibbles: usize,
    ) -> Result<NodeRef, TrieError> {
        Self::get_embedded_root_committed_cached(
            all_nodes,
            root_hash,
            crypto,
            key_nibbles,
            &mut EmbeddedNodeCache::default(),
        )
    }

    /// Like [`Trie::get_embedded_root_committed`], but reuses the nodes that
    /// earlier calls with the same `cache` embedded.
    ///
    /// Each call still has its own limit of twice as many visits as `all_nodes`
    /// holds, and a reused node counts with every node below it, so the trie a
    /// call returns is no larger than without the cache. Only the work and the
    /// memory are shared: many tries that name one root, or share a subtree,
    /// cost one embedding of it instead of one each.
    ///
    /// `cache` must only be used with the same `all_nodes`.
    pub fn get_embedded_root_committed_cached(
        all_nodes: &FxHashMap<H256, Node>,
        root_hash: H256,
        crypto: &(impl Crypto + ?Sized),
        key_nibbles: usize,
        cache: &mut EmbeddedNodeCache,
    ) -> Result<NodeRef, TrieError> {
        // If the root hash is of the empty trie then we can get away by setting the NodeRef to default
        if root_hash == EMPTY_TRIE_HASH {
            return Ok(NodeRef::default());
        }

        let root_rlp = all_nodes.get(&root_hash).ok_or_else(|| {
            TrieError::InconsistentTree(Box::new(InconsistentTreeError::RootNotFound(root_hash)))
        })?;

        /// Creates an embedded node reference with its hash slot pre-seeded.
        ///
        /// The caller must guarantee that `hash` is the hash of the referenced
        /// node, for example because the node was just resolved by looking that
        /// hash up. Seeding lets later hash computations over the subtree reuse
        /// the known value instead of re-encoding and re-hashing it.
        fn node_with_hash(node: Node, hash: NodeHash) -> NodeRef {
            NodeRef::Node(Arc::new(node), OnceLock::from(hash))
        }

        /// Key nibbles a leaf spells. A decoded leaf path ends with the 16
        /// terminator, which is not a key nibble.
        #[allow(clippy::arithmetic_side_effects)]
        fn leaf_path_len(leaf: &LeafNode) -> usize {
            leaf.partial.len() - usize::from(leaf.partial.is_leaf())
        }

        /// Checks a branch on its own, before any of its children: it must sit
        /// above the key length, hold no value and have at least two children.
        fn check_branch(branch: &BranchNode, remaining: usize) -> Result<(), TrieError> {
            if remaining == 0 {
                return Err(TrieError::KeyLengthMismatch);
            }
            if !branch.value.is_empty() {
                return Err(TrieError::MalformedNode("branch holds a value"));
            }
            if branch.choices.iter().filter(|c| c.is_valid()).count() < 2 {
                return Err(TrieError::MalformedNode(
                    "branch has fewer than two children",
                ));
            }
            Ok(())
        }

        /// Checks an extension on its own and returns the nibbles left after
        /// its path. Its child is checked to be a branch where it is decoded.
        #[allow(clippy::arithmetic_side_effects)]
        fn check_extension(ext: &ExtensionNode, remaining: usize) -> Result<usize, TrieError> {
            if ext.prefix.is_empty() {
                return Err(TrieError::MalformedNode("extension has an empty path"));
            }
            if ext.prefix.len() >= remaining {
                return Err(TrieError::KeyLengthMismatch);
            }
            if !ext.child.is_valid() {
                return Err(TrieError::MalformedNode("extension has no child"));
            }
            Ok(remaining - ext.prefix.len())
        }

        const EXTENSION_CHILD_NOT_BRANCH: TrieError =
            TrieError::MalformedNode("extension child is not a branch");

        /// Checks a child stored inline and returns whether it is a branch. A
        /// node under 32 bytes is part of its parent's encoding rather than
        /// referenced by hash, so it is never in `all_nodes` and embedding
        /// leaves it encoded. Its own children are inline too, since a hash
        /// reference alone takes 33 bytes.
        #[cold]
        #[allow(clippy::arithmetic_side_effects)]
        fn check_inline(encoded: &NodeHash, remaining: usize) -> Result<bool, TrieError> {
            match Node::decode(encoded.as_ref())? {
                Node::Leaf(leaf) => {
                    if leaf_path_len(&leaf) != remaining {
                        return Err(TrieError::KeyLengthMismatch);
                    }
                    Ok(false)
                }
                Node::Extension(ext) => {
                    let remaining = check_extension(&ext, remaining)?;
                    if let NodeRef::Hash(child @ NodeHash::Inline(_)) = ext.child
                        && !check_inline(&child, remaining)?
                    {
                        return Err(EXTENSION_CHILD_NOT_BRANCH);
                    }
                    Ok(false)
                }
                Node::Branch(branch) => {
                    check_branch(&branch, remaining)?;
                    for choice in &branch.choices {
                        if let NodeRef::Hash(child @ NodeHash::Inline(_)) = *choice
                            && child.is_valid()
                        {
                            check_inline(&child, remaining - 1)?;
                        }
                    }
                    Ok(true)
                }
            }
        }

        const SHARED_NODE: TrieError =
            TrieError::MalformedNode("node is shared between key positions");

        /// Embeds the node with hash `key` at `remaining` nibbles, or reuses it
        /// from `cache`. A reused node uses up as many visits as embedding it did.
        #[allow(clippy::too_many_arguments, clippy::arithmetic_side_effects)]
        fn embed_hashed(
            all_nodes: &FxHashMap<H256, Node>,
            key: H256,
            hash: NodeHash,
            node: &Node,
            remaining: usize,
            visits_left: &mut usize,
            cache: &mut EmbeddedNodeCache,
            crypto: &(impl Crypto + ?Sized),
        ) -> Result<NodeRef, TrieError> {
            if let Some((embedded, visits)) = cache.0.get(&(key, remaining)) {
                *visits_left = visits_left.checked_sub(*visits).ok_or(SHARED_NODE)?;
                return Ok(embedded.clone());
            }
            let before = *visits_left;
            let embedded = node_with_hash(
                get_embedded_node_committed(
                    all_nodes,
                    node,
                    remaining,
                    visits_left,
                    cache,
                    crypto,
                )?,
                hash,
            );
            cache
                .0
                .insert((key, remaining), (embedded.clone(), before - *visits_left));
            Ok(embedded)
        }

        #[allow(clippy::arithmetic_side_effects)]
        fn get_embedded_node_committed(
            all_nodes: &FxHashMap<H256, Node>,
            cur_node: &Node,
            remaining: usize,
            visits_left: &mut usize,
            cache: &mut EmbeddedNodeCache,
            crypto: &(impl Crypto + ?Sized),
        ) -> Result<Node, TrieError> {
            if *visits_left == 0 {
                return Err(SHARED_NODE);
            }
            *visits_left -= 1;
            Ok(match cur_node.clone() {
                Node::Branch(mut node) => {
                    check_branch(&node, remaining)?;
                    for choice in &mut node.choices {
                        let NodeRef::Hash(hash) = *choice else {
                            continue;
                        };

                        if hash.is_valid() {
                            let key = hash.finalize(crypto);
                            *choice = match all_nodes.get(&key) {
                                Some(node) => embed_hashed(
                                    all_nodes,
                                    key,
                                    hash,
                                    node,
                                    remaining - 1,
                                    visits_left,
                                    cache,
                                    crypto,
                                )?,
                                None => {
                                    // Testing the variant first keeps the common
                                    // case, a sibling outside the witness, to a compare.
                                    if let NodeHash::Inline(_) = hash {
                                        check_inline(&hash, remaining - 1)?;
                                    }
                                    hash.into()
                                }
                            };
                        }
                    }

                    (*node).into()
                }
                Node::Extension(mut node) => {
                    let remaining = check_extension(&node, remaining)?;
                    let NodeRef::Hash(hash) = node.child else {
                        return Ok(node.into());
                    };

                    let key = hash.finalize(crypto);
                    node.child = match all_nodes.get(&key) {
                        Some(child) => {
                            if !matches!(child, Node::Branch(_)) {
                                return Err(EXTENSION_CHILD_NOT_BRANCH);
                            }
                            embed_hashed(
                                all_nodes,
                                key,
                                hash,
                                child,
                                remaining,
                                visits_left,
                                cache,
                                crypto,
                            )?
                        }
                        None => {
                            if let NodeHash::Inline(_) = hash
                                && !check_inline(&hash, remaining)?
                            {
                                return Err(EXTENSION_CHILD_NOT_BRANCH);
                            }
                            hash.into()
                        }
                    };

                    node.into()
                }
                Node::Leaf(node) => {
                    if leaf_path_len(&node) != remaining {
                        return Err(TrieError::KeyLengthMismatch);
                    }
                    node.into()
                }
            })
        }

        let mut visits_left = all_nodes.len().saturating_mul(2);
        embed_hashed(
            all_nodes,
            root_hash,
            NodeHash::Hashed(root_hash),
            root_rlp,
            key_nibbles,
            &mut visits_left,
            cache,
            crypto,
        )
    }

    /// Builds a trie from a set of nodes with an empty InMemoryTrieDB as a backend because the nodes are embedded in the root.
    ///
    /// Note: This method will not ensure that all node references are valid. Invalid references
    ///   will cause other methods (including, but not limited to `Trie::get`, `Trie::insert` and
    ///   `Trie::remove`) to return `Err(InconsistentTrie)`.
    /// Note: This method will ignore any dangling nodes. All nodes that are not accessible from the
    ///   root node are considered dangling.
    #[cfg(feature = "std")]
    pub fn from_nodes(
        root_hash: H256,
        state_nodes: &BTreeMap<H256, Node>,
    ) -> Result<Self, TrieError> {
        let mut trie = Trie::new(Box::new(InMemoryTrieDB::default()));
        let root = Self::get_embedded_root(state_nodes, root_hash)?;
        trie.root = root;

        Ok(trie)
    }

    /// Builds an in-memory trie from the given elements and returns its hash
    #[allow(clippy::unwrap_used)]
    pub fn compute_hash_from_unsorted_iter(
        iter: impl Iterator<Item = (PathRLP, ValueRLP)>,
        crypto: &(impl Crypto + ?Sized),
    ) -> H256 {
        let mut trie = Trie::stateless();
        for (path, value) in iter {
            // Unwraping here won't panic as our in_memory trie DB won't fail
            trie.insert(path, value).unwrap();
        }

        trie.hash_no_commit(crypto)
    }

    /// Creates a new stateless trie. This trie won't be able to store any nodes so all data will be lost after calculating the hash
    /// Only use it for proof verification or computing a hash from an iterator
    pub(crate) fn stateless() -> Trie {
        // We will only be using the trie's cache so we don't need a working DB
        struct NullTrieDB;

        impl TrieDB for NullTrieDB {
            fn get(&self, _key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
                Ok(None)
            }

            fn put_batch(&self, _key_values: Vec<TrieNode>) -> Result<(), TrieError> {
                Ok(())
            }
        }

        Trie::new(Box::new(NullTrieDB))
    }

    /// Obtain the encoded node given its path.
    /// Allows usage of full paths (byte slice of 32 bytes) or compact-encoded nibble slices (with length lower than 32)
    /// An empty slice names the root. Any other slice that is not a canonical compact encoding is an error.
    ///
    /// 32 bytes are always read as a full path, but they are also the length of a compact-encoded path of 62 or 63
    /// nibbles. Use [`get_node_by_compact_path`](Self::get_node_by_compact_path) for a path known to be compact-encoded.
    pub fn get_node(&self, partial_path: &PathRLP) -> Result<Vec<u8>, TrieError> {
        match partial_path.len() {
            // Compact-encoded nibbles, or the root selector
            n if n < 32 => self.get_node_by_compact_path(partial_path),
            // Full path (No conversion needed)
            32 => self.get_node_at(Nibbles::from_bytes(partial_path)),
            // We won't handle paths with length over 32
            _ => Ok(vec![]),
        }
    }

    /// Obtain the encoded node at a compact-encoded path, whatever its length, or an empty vector if there is none.
    /// A `snap/1` request names its trie nodes this way, down to the 64 nibbles (33 bytes) of a leaf below a branch
    /// on the last nibble of the key.
    /// An empty slice names the root. Any other slice that is not a canonical compact encoding is an error, and so is
    /// a path of more than 64 nibbles, which no key has. A peer chooses the length of a path and each of its bytes
    /// takes two once decoded, so a path that is too long is refused before it is decoded.
    pub fn get_node_by_compact_path(&self, compact_path: &[u8]) -> Result<Vec<u8>, TrieError> {
        let path = match compact_path {
            [] => Nibbles::default(),
            [flags, pairs @ ..] => {
                // An odd path has its first nibble next to the flags.
                let is_odd = flags & 0x10 != 0;
                let max_pairs = if is_odd { 31 } else { 32 };
                if pairs.len() > max_pairs {
                    return Err(RLPDecodeError::InvalidLength.into());
                }
                Nibbles::try_decode_compact(compact_path)?
            }
        };
        self.get_node_at(path)
    }

    /// Obtain the encoded node at `path`, or an empty vector if there is none.
    fn get_node_at(&self, path: Nibbles) -> Result<Vec<u8>, TrieError> {
        #[allow(clippy::as_conversions, clippy::indexing_slicing)]
        fn get_node_inner(
            db: &dyn TrieDB,
            current_path: Nibbles,
            node: &Node,
            mut partial_path: Nibbles,
        ) -> Result<Vec<u8>, TrieError> {
            // If we reached the end of the partial path, return the current node
            if partial_path.is_empty() {
                return Ok(node.encode_to_vec());
            }
            match node {
                Node::Branch(branch_node) => match partial_path.next_choice() {
                    Some(idx) => {
                        let child_ref = &branch_node.choices[idx];
                        if child_ref.is_valid() {
                            let child_path = current_path.append_new(idx as u8);
                            let child_node = child_ref
                                .get_node_checked(db, child_path.clone())?
                                .ok_or_else(|| {
                                    TrieError::InconsistentTree(Box::new(
                                        InconsistentTreeError::NodeNotFoundOnBranchNode(
                                            child_ref
                                                .compute_hash(&NativeCrypto)
                                                .finalize(&NativeCrypto),
                                            branch_node
                                                .compute_hash(&NativeCrypto)
                                                .finalize(&NativeCrypto),
                                            child_path.clone(),
                                        ),
                                    ))
                                })?;
                            get_node_inner(db, child_path, &child_node, partial_path)
                        } else {
                            Ok(vec![])
                        }
                    }
                    _ => Ok(vec![]),
                },
                Node::Extension(extension_node) => {
                    if partial_path.skip_prefix(&extension_node.prefix)
                        && extension_node.child.is_valid()
                    {
                        let child_path = current_path.concat(&extension_node.prefix);
                        let child_node = extension_node
                            .child
                            .get_node_checked(db, child_path.clone())?
                            .ok_or_else(|| {
                                TrieError::InconsistentTree(Box::new(
                                    InconsistentTreeError::ExtensionNodeChildNotFound(
                                        ExtensionNodeErrorData {
                                            node_hash: extension_node
                                                .child
                                                .compute_hash(&NativeCrypto)
                                                .finalize(&NativeCrypto),
                                            extension_node_hash: extension_node
                                                .compute_hash(&NativeCrypto)
                                                .finalize(&NativeCrypto),
                                            extension_node_prefix: extension_node.prefix.clone(),
                                            node_path: child_path.clone(),
                                        },
                                    ),
                                ))
                            })?;
                        get_node_inner(db, child_path, &child_node, partial_path)
                    } else {
                        Ok(vec![])
                    }
                }
                Node::Leaf(_) => Ok(vec![]),
            }
        }

        // Fetch node
        if self.root.is_valid() {
            let root_node = self.get_root_node(Default::default())?;
            get_node_inner(self.db.as_ref(), Default::default(), &root_node, path)
        } else {
            Ok(Vec::new())
        }
    }

    pub fn root_node(&self) -> Result<Option<Arc<Node>>, TrieError> {
        if self.root.is_valid() {
            self.root.get_node(self.db.as_ref(), Nibbles::default())
        } else {
            Ok(None)
        }
    }

    /// Creates a new Trie based on a temporary InMemory DB
    pub fn new_temp() -> Self {
        let db = InMemoryTrieDB::new(Default::default());
        Trie::new(Box::new(db))
    }

    /// Creates a new Trie based on a temporary InMemory DB, with a specified root
    ///
    /// This is usually used to create a Trie from a root that was embedded with the rest of the nodes.
    pub fn new_temp_with_root(root: NodeRef) -> Self {
        let db = InMemoryTrieDB::new(Default::default());
        let mut trie = Trie::new(Box::new(db));
        trie.root = root;
        trie
    }

    /// Validates that the Trie isn't missing any nodes expected in the branches
    ///
    /// This is used internally with debug assertions to check the status of the trie
    /// after syncing operations.
    /// Note: this operation validates the hashes because the iterator uses
    /// get_node_checked. We shouldn't downgrade that to the unchecked version
    #[allow(clippy::arithmetic_side_effects)]
    pub fn validate(self) -> Result<(), TrieError> {
        let mut expected_count = if self.root.is_valid() { 1 } else { 0 };
        for (_, node) in self.into_iter() {
            expected_count -= 1;
            match node {
                Node::Branch(branch_node) => {
                    expected_count += branch_node
                        .choices
                        .iter()
                        .filter(|child| child.is_valid())
                        .count();
                }
                Node::Extension(_) => {
                    expected_count += 1;
                }
                Node::Leaf(_) => {}
            }
        }
        if expected_count != 0 {
            return Err(TrieError::Verify(format!(
                "Node count mismatch, expected {expected_count} more"
            )));
        }
        Ok(())
    }

    /// Validate the trie structure in parallel by splitting at the root branch node.
    /// Each of the root's 16 subtrees is validated independently using rayon.
    #[cfg(feature = "std")]
    #[allow(clippy::as_conversions)]
    pub fn validate_parallel(self) -> Result<(), TrieError> {
        use rayon::prelude::*;

        if !self.root.is_valid() {
            return Ok(());
        }

        let db = &*self.db;
        let root_node = self
            .root
            .get_node_checked(db, Nibbles::default())?
            .ok_or_else(|| TrieError::Verify("Root node not found".to_string()))?;

        match &*root_node {
            Node::Branch(branch_node) => {
                let children: Vec<(Nibbles, NodeRef)> = branch_node
                    .choices
                    .iter()
                    .enumerate()
                    .filter(|(_, child)| child.is_valid())
                    .map(|(i, child)| {
                        let path = Nibbles::default().append_new(i as u8);
                        (path, child.clone())
                    })
                    .collect();

                children.par_iter().try_for_each(|(start_path, start_ref)| {
                    validate_subtree(db, start_path.clone(), start_ref.clone())
                })
            }
            _ => {
                // Non-branch root (rare): validate sequentially
                validate_subtree(db, Nibbles::default(), self.root.clone())
            }
        }
    }
}

/// Returns the contiguous subslice of `sorted_paths` whose nibbles starting at `depth`
/// match `prefix`. Because `sorted_paths` is lexicographically sorted and every element
/// already shares the same prefix up to `depth`, matching paths are always contiguous.
#[inline]
#[allow(clippy::indexing_slicing)]
fn matching_prefix_subslice<'a>(
    sorted_paths: &'a [Nibbles],
    depth: usize,
    prefix: &[u8],
) -> &'a [Nibbles] {
    let start = sorted_paths.partition_point(|n| {
        let p = n.as_ref();
        p.len() <= depth || &p[depth..] < prefix
    });
    if start >= sorted_paths.len() {
        return &[];
    }
    let rest = &sorted_paths[start..];
    let len = rest.partition_point(|n| n.as_ref()[depth..].starts_with(prefix));
    &rest[..len]
}

/// Reusable per-thread scratch buffers for [`Trie::prefetch_sorted`].
///
/// Always cleared and capacity-capped via an RAII `Drop` guard so neither normal returns
/// nor panics retain unbounded heap memory on worker threads.
struct PrefetchScratch {
    cur_path: Vec<u8>,
    path_arena: Vec<u8>,
    plain_ranges: Vec<(usize, usize)>,
    expected_ranges: Vec<(usize, usize, H256)>,
}

impl PrefetchScratch {
    const MAX_CUR_PATH_CAP: usize = 256;
    const MAX_ARENA_CAP: usize = 32 * 1024;
    const MAX_RANGES_CAP: usize = 2048;

    const fn new() -> Self {
        Self {
            cur_path: Vec::new(),
            path_arena: Vec::new(),
            plain_ranges: Vec::new(),
            expected_ranges: Vec::new(),
        }
    }

    #[inline]
    fn clear_level(&mut self) {
        self.cur_path.clear();
        self.path_arena.clear();
        self.plain_ranges.clear();
        self.expected_ranges.clear();
    }

    fn reset_and_cap(&mut self) {
        self.clear_level();
        if self.cur_path.capacity() > Self::MAX_CUR_PATH_CAP {
            self.cur_path = Vec::new();
        }
        if self.path_arena.capacity() > Self::MAX_ARENA_CAP {
            self.path_arena = Vec::new();
        }
        if self.plain_ranges.capacity() > Self::MAX_RANGES_CAP {
            self.plain_ranges = Vec::new();
        }
        if self.expected_ranges.capacity() > Self::MAX_RANGES_CAP {
            self.expected_ranges = Vec::new();
        }
    }
}

struct PrefetchScratchGuard<'a>(&'a mut PrefetchScratch);

impl Drop for PrefetchScratchGuard<'_> {
    fn drop(&mut self) {
        self.0.reset_and_cap();
    }
}

#[cfg(feature = "std")]
std::thread_local! {
    static PREFETCH_SCRATCH: core::cell::RefCell<PrefetchScratch> =
        const { core::cell::RefCell::new(PrefetchScratch::new()) };
}

#[inline]
#[allow(clippy::expect_used)]
fn with_prefetch_scratch<R>(f: impl FnOnce(&mut PrefetchScratch) -> R) -> R {
    #[cfg(feature = "std")]
    {
        let mut f = Some(f);
        if let Ok(Some(res)) = PREFETCH_SCRATCH.try_with(|cell| {
            cell.try_borrow_mut().ok().map(|mut borrowed| {
                let guard = PrefetchScratchGuard(&mut borrowed);
                let func = f.take().expect("closure invoked once");
                func(guard.0)
            })
        }) {
            return res;
        }
        let mut local = PrefetchScratch::new();
        let guard = PrefetchScratchGuard(&mut local);
        let func = f.take().expect("closure invoked once");
        func(guard.0)
    }
    #[cfg(not(feature = "std"))]
    {
        let mut local = PrefetchScratch::new();
        let guard = PrefetchScratchGuard(&mut local);
        f(guard.0)
    }
}

enum PrefetchResults {
    Single(Option<Result<Option<Node>, TrieError>>),
    Batch(alloc::vec::IntoIter<Result<Option<Node>, TrieError>>),
}

impl Iterator for PrefetchResults {
    type Item = Result<Option<Node>, TrieError>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Single(opt) => opt.take(),
            Self::Batch(iter) => iter.next(),
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = match self {
            Self::Single(opt) => usize::from(opt.is_some()),
            Self::Batch(iter) => iter.len(),
        };
        (len, Some(len))
    }
}

impl ExactSizeIterator for PrefetchResults {}

/// Immutable BFS-boundary scan used by [`Trie::prefetch_sorted`]: given an
/// already-resolved node and the sorted slice of keys routed to it, records every
/// `NodeRef::Hash` child path into `path_arena` / `out_ranges`, stopping the recursion
/// at the first unresolved node in each branch (already-resolved descendants, if any,
/// are explored further in the same call). Performs zero per-node heap allocations.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing
)]
fn collect_prefetch_targets(
    node: &Node,
    sorted_paths: &[Nibbles],
    cur_path: &mut Vec<u8>,
    path_arena: &mut Vec<u8>,
    out_ranges: &mut Vec<(usize, usize)>,
) {
    match node {
        Node::Branch(branch) => {
            let depth = cur_path.len();
            let mut idx = sorted_paths.partition_point(|n| n.as_ref().len() <= depth);
            while idx < sorted_paths.len() {
                let nibble = sorted_paths[idx].as_ref()[depth];
                let mut end = idx + 1;
                while end < sorted_paths.len() && sorted_paths[end].as_ref()[depth] == nibble {
                    end += 1;
                }
                if nibble < 16 {
                    match &branch.choices[nibble as usize] {
                        NodeRef::Hash(NodeHash::Hashed(_)) => {
                            let start = path_arena.len();
                            path_arena.extend_from_slice(cur_path);
                            path_arena.push(nibble);
                            out_ranges.push((start, path_arena.len()));
                        }
                        NodeRef::Node(child, _) => {
                            cur_path.push(nibble);
                            collect_prefetch_targets(
                                child,
                                &sorted_paths[idx..end],
                                cur_path,
                                path_arena,
                                out_ranges,
                            );
                            cur_path.pop();
                        }
                        // Inline (embedded, no separate disk node) or invalid/empty: nothing to fetch.
                        _ => {}
                    }
                }
                idx = end;
            }
        }
        Node::Extension(ext) => {
            let matched =
                matching_prefix_subslice(sorted_paths, cur_path.len(), ext.prefix.as_ref());
            if matched.is_empty() {
                // No key continues through this prefix: they diverge and will
                // cause the extension to be restructured on insert; nothing
                // to prefetch here.
                return;
            }
            match &ext.child {
                NodeRef::Hash(NodeHash::Hashed(_)) => {
                    let start = path_arena.len();
                    path_arena.extend_from_slice(cur_path);
                    path_arena.extend_from_slice(ext.prefix.as_ref());
                    out_ranges.push((start, path_arena.len()));
                }
                NodeRef::Node(child, _) => {
                    let saved_len = cur_path.len();
                    cur_path.extend_from_slice(ext.prefix.as_ref());
                    collect_prefetch_targets(child, matched, cur_path, path_arena, out_ranges);
                    cur_path.truncate(saved_len);
                }
                _ => {}
            }
        }
        // Terminal: leaves have no children to prefetch.
        Node::Leaf(_) => {}
    }
}

/// Like [`collect_prefetch_targets`], also recording each unresolved child's expected
/// `NodeHash::Hashed` for [`TrieDB::multi_get_decoded_expected_slices`].
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing
)]
fn collect_prefetch_targets_expected(
    node: &Node,
    sorted_paths: &[Nibbles],
    cur_path: &mut Vec<u8>,
    path_arena: &mut Vec<u8>,
    out_ranges: &mut Vec<(usize, usize, H256)>,
) {
    match node {
        Node::Branch(branch) => {
            let depth = cur_path.len();
            let mut idx = sorted_paths.partition_point(|n| n.as_ref().len() <= depth);
            while idx < sorted_paths.len() {
                let nibble = sorted_paths[idx].as_ref()[depth];
                let mut end = idx + 1;
                while end < sorted_paths.len() && sorted_paths[end].as_ref()[depth] == nibble {
                    end += 1;
                }
                if nibble < 16 {
                    match &branch.choices[nibble as usize] {
                        NodeRef::Hash(NodeHash::Hashed(expected)) => {
                            let start = path_arena.len();
                            path_arena.extend_from_slice(cur_path);
                            path_arena.push(nibble);
                            out_ranges.push((start, path_arena.len(), *expected));
                        }
                        NodeRef::Node(child, _) => {
                            cur_path.push(nibble);
                            collect_prefetch_targets_expected(
                                child,
                                &sorted_paths[idx..end],
                                cur_path,
                                path_arena,
                                out_ranges,
                            );
                            cur_path.pop();
                        }
                        _ => {}
                    }
                }
                idx = end;
            }
        }
        Node::Extension(ext) => {
            let matched =
                matching_prefix_subslice(sorted_paths, cur_path.len(), ext.prefix.as_ref());
            if matched.is_empty() {
                return;
            }
            match &ext.child {
                NodeRef::Hash(NodeHash::Hashed(expected)) => {
                    let start = path_arena.len();
                    path_arena.extend_from_slice(cur_path);
                    path_arena.extend_from_slice(ext.prefix.as_ref());
                    out_ranges.push((start, path_arena.len(), *expected));
                }
                NodeRef::Node(child, _) => {
                    let saved_len = cur_path.len();
                    cur_path.extend_from_slice(ext.prefix.as_ref());
                    collect_prefetch_targets_expected(
                        child, matched, cur_path, path_arena, out_ranges,
                    );
                    cur_path.truncate(saved_len);
                }
                _ => {}
            }
        }
        Node::Leaf(_) => {}
    }
}

/// Mutable counterpart to [`collect_prefetch_targets`] used by
/// [`Trie::prefetch_sorted`]: repeats the identical descent/routing so it
/// visits `NodeRef::Hash` children in the exact same order, installing the
/// corresponding (same-order) `multi_get` result into the arena
/// hash-preservingly, exactly as `NodeRef::get_node_mut` installs a single
/// resolved node. On a `None`/empty result the ref is left untouched (absent
/// path); the subsequent `insert` will create it.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing
)]
fn install_prefetch_targets<I>(
    node: &mut Node,
    depth: usize,
    sorted_paths: &[Nibbles],
    results: &mut I,
    installed: &mut usize,
) -> Result<(), TrieError>
where
    I: ExactSizeIterator<Item = Result<Option<Node>, TrieError>>,
{
    if results.len() == 0 {
        return Ok(());
    }
    match node {
        Node::Branch(branch) => {
            let mut idx = sorted_paths.partition_point(|n| n.as_ref().len() <= depth);
            while idx < sorted_paths.len() && results.len() > 0 {
                let nibble = sorted_paths[idx].as_ref()[depth];
                let mut end = idx + 1;
                while end < sorted_paths.len() && sorted_paths[end].as_ref()[depth] == nibble {
                    end += 1;
                }
                if nibble < 16 {
                    let slot = &mut branch.choices[nibble as usize];
                    match slot {
                        NodeRef::Hash(hash @ NodeHash::Hashed(_)) => {
                            let hash = *hash;
                            let decoded = results.next().ok_or_else(|| {
                                TrieError::DbError(anyhow::anyhow!(
                                    "prefetch_sorted: multi_get returned fewer results than requested"
                                ))
                            })??;
                            if let Some(decoded) = decoded {
                                *slot = NodeRef::Node(Arc::new(decoded), OnceLock::from(hash));
                                *installed += 1;
                            }
                        }
                        NodeRef::Node(child, _) => {
                            let child_mut = Arc::make_mut(child);
                            install_prefetch_targets(
                                child_mut,
                                depth + 1,
                                &sorted_paths[idx..end],
                                results,
                                installed,
                            )?;
                        }
                        _ => {}
                    }
                }
                idx = end;
            }
        }
        Node::Extension(ext) => {
            let matched = matching_prefix_subslice(sorted_paths, depth, ext.prefix.as_ref());
            if matched.is_empty() {
                return Ok(());
            }
            let next_depth = depth + ext.prefix.len();
            let slot = &mut ext.child;
            match slot {
                NodeRef::Hash(hash @ NodeHash::Hashed(_)) => {
                    let hash = *hash;
                    let decoded = results.next().ok_or_else(|| {
                        TrieError::DbError(anyhow::anyhow!(
                            "prefetch_sorted: multi_get returned fewer results than requested"
                        ))
                    })??;
                    if let Some(decoded) = decoded {
                        *slot = NodeRef::Node(Arc::new(decoded), OnceLock::from(hash));
                        *installed += 1;
                    }
                }
                NodeRef::Node(child, _) => {
                    let child_mut = Arc::make_mut(child);
                    install_prefetch_targets(child_mut, next_depth, matched, results, installed)?;
                }
                _ => {}
            }
        }
        Node::Leaf(_) => {}
    }
    Ok(())
}

/// Validate a subtree rooted at `start_ref`, checking that all referenced nodes exist
/// and their hashes match.
#[cfg(feature = "std")]
#[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
fn validate_subtree(
    db: &dyn TrieDB,
    start_path: Nibbles,
    start_ref: NodeRef,
) -> Result<(), TrieError> {
    let mut expected_count: isize = 1;
    let mut stack = vec![(start_path, start_ref)];

    while let Some((path, node_ref)) = stack.pop() {
        let node = node_ref
            .get_node_checked(db, path.clone())?
            .ok_or_else(|| TrieError::Verify(format!("Missing node at path {path:?}")))?;

        expected_count -= 1;
        match &*node {
            Node::Branch(branch) => {
                for (choice, child) in branch.choices.iter().enumerate().rev() {
                    if child.is_valid() {
                        expected_count += 1;
                        stack.push((path.append_new(choice as u8), child.clone()));
                    }
                }
            }
            Node::Extension(ext) => {
                expected_count += 1;
                stack.push((path.concat(&ext.prefix), ext.child.clone()));
            }
            Node::Leaf(_) => {}
        }
    }

    if expected_count != 0 {
        return Err(TrieError::Verify(format!(
            "Node count mismatch in subtree, expected {expected_count} more"
        )));
    }
    Ok(())
}

impl IntoIterator for Trie {
    type Item = (Nibbles, Node);

    type IntoIter = TrieIterator;

    fn into_iter(self) -> Self::IntoIter {
        TrieIterator::new(self)
    }
}

pub struct ProofTrie(Trie);

impl ProofTrie {
    pub fn insert(
        &mut self,
        partial_path: Nibbles,
        external_ref: NodeHash,
    ) -> Result<(), TrieError> {
        if self.0.root.is_valid() {
            // If the trie is not empty, call the root node's insertion logic.
            self.0
                .root
                .get_node_mut(self.0.db.as_ref(), Nibbles::default())?
                .ok_or_else(|| {
                    TrieError::InconsistentTree(Box::new(InconsistentTreeError::RootNotFoundNoHash))
                })?
                .insert(self.0.db.as_ref(), partial_path, external_ref)?;
            self.0.root.clear_hash();
        } else {
            self.0.root = external_ref.into();
        };

        Ok(())
    }

    pub fn hash(&self, crypto: &(impl Crypto + ?Sized)) -> H256 {
        self.0.hash_no_commit(crypto)
    }
}

impl From<Trie> for ProofTrie {
    fn from(value: Trie) -> Self {
        Self(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_crypto::keccak::keccak_hash;

    /// A 32-byte key starting with `prefix`.
    fn key(prefix: [u8; 2]) -> H256 {
        let mut key = [0; 32];
        key[..2].copy_from_slice(&prefix);
        H256(key)
    }

    /// The answer of a hostile peer to a range from 0x15.. in a trie with the keys 0x12.. and
    /// 0x70..: made-up `keys`. The leaf of 0x12.. hangs from nibble 1 and lies before the start,
    /// so the proof names it by its hash at a path that the keys 0x15.. also go through.
    fn verify_range_with_keys_through_an_external_hash(keys: &[H256]) -> Result<bool, TrieError> {
        let start = key([0x15, 0]);
        let mut trie = Trie::new_temp();
        for key in [[0x12, 0], [0x70, 0]].map(key) {
            trie.insert(key.0.to_vec(), vec![0xab; 40]).expect("insert");
        }
        let root = trie.hash_no_commit(&NativeCrypto);
        let mut proof = trie.get_proof(&start.0).expect("proof");
        proof.extend(trie.get_proof(&key([0x70, 0]).0).expect("proof"));
        let values = vec![vec![0xab; 40]; keys.len()];
        verify_range(root, &start, keys, &values, &proof)
    }

    /// The hash named by the proof lands inside the leaf of a key, inside the extension shared by
    /// two keys, or on the child of a branch.
    #[test]
    fn range_with_keys_through_an_external_hash_is_rejected() {
        let keys = [key([0x15, 0x34]), key([0x15, 0x35]), key([0x70, 0])];
        for keys in [&keys[..1], &keys[..2], &keys[1..]] {
            assert!(
                matches!(
                    verify_range_with_keys_through_an_external_hash(keys),
                    Err(TrieError::Verify(_))
                ),
                "{keys:?}"
            );
        }
        // Without them, the range is the one that the trie holds from the start on.
        let keys = [key([0x70, 0])];
        assert!(!verify_range_with_keys_through_an_external_hash(&keys).expect("honest range"));
    }

    /// A partial path names a node by its canonical compact encoding, and the empty slice names
    /// the root. Any other encoding is an error, not another node.
    #[test]
    fn get_node_rejects_a_path_that_is_not_a_hex_prefix_encoding() {
        let mut trie = Trie::new_temp();
        for key in [[0x12, 0], [0x19, 0], [0x60, 0]].map(key) {
            trie.insert(key.0.to_vec(), vec![0xab; 40]).expect("insert");
        }
        trie.hash_no_commit(&NativeCrypto);
        let proof = trie.get_proof(&key([0x19, 0]).0).expect("proof");
        // The root, the branch under nibble 1 and the leaf of 0x19..
        assert_eq!(trie.get_node(&vec![]).expect("root"), proof[0]);
        assert_eq!(trie.get_node(&vec![0x00]).expect("root"), proof[0]);
        assert_eq!(trie.get_node(&vec![0x11]).expect("branch"), proof[1]);
        assert_eq!(trie.get_node(&vec![0x00, 0x19]).expect("leaf"), proof[2]);
        for path in [
            // A first nibble above 3.
            &[0x40][..],
            &[0x51],
            &[0xf0, 0x19],
            // An even path whose padding nibble is not 0.
            &[0x01],
            &[0x0f, 0x19],
            &[0x21, 0x19],
        ] {
            assert!(
                matches!(trie.get_node(&path.to_vec()), Err(TrieError::RLPDecode(_))),
                "{path:02x?}"
            );
        }
    }

    /// Nodes 62, 63 and 64 nibbles deep have compact paths of 32, 32 and 33 bytes. A lookup by
    /// compact path finds them, while [`Trie::get_node`] reads 32 bytes as a key and handles no
    /// more than that.
    #[test]
    fn get_node_by_compact_path_reaches_the_deepest_nodes() {
        // The keys part at their last two nibbles: a branch 62 nibbles deep holds a leaf and
        // another branch, 63 nibbles deep, whose two leaves have no nibble left.
        let keys = [0x10, 0x11, 0x20].map(|last| {
            let mut key = vec![0x15; 32];
            key[31] = last;
            key
        });
        let mut trie = Trie::new_temp();
        for key in &keys {
            trie.insert(key.clone(), vec![key[31]; 40]).expect("insert");
        }
        trie.hash_no_commit(&NativeCrypto);
        // The root, the branch 62 nibbles deep, and what is below it on the way to the key.
        let proofs = [&keys[0], &keys[1], &keys[2]].map(|key| trie.get_proof(key).expect("proof"));
        assert_eq!(proofs.each_ref().map(Vec::len), [4, 4, 3]);

        for (proof, key) in proofs.iter().zip(&keys) {
            let nibbles = Nibbles::from_raw(key, false);
            for (depth, node) in [0, 62, 63, 64].into_iter().zip(proof) {
                let path = nibbles.slice(0, depth).encode_compact();
                assert_eq!(path.len(), depth / 2 + 1);
                let found = trie
                    .get_node_by_compact_path(&path)
                    .expect("canonical path");
                assert_eq!(&found, node, "{depth} nibbles of {key:02x?}");
                if depth > 0 {
                    assert_ne!(&trie.get_node(&path).expect("no error"), node);
                }
            }
        }

        // The root again, and paths without a node: past a leaf, and off the trie.
        assert_eq!(
            trie.get_node_by_compact_path(&[]).expect("root"),
            proofs[0][0]
        );
        for path in [
            Nibbles::from_raw(&keys[2], false),
            Nibbles::from_raw(&[0x15; 32], false),
        ] {
            let node = trie.get_node_by_compact_path(&path.encode_compact());
            assert!(node.expect("canonical path").is_empty(), "{path:?}");
        }
        // 32 and 33 bytes that are no compact encoding.
        for path in [&[0x40; 32][..], &[0x01; 32], &[0x40; 33]] {
            assert!(
                matches!(
                    trie.get_node_by_compact_path(path),
                    Err(TrieError::RLPDecode(_))
                ),
                "{path:02x?}"
            );
        }
    }

    /// A path of 64 nibbles is looked up, and one of 65 or more is refused by its length alone:
    /// one that is no compact encoding either is refused for the same reason, so nothing of it
    /// was decoded.
    #[test]
    fn get_node_by_compact_path_refuses_a_path_longer_than_a_key() {
        let mut trie = Trie::new_temp();
        trie.insert(vec![0x15; 32], vec![1; 40]).expect("insert");
        let compact = |flags: u8, len: usize| {
            let mut path = vec![0x15; len];
            path[0] = flags;
            path
        };
        // 64 nibbles, and 63.
        for path in [compact(0x00, 33), compact(0x11, 32)] {
            assert!(trie.get_node_by_compact_path(&path).is_ok(), "{path:02x?}");
        }
        // 65 nibbles, 66, and far more, with every flag and with none that exists.
        let too_long = [(0x11, 33), (0x31, 33), (0x00, 34), (0x20, 34)]
            .into_iter()
            .chain([0x00, 0x11, 0x20, 0x31, 0x40, 0xff].map(|flags| (flags, 1024)));
        for (flags, len) in too_long {
            let result = trie.get_node_by_compact_path(&compact(flags, len));
            assert!(
                matches!(
                    result,
                    Err(TrieError::RLPDecode(RLPDecodeError::InvalidLength))
                ),
                "{flags:#x}, {len} bytes: {result:?}"
            );
        }
    }

    /// A root that leaves the database between two reads, as when it is pruned, leaves a
    /// proof that cannot be complete.
    #[test]
    fn get_proofs_of_a_root_that_vanishes_is_an_error() {
        struct RootOnce {
            root: Vec<u8>,
            read: core::sync::atomic::AtomicBool,
        }
        impl TrieDB for RootOnce {
            fn get(&self, _key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
                let read = self.read.swap(true, core::sync::atomic::Ordering::Relaxed);
                Ok((!read).then(|| self.root.clone()))
            }
            fn put_batch(&self, _key_values: Vec<TrieNode>) -> Result<(), TrieError> {
                Ok(())
            }
        }
        let mut trie = Trie::new_temp();
        trie.insert(vec![0x11; 32], vec![0xab; 40]).expect("insert");
        let root_hash = trie.hash_no_commit(&NativeCrypto);
        let db = RootOnce {
            root: trie
                .get_root_node(Nibbles::default())
                .expect("root")
                .encode_to_vec(),
            read: Default::default(),
        };
        let trie = Trie::open(Box::new(db), root_hash);
        assert!(matches!(
            trie.get_proofs(&[vec![0x11; 32]]),
            Err(TrieError::InconsistentTree(_))
        ));
    }

    // Pins the hardcoded `EMPTY_TRIE_HASH` to `keccak256(RLP_NULL)` so a typo in the
    // byte literal can't silently diverge from the computed value.
    #[test]
    fn empty_trie_hash_matches_keccak() {
        assert_eq!(EMPTY_TRIE_HASH, H256(keccak_hash([RLP_NULL])));
    }

    mod embedded_key_length {
        use super::*;
        use crate::node::{BranchNode, ExtensionNode};

        /// A leaf spelling `path_nibbles` key nibbles. A 32-byte value keeps
        /// the encoding at 32 bytes or more, so a parent references it by hash;
        /// a 1-byte value keeps a short leaf under 32 bytes, so a parent stores
        /// it inline.
        fn leaf(path_nibbles: usize, value_len: usize) -> Node {
            let mut partial = vec![0; path_nibbles];
            partial.push(16);
            LeafNode {
                partial: Nibbles::from_hex(partial),
                value: vec![1; value_len],
            }
            .into()
        }

        /// A branch holding `child` in its first two slots, since a branch
        /// needs at least two children.
        fn branch_over(child: &Node) -> Node {
            let mut choices: [NodeRef; 16] = Default::default();
            choices[0] = child.compute_hash(&NativeCrypto).into();
            choices[1] = child.compute_hash(&NativeCrypto).into();
            BranchNode {
                choices,
                value: vec![],
            }
            .into()
        }

        fn extension_over(prefix_nibbles: usize, child: &Node) -> Node {
            ExtensionNode {
                prefix: Nibbles::from_hex(vec![0; prefix_nibbles]),
                child: child.compute_hash(&NativeCrypto).into(),
            }
            .into()
        }

        /// Embeds `root` out of a witness-style map holding it and `rest`, each
        /// decoded from its encoding and keyed by the hash of that encoding.
        fn embed(root: &Node, rest: &[&Node], key_nibbles: usize) -> Result<NodeRef, TrieError> {
            let mut nodes = FxHashMap::default();
            for node in core::iter::once(root).chain(rest.iter().copied()) {
                let encoded = node.encode_to_vec();
                nodes.insert(
                    H256(keccak_hash(&encoded)),
                    Node::decode(&encoded).expect("node decodes"),
                );
            }
            let root_hash = H256(keccak_hash(root.encode_to_vec()));
            Trie::get_embedded_root_committed(&nodes, root_hash, &NativeCrypto, key_nibbles)
        }

        #[test]
        fn leaf_paths_must_end_at_the_key_length() {
            assert!(embed(&leaf(64, 32), &[], 64).is_ok());
            assert!(embed(&leaf(63, 32), &[], 64).is_err());
            assert!(embed(&leaf(67, 32), &[], 64).is_err());
        }

        #[test]
        fn branches_and_extensions_consume_key_nibbles() {
            let fits = leaf(63, 32);
            assert!(embed(&branch_over(&fits), &[&fits], 64).is_ok());
            let too_long = leaf(64, 32);
            assert!(embed(&branch_over(&too_long), &[&too_long], 64).is_err());

            let fits = leaf(60, 32);
            let below = branch_over(&fits);
            assert!(embed(&extension_over(3, &below), &[&below, &fits], 64).is_ok());
            let too_long = leaf(61, 32);
            let below = branch_over(&too_long);
            assert!(embed(&extension_over(3, &below), &[&below, &too_long], 64).is_err());
            let empty = leaf(0, 32);
            assert!(embed(&extension_over(64, &empty), &[&empty], 64).is_err());

            // With 1-nibble keys the inner branch has no nibble left to branch on.
            let bottom = leaf(0, 32);
            let inner = branch_over(&bottom);
            assert!(embed(&branch_over(&inner), &[&inner, &bottom], 1).is_err());
        }

        /// Inline children never appear in the witness on their own, so they
        /// take a separate path through the check.
        #[test]
        fn inline_children_are_checked() {
            let root = branch_over(&leaf(3, 1));
            let embedded = embed(&root, &[], 4).expect("a 4-nibble path fits");
            let NodeRef::Node(node, _) = embedded else {
                panic!("root was not embedded");
            };
            let Node::Branch(branch) = &*node else {
                panic!("root is not a branch");
            };
            assert!(
                matches!(branch.choices[0], NodeRef::Hash(NodeHash::Inline(_))),
                "the test needs the leaf stored inline"
            );
            assert!(embed(&branch_over(&leaf(4, 1)), &[], 4).is_err());

            // An inline branch holding an inline leaf.
            assert!(embed(&branch_over(&branch_over(&leaf(2, 1))), &[], 4).is_ok());
            assert!(embed(&branch_over(&branch_over(&leaf(3, 1))), &[], 4).is_err());
        }

        /// 64 branches, each with the next one in all 16 slots, are 65 nodes
        /// that stand for a trie with 16^64 leaves.
        #[test]
        fn exponential_node_sharing_is_rejected() {
            let mut nodes = vec![leaf(0, 32)];
            for _ in 0..64 {
                let child = nodes[nodes.len() - 1].compute_hash(&NativeCrypto);
                let choices = core::array::from_fn(|_| child.into());
                let value = vec![];
                nodes.push(BranchNode { choices, value }.into());
            }
            let (root, rest) = nodes.split_last().expect("has nodes");
            let rest: Vec<&Node> = rest.iter().collect();
            assert!(matches!(
                embed(root, &rest, 64),
                Err(TrieError::MalformedNode(
                    "node is shared between key positions"
                ))
            ));
        }

        /// Embeds `root` with the given cache, from a node map that holds
        /// `rest` too.
        fn embed_cached(
            nodes: &FxHashMap<H256, Node>,
            root: &Node,
            key_nibbles: usize,
            cache: &mut EmbeddedNodeCache,
        ) -> Result<NodeRef, TrieError> {
            let root_hash = H256(keccak_hash(root.encode_to_vec()));
            Trie::get_embedded_root_committed_cached(
                nodes,
                root_hash,
                &NativeCrypto,
                key_nibbles,
                cache,
            )
        }

        fn node_map(nodes: &[&Node]) -> FxHashMap<H256, Node> {
            nodes
                .iter()
                .map(|node| {
                    let encoded = node.encode_to_vec();
                    (
                        H256(keccak_hash(&encoded)),
                        Node::decode(&encoded).expect("node decodes"),
                    )
                })
                .collect()
        }

        /// A second trie that names the same root gets the nodes the first one
        /// embedded, instead of a copy.
        #[test]
        fn cached_embedding_reuses_nodes() {
            let below = branch_over(&leaf(62, 32));
            let root = branch_over(&below);
            let nodes = node_map(&[&root, &below, &leaf(62, 32)]);
            let mut cache = EmbeddedNodeCache::default();
            let (NodeRef::Node(first, _), NodeRef::Node(second, _)) = (
                embed_cached(&nodes, &below, 63, &mut cache).expect("embedded"),
                embed_cached(&nodes, &below, 63, &mut cache).expect("embedded"),
            ) else {
                panic!("roots were not embedded");
            };
            assert!(Arc::ptr_eq(&first, &second));
        }

        /// A reused node uses up as many visits as embedding it did, so the
        /// cache doesn't let a call embed more than it could without it.
        #[test]
        fn cached_nodes_still_count_towards_the_limit() {
            let below = branch_over(&leaf(62, 32));
            let root = branch_over(&below);
            let nodes = node_map(&[&root, &below, &leaf(62, 32)]);
            let mut cache = EmbeddedNodeCache::default();
            embed_cached(&nodes, &below, 63, &mut cache).expect("one shared leaf is allowed");
            assert!(matches!(
                embed_cached(&nodes, &root, 64, &mut cache),
                Err(TrieError::MalformedNode(
                    "node is shared between key positions"
                ))
            ));
        }

        /// A real trie shares no nodes, so its full witness embeds whole.
        #[test]
        fn complete_witness_is_embedded() {
            let mut trie = Trie::new_temp();
            for i in 0u32..500 {
                let key = keccak_hash(i.to_be_bytes());
                trie.insert(key.to_vec(), vec![1; 40]).expect("insert");
            }
            let root = trie.get_root_node(Nibbles::default()).expect("root");
            let mut encoded = vec![];
            root.encode_subtrie(&mut encoded).expect("encode");
            let nodes: Vec<Node> = encoded
                .iter()
                .map(|node| Node::decode(node).expect("node decodes"))
                .collect();
            // `encode_subtrie` puts the root last.
            let (root, rest) = nodes.split_last().expect("has nodes");
            let rest: Vec<&Node> = rest.iter().collect();

            let embedded = embed(root, &rest, 64).expect("a real trie is embedded");
            let NodeRef::Node(embedded, _) = embedded else {
                panic!("root was not embedded");
            };
            let mut reencoded = vec![];
            embedded.encode_subtrie(&mut reencoded).expect("encode");
            assert_eq!(reencoded, encoded);
        }
    }

    #[cfg(feature = "std")]
    #[test]
    fn shared_uncommitted_root_commits_to_independent_dbs() {
        let mut base = Trie::new_temp();
        let keys: Vec<[u8; 32]> = (0u8..32)
            .map(|i| {
                let mut k = [0u8; 32];
                k[0] = (i & 0x0f) << 4 | (i >> 4);
                k[31] = i;
                k
            })
            .collect();
        for (i, key) in keys.iter().enumerate() {
            base.insert(key.to_vec(), vec![i as u8; 40]).unwrap();
        }

        // Clone the uncommitted root into two tries backed by separate DBs.
        let map1 = Default::default();
        let map2 = Default::default();
        let mut t1 = Trie {
            db: Box::new(InMemoryTrieDB::new(Arc::clone(&map1))),
            root: base.root.clone(),
            pending_removal: Default::default(),
            pending_removal_peak_cap: 0,
            dirty: Default::default(),
        };
        let mut t2 = Trie {
            db: Box::new(InMemoryTrieDB::new(Arc::clone(&map2))),
            root: base.root.clone(),
            pending_removal: Default::default(),
            pending_removal_peak_cap: 0,
            dirty: Default::default(),
        };

        let root1 = t1.hash(&NativeCrypto).unwrap();
        let root2 = t2.hash(&NativeCrypto).unwrap();
        assert_eq!(root1, root2);

        // Both DBs must contain every node required to reopen and read all keys.
        let reopen1 = Trie::open(Box::new(InMemoryTrieDB::new(map1)), root1);
        let reopen2 = Trie::open(Box::new(InMemoryTrieDB::new(map2)), root2);
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(reopen1.get(key).unwrap(), Some(vec![i as u8; 40]));
            assert_eq!(reopen2.get(key).unwrap(), Some(vec![i as u8; 40]));
        }
    }

    #[cfg(feature = "std")]
    #[test]
    fn parallel_branch_bucket_update_commits_and_invalidates_on_error() {
        let map = Default::default();
        let mut trie = Trie::new(Box::new(InMemoryTrieDB::new(Arc::clone(&map))));
        for i in 0u8..32 {
            let mut k = [0u8; 32];
            k[0] = (i & 0x0f) << 4 | (i >> 4);
            k[31] = i;
            trie.insert(k.to_vec(), vec![1u8; 40]).unwrap();
        }
        let initial_root = trie.hash(&NativeCrypto).unwrap();

        // Update via try_update_branch_buckets_parallel, then commit and reopen from DB.
        let entries: Vec<([u8; 32], u8)> = (0u8..32)
            .map(|i| {
                let mut k = [0u8; 32];
                k[0] = (i & 0x0f) << 4 | (i >> 4);
                k[31] = i;
                (k, i.wrapping_add(10))
            })
            .collect();
        assert!(trie.can_update_branch_buckets_parallel().unwrap());
        let applied = trie
            .try_update_branch_buckets_parallel(&entries, &NativeCrypto, |_old, &val| {
                Ok::<Vec<u8>, TrieError>(vec![val; 40])
            })
            .unwrap();
        assert!(applied);
        let updated_root = trie.hash(&NativeCrypto).unwrap();
        assert_ne!(updated_root, initial_root);

        let reopened = Trie::open(Box::new(InMemoryTrieDB::new(map)), updated_root);
        for (k, val) in &entries {
            assert_eq!(reopened.get(k).unwrap(), Some(vec![*val; 40]));
        }

        // Now trigger an error after mutating an earlier entry in the same bucket;
        // the cached root hash must be invalidated so hash_no_commit reflects the mutation.
        let mut k_a = [0u8; 32];
        k_a[0] = 0x10;
        k_a[31] = 1;
        let mut k_b = [0u8; 32];
        k_b[0] = 0x11;
        k_b[31] = 2;
        let failing = vec![(k_a, false), (k_b, true)];
        let res =
            trie.try_update_branch_buckets_parallel(&failing, &NativeCrypto, |_old, &fail| {
                if fail {
                    Err(TrieError::LockError)
                } else {
                    Ok(vec![0xAB; 40])
                }
            });
        assert!(res.is_err());
        assert_ne!(trie.hash_no_commit(&NativeCrypto), updated_root);
    }

    #[cfg(feature = "std")]
    #[test]
    fn remove_prefix_key_from_reopened_branch_with_persisted_child() {
        let map = Default::default();
        let mut trie = Trie::new(Box::new(InMemoryTrieDB::new(Arc::clone(&map))));
        // Insert a prefix key and a longer key sharing that prefix so a BranchNode holds
        // a value AND a single child; make the child value large so it is hashed (not inline).
        trie.insert(vec![0x12], vec![0xAA; 40]).unwrap();
        trie.insert(vec![0x12, 0x34, 0x56], vec![0xBB; 40]).unwrap();
        let root = trie.hash(&NativeCrypto).unwrap();

        // Reopen from DB so the child is a `NodeRef::Hash(Hashed)` and remove the prefix key.
        let mut reopened = Trie::open(Box::new(InMemoryTrieDB::new(map)), root);
        assert_eq!(reopened.remove(&[0x12]).unwrap(), Some(vec![0xAA; 40]));
        assert_eq!(reopened.get(&[0x12]).unwrap(), None);
        assert_eq!(
            reopened.get(&[0x12, 0x34, 0x56]).unwrap(),
            Some(vec![0xBB; 40])
        );
    }

    #[cfg(feature = "std")]
    #[test]
    fn into_nodes_for_drop_releases_db_synchronously() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct SentinelTrieDB {
            dropped: Arc<AtomicBool>,
        }

        impl Drop for SentinelTrieDB {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
            }
        }

        impl TrieDB for SentinelTrieDB {
            fn get(&self, _key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
                Ok(None)
            }

            fn put_batch(&self, _key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
                Ok(())
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        let mut trie = Trie::new(Box::new(SentinelTrieDB {
            dropped: Arc::clone(&dropped),
        }));
        trie.insert(vec![0x01, 0x02], vec![0xAA; 40]).unwrap();
        assert!(!dropped.load(Ordering::SeqCst));

        let deferred = trie.into_nodes_for_drop();
        assert!(
            dropped.load(Ordering::SeqCst),
            "Trie::into_nodes_for_drop must drop the backing TrieDB inline"
        );
        assert!(deferred.has_root());
        let resident = deferred
            .estimated_bytes_bounded(usize::MAX)
            .expect("small in-memory trie must fit unbounded estimate");
        assert!(resident > 0);
        assert_eq!(
            deferred.estimated_bytes_bounded(resident - 1),
            None,
            "bounded resident estimator must short-circuit when tree exceeds budget"
        );
        drop(deferred);

        // Temporary trie (`Trie::new_temp`, where `dirty` stays empty) must still report its
        // full resident node size accurately.
        let mut temp = Trie::new_temp();
        for i in 0u8..32 {
            temp.insert(vec![i, i.wrapping_mul(7)], vec![i; 64])
                .unwrap();
        }
        let temp_deferred = temp.into_nodes_for_drop();
        let temp_bytes = temp_deferred.estimated_bytes_bounded(usize::MAX).unwrap();
        assert!(
            temp_bytes >= 32 * 64,
            "temp trie with empty dirty set must still charge resident nodes"
        );
    }

    #[test]
    fn node_ref_root_self_and_deep_spill_bytes_match_bounded_estimator() {
        assert_eq!(NodeRef::default().root_self_in_memory_bytes(), Some(0));

        // Single-leaf trie: `root_self_in_memory_bytes` equals full resident tree bytes.
        let mut single = Trie::new_temp();
        single.insert(vec![0x11, 0x22], vec![0xAB; 48]).unwrap();
        let self_bytes = single.root.root_self_in_memory_bytes().unwrap();
        assert!(self_bytes > 0);
        assert_eq!(
            single.root.estimated_in_memory_bytes_bounded(usize::MAX),
            Some(self_bytes)
        );
        assert_eq!(
            single
                .root
                .estimated_in_memory_bytes_bounded(self_bytes - 1),
            None
        );

        // Deep branching trie (6 levels of full 16-way branches along the highest-nibble spine
        // `0xFF`) whose LIFO DFS traversal pushes children `0..=15` and immediately pops child `15`
        // at each level, genuinely spilling past the 64-slot inline buffer (6 * 15 = 90 > 64),
        // verified against an independent recursive reference sum.
        let mut deep = Trie::new_temp();
        for level in 0usize..6 {
            for nib in 0u8..16 {
                let mut key = [0xFFu8; 8];
                key[level] = (nib << 4) | 0x0F;
                key[7] = (level as u8) ^ nib;
                deep.insert(key.to_vec(), vec![nib; 32]).unwrap();
            }
        }
        fn ref_sum_and_lifo_peak_stack(node_ref: &NodeRef) -> (usize, usize, usize) {
            fn walk(node_ref: &NodeRef, pending_on_stack: usize) -> (usize, usize, usize) {
                let NodeRef::Node(node, _) = node_ref else {
                    return (0, 0, pending_on_stack);
                };
                let self_bytes = node_ref.root_self_in_memory_bytes().unwrap();
                match node.as_ref() {
                    Node::Leaf(_) => (self_bytes, 1, pending_on_stack),
                    Node::Extension(ext) => {
                        let (b, c, m) = walk(&ext.child, pending_on_stack);
                        (self_bytes + b, 1 + c, m)
                    }
                    Node::Branch(branch) => {
                        let children: Vec<&NodeRef> = branch
                            .choices
                            .iter()
                            .filter(|c| matches!(c, NodeRef::Node(_, _)))
                            .collect();
                        let mut sum_b = self_bytes;
                        let mut sum_c = 1usize;
                        let mut max_s = pending_on_stack + children.len();
                        // `estimated_in_memory_bytes_bounded` pushes `choices[0..16]` in ascending
                        // order and pops LIFO, so child `idx` runs while `0..idx` remain stacked.
                        for (idx, child) in children.iter().enumerate().rev() {
                            let (b, c, m) = walk(child, pending_on_stack + idx);
                            sum_b += b;
                            sum_c += c;
                            max_s = max_s.max(m);
                        }
                        (sum_b, sum_c, max_s)
                    }
                }
            }
            walk(node_ref, 0)
        }
        let (expected_deep_bytes, deep_node_count, max_stack_depth) =
            ref_sum_and_lifo_peak_stack(&deep.root);
        assert!(
            max_stack_depth > 64,
            "fixture must exceed 64-slot inline stack (got {max_stack_depth})"
        );
        let deep_root_self = deep.root.root_self_in_memory_bytes().unwrap();
        assert_eq!(
            deep.root.estimated_in_memory_bytes_bounded(usize::MAX),
            Some(expected_deep_bytes)
        );
        assert_eq!(
            deep.root
                .estimated_in_memory_bytes_bounded(expected_deep_bytes),
            Some(expected_deep_bytes)
        );
        assert_eq!(
            deep.root
                .estimated_in_memory_bytes_bounded(expected_deep_bytes - 1),
            None
        );
        // Node-budgeted helper stops cleanly when node count exceeds `max_nodes`.
        assert_eq!(
            deep.root
                .estimated_in_memory_bytes_bounded_nodes(usize::MAX, deep_node_count),
            Some(expected_deep_bytes)
        );
        assert_eq!(
            deep.root
                .estimated_in_memory_bytes_bounded_nodes(usize::MAX, deep_node_count - 1),
            None
        );

        // `DeferredTrieNodes::estimated_bytes_bounded` accounts for root self-bytes alongside
        // path-set tables and short-circuits at `resident - 1`.
        let deferred = deep.into_nodes_for_drop();
        let resident = deferred.estimated_bytes_bounded(usize::MAX).unwrap();
        assert!(resident >= expected_deep_bytes);
        assert_eq!(deferred.estimated_bytes_bounded(resident - 1), None);
        assert_eq!(
            deferred.estimated_bytes_bounded(deep_root_self.saturating_sub(1)),
            None
        );
    }

    #[cfg(feature = "std")]
    #[test]
    fn prefetch_sorted_single_target_batch_spill_and_scratch_panic_safety() {
        use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::panic::{AssertUnwindSafe, catch_unwind};

        struct CountingDb {
            inner: InMemoryTrieDB,
            single_calls: AtomicUsize,
            batch_calls: AtomicUsize,
            max_batch_len: AtomicUsize,
            fail_reads: AtomicBool,
            panic_on_batch: bool,
        }

        impl TrieDB for CountingDb {
            fn get(&self, key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
                assert!(
                    !self.fail_reads.load(Ordering::Relaxed),
                    "unexpected backend fallback via get()"
                );
                self.inner.get(key)
            }
            fn get_decoded(&self, key: &[u8]) -> Result<Option<Node>, TrieError> {
                assert!(
                    !self.fail_reads.load(Ordering::Relaxed),
                    "unexpected backend fallback via get_decoded()"
                );
                self.single_calls.fetch_add(1, Ordering::Relaxed);
                self.inner.get_decoded(key)
            }
            fn multi_get_decoded_slices(
                &self,
                keys: &[&[u8]],
            ) -> Vec<Result<Option<Node>, TrieError>> {
                assert!(
                    !self.fail_reads.load(Ordering::Relaxed),
                    "unexpected backend fallback via multi_get_decoded_slices()"
                );
                self.batch_calls.fetch_add(1, Ordering::Relaxed);
                self.max_batch_len.fetch_max(keys.len(), Ordering::Relaxed);
                if self.panic_on_batch {
                    panic!("simulated backend panic inside multi_get_decoded_slices");
                }
                keys.iter().map(|k| self.inner.get_decoded(k)).collect()
            }
            fn put_batch(&self, key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
                self.inner.put_batch(key_values)
            }
        }

        // Build a trie with 96 distinct keys across all 16 root buckets (6 second-nibble children
        // per bucket) so level-2 prefetch spills past the 64-entry stack batch limit.
        let map = Arc::new(std::sync::Mutex::new(BTreeMap::new()));
        let mut seed_trie = Trie::new(Box::new(InMemoryTrieDB::new(Arc::clone(&map))));
        let mut all_paths = Vec::new();
        let mut expected_entries = Vec::new();
        for i in 0u16..96 {
            let mut key = [0u8; 32];
            key[0] = ((i % 16) << 4) as u8 | ((i / 16) as u8 & 0x0f);
            key[1] = (i.wrapping_mul(37)) as u8;
            key[31] = (i as u8).wrapping_mul(13);
            let value = vec![i as u8; 40];
            seed_trie.insert(key.to_vec(), value.clone()).unwrap();
            all_paths.push(Nibbles::from_bytes(&key));
            expected_entries.push((key, value));
        }
        all_paths.sort_unstable();
        let nodes = seed_trie.commit_without_storing_sequential(&NativeCrypto);
        InMemoryTrieDB::new(Arc::clone(&map))
            .put_batch(nodes)
            .unwrap();
        let root_hash = seed_trie.hash_no_commit_sequential(&NativeCrypto);

        // 1. Single-key prefetch must use `get_decoded` (0 batch calls) and resolve cleanly.
        let single_db = Arc::new(CountingDb {
            inner: InMemoryTrieDB::new(Arc::clone(&map)),
            single_calls: AtomicUsize::new(0),
            batch_calls: AtomicUsize::new(0),
            max_batch_len: AtomicUsize::new(0),
            fail_reads: AtomicBool::new(false),
            panic_on_batch: false,
        });
        struct ArcDb(Arc<CountingDb>);
        impl TrieDB for ArcDb {
            fn get(&self, key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
                self.0.get(key)
            }
            fn get_decoded(&self, key: &[u8]) -> Result<Option<Node>, TrieError> {
                self.0.get_decoded(key)
            }
            fn multi_get_decoded_slices(
                &self,
                keys: &[&[u8]],
            ) -> Vec<Result<Option<Node>, TrieError>> {
                self.0.multi_get_decoded_slices(keys)
            }
            fn put_batch(&self, key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
                self.0.put_batch(key_values)
            }
        }

        let mut single_trie = Trie::open(Box::new(ArcDb(Arc::clone(&single_db))), root_hash);
        single_trie.prefetch_sorted(&all_paths[..1]).unwrap();
        assert!(single_db.single_calls.load(Ordering::Relaxed) >= 2);
        assert_eq!(single_db.batch_calls.load(Ordering::Relaxed), 0);
        assert_eq!(single_trie.hash_no_commit(&NativeCrypto), root_hash);

        // 2. Full 96-key prefetch must spill past the 64-entry stack batch limit and install
        // every fetched node so all 96 distinct values read back with backend fallback disabled.
        let batch_db = Arc::new(CountingDb {
            inner: InMemoryTrieDB::new(Arc::clone(&map)),
            single_calls: AtomicUsize::new(0),
            batch_calls: AtomicUsize::new(0),
            max_batch_len: AtomicUsize::new(0),
            fail_reads: AtomicBool::new(false),
            panic_on_batch: false,
        });
        let mut batch_trie = Trie::open(Box::new(ArcDb(Arc::clone(&batch_db))), root_hash);
        batch_trie.prefetch_sorted(&all_paths).unwrap();
        assert!(batch_db.batch_calls.load(Ordering::Relaxed) >= 1);
        assert!(
            batch_db.max_batch_len.load(Ordering::Relaxed) > 64,
            "expected >64 spill batch, got max_batch_len={}",
            batch_db.max_batch_len.load(Ordering::Relaxed)
        );
        batch_db.fail_reads.store(true, Ordering::Relaxed);
        for (key, expected_value) in &expected_entries {
            assert_eq!(
                batch_trie.get(key).unwrap().as_deref(),
                Some(expected_value.as_slice())
            );
        }
        assert_eq!(batch_trie.hash_no_commit(&NativeCrypto), root_hash);

        // 3. Panic inside backend must unwind through `PrefetchScratchGuard::drop` and leave
        // thread-local scratch cleanly cleared and usable by subsequent calls.
        let panic_db = Arc::new(CountingDb {
            inner: InMemoryTrieDB::new(Arc::clone(&map)),
            single_calls: AtomicUsize::new(0),
            batch_calls: AtomicUsize::new(0),
            max_batch_len: AtomicUsize::new(0),
            fail_reads: AtomicBool::new(false),
            panic_on_batch: true,
        });
        let mut panic_trie = Trie::open(Box::new(ArcDb(Arc::clone(&panic_db))), root_hash);
        let caught = catch_unwind(AssertUnwindSafe(|| {
            let _ = panic_trie.prefetch_sorted(&all_paths);
        }));
        assert!(caught.is_err());

        // Subsequent prefetch on the same thread succeeds with clean scratch.
        batch_db.fail_reads.store(false, Ordering::Relaxed);
        let mut after_panic = Trie::open(Box::new(ArcDb(Arc::clone(&batch_db))), root_hash);
        after_panic.prefetch_sorted(&all_paths).unwrap();
        batch_db.fail_reads.store(true, Ordering::Relaxed);
        for (key, expected_value) in &expected_entries {
            assert_eq!(
                after_panic.get(key).unwrap().as_deref(),
                Some(expected_value.as_slice())
            );
        }
        assert_eq!(after_panic.hash_no_commit(&NativeCrypto), root_hash);
    }
}
