//! Decoded trie nodes and the read walk over them (`incremental_mpt.py:MutableLeafNode`,
//! `MutableExtensionNode`, `MutableBranchNode`, `HashedNode`, `mpt_get`).
//!
//! Nodes live in an arena and point at their children by index, so a node reached from two
//! parents, in one trie or in several, is decoded once and shared. Paths and values stay where
//! they lie in the witness: a node holds slices of its own encoding, never copies.

use alloc::vec;
use alloc::vec::Vec;

use primitives::B256;
use primitives::chunks::Chunks;
use primitives::rlp::{self, Decoder, Item};

use crate::witness::WitnessIndex;

/// A node's index in the [`Arena`].
pub type NodeId = u32;

/// A branch slot or an extension's child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Child {
    /// No child: an empty reference.
    Empty,
    Node(NodeId),
    /// A 32-byte reference absent from the witness (the spec's `HashedNode`). The hash lies at
    /// this offset of the parent's encoding, which [`Node::placeholder_hash`] reads.
    Placeholder(u16),
}

/// A hex-prefix path as `compact_to_nibbles` reads it, left where it lies in the node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nibbles<'a> {
    /// The nibble beside the flag of an odd path.
    first: Option<u8>,
    /// The bytes after the flag byte, two nibbles each, high nibble first.
    packed: &'a [u8],
}

impl<'a> Nibbles<'a> {
    pub fn len(&self) -> usize {
        2 * self.packed.len() + usize::from(self.first.is_some())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Nibble `index`, or `None` past the end.
    pub fn get(&self, index: usize) -> Option<u8> {
        match (self.first, index.checked_sub(1)) {
            (Some(first), None) => Some(first),
            (Some(_), Some(rest)) => nibble(self.packed, rest),
            (None, _) => nibble(self.packed, index),
        }
    }

    /// Nibbles `index..` two to a byte, high nibble first: the bytes from the one holding
    /// nibble `index` on, and whether that nibble is the byte's low half. `None` for the
    /// nibble beside an odd path's flag, which these bytes do not hold.
    pub(crate) fn packed_from(&self, index: usize) -> Option<(&'a [u8], bool)> {
        let at = match self.first {
            Some(_) => index.checked_sub(1)?,
            None => index,
        };
        Some((self.packed.get(at / 2..)?, at % 2 == 1))
    }

    /// Whether the key's nibbles from `at` on start with this path; with `whole`, whether
    /// they are exactly this path.
    pub(crate) fn matches(&self, key: &[u8], at: usize, whole: bool) -> bool {
        let len = self.len();
        let Some(end) = at.checked_add(len) else {
            return false;
        };
        if end > 2 * key.len() || (whole && end != 2 * key.len()) {
            return false;
        }
        let mut at = at;
        if let Some(first) = self.first {
            if nibble(key, at) != Some(first) {
                return false;
            }
            at += 1;
        }
        let Some(rest) = key.get(at / 2..) else {
            return false;
        };
        if at.is_multiple_of(2) {
            // A secured trie's leaf always lands here: its path ends with the key.
            return rest
                .get(..self.packed.len())
                .is_some_and(|bytes| bytes == self.packed);
        }
        // Each byte of the path straddles two of the key's.
        rest.len() > self.packed.len()
            && self
                .packed
                .iter()
                .zip(rest.windows(2))
                .all(|(byte, pair)| match pair {
                    [high, low] => *byte == (high << 4) | (low >> 4),
                    _ => false,
                })
    }
}

/// How many nibbles `a` and `b`, each two to a byte with the high nibble first, share from
/// their start: at most `limit`, and at most as many as the shorter holds. Compared eight
/// bytes at a time.
pub(crate) fn common_nibbles(a: &[u8], b: &[u8], limit: usize) -> usize {
    let len = a.len().min(b.len()).min(limit.div_ceil(2));
    let word = |bytes: &[u8], at: usize| {
        bytes
            .get(at..)
            .and_then(|rest| rest.first_chunk::<8>())
            .map(|word| u64::from_le_bytes(*word))
    };
    let mut at = 0;
    while at < len {
        // Past the last whole word, one word ending at `len` overlaps bytes already equal.
        let start = if at + 8 <= len {
            at
        } else if len >= 8 {
            len - 8
        } else {
            break;
        };
        let (Some(x), Some(y)) = (word(a, start), word(b, start)) else {
            break;
        };
        let diff = x ^ y;
        if diff != 0 {
            let byte = (diff.trailing_zeros() / 8) as usize;
            let high_differs = (diff >> (8 * byte)) & 0xf0 != 0;
            return (2 * (start + byte) + usize::from(!high_differs)).min(limit);
        }
        at = start + 8;
    }
    while at < len {
        let (Some(x), Some(y)) = (a.get(at), b.get(at)) else {
            break;
        };
        let diff = x ^ y;
        if diff != 0 {
            return (2 * at + usize::from(diff & 0xf0 == 0)).min(limit);
        }
        at += 1;
    }
    (2 * at).min(limit)
}

/// `compact_to_nibbles`: the path and whether the flag marks a leaf. Only bits
/// 0x2 (leaf) and 0x1 (odd) of the flag nibble are read, and an even path's padding nibble is
/// ignored, whatever their values. `None` for an empty path string, which the spec's
/// `compact[0]` cannot index.
pub fn compact_to_nibbles(compact: &[u8]) -> Option<(Nibbles<'_>, bool)> {
    let (&flags, packed) = compact.split_first()?;
    let flag = flags >> 4;
    let first = (flag & 0x1 != 0).then_some(flags & 0x0f);
    Some((Nibbles { first, packed }, flag & 0x2 != 0))
}

#[derive(Clone, Copy, Debug)]
pub struct Node<'a> {
    /// The node's RLP as it lies in the witness: a whole entry, or an inline child inside one.
    pub encoding: &'a [u8],
    pub kind: NodeKind<'a>,
}

#[derive(Clone, Copy, Debug)]
pub enum NodeKind<'a> {
    /// A value that may be empty: an account or storage leaf with an empty value decodes, and
    /// the account or slot decode then fails it (`mpt_get`).
    Leaf { path: Nibbles<'a>, value: &'a [u8] },
    /// The child is a branch or a placeholder; the path is not empty.
    Extension { path: Nibbles<'a>, child: Child },
    /// `children` indexes [`Arena::children`]. An empty value is no value. `shaped`: decode read
    /// every slot of the encoding as `0x80` for an empty child or `0xa0` and 32 bytes for a
    /// placeholder or a node of 32 bytes or more, the slots the post-state writer writes for
    /// those children. Bit `n` of `mask` is set when slot `n` is a 32-byte reference (`0xa0` and
    /// 32 bytes). In a shaped branch every other slot is `0x80`, so slot `n` starts after the
    /// list header `n` bytes plus 32 for each set bit below `n`; in a branch that is not shaped,
    /// an embedded child's slot has another length, and no offset follows from the mask.
    Branch {
        children: u32,
        value: &'a [u8],
        shaped: bool,
        mask: u16,
    },
}

impl Node<'_> {
    /// The hash of a [`Child::Placeholder`] of this node.
    pub fn placeholder_hash(&self, offset: u16) -> Option<B256> {
        let start = usize::from(offset);
        B256::from_slice(self.encoding.get(start..start.checked_add(32)?)?)
    }
}

/// A read reached a node the witness does not hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placeholder;

/// A reach found a node that breaks the spec's node or depth rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Malformed;

impl From<rlp::DecodeError> for Malformed {
    fn from(_: rlp::DecodeError) -> Self {
        Malformed
    }
}

/// Why a read stopped without a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    /// It reached a reference the witness lacks.
    Placeholder,
    /// It reached a node that breaks the node or depth rules.
    Malformed,
}

impl From<Malformed> for ReadError {
    fn from(_: Malformed) -> Self {
        ReadError::Malformed
    }
}

/// Ids from here up name an inline node, by its index in [`Arena`]'s inline table; ids below
/// name a witness entry by its index.
pub(crate) const INLINE: NodeId = 1 << 29;

// A node's summary: what its check found, 0 before it. The low two bits are the kind.
const KIND: u64 = 3;
const LEAF: u64 = 1;
const EXTENSION: u64 = 2;
const BRANCH: u64 = 3;
/// The entry was checked as a root at depth 0 ([`Arena::root`]).
const AT_ROOT: u64 = 1 << 2;
// A leaf's and an extension's: the compact path's offset (bits 8-15) and bytes (16-31); the
// second item starts right after the path. A leaf's value item header's length in bits 5-7 (the
// value runs to the end).
// An extension's child: bit 3 when it is inline, bit 4 once reached, and the child's id in bits
// 32-63.
const CHILD_INLINE: u64 = 1 << 3;
const CHILD_REACHED: u64 = 1 << 4;
// A branch's: bit 3 when every slot is `0x80` or `0xa0` and 32 bytes (`shaped`), bit 4 when it
// has a value, the list header's length in bits 5-7, the slots holding a 32-byte reference in
// bits 8-23, the slots holding an inline child in bits 24-39, and its memo's index plus one in
// bits 40-63 (0: none yet).
const SHAPED: u64 = 1 << 3;
const HAS_VALUE: u64 = 1 << 4;

// A memo slot: 0 for a reference no reach has resolved; `id << 2 | REACHED` once resolved at the
// memo's depth; `ABSENT` for a reference to an entry the witness lacks; `id << 2 | KNOWN` for an
// inline child no reach has checked at the memo's depth.
const REACHED: u32 = 1;
const ABSENT: u32 = 2;
const KNOWN: u32 = 3;
/// A memo's depth before its first reach.
const NO_DEPTH: u32 = u32::MAX;

/// A branch's memo: slot `n` for child `n`, then its depth, bitwise inverted so that an
/// all-zero memo has no slot resolved and no depth ([`NO_DEPTH`]).
type Memo = [u32; MEMO_WORDS];
const MEMO_WORDS: usize = 17;
/// The memo word that holds the inverted depth.
const MEMO_DEPTH: usize = 16;

/// Memo indices stay below this, so that an index plus one fits a summary's bits 40-63.
const MEMO_LIMIT: usize = (1 << 24) - 1;

/// The most memos the array has room for: 65,536 times 68 bytes is 4.25 MiB, whatever the
/// witness pads itself with; past it, memos go to the chunks, so a witness padded with
/// branch-length entries cannot grow the array.
const MEMO_ROOM_CAP: usize = 1 << 16;

/// The memos of the checked branches: each holds the children its branch's reaches resolved,
/// and the depth they were checked at. A branch's entry can be reached at more than one depth,
/// and a child resolved at one depth is checked again at any other (`_resolve` decodes each
/// position afresh).
///
/// A branch gets its memo at its check ([`Arena::checked`]), so a reach writes the memo in place
/// and never rewrites the branch's summary. The memos lie in one array of words allocated zeroed
/// up front, whose room a new memo takes without a write, and past the room in chunks.
struct Memos {
    /// `room` memos, `MEMO_WORDS` words each. `vec!` of zero words allocates zeroed memory
    /// without writing it, which ZisK's allocator gives for free.
    words: Vec<u32>,
    room: usize,
    /// How many of the array's memos are taken.
    used: usize,
    more: Chunks<Memo>,
}

