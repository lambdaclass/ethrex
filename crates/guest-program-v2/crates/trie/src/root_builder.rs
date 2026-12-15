//! The root of a trie built from scratch (`ethereum/merkle_patricia_trie.py:root`), without
//! general MPT inserts: the spec's `patricialize` runs over pairs in key order, where every
//! subtrie is a contiguous range of positions.
//!
//! Three sources of pairs share the builder. [`root`] takes arbitrary keys and sorts them once.
//! [`index_root`] takes the keys `rlp(0)..rlp(count - 1)` of the transactions, receipts and
//! withdrawals tries, whose order is known (`rlp(1)..rlp(127)`, then `rlp(0)`, then
//! `rlp(128)` on, each longer group above the last), so it reads each key and value from its
//! position and stores none: its memory is bounded by the trie's depth, not by `count`.
//! [`IndexLeaves`] takes the same keys for values that exist one at a time and are not kept
//! (the receipts): each is hashed into its leaf when it arrives, and only the leaf's
//! reference stays.
//!
//! `patricialize` recurses once per nibble of the longest key. Keys are arbitrary here, so the
//! recursion becomes an explicit task stack on the heap and no key length can reach the
//! 4 MiB stack.

use alloc::vec::Vec;
use core::cmp::Ordering;

use crypto::Crypto;
use primitives::chunks::Chunks;
use primitives::{Aligned, B256, rlp};

/// The longest value a node encoding holds in full before it is hashed. Longer values are
/// hashed where they lie with `Crypto::keccak256_parts`, so the node buffer, and with it the
/// heap, never grows with the largest transaction. 4 KiB keeps every ordinary transaction
/// (transfers about 110 bytes, contract calls a few hundred) and every withdrawal on the
/// one-shot hash and its repeat cache; past it, streaming costs about what copying does,
/// since both make one aligned copy of each block.
pub const STREAMED_VALUE: usize = 4096;

/// `keccak256(rlp(b""))`, the root of the empty trie.
pub const EMPTY_TRIE_ROOT: B256 = B256([
    0x56, 0xe8, 0x1f, 0x17, 0x1b, 0xcc, 0x55, 0xa6, 0xff, 0x83, 0x45, 0xe6, 0x92, 0xc0, 0xf8, 0x6e,
    0x5b, 0x48, 0xe0, 0x1b, 0x99, 0x6c, 0xad, 0xc0, 0x01, 0x62, 0x2f, 0xb5, 0xe3, 0x63, 0xb4, 0x21,
]);

/// `rlp.encode(Uint(index))`, the key of entry `index` in the transactions, receipts and
/// withdrawals tries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexKey {
    bytes: [u8; 9],
    len: u8,
}

impl IndexKey {
    pub fn new(index: u64) -> Self {
        let mut bytes = [0u8; 9];
        let digits = 8 - (index.leading_zeros() / 8) as usize;
        let len = match index {
            0 => {
                bytes[0] = 0x80;
                1
            }
            1..=0x7f => {
                bytes[0] = index as u8;
                1
            }
            _ => {
                bytes[0] = 0x80 + digits as u8;
                let be = index.to_be_bytes();
                for (byte, digit) in bytes.iter_mut().skip(1).zip(be.iter().skip(8 - digits)) {
                    *byte = *digit;
                }
                1 + digits
            }
        };
        Self {
            bytes,
            len: len as u8,
        }
    }
}

impl AsRef<[u8]> for IndexKey {
    fn as_ref(&self) -> &[u8] {
        self.bytes.get(..usize::from(self.len)).unwrap_or_default()
    }
}

/// The root of the trie that `trie_set(trie, key, value)` over `entries`, in order, then
/// `root(trie)` would give: a later entry replaces an earlier one with the same key. `None`
/// when a value that survives is empty, which the spec refuses (`_prepare_data` asserts every
/// encoded value is non-empty). Sorts `entries` by key.
pub fn root<K, V, C>(entries: &mut [(K, V)], crypto: &C) -> Option<B256>
where
    K: AsRef<[u8]>,
    V: AsRef<[u8]>,
    C: Crypto,
{
    // A stable sort keeps equal keys in insertion order, so the last one is the one `trie_set`
    // left in the spec's dict. Byte order is nibble order, and a key sorts before every key
    // it is a prefix of.
    entries.sort_by(|a, b| a.0.as_ref().cmp(b.0.as_ref()));
    let mut leaves: Vec<(&[u8], &[u8])> = Vec::with_capacity(entries.len());
    for (key, value) in entries.iter() {
        let entry = (key.as_ref(), value.as_ref());
        match leaves.last_mut() {
            Some(last) if last.0 == entry.0 => *last = entry,
            _ => leaves.push(entry),
        }
    }
    build_root(&Sorted(&leaves), crypto)
}

