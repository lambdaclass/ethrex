mod branch;
mod extension;
mod leaf;

use alloc::sync::Arc;
#[cfg(not(feature = "std"))]
use alloc::{boxed::Box, vec::Vec};
#[cfg(feature = "std")]
pub use std::sync::OnceLock;

/// Whether the children of a branch are hashed on rayon's pool. The `sequential` feature turns
/// that off under Miri, which rejects what rayon does inside (see .github/scripts/miri.sh), and
/// does nothing in any other build.
#[cfg(all(feature = "std", not(target_os = "zkvm")))]
fn hashes_in_parallel() -> bool {
    !cfg!(all(miri, feature = "sequential")) && rayon::current_num_threads() > 1
}

/// Non-atomic `OnceLock` replacement used on `no_std` builds — which include the
/// single-threaded zkVM guest (see the crate's dependency wiring in
/// `ethrex-common`, which builds this crate without the `std` feature).
///
/// `std::sync::OnceLock`'s atomics are pure overhead in the single-threaded zkVM
/// guest, so this mirrors `once_cell::unsync::OnceCell`: interior mutability
/// through a plain `UnsafeCell`, no atomics.
///
/// It is deliberately **not** `Sync` — there is no `unsafe impl Sync`, so the
/// `UnsafeCell` makes the type `!Sync` and the compiler forbids sharing it across
/// threads. That keeps it sound without assuming `no_std` implies a single thread:
/// a multi-threaded `no_std` consumer fails to compile instead of racing on the
/// cell.
#[cfg(not(feature = "std"))]
pub struct OnceLock<T>(core::cell::UnsafeCell<Option<T>>);

#[cfg(not(feature = "std"))]
impl<T> OnceLock<T> {
    #[inline]
    fn new() -> Self {
        Self(core::cell::UnsafeCell::new(None))
    }

    #[inline]
    fn get(&self) -> Option<&T> {
        // SAFETY: the type is `!Sync`, so no other thread can touch the cell. On this
        // thread, the only `&mut` to the slot is the one in `try_insert`, which is
        // created only when the slot is `None` (so no `&T` from `get` exists yet) and
        // is not held across any call into user code.
        unsafe { &*self.0.get() }.as_ref()
    }

    #[inline]
    fn get_or_init(&self, f: impl FnOnce() -> T) -> &T {
        match self.get_or_try_init(|| Ok::<T, core::convert::Infallible>(f())) {
            Ok(val) => val,
            Err(e) => match e {},
        }
    }

    #[inline]
    fn get_or_try_init<E>(&self, f: impl FnOnce() -> Result<T, E>) -> Result<&T, E> {
        if let Some(val) = self.get() {
            return Ok(val);
        }
        self.try_init(f)
    }

    #[inline]
    fn set(&self, value: T) -> Result<(), T> {
        match self.try_insert(value) {
            Ok(_) => Ok(()),
            Err((_, value)) => Err(value),
        }
    }

    #[inline]
    fn try_insert(&self, value: T) -> Result<&T, (&T, T)> {
        if let Some(old) = self.get() {
            return Err((old, value));
        }
        // SAFETY: the slot is `None`, so no `&T` into it exists, and the type is
        // `!Sync`, so no other thread holds a reference into it either. The `&mut`
        // lives only for the `insert`, which drops nothing (the slot is empty) and so
        // runs no user code.
        let slot = unsafe { &mut *self.0.get() };
        Ok(slot.insert(value))
    }

    #[inline]
    #[allow(clippy::panic)]
    fn try_init<E>(&self, f: impl FnOnce() -> Result<T, E>) -> Result<&T, E> {
        let val = f()?;
        // `f` may have initialized this same cell (reentrant init) and handed out a
        // `&T` to that value. Writing the slot unconditionally would drop that value
        // while the reference is live (use-after-free in release builds, where the old
        // `debug_assert!` is compiled out). `try_insert` only writes an empty slot;
        // panic on reentrancy as `once_cell::unsync::OnceCell` does.
        match self.try_insert(val) {
            Ok(val) => Ok(val),
            Err(_) => panic!("reentrant init"),
        }
    }

    #[inline]
    fn take(&mut self) -> Option<T> {
        self.0.get_mut().take()
    }
}

#[cfg(not(feature = "std"))]
impl<T: PartialEq> PartialEq for OnceLock<T> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}

#[cfg(not(feature = "std"))]
impl<T> Default for OnceLock<T> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(not(feature = "std"))]
impl<T: Eq> Eq for OnceLock<T> {}

#[cfg(not(feature = "std"))]
impl<T: Clone> Clone for OnceLock<T> {
    #[inline]
    fn clone(&self) -> OnceLock<T> {
        match self.get() {
            Some(value) => OnceLock::from(value.clone()),
            None => OnceLock::new(),
        }
    }
}

#[cfg(not(feature = "std"))]
impl<T: core::fmt::Debug> core::fmt::Debug for OnceLock<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut d = f.debug_tuple("OnceLock");
        match self.get() {
            Some(v) => d.field(v),
            None => d.field(&format_args!("<uninit>")),
        };
        d.finish()
    }
}

#[cfg(not(feature = "std"))]
impl<T> From<T> for OnceLock<T> {
    #[inline]
    fn from(value: T) -> Self {
        OnceLock(core::cell::UnsafeCell::new(Some(value)))
    }
}

pub use branch::BranchNode;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
pub use extension::ExtensionNode;
pub use leaf::LeafNode;
use rkyv::{
    de::Pooling,
    rancor::Source,
    ser::{Allocator, Sharing, Writer},
    validation::{ArchiveContext, SharedContext},
    with::Skip,
};

use ethereum_types::H256;
use ethrex_crypto::{Crypto, NativeCrypto};

use crate::{NodeRLP, TrieDB, error::TrieError, nibbles::Nibbles};

use super::{ValueRLP, node_hash::NodeHash};

/// A reference to a node.
///
/// Explicit rkyv bounds are needed because this is a recursive type, whose
/// bounds can't be automatically resolved.
#[derive(
    Clone,
    Debug,
    serde::Serialize,
    serde::Deserialize,
    rkyv::Serialize,
    rkyv::Deserialize,
    rkyv::Archive,
)]
#[rkyv(serialize_bounds(__S: Writer + Allocator + Sharing, __S::Error: Source))]
#[rkyv(deserialize_bounds(__D: Pooling, __D::Error: Source))]
#[rkyv(bytecheck(bounds(__C: ArchiveContext + SharedContext)))]
pub enum NodeRef {
    /// The node is embedded within the reference.
    Node(
        #[rkyv(omit_bounds)] Arc<Node>,
        #[rkyv(with = Skip)]
        #[serde(skip)]
        OnceLock<NodeHash>,
    ),
    /// The node is in the database, referenced by its hash.
    Hash(NodeHash),
}

impl NodeRef {
    #[inline]
    pub(crate) fn single_node_in_memory_bytes(node: &Node) -> Option<usize> {
        const ARC_HEADER_BYTES: usize = 2 * core::mem::size_of::<usize>();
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
        let arc_node_bytes =
            alloc_bound(ARC_HEADER_BYTES.saturating_add(core::mem::size_of::<Node>()));
        match node {
            Node::Branch(branch) => {
                let box_branch_bytes = alloc_bound(core::mem::size_of::<BranchNode>());
                arc_node_bytes
                    .checked_add(box_branch_bytes)?
                    .checked_add(alloc_bound(branch.value.capacity()))
            }
            Node::Extension(ext) => arc_node_bytes.checked_add(ext.prefix.heap_bytes()),
            Node::Leaf(leaf) => arc_node_bytes
                .checked_add(leaf.partial.heap_bytes())?
                .checked_add(alloc_bound(leaf.value.capacity())),
        }
    }

    /// O(1) lower bound on [`Self::estimated_in_memory_bytes_bounded`]: returns the heap bytes
    /// retained by the root node itself (excluding descendants), or `Some(0)` for `NodeRef::Hash`.
    /// Returns `None` on arithmetic overflow.
    #[inline]
    pub fn root_self_in_memory_bytes(&self) -> Option<usize> {
        let NodeRef::Node(root, _) = self else {
            return Some(0);
        };
        Self::single_node_in_memory_bytes(root.as_ref())
    }

    /// Estimates the heap bytes retained by in-memory [`NodeRef::Node`] subtrees reachable from
    /// `self`, stopping early and returning `None` as soon as the running total exceeds `budget`.
    ///
    /// Never performs database reads (`NodeRef::Hash` contributes 0 bytes) and uses an explicit
    /// iterative stack (inline for shallow tries, spilling to a `Vec` for deep ones) so deep
    /// tries cannot overflow the call stack while small tries avoid heap allocation.
    pub fn estimated_in_memory_bytes_bounded(&self, budget: usize) -> Option<usize> {
        self.estimated_in_memory_bytes_bounded_nodes(budget, usize::MAX)
    }