impl Memos {
    /// Room for `room` memos in the array (at most [`MEMO_LIMIT`]).
    fn with_room(room: usize) -> Self {
        let room = room.min(MEMO_LIMIT);
        Self {
            words: vec![0; room * MEMO_WORDS],
            room,
            used: 0,
            more: Chunks::new(),
        }
    }

    /// A new memo, with no slot resolved and no depth: its index, `None` at [`MEMO_LIMIT`].
    #[inline(always)]
    fn make(&mut self) -> Option<u32> {
        let index = self.used;
        if index < self.room {
            self.used = index + 1;
            return u32::try_from(index).ok();
        }
        self.make_more()
    }

    /// [`Memos::make`] past the array's room. Out of line: most witnesses never get here.
    #[cold]
    #[inline(never)]
    fn make_more(&mut self) -> Option<u32> {
        let index = self.room.checked_add(self.more.len())?;
        if index >= MEMO_LIMIT {
            return None;
        }
        self.more.push([0; MEMO_WORDS])?;
        u32::try_from(index).ok()
    }

    /// Memo `index`.
    #[inline(always)]
    fn get(&self, index: u32) -> Option<&Memo> {
        let at = index as usize * MEMO_WORDS;
        match self.words.get(at..at + MEMO_WORDS) {
            Some(memo) => memo.try_into().ok(),
            None => self
                .more
                .get(index.checked_sub(u32::try_from(self.room).ok()?)?),
        }
    }

    /// Memo `index`, to write.
    #[inline(always)]
    fn get_mut(&mut self, index: u32) -> Option<&mut Memo> {
        let at = index as usize * MEMO_WORDS;
        match self.words.get_mut(at..at + MEMO_WORDS) {
            Some(memo) => memo.try_into().ok(),
            None => self
                .more
                .get_mut(index.checked_sub(u32::try_from(self.room).ok()?)?),
        }
    }
}

/// A branch the post-state's lean pass splices ([`Arena::lean_branch`]).
#[derive(Clone, Copy)]
pub(crate) struct LeanBranch<'a> {
    pub(crate) encoding: &'a [u8],
    pub(crate) summary: u64,
    /// The slots holding a 32-byte reference; every other slot is `0x80`.
    pub(crate) mask: u16,
    /// The list header's length: slot `n` starts at `header + n + 32` times the set bits of
    /// `mask` below `n`.
    pub(crate) header: usize,
}

/// A secured trie's key length in nibbles (`SECURED_TRIE_KEY_NIBBLES`).
const KEY_NIBBLES: usize = 64;

/// An inline node: its encoding inside its parent's, and its summary.
#[derive(Clone, Copy)]
struct InlineNode<'a> {
    encoding: &'a [u8],
    summary: u64,
}

/// The trie nodes of a witness, as views on its entries' bytes: each node is checked when a
/// read, a write or a collapse first reaches it (`incremental_mpt.py:_resolve`), and only its
/// summary is kept, in its witness entry (or the inline table), with a memo of the children a
/// reach resolved.
pub struct Arena<'a> {
    index: WitnessIndex<'a>,
    inline: Chunks<InlineNode<'a>>,
    /// One memo per checked branch, made at its check; every read of a branch reads its memo.
    /// Room for one per entry as long as a branch ([`WitnessIndex::branch_sized`], 68 bytes
    /// each) up to [`MEMO_ROOM_CAP`], so only short or inline branches' memos, and those past
    /// the cap, go to the chunks, whose pushes cost more than a memo in the array; room for
    /// every entry would reserve memos for extensions and leaves too.
    memos: Memos,
    /// The depth rules of a secured trie apply (`_check_secured_path`).
    secured: bool,
}

impl Default for Arena<'_> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a> Arena<'a> {
    /// An arena over no witness entry.
    pub fn new() -> Self {
        Self::over(WitnessIndex::empty(), true)
    }

    /// An arena for the nodes of `index`'s entries, of secured tries or of plain ones.
    pub fn over(index: WitnessIndex<'a>, secured: bool) -> Self {
        let room = index.branch_sized().min(MEMO_ROOM_CAP);
        Self {
            index,
            inline: Chunks::new(),
            memos: Memos::with_room(room),
            secured,
        }
    }