/// The root of the trie of `rlp(i) -> value(i)` for `i` in `0..count`, as [`root`] gives it,
/// without storing a key or a value. `None` when `value` gives `None` or an empty value for
/// some index.
pub fn index_root<V, F, C>(count: usize, value: F, crypto: &C) -> Option<B256>
where
    V: AsRef<[u8]>,
    F: Fn(usize) -> Option<V>,
    C: Crypto,
{
    build_root(&Indexed { count, value }, crypto)
}

/// The most bytes a leaf's encoding holds before its value: a list header, a hex-prefix path
/// of at most 18 nibbles with its header, and the value's header.
const LEAF_HEAD: usize = 9 + 11 + 9;

/// The trie of `rlp(i) -> value(i)` for `i` in `0..count`, as [`index_root`] gives it, for
/// values pushed one at a time in index order and dropped by the caller after each push. A
/// leaf's path depends only on its key and on `count` (it starts one nibble below the longest
/// prefix the key shares with a neighbour in key order), so each value is hashed into its leaf
/// on arrival and only the leaf's reference is kept: 35 bytes per entry, whatever the value's
/// size.
pub struct IndexLeaves {
    count: usize,
    /// Each pushed entry's leaf reference and the level it was built at.
    leaves: Chunks<(ChildRef, u8)>,
    /// The leaf's encoding up to its value, reused for every push.
    head: Vec<u8>,
    path: Vec<u8>,
}

impl IndexLeaves {
    pub fn new(count: usize) -> Self {
        Self {
            count,
            leaves: Chunks::new(),
            head: Vec::with_capacity(LEAF_HEAD),
            path: Vec::with_capacity(10),
        }
    }

    /// The entries pushed so far.
    pub fn len(&self) -> usize {
        self.leaves.len()
    }

    pub fn is_empty(&self) -> bool {
        self.leaves.is_empty()
    }

    /// Hashes `value`, the value of entry [`IndexLeaves::len`], into its leaf. `None`, and
    /// nothing kept, when all `count` entries are in or `value` is empty, which the spec
    /// refuses (`_prepare_data`).
    pub fn push<C: Crypto>(&mut self, value: &[u8], crypto: &C) -> Option<()> {
        let index = self.leaves.len();
        if index >= self.count || value.is_empty() {
            return None;
        }
        let key = IndexKey::new(index as u64);
        let key = key.as_ref();
        let level = leaf_level(self.count, index);
        hex_prefix(&mut self.path, key, level, 2 * key.len(), true);
        self.head.clear();
        rlp::write_list_header(
            &mut self.head,
            rlp::bytes_len(&self.path) + rlp::bytes_len(value),
        );
        rlp::write_bytes(&mut self.head, &self.path);
        // A single byte below 0x80 is its own encoding; any other value follows its header.
        let tail = match value {
            [byte] if *byte < 0x80 => {
                self.head.push(*byte);
                &[][..]
            }
            _ => {
                rlp::write_bytes_header(&mut self.head, value.len());
                value
            }
        };
        let reference = if self.head.len() + tail.len() < 32 {
            let mut inline = ChildRef {
                bytes: [0; 33],
                len: 0,
            };
            for (byte, encoded) in inline.bytes.iter_mut().zip(self.head.iter().chain(tail)) {
                *byte = *encoded;
            }
            inline.len = (self.head.len() + tail.len()) as u8;
            inline
        } else {
            ChildRef::hash(crypto.keccak256_parts(&[&self.head, tail]))
        };
        self.leaves.push((reference, level as u8)).map(|_| ())
    }

    /// The root, once every entry is in; `None` before.
    pub fn root<C: Crypto>(&self, crypto: &C) -> Option<B256> {
        if self.leaves.len() != self.count {
            return None;
        }
        build_root(
            &Prebuilt {
                count: self.count,
                leaves: &self.leaves,
            },
            crypto,
        )
    }
}

/// The index whose key is at `position` in key order among the keys of `0..count`:
/// `rlp(1)..rlp(127)` are the single bytes 0x01..0x7f, `rlp(0)` is 0x80, and every later key
/// starts with 0x81 or more and is big-endian within its length, so numeric order holds from
/// 128 on.
fn index_at(count: usize, position: usize) -> usize {
    let single_bytes = count.min(128).saturating_sub(1);
    match position.cmp(&single_bytes) {
        Ordering::Less => position + 1,
        Ordering::Equal => 0,
        Ordering::Greater => position,
    }
}