    /// Like [`Self::estimated_in_memory_bytes_bounded`], but also stops early and returns `None`
    /// if the traversal visits more than `max_nodes` in-memory nodes so bounded-quantum workers
    /// never spend unbounded time sizing an unusually large subtree.
    #[allow(clippy::arithmetic_side_effects)]
    pub fn estimated_in_memory_bytes_bounded_nodes(
        &self,
        budget: usize,
        max_nodes: usize,
    ) -> Option<usize> {
        let NodeRef::Node(root, _) = self else {
            return Some(0);
        };
        if max_nodes == 0 {
            return None;
        }
        let mut visited = 1usize;
        let mut total = Self::single_node_in_memory_bytes(root.as_ref())?;
        if total > budget {
            return None;
        }
        if matches!(root.as_ref(), Node::Leaf(_)) {
            return Some(total);
        }
        if let Node::Extension(ext) = root.as_ref()
            && !matches!(ext.child, NodeRef::Node(_, _))
        {
            return Some(total);
        }

        let mut inline_stack: [Option<&Node>; 64] = [None; 64];
        let mut inline_len = 0usize;
        let mut spill_stack: Vec<&Node> = Vec::new();
        #[inline]
        #[allow(clippy::arithmetic_side_effects)]
        fn push<'a>(
            child: &'a Node,
            inline_stack: &mut [Option<&'a Node>; 64],
            inline_len: &mut usize,
            spill_stack: &mut Vec<&'a Node>,
        ) {
            if let Some(slot) = inline_stack.get_mut(*inline_len) {
                *slot = Some(child);
                *inline_len += 1;
            } else {
                spill_stack.push(child);
            }
        }

        match root.as_ref() {
            Node::Branch(branch) => {
                for child in &branch.choices {
                    if let NodeRef::Node(child_node, _) = child {
                        push(
                            child_node.as_ref(),
                            &mut inline_stack,
                            &mut inline_len,
                            &mut spill_stack,
                        );
                    }
                }
            }
            Node::Extension(ext) => {
                if let NodeRef::Node(child_node, _) = &ext.child {
                    push(
                        child_node.as_ref(),
                        &mut inline_stack,
                        &mut inline_len,
                        &mut spill_stack,
                    );
                }
            }
            Node::Leaf(_) => {}
        }

        while let Some(node) = spill_stack.pop().or_else(|| {
            if inline_len > 0 {
                inline_len -= 1;
                inline_stack.get_mut(inline_len).and_then(Option::take)
            } else {
                None
            }
        }) {
            visited = visited.checked_add(1)?;
            if visited > max_nodes {
                return None;
            }
            let node_bytes = Self::single_node_in_memory_bytes(node)?;
            total = total.checked_add(node_bytes)?;
            if total > budget {
                return None;
            }
            match node {
                Node::Branch(branch) => {
                    for child in &branch.choices {
                        if let NodeRef::Node(child_node, _) = child {
                            push(
                                child_node.as_ref(),
                                &mut inline_stack,
                                &mut inline_len,
                                &mut spill_stack,
                            );
                        }
                    }
                }
                Node::Extension(ext) => {
                    if let NodeRef::Node(child_node, _) = &ext.child {
                        push(
                            child_node.as_ref(),
                            &mut inline_stack,
                            &mut inline_len,
                            &mut spill_stack,
                        );
                    }
                }
                Node::Leaf(_) => {}
            }
        }
        Some(total)
    }

    /// Gets a shared reference to the inner node.
    /// Requires that the trie is in a consistent state, ie that all leaves being pointed are in the database.
    /// Outside of snapsync this should always be the case.
    pub fn get_node(&self, db: &dyn TrieDB, path: Nibbles) -> Result<Option<Arc<Node>>, TrieError> {
        match self {
            NodeRef::Node(node, _) => Ok(Some(node.clone())),
            NodeRef::Hash(hash @ NodeHash::Inline(_)) => {
                Ok(Some(Arc::new(Node::decode(hash.as_ref())?)))
            }
            NodeRef::Hash(_) => Ok(db.get_decoded(path.as_ref())?.map(Arc::new)),
        }
    }

    /// Gets a shared reference to the inner node, checking its hash.
    /// Returns `Ok(None)` if the hash is invalid.
    ///
    /// Uses `NativeCrypto` directly because this function is only reachable from
    /// native storage/sync paths (`get_root_node`, `get_proof`, `validate`,
    /// `verify_range`, trie iterator) — never from the guest program path, which
    /// traverses via `Node::get()`.
    pub fn get_node_checked(
        &self,
        db: &dyn TrieDB,
        path: Nibbles,
    ) -> Result<Option<Arc<Node>>, TrieError> {
        match self {
            NodeRef::Node(node, _) => Ok(Some(node.clone())),
            NodeRef::Hash(hash @ NodeHash::Inline(_)) => {
                Ok(Some(Arc::new(Node::decode(hash.as_ref())?)))
            }
            NodeRef::Hash(hash @ NodeHash::Hashed(_)) => {
                db.get(path)?
                    .filter(|rlp| !rlp.is_empty())
                    .and_then(|rlp| match Node::decode(&rlp) {
                        Ok(node) => (node.compute_hash(&NativeCrypto) == *hash)
                            .then_some(Ok(Arc::new(node))),
                        Err(err) => Some(Err(TrieError::RLPDecode(err))),
                    })
                    .transpose()
            }
        }
    }

    /// Zero-allocation slice counterpart to [`get_node_mut`](Self::get_node_mut): resolves a
    /// `NodeRef::Hash(NodeHash::Hashed(_))` directly from `path: &[u8]` without allocating a
    /// temporary `Nibbles`.
    #[inline]
    pub(crate) fn get_node_mut_slice(
        &mut self,
        db: &dyn TrieDB,
        path: &[u8],
    ) -> Result<Option<&mut Node>, TrieError> {
        match self {
            NodeRef::Node(node, _) => Ok(Some(Arc::make_mut(node))),
            NodeRef::Hash(hash @ NodeHash::Inline(_)) => {
                let node = Node::decode(hash.as_ref())?;
                *self = NodeRef::Node(Arc::new(node), OnceLock::from(*hash));
                if let NodeRef::Node(node, _) = self {
                    Ok(Some(Arc::make_mut(node)))
                } else {
                    unreachable!()
                }
            }
            NodeRef::Hash(NodeHash::Hashed(expected)) => {
                let expected = *expected;
                let Some(node) = db.get_decoded_expected(path, expected)? else {
                    return Ok(None);
                };
                *self = NodeRef::Node(Arc::new(node), OnceLock::from(NodeHash::Hashed(expected)));
                if let NodeRef::Node(node, _) = self {
                    Ok(Some(Arc::make_mut(node)))
                } else {
                    unreachable!()
                }
            }
        }
    }

    /// Gets a mutable shared reference to the inner node.
    ///
    /// # Caution
    ///
    /// 1. If more than one strong reference exists to this node, it will be cloned (see `Arc::make_mut`).
    /// 2. Mutating the inner node without updating parents can lead to trie inconsistencies.
    pub(crate) fn get_node_mut(
        &mut self,
        db: &dyn TrieDB,
        path: Nibbles,
    ) -> Result<Option<&mut Node>, TrieError> {
        match self {
            NodeRef::Node(node, _) => Ok(Some(Arc::make_mut(node))),
            NodeRef::Hash(hash @ NodeHash::Inline(_)) => {
                let node = Node::decode(hash.as_ref())?;
                *self = NodeRef::Node(Arc::new(node), OnceLock::from(*hash));
                self.get_node_mut(db, path)
            }
            NodeRef::Hash(NodeHash::Hashed(expected)) => {
                let expected = *expected;
                let Some(node) = db.get_decoded_expected(path.as_ref(), expected)? else {
                    return Ok(None);
                };
                *self = NodeRef::Node(Arc::new(node), OnceLock::from(NodeHash::Hashed(expected)));
                self.get_node_mut(db, path)
            }
        }
    }

    pub fn is_valid(&self) -> bool {
        match self {
            NodeRef::Node(_, _) => true,
            NodeRef::Hash(hash) => hash.is_valid(),
        }
    }

    /// Ensures every dirty (`hash.get().is_none()`) non-leaf `Arc<Node>` in this
    /// subtrie has unique ownership (`Arc::strong_count == 1`) before `commit_ref`
    /// populates descendant `OnceLock` caches. In the common unshared case,
    /// `Arc::strong_count` is already 1 so this performs zero clones.
    fn ensure_unique_dirty(&mut self) {
        let NodeRef::Node(arc, hash) = self else {
            return;
        };
        if hash.get().is_some() {
            return;
        }
        // Leaves contain no child `OnceLock` caches; their own `hash` lives outside the `Arc`.
        if matches!(arc.as_ref(), Node::Leaf(_)) {
            return;
        }
        let node = Arc::make_mut(arc);
        match node {
            Node::Branch(branch) => {
                for child in &mut branch.choices {
                    child.ensure_unique_dirty();
                }
            }
            Node::Extension(ext) => {
                ext.child.ensure_unique_dirty();
            }
            Node::Leaf(_) => {}
        }
    }

    pub fn commit(
        &mut self,
        path: Nibbles,
        acc: &mut Vec<(Nibbles, Vec<u8>)>,
        crypto: &(impl Crypto + ?Sized),
    ) -> NodeHash {
        self.ensure_unique_dirty();
        self.commit_ref(path, acc, crypto, true)
    }

    /// Single-threaded variant of [`Self::commit`] for callers that are already parallelized
    /// across subtrie shards (e.g. the 16-shard streaming merkleizer), avoiding nested Rayon
    /// fan-out and work-stealing contention on a saturated thread pool.
    pub fn commit_sequential(
        &mut self,
        path: Nibbles,
        acc: &mut Vec<(Nibbles, Vec<u8>)>,
        crypto: &(impl Crypto + ?Sized),
    ) -> NodeHash {
        self.ensure_unique_dirty();
        self.commit_ref(path, acc, crypto, false)
    }