    /// How many nodes a reach has checked: witness entries and inline nodes. Test builds and
    /// `test-hooks` only.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn checked_nodes(&self) -> usize {
        let entries = (0..self.index.node_count() as u32)
            .filter(|&id| {
                self.index
                    .entry(id)
                    .is_some_and(|entry| entry.summary & KIND != 0)
            })
            .count();
        entries
            + self
                .inline
                .iter()
                .filter(|node| node.summary & KIND != 0)
                .count()
    }

    /// Whether the depth rules of a secured trie apply.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn secured(&self) -> bool {
        self.secured
    }

    pub fn index(&self) -> &WitnessIndex<'a> {
        &self.index
    }

    /// The encoding and summary of node `id`.
    #[inline(always)]
    fn entry(&self, id: NodeId) -> Option<(&'a [u8], u64)> {
        if id < INLINE {
            let entry = self.index.entry(id)?;
            Some((entry.bytes, entry.summary))
        } else {
            let node = self.inline.get(id - INLINE)?;
            Some((node.encoding, node.summary))
        }
    }

    #[inline(always)]
    fn set_summary(&mut self, id: NodeId, summary: u64) -> Option<()> {
        if id < INLINE {
            self.index.set_summary(id, summary)
        } else {
            self.inline.get_mut(id - INLINE)?.summary = summary;
            Some(())
        }
    }

    /// Node `id`'s encoding, checked or not: an inline child no reach has checked has one.
    #[inline(always)]
    pub fn encoding(&self, id: NodeId) -> Option<&'a [u8]> {
        self.entry(id).map(|(encoding, _)| encoding)
    }

    /// Node `id` as its check found it; `None` for a node no reach has checked.
    pub fn node(&self, id: NodeId) -> Option<Node<'a>> {
        let (encoding, summary) = self.entry(id)?;
        Self::view(id, encoding, summary)
    }

    /// The 32-byte reference at `offset` of node `id`'s encoding, where a placeholder's lies.
    #[inline(always)]
    pub(crate) fn hash_at(&self, id: NodeId, offset: u16) -> Option<B256> {
        let start = usize::from(offset);
        B256::from_slice(self.encoding(id)?.get(start..start.checked_add(32)?)?)
    }

    /// The view of node `id`, whose encoding and summary the caller read.
    #[inline(always)]
    fn view(id: NodeId, encoding: &'a [u8], summary: u64) -> Option<Node<'a>> {
        let kind = match summary & KIND {
            LEAF => {
                let (path_at, after) = path_span(summary);
                let (path, _) = compact_to_nibbles(encoding.get(path_at..after)?)?;
                let header = usize::from((summary >> 5) as u8 & 7);
                NodeKind::Leaf {
                    path,
                    value: encoding.get(after + header..)?,
                }
            }
            EXTENSION => {
                let (path_at, after) = path_span(summary);
                let (path, _) = compact_to_nibbles(encoding.get(path_at..after)?)?;
                NodeKind::Extension {
                    path,
                    child: extension_child_view(summary, after),
                }
            }
            BRANCH => NodeKind::Branch {
                children: id,
                value: if summary & HAS_VALUE != 0 {
                    branch_value_of(encoding)?
                } else {
                    &[]
                },
                shaped: summary & SHAPED != 0,
                mask: (summary >> 8) as u16,
            },
            _ => return None,
        };
        Some(Node { encoding, kind })
    }

    /// The memo of branch `summary`: `None` for a branch with none, which only
    /// [`Arena::set_memo`]'s fallback ever sees.
    #[inline(always)]
    fn memo(&self, summary: u64) -> Option<&Memo> {
        let index = (summary >> 40) as u32;
        index.checked_sub(1).and_then(|index| self.memos.get(index))
    }

    /// Where slot `nibble` of branch `id` (`encoding`, `summary`) starts in its encoding.
    fn slot_offset(encoding: &[u8], summary: u64, nibble: u8) -> Option<usize> {
        let header = usize::from((summary >> 5) as u8 & 7);
        if summary & SHAPED != 0 {
            let refs = (summary >> 8) as u16 & ((1u16 << (nibble & 15)) - 1);
            return Some(header + usize::from(nibble) + 32 * refs.count_ones() as usize);
        }
        let mut items = encoding.get(header..)?;
        for _ in 0..nibble {
            items = skip_item(items)?;
        }
        Some(encoding.len() - items.len())
    }

    /// Child `nibble` of branch `id` as it stands, without a reach: a child a reach resolved, an
    /// inline child, or a placeholder for a reference no reach resolved or the witness lacks.
    pub fn child(&self, id: NodeId, nibble: u8) -> Option<Child> {
        let (encoding, summary) = self.entry(id)?;
        if summary & KIND != BRANCH || nibble > 15 {
            return None;
        }
        let bit = 1u64 << nibble;
        let refs = summary >> 8;
        let inline = summary >> 24;
        if (refs | inline) & bit == 0 {
            return Some(Child::Empty);
        }
        if let Some(memo) = self.memo(summary) {
            let slot = memo[usize::from(nibble & 15)];
            if slot & 3 == REACHED || slot & 3 == KNOWN {
                return Some(Child::Node(slot >> 2));
            }
        }
        let at = Self::slot_offset(encoding, summary, nibble)?;
        Some(Child::Placeholder(u16::try_from(at + 1).ok()?))
    }

    /// The 16 children of branch `id`, as [`Arena::child`] gives each, read in one pass: its
    /// entry and memo once, and each slot's offset from the one before. `None` for a node that
    /// is not a branch.
    pub fn children(&self, id: NodeId) -> Option<impl Iterator<Item = Child> + use<>> {
        let (encoding, summary) = self.entry(id)?;
        if summary & KIND != BRANCH {
            return None;
        }
        let memo = self.memo(summary).copied();
        let refs = (summary >> 8) as u16;
        let occupied = refs | (summary >> 24) as u16;
        let shaped = summary & SHAPED != 0;
        let mut at = usize::from((summary >> 5) as u8 & 7);
        let mut children = [Child::Empty; 16];
        for (nibble, child) in children.iter_mut().enumerate() {
            let bit = 1u16 << nibble;
            if occupied & bit != 0 {
                *child = match memo.map(|memo| memo[nibble]) {
                    Some(slot) if slot & 3 == REACHED || slot & 3 == KNOWN => {
                        Child::Node(slot >> 2)
                    }
                    _ => Child::Placeholder(u16::try_from(at + 1).ok()?),
                };
            }
            // The next slot: in a shaped branch 33 bytes past a reference and 1 past an empty
            // slot; else past this slot's item.
            at = if shaped {
                at + if refs & bit != 0 { 33 } else { 1 }
            } else {
                encoding.len() - skip_item(encoding.get(at..)?)?.len()
            };
        }
        Some(children.into_iter())
    }

    /// Which children of branch `id` are not [`Child::Empty`], bit `nibble` for each.
    #[inline(always)]
    pub(crate) fn occupied_mask(&self, id: NodeId) -> Option<u16> {
        let (_, summary) = self.entry(id)?;
        (summary & KIND == BRANCH).then_some((summary >> 8) as u16 | (summary >> 24) as u16)
    }

    /// How many children of branch `id` are not [`Child::Empty`].
    pub fn occupied(&self, id: NodeId) -> Option<usize> {
        Some(self.occupied_mask(id)?.count_ones() as usize)
    }

    /// The hash of the witness entry node `id` is, `None` for an inline node.
    #[inline(always)]
    pub fn entry_hash(&self, id: NodeId) -> Option<B256> {
        (id < INLINE).then(|| self.index.node_hash(id)).flatten()
    }

    /// [`Arena::entry_hash`] where it lies.
    #[inline(always)]
    pub(crate) fn entry_hash_ref(&self, id: NodeId) -> Option<&B256> {
        (id < INLINE)
            .then(|| self.index.node_hash_ref(id))
            .flatten()
    }

    /// Whether every node is its witness entry's: true while the index's entries stay below
    /// [`INLINE`].
    #[inline(always)]
    pub(crate) fn entries_kept(&self) -> bool {
        self.index.node_count() < INLINE as usize
    }

    /// `_resolve(root, 0)`: the trie whose root is `hash`, its root node checked at depth 0;
    /// `None` when the witness has no node for it. The entry `0x80` is the empty node.
    pub(crate) fn root(&mut self, hash: &B256) -> Result<Option<Child>, Malformed> {
        let Some((index, entry)) = self.index.node_entry(hash) else {
            return Ok(None);
        };
        if index >= INLINE {
            return Err(Malformed);
        }
        if entry.bytes == [0x80] {
            return Ok(Some(Child::Empty));
        }
        if entry.summary & AT_ROOT != 0 {
            return Ok(Some(Child::Node(index)));
        }
        let summary = self.checked(index, entry.bytes, entry.summary)?;
        if !self.fits(entry.bytes, summary, 0) {
            return Err(Malformed);
        }
        self.set_summary(index, summary | AT_ROOT)
            .ok_or(Malformed)?;
        Ok(Some(Child::Node(index)))
    }

    /// Branch `id` when the post-state's lean pass can splice it: checked, in the writer's shape
    /// (`SHAPED`: every slot `0x80` or `0xa0` and 32 bytes) and with no value, so its witness
    /// encoding is what the writer writes for it. Its encoding, summary, reference mask and list
    /// header's length.
    #[inline(always)]
    pub(crate) fn lean_branch(&self, id: NodeId) -> Option<LeanBranch<'a>> {
        let (encoding, summary) = self.entry(id)?;
        if summary & (KIND | SHAPED | HAS_VALUE) != BRANCH | SHAPED {
            return None;
        }
        Some(LeanBranch {
            encoding,
            summary,
            mask: (summary >> 8) as u16,
            header: usize::from((summary >> 5) as u8 & 7),
        })
    }

    /// [`Arena::reach_child`] of branch `id` from the encoding and summary
    /// [`Arena::lean_branch`] read, without reading its entry again, and the branch's summary
    /// after it: a reach that makes the branch's memo writes the memo's index into the entry's.
    #[inline(always)]
    pub(crate) fn reach_lean_slot(
        &mut self,
        id: NodeId,
        encoding: &'a [u8],
        summary: u64,
        nibble: u8,
        depth: usize,
    ) -> Result<(Child, u64), Malformed> {
        let child = self.reach_slot(id, encoding, summary, nibble, depth)?;
        if summary >> 40 == 0 {
            return Ok((child, self.entry(id).ok_or(Malformed)?.1));
        }
        Ok((child, summary))
    }

    /// `_resolve(branch.children[nibble], depth)`: child `nibble` of branch `id`, reached at
    /// `depth`, checked at its first reach from this slot.
    pub(crate) fn reach_child(
        &mut self,
        id: NodeId,
        nibble: u8,
        depth: usize,
    ) -> Result<Child, Malformed> {
        let (encoding, summary) = self.entry(id).ok_or(Malformed)?;
        if summary & KIND != BRANCH {
            return Err(Malformed);
        }
        self.reach_slot(id, encoding, summary, nibble, depth)
    }

    /// `_resolve` of the placeholder at `offset` of node `parent`'s encoding, a branch slot's
    /// reference or an extension's child, reached at `depth`: what [`Arena::reach_child`] or
    /// [`Arena::reach_extension_child`] gives for it.
    pub(crate) fn reach_placeholder(
        &mut self,
        parent: NodeId,
        offset: u16,
        depth: usize,
    ) -> Result<Child, Malformed> {
        let (encoding, summary) = self.entry(parent).ok_or(Malformed)?;
        match summary & KIND {
            EXTENSION => self.reach_extension(parent, encoding, summary, depth),
            BRANCH => {
                let nibble = Self::slot_at(encoding, summary, offset).ok_or(Malformed)?;
                self.reach_slot(parent, encoding, summary, nibble, depth)
            }
            _ => Err(Malformed),
        }
    }

    /// The slot of branch `encoding` (`summary`) whose reference starts at `offset`, where
    /// [`Child::Placeholder`] puts it: one past the slot's `0xa0`.
    fn slot_at(encoding: &[u8], summary: u64, offset: u16) -> Option<u8> {
        let target = usize::from(offset).checked_sub(1)?;
        let mut at = usize::from((summary >> 5) as u8 & 7);
        if summary & SHAPED != 0 {
            let refs = (summary >> 8) as u16;
            for nibble in 0..16u8 {
                if at == target {
                    return (refs & (1 << nibble) != 0).then_some(nibble);
                }
                at += if refs & (1 << nibble) != 0 { 33 } else { 1 };
            }
            return None;
        }
        for nibble in 0..16u8 {
            if at == target {
                return Some(nibble);
            }
            at = encoding.len() - skip_item(encoding.get(at..)?)?.len();
        }
        None
    }

    /// [`Arena::reach_child`] of branch `id` whose encoding and summary the caller read.
    #[inline(always)]
    fn reach_slot(
        &mut self,
        id: NodeId,
        encoding: &'a [u8],
        summary: u64,
        nibble: u8,
        depth: usize,
    ) -> Result<Child, Malformed> {
        if nibble > 15 {
            return Err(Malformed);
        }
        let bit = 1u64 << nibble;
        let is_ref = (summary >> 8) & bit != 0;
        let is_inline = (summary >> 24) & bit != 0;
        if !is_ref && !is_inline {
            return Ok(Child::Empty);
        }
        let (memo, memo_depth) = match self.memo(summary) {
            Some(memo) => (memo[usize::from(nibble)], !memo[MEMO_DEPTH]),
            None => (0, NO_DEPTH),
        };
        let depth_code = u32::try_from(depth).map_err(|_| Malformed)?;
        // Whether a child resolved now may be kept as resolved at the memo's depth.
        let keeps = memo_depth == depth_code || memo_depth == NO_DEPTH;
        match memo & 3 {
            REACHED => {
                let child = memo >> 2;
                if memo_depth != depth_code {
                    self.reach_again(child, depth)?;
                }
                return Ok(Child::Node(child));
            }
            KNOWN => {
                let child = memo >> 2;
                self.reach_inline(child, depth)?;
                if keeps {
                    self.set_memo(id, summary, nibble, (child << 2) | REACHED, depth_code)?;
                }
                return Ok(Child::Node(child));
            }
            _ => {}
        }
        let at = Self::slot_offset(encoding, summary, nibble).ok_or(Malformed)?;
        let offset = u16::try_from(at + 1).map_err(|_| Malformed)?;
        if memo == ABSENT {
            return Ok(Child::Placeholder(offset));
        }
        let hash: &[u8; 32] = encoding
            .get(at + 1..at + 33)
            .and_then(|hash| hash.try_into().ok())
            .ok_or(Malformed)?;
        match self.reach_entry(hash, depth)? {
            Some((child, _)) => {
                if keeps {
                    self.set_memo(id, summary, nibble, (child << 2) | REACHED, depth_code)?;
                }
                Ok(Child::Node(child))
            }
            None => {
                self.set_memo(id, summary, nibble, ABSENT, NO_DEPTH)?;
                Ok(Child::Placeholder(offset))
            }
        }
    }

    /// A child already checked, reached again at `depth`, a depth its memo was not written at:
    /// its depth rules at `depth`.
    #[cold]
    #[inline(never)]
    fn reach_again(&self, id: NodeId, depth: usize) -> Result<(), Malformed> {
        let (encoding, summary) = self.entry(id).ok_or(Malformed)?;
        if summary & KIND == 0 || !self.fits(encoding, summary, depth) {
            return Err(Malformed);
        }
        Ok(())
    }

    /// `_resolve_extension_child(extension, depth)`: the child of extension `id`, reached at
    /// `depth`, which must be a branch.
    pub(crate) fn reach_extension_child(
        &mut self,
        id: NodeId,
        depth: usize,
    ) -> Result<Child, Malformed> {
        let (encoding, summary) = self.entry(id).ok_or(Malformed)?;
        if summary & KIND != EXTENSION {
            return Err(Malformed);
        }
        self.reach_extension(id, encoding, summary, depth)
    }

    /// [`Arena::reach_extension_child`] of extension `id` whose encoding and summary the caller
    /// read.
    #[inline(always)]
    fn reach_extension(
        &mut self,
        id: NodeId,
        encoding: &'a [u8],
        summary: u64,
        depth: usize,
    ) -> Result<Child, Malformed> {
        if summary & CHILD_REACHED != 0 {
            return Ok(Child::Node((summary >> 32) as u32));
        }
        let (child, child_summary) = if summary & CHILD_INLINE != 0 {
            let child = (summary >> 32) as u32;
            (child, self.reach_inline(child, depth)?)
        } else {
            let (_, at) = path_span(summary);
            let hash: &[u8; 32] = encoding
                .get(at + 1..at + 33)
                .and_then(|hash| hash.try_into().ok())
                .ok_or(Malformed)?;
            match self.reach_entry(hash, depth)? {
                Some(reached) => reached,
                None => {
                    return Ok(Child::Placeholder(
                        u16::try_from(at + 1).map_err(|_| Malformed)?,
                    ));
                }
            }
        };
        if child_summary & KIND != BRANCH {
            return Err(Malformed);
        }
        let summary = (summary & 0xffff_ffff) | CHILD_REACHED | (u64::from(child) << 32);
        self.set_summary(id, summary).ok_or(Malformed)?;
        Ok(Child::Node(child))
    }

    /// Node `id`, which a write or a collapse reaches at `depth` through a child its parent's
    /// view gave (a node a reach resolved at another depth, or an inline child no reach has
    /// checked): checked if it is not, its depth rules held at `depth`, and its view.
    pub(crate) fn reach_node(&mut self, id: NodeId, depth: usize) -> Result<Node<'a>, Malformed> {
        let (encoding, summary) = self.entry(id).ok_or(Malformed)?;
        let summary = self.checked(id, encoding, summary)?;
        if !self.fits(encoding, summary, depth) {
            return Err(Malformed);
        }
        Self::view(id, encoding, summary).ok_or(Malformed)
    }

    /// The witness entry the reference `hash` names, reached at `depth` below the root: checked,
    /// and its depth rules held; `None` when the witness lacks it. Its id and summary.
    #[inline(always)]
    fn reach_entry(
        &mut self,
        hash: &[u8; 32],
        depth: usize,
    ) -> Result<Option<(NodeId, u64)>, Malformed> {
        let Some((index, entry)) = self.index.node_in_place(hash) else {
            return Ok(None);
        };
        // Below the root a node shorter than a hash is embedded in its parent (`_resolve`).
        if entry.bytes.len() < 32 || index >= INLINE {
            return Err(Malformed);
        }
        let summary = self.checked(index, entry.bytes, entry.summary)?;
        if !self.fits(entry.bytes, summary, depth) {
            return Err(Malformed);
        }
        Ok(Some((index, summary)))
    }

    /// Inline node `id`, reached at `depth`: checked, and its depth rules held. Its summary.
    fn reach_inline(&mut self, id: NodeId, depth: usize) -> Result<u64, Malformed> {
        let (encoding, summary) = self.entry(id).ok_or(Malformed)?;
        let summary = self.checked(id, encoding, summary)?;
        if !self.fits(encoding, summary, depth) {
            return Err(Malformed);
        }
        Ok(summary)
    }

    /// Node `id`'s summary, checking the node first if no reach has (`_decode_witness_node`).
    #[inline(always)]
    fn checked(&mut self, id: NodeId, encoding: &'a [u8], summary: u64) -> Result<u64, Malformed> {
        if summary & KIND != 0 {
            return Ok(summary);
        }
        // A full branch, the most common node, is read at fixed offsets here; any other node
        // takes the general check, out of line.
        let summary = match full_branch(encoding) {
            Some(summary) => summary,
            None => self.check(encoding)?,
        };
        let summary = self.with_memo(summary).ok_or(Malformed)?;
        self.set_summary(id, summary).ok_or(Malformed)?;
        Ok(summary)
    }

    /// `summary` given a memo of its own if it is a branch's without one (a branch with inline
    /// children has its memo from [`Arena::check_branch`]); any other summary as it is.
    #[inline(always)]
    fn with_memo(&mut self, summary: u64) -> Option<u64> {
        if summary & KIND != BRANCH || summary >> 40 != 0 {
            return Some(summary);
        }
        let index = self.memos.make()?;
        Some(summary | ((u64::from(index) + 1) << 40))
    }

    /// Writes slot `nibble` of branch `id`'s memo, and sets the memo's depth to `depth` while it
    /// has none (`NO_DEPTH` leaves it unset).
    fn set_memo(
        &mut self,
        id: NodeId,
        summary: u64,
        nibble: u8,
        slot: u32,
        depth: u32,
    ) -> Result<(), Malformed> {
        let nibble = usize::from(nibble & 15);
        let index = match ((summary >> 40) as u32).checked_sub(1) {
            Some(index) => index,
            None => self.memo_after_check(id, summary)?,
        };
        let memo = self.memos.get_mut(index).ok_or(Malformed)?;
        if memo[MEMO_DEPTH] == !NO_DEPTH {
            memo[MEMO_DEPTH] = !depth;
        }
        memo[nibble] = slot;
        Ok(())
    }

    /// A memo for branch `id` (`summary`), which its check did not give one, written into its
    /// summary: never reached while every branch is checked through [`Arena::checked`], and kept
    /// so that a branch that was not still gets one.
    #[cold]
    #[inline(never)]
    fn memo_after_check(&mut self, id: NodeId, summary: u64) -> Result<u32, Malformed> {
        let index = self.memos.make().ok_or(Malformed)?;
        let summary = (summary & ((1 << 40) - 1)) | ((u64::from(index) + 1) << 40);
        self.set_summary(id, summary).ok_or(Malformed)?;
        Ok(index)
    }

    /// `_check_secured_path(node, depth)` in a secured trie: a leaf's path ends at nibble 64, an
    /// extension's before it, and a branch lies above it with no value. Nothing in a plain trie.
    #[inline(always)]
    fn fits(&self, encoding: &[u8], summary: u64, depth: usize) -> bool {
        if !self.secured {
            return true;
        }
        let Some(left) = KEY_NIBBLES.checked_sub(depth) else {
            return false;
        };
        match summary & KIND {
            BRANCH => left > 0 && summary & HAS_VALUE == 0,
            kind => {
                let (at, after) = path_span(summary);
                let bytes = after - at;
                let Some(&flags) = encoding.get(at) else {
                    return false;
                };
                let nibbles = 2 * bytes.saturating_sub(1) + usize::from(flags & 0x10 != 0);
                if kind == LEAF {
                    nibbles == left
                } else {
                    nibbles < left
                }
            }
        }
    }

    /// `_decode_witness_node`'s rules on `encoding`: one strict RLP list of 2 or 17 items; a
    /// 2-item node's path a hex-prefix string, a leaf's value a byte string, an
    /// extension's path not empty and its child a 32-byte reference or an inline list shorter than
    /// 32 bytes; a branch's slots each the empty string, a 32-byte reference or such an inline
    /// list, its 17th item a byte string, and its references and value two at least. Its summary;
    /// an inline child's RLP is strict through every list nested in it, as `rlp.decode` of the
    /// node decodes it, and the child gets its own entry, whose node rules a reach checks. Out of
    /// line: a full branch, read at fixed offsets ([`full_branch`]), never comes here
    /// ([`Arena::checked`]).
    #[inline(never)]
    fn check(&mut self, encoding: &'a [u8]) -> Result<u64, Malformed> {
        self.check_general(encoding)
    }

    /// [`Arena::check`]'s rules, without the full-branch fast path.
    #[inline(always)]
    fn check_general(&mut self, encoding: &'a [u8]) -> Result<u64, Malformed> {
        let payload = list_payload(encoding)?;
        let header = encoding.len() - payload.len();
        // A branch's first slot is most often empty or a reference; one whose first item is 32
        // bytes may be a leaf or an extension with a 32-byte compact path, and is one exactly
        // when its second item ends the list.
        let branch = match payload {
            [0x80, ..] => true,
            [0xa0, rest @ ..] => rest
                .get(32..)
                .is_some_and(|after| !one_item_after_reference(after)),
            _ => false,
        };
        if branch {
            return self.check_branch(payload, header);
        }
        self.check_pair(encoding, payload, header)
    }

    /// [`Arena::check`] of a node that does not start like a branch: a leaf or an extension, or
    /// a branch past its first two items.
    #[inline(never)]
    fn check_pair(
        &mut self,
        encoding: &'a [u8],
        payload: &'a [u8],
        header: usize,
    ) -> Result<u64, Malformed> {
        let mut items = Decoder::new(payload);
        let first = next_item(&mut items)?;
        let second_at = encoding.len() - items.remaining().len();
        let (second, second_whole) = match items.remaining() {
            [0xa0, rest @ ..] if let Some((hash, rest)) = rest.split_first_chunk::<32>() => {
                items = Decoder::new(rest);
                (Item::Bytes(&hash[..]), &encoding[second_at..second_at + 33])
            }
            _ => items.item_encoded()?,
        };
        if !items.is_empty() {
            return self.check_branch(payload, header);
        }
        let Item::Bytes(compact) = first else {
            return Err(Malformed);
        };
        let (path, leaf) = compact_to_nibbles(compact).ok_or(Malformed)?;
        let path_at = offset_in(encoding, compact)?;
        // The second item starts where the path ends.
        if path_at + compact.len() != second_at {
            return Err(Malformed);
        }
        let path_fields = (to_byte(path_at)? << 8)
            | (u64::from(u16::try_from(compact.len()).map_err(|_| Malformed)?) << 16);
        if leaf {
            let Item::Bytes(value) = second else {
                return Err(Malformed);
            };
            // The value item's header: its payload runs to the end of the encoding.
            let header = second_whole.len() - value.len();
            return Ok(LEAF | path_fields | ((header as u64 & 7) << 5));
        }
        if path.is_empty() {
            return Err(Malformed);
        }
        match second {
            Item::Bytes(bytes) if bytes.len() == 32 => Ok(EXTENSION | path_fields),
            Item::List(_) if second_whole.len() < 32 => {
                strict_inline(second_whole)?;
                let child = self.push_inline(second_whole)?;
                Ok(EXTENSION | path_fields | CHILD_INLINE | (u64::from(child) << 32))
            }
            // An empty child, a string of another length, or an inline node of 32 bytes or more.
            _ => Err(Malformed),
        }
    }

    /// [`Arena::check`] of a branch: its 16 slots and its 17th item.
    #[inline(never)]
    fn check_branch(&mut self, payload: &'a [u8], header: usize) -> Result<u64, Malformed> {
        let (mut refs, mut inline) = (0u64, 0u64);
        // Where the next slot starts in the payload. A reference moves it 33 bytes on unchecked:
        // one that runs past the payload leaves the next slot, or the 17th item, outside it.
        let mut at = 0usize;
        // The 16 slots, one copy of the loop body each, so a slot's bit is a constant.
        macro_rules! slots {
            ($($slot:literal)*) => {$({
                match payload.get(at) {
                    Some(0xa0) => {
                        at += 33;
                        refs |= 1 << $slot;
                    }
                    Some(0x80) => at += 1,
                    _ => {
                        at += inline_slot(payload, at)?;
                        inline |= 1 << $slot;
                    }
                }
            })*};
        }
        slots!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15);
        // The 17th item, and nothing after it: most often the empty string alone.
        let value = match payload.get(at..) {
            Some([0x80]) => &[][..],
            Some(items) => branch_value(items)?,
            None => return Err(Malformed),
        };
        let children = (refs | inline).count_ones() + u32::from(!value.is_empty());
        if children < 2 {
            return Err(Malformed);
        }
        let mut summary = BRANCH | (refs << 8) | (inline << 24) | ((header as u64 & 7) << 5);
        if !value.is_empty() {
            summary |= HAS_VALUE;
        }
        if inline == 0 {
            return Ok(summary | SHAPED);
        }
        let memo = self.push_inline_children(payload, inline)?;
        Ok(summary | ((u64::from(memo) + 1) << 40))
    }

    /// Each inline child of a branch (`payload`, bit `slot` of `inline` for each) gets an entry
    /// and a memo slot, so its parent's encoding of it can be read before a reach checks it.
    /// The memo's index.
    #[cold]
    #[inline(never)]
    fn push_inline_children(&mut self, payload: &'a [u8], inline: u64) -> Result<u32, Malformed> {
        let mut known = [0u32; 16];
        let mut items = payload;
        for (slot, entry) in known.iter_mut().enumerate() {
            let rest = skip_item(items).ok_or(Malformed)?;
            if inline & (1 << slot) != 0 {
                let whole = &items[..items.len() - rest.len()];
                let child = self.push_inline(whole)?;
                *entry = (child << 2) | KNOWN;
            }
            items = rest;
        }
        let index = self.memos.make().ok_or(Malformed)?;
        let memo = self.memos.get_mut(index).ok_or(Malformed)?;
        memo[..16].copy_from_slice(&known);
        Ok(index)
    }

    /// An inline node of `encoding`, whose RLP its parent's check found strict; its node rules
    /// unchecked.
    fn push_inline(&mut self, encoding: &'a [u8]) -> Result<NodeId, Malformed> {
        let index = self
            .inline
            .push(InlineNode {
                encoding,
                summary: 0,
            })
            .ok_or(Malformed)?;
        index
            .checked_add(INLINE)
            .filter(|id| id >> 2 < 1 << 30)
            .ok_or(Malformed)
    }

    /// `mpt_get` from `root` for `key`'s nibbles: the value of the leaf whose path is
    /// exactly the rest of the key, or of the branch the key ends at when it is not empty;
    /// `None` when the walk leaves the trie. Each node on the path is checked as it is reached.
    pub(crate) fn get(&mut self, root: Child, key: &[u8]) -> Result<Option<&'a [u8]>, ReadError> {
        let mut child = root;
        let mut at = 0usize;
        loop {
            let id = match child {
                Child::Empty => return Ok(None),
                Child::Placeholder(_) => return Err(ReadError::Placeholder),
                Child::Node(id) => id,
            };
            // The node's entry, read once per level: what follows works from its encoding and
            // summary, with no view built.
            let (encoding, summary) = self.entry(id).ok_or(ReadError::Malformed)?;
            match summary & KIND {
                BRANCH => {
                    let Some(index) = nibble(key, at) else {
                        if summary & HAS_VALUE == 0 {
                            return Ok(None);
                        }
                        return Ok(Some(branch_value_of(encoding).ok_or(ReadError::Malformed)?));
                    };
                    at += 1;
                    child = self.reach_slot(id, encoding, summary, index, at)?;
                }
                kind @ (LEAF | EXTENSION) => {
                    let (path_at, after) = path_span(summary);
                    let compact = encoding.get(path_at..after).ok_or(ReadError::Malformed)?;
                    let (path, _) = compact_to_nibbles(compact).ok_or(ReadError::Malformed)?;
                    if kind == LEAF {
                        let header = usize::from((summary >> 5) as u8 & 7);
                        let value = encoding.get(after + header..).ok_or(ReadError::Malformed)?;
                        return Ok(path.matches(key, at, true).then_some(value));
                    }
                    if !path.matches(key, at, false) {
                        return Ok(None);
                    }
                    at += path.len();
                    child = self.reach_extension(id, encoding, summary, at)?;
                }
                _ => return Err(ReadError::Malformed),
            }
        }
    }

    /// Where the leaf of `key` hangs, read along [`Arena::get`]'s walk, with its reaches and
    /// failures.
    pub(crate) fn holder(&mut self, root: Child, key: &[u8]) -> Result<Holder, ReadError> {
        let mut child = root;
        let mut at = 0usize;
        // The branch slot the node being read fills: none at the root and below an extension.
        let mut slot = None;
        loop {
            let id = match child {
                Child::Empty => return Ok(Holder::Absent),
                Child::Placeholder(_) => return Err(ReadError::Placeholder),
                Child::Node(id) => id,
            };
            let (encoding, summary) = self.entry(id).ok_or(ReadError::Malformed)?;
            match summary & KIND {
                BRANCH => {
                    let Some(index) = nibble(key, at) else {
                        if summary & HAS_VALUE == 0 {
                            return Ok(Holder::Absent);
                        }
                        branch_value_of(encoding).ok_or(ReadError::Malformed)?;
                        return Ok(Holder::Other);
                    };
                    slot = Some((id, at, index));
                    at += 1;
                    child = self.reach_slot(id, encoding, summary, index, at)?;
                }
                kind @ (LEAF | EXTENSION) => {
                    let (path_at, after) = path_span(summary);
                    let compact = encoding.get(path_at..after).ok_or(ReadError::Malformed)?;
                    let (path, _) = compact_to_nibbles(compact).ok_or(ReadError::Malformed)?;
                    if kind == LEAF {
                        let header = usize::from((summary >> 5) as u8 & 7);
                        encoding.get(after + header..).ok_or(ReadError::Malformed)?;
                        if !path.matches(key, at, true) {
                            return Ok(Holder::Absent);
                        }
                        return Ok(match slot {
                            Some((branch, depth, nibble)) => Holder::Slot {
                                branch,
                                depth,
                                nibble,
                            },
                            None if at == 0 => Holder::Root,
                            None => Holder::Other,
                        });
                    }
                    if !path.matches(key, at, false) {
                        return Ok(Holder::Absent);
                    }
                    at += path.len();
                    slot = None;
                    child = self.reach_extension(id, encoding, summary, at)?;
                }
                _ => return Err(ReadError::Malformed),
            }
        }
    }

    /// Whether branch `branch`, `depth` nibbles down, can lose its slot `nibble`'s child, and
    /// gain another later, with nothing the batch would not do: it keeps two children or more;
    /// or its one other child resolves at `depth + 1`, as the spec's collapse resolves it, and
    /// is a branch, which the collapse keeps by reference, or a leaf or an extension whose path
    /// is in the canonical hex-prefix form, which the collapse and the split after it encode
    /// again to the same bytes. A branch with a value, or with no other child, cannot.
    pub(crate) fn loses_child_safely(&mut self, branch: NodeId, depth: usize, nibble: u8) -> bool {
        let Some((_, summary)) = self.entry(branch) else {
            return false;
        };
        if summary & KIND != BRANCH || summary & HAS_VALUE != 0 || nibble > 15 {
            return false;
        }
        let others = ((summary >> 8) as u16 | (summary >> 24) as u16) & !(1u16 << nibble);
        match others.count_ones() {
            0 => false,
            1 => {
                let other = others.trailing_zeros() as u8;
                let Ok(Child::Node(child)) = self.reach_child(branch, other, depth + 1) else {
                    return false;
                };
                let Some((encoding, summary)) = self.entry(child) else {
                    return false;
                };
                match summary & KIND {
                    BRANCH => true,
                    LEAF | EXTENSION => {
                        let (path_at, _) = path_span(summary);
                        encoding.get(path_at).is_some_and(|&flags| {
                            let flag = flags >> 4;
                            flag <= 3 && (flag & 1 == 1 || flags & 0x0f == 0)
                        })
                    }
                    _ => false,
                }
            }
            _ => true,
        }
    }
}