/// The inverse of [`index_at`].
fn position_of(count: usize, index: usize) -> usize {
    let single_bytes = count.min(128).saturating_sub(1);
    match index {
        0 => single_bytes,
        _ if index <= single_bytes => index - 1,
        _ => index,
    }
}

/// The nibble at which `patricialize` leaves entry `index`'s key alone in a leaf, among the
/// keys of `0..count`: one below the longest prefix it shares with a neighbour in key order,
/// where the last branch above it splits them, or the root for a single key. No key of an
/// index trie is a prefix of another, so every entry ends in a leaf.
fn leaf_level(count: usize, index: usize) -> usize {
    let position = position_of(count, index);
    let key = IndexKey::new(index as u64);
    let below_shared = |neighbour: usize| {
        let other = IndexKey::new(index_at(count, neighbour) as u64);
        shared_nibbles(key.as_ref(), other.as_ref(), 0) + 1
    };
    let before = position.checked_sub(1).map_or(0, below_shared);
    let after = if position + 1 < count {
        below_shared(position + 1)
    } else {
        0
    };
    before.max(after)
}

/// Pairs read by position, in strictly increasing key order.
trait Leaves {
    type Key: AsRef<[u8]>;
    type Value: AsRef<[u8]>;

    fn len(&self) -> usize;

    fn key(&self, position: usize) -> Self::Key;

    fn value(&self, position: usize) -> Option<Self::Value>;

    /// The reference of the leaf at `position` when the source built it itself at `level`;
    /// `None` has the builder encode it from [`Leaves::value`].
    fn prebuilt(&self, _position: usize, _level: usize) -> Option<ChildRef> {
        None
    }
}

/// The leaves [`IndexLeaves`] built.
struct Prebuilt<'a> {
    count: usize,
    leaves: &'a Chunks<(ChildRef, u8)>,
}

impl Leaves for Prebuilt<'_> {
    type Key = IndexKey;
    type Value = &'static [u8];

    fn len(&self) -> usize {
        self.count
    }

    fn key(&self, position: usize) -> IndexKey {
        IndexKey::new(index_at(self.count, position) as u64)
    }

    fn value(&self, _position: usize) -> Option<&'static [u8]> {
        None
    }

    /// A leaf built at another level than the builder's would give another root, so it is
    /// refused, and with no value the root is `None`.
    fn prebuilt(&self, position: usize, level: usize) -> Option<ChildRef> {
        let index = u32::try_from(index_at(self.count, position)).ok()?;
        let (reference, built_at) = self.leaves.get(index)?;
        (usize::from(*built_at) == level).then_some(*reference)
    }
}

/// Sorted pairs with distinct keys.
struct Sorted<'a>(&'a [(&'a [u8], &'a [u8])]);

impl<'a> Leaves for Sorted<'a> {
    type Key = &'a [u8];
    type Value = &'a [u8];

    fn len(&self) -> usize {
        self.0.len()
    }

    fn key(&self, position: usize) -> &'a [u8] {
        self.0.get(position).map_or(&[], |leaf| leaf.0)
    }

    fn value(&self, position: usize) -> Option<&'a [u8]> {
        self.0.get(position).map(|leaf| leaf.1)
    }
}

/// The pairs `rlp(i) -> value(i)` for `i` in `0..count`, in key order.
struct Indexed<F> {
    count: usize,
    value: F,
}

impl<F> Indexed<F> {
    fn index(&self, position: usize) -> usize {
        index_at(self.count, position)
    }
}

impl<V: AsRef<[u8]>, F: Fn(usize) -> Option<V>> Leaves for Indexed<F> {
    type Key = IndexKey;
    type Value = V;

    fn len(&self) -> usize {
        self.count
    }

    fn key(&self, position: usize) -> IndexKey {
        IndexKey::new(self.index(position) as u64)
    }

    fn value(&self, position: usize) -> Option<V> {
        (self.value)(self.index(position))
    }
}