    /// Commits all unhashed nodes in this subtrie without re-cloning uniquely owned
    /// `Arc<Node>`s, batching Keccak-256 via SIMD (`keccak256_batch`) and optionally
    /// parallelizing across dirty root branch children on multi-threaded native hosts.
    #[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
    fn commit_ref(
        &self,
        path: Nibbles,
        acc: &mut Vec<(Nibbles, Vec<u8>)>,
        crypto: &(impl Crypto + ?Sized),
        allow_parallel: bool,
    ) -> NodeHash {
        let NodeRef::Node(root_node, root_hash) = self else {
            return match self {
                NodeRef::Hash(hash) => *hash,
                NodeRef::Node(_, _) => unreachable!(),
            };
        };
        if let Some(h) = root_hash.get() {
            return *h;
        }
        if let Node::Leaf(leaf) = root_node.as_ref() {
            let mut buf = Vec::with_capacity(128);
            root_node.encode_into_vec(&mut buf);
            let h = *root_hash.get_or_init(|| NodeHash::from_encoded(&buf, crypto));
            acc.push((path.concat(&leaf.partial), leaf.value.clone()));
            acc.push((path, buf));
            return h;
        }

        #[cfg(not(all(feature = "std", not(target_os = "zkvm"))))]
        let _ = allow_parallel;

        #[cfg(all(feature = "std", not(target_os = "zkvm")))]
        if allow_parallel && let Node::Branch(branch) = root_node.as_ref() {
            let dirty = branch
                .choices
                .iter()
                .filter(|c| matches!(c, NodeRef::Node(_, h) if h.get().is_none()))
                .count();
            if dirty >= 3 && hashes_in_parallel() {
                use rayon::prelude::*;
                let child_accs: Vec<Vec<(Nibbles, Vec<u8>)>> = branch
                    .choices
                    .par_iter()
                    .enumerate()
                    .map(|(choice, child)| {
                        let mut local = Vec::new();
                        if matches!(child, NodeRef::Node(_, h) if h.get().is_none()) {
                            child.commit_subtrie_simd::<true>(
                                path.append_new(choice as u8),
                                &mut local,
                                crypto,
                            );
                        }
                        local
                    })
                    .collect();
                let total_extra: usize = child_accs.iter().map(Vec::len).sum();
                acc.reserve(total_extra + 1);
                for local in child_accs {
                    acc.extend(local);
                }
                let mut buf = Vec::with_capacity(512);
                root_node.encode_into_vec(&mut buf);
                let h = *root_hash.get_or_init(|| NodeHash::from_encoded(&buf, crypto));
                acc.push((path, buf));
                return h;
            }
        }

        self.commit_subtrie_simd::<true>(path, acc, crypto)
    }

    /// Encode the reconstructed portion of a snap range. The storage writer
    /// only needs trie nodes. Flat key/value rows are generated after healing.
    pub(crate) fn commit_range_nodes(
        &mut self,
        acc: &mut Vec<(Nibbles, Vec<u8>)>,
        crypto: &(impl Crypto + ?Sized),
    ) -> NodeHash {
        self.ensure_unique_dirty();
        self.commit_subtrie_simd::<false>(Nibbles::default(), acc, crypto)
    }