/// Where the leaf of a key hangs ([`Arena::holder`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Holder {
    /// The trie does not hold the key.
    Absent,
    /// The leaf is the trie's root.
    Root,
    /// The leaf fills slot `nibble` of branch `branch`, `depth` nibbles down the key.
    Slot {
        branch: NodeId,
        depth: usize,
        nibble: u8,
    },
    /// A branch's value holds the key, or the leaf hangs below an extension.
    Other,
}

/// An extension's child as its summary holds it, without a reach: its item starts at `at`.
#[inline(always)]
fn extension_child_view(summary: u64, at: usize) -> Child {
    if summary & (CHILD_REACHED | CHILD_INLINE) != 0 {
        return Child::Node((summary >> 32) as u32);
    }
    Child::Placeholder(u16::try_from(at + 1).unwrap_or(u16::MAX))
}

/// A leaf's or an extension's compact path, where it starts and where it ends in the encoding.
#[inline(always)]
fn path_span(summary: u64) -> (usize, usize) {
    let at = usize::from((summary >> 8) as u8);
    (at, at + usize::from((summary >> 16) as u16))
}

/// `value` as a summary's byte field, which every offset in a node's first items fits.
#[inline(always)]
fn to_byte(value: usize) -> Result<u64, Malformed> {
    u8::try_from(value).map(u64::from).map_err(|_| Malformed)
}