fn build_root<L: Leaves, C: Crypto>(leaves: &L, crypto: &C) -> Option<B256> {
    let count = leaves.len();
    if count == 0 {
        return Some(EMPTY_TRIE_ROOT);
    }
    // Every buffer is allocated once, at its largest size: ZisK's bump allocator never frees,
    // so a buffer grown by doubling would cost up to twice its size again for each doubling.
    let mut longest_key = 0;
    let mut longest_value = 0;
    for position in 0..count {
        longest_key = longest_key.max(leaves.key(position).as_ref().len());
        let value_len = leaves
            .value(position)
            .map_or(0, |value| value.as_ref().len());
        longest_value = longest_value.max(value_len);
    }
    let path = longest_key.saturating_add(1);
    let path_item = rlp::header_len(path).saturating_add(path);
    // A value over STREAMED_VALUE leaves only its header in the buffer (at most 9 bytes, as
    // its node's list header): the buffer never grows with a value past that.
    let copied_value = longest_value.min(STREAMED_VALUE);
    let value_item = rlp::header_len(copied_value).saturating_add(copied_value);
    let leaf = path_item.saturating_add(value_item);
    let branch = (16 * 33usize).saturating_add(value_item);
    let extension = path_item.saturating_add(33);
    let node_payload = leaf.max(branch).max(extension);
    let node = rlp::header_len(node_payload)
        .saturating_add(node_payload)
        .max(9 + 16 * 33 + 9)
        .max(9 + path_item + 9);
    // Each pending task or reference belongs to a node on the path from the root to the node
    // being built, at most one level per nibble of the longest key and 17 tasks or 16
    // references per level; and pending visits and references cover disjoint sets of leaves.
    let levels = longest_key.saturating_mul(2).saturating_add(2);
    let tasks = levels
        .saturating_mul(17)
        .min(count.saturating_mul(3))
        .saturating_add(1);
    let references = levels.saturating_mul(16).min(count).saturating_add(1);
    // ZisK's keccak reads its input as 8-byte words, which cost far less aligned, so each node
    // is written from the first 8-aligned byte of its buffer.
    let node: Vec<u8> = Vec::with_capacity(node.saturating_add(7));
    let node_start = node.as_ptr().align_offset(8).min(7);
    let mut builder = Builder {
        crypto,
        leaves,
        node,
        node_start,
        path: Vec::with_capacity(path),
    };
    let top = builder.build(tasks, references)?;
    Some(match top.len {
        // The root node's encoding was at least 32 bytes: its reference is its hash.
        33 => B256::from_slice(top.bytes.get(1..).unwrap_or_default()).unwrap_or(B256::ZERO),
        _ => crypto.keccak256(top.as_slice()),
    })
}

/// What a parent embeds for a child (`encode_internal_node`): the child's own encoding when
/// it is shorter than 32 bytes, otherwise the 33-byte RLP string of its keccak.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChildRef {
    bytes: [u8; 33],
    len: u8,
}

/// [`ChildRef::EMPTY`] where the fills and compares read it ([`Aligned`]).
static EMPTY_REF: Aligned<ChildRef> = Aligned(ChildRef::EMPTY);

impl ChildRef {
    /// An empty slot of a branch: `rlp.encode(b"")`.
    pub(crate) const EMPTY: Self = {
        let mut bytes = [0u8; 33];
        bytes[0] = 0x80;
        Self { bytes, len: 1 }
    };

    /// [`ChildRef::EMPTY`], copied from its 8-aligned static.
    #[inline(always)]
    pub(crate) fn empty() -> Self {
        EMPTY_REF.0
    }

    /// The reference to a node of 32 bytes or more: the RLP string of its hash.
    #[inline]
    pub(crate) fn hash(hash: B256) -> Self {
        let mut bytes = [0u8; 33];
        bytes[0] = 0x80 + 32;
        if let Some(digits) = bytes.get_mut(1..) {
            digits.copy_from_slice(&hash.0);
        }
        Self { bytes, len: 33 }
    }

    /// A node's own encoding, which must be shorter than 32 bytes to be embedded.
    pub(crate) fn inline(encoding: &[u8]) -> Option<Self> {
        if encoding.len() >= 32 {
            return None;
        }
        let mut bytes = [0u8; 33];
        for (byte, encoded) in bytes.iter_mut().zip(encoding) {
            *byte = *encoded;
        }
        Some(Self {
            bytes,
            len: encoding.len() as u8,
        })
    }

    /// The hash a reference of 33 bytes holds.
    pub(crate) fn as_hash(&self) -> Option<B256> {
        match self.len {
            33 => B256::from_slice(self.bytes.get(1..)?),
            _ => None,
        }
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        self.bytes.get(..usize::from(self.len)).unwrap_or_default()
    }
}

/// Positions index the leaves in key order.
enum Task {
    /// Build the subtrie of the leaves at `start..end`, whose keys share their first `level`
    /// nibbles, and push its reference.
    Visit {
        start: usize,
        end: usize,
        level: usize,
    },
    /// Pop the child's reference and push the extension over nibbles `level..level + len` of
    /// the key at position `key`.
    Extension {
        key: usize,
        level: usize,
        len: usize,
    },
    /// Pop one reference per set bit of `occupied` (the children were pushed in nibble order)
    /// and push the branch, whose value is that of the leaf at position `value`, or empty.
    Branch { occupied: u16, value: Option<usize> },
}