    #[allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing
    )]
    fn commit_subtrie_simd<const FLAT_ROWS: bool>(
        &self,
        root_path: Nibbles,
        acc: &mut Vec<(Nibbles, Vec<u8>)>,
        crypto: &(impl Crypto + ?Sized),
    ) -> NodeHash {
        let NodeRef::Node(root_node, root_hash) = self else {
            return match self {
                NodeRef::Hash(hash) => *hash,
                NodeRef::Node(_, _) => unreachable!(),
            };
        };
        if let Some(h) = root_hash.get() {
            return *h;
        }
        if let Node::Leaf(leaf) = root_node.as_ref() {
            let mut buf = Vec::with_capacity(128);
            root_node.encode_into_vec(&mut buf);
            let h = *root_hash.get_or_init(|| NodeHash::from_encoded(&buf, crypto));
            if FLAT_ROWS {
                acc.push((root_path.concat(&leaf.partial), leaf.value.clone()));
            }
            acc.push((root_path, buf));
            return h;
        }

        let mut collected: Vec<(usize, Nibbles, &Node, &OnceLock<NodeHash>)> =
            Vec::with_capacity(16);
        let mut stack: Vec<(usize, Nibbles, &Node, &OnceLock<NodeHash>)> = Vec::with_capacity(16);
        stack.push((0, root_path, root_node.as_ref(), root_hash));
        let mut max_depth: usize = 0;
        let mut depth_counts = [0usize; 66];

        while let Some((depth, node_path, node, hash_lock)) = stack.pop() {
            if depth > max_depth {
                max_depth = depth;
            }
            if depth < depth_counts.len() {
                depth_counts[depth] += 1;
            }
            let next_depth = depth + 1;
            match node {
                Node::Branch(b) => {
                    for (choice, child) in b.choices.iter().enumerate() {
                        if let NodeRef::Node(cn, ch) = child
                            && ch.get().is_none()
                        {
                            stack.push((
                                next_depth,
                                node_path.append_new(choice as u8),
                                cn.as_ref(),
                                ch,
                            ));
                        }
                    }
                }
                Node::Extension(e) => {
                    if let NodeRef::Node(cn, ch) = &e.child
                        && ch.get().is_none()
                    {
                        stack.push((next_depth, node_path.concat(&e.prefix), cn.as_ref(), ch));
                    }
                }
                Node::Leaf(_) => {}
            }
            collected.push((depth, node_path, node, hash_lock));
        }

        Self::commit_collected_nodes_simd::<FLAT_ROWS>(
            collected,
            max_depth,
            &depth_counts,
            acc,
            crypto,
        );
        root_hash.get().copied().unwrap_or_default()
    }

    /// Ensures uniqueness (`Arc::make_mut`) only along the bounded post-order dirty frontier
    /// of up to `remaining` dirty nodes. Returns `true` iff this entire subtree was covered
    /// within the remaining budget.
    #[allow(clippy::arithmetic_side_effects)]
    fn ensure_unique_dirty_budgeted(&mut self, remaining: &mut usize) -> bool {
        let NodeRef::Node(arc, hash) = self else {
            return true;
        };
        if hash.get().is_some() {
            return true;
        }
        if *remaining == 0 {
            return false;
        }
        if matches!(arc.as_ref(), Node::Leaf(_)) {
            *remaining -= 1;
            return true;
        }
        let node = Arc::make_mut(arc);
        let mut all_children_done = true;
        match node {
            Node::Branch(branch) => {
                for child in &mut branch.choices {
                    if matches!(child, NodeRef::Node(_, ch) if ch.get().is_none())
                        && (*remaining == 0 || !child.ensure_unique_dirty_budgeted(remaining))
                    {
                        all_children_done = false;
                        break;
                    }
                }
            }
            Node::Extension(ext) => {
                if matches!(&ext.child, NodeRef::Node(_, ch) if ch.get().is_none()) {
                    all_children_done = ext.child.ensure_unique_dirty_budgeted(remaining);
                }
            }
            Node::Leaf(_) => {}
        }
        if all_children_done && *remaining > 0 {
            *remaining -= 1;
            true
        } else {
            false
        }
    }

    /// Collects up to `remaining` dirty nodes in post-order such that every collected node's
    /// children are either already hashed or also in `out` at a strictly greater depth.
    #[allow(clippy::arithmetic_side_effects, clippy::as_conversions)]
    fn collect_dirty_budgeted<'a>(
        &'a self,
        depth: usize,
        node_path: Nibbles,
        remaining: &mut usize,
        out: &mut Vec<(usize, Nibbles, &'a Node, &'a OnceLock<NodeHash>)>,
    ) -> bool {
        let NodeRef::Node(arc, hash) = self else {
            return true;
        };
        if hash.get().is_some() {
            return true;
        }
        if *remaining == 0 {
            return false;
        }
        let mut all_children_done = true;
        match arc.as_ref() {
            Node::Branch(branch) => {
                for (choice, child) in branch.choices.iter().enumerate() {
                    if matches!(child, NodeRef::Node(_, ch) if ch.get().is_none())
                        && (*remaining == 0
                            || !child.collect_dirty_budgeted(
                                depth + 1,
                                node_path.append_new(choice as u8),
                                remaining,
                                out,
                            ))
                    {
                        all_children_done = false;
                        break;
                    }
                }
            }
            Node::Extension(ext) => {
                if matches!(&ext.child, NodeRef::Node(_, ch) if ch.get().is_none()) {
                    all_children_done = ext.child.collect_dirty_budgeted(
                        depth + 1,
                        node_path.concat(&ext.prefix),
                        remaining,
                        out,
                    );
                }
            }
            Node::Leaf(_) => {}
        }
        if all_children_done && *remaining > 0 {
            *remaining -= 1;
            out.push((depth, node_path, arc.as_ref(), hash));
            true
        } else {
            false
        }
    }

    /// Returns `true` iff this `NodeRef` holds an in-memory `Node` whose hash has not yet been
    /// committed/memoized.
    #[inline]
    pub fn is_dirty(&self) -> bool {
        matches!(self, NodeRef::Node(_, h) if h.get().is_none())
    }

    /// Incrementally commits at most `max_nodes` dirty nodes in this subtrie bottom-up
    /// using 8-way SIMD Keccak batching, returning `true` once the entire subtrie is committed.
    ///
    /// When `max_nodes == 0`, commits zero nodes and returns `!self.is_dirty()`.
    /// Already-committed subtrees have their `OnceLock<NodeHash>` populated and are skipped in
    /// O(1) on subsequent calls, so each call touches at most `max_nodes + depth` dirty nodes and
    /// produces the exact same hashes and emitted `(Nibbles, Vec<u8>)` set as `commit_sequential`.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn commit_sequential_budgeted(
        &mut self,
        root_path: Nibbles,
        acc: &mut Vec<(Nibbles, Vec<u8>)>,
        max_nodes: usize,
        crypto: &(impl Crypto + ?Sized),
    ) -> bool {
        if max_nodes == 0 {
            return !self.is_dirty();
        }
        let budget = max_nodes;
        let mut unique_rem = budget;
        let _ = self.ensure_unique_dirty_budgeted(&mut unique_rem);

        let NodeRef::Node(_, root_hash) = self else {
            return true;
        };
        if root_hash.get().is_some() {
            return true;
        }

        let mut collected: Vec<(usize, Nibbles, &Node, &OnceLock<NodeHash>)> =
            Vec::with_capacity(budget.min(64));
        let mut collect_rem = budget;
        let done = self.collect_dirty_budgeted(0, root_path, &mut collect_rem, &mut collected);

        let mut max_depth = 0usize;
        let mut depth_counts = [0usize; 66];
        for &(depth, _, _, _) in &collected {
            if depth > max_depth {
                max_depth = depth;
            }
            if depth < depth_counts.len() {
                depth_counts[depth] += 1;
            }
        }
        Self::commit_collected_nodes_simd::<true>(collected, max_depth, &depth_counts, acc, crypto);
        done
    }

    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn commit_collected_nodes_simd<const FLAT_ROWS: bool>(
        mut collected: Vec<(usize, Nibbles, &Node, &OnceLock<NodeHash>)>,
        max_depth: usize,
        depth_counts: &[usize; 66],
        acc: &mut Vec<(Nibbles, Vec<u8>)>,
        crypto: &(impl Crypto + ?Sized),
    ) {
        if collected.is_empty() {
            return;
        }
        if collected.len() <= 2 || max_depth >= depth_counts.len() {
            collected.sort_unstable_by_key(|a| core::cmp::Reverse(a.0));
            for (_, node_path, node, hash_lock) in collected {
                let mut buf = Vec::new();
                node.encode_into_vec(&mut buf);
                let _ = hash_lock.set(NodeHash::from_encoded(&buf, crypto));
                if FLAT_ROWS && let Node::Leaf(leaf) = node {
                    acc.push((node_path.concat(&leaf.partial), leaf.value.clone()));
                }
                acc.push((node_path, buf));
            }
            return;
        }

        let mut offsets = [0usize; 67];
        let mut total = 0usize;
        for d in (0..=max_depth).rev() {
            offsets[d] = total;
            total += depth_counts[d];
        }
        let mut cursors = offsets;
        let mut stack_order = [0usize; 64];
        let mut heap_order = Vec::new();
        let order: &mut [usize] = if total <= stack_order.len() {
            &mut stack_order[..total]
        } else {
            heap_order.resize(total, 0);
            &mut heap_order[..total]
        };
        for (idx, &(depth, _, _, _)) in collected.iter().enumerate() {
            order[cursors[depth]] = idx;
            cursors[depth] += 1;
        }

        acc.reserve(total);
        for d in (0..=max_depth).rev() {
            let start_idx = offsets[d];
            let end_idx = start_idx + depth_counts[d];
            let level = &order[start_idx..end_idx];
            for chunk in level.chunks(8) {
                let mut encoded: [Vec<u8>; 8] = Default::default();
                let mut batch_indices = [0usize; 8];
                let mut batch_locks: [Option<&OnceLock<NodeHash>>; 8] = [None; 8];
                let mut batch_len = 0usize;

                for (j, &cidx) in chunk.iter().enumerate() {
                    let (_, _, node, hash_lock) = &collected[cidx];
                    let mut buf = Vec::new();
                    node.encode_into_vec(&mut buf);
                    if buf.len() < 32 {
                        let _ = hash_lock.set(NodeHash::from_slice(&buf));
                    } else {
                        batch_indices[batch_len] = j;
                        batch_locks[batch_len] = Some(hash_lock);
                        batch_len += 1;
                    }
                    encoded[j] = buf;
                }

                if batch_len == 1 {
                    let j = batch_indices[0];
                    let digest = crypto.keccak256(&encoded[j]);
                    if let Some(lock) = batch_locks[0] {
                        let _ = lock.set(NodeHash::Hashed(H256(digest)));
                    }
                } else if batch_len > 1 {
                    let mut slices: [&[u8]; 8] = [&[]; 8];
                    for (slice, &j) in slices[..batch_len]
                        .iter_mut()
                        .zip(&batch_indices[..batch_len])
                    {
                        *slice = &encoded[j];
                    }
                    let mut digests = [[0u8; 32]; 8];
                    crypto.keccak256_batch(&slices[..batch_len], &mut digests[..batch_len]);
                    for (lock, digest) in batch_locks[..batch_len].iter().zip(&digests[..batch_len])
                    {
                        if let Some(lock) = lock {
                            let _ = lock.set(NodeHash::Hashed(H256(*digest)));
                        }
                    }
                }

                for (j, &cidx) in chunk.iter().enumerate() {
                    let (_, node_path, node, _) = &mut collected[cidx];
                    let node_path = core::mem::take(node_path);
                    if FLAT_ROWS && let Node::Leaf(leaf) = *node {
                        acc.push((node_path.concat(&leaf.partial), leaf.value.clone()));
                    }
                    acc.push((node_path, core::mem::take(&mut encoded[j])));
                }
            }
        }
    }

    /// Commits a batch of independent dirty subtrees sequentially on one thread,
    /// pooling dirty nodes across all trees at the same depth so 4/8-way SIMD
    /// `keccak256_batch` stays saturated even when each individual tree has only
    /// 1-2 dirty leaves.
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing
    )]
    pub fn commit_many_sequential(
        roots: &mut [(Nibbles, &mut NodeRef)],
        accs: &mut [Vec<(Nibbles, Vec<u8>)>],
        crypto: &(impl Crypto + ?Sized),
    ) {
        assert_eq!(
            roots.len(),
            accs.len(),
            "roots and accumulators must have equal length"
        );
        if roots.is_empty() {
            return;
        }
        for (_, root_ref) in roots.iter_mut() {
            root_ref.ensure_unique_dirty();
        }
        let mut collected: Vec<(usize, usize, Nibbles, &Node, &OnceLock<NodeHash>)> =
            Vec::with_capacity(roots.len() * 4);
        let mut stack: Vec<(usize, Nibbles, &Node, &OnceLock<NodeHash>)> = Vec::with_capacity(32);
        let mut depth_counts = [0usize; 67];
        let mut max_depth = 0usize;

        for (trie_idx, (path, root_ref)) in roots.iter().enumerate() {
            let NodeRef::Node(root_node, root_hash) = &**root_ref else {
                continue;
            };
            if root_hash.get().is_some() {
                continue;
            }
            stack.push((0usize, path.clone(), root_node.as_ref(), root_hash));
            while let Some((depth, node_path, node, hash_lock)) = stack.pop() {
                if depth > max_depth {
                    max_depth = depth;
                }
                if depth < depth_counts.len() {
                    depth_counts[depth] += 1;
                }
                let next_depth = depth + 1;
                match node {
                    Node::Branch(b) => {
                        for (choice, child) in b.choices.iter().enumerate() {
                            if let NodeRef::Node(cn, ch) = child
                                && ch.get().is_none()
                            {
                                stack.push((
                                    next_depth,
                                    node_path.append_new(choice as u8),
                                    cn.as_ref(),
                                    ch,
                                ));
                            }
                        }
                    }
                    Node::Extension(e) => {
                        if let NodeRef::Node(cn, ch) = &e.child
                            && ch.get().is_none()
                        {
                            stack.push((next_depth, node_path.concat(&e.prefix), cn.as_ref(), ch));
                        }
                    }
                    Node::Leaf(_) => {}
                }
                collected.push((trie_idx, depth, node_path, node, hash_lock));
            }
        }

        Self::commit_many_collected_simd(collected, max_depth, &depth_counts, accs, crypto);
    }

    /// Incrementally commits at most `max_nodes` dirty nodes across a batch of independent
    /// subtrees, pooling dirty nodes at equal depths across the batch for 4/8-way SIMD Keccak
    /// batching and returning the exact number of dirty nodes committed (`<= max_nodes`).
    ///
    /// When `max_nodes == 0`, commits zero nodes and returns `0`.
    /// Already-committed subtrees (`!root.is_dirty()`) are skipped in O(1), so callers can call
    /// this repeatedly across worker claims until every root in the batch has `!root.is_dirty()`,
    /// producing the exact same hashes and emitted `(Nibbles, Vec<u8>)` sets as
    /// [`Self::commit_many_sequential`].
    pub fn commit_many_sequential_budgeted(
        roots: &mut [(Nibbles, &mut NodeRef)],
        accs: &mut [Vec<(Nibbles, Vec<u8>)>],
        max_nodes: usize,
        crypto: &(impl Crypto + ?Sized),
    ) -> usize {
        assert_eq!(
            roots.len(),
            accs.len(),
            "roots and accumulators must have equal length"
        );
        if roots.is_empty() || max_nodes == 0 {
            return 0;
        }
        let budget = max_nodes;
        let mut unique_rem = budget;
        for (_, root_ref) in roots.iter_mut() {
            if unique_rem == 0 {
                break;
            }
            if root_ref.is_dirty() {
                let _ = root_ref.ensure_unique_dirty_budgeted(&mut unique_rem);
            }
        }

        let mut collected: Vec<(usize, usize, Nibbles, &Node, &OnceLock<NodeHash>)> =
            Vec::with_capacity(budget.min(64));
        let mut collect_rem = budget;
        let mut depth_counts = [0usize; 67];
        let mut max_depth = 0usize;

        for (trie_idx, (path, root_ref)) in roots.iter().enumerate() {
            if collect_rem == 0 {
                break;
            }
            if !root_ref.is_dirty() {
                continue;
            }
            let _ = root_ref.collect_dirty_budgeted_indexed(
                trie_idx,
                0,
                path.clone(),
                &mut collect_rem,
                &mut max_depth,
                &mut depth_counts,
                &mut collected,
            );
        }
        let committed = collected.len();
        Self::commit_many_collected_simd(collected, max_depth, &depth_counts, accs, crypto);
        committed
    }

    #[allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing,
        clippy::too_many_arguments
    )]
    fn collect_dirty_budgeted_indexed<'a>(
        &'a self,
        trie_idx: usize,
        depth: usize,
        node_path: Nibbles,
        remaining: &mut usize,
        max_depth: &mut usize,
        depth_counts: &mut [usize; 67],
        out: &mut Vec<(usize, usize, Nibbles, &'a Node, &'a OnceLock<NodeHash>)>,
    ) -> bool {
        let NodeRef::Node(arc, hash) = self else {
            return true;
        };
        if hash.get().is_some() {
            return true;
        }
        if *remaining == 0 {
            return false;
        }
        let mut all_children_done = true;
        match arc.as_ref() {
            Node::Branch(branch) => {
                for (choice, child) in branch.choices.iter().enumerate() {
                    if matches!(child, NodeRef::Node(_, ch) if ch.get().is_none())
                        && (*remaining == 0
                            || !child.collect_dirty_budgeted_indexed(
                                trie_idx,
                                depth + 1,
                                node_path.append_new(choice as u8),
                                remaining,
                                max_depth,
                                depth_counts,
                                out,
                            ))
                    {
                        all_children_done = false;
                        break;
                    }
                }
            }
            Node::Extension(ext) => {
                if matches!(&ext.child, NodeRef::Node(_, ch) if ch.get().is_none()) {
                    all_children_done = ext.child.collect_dirty_budgeted_indexed(
                        trie_idx,
                        depth + 1,
                        node_path.concat(&ext.prefix),
                        remaining,
                        max_depth,
                        depth_counts,
                        out,
                    );
                }
            }
            Node::Leaf(_) => {}
        }
        if all_children_done && *remaining > 0 {
            *remaining -= 1;
            if depth > *max_depth {
                *max_depth = depth;
            }
            if depth < depth_counts.len() {
                depth_counts[depth] += 1;
            }
            out.push((trie_idx, depth, node_path, arc.as_ref(), hash));
            true
        } else {
            false
        }
    }

    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn commit_many_collected_simd(
        mut collected: Vec<(usize, usize, Nibbles, &Node, &OnceLock<NodeHash>)>,
        max_depth: usize,
        depth_counts: &[usize; 67],
        accs: &mut [Vec<(Nibbles, Vec<u8>)>],
        crypto: &(impl Crypto + ?Sized),
    ) {
        if collected.is_empty() {
            return;
        }

        if collected.len() <= 2 || max_depth >= depth_counts.len() {
            collected.sort_unstable_by_key(|a| core::cmp::Reverse(a.1));
            for (trie_idx, _, node_path, node, hash_lock) in collected {
                let mut buf = Vec::new();
                node.encode_into_vec(&mut buf);
                let hash = NodeHash::from_encoded(&buf, crypto);
                let acc = &mut accs[trie_idx];
                if let Node::Leaf(leaf) = node {
                    acc.push((node_path.concat(&leaf.partial), leaf.value.clone()));
                }
                acc.push((node_path, buf));
                let _ = hash_lock.set(hash);
            }
            return;
        }

        let mut offsets = [0usize; 67];
        let mut total = 0usize;
        for d in (0..=max_depth).rev() {
            offsets[d] = total;
            total += depth_counts[d];
        }
        let mut cursors = offsets;
        let mut stack_order = [0usize; 64];
        let mut heap_order = Vec::new();
        let order: &mut [usize] = if total <= stack_order.len() {
            &mut stack_order[..total]
        } else {
            heap_order.resize(total, 0);
            &mut heap_order[..total]
        };
        for (idx, &(_, depth, _, _, _)) in collected.iter().enumerate() {
            order[cursors[depth]] = idx;
            cursors[depth] += 1;
        }

        for d in (0..=max_depth).rev() {
            let start_idx = offsets[d];
            let end_idx = start_idx + depth_counts[d];
            let level = &order[start_idx..end_idx];
            for chunk in level.chunks(8) {
                let mut encoded: [Vec<u8>; 8] = Default::default();
                let mut computed_hashes: [Option<NodeHash>; 8] = [None; 8];
                let mut batch_indices = [0usize; 8];
                let mut batch_len = 0usize;

                for (j, &cidx) in chunk.iter().enumerate() {
                    let (_, _, _, node, _) = &collected[cidx];
                    let mut buf = Vec::new();
                    node.encode_into_vec(&mut buf);
                    if buf.len() < 32 {
                        computed_hashes[j] = Some(NodeHash::from_slice(&buf));
                    } else {
                        batch_indices[batch_len] = j;
                        batch_len += 1;
                    }
                    encoded[j] = buf;
                }

                if batch_len == 1 {
                    let j = batch_indices[0];
                    let digest = crypto.keccak256(&encoded[j]);
                    computed_hashes[j] = Some(NodeHash::Hashed(H256(digest)));
                } else if batch_len > 1 {
                    let mut slices: [&[u8]; 8] = [&[]; 8];
                    for (slice, &j) in slices[..batch_len]
                        .iter_mut()
                        .zip(&batch_indices[..batch_len])
                    {
                        *slice = &encoded[j];
                    }
                    let mut digests = [[0u8; 32]; 8];
                    crypto.keccak256_batch(&slices[..batch_len], &mut digests[..batch_len]);
                    for (&j, digest) in batch_indices[..batch_len].iter().zip(&digests[..batch_len])
                    {
                        computed_hashes[j] = Some(NodeHash::Hashed(H256(*digest)));
                    }
                }

                // Append records before publishing cached hashes so a caught panic in `crypto`
                // above can never leave a node cached with an unpopulated accumulator.
                for (j, &cidx) in chunk.iter().enumerate() {
                    let (trie_idx, _, node_path, node, hash_lock) = &mut collected[cidx];
                    let node_path = core::mem::take(node_path);
                    let acc = &mut accs[*trie_idx];
                    if let Node::Leaf(leaf) = *node {
                        acc.push((node_path.concat(&leaf.partial), leaf.value.clone()));
                    }
                    acc.push((node_path, core::mem::take(&mut encoded[j])));
                    if let Some(hash) = computed_hashes[j] {
                        let _ = hash_lock.set(hash);
                    }
                }
            }
        }
    }

    pub fn compute_hash(&self, crypto: &(impl Crypto + ?Sized)) -> NodeHash {
        *self.compute_hash_ref(crypto)
    }

    pub fn compute_hash_ref(&self, crypto: &(impl Crypto + ?Sized)) -> &NodeHash {
        match self {
            NodeRef::Node(node, hash) => {
                if let Some(h) = hash.get() {
                    return h;
                }
                // Run (potentially parallel) child memoization before entering `OnceLock::get_or_init`
                // so Rayon work-stealing cannot re-enter the same lock and deadlock.
                let mut buf = Vec::new();
                node.memoize_hashes(&mut buf, crypto);
                hash.get_or_init(|| node.compute_hash(crypto))
            }
            NodeRef::Hash(hash) => hash,
        }
    }

    pub fn compute_hash_no_alloc(
        &self,
        buf: &mut Vec<u8>,
        crypto: &(impl Crypto + ?Sized),
    ) -> &NodeHash {
        match self {
            NodeRef::Node(node, hash) => {
                if let Some(h) = hash.get() {
                    return h;
                }
                // Run (potentially parallel) child memoization before entering `OnceLock::get_or_init`
                // so Rayon work-stealing cannot re-enter the same lock and deadlock.
                node.memoize_hashes(buf, crypto);
                hash.get_or_init(|| match node.as_ref() {
                    Node::Branch(n) => n.compute_hash_no_alloc(buf, crypto),
                    Node::Extension(n) => n.compute_hash_no_alloc(buf, crypto),
                    Node::Leaf(n) => n.compute_hash_no_alloc(buf, crypto),
                })
            }
            NodeRef::Hash(hash) => hash,
        }
    }

    /// Memoizes all unhashed nodes in this subtrie strictly on the calling thread (never
    /// dispatching onto the global Rayon pool), using depth-bucketed SIMD batch hashing
    /// when `crypto.supports_keccak256_batch()` is true.
    pub fn memoize_hashes_sequential(&self, buf: &mut Vec<u8>, crypto: &(impl Crypto + ?Sized)) {
        let NodeRef::Node(root_node, root_hash) = self else {
            return;
        };
        if root_hash.get().is_some() {
            return;
        }
        if matches!(root_node.as_ref(), Node::Leaf(_)) || !crypto.supports_keccak256_batch() {
            match root_node.as_ref() {
                Node::Branch(b) => {
                    for child in &b.choices {
                        child.memoize_hashes_sequential(buf, crypto);
                    }
                    let _ = root_hash.set(b.compute_hash_no_alloc(buf, crypto));
                }
                Node::Extension(e) => {
                    e.child.memoize_hashes_sequential(buf, crypto);
                    let _ = root_hash.set(e.compute_hash_no_alloc(buf, crypto));
                }
                Node::Leaf(l) => {
                    let _ = root_hash.set(l.compute_hash_no_alloc(buf, crypto));
                }
            }
            return;
        }
        self.memoize_hashes(buf, crypto);
    }

    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn memoize_hashes(&self, buf: &mut Vec<u8>, crypto: &(impl Crypto + ?Sized)) {
        let NodeRef::Node(root_node, root_hash) = self else {
            return;
        };
        if root_hash.get().is_some() {
            return;
        }
        // Fast path for a single leaf or scalar providers (e.g. zkVM guests): reuse `buf`
        // directly without allocating depth-bucketing scratch vectors.
        if matches!(root_node.as_ref(), Node::Leaf(_)) || !crypto.supports_keccak256_batch() {
            root_node.memoize_hashes(buf, crypto);
            let _ = root_hash.set(match root_node.as_ref() {
                Node::Branch(n) => n.compute_hash_no_alloc(buf, crypto),
                Node::Extension(n) => n.compute_hash_no_alloc(buf, crypto),
                Node::Leaf(n) => n.compute_hash_no_alloc(buf, crypto),
            });
            return;
        }

        // Collect all unhashed nodes with their tree depth in a single flat Vec so we avoid
        // per-level heap allocations (many storage tries only have a handful of dirty nodes).
        let mut collected: Vec<(usize, &Node, &OnceLock<NodeHash>)> = Vec::with_capacity(16);
        let mut stack: Vec<(usize, &Node, &OnceLock<NodeHash>)> = Vec::with_capacity(16);
        stack.push((0, root_node.as_ref(), root_hash));
        let mut max_depth: usize = 0;
        let mut depth_counts = [0usize; 66];
        while let Some((depth, node, hash)) = stack.pop() {
            if depth > max_depth {
                max_depth = depth;
            }
            if depth < depth_counts.len() {
                depth_counts[depth] += 1;
            }
            collected.push((depth, node, hash));
            let next_depth = depth + 1;
            match node {
                Node::Branch(b) => {
                    for child in &b.choices {
                        if let NodeRef::Node(cn, ch) = child
                            && ch.get().is_none()
                        {
                            stack.push((next_depth, cn.as_ref(), ch));
                        }
                    }
                }
                Node::Extension(e) => {
                    if let NodeRef::Node(cn, ch) = &e.child
                        && ch.get().is_none()
                    {
                        stack.push((next_depth, cn.as_ref(), ch));
                    }
                }
                Node::Leaf(_) => {}
            }
        }

        // Fast path for tiny subtries (no level bucketing needed).
        if collected.len() <= 2 || max_depth >= depth_counts.len() {
            collected.sort_unstable_by_key(|a| core::cmp::Reverse(a.0));
            for &(_, node, hash_lock) in &collected {
                let _ = hash_lock.set(node.compute_hash_no_alloc(buf, crypto));
            }
            return;
        }

        // Counting-sort node indices by depth (deepest levels first) using a stack buffer
        // for common small subtrees (<= 64 dirty nodes) with a heap fallback for larger ones.
        let mut offsets = [0usize; 67];
        let mut total = 0usize;
        for d in (0..=max_depth).rev() {
            offsets[d] = total;
            total += depth_counts[d];
        }
        let mut cursors = offsets;
        let mut stack_order = [0usize; 64];
        let mut heap_order = Vec::new();
        let order: &mut [usize] = if total <= stack_order.len() {
            &mut stack_order[..total]
        } else {
            heap_order.resize(total, 0);
            &mut heap_order[..total]
        };
        for (idx, &(depth, _, _)) in collected.iter().enumerate() {
            order[cursors[depth]] = idx;
            cursors[depth] += 1;
        }

        // Hash bottom-up, batching up to 8 encoded nodes (>= 32 bytes) per SIMD Keccak call.
        for d in (0..=max_depth).rev() {
            let start_idx = offsets[d];
            let end_idx = start_idx + depth_counts[d];
            let level = &order[start_idx..end_idx];
            for chunk in level.chunks(8) {
                buf.clear();
                let mut hash_ranges = [(0usize, 0usize); 8];
                let mut hash_targets: [Option<&OnceLock<NodeHash>>; 8] = [None; 8];
                let mut batch_len = 0usize;

                for &cidx in chunk {
                    let (_, node, hash_lock) = collected[cidx];
                    let start = buf.len();
                    node.encode_into_vec(buf);
                    let end = buf.len();
                    if end - start < 32 {
                        let _ = hash_lock.set(NodeHash::from_slice(&buf[start..end]));
                    } else {
                        hash_ranges[batch_len] = (start, end);
                        hash_targets[batch_len] = Some(hash_lock);
                        batch_len += 1;
                    }
                }

                if batch_len == 1 {
                    let (start, end) = hash_ranges[0];
                    let digest = crypto.keccak256(&buf[start..end]);
                    if let Some(lock) = hash_targets[0] {
                        let _ = lock.set(NodeHash::Hashed(H256(digest)));
                    }
                } else if batch_len > 1 {
                    let mut slices: [&[u8]; 8] = [&[]; 8];
                    for (slice, &(start, end)) in slices[..batch_len]
                        .iter_mut()
                        .zip(&hash_ranges[..batch_len])
                    {
                        *slice = &buf[start..end];
                    }
                    let mut digests = [[0u8; 32]; 8];
                    crypto.keccak256_batch(&slices[..batch_len], &mut digests[..batch_len]);
                    for (lock, digest) in
                        hash_targets[..batch_len].iter().zip(&digests[..batch_len])
                    {
                        if let Some(lock) = lock {
                            let _ = lock.set(NodeHash::Hashed(H256(*digest)));
                        }
                    }
                }
            }
        }
        buf.clear();
    }

    /// Resets the memoized hash of this Node
    ///
    /// This is used when mutating a node in place, in which case the memoized hash
    /// is not valid anymore.
    pub fn clear_hash(&mut self) {
        if let NodeRef::Node(_, hash) = self {
            hash.take();
        }
    }

    /// Recursively resets all memoized hashes in this [`NodeRef`] and any in-memory descendant
    /// [`NodeRef::Node`] subtrees, using an explicit stack to avoid call-stack overflow.
    pub fn clear_cached_hashes_recursive(&mut self) {
        if let NodeRef::Node(arc, hash) = self {
            hash.take();
            Arc::make_mut(arc).clear_cached_hashes_recursive();
        }
    }
}