/// The value of a branch with one: its 17th item, past its 16 slots.
fn branch_value_of(encoding: &[u8]) -> Option<&[u8]> {
    let mut items = list_payload(encoding).ok()?;
    for _ in 0..16 {
        items = skip_item(items)?;
    }
    branch_value(items).ok()
}

/// `items` past their first item, `None` when it does not parse.
fn skip_item(items: &[u8]) -> Option<&[u8]> {
    match items {
        [0x80, rest @ ..] => Some(rest),
        [0xa0, rest @ ..] => rest.get(32..),
        _ => {
            let mut decoder = Decoder::new(items);
            decoder.item_encoded().ok()?;
            Some(decoder.remaining())
        }
    }
}

/// That the RLP of `whole`, an inline child, is strict through every list nested in it, as the
/// spec's `rlp.decode` of its parent decodes it. Out of line: inline children are rare.
#[cold]
#[inline(never)]
fn strict_inline(whole: &[u8]) -> Result<(), Malformed> {
    Ok(rlp::validate(whole)?)
}

/// The length of the slot at `payload[at..]` that is neither empty nor a reference: an inline
/// node, a list shorter than 32 bytes whose nested items are strict RLP, or the slot breaks the
/// node rules.
#[cold]
#[inline(never)]
fn inline_slot(payload: &[u8], at: usize) -> Result<usize, Malformed> {
    let mut decoder = Decoder::new(payload.get(at..).ok_or(Malformed)?);
    let (item, whole) = decoder.item_encoded()?;
    match item {
        // A node of 32 bytes or more is referenced by its hash. The spec's `rlp.decode` of the
        // parent decodes every list nested in the child, so their RLP is checked here, before
        // any reach.
        Item::List(_) if whole.len() < 32 => {
            rlp::validate(whole)?;
            Ok(whole.len())
        }
        // Strict RLP has no other empty string, nor another 32-byte one.
        _ => Err(Malformed),
    }
}

/// A branch's 17th item, `items`, which must be a byte string and the payload's last item.
#[inline(never)]
fn branch_value(items: &[u8]) -> Result<&[u8], Malformed> {
    let mut rest = Decoder::new(items);
    let Item::Bytes(value) = rest.item()? else {
        return Err(Malformed);
    };
    rest.finish()?;
    Ok(value)
}

/// Where `inner`, a slice of `outer`, starts in it.
#[inline(always)]
fn offset_in(outer: &[u8], inner: &[u8]) -> Result<usize, Malformed> {
    (inner.as_ptr() as usize)
        .checked_sub(outer.as_ptr() as usize)
        .filter(|offset| *offset <= outer.len())
        .ok_or(Malformed)
}

/// The next item, its header checked, as [`Decoder::item`] reads it; an empty string (`0x80`)
/// and a 32-byte string (`0xa0` and its 32 bytes), a node's common first items, are read
/// directly.
#[inline(always)]
fn next_item<'a>(items: &mut Decoder<'a>) -> Result<Item<'a>, Malformed> {
    match items.remaining() {
        [0x80, rest @ ..] => {
            *items = Decoder::new(rest);
            Ok(Item::Bytes(&[]))
        }
        [0xa0, rest @ ..] if let Some((string, rest)) = rest.split_first_chunk::<32>() => {
            *items = Decoder::new(rest);
            Ok(Item::Bytes(string))
        }
        _ => Ok(items.item()?),
    }
}