struct Builder<'l, 'c, C, L> {
    crypto: &'c C,
    leaves: &'l L,
    /// The encoding of the node being built, from `node_start` on; reused for every node.
    node: Vec<u8>,
    node_start: usize,
    /// A hex-prefix path, reused likewise.
    path: Vec<u8>,
}

impl<C: Crypto, L: Leaves> Builder<'_, '_, C, L> {
    /// The reference of the root node, or `None` for an empty value. There is at least one
    /// leaf. Every task stays on the stack only while its subtrie is built, so the stacks hold
    /// at most 17 tasks and 16 references per level of the trie, whatever the leaf count:
    /// `tasks` and `references` are those bounds.
    fn build(&mut self, tasks: usize, references: usize) -> Option<ChildRef> {
        let mut tasks = Vec::with_capacity(tasks);
        tasks.push(Task::Visit {
            start: 0,
            end: self.leaves.len(),
            level: 0,
        });
        let mut refs: Vec<ChildRef> = Vec::with_capacity(references);
        while let Some(task) = tasks.pop() {
            match task {
                Task::Visit { start, end, level } => {
                    self.visit(start, end, level, &mut tasks, &mut refs)?
                }
                Task::Extension { key, level, len } => {
                    let child = refs.pop().unwrap_or_else(ChildRef::empty);
                    let key = self.leaves.key(key);
                    self.hex_prefix(key.as_ref(), level, level + len, false);
                    let payload = rlp::bytes_len(&self.path) + child.as_slice().len();
                    self.start_list(payload);
                    rlp::write_bytes(&mut self.node, &self.path);
                    self.node.extend_from_slice(child.as_slice());
                    refs.push(self.reference());
                }
                Task::Branch { occupied, value } => {
                    let mut children = [ChildRef::empty(); 16];
                    for (nibble, child) in children.iter_mut().enumerate().rev() {
                        // A missing reference leaves the slot empty, as filled: no second copy
                        // of the empty reference to fall back on.
                        if occupied & (1 << nibble) != 0
                            && let Some(reference) = refs.pop()
                        {
                            *child = reference;
                        }
                    }
                    let value = match value {
                        Some(position) => Some(self.leaf_value(position)?),
                        None => None,
                    };
                    let value = value.as_ref().map_or(&[][..], AsRef::as_ref);
                    let payload = children
                        .iter()
                        .map(|child| child.as_slice().len())
                        .sum::<usize>()
                        + rlp::bytes_len(value);
                    self.start_list(payload);
                    for child in &children {
                        self.node.extend_from_slice(child.as_slice());
                    }
                    let reference = self.end_with_value(value);
                    refs.push(reference);
                }
            }
        }
        refs.pop()
    }

    /// The value at `position`, or `None` when the spec would refuse it.
    fn leaf_value(&self, position: usize) -> Option<L::Value> {
        self.leaves
            .value(position)
            .filter(|value| !value.as_ref().is_empty())
    }

    /// One step of `patricialize` over the leaves at `start..end` (`start < end`) at `level`.
    fn visit(
        &mut self,
        start: usize,
        end: usize,
        level: usize,
        tasks: &mut Vec<Task>,
        refs: &mut Vec<ChildRef>,
    ) -> Option<()> {
        let leaves = self.leaves;
        let first = leaves.key(start);
        let first = first.as_ref();
        if end <= start + 1 {
            if let Some(reference) = leaves.prebuilt(start, level) {
                refs.push(reference);
                return Some(());
            }
            let value = self.leaf_value(start)?;
            let value = value.as_ref();
            self.hex_prefix(first, level, 2 * first.len(), true);
            let payload = rlp::bytes_len(&self.path) + rlp::bytes_len(value);
            self.start_list(payload);
            rlp::write_bytes(&mut self.node, &self.path);
            let reference = self.end_with_value(value);
            refs.push(reference);
            return Some(());
        }
        // The sorted range's first and last keys share exactly the prefix all its keys share.
        let shared = shared_nibbles(first, leaves.key(end - 1).as_ref(), level);
        if shared > 0 {
            tasks.push(Task::Extension {
                key: start,
                level,
                len: shared,
            });
            tasks.push(Task::Visit {
                start,
                end,
                level: level + shared,
            });
            return Some(());
        }
        // A key that ends here is a prefix of every other key in the range, so it sorts
        // first; it becomes the branch's value.
        let (value, mut child_start) = if 2 * first.len() == level {
            (Some(start), start + 1)
        } else {
            (None, start)
        };
        let mut groups = [(0usize, 0usize); 16];
        let mut occupied = 0u16;
        while child_start < end {
            let nibble = nibble_at(leaves.key(child_start).as_ref(), level);
            let group_end = group_end(leaves, child_start, end, level, nibble).max(child_start + 1);
            if let Some(group) = groups.get_mut(usize::from(nibble)) {
                *group = (child_start, group_end);
            }
            occupied |= 1 << nibble;
            child_start = group_end;
        }
        tasks.push(Task::Branch { occupied, value });
        // Pushed in reverse, so the lowest nibble's subtrie is built first and the references
        // land on `refs` in nibble order.
        for (nibble, &(group_start, group_end)) in groups.iter().enumerate().rev() {
            if occupied & (1 << nibble) != 0 {
                tasks.push(Task::Visit {
                    start: group_start,
                    end: group_end,
                    level: level + 1,
                });
            }
        }
        Some(())
    }