impl Default for NodeRef {
    fn default() -> Self {
        Self::Hash(NodeHash::default())
    }
}

impl From<Node> for NodeRef {
    fn from(value: Node) -> Self {
        Self::Node(Arc::new(value), OnceLock::new())
    }
}

impl From<NodeHash> for NodeRef {
    fn from(value: NodeHash) -> Self {
        Self::Hash(value)
    }
}

impl From<Arc<Node>> for NodeRef {
    fn from(value: Arc<Node>) -> Self {
        Self::Node(value, OnceLock::new())
    }
}

impl PartialEq for NodeRef {
    fn eq(&self, other: &Self) -> bool {
        let mut buf = Vec::new();
        self.compute_hash_no_alloc(&mut buf, &NativeCrypto)
            == other.compute_hash_no_alloc(&mut buf, &NativeCrypto)
    }
}

pub enum ValueOrHash {
    Value(ValueRLP),
    Hash(NodeHash),
}

impl From<ValueRLP> for ValueOrHash {
    fn from(value: ValueRLP) -> Self {
        Self::Value(value)
    }
}

impl From<NodeHash> for ValueOrHash {
    fn from(value: NodeHash) -> Self {
        Self::Hash(value)
    }
}

/// Reference to an external node, known only by its hash, for a slot `path` nibbles above it.
///
/// An extension node covers the nibbles in between, so the node keeps its place in the trie. A
/// later external node under the same slot splits the extension where their paths part.
pub(crate) fn external_ref(path: Nibbles, hash: NodeHash) -> NodeRef {
    if path.is_empty() {
        hash.into()
    } else {
        Node::from(ExtensionNode::new(path, hash.into())).into()
    }
}