/// The payload of `encoding`, which must be one strict RLP list and nothing more: a short list,
/// or a long one of one or two length bytes, read directly; anything else through the general
/// parse.
#[inline(always)]
fn list_payload(encoding: &[u8]) -> Result<&[u8], Malformed> {
    match encoding {
        [head @ 0xc0..=0xf7, payload @ ..] if payload.len() == usize::from(head - 0xc0) => {
            Ok(payload)
        }
        // Strict RLP: a long list holds at least 56 bytes, and its length has no leading zero.
        [0xf8, len, payload @ ..] if *len >= 56 && payload.len() == usize::from(*len) => {
            Ok(payload)
        }
        [0xf9, high, low, payload @ ..]
            if *high != 0 && payload.len() == usize::from(u16::from_be_bytes([*high, *low])) =>
        {
            Ok(payload)
        }
        _ => {
            let mut outer = Decoder::new(encoding);
            let item = outer.item()?;
            outer.finish()?;
            match item {
                Item::List(payload) => Ok(payload),
                Item::Bytes(_) => Err(Malformed),
            }
        }
    }
}

/// `encoding` through the full-branch fast path and through the general check: the fast path's
/// summary if it takes the node, and the general check's verdict, its summary or `None` for a
/// node that breaks the rules. Test builds and `test-hooks` only.
#[cfg(any(test, feature = "test-hooks"))]
pub fn check_both_paths(encoding: &[u8]) -> (Option<u64>, Option<u64>) {
    (
        full_branch(encoding),
        Arena::new().check_general(encoding).ok(),
    )
}

/// A full branch's encoding: the list header `f9 02 11`, 16 slots of `0xa0` and 32 bytes, and
/// the empty value.
const FULL_BRANCH_LEN: usize = 3 + 16 * 33 + 1;

/// The summary of a full branch, the shape of most branches near a trie's top: its 16 slots
/// 32-byte references and its value empty. Read at fixed offsets: an encoding of 532 bytes whose
/// header is `f9 02 11`, whose 16 slots start with `0xa0` at `3 + 33k` and whose last byte is
/// `0x80` parses only that way, so [`Arena::check_branch`]'s scan gives it the same summary.
/// `None` for anything else, which the general check takes.
#[inline(always)]
fn full_branch(encoding: &[u8]) -> Option<u64> {
    let bytes: &[u8; FULL_BRANCH_LEN] = encoding.try_into().ok()?;
    if bytes[0] != 0xf9
        || bytes[1] != 0x02
        || bytes[2] != 0x11
        || bytes[FULL_BRANCH_LEN - 1] != 0x80
    {
        return None;
    }
    macro_rules! slots {
        ($($slot:literal)*) => {$(
            if bytes[3 + 33 * $slot] != 0xa0 {
                return None;
            }
        )*};
    }
    slots!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15);
    Some(BRANCH | SHAPED | (0xffff << 8) | (3 << 5))
}

/// Whether `items`, what follows a 32-byte first item, holds exactly one strict RLP item: a
/// leaf's or an extension's second item. An empty string or a 32-byte one alone is; either one
/// followed by more bytes, as a branch's second slot is, is not.
#[inline(always)]
fn one_item_after_reference(items: &[u8]) -> bool {
    match items {
        [0x80] => true,
        [0xa0, rest @ ..] if rest.len() == 32 => true,
        [0x80 | 0xa0, ..] => false,
        _ => one_item(items),
    }
}

/// Whether `items` holds exactly one strict RLP item.
#[inline(always)]
fn one_item(items: &[u8]) -> bool {
    let mut decoder = Decoder::new(items);
    decoder.item().is_ok() && decoder.is_empty()
}