    /// `nibble_list_to_compact(key's nibbles from..to, is_leaf)` into `self.path`.
    fn hex_prefix(&mut self, key: &[u8], from: usize, to: usize, leaf: bool) {
        hex_prefix(&mut self.path, key, from, to, leaf);
    }

    /// Clears the node buffer, which `build_root` sized for the largest node, and writes the
    /// header of a list of `payload` bytes.
    fn start_list(&mut self, payload: usize) {
        self.node.clear();
        self.node.resize(self.node_start, 0);
        rlp::write_list_header(&mut self.node, payload);
    }

    /// Ends the node in `self.node`, a leaf or a branch, with its value and returns its
    /// reference. A value over [`STREAMED_VALUE`] bytes is not copied: the node buffer takes
    /// its header only, and the hash reads the value where it lies.
    fn end_with_value(&mut self, value: &[u8]) -> ChildRef {
        if value.len() <= STREAMED_VALUE {
            rlp::write_bytes(&mut self.node, value);
            return self.reference();
        }
        rlp::write_bytes_header(&mut self.node, value.len());
        let head = self.node.get(self.node_start..).unwrap_or_default();
        ChildRef::hash(self.crypto.keccak256_parts(&[head, value]))
    }

    /// The reference to the node in `self.node`.
    fn reference(&self) -> ChildRef {
        let mut child = ChildRef {
            bytes: [0; 33],
            len: 0,
        };
        let encoded = self.node.get(self.node_start..).unwrap_or_default();
        if encoded.len() < 32 {
            for (byte, encoded) in child.bytes.iter_mut().zip(encoded) {
                *byte = *encoded;
            }
            child.len = encoded.len() as u8;
        } else {
            child = ChildRef::hash(self.crypto.keccak256(encoded));
        }
        child
    }
}

/// `nibble_list_to_compact(key's nibbles from..to, is_leaf)` into `path`.
fn hex_prefix(path: &mut Vec<u8>, key: &[u8], from: usize, to: usize, leaf: bool) {
    path.clear();
    let flag = if leaf { 2 } else { 0 };
    let mut at = from;
    if to.saturating_sub(from) % 2 == 1 {
        path.push(16 * (flag + 1) + nibble_at(key, at));
        at += 1;
    } else {
        path.push(16 * flag);
    }
    while at < to {
        path.push(16 * nibble_at(key, at) + nibble_at(key, at + 1));
        at += 2;
    }
}