#[derive(
    Debug,
    Clone,
    PartialEq,
    serde::Serialize,
    serde::Deserialize,
    rkyv::Deserialize,
    rkyv::Serialize,
    rkyv::Archive,
)]
/// A Node in an Ethereum Compatible Patricia Merkle Trie
pub enum Node {
    Branch(Box<BranchNode>),
    Extension(ExtensionNode),
    Leaf(LeafNode),
}

impl Node {
    /// Conservative upper-bound estimate of the heap bytes owned by this single decoded [`Node`]
    /// (excluding unresolved child hashes and descendant subtrees), matching
    /// [`NodeRef::estimated_in_memory_bytes_bounded`].
    #[inline]
    pub fn estimated_in_memory_bytes(&self) -> Option<usize> {
        NodeRef::single_node_in_memory_bytes(self)
    }
}

impl Default for Node {
    fn default() -> Self {
        // empty leaf node as a placeholder
        Self::Leaf(LeafNode {
            partial: Nibbles::from_bytes(&[]),
            value: Vec::new(),
        })
    }
}

impl From<Box<BranchNode>> for Node {
    fn from(val: Box<BranchNode>) -> Self {
        Node::Branch(val)
    }
}

impl From<BranchNode> for Node {
    fn from(val: BranchNode) -> Self {
        Node::Branch(Box::new(val))
    }
}

impl From<ExtensionNode> for Node {
    fn from(val: ExtensionNode) -> Self {
        Node::Extension(val)
    }
}

impl From<LeafNode> for Node {
    fn from(val: LeafNode) -> Self {
        Node::Leaf(val)
    }
}

impl Node {
    /// Retrieves a value from the subtrie originating from this node given its path
    pub fn get(&self, db: &dyn TrieDB, path: Nibbles) -> Result<Option<ValueRLP>, TrieError> {
        match self {
            Node::Branch(n) => n.get(db, path),
            Node::Extension(n) => n.get(db, path),
            Node::Leaf(n) => n.get(path),
        }
    }

    /// Zero-allocation slice-cursor variant of [`get`](Self::get).
    #[inline]
    #[allow(clippy::indexing_slicing)]
    pub(crate) fn get_slice(
        &self,
        db: &dyn TrieDB,
        full_path: &[u8],
        pos: usize,
    ) -> Result<Option<ValueRLP>, TrieError> {
        match self {
            Node::Branch(n) => n.get_slice(db, full_path, pos),
            Node::Extension(n) => n.get_slice(db, full_path, pos),
            Node::Leaf(n) => n.get_slice(&full_path[pos..]),
        }
    }

    /// Inserts a value into the subtrie originating from this node.
    pub fn insert(
        &mut self,
        db: &dyn TrieDB,
        path: Nibbles,
        value: impl Into<ValueOrHash>,
    ) -> Result<(), TrieError> {
        let new_node = match self {
            Node::Branch(n) => {
                n.insert(db, path, value.into())?;
                Ok(None)
            }
            Node::Extension(n) => n.insert(db, path, value.into()),
            Node::Leaf(n) => n.insert(path, value.into()),
        };
        if let Some(new_node) = new_node? {
            *self = new_node;
        }
        Ok(())
    }

    /// Zero-allocation slice-cursor variant of [`insert`](Self::insert).
    #[inline]
    #[allow(clippy::indexing_slicing)]
    pub(crate) fn insert_slice(
        &mut self,
        db: &dyn TrieDB,
        full_path: &[u8],
        pos: usize,
        value: ValueOrHash,
    ) -> Result<(), TrieError> {
        let new_node = match self {
            Node::Branch(n) => {
                n.insert_slice(db, full_path, pos, value)?;
                Ok(None)
            }
            Node::Extension(n) => n.insert_slice(db, full_path, pos, value),
            Node::Leaf(n) => n.insert_slice(&full_path[pos..], value),
        };
        if let Some(new_node) = new_node? {
            *self = new_node;
        }
        Ok(())
    }