/// Nibble `index` of `bytes`, high nibble first; `None` past the end.
fn nibble(bytes: &[u8], index: usize) -> Option<u8> {
    let byte = bytes.get(index / 2)?;
    Some(if index.is_multiple_of(2) {
        byte >> 4
    } else {
        byte & 0x0f
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crypto::{Crypto, HostCrypto};

    fn nibbles_of(path: &Nibbles<'_>) -> Vec<u8> {
        (0..path.len())
            .map(|index| path.get(index).unwrap())
            .collect()
    }

    #[test]
    fn compact_paths_read_only_the_leaf_and_odd_bits() {
        let (even_leaf, leaf) = compact_to_nibbles(&[0x20, 0x12, 0x34]).unwrap();
        assert!(leaf);
        assert_eq!(nibbles_of(&even_leaf), [1, 2, 3, 4]);
        let (odd_extension, leaf) = compact_to_nibbles(&[0x1f]).unwrap();
        assert!(!leaf);
        assert_eq!(nibbles_of(&odd_extension), [0xf]);
        // Bits 0x4 and 0x8 of the flag and an even path's padding nibble are ignored.
        let (lenient, leaf) = compact_to_nibbles(&[0xe7, 0xab]).unwrap();
        assert!(leaf);
        assert_eq!(nibbles_of(&lenient), [0xa, 0xb]);
        let (lenient_odd, leaf) = compact_to_nibbles(&[0xd5, 0xab]).unwrap();
        assert!(!leaf);
        assert_eq!(nibbles_of(&lenient_odd), [5, 0xa, 0xb]);
        assert_eq!(compact_to_nibbles(&[]), None);
        let (empty, _) = compact_to_nibbles(&[0x20]).unwrap();
        assert!(empty.is_empty());
        assert_eq!(empty.get(0), None);
    }

    #[test]
    fn path_matching_respects_the_key_end() {
        let (path, _) = compact_to_nibbles(&[0x31, 0x23]).unwrap();
        let key = [0x01, 0x23];
        assert!(path.matches(&key, 1, true));
        assert!(path.matches(&key, 1, false));
        assert!(!path.matches(&key, 0, true));
        assert!(!path.matches(&key, 2, false), "the path runs past the key");
        assert!(!path.matches(&key, usize::MAX, false));
        let longer = [0x01, 0x23, 0x45];
        assert!(path.matches(&longer, 1, false));
        assert!(!path.matches(&longer, 1, true));
    }

    /// `matches` one nibble at a time, as the spec compares the key's nibble list.
    fn matches_by_nibble(path: &Nibbles<'_>, key: &[u8], at: usize, whole: bool) -> bool {
        let end = at + path.len();
        end <= 2 * key.len()
            && (!whole || end == 2 * key.len())
            && (0..path.len()).all(|index| path.get(index) == nibble(key, at + index))
    }

    /// The mask that changes nibble `index` of its byte.
    fn flip(index: usize) -> u8 {
        if index.is_multiple_of(2) { 0x10 } else { 0x01 }
    }

    /// Bytes whose neighbors differ in both nibbles, so a read off by a nibble or a byte gives
    /// other nibbles.
    fn pattern(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|index| (index as u8).wrapping_mul(37).wrapping_add(seed))
            .collect()
    }

    #[test]
    fn packed_paths_match_like_their_nibbles_at_every_offset_and_parity() {
        let key = pattern(32, 11);
        let key_nibbles: Vec<u8> = (0..64).map(|index| nibble(&key, index).unwrap()).collect();
        let mut checked = 0;
        for odd in [false, true] {
            for packed_len in 0..=20 {
                let len = 2 * packed_len + usize::from(odd);
                for at in 0..=64 {
                    // The key's own nibbles from `at`, so the path matches until a change.
                    let Some(nibbles) = key_nibbles.get(at..at + len) else {
                        continue;
                    };
                    let mut compact = vec![if odd { 0x30 | nibbles[0] } else { 0x20 }];
                    let rest = &nibbles[usize::from(odd)..];
                    compact.extend(rest.chunks(2).map(|pair| 16 * pair[0] + pair[1]));
                    let (path, _) = compact_to_nibbles(&compact).unwrap();
                    assert_eq!(path.len(), len);
                    for whole in [false, true] {
                        assert_eq!(
                            path.matches(&key, at, whole),
                            matches_by_nibble(&path, &key, at, whole),
                            "odd {odd} len {len} at {at} whole {whole}"
                        );
                        checked += 1;
                    }
                    assert!(path.matches(&key, at, false), "len {len} at {at}");
                    // A change in any one nibble, the first and the last included.
                    for changed in 0..len {
                        // Its position in the compact bytes, after the flag (and the padding).
                        let at_compact = changed + if odd { 1 } else { 2 };
                        let mut compact = compact.clone();
                        compact[at_compact / 2] ^= flip(at_compact);
                        let (path, _) = compact_to_nibbles(&compact).unwrap();
                        assert!(
                            !path.matches(&key, at, false),
                            "odd {odd} len {len} at {at} changed {changed}"
                        );
                        assert!(!matches_by_nibble(&path, &key, at, false));
                    }
                }
            }
        }
        assert!(checked > 2000);
        // The empty path matches anywhere up to the key's end, and whole only at it.
        let (empty, _) = compact_to_nibbles(&[0x20]).unwrap();
        assert!(empty.matches(&key, 0, false) && empty.matches(&key, 33, false));
        assert!(empty.matches(&key, 64, true) && !empty.matches(&key, 63, true));
        assert!(!empty.matches(&key, 65, false));
    }

    #[test]
    fn common_nibbles_finds_the_first_difference_across_words() {
        for len in 0..=24 {
            let a = pattern(len, 5);
            for limit in [0, 1, 2 * len - len.min(1), 2 * len, 2 * len + 3] {
                assert_eq!(common_nibbles(&a, &a, limit), (2 * len).min(limit));
            }
            for changed in 0..2 * len {
                let mut b = a.clone();
                b[changed / 2] ^= flip(changed);
                for limit in [changed, changed + 1, 2 * len] {
                    assert_eq!(
                        common_nibbles(&a, &b, limit),
                        changed.min(limit),
                        "len {len} changed {changed} limit {limit}"
                    );
                    assert_eq!(common_nibbles(&b, &a, limit), changed.min(limit));
                }
                // Both nibbles of the byte differ: the high one is the first.
                b[changed / 2] = a[changed / 2] ^ 0x11;
                assert_eq!(common_nibbles(&a, &b, 2 * len), changed / 2 * 2);
            }
            // The shorter string bounds the count.
            if len > 0 {
                assert_eq!(common_nibbles(&a, &a[..len - 1], 2 * len), 2 * (len - 1));
            }
        }
        assert_eq!(common_nibbles(&[], &[0x12], 4), 0);
    }

    #[test]
    fn packed_from_skips_an_odd_paths_first_nibble() {
        let (odd, _) = compact_to_nibbles(&[0x15, 0xab, 0xcd]).unwrap();
        assert_eq!(odd.packed_from(0), None);
        assert_eq!(odd.packed_from(1), Some((&[0xab, 0xcd][..], false)));
        assert_eq!(odd.packed_from(2), Some((&[0xab, 0xcd][..], true)));
        assert_eq!(odd.packed_from(4), Some((&[0xcd][..], true)));
        assert_eq!(odd.packed_from(5), Some((&[][..], false)));
        assert_eq!(odd.packed_from(7), None);
        let (even, _) = compact_to_nibbles(&[0x00, 0xab]).unwrap();
        assert_eq!(even.packed_from(0), Some((&[0xab][..], false)));
        assert_eq!(even.packed_from(1), Some((&[0xab][..], true)));
    }

    fn list(items: &[Vec<u8>]) -> Vec<u8> {
        let payload = items.concat();
        let mut out = Vec::new();
        primitives::rlp::write_list_header(&mut out, payload.len());
        out.extend(payload);
        out
    }

    fn string(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        primitives::rlp::write_bytes(&mut out, bytes);
        out
    }

    /// The hex-prefix encoding of `nibbles`.
    fn compact(nibbles: &[u8], leaf: bool) -> Vec<u8> {
        let flag = if leaf { 2 } else { 0 };
        let (mut out, rest) = match nibbles {
            [first, rest @ ..] if nibbles.len() % 2 == 1 => (vec![(flag + 1) << 4 | first], rest),
            _ => (vec![flag << 4], nibbles),
        };
        out.extend(rest.chunks(2).map(|pair| pair[0] << 4 | pair[1]));
        out
    }

    fn leaf(nibbles: &[u8], value: &[u8]) -> Vec<u8> {
        list(&[string(&compact(nibbles, true)), string(value)])
    }

    fn extension(nibbles: &[u8], child: Vec<u8>) -> Vec<u8> {
        list(&[string(&compact(nibbles, false)), child])
    }

    /// The item referencing `node` by its hash.
    fn reference(node: &[u8]) -> Vec<u8> {
        string(&HostCrypto.keccak256(node).0)
    }

    /// A branch of `slots` (the rest empty) and `value`.
    fn branch(slots: &[(usize, Vec<u8>)], value: &[u8]) -> Vec<u8> {
        let mut items = vec![vec![0x80]; 16];
        for (slot, item) in slots {
            items[*slot] = item.clone();
        }
        items.push(string(value));
        list(&items)
    }

    fn arena_of<'a>(entries: &[&'a [u8]], secured: bool) -> Arena<'a> {
        let index = WitnessIndex::build(entries.iter().copied(), [].into_iter(), &HostCrypto);
        Arena::over(index, secured)
    }

    /// The root of `arena`'s trie whose root node is `node`.
    fn root_of(arena: &mut Arena<'_>, node: &[u8]) -> Child {
        arena.root(&HostCrypto.keccak256(node)).unwrap().unwrap()
    }

    /// Where `inner` starts in `outer`.
    fn find(outer: &[u8], inner: &[u8]) -> usize {
        outer
            .windows(inner.len())
            .position(|window| window == inner)
            .unwrap()
    }

    #[test]
    fn reads_walk_extensions_and_branches_to_a_leaf() {
        // An extension over nibbles [1, 2], a branch with a value whose slot 3 holds a leaf
        // with path [4, 5, 6] and whose slot 5 references an entry the witness lacks.
        let value = [0x76; 40];
        let leaf_node = leaf(&[4, 5, 6], &value);
        let absent = string(&[0xab; 32]);
        let branch_node = branch(&[(3, reference(&leaf_node)), (5, absent.clone())], b"w");
        let root_node = extension(&[1, 2], reference(&branch_node));
        let mut arena = arena_of(&[&root_node, &branch_node, &leaf_node], false);
        let root = root_of(&mut arena, &root_node);
        assert_eq!(arena.get(root, &[0x12, 0x34, 0x56]), Ok(Some(&value[..])));
        assert_eq!(arena.get(root, &[0x12, 0x34, 0x57]), Ok(None));
        assert_eq!(arena.get(root, &[0x12, 0x44, 0x56]), Ok(None));
        assert_eq!(arena.get(root, &[0x13, 0x34, 0x56]), Ok(None));
        assert_eq!(arena.get(root, &[0x12, 0x50]), Err(ReadError::Placeholder));
        // The key ends at the branch, whose value it reads.
        assert_eq!(arena.get(root, &[0x12]), Ok(Some(&b"w"[..])));
        assert_eq!(arena.get(Child::Empty, &[0x12]), Ok(None));
        let Child::Node(extension_id) = root else {
            panic!("{root:?}")
        };
        let Some(Node {
            kind:
                NodeKind::Extension {
                    child: Child::Node(branch_id),
                    ..
                },
            ..
        }) = arena.node(extension_id)
        else {
            panic!("the extension's child is reached")
        };
        let Some(Node {
            kind:
                NodeKind::Branch {
                    children,
                    value: branch_value,
                    shaped,
                    mask,
                },
            ..
        }) = arena.node(branch_id)
        else {
            panic!("the branch is checked")
        };
        assert_eq!((branch_value, shaped, mask), (&b"w"[..], true, 0b10_1000));
        let leaf_id = match arena.child(children, 3) {
            Some(Child::Node(id)) => id,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            arena.entry_hash(leaf_id),
            Some(HostCrypto.keccak256(&leaf_node))
        );
        assert_eq!(arena.entry_hash(INLINE), None);
        let absent_at = u16::try_from(find(&branch_node, &absent) + 1).unwrap();
        let mut expected = [Child::Empty; 16];
        expected[3] = Child::Node(leaf_id);
        expected[5] = Child::Placeholder(absent_at);
        let read: Vec<Child> = arena.children(children).unwrap().collect();
        assert_eq!(read, expected);
        assert!(arena.children(leaf_id).is_none());
        assert_eq!(arena.occupied(children), Some(2));
        assert_eq!(arena.occupied_mask(children), Some(0b10_1000));
        assert_eq!(arena.child(children, 16), None);
        assert_eq!(arena.child(leaf_id, 0), None);
        // A node no reach has checked has no view.
        let unreached = arena_of(&[&root_node, &branch_node, &leaf_node], false);
        let index = unreached
            .index()
            .node_entry(&HostCrypto.keccak256(&leaf_node))
            .unwrap()
            .0;
        assert!(unreached.node(index).is_none());
    }

    #[test]
    fn the_summary_keeps_every_field_over_its_range() {
        // Values whose item headers are 0 to 3 bytes long, paths from 0 nibbles to 600, and
        // list headers of 1 to 3 bytes: each read back through the view and a read.
        for value_len in [0usize, 1, 2, 55, 56, 255, 256, 300] {
            for path_len in [0usize, 1, 2, 63, 64, 65, 600] {
                let value: Vec<u8> = (0..value_len).map(|at| at as u8 & 0x7f).collect();
                let path: Vec<u8> = (0..path_len).map(|at| (at * 7 % 16) as u8).collect();
                let node = leaf(&path, &value);
                let mut arena = arena_of(&[&node], false);
                let root = root_of(&mut arena, &node);
                let Child::Node(id) = root else {
                    panic!("{root:?}")
                };
                let Some(Node {
                    encoding,
                    kind:
                        NodeKind::Leaf {
                            path: view_path,
                            value: view_value,
                        },
                }) = arena.node(id)
                else {
                    panic!("a leaf of {path_len} nibbles and a {value_len}-byte value")
                };
                assert_eq!(encoding, &node[..]);
                assert_eq!(nibbles_of(&view_path), path);
                assert_eq!(view_value, &value[..]);
                if path_len % 2 == 0 {
                    let key: Vec<u8> = path.chunks(2).map(|pair| pair[0] << 4 | pair[1]).collect();
                    assert_eq!(arena.get(root, &key), Ok(Some(&value[..])));
                }
                // The same path over an extension, whose child is absent.
                if path_len > 0 {
                    let absent = string(&[0xcd; 32]);
                    let node = extension(&path, absent.clone());
                    let mut arena = arena_of(&[&node], false);
                    let Child::Node(id) = root_of(&mut arena, &node) else {
                        panic!("an extension")
                    };
                    let Some(Node {
                        kind:
                            NodeKind::Extension {
                                path: view_path,
                                child,
                            },
                        ..
                    }) = arena.node(id)
                    else {
                        panic!("an extension of {path_len} nibbles")
                    };
                    assert_eq!(nibbles_of(&view_path), path);
                    let at = u16::try_from(find(&node, &absent) + 1).unwrap();
                    assert_eq!(child, Child::Placeholder(at));
                }
            }
        }
        // Branches over every mask of a family of patterns, with 32-byte references, inline
        // children (unshaped) or both, and values of each header length.
        let inline_leaf = leaf(&[1], &[7]);
        assert!(inline_leaf.len() < 32);
        for pattern in [0x0003u16, 0x8001, 0xffff, 0xaaaa, 0x5555, 0x0ff0, 0x1248] {
            for inline in [0u16, 0x0101 & pattern, pattern & !0x8000] {
                for value_len in [0usize, 1, 56, 300] {
                    let value = vec![0x42; value_len];
                    let slots: Vec<(usize, Vec<u8>)> = (0..16)
                        .filter(|slot| pattern & (1 << slot) != 0)
                        .map(|slot| {
                            let item = if inline & (1 << slot) != 0 {
                                inline_leaf.clone()
                            } else {
                                string(&[slot as u8; 32])
                            };
                            (slot, item)
                        })
                        .collect();
                    let node = branch(&slots, &value);
                    let mut arena = arena_of(&[&node], false);
                    let Child::Node(id) = root_of(&mut arena, &node) else {
                        panic!("a branch")
                    };
                    let Some(Node {
                        kind:
                            NodeKind::Branch {
                                children,
                                value: view_value,
                                shaped,
                                mask,
                            },
                        ..
                    }) = arena.node(id)
                    else {
                        panic!("a branch of {pattern:#x}")
                    };
                    let references = pattern & !inline;
                    assert_eq!(
                        (view_value, shaped, mask),
                        (&value[..], inline == 0, references)
                    );
                    assert_eq!(arena.occupied_mask(children), Some(pattern));
                    // The one-pass read gives each slot as `child` does.
                    let each: Vec<Child> =
                        (0..16).map(|n| arena.child(children, n).unwrap()).collect();
                    let read: Vec<Child> = arena.children(children).unwrap().collect();
                    assert_eq!(read, each, "{pattern:#x} {inline:#x} {value_len}");
                    for (slot, item) in &slots {
                        let view = arena.child(children, *slot as u8).unwrap();
                        let at = find(&node, item);
                        match view {
                            Child::Placeholder(offset) => {
                                assert!(references & (1 << slot) != 0);
                                assert_eq!(usize::from(offset), at + 1);
                                // And back: the slot a placeholder's offset names.
                                let (encoding, summary) = arena.entry(id).unwrap();
                                let back = Arena::slot_at(encoding, summary, offset);
                                assert_eq!(back, Some(*slot as u8));
                            }
                            Child::Node(child) => {
                                assert!(inline & (1 << slot) != 0);
                                assert_eq!(arena.encoding(child), Some(&node[at..at + item.len()]));
                            }
                            Child::Empty => panic!("slot {slot} of {pattern:#x}"),
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_full_branch_reads_at_fixed_offsets_as_the_scan_reads_it() {
        let slots: Vec<(usize, Vec<u8>)> = (0..16)
            .map(|slot| (slot, string(&[slot as u8 + 1; 32])))
            .collect();
        let node = branch(&slots, b"");
        assert_eq!(node.len(), FULL_BRANCH_LEN);
        let scan = |encoding: &[u8]| {
            let payload = list_payload(encoding)?;
            Arena::new().check_branch(payload, encoding.len() - payload.len())
        };
        assert_eq!(full_branch(&node), Some(scan(&node).unwrap()));
        // Any byte bent: the fast path takes it only where the scan gives the same summary, and
        // leaves every bent header, slot prefix or value to the general check.
        let (mut taken, mut left) = (0, 0);
        for at in 0..node.len() {
            for byte in [0x00, 0x01, 0x80, 0x81, 0xa0, 0xa1, 0xc0, 0xf8, 0xf9] {
                let mut bent = node.clone();
                bent[at] = byte;
                match full_branch(&bent) {
                    Some(summary) => {
                        assert_eq!(scan(&bent), Ok(summary), "byte {byte:#x} at {at}");
                        taken += 1;
                    }
                    None => left += 1,
                }
            }
        }
        assert!(taken > 0 && left > 0);
        // A branch one byte shorter or longer, or with a value, is not a full branch.
        assert_eq!(full_branch(&node[..node.len() - 1]), None);
        assert_eq!(full_branch(&branch(&slots, b"v")), None);
        assert_eq!(full_branch(&branch(&slots[..15], b"")), None);
    }

    /// Near misses of a full branch: each is left to the general check, which decides it alone.
    #[test]
    fn near_misses_of_a_full_branch_go_to_the_general_check() {
        let reference = |slot: usize| string(&[slot as u8 + 1; 32]);
        let full: Vec<(usize, Vec<u8>)> = (0..16).map(|slot| (slot, reference(slot))).collect();
        let node = branch(&full, b"");
        // Both paths on `encoding`: the fast path must leave it, and the general check's verdict
        // stands. The verdict, for the cases below that know it.
        let general = |encoding: &[u8]| {
            let (fast, general) = check_both_paths(encoding);
            assert_eq!(fast, None, "{}", primitives::hex::encode(encoding));
            general
        };
        // One prefix byte altered at each of the 16 offsets.
        for slot in 0..16 {
            for byte in [0x00, 0x80, 0x9f, 0xa1, 0xb8, 0xc0] {
                let mut bent = node.clone();
                bent[3 + 33 * slot] = byte;
                general(&bent);
            }
        }
        // The last byte not 0x80: a one-byte value, which a branch may hold, or a bad header.
        for byte in [0x00, 0x01, 0x7f, 0x81, 0xa0, 0xc0] {
            let mut bent = node.clone();
            bent[FULL_BRANCH_LEN - 1] = byte;
            let verdict = general(&bent);
            if byte < 0x80 {
                let value = HAS_VALUE | BRANCH | SHAPED | (0xffff << 8) | (3 << 5);
                assert_eq!(verdict, Some(value), "value {byte:#x}");
            }
        }
        // The header f9 02 11 on nodes that are not 532 bytes.
        for len in [FULL_BRANCH_LEN - 1, FULL_BRANCH_LEN + 1, 4] {
            let mut bent = node.clone();
            bent.resize(len, 0x80);
            assert_eq!(general(&bent), None, "{len} bytes");
        }
        // A 0xa0 that is really part of a hash: slot 0 empty, so every later item starts one byte
        // earlier, and hashes and a 32-byte value of 0xa0 bytes put 0xa0 at every other fixed
        // offset.
        let mut shifted = vec![(0, string(&[]))];
        shifted.extend((1..16).map(|slot| (slot, string(&[0xa0; 32]))));
        let shifted = branch(&shifted, &[0xa0; 32]);
        assert!((1..16).all(|slot| shifted[3 + 33 * slot] == 0xa0));
        assert_eq!(shifted.len(), FULL_BRANCH_LEN);
        let summary = general(&shifted);
        assert_eq!(summary.map(|summary| (summary >> 8) as u16), Some(0xfffe));
        // One child empty, its bytes made up by a 32-byte value ending in 0x80.
        let mut value = vec![0x11; 31];
        value.push(0x80);
        for empty in [0, 7, 15] {
            let mut slots = full.clone();
            slots[empty].1 = string(&[]);
            let bent = branch(&slots, &value);
            assert_eq!(bent.len(), FULL_BRANCH_LEN);
            assert_eq!(bent[FULL_BRANCH_LEN - 1], 0x80);
            let summary = general(&bent).expect("a branch with a value");
            assert_eq!(summary & HAS_VALUE, HAS_VALUE);
            assert_eq!((summary >> 8) as u16, !(1u16 << empty));
        }
        // One inline child, its bytes made up by a value ending in 0x80.
        let inline = leaf(&[1], &[7]);
        let mut value = vec![0x22; 32 - inline.len()];
        value.push(0x80);
        for at in [0, 15] {
            let mut slots = full.clone();
            slots[at].1 = inline.clone();
            let bent = branch(&slots, &value);
            assert_eq!(bent.len(), FULL_BRANCH_LEN, "inline at {at}");
            let summary = general(&bent).expect("a branch with an inline child");
            assert_eq!(summary & SHAPED, 0);
            assert_eq!((summary >> 24) as u16, 1 << at);
        }
    }

    #[test]
    fn a_child_reached_at_a_second_depth_is_checked_at_it() {
        // A branch entry under two parents, at depths 2 and 1; its child is a leaf whose path
        // fits depth 3 only. A read through the first position memoizes the leaf there; a read
        // through the second reaches it at depth 2, where the spec rejects it, in either order.
        let value = [0x11; 40];
        let leaf_node = leaf(&[7; 61], &value);
        let shared = branch(&[(0, reference(&leaf_node)), (1, string(&[0xee; 32]))], b"");
        let deep = branch(&[(0, reference(&shared)), (1, string(&[0xef; 32]))], b"");
        let root_node = branch(&[(0, reference(&deep)), (2, reference(&shared))], b"");
        let entries: [&[u8]; 4] = [&root_node, &deep, &shared, &leaf_node];
        let mut fits = [0x77u8; 32];
        fits[0] = 0x00;
        fits[1] = 0x07;
        let mut misfits = [0x77u8; 32];
        misfits[0] = 0x20;
        // The fitting read, then the other.
        let mut arena = arena_of(&entries, true);
        let root = root_of(&mut arena, &root_node);
        assert_eq!(arena.get(root, &fits), Ok(Some(&value[..])));
        assert_eq!(arena.get(root, &fits), Ok(Some(&value[..])));
        assert_eq!(arena.get(root, &misfits), Err(ReadError::Malformed));
        // The other read first.
        let mut arena = arena_of(&entries, true);
        let root = root_of(&mut arena, &root_node);
        assert_eq!(arena.get(root, &misfits), Err(ReadError::Malformed));
        // A plain trie has no depth rule: both reads reach the leaf, and only the fitting key
        // matches its path.
        let mut arena = arena_of(&entries, false);
        let root = root_of(&mut arena, &root_node);
        assert_eq!(arena.get(root, &fits), Ok(Some(&value[..])));
        assert_eq!(arena.get(root, &misfits), Ok(None));
    }

    #[test]
    fn memos_past_the_room_read_as_the_ones_in_it() {
        // Two levels of full branches over 256 branches of two leaves, with room for 34 memos:
        // the first 34 branches checked take the room's memos, the other 239 the chunks.
        let leaves: Vec<Vec<u8>> = (0..512u32)
            .map(|i| {
                let mut value = [i as u8; 40];
                value[1] = (i >> 8) as u8;
                leaf(&[7, 8, 9], &value)
            })
            .collect();
        let pairs: Vec<Vec<u8>> = leaves
            .chunks(2)
            .map(|pair| branch(&[(0, reference(&pair[0])), (1, reference(&pair[1]))], b""))
            .collect();
        let middles: Vec<Vec<u8>> = pairs
            .chunks(16)
            .map(|group| {
                let slots: Vec<(usize, Vec<u8>)> = group
                    .iter()
                    .map(|node| reference(node))
                    .enumerate()
                    .collect();
                branch(&slots, b"")
            })
            .collect();
        let slots: Vec<(usize, Vec<u8>)> = middles
            .iter()
            .map(|node| reference(node))
            .enumerate()
            .collect();
        let root_node = branch(&slots, b"");
        assert_eq!(root_node.len(), FULL_BRANCH_LEN);
        let mut entries: Vec<&[u8]> = vec![&root_node];
        entries.extend(middles.iter().map(Vec::as_slice));
        entries.extend(pairs.iter().map(Vec::as_slice));
        entries.extend(leaves.iter().map(Vec::as_slice));
        let mut arena = arena_of(&entries, false);
        assert_eq!(arena.memos.room, 1 + 16 + 256);
        arena.memos = Memos::with_room(34);
        let root = root_of(&mut arena, &root_node);
        // Every leaf twice: the second read goes through the memos the first one wrote.
        for _ in 0..2 {
            for i in 0..512usize {
                let (a, b, c) = (i >> 5, (i >> 1) & 15, i & 1);
                let key = [(a << 4 | b) as u8, (c << 4 | 7) as u8, 0x89];
                let mut value = [i as u8; 40];
                value[1] = (i >> 8) as u8;
                assert_eq!(arena.get(root, &key), Ok(Some(&value[..])), "leaf {i}");
            }
        }
        assert_eq!(arena.memos.used, 34);
        assert_eq!(arena.memos.more.len(), 17 + 256 - 34);
    }

    #[test]
    fn an_entry_reached_twice_at_one_depth_reads_through_its_memo() {
        // The shared branch under two parents at the same depth: both reads reach the leaf.
        let value = [0x22; 40];
        let leaf_node = leaf(&[7; 61], &value);
        let shared = branch(&[(0, reference(&leaf_node)), (1, string(&[0xee; 32]))], b"");
        let left = branch(&[(0, reference(&shared)), (1, string(&[0xef; 32]))], b"");
        let right = branch(&[(0, reference(&shared)), (2, string(&[0xf0; 32]))], b"");
        let root_node = branch(&[(0, reference(&left)), (1, reference(&right))], b"");
        let entries: [&[u8]; 5] = [&root_node, &left, &right, &shared, &leaf_node];
        let mut arena = arena_of(&entries, true);
        let root = root_of(&mut arena, &root_node);
        let mut first = [0x77u8; 32];
        first[0] = 0x00;
        first[1] = 0x07;
        let mut second = first;
        second[0] = 0x10;
        assert_eq!(arena.get(root, &first), Ok(Some(&value[..])));
        assert_eq!(arena.get(root, &second), Ok(Some(&value[..])));
    }

    #[test]
    fn placeholder_hash_reads_the_parent_encoding() {
        let mut encoding = vec![0xe2, 0x10];
        encoding.push(0xa0);
        encoding.extend([0x5a; 32]);
        let node = Node {
            encoding: &encoding,
            kind: NodeKind::Extension {
                path: compact_to_nibbles(&[0x10]).unwrap().0,
                child: Child::Placeholder(3),
            },
        };
        assert_eq!(node.placeholder_hash(3), Some(B256([0x5a; 32])));
        assert_eq!(node.placeholder_hash(4), None);
    }
}