/// The first position in `from..to` whose key has a nibble above `nibble` at `level`. The keys
/// there are sorted and share their first `level` nibbles, so their nibbles at `level` do not
/// decrease and a binary search finds it.
fn group_end<L: Leaves>(leaves: &L, from: usize, to: usize, level: usize, nibble: u8) -> usize {
    let (mut low, mut high) = (from, to);
    while low < high {
        let middle = low + (high - low) / 2;
        if nibble_at(leaves.key(middle).as_ref(), level) <= nibble {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    low
}

/// Nibble `index` of `key`, high nibble first; 0 past the end (callers stay inside).
fn nibble_at(key: &[u8], index: usize) -> u8 {
    key.get(index / 2).map_or(0, |byte| {
        if index.is_multiple_of(2) {
            byte >> 4
        } else {
            byte & 0x0f
        }
    })
}

/// How many nibbles `a` and `b` share from nibble `level` on.
fn shared_nibbles(a: &[u8], b: &[u8], level: usize) -> usize {
    let end = 2 * a.len().min(b.len());
    let mut at = level;
    while at < end && nibble_at(a, at) == nibble_at(b, at) {
        at += 1;
    }
    at.saturating_sub(level)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crypto::HostCrypto;
    use primitives::hex;

    fn root_of(entries: &[(&[u8], &[u8])]) -> Option<B256> {
        let mut entries = entries.to_vec();
        root(&mut entries, &HostCrypto)
    }

    #[test]
    fn empty_trie_root_is_the_keccak_of_an_empty_string() {
        assert_eq!(HostCrypto.keccak256(&[0x80]), EMPTY_TRIE_ROOT);
        assert_eq!(root_of(&[]), Some(EMPTY_TRIE_ROOT));
    }

    #[test]
    fn index_keys_are_rlp_integers() {
        let cases: [(u64, &str); 8] = [
            (0, "80"),
            (1, "01"),
            (0x7f, "7f"),
            (0x80, "8180"),
            (0xff, "81ff"),
            (0x100, "820100"),
            (0xffff_ffff, "84ffffffff"),
            (u64::MAX, "88ffffffffffffffff"),
        ];
        for (index, expected) in cases {
            assert_eq!(
                hex::encode(IndexKey::new(index).as_ref()),
                expected,
                "{index}"
            );
        }
    }

    #[test]
    fn an_empty_surviving_value_is_refused() {
        assert_eq!(root_of(&[(b"a", b"")]), None);
        assert_eq!(root_of(&[(b"a", b"x"), (b"b", b"")]), None);
        // Replaced before the root is taken, as trie_set would.
        assert!(root_of(&[(b"a", b""), (b"a", b"x")]).is_some());
    }

    #[test]
    fn the_last_entry_for_a_key_wins() {
        let once = root_of(&[(b"k", b"second"), (b"z", b"1")]);
        let twice = root_of(&[(b"k", b"first"), (b"z", b"1"), (b"k", b"second")]);
        assert_eq!(once, twice);
        assert_ne!(once, root_of(&[(b"k", b"first"), (b"z", b"1")]));
    }

    #[test]
    fn insertion_order_does_not_change_the_root() {
        let keys: Vec<IndexKey> = (0..300).map(IndexKey::new).collect();
        let mut forward: Vec<(IndexKey, [u8; 3])> =
            keys.iter().map(|key| (*key, [7, 8, 9])).collect();
        let mut backward = forward.clone();
        backward.reverse();
        assert_eq!(
            root(&mut forward, &HostCrypto),
            root(&mut backward, &HostCrypto)
        );
    }

    #[test]
    fn nested_prefix_keys_build_without_recursion() {
        // Every key is a prefix of the next: a branch holding a value, then a one-nibble
        // extension, then the next branch, 6,000 levels deep. patricialize would recurse once
        // per level; the task stack keeps the depth on the heap.
        let bytes = vec![0u8; 3000];
        let entries: Vec<(&[u8], &[u8])> = (0..=bytes.len())
            .map(|len| (&bytes[..len], &b"v"[..]))
            .collect();
        let built = root_of(&entries);
        assert!(built.is_some());
        assert_ne!(built, Some(EMPTY_TRIE_ROOT));
    }

    /// splitmix64, so the random cases are the same on every run.
    fn next(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn index_entries(values: &[Vec<u8>]) -> Vec<(IndexKey, &[u8])> {
        (0..values.len())
            .map(|index| (IndexKey::new(index as u64), values[index].as_slice()))
            .collect()
    }

    #[test]
    fn index_root_agrees_with_the_sorted_builder() {
        let mut state = 0x1d3e_u64;
        let mut counts: Vec<usize> = (0..=300).collect();
        counts.extend([511, 512, 513, 1000, 4096, 65_535, 65_536, 65_537]);
        for _ in 0..40 {
            counts.push((next(&mut state) % 3000) as usize);
        }
        for count in counts {
            let values: Vec<Vec<u8>> = (0..count)
                .map(|_| {
                    let len = 1 + (next(&mut state) % 70) as usize;
                    (0..len).map(|_| next(&mut state) as u8).collect()
                })
                .collect();
            let mut entries = index_entries(&values);
            let sorted = root(&mut entries, &HostCrypto);
            let streamed = index_root(count, |index| values.get(index), &HostCrypto);
            assert_eq!(streamed, sorted, "{count} entries");
            assert!(streamed.is_some());
        }
    }

    #[test]
    fn index_root_refuses_an_empty_or_missing_value() {
        let values = [vec![1u8], vec![], vec![3]];
        assert_eq!(index_root(3, |index| values.get(index), &HostCrypto), None);
        let mut entries = index_entries(&values);
        assert_eq!(root(&mut entries, &HostCrypto), None);
        assert_eq!(
            index_root(4, |index| values[..1].get(index), &HostCrypto),
            None
        );
        assert_eq!(
            index_root(0, |_| None::<&[u8]>, &HostCrypto),
            Some(EMPTY_TRIE_ROOT)
        );
    }

    fn pushed_root(count: usize, values: &[Vec<u8>]) -> Option<B256> {
        let mut leaves = IndexLeaves::new(count);
        for value in values {
            leaves.push(value, &HostCrypto)?;
        }
        leaves.root(&HostCrypto)
    }

    #[test]
    fn index_leaves_agree_with_index_root() {
        let mut state = 0x7e57_u64;
        let mut counts: Vec<usize> = (0..=300).collect();
        counts.extend([511, 512, 513, 1000, 4096, 65_536, 65_537]);
        for _ in 0..20 {
            counts.push((next(&mut state) % 3000) as usize);
        }
        for count in counts {
            // Short values make inline leaves, single bytes below 0x80 are their own
            // encoding, and a few values pass STREAMED_VALUE.
            let values: Vec<Vec<u8>> = (0..count)
                .map(|_| {
                    let len = match next(&mut state) % 50 {
                        0 => STREAMED_VALUE + 1 + (next(&mut state) % 300) as usize,
                        1..=10 => 1,
                        _ => 1 + (next(&mut state) % 400) as usize,
                    };
                    (0..len).map(|_| next(&mut state) as u8).collect()
                })
                .collect();
            let expected = index_root(count, |index| values.get(index), &HostCrypto);
            assert!(expected.is_some());
            assert_eq!(pushed_root(count, &values), expected, "{count} entries");
        }
    }

    #[test]
    fn index_leaves_refuse_an_empty_extra_or_missing_value() {
        let mut leaves = IndexLeaves::new(2);
        assert_eq!(leaves.push(&[], &HostCrypto), None);
        assert_eq!(leaves.len(), 0);
        assert_eq!(leaves.push(&[1], &HostCrypto), Some(()));
        // One entry of two: no root yet.
        assert_eq!(leaves.root(&HostCrypto), None);
        assert_eq!(leaves.push(&[2], &HostCrypto), Some(()));
        assert_eq!(leaves.push(&[3], &HostCrypto), None);
        assert_eq!(leaves.len(), 2);
        let values = [vec![1u8], vec![2]];
        assert_eq!(
            leaves.root(&HostCrypto),
            index_root(2, |index| values.get(index), &HostCrypto)
        );
        assert_eq!(IndexLeaves::new(0).root(&HostCrypto), Some(EMPTY_TRIE_ROOT));
    }

    #[test]
    fn the_empty_reference_is_read_from_an_aligned_home() {
        assert_eq!(ChildRef::empty(), ChildRef::EMPTY);
        assert_eq!(ChildRef::empty().as_slice(), &[0x80][..]);
        assert_eq!(core::ptr::from_ref(&EMPTY_REF).addr() % 8, 0);
    }

    #[test]
    fn leaf_levels_match_the_builder() {
        // A leaf placed at another level than the builder's makes no root at all.
        let leaves: Chunks<(ChildRef, u8)> = {
            let mut chunks = Chunks::new();
            chunks.push((ChildRef::EMPTY, 0));
            chunks.push((ChildRef::EMPTY, 0));
            chunks
        };
        let prebuilt = Prebuilt {
            count: 2,
            leaves: &leaves,
        };
        assert_eq!(build_root(&prebuilt, &HostCrypto), None);
        // Neighbours in key order: 0x7f and 0x80 differ in the first nibble, 0x80 and
        // 0x8180 in the second, so rlp(0) of 129 keys sits at nibble 2.
        assert_eq!(leaf_level(129, 0), 2);
        // 0x7f shares its first nibble with 0x7e; 0x01 and 0x80 share none.
        assert_eq!(leaf_level(129, 127), 2);
        assert_eq!(leaf_level(2, 1), 1);
        assert_eq!(leaf_level(1, 0), 0);
        for count in [1usize, 2, 127, 128, 129, 300] {
            for index in 0..count {
                assert_eq!(index_at(count, position_of(count, index)), index);
            }
        }
    }

    #[test]
    fn index_positions_follow_key_order() {
        for count in [1usize, 2, 127, 128, 129, 256, 257, 70_000] {
            let leaves = Indexed {
                count,
                value: |_| None::<&[u8]>,
            };
            let mut previous: Option<IndexKey> = None;
            let mut seen = vec![false; count];
            for position in 0..count {
                let key = leaves.key(position);
                if let Some(previous) = previous {
                    assert!(previous.as_ref() < key.as_ref(), "{count} at {position}");
                }
                seen[leaves.index(position)] = true;
                previous = Some(key);
            }
            assert!(seen.iter().all(|seen| *seen), "{count}");
        }
    }
}