    /// Removes a value from the subtrie originating from this node given its path
    /// Returns a bool indicating if the new subtrie is empty, and the removed value if it existed in the subtrie
    pub fn remove(
        &mut self,
        db: &dyn TrieDB,
        path: Nibbles,
    ) -> Result<(bool, Option<ValueRLP>), TrieError> {
        let (new_root, value) = match self {
            Node::Branch(n) => n.remove(db, path),
            Node::Extension(n) => n.remove(db, path),
            Node::Leaf(n) => n.remove(path),
        }?;

        let is_trie_empty = new_root.is_none();
        if let Some(NodeRemoveResult::New(new_root)) = new_root {
            *self = new_root;
        }
        Ok((is_trie_empty, value))
    }

    /// Traverses own subtrie until reaching the node containing `path`
    /// Appends all encoded nodes traversed to `node_path` (including self)
    /// Only nodes with encoded len over or equal to 32 bytes are included
    pub fn get_path(
        &self,
        db: &dyn TrieDB,
        path: Nibbles,
        node_path: &mut Vec<Vec<u8>>,
    ) -> Result<(), TrieError> {
        match self {
            Node::Branch(n) => n.get_path(db, path, node_path),
            Node::Extension(n) => n.get_path(db, path, node_path),
            Node::Leaf(n) => n.get_path(node_path),
        }
    }

    /// Iteratively dismantles `self` and any last-remaining embedded `Arc<Node>` descendants
    /// using an explicit heap stack so dropping deeply nested malformed tries — even concurrently
    /// across cloned witnesses — cannot overflow the call stack.
    pub fn dispose_iteratively(self) {
        let mut stack = vec![self];
        while let Some(node) = stack.pop() {
            match node {
                Node::Branch(mut branch) => {
                    for choice in &mut branch.choices {
                        let prev = core::mem::take(choice);
                        if let NodeRef::Node(arc, _) = prev
                            && let Some(inner) = Arc::into_inner(arc)
                        {
                            stack.push(inner);
                        }
                    }
                }
                Node::Extension(mut ext) => {
                    let prev = core::mem::take(&mut ext.child);
                    if let NodeRef::Node(arc, _) = prev
                        && let Some(inner) = Arc::into_inner(arc)
                    {
                        stack.push(inner);
                    }
                }
                Node::Leaf(_) => {}
            }
        }
    }

    /// Recursively resets all memoized hashes in in-memory child [`NodeRef::Node`] entries using
    /// an explicit stack so deep tries cannot overflow the call stack.
    pub fn clear_cached_hashes_recursive(&mut self) {
        let mut stack: Vec<&mut Node> = vec![self];
        while let Some(node) = stack.pop() {
            match node {
                Node::Branch(branch) => {
                    for choice in &mut branch.choices {
                        if let NodeRef::Node(arc, hash) = choice {
                            hash.take();
                            stack.push(Arc::make_mut(arc));
                        }
                    }
                }
                Node::Extension(ext) => {
                    if let NodeRef::Node(arc, hash) = &mut ext.child {
                        hash.take();
                        stack.push(Arc::make_mut(arc));
                    }
                }
                Node::Leaf(_) => {}
            }
        }
    }

    /// Computes the node's hash
    pub fn compute_hash(&self, crypto: &(impl Crypto + ?Sized)) -> NodeHash {
        let mut buf = Vec::new();
        self.memoize_hashes(&mut buf, crypto);
        match self {
            Node::Branch(n) => n.compute_hash_no_alloc(&mut buf, crypto),
            Node::Extension(n) => n.compute_hash_no_alloc(&mut buf, crypto),
            Node::Leaf(n) => n.compute_hash_no_alloc(&mut buf, crypto),
        }
    }

    /// Computes the node's hash
    pub fn compute_hash_no_alloc(
        &self,
        buf: &mut Vec<u8>,
        crypto: &(impl Crypto + ?Sized),
    ) -> NodeHash {
        self.memoize_hashes(buf, crypto);
        match self {
            Node::Branch(n) => n.compute_hash_no_alloc(buf, crypto),
            Node::Extension(n) => n.compute_hash_no_alloc(buf, crypto),
            Node::Leaf(n) => n.compute_hash_no_alloc(buf, crypto),
        }
    }

    /// Recursively memoizes the hashes of all nodes of the subtrie that has
    /// `self` as root (post-order traversal). Under `std`, parallelizes across
    /// dirty top-level `BranchNode` children with Rayon while each child uses
    /// SIMD batched Keccak-256.
    pub fn memoize_hashes(&self, buf: &mut Vec<u8>, crypto: &(impl Crypto + ?Sized)) {
        match self {
            Node::Branch(n) => {
                #[cfg(all(feature = "std", not(target_os = "zkvm")))]
                {
                    let dirty = n
                        .choices
                        .iter()
                        .filter(|c| matches!(c, NodeRef::Node(_, h) if h.get().is_none()))
                        .count();
                    if dirty >= 3 && hashes_in_parallel() {
                        use rayon::prelude::*;
                        n.choices.par_iter().for_each(|child| {
                            if matches!(child, NodeRef::Node(_, h) if h.get().is_none()) {
                                let mut local_buf = Vec::with_capacity(4096);
                                child.memoize_hashes(&mut local_buf, crypto);
                            }
                        });
                        return;
                    }
                }
                for child in &n.choices {
                    child.memoize_hashes(buf, crypto);
                }
            }
            Node::Extension(n) => n.child.memoize_hashes(buf, crypto),
            _ => {}
        }
    }

    /// Recursively encodes all embedded nodes of the subtrie that has
    /// `self` as root.
    ///
    /// This won't encode nodes which are not embedded in `self`.
    pub fn encode_subtrie(&self, encoded: &mut Vec<NodeRLP>) -> Result<(), TrieError> {
        match self {
            Node::Branch(node) => {
                for choice in &node.choices {
                    if let NodeRef::Node(choice, _) = choice {
                        choice.encode_subtrie(encoded)?;
                    }
                }
            }
            Node::Extension(node) => {
                if let NodeRef::Node(child, _) = &node.child {
                    child.encode_subtrie(encoded)?;
                }
            }
            Node::Leaf(_) => {}
        };

        encoded.push(self.encode_to_vec());
        Ok(())
    }
}

/// Used as return type for `Node` remove operations that may resolve into either:
/// - a mutation of the `Node`
/// - a new `Node`
pub enum NodeRemoveResult {
    Mutated,
    New(Node),
}

/// Exercises the no_std `OnceLock`'s `unsafe` blocks directly so Miri reaches them
/// (`cargo miri test -p ethrex-trie --no-default-features --lib once_lock`).
#[cfg(all(test, not(feature = "std")))]
mod once_lock_tests {
    extern crate std;

    use super::OnceLock;
    use alloc::string::String;

    #[test]
    fn get_set_take_and_clone() {
        let mut cell: OnceLock<String> = OnceLock::new();
        assert!(cell.get().is_none());
        assert_eq!(cell.get_or_init(|| String::from("a")), "a");
        assert_eq!(cell.set(String::from("b")), Err(String::from("b")));
        let clone = cell.clone();
        assert!(clone == cell);
        assert_eq!(cell.take().as_deref(), Some("a"));
        assert!(cell.get().is_none());
        assert_eq!(clone.get().map(String::as_str), Some("a"));
        assert_eq!(cell.get_or_try_init(|| Err::<String, ()>(())), Err(()));
        assert!(cell.set(String::from("c")).is_ok());
        assert_eq!(cell.get().map(String::as_str), Some("c"));
    }

    /// Regression: `try_init` used to write the slot unconditionally after running
    /// `f`. If `f` initialized the same cell, the value it got a reference to was
    /// dropped while that reference was live. Without the fix, Miri reports the
    /// use-after-free under `--release` (in debug builds a `debug_assert!` fired first).
    #[test]
    #[should_panic(expected = "reentrant init")]
    fn reentrant_init_panics_instead_of_freeing_a_live_value() {
        let cell: OnceLock<String> = OnceLock::new();
        let mut inner: Option<&String> = None;
        cell.get_or_init(|| {
            inner = Some(cell.get_or_init(|| String::from("inner")));
            String::from("outer")
        });
        assert_eq!(inner.map(String::as_str), Some("inner"));
    }
}

#[cfg(test)]
mod commit_many_tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use alloc::vec;
    use ethrex_crypto::NativeCrypto;

    fn make_trie_node_ref(seed: u8, entries: usize) -> NodeRef {
        let mut trie = crate::Trie::new_temp();
        for i in 0..entries {
            let mut key = [0u8; 32];
            key[0] = seed.wrapping_add((i & 0x0f) as u8);
            key[1] = (i >> 4) as u8;
            key[2] = seed.wrapping_mul(31).wrapping_add(i as u8);
            key[31] = (i as u8).wrapping_mul(7);
            let value = if i % 5 == 0 {
                // Short value that may produce an inline (< 32B) leaf RLP.
                vec![(seed ^ i as u8).max(1)]
            } else {
                vec![seed.wrapping_add(i as u8); 40]
            };
            trie.insert(key.to_vec(), value).unwrap();
        }
        trie.root
    }

    #[test]
    fn commit_many_sequential_matches_commit_sequential() {
        // Test across 0, 1, 2, 16, and 25 tries mixing empty, single-leaf, inline,
        // deep branch/extension, pre-cached, and shared-Arc roots.
        for count in [0usize, 1, 2, 16, 25] {
            let mut single_roots: Vec<NodeRef> = Vec::with_capacity(count);
            let mut batch_roots: Vec<NodeRef> = Vec::with_capacity(count);
            let mut shared_holders: Vec<NodeRef> = Vec::new();
            let mut paths: Vec<Nibbles> = Vec::with_capacity(count);

            for i in 0..count {
                let entries = match i % 5 {
                    0 => 0,
                    1 => 1,
                    2 => 2,
                    3 => 7,
                    _ => 19,
                };
                let mut r_single = make_trie_node_ref(i as u8, entries);
                let mut r_batch = make_trie_node_ref(i as u8, entries);
                if i % 7 == 3 {
                    // Pre-cache hashes on both to test cached-node skipping.
                    let mut tmp = Vec::new();
                    r_single.commit_sequential(
                        Nibbles::from_hex(vec![(i % 16) as u8]),
                        &mut tmp,
                        &NativeCrypto,
                    );
                    tmp.clear();
                    r_batch.commit_sequential(
                        Nibbles::from_hex(vec![(i % 16) as u8]),
                        &mut tmp,
                        &NativeCrypto,
                    );
                } else if i % 7 == 4 {
                    // Hold an extra Arc reference so `ensure_unique_dirty` must split.
                    shared_holders.push(r_batch.clone());
                }
                single_roots.push(r_single);
                batch_roots.push(r_batch);
                paths.push(Nibbles::from_hex(vec![(i % 16) as u8]));
            }

            let mut expected_accs: Vec<Vec<(Nibbles, Vec<u8>)>> = vec![Vec::new(); count];
            let mut expected_hashes: Vec<NodeHash> = Vec::with_capacity(count);
            for i in 0..count {
                let h = single_roots[i].commit_sequential(
                    paths[i].clone(),
                    &mut expected_accs[i],
                    &NativeCrypto,
                );
                expected_hashes.push(h);
            }

            let mut actual_accs: Vec<Vec<(Nibbles, Vec<u8>)>> = vec![Vec::new(); count];
            {
                let mut pairs: Vec<(Nibbles, &mut NodeRef)> =
                    paths.iter().cloned().zip(batch_roots.iter_mut()).collect();
                NodeRef::commit_many_sequential(&mut pairs, &mut actual_accs, &NativeCrypto);
            }

            for i in 0..count {
                let actual_hash = batch_roots[i].compute_hash(&NativeCrypto);
                assert_eq!(
                    actual_hash, expected_hashes[i],
                    "root hash mismatch at count={count} idx={i}"
                );

                let exp_map: BTreeMap<Nibbles, Vec<u8>> =
                    expected_accs[i].iter().cloned().collect();
                let act_map: BTreeMap<Nibbles, Vec<u8>> = actual_accs[i].iter().cloned().collect();
                assert_eq!(
                    actual_accs[i].len(),
                    expected_accs[i].len(),
                    "emitted node count mismatch at count={count} idx={i}"
                );
                assert_eq!(
                    act_map, exp_map,
                    "emitted nodes mismatch at count={count} idx={i}"
                );
            }
            // Verify shared Arc holders stayed uncommitted / cache-isolated.
            for mut held in shared_holders {
                let mut held_acc = Vec::new();
                held.commit_sequential(Nibbles::from_hex(vec![0]), &mut held_acc, &NativeCrypto);
                assert!(!held_acc.is_empty());
            }
        }
    }

    #[test]
    fn commit_many_sequential_handles_inline_and_deep_tries() {
        let make_short_leaf = |val_len: usize| -> NodeRef {
            let mut trie = crate::Trie::new_temp();
            trie.insert(vec![0x01], vec![0xAB; val_len]).unwrap();
            trie.root
        };
        let make_deep = |depth: usize| -> NodeRef {
            let mut cur = NodeRef::Node(
                Arc::new(Node::Leaf(LeafNode::new(
                    Nibbles::from_hex(vec![1]),
                    vec![0x42; 32],
                ))),
                OnceLock::new(),
            );
            for d in 0..depth {
                let ext = ExtensionNode::new(Nibbles::from_hex(vec![(d % 16) as u8]), cur);
                cur = NodeRef::Node(Arc::new(Node::Extension(ext)), OnceLock::new());
            }
            cur
        };

        let mut single_roots = [
            make_short_leaf(1),  // inline (< 32B)
            make_short_leaf(25), // 31B inline boundary
            make_short_leaf(26), // 32B hashed boundary
            make_deep(70),       // > 66 levels deep (exercises fallback path)
        ];
        let mut batch_roots = [
            make_short_leaf(1),
            make_short_leaf(25),
            make_short_leaf(26),
            make_deep(70),
        ];
        let paths: Vec<Nibbles> = (0..single_roots.len())
            .map(|i| Nibbles::from_hex(vec![i as u8]))
            .collect();

        let mut expected_accs = vec![Vec::new(); single_roots.len()];
        let expected_hashes: Vec<NodeHash> = single_roots
            .iter_mut()
            .enumerate()
            .map(|(i, r)| {
                r.commit_sequential(paths[i].clone(), &mut expected_accs[i], &NativeCrypto)
            })
            .collect();

        let mut actual_accs = vec![Vec::new(); batch_roots.len()];
        {
            let mut pairs: Vec<(Nibbles, &mut NodeRef)> =
                paths.iter().cloned().zip(batch_roots.iter_mut()).collect();
            NodeRef::commit_many_sequential(&mut pairs, &mut actual_accs, &NativeCrypto);
        }

        for i in 0..single_roots.len() {
            assert_eq!(
                batch_roots[i].compute_hash(&NativeCrypto),
                expected_hashes[i]
            );
            let exp_map: BTreeMap<Nibbles, Vec<u8>> = expected_accs[i].iter().cloned().collect();
            let act_map: BTreeMap<Nibbles, Vec<u8>> = actual_accs[i].iter().cloned().collect();
            assert_eq!(actual_accs[i].len(), expected_accs[i].len());
            assert_eq!(act_map, exp_map);
        }
    }

    #[test]
    fn commit_budgeted_honors_zero_budget_and_matches_sequential() {
        let mut single_ref = make_trie_node_ref(7, 24);
        let mut single_budgeted = make_trie_node_ref(7, 24);
        let root_path = Nibbles::from_hex(vec![7]);

        // Zero budget on a dirty trie must commit nothing and return false.
        let mut acc = Vec::new();
        assert!(!single_budgeted.commit_sequential_budgeted(
            root_path.clone(),
            &mut acc,
            0,
            &NativeCrypto,
        ));
        assert!(acc.is_empty());
        assert!(single_budgeted.is_dirty());

        // Incremental budgeted commits with small budgets must match `commit_sequential`.
        while !single_budgeted.commit_sequential_budgeted(
            root_path.clone(),
            &mut acc,
            3,
            &NativeCrypto,
        ) {}
        assert!(!single_budgeted.is_dirty());
        // Zero budget on an already-clean trie returns true and emits nothing.
        let len_before = acc.len();
        assert!(single_budgeted.commit_sequential_budgeted(
            root_path.clone(),
            &mut acc,
            0,
            &NativeCrypto,
        ));
        assert_eq!(acc.len(), len_before);

        let mut expected_acc = Vec::new();
        let expected_hash =
            single_ref.commit_sequential(root_path, &mut expected_acc, &NativeCrypto);
        assert_eq!(single_budgeted.compute_hash(&NativeCrypto), expected_hash);
        let exp_map: BTreeMap<Nibbles, Vec<u8>> = expected_acc.iter().cloned().collect();
        let act_map: BTreeMap<Nibbles, Vec<u8>> = acc.iter().cloned().collect();
        assert_eq!(acc.len(), expected_acc.len());
        assert_eq!(act_map, exp_map);

        // `commit_many_sequential_budgeted` with max_nodes == 0 commits zero nodes and returns 0.
        let mut batch = [make_trie_node_ref(1, 10), make_trie_node_ref(2, 12)];
        let mut batch_ref = [make_trie_node_ref(1, 10), make_trie_node_ref(2, 12)];
        let paths = [Nibbles::from_hex(vec![1]), Nibbles::from_hex(vec![2])];
        let mut batch_accs = vec![Vec::new(); 2];
        {
            let mut pairs: Vec<(Nibbles, &mut NodeRef)> =
                paths.iter().cloned().zip(batch.iter_mut()).collect();
            assert_eq!(
                NodeRef::commit_many_sequential_budgeted(
                    &mut pairs,
                    &mut batch_accs,
                    0,
                    &NativeCrypto
                ),
                0
            );
        }
        assert!(batch_accs.iter().all(Vec::is_empty));
        assert!(batch.iter().all(NodeRef::is_dirty));

        while batch.iter().any(NodeRef::is_dirty) {
            let mut pairs: Vec<(Nibbles, &mut NodeRef)> =
                paths.iter().cloned().zip(batch.iter_mut()).collect();
            let committed = NodeRef::commit_many_sequential_budgeted(
                &mut pairs,
                &mut batch_accs,
                5,
                &NativeCrypto,
            );
            assert!(committed > 0 && committed <= 5);
        }

        let mut expected_batch_accs = vec![Vec::new(); 2];
        {
            let mut pairs: Vec<(Nibbles, &mut NodeRef)> =
                paths.iter().cloned().zip(batch_ref.iter_mut()).collect();
            NodeRef::commit_many_sequential(&mut pairs, &mut expected_batch_accs, &NativeCrypto);
        }
        for i in 0..2 {
            assert_eq!(
                batch[i].compute_hash(&NativeCrypto),
                batch_ref[i].compute_hash(&NativeCrypto)
            );
            let exp_map: BTreeMap<Nibbles, Vec<u8>> =
                expected_batch_accs[i].iter().cloned().collect();
            let act_map: BTreeMap<Nibbles, Vec<u8>> = batch_accs[i].iter().cloned().collect();
            assert_eq!(batch_accs[i].len(), expected_batch_accs[i].len());
            assert_eq!(act_map, exp_map);
        }
    }
}
