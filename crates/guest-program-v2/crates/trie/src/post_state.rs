//! Writes into a decoded trie and its root after them (`incremental_mpt.py:mpt_set`,
//! `_mpt_insert_node`, `_mpt_delete_node`, `_collapse_branch`, `mpt_root`), for the post-state
//! root (`witness_state.py:compute_state_root`, in `state`).
//!
//! A decoded node may be shared, by two parents of one trie or by two tries, and the spec,
//! which decodes a tree, never lets a write under one parent change the other. So a write never
//! changes a decoded node: it copies every node on its path into a mutable arena first and
//! changes the copy (copy-on-write). Every copy is re-encoded when the root is computed, as the
//! spec invalidates every node it descends (`_invalidate_hash`) whatever the value written, so
//! an equal-value write re-encodes a leniently decoded node canonically. A decoded node no
//! write, delete or collapse passed through keeps its witness form
//! (`_encode_mutable_node_to_extended`): its witness hash when its encoding is 32 bytes or more,
//! and its witness bytes inline when shorter, however leniently they encode it. A collapse's
//! remaining branch stays such a node: the spec re-encodes it from its fields, which give its
//! witness bytes back, since its children are still unresolved.
//!
//! A path is a few nibbles of its own, then a range of a decoded node's path or of a written
//! key, so splitting a long path never copies it. A path's own nibbles come only from joining a
//! key's prefix to a path (an extension's path to its child's, a branch nibble to its last
//! child's), and every such prefix lies within the key's 64 nibbles.
//!
//! A copied branch keeps the decoded branch it came from as its base and holds only the
//! children written since, so a copy costs the same whatever the branch's size: about 70 bytes,
//! and 16 per child written below it. A new leaf costs about 60 bytes and refers to its key. A
//! write copies at most the nodes on its path and adds at most four nodes, so a trie written
//! `w` times with paths of at most `d` nodes holds at most `w * (d + 4)` nodes, and the witness
//! must hold every decoded node copied. The arena is emptied before each trie and keeps its
//! chunks, so the root holds the largest trie's nodes, not the sum.
//!
//! A secured trie's paths are under 10 nodes deep: writes scattered through 8 levels of full
//! branches cost about 420 bytes each (`tests/memory_bound.rs`). Only a crafted witness whose
//! branches reference one node from all 16 slots makes every path 64 branches deep from a few
//! entries: about 4.3 KB a write. No secured trie of real keys shares a node between key
//! positions, and the spec's decoder, which builds a fresh node per reference, expands that
//! shape without bound and never returns, so the spec gives no verdict on it to match.

use alloc::boxed::Box;
use alloc::vec::Vec;

use crypto::Crypto;
use crypto::parts::KECCAK_RATE;
use primitives::chunks::Chunks;
use primitives::{Address, B256, U256, rlp};

use crate::node::{Arena, Child, Holder, LeanBranch, Nibbles, NodeId, NodeKind, common_nibbles};
use crate::root_builder::{ChildRef, EMPTY_TRIE_ROOT};
use crate::state::{Account, StateError};
use crate::witness::FULL_BRANCH_LEN;

/// The block diff in the spec's replay order (`BlockDiff`, built by `extract_block_diff`):
/// every write that survived, an unchanged value included, each key at
/// its first surviving write in the block.
pub trait BlockDiff {
    /// `account_changes`: `None` for an account the block deleted.
    fn accounts(&self) -> impl Iterator<Item = (Address, Option<Account>)>;
    /// The addresses of `storage_changes`.
    fn storage_addresses(&self) -> impl Iterator<Item = Address>;
    /// `storage_changes[address]`.
    fn slots(&self, address: &Address) -> impl Iterator<Item = (B256, U256)>;
    /// [`BlockDiff::slots`], each with whether its value may be the one the block started with:
    /// `false` only where the block surely changed it. A hint for the post-state root, which
    /// compares a write's bytes with the trie's only where it is `true`.
    fn slot_changes(&self, address: &Address) -> impl Iterator<Item = (B256, U256, bool)> {
        self.slots(address).map(|(slot, value)| (slot, value, true))
    }
    /// `storage_clears`, in any order.
    fn cleared(&self) -> impl Iterator<Item = Address>;
    fn is_cleared(&self, address: &Address) -> bool;
    fn has_account_change(&self, address: &Address) -> bool;
    fn has_storage_changes(&self, address: &Address) -> bool;
}

/// A key's nibbles: 64 for the secured tries, fewer for the plain tries of the spec's tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Key {
    bytes: B256,
    nibbles: usize,
}

impl Key {
    /// A secured key, `keccak256` of the preimage (`SECURED_TRIE_KEY_NIBBLES` nibbles).
    pub(crate) fn secured(hash: B256) -> Self {
        Self {
            bytes: hash,
            nibbles: 64,
        }
    }

    /// The key of a plain trie, at most 32 bytes.
    pub(crate) fn plain(bytes: &[u8]) -> Option<Self> {
        let mut padded = [0u8; 32];
        padded.get_mut(..bytes.len())?.copy_from_slice(bytes);
        Some(Self {
            bytes: B256(padded),
            nibbles: 2 * bytes.len(),
        })
    }

    /// Nibble `index`, `None` past the end.
    fn nibble(&self, index: usize) -> Option<u8> {
        if index >= self.nibbles {
            return None;
        }
        let byte = self.bytes.0.get(index / 2)?;
        Some(if index.is_multiple_of(2) {
            byte >> 4
        } else {
            byte & 0x0f
        })
    }

    /// The key's bytes from the one whose high nibble is nibble `index`; `None` for an odd
    /// `index` and past the end.
    fn packed_from(&self, index: usize) -> Option<&[u8]> {
        if index % 2 == 1 {
            return None;
        }
        self.bytes.0.get(index / 2..self.nibbles / 2)
    }
}

/// Deeper than any recursion here goes: a write descends one node per nibble at most, and the
/// root re-encodes below the written nodes only decoded nodes under 32 bytes, which nest at most
/// 16 deep (each level takes two of its parent's bytes).
const MAX_DEPTH: usize = 128;

/// No override.
const NONE: u32 = u32::MAX;

/// The most lean branches [`Mutation::eval_one`] passes on one write's path: one a level, from
/// the root's to [`MAX_DEPTH`]'s.
const LEAN_PATH: usize = MAX_DEPTH + 1;

/// The longest value a write stores: `encode_account` with a 33-byte nonce and balance.
const WRITTEN_MAX: usize = 2 + 4 * 33;

/// A child in a trie being written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Post {
    Empty,
    /// A decoded node no write reached.
    Clean(NodeId),
    /// A reference the witness does not resolve (the spec's `HashedNode`): the 32 bytes at
    /// `offset` of `parent`'s encoding.
    Hashed {
        parent: NodeId,
        offset: u16,
    },
    /// A node of the mutable arena: on a written path, or made by a write.
    Dirty(u32),
}

impl Post {
    /// A decoded child of `parent`.
    fn of(child: Child, parent: NodeId) -> Self {
        match child {
            Child::Empty => Self::Empty,
            Child::Node(id) => Self::Clean(id),
            Child::Placeholder(offset) => Self::Hashed { parent, offset },
        }
    }

    /// A decoded trie's root: no node or a decoded one, which is all `Tries::decode` gives.
    pub(crate) fn root(child: Child) -> Result<Self, StateError> {
        match child {
            Child::Empty => Ok(Self::Empty),
            Child::Node(id) => Ok(Self::Clean(id)),
            Child::Placeholder(_) => Err(invariant()),
        }
    }
}

/// A path: `head_len` nibbles of [`Mutation::heads`] from `head`, then `tail`.
#[derive(Clone, Copy, Debug)]
struct Path {
    head: u32,
    head_len: u32,
    tail: Tail,
}

#[derive(Clone, Copy, Debug)]
enum Tail {
    /// Nibbles `from..from + len` of a decoded leaf's or extension's path.
    Witness { node: NodeId, from: u32, len: u32 },
    /// Nibbles `from..from + len` of a written key, by its index in [`Mutation::keys`].
    Key { key: u32, from: u32, len: u32 },
}

impl Tail {
    fn len(&self) -> u32 {
        match *self {
            Tail::Witness { len, .. } | Tail::Key { len, .. } => len,
        }
    }

    fn slice(&self, start: u32, end: u32) -> Self {
        let len = end.saturating_sub(start);
        match *self {
            Tail::Witness { node, from, .. } => Tail::Witness {
                node,
                from: from + start,
                len,
            },
            Tail::Key { key, from, .. } => Tail::Key {
                key,
                from: from + start,
                len,
            },
        }
    }
}

impl Path {
    const EMPTY: Self = Self {
        head: 0,
        head_len: 0,
        tail: Tail::Key {
            key: 0,
            from: 0,
            len: 0,
        },
    };

    /// Nibbles `from..` of `key`, the written key at `index` of [`Mutation::keys`].
    fn key(index: u32, key: &Key, from: usize) -> Self {
        Self {
            head: 0,
            head_len: 0,
            tail: Tail::Key {
                key: index,
                from: from as u32,
                len: key.nibbles.saturating_sub(from) as u32,
            },
        }
    }

    /// The path of the decoded leaf or extension `node`, `len` nibbles.
    fn witness(node: NodeId, len: usize) -> Self {
        Self {
            head: 0,
            head_len: 0,
            tail: Tail::Witness {
                node,
                from: 0,
                len: len as u32,
            },
        }
    }

    fn len(&self) -> usize {
        (self.head_len + self.tail.len()) as usize
    }

    /// Nibbles `start..end`, both at most [`Path::len`].
    fn slice(&self, start: usize, end: usize) -> Self {
        let (start, end) = (start as u32, end as u32);
        let head_start = start.min(self.head_len);
        let head_end = end.min(self.head_len);
        Self {
            head: self.head + head_start,
            head_len: head_end.saturating_sub(head_start),
            tail: self.tail.slice(
                start.saturating_sub(self.head_len),
                end.saturating_sub(self.head_len),
            ),
        }
    }
}

/// A value: a decoded leaf's or branch's, or one a write stored.
#[derive(Clone, Copy, Debug)]
enum Value<'a> {
    Witness(&'a [u8]),
    /// Bytes `start..start + len` of [`Mutation::values`].
    Written {
        start: u32,
        len: u32,
    },
}

impl Value<'_> {
    const EMPTY: Self = Value::Witness(&[]);

    fn is_empty(&self) -> bool {
        match self {
            Value::Witness(bytes) => bytes.is_empty(),
            Value::Written { len, .. } => *len == 0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Node<'a> {
    Leaf {
        path: Path,
        value: Value<'a>,
    },
    Extension {
        path: Path,
        child: Post,
    },
    /// A child of the branch is its first override for that nibble, else `base`'s child.
    Branch {
        base: Option<NodeId>,
        /// One bit per non-empty child.
        occupied: u16,
        /// The first of [`Mutation::overrides`], or [`NONE`].
        overrides: u32,
        value: Value<'a>,
    },
}

/// A child written into a branch.
#[derive(Clone, Copy, Debug)]
struct Override {
    nibble: u8,
    child: Post,
    next: u32,
}

/// The nibbles of a [`Path`], resolved for reading.
#[derive(Clone, Copy)]
struct View<'v> {
    heads: &'v Chunks<u8>,
    head: u32,
    head_len: usize,
    tail: TailView<'v>,
    tail_from: usize,
    tail_len: usize,
}

#[derive(Clone, Copy)]
enum TailView<'v> {
    Nibbles(Nibbles<'v>),
    Key(Key),
}

impl View<'_> {
    fn len(&self) -> usize {
        self.head_len + self.tail_len
    }

    fn get(&self, index: usize) -> Option<u8> {
        if index < self.head_len {
            return self.heads.get(self.head + index as u32).copied();
        }
        let at = index - self.head_len;
        if at >= self.tail_len {
            return None;
        }
        match &self.tail {
            TailView::Nibbles(nibbles) => nibbles.get(self.tail_from + at),
            TailView::Key(key) => key.nibble(self.tail_from + at),
        }
    }

    /// Nibbles `index..` two to a byte, when they lie in the tail and nibble `index` is the
    /// high half of a byte there: the tail's bytes from that one on, which may hold nibbles
    /// past the path's end.
    fn packed(&self, index: usize) -> Option<&[u8]> {
        let at = self.tail_from + index.checked_sub(self.head_len)?;
        match &self.tail {
            TailView::Nibbles(nibbles) => match nibbles.packed_from(at)? {
                (bytes, false) => Some(bytes),
                (_, true) => None,
            },
            TailView::Key(key) => key.packed_from(at),
        }
    }
}

static NO_HEADS: Chunks<u8> = Chunks::new();

/// The path of a decoded leaf or extension.
fn witness_path<'a>(arena: &Arena<'a>, node: NodeId) -> Option<Nibbles<'a>> {
    match arena.node(node)?.kind {
        NodeKind::Leaf { path, .. } | NodeKind::Extension { path, .. } => Some(path),
        NodeKind::Branch { .. } => None,
    }
}

fn view<'v>(
    heads: &'v Chunks<u8>,
    keys: &Chunks<Key>,
    arena: &Arena<'v>,
    path: &Path,
) -> Option<View<'v>> {
    let (tail, tail_from, tail_len) = match path.tail {
        Tail::Witness { node, from, len } => (
            TailView::Nibbles(witness_path(arena, node)?),
            from as usize,
            len as usize,
        ),
        Tail::Key { key, from, len } => {
            let key = match len {
                0 => Key::secured(B256::ZERO),
                _ => *keys.get(key)?,
            };
            (TailView::Key(key), from as usize, len as usize)
        }
    };
    Some(View {
        heads,
        head: path.head,
        head_len: path.head_len as usize,
        tail,
        tail_from,
        tail_len,
    })
}

/// A decoded path, read whole.
fn nibbles_view(nibbles: Nibbles<'_>) -> View<'_> {
    View {
        heads: &NO_HEADS,
        head: 0,
        head_len: 0,
        tail: TailView::Nibbles(nibbles),
        tail_from: 0,
        tail_len: nibbles.len(),
    }
}

/// How many nibbles `path` shares with the key from nibble `level` on.
fn shared(path: &View<'_>, key: &Key, level: usize) -> usize {
    let mut at = 0;
    while at < path.len() {
        // From a nibble that starts a byte in both the path's tail and the key, compare bytes.
        if let (Some(bytes), Some(key_bytes)) = (path.packed(at), key.packed_from(level + at)) {
            return at + common_nibbles(bytes, key_bytes, path.len() - at);
        }
        if path.get(at).is_none() || path.get(at) != key.nibble(level + at) {
            break;
        }
        at += 1;
    }
    at
}

/// A node to encode, its children already referenced. It lives on the stack for one node's
/// encoding; boxing the branch's references would allocate per node on a heap that never frees.
#[allow(clippy::large_enum_variant)]
enum Shape<'v> {
    Leaf {
        path: View<'v>,
        value: &'v [u8],
    },
    Extension {
        path: View<'v>,
        child: ChildRef,
    },
    Branch {
        children: [ChildRef; 16],
        value: &'v [u8],
    },
}

/// The longest node payload [`encode`] writes. A written node holds at most one decoded
/// node's path or value, which SSZ bounds to 1 KiB with the node, 64 nibbles of a key,
/// 16 references of 33 bytes and the headers: about 1.6 KiB.
const PAYLOAD_MAX: usize = 4096;

/// Room before a node's payload for its list header: 3 bytes for any payload up to 64 KiB.
const LIST_HEADER_MAX: usize = 3;

/// [`Mutation::buffer`]'s size: an 8-aligned start, the list header and the payload.
const BUFFER_LEN: usize = 7 + LIST_HEADER_MAX + PAYLOAD_MAX;

/// The longest branch a splice frame holds: 16 references of 33 bytes, the empty value and a
/// three-byte header, 532 bytes, rounded up to whole words so each frame starts 8-aligned.
const FRAME_MAX: usize = 536;

/// [`Mutation::frames`] holds a frame for each branch on the path being walked: a secured trie's
/// path is at most 65 branches deep. A branch past the room is written the general way.
const FRAMES_DEEP: usize = 66;

/// [`Mutation::frames`]'s size: an 8-aligned start and [`FRAMES_DEEP`] frames.
const FRAMES_LEN: usize = 7 + FRAMES_DEEP * FRAME_MAX;

/// A dirty branch's encoding being spliced ([`Mutation::open_frame`]): its witness encoding,
/// `len` bytes copied at `start` of [`Mutation::frames`] after a `header` of two or three
/// bytes, its slots laid out by the decoded `mask` ([`Frame::slot`]), and the touched slots
/// below `nibble` written. Once a touched child does not fit, the frame is no longer `live`:
/// the branch goes the general way, which reads those slots back
/// ([`Mutation::spliced_reference`]).
#[derive(Clone, Copy, Debug)]
struct Frame {
    start: usize,
    len: usize,
    /// Where the frame's hash goes once written: its slot in the parent's live frame, or 0.
    dest: usize,
    mask: u16,
    nibble: u8,
    header: u8,
    live: bool,
}

impl Frame {
    /// The byte of the frame where slot `nibble` starts: past the header, one byte for each
    /// empty slot before it and 33 for each occupied one.
    #[inline(always)]
    fn slot(&self, nibble: u8) -> usize {
        let below = self.mask & ((1u16 << (nibble & 15)) - 1);
        usize::from(self.header) + usize::from(nibble) + 32 * below.count_ones() as usize
    }
}

/// Writes a node's items forward into a buffer of fixed size; a write past its end fails.
struct NodeWriter<'b> {
    bytes: &'b mut [u8],
    at: usize,
}

impl NodeWriter<'_> {
    #[inline(always)]
    fn byte(&mut self, byte: u8) -> Option<()> {
        *self.bytes.get_mut(self.at)? = byte;
        self.at += 1;
        Some(())
    }

    #[inline(always)]
    fn slice(&mut self, bytes: &[u8]) -> Option<()> {
        let end = self.at.checked_add(bytes.len())?;
        self.bytes.get_mut(self.at..end)?.copy_from_slice(bytes);
        self.at = end;
        Some(())
    }

    /// The header of a string of `len` bytes that is not a single byte below 0x80.
    fn string_header(&mut self, len: usize) -> Option<()> {
        match len {
            0..56 => self.byte(0x80 + len as u8),
            56..256 => self.slice(&[0xb8, len as u8]),
            256..65536 => self.slice(&[0xb9, (len >> 8) as u8, len as u8]),
            _ => None,
        }
    }

    /// `rlp.encode(bytes)`.
    fn string(&mut self, bytes: &[u8]) -> Option<()> {
        match bytes {
            [byte] if *byte < 0x80 => self.byte(*byte),
            _ => {
                self.string_header(bytes.len())?;
                self.slice(bytes)
            }
        }
    }

    #[inline(always)]
    fn reference(&mut self, child: &ChildRef) -> Option<()> {
        match child.as_slice() {
            [byte] => self.byte(*byte),
            bytes => self.slice(bytes),
        }
    }
}

/// `nibble_list_to_compact(path, leaf)` as an RLP item.
fn write_compact(out: &mut NodeWriter<'_>, path: &View<'_>, leaf: bool) -> Option<()> {
    let len = path.len();
    let compact_len = 1 + len / 2;
    if compact_len > 1 {
        out.string_header(compact_len)?;
    }
    let flag = if leaf { 2u8 } else { 0 };
    let mut at = 0;
    if len % 2 == 1 {
        out.byte(16 * (flag + 1) + path.get(0)?)?;
        at = 1;
    } else {
        out.byte(16 * flag)?;
    }
    while at < len {
        // Nibbles that start a byte of the tail are already the compact bytes.
        if let Some(bytes) = path.packed(at) {
            return out.slice(bytes.get(..(len - at) / 2)?);
        }
        out.byte(16 * path.get(at)? + path.get(at + 1)?)?;
        at += 2;
    }
    Some(())
}

/// Encodes `shape` into `buffer` after `start` and returns its reference: the encoding when
/// shorter than 32 bytes, else its keccak. The payload goes first, after room for the longest
/// list header, and its header goes before it once its length is known. A payload of 256 bytes
/// or more takes the 3-byte header and so starts the node at `start`, 8-aligned: only such a
/// node is long enough to give the keccak sponge a second whole block, which it would copy
/// first if misaligned.
fn encode<C: Crypto>(
    buffer: &mut [u8],
    start: usize,
    shape: &Shape<'_>,
    crypto: &C,
) -> Option<ChildRef> {
    encode_from(buffer, start, shape, crypto, || None)
}

/// [`encode`], taking `source`'s hash instead of hashing when the encoding equals `source`'s
/// bytes: equal bytes have an equal keccak. `source` is asked only for an encoding that is not
/// inline.
fn encode_from<'s, C: Crypto>(
    buffer: &mut [u8],
    start: usize,
    shape: &Shape<'_>,
    crypto: &C,
    source: impl FnOnce() -> Option<(&'s [u8], &'s B256)>,
) -> Option<ChildRef> {
    let payload_start = start + LIST_HEADER_MAX;
    let mut out = NodeWriter {
        bytes: buffer.get_mut(..payload_start + PAYLOAD_MAX)?,
        at: payload_start,
    };
    match shape {
        Shape::Leaf { path, value } => {
            write_compact(&mut out, path, true)?;
            out.string(value)?;
        }
        Shape::Extension { path, child } => {
            write_compact(&mut out, path, false)?;
            out.reference(child)?;
        }
        Shape::Branch { children, value } => {
            for child in children {
                out.reference(child)?;
            }
            out.string(value)?;
        }
    }
    let end = out.at;
    let payload = end - payload_start;
    let header: &[u8] = match payload {
        0..56 => &[0xc0 + payload as u8],
        56..256 => &[0xf8, payload as u8],
        256..65536 => &[0xf9, (payload >> 8) as u8, payload as u8],
        _ => return None,
    };
    let begin = payload_start - header.len();
    buffer
        .get_mut(begin..payload_start)?
        .copy_from_slice(header);
    let encoded = buffer.get(begin..end)?;
    match ChildRef::inline(encoded) {
        Some(inline) => Some(inline),
        None => match source() {
            Some((bytes, hash)) if bytes == encoded => Some(ChildRef::hash(*hash)),
            _ => Some(ChildRef::hash(crypto.keccak256(encoded))),
        },
    }
}

/// The written nodes of one trie at a time, over the decoded arena.
pub(crate) struct Mutation<'a> {
    nodes: Chunks<Node<'a>>,
    overrides: Chunks<Override>,
    heads: Chunks<u8>,
    values: Chunks<u8>,
    keys: Chunks<Key>,
    /// The encoding of the node being hashed, written by [`encode`] after `start`, which is
    /// 8-aligned for ZisK's keccak.
    buffer: Vec<u8>,
    start: usize,
    /// The references of a written branch's children that take work to find, computed before
    /// the branch is written: one stack for every level.
    refs: Vec<ChildRef>,
    /// The trie's writes in replay order, then in key order after them for a batch.
    staged: Vec<Write<'a>>,
    /// The staged writes' order by key ([`order_by_key`]).
    order: Vec<u64>,
    /// The batch's keys in key order, `sorted[i]` the key of staged write `sorted_from + i`
    /// ([`Mutation::batch_root`]): the walk reads a key's nibbles here, one lookup, where
    /// [`Mutation::keys`] takes two.
    sorted: Vec<Key>,
    sorted_from: usize,
    /// The items of the subtree being built, and a walked branch's touched slots' results:
    /// stacks shared by every level.
    items: Vec<Item<'a>>,
    outs: Vec<(u8, Out<'a>)>,
    /// The hashes of the slots a lean branch fills where its witness had none, in nibble order:
    /// a stack shared by every level ([`Mutation::eval`]).
    filled: Vec<B256>,
    /// The stack [`Mutation::eval_one`] keeps a write's lean branches on, made with the mutation
    /// and held by the pass while it runs.
    lean_path: Option<Box<[LeanStep<'a>; LEAN_PATH]>>,
    /// The hash the last [`Lean::Ref`] or [`Slot::Ref`] gave, read by its caller at once: a
    /// result small enough to come back in registers keeps the lean pass's recursion from
    /// moving it through memory.
    lean_hash: B256,
    /// How many staged writes so far changed a value or the trie's shape: a node no such write
    /// reached below may re-encode to its witness bytes, and only such a node is compared with
    /// them.
    changes: u32,
    /// The splice frames of the branches on the path being walked, a stack from
    /// `frames_start` (8-aligned) up to `frames_top` ([`Mutation::open_frame`]).
    frames: Vec<u8>,
    frames_start: usize,
    frames_top: usize,
    /// Where in [`Mutation::frames`] the next walked node writes its reference when it is a
    /// branch spliced in turn: the `0xa0` of its slot in its parent's live frame, or 0 for no
    /// slot. [`Mutation::walk`] takes it on entry.
    deliver: usize,
    /// Whether a batch tries the lean pass ([`Mutation::eval`]) before the general walk: always,
    /// but for the tests that compare the two (test-hooks only).
    #[cfg(feature = "test-hooks")]
    lean: bool,
}

/// How often the lean pass took a branch, and how often it left one to its caller's general
/// walk, or a child to its own: totals over every trie written, for the tests that check both
/// paths run (test-hooks only).
#[cfg(feature = "test-hooks")]
pub mod lean_counts {
    use core::sync::atomic::{AtomicU64, Ordering};

    pub static BRANCHES: AtomicU64 = AtomicU64::new(0);
    pub static BRANCHES_LEFT: AtomicU64 = AtomicU64::new(0);
    pub static CHILDREN_LEFT: AtomicU64 = AtomicU64::new(0);
    pub static BRANCHES_REWRITTEN: AtomicU64 = AtomicU64::new(0);

    pub(crate) fn count(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// Counts an event of the lean pass in test-hooks builds; nothing otherwise.
macro_rules! lean_count {
    ($counter:ident) => {
        #[cfg(feature = "test-hooks")]
        lean_counts::count(&lean_counts::$counter);
    };
}

/// Which path [`Mutation::staged_root`] takes: the one the writes allow, or one forced (tests).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dispatch {
    Auto,
    Sequential,
    Batch,
}

/// The path [`Mutation::staged_root`] took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Taken {
    Batch,
    Sequential,
}

/// Every failure of a write or of the root makes the input false. A walk into a placeholder is
/// the spec's failed assertion on a `HashedNode`; the other failures cannot happen on a trie
/// built by these writes over a decoded one, and are the spec's failed assertions where they
/// have one (a split that collides, a branch left with nothing).
fn invariant() -> StateError {
    StateError::MalformedNode
}

impl<'a> Mutation<'a> {
    pub(crate) fn new() -> Self {
        let buffer = alloc::vec![0u8; BUFFER_LEN];
        let start = buffer.as_ptr().align_offset(8).min(7);
        let frames = alloc::vec![0u8; FRAMES_LEN];
        let frames_start = frames.as_ptr().align_offset(8).min(7);
        Self {
            nodes: Chunks::new(),
            overrides: Chunks::new(),
            heads: Chunks::new(),
            values: Chunks::new(),
            keys: Chunks::new(),
            buffer,
            start,
            refs: Vec::new(),
            staged: Vec::new(),
            order: Vec::new(),
            sorted: Vec::new(),
            sorted_from: 0,
            items: Vec::new(),
            outs: Vec::new(),
            filled: Vec::new(),
            lean_path: Some(lean_path()),
            lean_hash: B256::ZERO,
            changes: 0,
            frames,
            frames_start,
            frames_top: frames_start,
            deliver: 0,
            #[cfg(feature = "test-hooks")]
            lean: true,
        }
    }

    /// Whether a batch tries the lean pass first: always outside the tests that turn it off.
    #[inline(always)]
    fn lean(&self) -> bool {
        #[cfg(feature = "test-hooks")]
        return self.lean;
        #[cfg(not(feature = "test-hooks"))]
        true
    }

    /// The general walk alone, without the lean pass: the reference the tests compare the lean
    /// pass with (test-hooks only).
    #[cfg(feature = "test-hooks")]
    pub(crate) fn without_lean(mut self) -> Self {
        self.lean = false;
        self
    }

    /// Forgets the last trie's nodes, keeping their memory.
    pub(crate) fn reset(&mut self) {
        self.nodes.clear();
        self.overrides.clear();
        self.heads.clear();
        self.values.clear();
        self.keys.clear();
        self.staged.clear();
        self.frames_top = self.frames_start;
        self.deliver = 0;
    }

    /// The nodes written since the last reset.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.nodes.len()
    }

    /// `mpt_set(trie, key, value)` on the trie at `root`, `key` already hashed in a secured
    /// trie: an empty value deletes. A value is at most 134 bytes, an account's
    /// encoding. Returns the new root. The tests' oracle: the guest stages its writes
    /// ([`Mutation::stage`]) for [`Mutation::staged_root`].
    #[cfg(test)]
    pub(crate) fn set(
        &mut self,
        arena: &mut Arena<'a>,
        root: Post,
        key: &Key,
        value: &[u8],
    ) -> Result<Post, StateError> {
        if value.is_empty() {
            return self.delete(arena, root, key, 0, 0);
        }
        // The root gathers a written value into a buffer of this size to encode it.
        if value.len() > WRITTEN_MAX {
            return Err(invariant());
        }
        let key_index = self.keys.push(*key).ok_or_else(invariant)?;
        let start = self.values.extend_from_slice(value).ok_or_else(invariant)?;
        let len = u32::try_from(value.len()).map_err(|_| invariant())?;
        let value = Value::Written { start, len };
        self.insert(arena, root, key, key_index, 0, value, 0)
    }

    /// `mpt_root`: the empty-trie root, the root node's hash, or the keccak of a root node
    /// shorter than 32 bytes.
    pub(crate) fn root<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        root: Post,
        crypto: &C,
    ) -> Result<B256, StateError> {
        if root == Post::Empty {
            return Ok(EMPTY_TRIE_ROOT);
        }
        let reference = self.reference(arena, root, crypto, 0)?;
        Ok(match reference.as_hash() {
            Some(hash) => hash,
            None => crypto.keccak256(reference.as_slice()),
        })
    }

    fn node(&self, at: u32) -> Result<Node<'a>, StateError> {
        self.nodes.get(at).copied().ok_or_else(invariant)
    }

    fn node_mut(&mut self, at: u32) -> Result<&mut Node<'a>, StateError> {
        self.nodes.get_mut(at).ok_or_else(invariant)
    }

    fn push(&mut self, node: Node<'a>) -> Result<Post, StateError> {
        self.nodes.push(node).map(Post::Dirty).ok_or_else(invariant)
    }

    fn new_branch(&mut self) -> Result<u32, StateError> {
        match self.push(Node::Branch {
            base: None,
            occupied: 0,
            overrides: NONE,
            value: Value::EMPTY,
        })? {
            Post::Dirty(at) => Ok(at),
            _ => Err(invariant()),
        }
    }

    /// The mutable node at `node`, copied from the decoded node when clean (`_invalidate_hash`
    /// on the node a write descends into); `None` for no node. A placeholder cannot be written.
    fn own(
        &mut self,
        arena: &mut Arena<'a>,
        node: Post,
        level: usize,
    ) -> Result<Option<u32>, StateError> {
        let id = match node {
            Post::Empty => return Ok(None),
            Post::Hashed { parent, offset } => resolve_hashed(arena, parent, offset, level)?,
            Post::Dirty(at) => return Ok(Some(at)),
            Post::Clean(id) => id,
        };
        let decoded = arena
            .reach_node(id, level)
            .map_err(|_| StateError::MalformedNode)?;
        let copy = match decoded.kind {
            NodeKind::Leaf { path, value } => Node::Leaf {
                path: Path::witness(id, path.len()),
                value: Value::Witness(value),
            },
            NodeKind::Extension { path, child } => Node::Extension {
                path: Path::witness(id, path.len()),
                child: Post::of(child, id),
            },
            NodeKind::Branch {
                children, value, ..
            } => {
                let occupied = arena.occupied_mask(children).ok_or_else(invariant)?;
                Node::Branch {
                    base: Some(id),
                    occupied,
                    overrides: NONE,
                    value: Value::Witness(value),
                }
            }
        };
        match self.push(copy)? {
            Post::Dirty(at) => Ok(Some(at)),
            _ => Err(invariant()),
        }
    }

    /// Child `nibble` of the branch at `at`.
    fn child(&self, arena: &mut Arena<'a>, at: u32, nibble: u8) -> Result<Post, StateError> {
        let Node::Branch {
            base, overrides, ..
        } = self.node(at)?
        else {
            return Err(invariant());
        };
        let mut next = overrides;
        while next != NONE {
            let entry = self.overrides.get(next).ok_or_else(invariant)?;
            if entry.nibble == nibble {
                return Ok(entry.child);
            }
            next = entry.next;
        }
        let Some(base) = base else {
            return Ok(Post::Empty);
        };
        // A branch's children are its own id's slots; `child` refuses any other kind.
        let child = arena.child(base, nibble).ok_or_else(invariant)?;
        Ok(Post::of(child, base))
    }

    /// Every child of a branch with `base` and `overrides`, as [`Mutation::child`] gives each,
    /// with the override list walked once rather than once per nibble.
    fn children(
        &self,
        arena: &mut Arena<'a>,
        base: Option<NodeId>,
        overrides: u32,
    ) -> Result<[Post; 16], StateError> {
        let mut children = [Post::Empty; 16];
        if let Some(base) = base {
            // A branch's children are its own id's slots; `children` refuses any other kind.
            let slots = arena.children(base).ok_or_else(invariant)?;
            for (child, slot) in children.iter_mut().zip(slots) {
                *child = Post::of(slot, base);
            }
        }
        let mut next = overrides;
        while next != NONE {
            let entry = self.overrides.get(next).ok_or_else(invariant)?;
            // `set_child` keeps one override per nibble, so the walk's order is free.
            if let Some(child) = children.get_mut(usize::from(entry.nibble)) {
                *child = entry.child;
            }
            next = entry.next;
        }
        Ok(children)
    }

    fn set_child(&mut self, at: u32, nibble: u8, child: Post) -> Result<(), StateError> {
        let Node::Branch { overrides, .. } = self.node(at)? else {
            return Err(invariant());
        };
        let mut next = overrides;
        let mut found = false;
        while next != NONE {
            let entry = self.overrides.get_mut(next).ok_or_else(invariant)?;
            if entry.nibble == nibble {
                entry.child = child;
                found = true;
                break;
            }
            next = entry.next;
        }
        let head = if found {
            overrides
        } else {
            self.overrides
                .push(Override {
                    nibble,
                    child,
                    next: overrides,
                })
                .ok_or_else(invariant)?
        };
        let Node::Branch {
            occupied,
            overrides,
            ..
        } = self.node_mut(at)?
        else {
            return Err(invariant());
        };
        *overrides = head;
        let bit = 1u16 << (nibble & 0x0f);
        if child == Post::Empty {
            *occupied &= !bit;
        } else {
            *occupied |= bit;
        }
        Ok(())
    }

    fn set_value(&mut self, at: u32, new: Value<'a>) -> Result<(), StateError> {
        match self.node_mut(at)? {
            Node::Leaf { value, .. } | Node::Branch { value, .. } => *value = new,
            Node::Extension { .. } => return Err(invariant()),
        }
        Ok(())
    }

    /// Nibble `index` of `path`.
    fn nibble(&self, arena: &mut Arena<'a>, path: &Path, index: usize) -> Result<u8, StateError> {
        view(&self.heads, &self.keys, arena, path)
            .and_then(|view| view.get(index))
            .ok_or_else(invariant)
    }

    /// How many nibbles `path` shares with `key` from nibble `level` on.
    fn shared(
        &self,
        arena: &mut Arena<'a>,
        path: &Path,
        key: &Key,
        level: usize,
    ) -> Result<usize, StateError> {
        let view = view(&self.heads, &self.keys, arena, path).ok_or_else(invariant)?;
        Ok(shared(&view, key, level))
    }

    /// `prefix + path`: the prefix's nibbles and `path`'s own become the new path's own.
    fn join(
        &mut self,
        arena: &mut Arena<'a>,
        prefix: &Path,
        path: &Path,
    ) -> Result<Path, StateError> {
        let head = u32::try_from(self.heads.len()).map_err(|_| invariant())?;
        for index in 0..prefix.len() {
            let nibble = self.nibble(arena, prefix, index)?;
            self.heads.push(nibble).ok_or_else(invariant)?;
        }
        for index in 0..path.head_len {
            let nibble = *self.heads.get(path.head + index).ok_or_else(invariant)?;
            self.heads.push(nibble).ok_or_else(invariant)?;
        }
        Ok(Path {
            head,
            head_len: prefix.len() as u32 + path.head_len,
            tail: path.tail,
        })
    }

    /// `Bytes([nibble]) + path`.
    fn prepend(&mut self, nibble: u8, path: &Path) -> Result<Path, StateError> {
        let head = u32::try_from(self.heads.len()).map_err(|_| invariant())?;
        self.heads.push(nibble).ok_or_else(invariant)?;
        for index in 0..path.head_len {
            let nibble = *self.heads.get(path.head + index).ok_or_else(invariant)?;
            self.heads.push(nibble).ok_or_else(invariant)?;
        }
        Ok(Path {
            head,
            head_len: 1 + path.head_len,
            tail: path.tail,
        })
    }

    /// `_mpt_insert_node`: `node` with `key` set to `value`, the key's nibbles before `level`
    /// already walked.
    #[allow(clippy::too_many_arguments)]
    fn insert(
        &mut self,
        arena: &mut Arena<'a>,
        node: Post,
        key: &Key,
        key_index: u32,
        level: usize,
        value: Value<'a>,
        depth: usize,
    ) -> Result<Post, StateError> {
        if depth > MAX_DEPTH {
            return Err(invariant());
        }
        let Some(at) = self.own(arena, node, level)? else {
            return self.push(Node::Leaf {
                path: Path::key(key_index, key, level),
                value,
            });
        };
        match self.node(at)? {
            // _insert_into_leaf.
            Node::Leaf { path, value: old } => {
                let shared = self.shared(arena, &path, key, level)?;
                if shared == path.len() && level + shared == key.nibbles {
                    self.set_value(at, value)?;
                    return Ok(Post::Dirty(at));
                }
                let branch = self.branch_of_two(
                    arena,
                    path.slice(shared, path.len()),
                    old,
                    Path::key(key_index, key, level + shared),
                    value,
                )?;
                if shared == 0 {
                    return Ok(branch);
                }
                self.push(Node::Extension {
                    path: path.slice(0, shared),
                    child: branch,
                })
            }
            // _insert_into_extension.
            Node::Extension { path, child } => {
                let shared = self.shared(arena, &path, key, level)?;
                if shared == path.len() {
                    let child = extension_child(arena, child, level + shared)?;
                    let child = self.insert(
                        arena,
                        child,
                        key,
                        key_index,
                        level + shared,
                        value,
                        depth + 1,
                    )?;
                    if let Node::Extension { child: slot, .. } = self.node_mut(at)? {
                        *slot = child;
                    }
                    return Ok(Post::Dirty(at));
                }
                let branch = self.split_extension(
                    arena,
                    &path,
                    child,
                    key,
                    key_index,
                    level + shared,
                    shared,
                    value,
                )?;
                if shared == 0 {
                    return Ok(branch);
                }
                self.push(Node::Extension {
                    path: path.slice(0, shared),
                    child: branch,
                })
            }
            // _insert_into_branch.
            Node::Branch { .. } => {
                let Some(nibble) = key.nibble(level) else {
                    self.set_value(at, value)?;
                    return Ok(Post::Dirty(at));
                };
                let child = self.child(arena, at, nibble)?;
                let child =
                    self.insert(arena, child, key, key_index, level + 1, value, depth + 1)?;
                self.set_child(at, nibble, child)?;
                Ok(Post::Dirty(at))
            }
        }
    }

    /// `_create_branch_from_two_leaves`: an empty path puts its value in the branch.
    fn branch_of_two(
        &mut self,
        arena: &mut Arena<'a>,
        first: Path,
        first_value: Value<'a>,
        second: Path,
        second_value: Value<'a>,
    ) -> Result<Post, StateError> {
        let at = self.new_branch()?;
        for (path, value) in [(first, first_value), (second, second_value)] {
            if path.len() == 0 {
                self.set_value(at, value)?;
                continue;
            }
            let nibble = self.nibble(arena, &path, 0)?;
            let leaf = self.push(Node::Leaf {
                path: path.slice(1, path.len()),
                value,
            })?;
            self.set_child(at, nibble, leaf)?;
        }
        Ok(Post::Dirty(at))
    }

    /// `_split_extension`: the branch where the key leaves the extension's path after `shared`
    /// nibbles, at the key's nibble `level`. The extension's child moves below it unchanged.
    #[allow(clippy::too_many_arguments)]
    fn split_extension(
        &mut self,
        arena: &mut Arena<'a>,
        path: &Path,
        child: Post,
        key: &Key,
        key_index: u32,
        level: usize,
        shared: usize,
        value: Value<'a>,
    ) -> Result<Post, StateError> {
        let after = path.slice(shared, path.len());
        let at = self.new_branch()?;
        let first = self.nibble(arena, &after, 0)?;
        let below = if after.len() == 1 {
            child
        } else {
            self.push(Node::Extension {
                path: after.slice(1, after.len()),
                child,
            })?
        };
        self.set_child(at, first, below)?;
        match key.nibble(level) {
            None => self.set_value(at, value)?,
            Some(nibble) => {
                if self.child(arena, at, nibble)? != Post::Empty {
                    return Err(invariant());
                }
                let leaf = self.push(Node::Leaf {
                    path: Path::key(key_index, key, level + 1),
                    value,
                })?;
                self.set_child(at, nibble, leaf)?;
            }
        }
        Ok(Post::Dirty(at))
    }

    /// `_mpt_delete_node`: `node` without `key`.
    fn delete(
        &mut self,
        arena: &mut Arena<'a>,
        node: Post,
        key: &Key,
        level: usize,
        depth: usize,
    ) -> Result<Post, StateError> {
        if depth > MAX_DEPTH {
            return Err(invariant());
        }
        let Some(at) = self.own(arena, node, level)? else {
            return Ok(Post::Empty);
        };
        match self.node(at)? {
            Node::Leaf { path, .. } => {
                let shared = self.shared(arena, &path, key, level)?;
                if shared == path.len() && level + shared == key.nibbles {
                    return Ok(Post::Empty);
                }
                Ok(Post::Dirty(at))
            }
            // _delete_from_extension.
            Node::Extension { path, child } => {
                let shared = self.shared(arena, &path, key, level)?;
                if shared < path.len() {
                    return Ok(Post::Dirty(at));
                }
                let child = extension_child(arena, child, level + shared)?;
                let child = self.delete(arena, child, key, level + shared, depth + 1)?;
                let below = match child {
                    Post::Empty => return Ok(Post::Empty),
                    Post::Dirty(below) => Some(self.node(below)?),
                    _ => None,
                };
                match below {
                    Some(Node::Extension {
                        path: inner,
                        child: grandchild,
                    }) => {
                        let joined = self.join(arena, &path, &inner)?;
                        self.push(Node::Extension {
                            path: joined,
                            child: grandchild,
                        })
                    }
                    Some(Node::Leaf { path: inner, value }) => {
                        let joined = self.join(arena, &path, &inner)?;
                        self.push(Node::Leaf {
                            path: joined,
                            value,
                        })
                    }
                    _ => {
                        if let Node::Extension { child: slot, .. } = self.node_mut(at)? {
                            *slot = child;
                        }
                        Ok(Post::Dirty(at))
                    }
                }
            }
            // _delete_from_branch.
            Node::Branch { value, .. } => {
                match key.nibble(level) {
                    None => {
                        if value.is_empty() {
                            return Ok(Post::Dirty(at));
                        }
                        self.set_value(at, Value::EMPTY)?;
                    }
                    Some(nibble) => {
                        let child = self.child(arena, at, nibble)?;
                        if child == Post::Empty {
                            return Ok(Post::Dirty(at));
                        }
                        let child = self.delete(arena, child, key, level + 1, depth + 1)?;
                        self.set_child(at, nibble, child)?;
                    }
                }
                self.collapse(arena, at, level)
            }
        }
    }

    /// `_collapse_branch`: a branch left with one child and no value merges into it, and one
    /// left with only its value becomes a leaf with an empty path. The last child must be
    /// resolved, whatever its kind.
    fn collapse(
        &mut self,
        arena: &mut Arena<'a>,
        at: u32,
        level: usize,
    ) -> Result<Post, StateError> {
        let Node::Branch {
            occupied, value, ..
        } = self.node(at)?
        else {
            return Err(invariant());
        };
        if occupied == 0 {
            if value.is_empty() {
                return Err(invariant());
            }
            return self.push(Node::Leaf {
                path: Path::EMPTY,
                value,
            });
        }
        if occupied.count_ones() != 1 || !value.is_empty() {
            return Ok(Post::Dirty(at));
        }
        let nibble = occupied.trailing_zeros() as u8;
        let child = match self.child(arena, at, nibble)? {
            Post::Empty => return Err(invariant()),
            Post::Hashed { parent, offset } => {
                let id = resolve_hashed(arena, parent, offset, level + 1)?;
                self.set_child(at, nibble, Post::Clean(id))?;
                return self.collapse(arena, at, level);
            }
            Post::Clean(id) => {
                let decoded = arena
                    .reach_node(id, level + 1)
                    .map_err(|_| StateError::MalformedNode)?;
                match decoded.kind {
                    NodeKind::Leaf { path, value } => Node::Leaf {
                        path: Path::witness(id, path.len()),
                        value: Value::Witness(value),
                    },
                    NodeKind::Extension { path, child } => Node::Extension {
                        path: Path::witness(id, path.len()),
                        child: Post::of(child, id),
                    },
                    NodeKind::Branch { .. } => {
                        let path = self.prepend(nibble, &Path::EMPTY)?;
                        return self.push(Node::Extension {
                            path,
                            child: Post::Clean(id),
                        });
                    }
                }
            }
            Post::Dirty(below) => match self.node(below)? {
                Node::Branch { .. } => {
                    let path = self.prepend(nibble, &Path::EMPTY)?;
                    return self.push(Node::Extension {
                        path,
                        child: Post::Dirty(below),
                    });
                }
                other => other,
            },
        };
        match child {
            Node::Leaf { path, value } => {
                let path = self.prepend(nibble, &path)?;
                self.push(Node::Leaf { path, value })
            }
            Node::Extension { path, child } => {
                let path = self.prepend(nibble, &path)?;
                self.push(Node::Extension { path, child })
            }
            Node::Branch { .. } => Err(invariant()),
        }
    }

    /// What a parent embeds for `node` (`_encode_mutable_node_to_extended`): a placeholder's
    /// hash, a clean node's witness hash when its encoding is 32 bytes or more and its witness
    /// bytes inline when shorter, otherwise the node encoded from its fields, inline when
    /// shorter than 32 bytes.
    fn reference<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        node: Post,
        crypto: &C,
        depth: usize,
    ) -> Result<ChildRef, StateError> {
        if depth > MAX_DEPTH {
            return Err(invariant());
        }
        match node {
            Post::Empty => Ok(ChildRef::empty()),
            Post::Hashed { parent, offset } => arena
                .hash_at(parent, offset)
                .map(ChildRef::hash)
                .ok_or_else(invariant),
            Post::Clean(id) => {
                // A clean child's bytes, whether or not a reach has checked it: an inline child
                // no operation reached is emitted unresolved.
                let encoding = arena.encoding(id).ok_or_else(invariant)?;
                if encoding.len() >= 32 {
                    // An inline node of 32 bytes or more has no witness entry to take the hash of.
                    let hash = match arena.entry_hash(id) {
                        Some(hash) => hash,
                        None => crypto.keccak256(encoding),
                    };
                    return Ok(ChildRef::hash(hash));
                }
                // The spec emits an unresolved inline child as its witness bytes, which a
                // re-encoding would change wherever they encode a hex-prefix leniently
                // (`compact_to_nibbles`).
                ChildRef::inline(encoding).ok_or_else(invariant)
            }
            Post::Dirty(at) => self.encode_dirty(arena, at, crypto, depth),
        }
    }

    fn encode_dirty<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        at: u32,
        crypto: &C,
        depth: usize,
    ) -> Result<ChildRef, StateError> {
        let mut written = [0u8; WRITTEN_MAX];
        match self.node(at)? {
            Node::Leaf { path, value } => {
                let value = self.value(value, &mut written)?;
                let path = view(&self.heads, &self.keys, arena, &path).ok_or_else(invariant)?;
                let shape = Shape::Leaf { path, value };
                encode(&mut self.buffer, self.start, &shape, crypto).ok_or_else(invariant)
            }
            Node::Extension { path, child } => {
                let child = self.reference(arena, child, crypto, depth + 1)?;
                let path = view(&self.heads, &self.keys, arena, &path).ok_or_else(invariant)?;
                let shape = Shape::Extension { path, child };
                encode(&mut self.buffer, self.start, &shape, crypto).ok_or_else(invariant)
            }
            Node::Branch {
                base,
                overrides,
                value,
                ..
            } => {
                let children = self.children(arena, base, overrides)?;
                // First the references that take work, before the buffer holds this branch: a
                // dirty child, and a clean one without an entry hash to copy. The other slots,
                // most of a written branch's, are copied from where they lie when the branch is
                // written; a change to `reference`'s rules must change both loops.
                let refs_mark = self.refs.len();
                let mut computed = 0u16;
                for (nibble, child) in children.iter().enumerate() {
                    let needs = match *child {
                        Post::Dirty(_) => true,
                        Post::Clean(id) => {
                            let encoding = arena.encoding(id).ok_or_else(invariant)?;
                            encoding.len() < 32 || arena.entry_hash_ref(id).is_none()
                        }
                        Post::Empty | Post::Hashed { .. } => false,
                    };
                    if needs {
                        let reference = self.reference(arena, *child, crypto, depth + 1)?;
                        self.refs.push(reference);
                        computed |= 1 << nibble;
                    }
                }
                let value = self.value(value, &mut written)?;
                let payload_start = self.start + LIST_HEADER_MAX;
                let mut out = NodeWriter {
                    bytes: self
                        .buffer
                        .get_mut(..payload_start + PAYLOAD_MAX)
                        .ok_or_else(invariant)?,
                    at: payload_start,
                };
                let mut next_ref = refs_mark;
                // The base's encoding, where every placeholder its slots hold lies: read once.
                let base_encoding = match base {
                    Some(base) => arena.encoding(base),
                    None => None,
                };
                for (nibble, child) in children.iter().enumerate() {
                    if computed & (1 << nibble) != 0 {
                        let reference = self.refs.get(next_ref).ok_or_else(invariant)?;
                        next_ref += 1;
                        out.reference(reference).ok_or_else(invariant)?;
                        continue;
                    }
                    match *child {
                        Post::Empty => out.byte(0x80),
                        Post::Hashed { parent, offset } => {
                            let start = usize::from(offset);
                            let encoding = match base_encoding {
                                Some(encoding) if base == Some(parent) => Some(encoding),
                                _ => arena.encoding(parent),
                            };
                            let hash = encoding
                                .and_then(|encoding| encoding.get(start..start + 32))
                                .ok_or_else(invariant)?;
                            out.byte(0x80 + 32).and_then(|()| out.slice(hash))
                        }
                        Post::Clean(id) => {
                            let hash = arena.entry_hash_ref(id).ok_or_else(invariant)?;
                            out.byte(0x80 + 32).and_then(|()| out.slice(&hash.0))
                        }
                        Post::Dirty(_) => None,
                    }
                    .ok_or_else(invariant)?;
                }
                out.string(value).ok_or_else(invariant)?;
                let end = out.at;
                self.refs.truncate(refs_mark);
                let payload = end - payload_start;
                let header: &[u8] = match payload {
                    0..56 => &[0xc0 + payload as u8],
                    56..256 => &[0xf8, payload as u8],
                    256..65536 => &[0xf9, (payload >> 8) as u8, payload as u8],
                    _ => return Err(invariant()),
                };
                let begin = payload_start - header.len();
                self.buffer
                    .get_mut(begin..payload_start)
                    .ok_or_else(invariant)?
                    .copy_from_slice(header);
                let encoded = self.buffer.get(begin..end).ok_or_else(invariant)?;
                Ok(match ChildRef::inline(encoded) {
                    Some(inline) => inline,
                    None => ChildRef::hash(crypto.keccak256(encoded)),
                })
            }
        }
    }

    /// The bytes of `value`, a written one gathered into `out`.
    fn value<'v>(&self, value: Value<'v>, out: &'v mut [u8]) -> Result<&'v [u8], StateError> {
        match value {
            Value::Witness(bytes) => Ok(bytes),
            Value::Written { start, len } => {
                let bytes = out.get_mut(..len as usize).ok_or_else(invariant)?;
                self.values.copy_to(start, bytes).ok_or_else(invariant)?;
                Ok(bytes)
            }
        }
    }
}

// The post-state root of one trie from its writes sorted by key, in one post-order walk of the
// decoded trie merged with the writes: untouched slots are written from where they lie, touched
// ones recurse, a collapse is decided on a branch's final children, and each new node is encoded
// and hashed once. Any order of successful writes ends at the same trie, and a decoded node is
// re-encoded exactly when some write's key runs through its position, so the batch gives the
// spec's root.

/// A staged write: its key's index in [`Mutation::keys`] and its value, empty to delete.
#[derive(Clone, Copy, Debug)]
struct Write<'a> {
    key: u32,
    value: Value<'a>,
    /// Whether the value may be the one the trie holds at the key; only then are its bytes
    /// compared with the trie's ([`Mutation::rewritten`]).
    maybe_same: bool,
}

/// What a written subtree became.
#[derive(Clone, Copy, Debug)]
enum Out<'a> {
    Empty,
    /// A decoded child no write reached, or a placeholder: referenced as it is.
    Clean(Post),
    /// A finished branch: nothing above changes its encoding.
    Done(ChildRef),
    /// A leaf or an extension whose path a collapse above may still lengthen.
    Leaf {
        path: Path,
        value: Value<'a>,
    },
    Extension {
        path: Path,
        child: Below,
    },
    /// A finished branch whose 33-byte reference the walk wrote into the slot its parent's live
    /// frame gave it ([`Mutation::deliver`]): the parent has nothing left to write or keep.
    Delivered,
}

#[derive(Clone, Copy, Debug)]
enum Below {
    Post(Post),
    Done(ChildRef),
    /// A finished branch no write changed: the extension above may re-encode to its witness
    /// bytes.
    Same(ChildRef),
}

/// What the lean pass made of a subtree ([`Mutation::eval`]).
#[derive(Clone, Copy, Debug)]
enum Lean {
    /// Its node's new hash, for the parent's 33-byte slot, in [`Mutation::lean_hash`].
    Ref,
    /// No node left: a leaf the writes deleted.
    Empty,
    /// A subtree the caller walks the general way.
    Unhandled,
}

/// What a written subtree gives its parent's slot in the lean pass ([`Mutation::fitted`]).
#[derive(Clone, Copy, Debug)]
enum Slot {
    /// A 33-byte reference: `0xa0` and the hash in [`Mutation::lean_hash`].
    Ref,
    /// No node: the slot is `0x80`.
    Empty,
    /// Anything else, an inline node or a clean child: the lean pass leaves the branch.
    Unfit,
}

/// A lean branch on a single write's path ([`Mutation::eval_one`]): what its slot needs once
/// the write's subtree below it is done. Every field is a whole word, so that it is stored and
/// read back in one access each.
#[derive(Clone, Copy, Debug)]
struct LeanStep<'a> {
    encoding: &'a [u8],
    id: usize,
    mask: usize,
    header: usize,
    nibble: usize,
}

impl LeanStep<'_> {
    /// A step no branch has written yet.
    const UNSET: Self = Self {
        encoding: &[],
        id: 0,
        mask: 0,
        header: 0,
        nibble: 0,
    };
}

/// [`Mutation::lean_path`]'s stack, made once: one step a level a write's path can pass.
#[cold]
#[inline(never)]
fn lean_path<'a>() -> Box<[LeanStep<'a>; LEAN_PATH]> {
    Box::new([LeanStep::UNSET; LEAN_PATH])
}

/// A leaf of a subtree built from sorted items.
#[derive(Clone, Copy, Debug)]
enum Item<'a> {
    Written(Write<'a>),
    /// A decoded leaf whose path starts at nibble `base`.
    Leaf {
        node: NodeId,
        base: u32,
        value: Value<'a>,
    },
    /// What a decoded extension's subtree became, its path starting at nibble `base`.
    Subtree {
        node: NodeId,
        base: u32,
        content: Out<'a>,
    },
}

impl<'a> Mutation<'a> {
    /// Stages `mpt_set(trie, key, value)` for [`Mutation::batch_root`]; an empty value deletes.
    /// `maybe_same` is `false` only when the caller knows `value` is not the one the trie holds
    /// at `key`: the hint spares the comparison of the two.
    pub(crate) fn stage(
        &mut self,
        key: &Key,
        value: &[u8],
        maybe_same: bool,
    ) -> Result<(), StateError> {
        if value.len() > WRITTEN_MAX {
            return Err(invariant());
        }
        let key = self.keys.push(*key).ok_or_else(invariant)?;
        let start = self.values.extend_from_slice(value).ok_or_else(invariant)?;
        let len = u32::try_from(value.len()).map_err(|_| invariant())?;
        self.staged.push(Write {
            key,
            value: Value::Written { start, len },
            maybe_same,
        });
        Ok(())
    }

    /// The staged writes applied one by one in the order staged, as [`Mutation::set`] does: the
    /// fallback when a batch would not fail where the spec does.
    pub(crate) fn apply_staged(
        &mut self,
        arena: &mut Arena<'a>,
        mut root: Post,
    ) -> Result<Post, StateError> {
        for index in 0..self.staged.len() {
            let write = *self.staged.get(index).ok_or_else(invariant)?;
            let key = *self.keys.get(write.key).ok_or_else(invariant)?;
            root = if write.value.is_empty() {
                self.delete(arena, root, &key, 0, 0)?
            } else {
                self.insert(arena, root, &key, write.key, 0, write.value, 0)?
            };
        }
        Ok(root)
    }

    /// `mpt_root` after the staged writes, in the order staged: one sorted batch, which gives
    /// the spec's root and failures when each key is staged once and no deletion of a key the
    /// trie holds precedes an insert ([`Mutation::order_matters`]); otherwise one write at a
    /// time. The one dispatcher every caller goes through. It takes only the trie as decoded,
    /// before any write, and both reads whether the trie holds a key and starts the writes from
    /// it, so no caller supplies either. Returns the root and the path it took.
    pub(crate) fn staged_root<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        decoded: Child,
        dispatch: Dispatch,
        crypto: &C,
    ) -> (Result<B256, StateError>, Taken) {
        let root = match Post::root(decoded) {
            Ok(root) => root,
            Err(error) => return (Err(error), Taken::Sequential),
        };
        let sequential = match dispatch {
            Dispatch::Auto => match self.order_matters(arena, decoded) {
                Ok(matters) => matters,
                Err(error) => return (Err(error), Taken::Sequential),
            },
            Dispatch::Sequential => true,
            Dispatch::Batch => false,
        };
        if !sequential {
            match self.batch_root(arena, root, dispatch == Dispatch::Batch, crypto) {
                Ok(None) => {}
                batched => {
                    return (
                        batched.and_then(|root| root.ok_or_else(invariant)),
                        Taken::Batch,
                    );
                }
            }
        }
        let root = self
            .apply_staged(arena, root)
            .and_then(|root| self.root(arena, root, crypto));
        (root, Taken::Sequential)
    }

    /// Whether a deletion of a key the trie holds comes before an insert, where a batch may
    /// fail differently from the writes in order. Only a deletion before the last insert can,
    /// so only those read the trie: a storage trie, staged as the spec writes it (inserts, then
    /// deletions), reads nothing. The writes in order and the batch build the same trie, and
    /// differ only where such a deletion leaves its branch one child before an insert gives it
    /// another: the spec then collapses the branch and resolves that child, which the batch
    /// never reaches. So one held deletion matters only when its branch would keep one other
    /// child and that child does not resolve ([`Arena::loses_child_safely`]). A read that fails,
    /// a second held deletion, and a key a branch's value holds count as mattering.
    fn order_matters(&self, arena: &mut Arena<'a>, decoded: Child) -> Result<bool, StateError> {
        let last_insert = self
            .staged
            .iter()
            .rposition(|write| !write.value.is_empty());
        let mut held = None;
        for write in self.staged.iter().take(last_insert.unwrap_or(0)) {
            if write.value.is_empty() {
                let key = self.keys.get(write.key).ok_or_else(invariant)?;
                let path = key.bytes.0.get(..key.nibbles / 2).unwrap_or_default();
                match arena.holder(decoded, path) {
                    Ok(Holder::Absent) => {}
                    Ok(holder) if held.is_none() => held = Some(holder),
                    _ => return Ok(true),
                }
            }
        }
        Ok(match held {
            None | Some(Holder::Absent | Holder::Root) => false,
            Some(Holder::Slot {
                branch,
                depth,
                nibble,
            }) => !arena.loses_child_safely(branch, depth, nibble),
            Some(Holder::Other) => true,
        })
    }

    /// `mpt_root` after the staged writes as one batch, `None` when a key is staged twice
    /// (unless `forced`).
    fn batch_root<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        root: Post,
        forced: bool,
        crypto: &C,
    ) -> Result<Option<B256>, StateError> {
        if self.staged.is_empty() {
            return self.root(arena, root, crypto).map(Some);
        }
        let mut order = core::mem::take(&mut self.order);
        let sorted = order_by_key(&mut order, &self.staged, &self.keys);
        // Writes in key order, after the staged ones, and their keys.
        let first = self.staged.len();
        self.sorted.clear();
        self.sorted_from = first;
        for packed in &order {
            let write = *self
                .staged
                .get(*packed as u32 as usize)
                .ok_or_else(invariant)?;
            self.staged.push(write);
            let key = *self.keys.get(write.key).ok_or_else(invariant)?;
            self.sorted.push(key);
        }
        self.order = order;
        sorted.ok_or_else(invariant)?;
        // A key staged twice is not a set of writes the batch covers.
        let duplicate = self.sorted.windows(2).any(|pair| pair[0] == pair[1]);
        if duplicate && !forced {
            self.staged.truncate(first);
            return Ok(None);
        }
        // The lean pass first; a trie it does not take goes the general way whole.
        if self.lean()
            && let Post::Clean(id) = root
            && let Lean::Ref = self.eval_writes(arena, id, first, self.staged.len(), 0, crypto)?
        {
            self.staged.truncate(first);
            return Ok(Some(self.lean_hash));
        }
        let out = self.walk(arena, root, first, self.staged.len(), 0, crypto, 0)?;
        let reference = self.finish(arena, out, crypto, 0)?;
        self.staged.truncate(first);
        if reference == ChildRef::empty() {
            return Ok(Some(EMPTY_TRIE_ROOT));
        }
        Ok(Some(match reference.as_hash() {
            Some(hash) => hash,
            None => crypto.keccak256(reference.as_slice()),
        }))
    }

    /// A write's value over a decoded one: the decoded bytes when they are equal, so that what
    /// is built above can still re-encode to its witness bytes; otherwise the written value,
    /// counted as a change.
    fn rewritten(&mut self, write: Write<'a>, decoded: &'a [u8]) -> Result<Value<'a>, StateError> {
        let written = write.value;
        let same = write.maybe_same
            && match written {
                Value::Witness(bytes) => bytes == decoded,
                Value::Written { len, .. } if len as usize != decoded.len() => false,
                // Compared where it lies unless it spans two chunks of `values`.
                Value::Written { start, len } => match self.values.slice(start, len as usize) {
                    Some(bytes) => bytes == decoded,
                    None => {
                        let mut bytes = [0u8; WRITTEN_MAX];
                        self.value(written, &mut bytes)? == decoded
                    }
                },
            };
        if same {
            return Ok(Value::Witness(decoded));
        }
        self.changes = self.changes.wrapping_add(1);
        Ok(written)
    }

    /// Nibble `level` of staged write `index`'s key, read where the key lies.
    #[inline(always)]
    fn key_nibble(&self, index: usize, level: usize) -> Result<Option<u8>, StateError> {
        Ok(self.sorted_key(index)?.nibble(level))
    }

    /// The key of staged write `index`, one the batch sorted.
    #[inline(always)]
    fn sorted_key(&self, index: usize) -> Result<&Key, StateError> {
        self.sorted
            .get(index.wrapping_sub(self.sorted_from))
            .ok_or_else(invariant)
    }

    fn written(&self, index: usize) -> Result<(Write<'a>, Key), StateError> {
        let write = *self.staged.get(index).ok_or_else(invariant)?;
        Ok((write, *self.sorted_key(index)?))
    }

    /// The writes `start..end` (sorted, at least one) applied below `node`, whose position is
    /// the keys' first `level` nibbles.
    #[allow(clippy::too_many_arguments)]
    fn walk<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        node: Post,
        start: usize,
        end: usize,
        level: usize,
        crypto: &C,
        depth: usize,
    ) -> Result<Out<'a>, StateError> {
        let dest = core::mem::take(&mut self.deliver);
        if depth > MAX_DEPTH || start >= end {
            return Err(invariant());
        }
        let id = match node {
            Post::Empty => {
                let mark = self.items.len();
                for index in start..end {
                    let (write, _) = self.written(index)?;
                    if !write.value.is_empty() {
                        self.items.push(Item::Written(write));
                    }
                }
                if self.items.len() > mark {
                    self.changes = self.changes.wrapping_add(1);
                }
                let out = self.build(arena, mark, self.items.len(), level, crypto, depth);
                self.items.truncate(mark);
                return out;
            }
            Post::Hashed { parent, offset } => resolve_hashed(arena, parent, offset, level)?,
            Post::Dirty(_) => return Err(invariant()),
            // Reached at `level` by every caller: the root at decode, a branch's child through
            // `reach_child`, an extension's through `reach_extension_child`.
            Post::Clean(id) => id,
        };
        let decoded = arena.node(id).ok_or_else(invariant)?;
        match decoded.kind {
            NodeKind::Leaf { path, value } => {
                self.walk_leaf(arena, id, path, value, start, end, level, crypto, depth)
            }
            NodeKind::Extension { path, child } => {
                self.walk_extension(arena, id, path, child, start, end, level, crypto, depth)
            }
            NodeKind::Branch {
                children,
                value,
                shaped,
                mask,
            } => {
                // Only a branch decoded in the writer's shape with no value is spliced.
                let shape = (shaped && value.is_empty()).then_some((decoded.encoding, mask));
                self.walk_branch(
                    arena, id, children, value, start, end, level, crypto, depth, dest, shape,
                )
            }
        }
    }

    /// The lean pass over decoded node `id` and the writes `start..end` (sorted, at least one)
    /// below it, its position the keys' first `level` nibbles, reached there by its caller as
    /// [`Mutation::walk`]'s node is: its new hash, or [`Lean::Unhandled`] for a node the caller
    /// must walk the general way. It takes a branch in the writer's shape with no value
    /// ([`Arena::lean_branch`]) and splices its touched slots, each a 32-byte reference, into a
    /// copy of its witness encoding made at the first slot that changes; a branch whose writes
    /// fill an empty slot or empty a filled one, and keep two children at least, is written
    /// slot by slot instead ([`Mutation::rewrite_branch`]). A leaf goes through
    /// [`Mutation::walk_leaf`]. A child it does not take goes the general way, alone; a child
    /// whose result is neither a 33-byte reference nor no node, a key that ends at the branch
    /// and a branch left with one child or none leave the branch to its caller. Reaches, writes
    /// and failures come in [`Mutation::walk_branch`]'s order, and a branch writes the bytes
    /// [`Mutation::finish_branch`] or its live frame would, so every hash is the one the general
    /// walk gives.
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn eval<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        id: NodeId,
        start: usize,
        end: usize,
        level: usize,
        crypto: &C,
    ) -> Result<Lean, StateError> {
        // The walk's depth is its level here: every lean step takes one nibble.
        if level > MAX_DEPTH || start >= end {
            return Err(invariant());
        }
        let Some(branch) = arena.lean_branch(id).filter(|_| arena.entries_kept()) else {
            return self.eval_other(arena, id, start, end, level, crypto);
        };
        let LeanBranch {
            encoding,
            mut summary,
            mask,
            header,
        } = branch;
        // As `open_frame` checks: a header, 16 slots laid out by the mask and the empty value.
        if encoding.len() != header + 17 + 32 * mask.count_ones() as usize
            || encoding.last() != Some(&0x80)
            || !matches!(header, 2 | 3)
        {
            return Ok(Lean::Unhandled);
        }
        // A key that ends here writes the branch's value.
        if self.key_nibble(start, level)?.is_none() {
            lean_count!(BRANCHES_LEFT);
            return Ok(Lean::Unhandled);
        }
        lean_count!(BRANCHES);
        // The frame, copied at the first slot that changes: it is copied once the frame stack's
        // top has moved past `frame`. Few values live across the recursion, so that its frame
        // stays small: the slots the writes fill where the witness had none in the low half of
        // `changed` (their hashes on `self.filled`, so their count gives where they start), the
        // slots they empty in the high half; either changes the branch's layout, which is then
        // written slot by slot at the end.
        let frame = self.frames_top;
        let mut changed = 0u32;
        let mut index = start;
        while index < end {
            let nibble = self.key_nibble(index, level)?.ok_or_else(invariant)?;
            let mut run_end = index + 1;
            while run_end < end && self.key_nibble(run_end, level)? == Some(nibble) {
                run_end += 1;
            }
            let bit = 1u16 << nibble;
            let slot = if mask & bit == 0 {
                // An empty slot (`_resolve` of `0x80` is no node): the writes build its subtree.
                self.general_child(arena, Post::Empty, index, run_end, level + 1, crypto)?
            } else {
                // `_resolve(node.children[nibble], level + 1)`, the child the run is written into.
                let (child, after) = arena
                    .reach_lean_slot(id, encoding, summary, nibble, level + 1)
                    .map_err(|_| StateError::MalformedNode)?;
                summary = after;
                match child {
                    Child::Node(child) => {
                        match self.eval_writes(arena, child, index, run_end, level + 1, crypto)? {
                            Lean::Ref => Slot::Ref,
                            Lean::Empty => Slot::Empty,
                            Lean::Unhandled => self.general_child(
                                arena,
                                Post::Clean(child),
                                index,
                                run_end,
                                level + 1,
                                crypto,
                            )?,
                        }
                    }
                    child => self.general_child(
                        arena,
                        Post::of(child, id),
                        index,
                        run_end,
                        level + 1,
                        crypto,
                    )?,
                }
            };
            index = run_end;
            if !self.take_slot::<false>(
                slot,
                encoding,
                header,
                mask,
                nibble,
                frame,
                &mut 0,
                &mut changed,
            )? {
                return Ok(Lean::Unhandled);
            }
        }
        self.close_lean::<false, C>(arena, id, encoding, header, mask, frame, 0, changed, crypto)
    }

    /// [`Mutation::eval`] of the writes `start..end` below node `id`, or [`Mutation::eval_one`]
    /// when they are one.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn eval_writes<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        id: NodeId,
        start: usize,
        end: usize,
        level: usize,
        crypto: &C,
    ) -> Result<Lean, StateError> {
        if end == start + 1 {
            self.eval_one(arena, id, start, level, crypto)
        } else {
            self.eval(arena, id, start, end, level, crypto)
        }
    }

    /// What slot `nibble` of a lean branch takes from its child's result `slot`: a hash
    /// spliced into the branch's frame (its witness `encoding` copied to `frame` at the first
    /// slot that changes), or pushed on [`Mutation::filled`] for a slot the witness had empty;
    /// a slot the writes fill or empty is recorded in `changed`, filled in the low half and
    /// emptied in the high half. `false` when the pass leaves the branch to its caller, its
    /// frame and filled hashes dropped.
    ///
    /// With `SUFFIX`, a full branch's frame is copied from the start of the 136-byte block
    /// holding its first change on, and `from` is set there: the blocks before it stay the
    /// entry's, which the branch's hash resumes after, from the state the index kept
    /// ([`Mutation::close_lean`]). A later change below them copies the blocks between. Only
    /// the single write's path takes it: [`Mutation::eval`] recurses with the frame open, and a
    /// value more live across each call would cost more than it saves.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn take_slot<const SUFFIX: bool>(
        &mut self,
        slot: Slot,
        encoding: &[u8],
        header: usize,
        mask: u16,
        nibble: u8,
        frame: usize,
        from: &mut usize,
        changed: &mut u32,
    ) -> Result<bool, StateError> {
        let bit = 1u16 << nibble;
        let hash = match slot {
            Slot::Ref => self.lean_hash,
            Slot::Empty => {
                // A slot the witness filled, emptied; an empty one stays empty.
                *changed |= u32::from(mask & bit) << 16;
                return Ok(true);
            }
            Slot::Unfit => {
                self.leave_lean(frame, *changed);
                return Ok(false);
            }
        };
        if mask & bit == 0 {
            *changed |= u32::from(bit);
            self.filled.push(hash);
            return Ok(true);
        }
        let below = mask & (bit - 1);
        let at = header + usize::from(nibble) + 32 * below.count_ones() as usize;
        let old = encoding.get(at + 1..at + 33).ok_or_else(invariant)?;
        if old != hash.0.as_slice() {
            // The block holding the slot's first byte, where a full branch's copy starts.
            let block = if SUFFIX && encoding.len() == FULL_BRANCH_LEN {
                (at + 1) / KECCAK_RATE * KECCAK_RATE
            } else {
                0
            };
            if self.frames_top == frame {
                let room = FRAME_MAX.min(encoding.len().next_multiple_of(8));
                let (Some(bytes), Some(source)) = (
                    self.frames.get_mut(frame + block..frame + encoding.len()),
                    encoding.get(block..),
                ) else {
                    self.leave_lean(frame, *changed);
                    return Ok(false);
                };
                bytes.copy_from_slice(source);
                *from = block;
                self.frames_top = frame + room;
            } else if block < *from {
                // A change below the blocks copied so far: the blocks between are copied too.
                self.frames
                    .get_mut(frame + block..frame + *from)
                    .ok_or_else(invariant)?
                    .copy_from_slice(encoding.get(block..*from).ok_or_else(invariant)?);
                *from = block;
            }
            self.frames
                .get_mut(frame + at + 1..frame + at + 33)
                .ok_or_else(invariant)?
                .copy_from_slice(&hash.0);
        }
        Ok(true)
    }

    /// Lean branch `id` once each touched slot took its child's result
    /// ([`Mutation::take_slot`]): its hash in [`Mutation::lean_hash`], its witness entry's when
    /// no slot changed, its frame's when only references did, or written slot by slot when the
    /// writes filled or emptied a slot; [`Lean::Unhandled`] for a branch left with one child or
    /// none, which collapses the general walk's way.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn close_lean<const SUFFIX: bool, C: Crypto>(
        &mut self,
        arena: &Arena<'a>,
        id: NodeId,
        encoding: &[u8],
        header: usize,
        mask: u16,
        frame: usize,
        from: usize,
        changed: u32,
        crypto: &C,
    ) -> Result<Lean, StateError> {
        if changed != 0 {
            let (filled, emptied) = (changed as u16, (changed >> 16) as u16);
            let kept = (mask & !emptied) | filled;
            // A branch left with one child or none collapses: the general walk's.
            if kept.count_ones() < 2 {
                self.leave_lean(frame, changed);
                return Ok(Lean::Unhandled);
            }
            lean_count!(BRANCHES_REWRITTEN);
            let filled_mark = self.filled.len() - filled.count_ones() as usize;
            let copied = (self.frames_top != frame).then_some(frame);
            if SUFFIX && copied.is_some() && from > 0 {
                // The rewrite reads the whole frame: the blocks a full branch's copy left out
                // first ([`Mutation::take_slot`]).
                self.frames
                    .get_mut(frame..frame + from)
                    .ok_or_else(invariant)?
                    .copy_from_slice(encoding.get(..from).ok_or_else(invariant)?);
            }
            let hash = self.rewrite_branch(
                encoding,
                header,
                mask,
                kept,
                filled,
                copied,
                filled_mark,
                crypto,
            )?;
            self.frames_top = frame;
            self.filled.truncate(filled_mark);
            self.lean_hash = hash;
            return Ok(Lean::Ref);
        }
        if self.frames_top == frame {
            // No slot changed: the frame would be the witness encoding.
            self.lean_hash = arena.entry_hash(id).ok_or_else(invariant)?;
            return Ok(Lean::Ref);
        }
        let encoded = self
            .frames
            .get(frame..frame + encoding.len())
            .ok_or_else(invariant)?;
        self.lean_hash = match (SUFFIX && encoding.len() == FULL_BRANCH_LEN, from) {
            // The first change is in the first block: nothing to resume after.
            (true, 0) => crypto.keccak256(encoded),
            // The blocks before `from` are the entry's: the hash resumes after them.
            (true, from) => arena.index().keccak256_edited_after(
                id,
                encoding,
                from / KECCAK_RATE,
                encoded.get(from..).ok_or_else(invariant)?,
                crypto,
            ),
            (false, _) => frame_hash(arena, id, encoded, crypto),
        };
        self.frames_top = frame;
        Ok(Lean::Ref)
    }

    /// [`Mutation::eval`] of the single write `index` below node `id`, at `level`. Each lean
    /// branch on the write's path is touched in one slot, so the pass goes down the path in one
    /// loop, keeping the lean branches it passes on a stack, and back up in a second, each
    /// branch's slot taking its child's result; [`Mutation::eval`] makes a call per branch and
    /// keeps the branch's state in that call's stack frame. The reaches, writes, failures and
    /// hashes are [`Mutation::eval`]'s, in its order.
    #[inline(never)]
    fn eval_one<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        id: NodeId,
        index: usize,
        level: usize,
        crypto: &C,
    ) -> Result<Lean, StateError> {
        // A node that is not a lean branch goes to `eval_other` before anything is set up.
        if level > MAX_DEPTH {
            return Err(invariant());
        }
        let Some(branch) = arena.lean_branch(id).filter(|_| arena.entries_kept()) else {
            return self.eval_other(arena, id, index, index + 1, level, crypto);
        };
        // The stack, held here while the pass runs: made again only after a failure left it out.
        let mut path = self.lean_path.take().unwrap_or_else(lean_path);
        let lean = self.eval_path(&mut path, arena, id, branch, index, level, crypto);
        self.lean_path = Some(path);
        lean
    }

    /// [`Mutation::eval_one`]'s two loops from lean branch `id` (`branch`), keeping the lean
    /// branches passed on the way down in `path[..len]`.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn eval_path<C: Crypto>(
        &mut self,
        path: &mut [LeanStep<'a>; LEAN_PATH],
        arena: &mut Arena<'a>,
        id: NodeId,
        mut branch: LeanBranch<'a>,
        index: usize,
        level: usize,
        crypto: &C,
    ) -> Result<Lean, StateError> {
        let mut len = 0;
        // Every branch on the path copies its frame here: none copies its own before the
        // branches below it are done with theirs.
        let frame = self.frames_top;
        // Down, from `id` to the first node that is not a lean branch the write goes through:
        // what the last branch's slot holds once its child's subtree is written. `node` is a
        // lean branch at `depth` at the top of each turn.
        let (mut node, mut depth) = (id, level);
        let mut slot = loop {
            let LeanBranch {
                encoding,
                summary,
                mask,
                header,
            } = branch;
            // As `open_frame` checks: a header, 16 slots laid out by the mask and the empty value.
            let lean = if encoding.len() != header + 17 + 32 * mask.count_ones() as usize
                || encoding.last() != Some(&0x80)
                || !matches!(header, 2 | 3)
            {
                Lean::Unhandled
            } else if let Some(nibble) = self.key_nibble(index, depth)? {
                lean_count!(BRANCHES);
                *path.get_mut(len).ok_or_else(invariant)? = LeanStep {
                    encoding,
                    id: node as usize,
                    mask: usize::from(mask),
                    header,
                    nibble: usize::from(nibble),
                };
                len += 1;
                if mask & (1u16 << nibble) == 0 {
                    // An empty slot (`_resolve` of `0x80` is no node): the write builds its
                    // subtree.
                    break self.general_child(
                        arena,
                        Post::Empty,
                        index,
                        index + 1,
                        depth + 1,
                        crypto,
                    )?;
                }
                // `_resolve(node.children[nibble], depth + 1)`, the child the write goes into.
                let (child, _) = arena
                    .reach_lean_slot(node, encoding, summary, nibble, depth + 1)
                    .map_err(|_| StateError::MalformedNode)?;
                let Child::Node(child) = child else {
                    break self.general_child(
                        arena,
                        Post::of(child, node),
                        index,
                        index + 1,
                        depth + 1,
                        crypto,
                    )?;
                };
                (node, depth) = (child, depth + 1);
                if depth > MAX_DEPTH {
                    return Err(invariant());
                }
                match arena.lean_branch(node).filter(|_| arena.entries_kept()) {
                    Some(next) => {
                        branch = next;
                        continue;
                    }
                    None => self.eval_other(arena, node, index, index + 1, depth, crypto)?,
                }
            } else {
                // A key that ends here writes the branch's value.
                lean_count!(BRANCHES_LEFT);
                Lean::Unhandled
            };
            // `node` is not a branch the write goes through: its result is its parent's slot's.
            if len == 0 {
                return Ok(lean);
            }
            break match lean {
                Lean::Ref => Slot::Ref,
                Lean::Empty => Slot::Empty,
                Lean::Unhandled => {
                    self.general_child(arena, Post::Clean(node), index, index + 1, depth, crypto)?
                }
            };
        };
        // Up: each branch's slot takes its child's result, and the branch's own result is its
        // parent's slot's.
        loop {
            len = len.checked_sub(1).ok_or_else(invariant)?;
            let step = *path.get(len).ok_or_else(invariant)?;
            let (id, mask, nibble) = (step.id as NodeId, step.mask as u16, step.nibble as u8);
            let mut from = 0;
            let mut changed = 0u32;
            let lean = if self.take_slot::<true>(
                slot,
                step.encoding,
                step.header,
                mask,
                nibble,
                frame,
                &mut from,
                &mut changed,
            )? {
                self.close_lean::<true, C>(
                    arena,
                    id,
                    step.encoding,
                    step.header,
                    mask,
                    frame,
                    from,
                    changed,
                    crypto,
                )?
            } else {
                Lean::Unhandled
            };
            if len == 0 {
                return Ok(lean);
            }
            // The branch's level: its parent's, the step now on top, plus one.
            let depth = level + len;
            slot = match lean {
                Lean::Ref => Slot::Ref,
                Lean::Empty => Slot::Empty,
                Lean::Unhandled => {
                    self.general_child(arena, Post::Clean(id), index, index + 1, depth, crypto)?
                }
            };
        }
    }

    /// A lean branch given up to its caller: its frame and its filled slots' hashes dropped.
    #[cold]
    #[inline(never)]
    fn leave_lean(&mut self, frame: usize, changed: u32) {
        self.frames_top = frame;
        let filled = (changed as u16).count_ones() as usize;
        self.filled
            .truncate(self.filled.len().saturating_sub(filled));
        lean_count!(BRANCHES_LEFT);
    }

    /// The hash of a lean branch whose layout the writes changed, written slot by slot as
    /// [`Mutation::written_branch`] writes it: each slot of `kept` `0xa0` and its hash (a
    /// `filled` one from [`Mutation::filled`] from `filled_mark` on, in nibble order; any other
    /// as it lies in the branch's witness `encoding`, laid out by `mask` after its `header`, or
    /// in its frame at `frame` when one was copied), every other slot `0x80`, then the empty
    /// value and the list header.
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn rewrite_branch<C: Crypto>(
        &mut self,
        encoding: &[u8],
        header: usize,
        mask: u16,
        kept: u16,
        filled: u16,
        frame: Option<usize>,
        filled_mark: usize,
        crypto: &C,
    ) -> Result<B256, StateError> {
        let source = match frame {
            Some(frame) => self
                .frames
                .get(frame..frame + encoding.len())
                .ok_or_else(invariant)?,
            None => encoding,
        };
        let payload_start = self.start + LIST_HEADER_MAX;
        let out = self
            .buffer
            .get_mut(..payload_start + PAYLOAD_MAX)
            .ok_or_else(invariant)?;
        let mut hashes = self.filled.get(filled_mark..).ok_or_else(invariant)?.iter();
        let (mut at, mut old) = (payload_start, header);
        for nibble in 0..16u16 {
            let bit = 1u16 << nibble;
            if filled & bit != 0 {
                let hash = hashes.next().ok_or_else(invariant)?;
                *out.get_mut(at).ok_or_else(invariant)? = 0x80 + 32;
                out.get_mut(at + 1..at + 33)
                    .ok_or_else(invariant)?
                    .copy_from_slice(&hash.0);
                at += 33;
            } else if kept & bit != 0 {
                out.get_mut(at..at + 33)
                    .ok_or_else(invariant)?
                    .copy_from_slice(source.get(old..old + 33).ok_or_else(invariant)?);
                at += 33;
            } else {
                *out.get_mut(at).ok_or_else(invariant)? = 0x80;
                at += 1;
            }
            old += if mask & bit != 0 { 33 } else { 1 };
        }
        *out.get_mut(at).ok_or_else(invariant)? = 0x80;
        at += 1;
        // Two children at least: 81 bytes or more, a long list header.
        let payload = at - payload_start;
        let list: &[u8] = match payload {
            56..256 => &[0xf8, payload as u8],
            256..65536 => &[0xf9, (payload >> 8) as u8, payload as u8],
            _ => return Err(invariant()),
        };
        let begin = payload_start - list.len();
        out.get_mut(begin..payload_start)
            .ok_or_else(invariant)?
            .copy_from_slice(list);
        Ok(crypto.keccak256(out.get(begin..at).ok_or_else(invariant)?))
    }

    /// [`Mutation::eval`] of a node that is not a branch it splices: a leaf, through
    /// [`Mutation::walk_leaf`], when its result fits a 33-byte slot or is no node; anything else
    /// is the caller's to walk.
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn eval_other<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        id: NodeId,
        start: usize,
        end: usize,
        level: usize,
        crypto: &C,
    ) -> Result<Lean, StateError> {
        let depth = level;
        let Some(NodeKind::Leaf { path, value }) = arena.node(id).map(|node| node.kind) else {
            return Ok(Lean::Unhandled);
        };
        let out = self.walk_leaf(arena, id, path, value, start, end, level, crypto, depth)?;
        Ok(match self.fitted(arena, out, crypto, depth)? {
            Slot::Ref => Lean::Ref,
            Slot::Empty => Lean::Empty,
            Slot::Unfit => Lean::Unhandled,
        })
    }

    /// [`Mutation::walk`] of a child the lean pass does not take, delivering nowhere, and what
    /// its result gives the parent's slot.
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn general_child<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        child: Post,
        start: usize,
        end: usize,
        level: usize,
        crypto: &C,
    ) -> Result<Slot, StateError> {
        // The general walk's depth: one a lean step, as the level.
        let depth = level;
        lean_count!(CHILDREN_LEFT);
        self.deliver = 0;
        let out = self.walk(arena, child, start, end, level, crypto, depth)?;
        self.fitted(arena, out, crypto, depth)
    }

    /// What a subtree's result gives its parent's slot, as [`Mutation::splice`] takes it: a
    /// finished branch's reference, or a leaf's or an extension's once finished, when it is 33
    /// bytes; no node; or anything else (an inline node, a clean child).
    fn fitted<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        out: Out<'a>,
        crypto: &C,
        depth: usize,
    ) -> Result<Slot, StateError> {
        let reference = match out {
            Out::Done(reference) => reference,
            Out::Leaf { .. } | Out::Extension { .. } => self.finish(arena, out, crypto, depth)?,
            Out::Empty => return Ok(Slot::Empty),
            Out::Clean(_) | Out::Delivered => return Ok(Slot::Unfit),
        };
        Ok(match reference.as_hash() {
            Some(hash) => {
                self.lean_hash = hash;
                Slot::Ref
            }
            None => Slot::Unfit,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_leaf<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        id: NodeId,
        path: Nibbles<'a>,
        value: &'a [u8],
        start: usize,
        end: usize,
        level: usize,
        crypto: &C,
        depth: usize,
    ) -> Result<Out<'a>, StateError> {
        let path_view = nibbles_view(path);
        let targets = |key: &Key| {
            shared(&path_view, key, level) == path.len() && level + path.len() == key.nibbles
        };
        let witness = Path::witness(id, path.len());
        if end - start == 1 {
            let (write, key) = self.written(start)?;
            if targets(&key) {
                if write.value.is_empty() {
                    self.changes = self.changes.wrapping_add(1);
                    return Ok(Out::Empty);
                }
                return Ok(Out::Leaf {
                    path: witness,
                    value: self.rewritten(write, value)?,
                });
            }
            if write.value.is_empty() {
                return Ok(Out::Leaf {
                    path: witness,
                    value: Value::Witness(value),
                });
            }
        }
        // The leaf and the inserts, in key order.
        let mark = self.items.len();
        let mut leaf = Some(Item::Leaf {
            node: id,
            base: level as u32,
            value: Value::Witness(value),
        });
        for index in start..end {
            let (write, key) = self.written(index)?;
            if targets(&key) {
                leaf = if write.value.is_empty() {
                    self.changes = self.changes.wrapping_add(1);
                    None
                } else {
                    Some(Item::Leaf {
                        node: id,
                        base: level as u32,
                        value: self.rewritten(write, value)?,
                    })
                };
                continue;
            }
            if write.value.is_empty() {
                continue;
            }
            self.changes = self.changes.wrapping_add(1);
            let item = Item::Written(write);
            if let Some(pending) = leaf
                && self.item_order(arena, &pending, &item, level)? == core::cmp::Ordering::Less
            {
                self.items.push(pending);
                leaf = None;
            }
            self.items.push(item);
        }
        if let Some(pending) = leaf {
            self.items.push(pending);
        }
        let out = self.build(arena, mark, self.items.len(), level, crypto, depth);
        self.items.truncate(mark);
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_extension<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        id: NodeId,
        path: Nibbles<'a>,
        child: Child,
        start: usize,
        end: usize,
        level: usize,
        crypto: &C,
        depth: usize,
    ) -> Result<Out<'a>, StateError> {
        let path_view = nibbles_view(path);
        let changes = self.changes;
        // The writes that run through the whole path are one run of the sorted writes.
        let mut matching = (end, end);
        for index in start..end {
            let (_, key) = self.written(index)?;
            if shared(&path_view, &key, level) == path.len() {
                if matching.0 == end {
                    matching.0 = index;
                }
                matching.1 = index + 1;
            }
        }
        let content = if matching.0 < matching.1 {
            // `_resolve_extension_child(node, level + len(segment))`, the child the run is
            // written into.
            let child = match arena.reach_extension_child(id, level + path.len()) {
                Ok(child) => Post::of(child, id),
                Err(_) => return Err(StateError::MalformedNode),
            };
            self.walk(
                arena,
                child,
                matching.0,
                matching.1,
                level + path.len(),
                crypto,
                depth + 1,
            )?
        } else {
            Out::Clean(Post::of(child, id))
        };
        let witness = Path::witness(id, path.len());
        let diverging_insert = (start..end)
            .filter(|index| *index < matching.0 || *index >= matching.1)
            .any(|index| {
                self.staged
                    .get(index)
                    .is_some_and(|write| !write.value.is_empty())
            });
        if !diverging_insert {
            let out = self.merge(arena, &witness, content)?;
            return Ok(match out {
                Out::Extension {
                    path,
                    child: Below::Done(reference),
                } if self.changes == changes => Out::Extension {
                    path,
                    child: Below::Same(reference),
                },
                out => out,
            });
        }
        self.changes = self.changes.wrapping_add(1);
        let mark = self.items.len();
        let mut subtree = (!matches!(content, Out::Empty)).then_some(Item::Subtree {
            node: id,
            base: level as u32,
            content,
        });
        for index in start..end {
            if index >= matching.0 && index < matching.1 {
                continue;
            }
            let (write, _) = self.written(index)?;
            if write.value.is_empty() {
                continue;
            }
            let item = Item::Written(write);
            if let Some(pending) = subtree
                && self.item_order(arena, &pending, &item, level)? == core::cmp::Ordering::Less
            {
                self.items.push(pending);
                subtree = None;
            }
            self.items.push(item);
        }
        if let Some(pending) = subtree {
            self.items.push(pending);
        }
        let out = self.build(arena, mark, self.items.len(), level, crypto, depth);
        self.items.truncate(mark);
        out
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn walk_branch<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        id: NodeId,
        children: u32,
        value: &'a [u8],
        start: usize,
        end: usize,
        level: usize,
        crypto: &C,
        depth: usize,
        dest: usize,
        shape: Option<(&'a [u8], u16)>,
    ) -> Result<Out<'a>, StateError> {
        // The touched slots' results, in nibble order, on a stack shared by every level; a
        // child delivered into its slot has none.
        let outs_mark = self.outs.len();
        let changes = self.changes;
        let mut touched = 0u16;
        let mut new_value = Value::Witness(value);
        // The witness encoding being spliced, live while every touched child fits its slot.
        // A frame that is no longer live stays reserved until the branch is written, its
        // spliced slots holding their children's references.
        let mut frame = match shape {
            Some((encoding, mask)) => self.open_frame(arena, encoding, mask, dest),
            None => None,
        };
        let mut index = start;
        while index < end {
            let Some(nibble) = self.key_nibble(index, level)? else {
                let write = *self.staged.get(index).ok_or_else(invariant)?;
                new_value = self.rewritten(write, value)?;
                if let Some(open) = frame.as_mut() {
                    open.live = false;
                }
                index += 1;
                continue;
            };
            let mut run_end = index + 1;
            while run_end < end && self.key_nibble(run_end, level)? == Some(nibble) {
                run_end += 1;
            }
            // `_resolve(node.children[nibble], level + 1)`, the child the run is written into.
            let child = match arena.reach_child(children, nibble, level + 1) {
                Ok(child) => Post::of(child, id),
                Err(_) => return Err(StateError::MalformedNode),
            };
            // The child's slot in the live frame, found before the child is walked: a branch
            // spliced in turn writes its reference there itself.
            let mut slot = 0;
            if let Some(open) = frame.as_mut()
                && open.live
            {
                match self.slot_of(open, nibble)? {
                    Some(at) => slot = at,
                    None => open.live = false,
                }
            }
            self.deliver = slot;
            let out = self.walk(arena, child, index, run_end, level + 1, crypto, depth + 1)?;
            touched |= 1 << nibble;
            index = run_end;
            if let Out::Delivered = out {
                let open = frame
                    .as_mut()
                    .filter(|open| open.live && slot != 0)
                    .ok_or_else(invariant)?;
                open.nibble = nibble + 1;
                continue;
            }
            // The result is kept as it is for the general way: a collapse onto a leaf or an
            // extension lengthens its path, which a finished reference no longer has.
            if slot != 0
                && let Some(open) = frame.as_mut()
                && !self.splice(arena, open, nibble, slot, out, crypto, depth)?
            {
                open.live = false;
            }
            self.outs.push((nibble, out));
        }
        let unchanged = self.changes == changes;
        if let Some(open) = frame
            && open.live
        {
            self.outs.truncate(outs_mark);
            self.frames_top = open.start;
            let encoded = self
                .frames
                .get(open.start..open.start + open.len)
                .ok_or_else(invariant)?;
            // A frame whose bytes are the witness encoding takes the entry's hash, as equal
            // bytes have an equal keccak.
            let hash = match unchanged.then(|| source_of(arena, id)).flatten() {
                Some((bytes, hash)) if bytes == encoded => *hash,
                _ => frame_hash(arena, id, encoded, crypto),
            };
            if open.dest != 0 {
                self.frames
                    .get_mut(open.dest + 1..open.dest + 33)
                    .ok_or_else(invariant)?
                    .copy_from_slice(&hash.0);
                return Ok(Out::Delivered);
            }
            return Ok(Out::Done(ChildRef::hash(hash)));
        }
        let result = self.finish_branch(
            arena, id, children, touched, outs_mark, new_value, unchanged, frame, level, crypto,
            depth,
        );
        self.outs.truncate(outs_mark);
        if let Some(open) = frame {
            self.frames_top = open.start;
        }
        result
    }

    /// A splice frame for a decoded branch, its witness `encoding` (whose children `mask`
    /// decode set) copied on top of the frame stack, or `None` for a branch the general way
    /// writes ([`Mutation::finish_branch`]).
    ///
    /// The splice rests on one invariant: the copied encoding is, byte for byte, what the writer
    /// writes for the branch as decoded, so writing a touched child's 33-byte reference over its
    /// slot gives the writer's encoding of the dirty branch. Decode guarantees it for a branch it
    /// marked `shaped` (`Arena::check_branch`): every slot it read is `0x80`, which
    /// the writer writes for an empty child, or `0xa0` and a hash naming an absent entry or an
    /// entry of 32 bytes or more, which the writer writes as that same hash; its 17th item is a
    /// byte string (a list fails the decode), so with no value the string `0x80`; and its list
    /// header is the minimal one (`list_payload`, strict RLP). The caller passes only a shaped
    /// branch with no value, whose slots the mask lays out ([`Frame::slot`]); the length is
    /// checked again here to be exactly a header, those 16 slots and `0x80`. A touched
    /// child's result then fits only when it is a 33-byte reference into a slot the witness
    /// filled ([`Mutation::splice`]); an emptied or inline child, an insert into an empty slot or
    /// a new value leaves the branch to the general way. The bytes are
    /// [`Mutation::patched_branch`]'s, without its occupancy pass.
    #[inline(always)]
    fn open_frame(
        &mut self,
        arena: &mut Arena<'a>,
        encoding: &[u8],
        mask: u16,
        dest: usize,
    ) -> Option<Frame> {
        if !arena.entries_kept() {
            return None;
        }
        // Two children at least make the payload 81 bytes or more: a long list header.
        let header = match encoding.first()? {
            0xf8 => 2,
            0xf9 => 3,
            _ => return None,
        };
        if encoding.len() != header + 17 + 32 * mask.count_ones() as usize
            || encoding.last() != Some(&0x80)
        {
            return None;
        }
        let start = self.frames_top;
        self.frames
            .get_mut(start..start.checked_add(encoding.len())?)?
            .copy_from_slice(encoding);
        self.frames_top = start + FRAME_MAX.min(encoding.len().next_multiple_of(8));
        Some(Frame {
            start,
            len: encoding.len(),
            dest,
            mask,
            nibble: 0,
            header: header as u8,
            live: true,
        })
    }

    /// Where touched child `nibble` goes in live `frame`: the byte of [`Mutation::frames`]
    /// holding its slot's `0xa0`, or `None` when it cannot go there. In a shaped branch a set
    /// bit of the mask is exactly a slot of `0xa0` and 32 bytes (`Arena::check_branch` sets it
    /// for each such slot, and every `0xa0` slot of a shaped branch is one).
    #[inline(always)]
    fn slot_of(&self, frame: &Frame, nibble: u8) -> Result<Option<usize>, StateError> {
        // An insert into a slot the witness left empty changes the branch's length.
        if nibble < frame.nibble || frame.mask & (1 << nibble) == 0 {
            return Ok(None);
        }
        let at = frame.slot(nibble);
        if at + 33 > frame.len || self.frames.get(frame.start + at) != Some(&0xa0) {
            return Err(invariant());
        }
        Ok(Some(frame.start + at))
    }

    /// Writes a touched child's result into its `slot` of `frame` ([`Mutation::slot_of`]),
    /// finishing a leaf or an extension first; false when it does not fit, and the branch goes
    /// the general way.
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn splice<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        frame: &mut Frame,
        nibble: u8,
        slot: usize,
        out: Out<'a>,
        crypto: &C,
        depth: usize,
    ) -> Result<bool, StateError> {
        let reference = match out {
            Out::Done(reference) => reference,
            Out::Leaf { .. } | Out::Extension { .. } => {
                self.finish(arena, out, crypto, depth + 1)?
            }
            Out::Empty | Out::Clean(_) | Out::Delivered => return Ok(false),
        };
        if reference.as_slice().len() != 33 {
            return Ok(false);
        }
        self.frames
            .get_mut(slot..slot + 33)
            .ok_or_else(invariant)?
            .copy_from_slice(reference.as_slice());
        frame.nibble = nibble + 1;
        Ok(true)
    }

    /// The reference spliced into slot `nibble` of `frame`, a slot below `frame.nibble`: read
    /// back from the frame's bytes.
    fn spliced_reference(&self, frame: &Frame, nibble: u8) -> Result<ChildRef, StateError> {
        if nibble >= frame.nibble || frame.mask & (1 << nibble) == 0 {
            return Err(invariant());
        }
        let at = frame.start + frame.slot(nibble);
        if self.frames.get(at) != Some(&0xa0) {
            return Err(invariant());
        }
        let hash = self
            .frames
            .get(at + 1..at + 33)
            .and_then(B256::from_slice)
            .ok_or_else(invariant)?;
        Ok(ChildRef::hash(hash))
    }

    /// A walked branch's result from its touched slots' results (`self.outs` from `outs_mark`)
    /// and its untouched slots: a collapse, or its encoding in the node buffer, its witness
    /// encoding patched or written slot by slot.
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn finish_branch<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        id: NodeId,
        children: u32,
        touched: u16,
        outs_mark: usize,
        new_value: Value<'a>,
        unchanged: bool,
        fallen: Option<Frame>,
        level: usize,
        crypto: &C,
        depth: usize,
    ) -> Result<Out<'a>, StateError> {
        let touched_outs = self.outs.get(outs_mark..).ok_or_else(invariant)?;
        let mut emptied = 0u16;
        for (nibble, out) in touched_outs {
            if matches!(out, Out::Empty) {
                emptied |= 1 << nibble;
            }
        }
        let occupied = arena.occupied_mask(children).ok_or_else(invariant)?;
        let present = (occupied & !touched) | (touched & !emptied);
        let kids = present.count_ones();
        // The highest present nibble: the only one when `kids` is 1.
        let last = 15u32.saturating_sub(present.leading_zeros()) as u8;
        if kids == 0 {
            if new_value.is_empty() {
                return Ok(Out::Empty);
            }
            return Ok(Out::Leaf {
                path: Path::EMPTY,
                value: new_value,
            });
        }
        if kids == 1 && new_value.is_empty() {
            let out = match touched_outs.iter().find(|(nibble, _)| *nibble == last) {
                Some((_, out)) => *out,
                // A touched child without an out was a branch delivered into the frame.
                None if touched & (1 << last) != 0 => {
                    let frame = fallen.ok_or_else(invariant)?;
                    Out::Done(self.spliced_reference(&frame, last)?)
                }
                // `_collapse_branch` resolves the last child at the level below.
                None => match arena.reach_child(children, last, level + 1) {
                    Ok(child) => Out::Clean(Post::of(child, id)),
                    Err(_) => return Err(StateError::MalformedNode),
                },
            };
            return self.collapse_onto(arena, last, out);
        }
        // First the touched slots' references, before the buffer holds this branch: each is
        // its out finished, in nibble order, the order of the outs. A slot spliced into the
        // frame that is no longer live already holds its out finished, which is read back.
        // A touched slot without an out was delivered into that frame.
        let refs_mark = self.refs.len();
        let mut at = outs_mark;
        for nibble in 0..16u8 {
            if touched & (1 << nibble) == 0 {
                continue;
            }
            let out = match self.outs.get(at) {
                Some(&(touched_at, out)) if touched_at == nibble => {
                    at += 1;
                    Some(out)
                }
                _ => None,
            };
            let reference = match (fallen, out) {
                (Some(frame), _) if nibble < frame.nibble => {
                    self.spliced_reference(&frame, nibble)?
                }
                (_, Some(out)) => self.finish(arena, out, crypto, depth + 1)?,
                (_, None) => return Err(invariant()),
            };
            self.refs.push(reference);
        }
        if at != self.outs.len() {
            return Err(invariant());
        }
        let patched = if present == occupied && new_value.is_empty() {
            self.patched_branch(arena, id, children, occupied, touched, refs_mark)
        } else {
            None
        };
        let (begin, end) = match patched {
            Some(range) => range,
            None => self.written_branch(
                arena, id, children, touched, refs_mark, new_value, crypto, depth,
            )?,
        };
        self.refs.truncate(refs_mark);
        let encoded = self.buffer.get(begin..end).ok_or_else(invariant)?;
        Ok(Out::Done(match ChildRef::inline(encoded) {
            Some(inline) => inline,
            None => match unchanged.then(|| source_of(arena, id)).flatten() {
                Some((bytes, hash)) if bytes == encoded => ChildRef::hash(*hash),
                _ => ChildRef::hash(crypto.keccak256(encoded)),
            },
        }))
    }

    /// The branch's encoding as its witness encoding with the touched slots' references written
    /// over it, where that is what [`Mutation::written_branch`] gives: each slot keeps its kind
    /// and every touched one gets a 33-byte reference, the value stays empty, and the witness
    /// wrote every untouched slot as that writer does, an empty slot as `0x80` and any other as
    /// the hash of an entry of 32 bytes or more. One copy and a write a touched slot then take
    /// the place of writing 17 items. The encoding's range in the buffer, or `None` for a branch
    /// the writer must write.
    #[inline(never)]
    fn patched_branch(
        &mut self,
        arena: &mut Arena<'a>,
        id: NodeId,
        children: u32,
        occupied: u16,
        touched: u16,
        refs_mark: usize,
    ) -> Option<(usize, usize)> {
        let refs = self.refs.get(refs_mark..)?;
        if touched & !occupied != 0
            || refs.len() != touched.count_ones() as usize
            || refs
                .iter()
                .any(|reference| reference.as_slice().len() != 33)
        {
            return None;
        }
        let node = arena.node(id)?;
        let encoding = node.encoding;
        // 33 bytes an occupied slot, 1 an empty one and 1 the empty value; two children at
        // least, so the header is two or three bytes.
        let payload = 17 + 32 * occupied.count_ones() as usize;
        let header: &[u8] = match payload {
            56..256 => &[0xf8, payload as u8],
            256..65536 => &[0xf9, (payload >> 8) as u8, payload as u8],
            _ => return None,
        };
        let (witness_header, items) = encoding.split_at_checked(header.len())?;
        if witness_header != header || items.len() != payload || items.last() != Some(&0x80) {
            return None;
        }
        // A node in a slot of 33 bytes was decoded from the entry that hash names, which keeps
        // its index while the index holds fewer entries than mark a node inline, so the writer
        // copies its hash when the entry is 32 bytes or more.
        if !arena.entries_kept() {
            return None;
        }
        // A branch decode read in the witness shape (`shaped`) has these very bytes as its
        // encoding, every slot as the walk would find it: the walk is only for the others.
        let shaped = matches!(node.kind, NodeKind::Branch { shaped: true, .. });
        if !shaped {
            slots_in_witness_shape(arena, children, items, touched)?;
        }
        let payload_start = self.start + LIST_HEADER_MAX;
        let begin = payload_start - header.len();
        let out = self.buffer.get_mut(begin..begin + encoding.len())?;
        out.copy_from_slice(encoding);
        let mut remaining = touched;
        for reference in refs {
            let nibble = remaining.trailing_zeros();
            remaining &= remaining.wrapping_sub(1);
            let before = occupied & 1u16.checked_shl(nibble)?.wrapping_sub(1);
            let slot = header.len() + nibble as usize + 32 * before.count_ones() as usize;
            out.get_mut(slot..slot + 33)?
                .copy_from_slice(reference.as_slice());
        }
        Some((begin, begin + encoding.len()))
    }

    /// The branch written slot by slot into the node buffer, each slot copied from where it
    /// lies: its encoding's range in the buffer. A clean child with no hash to copy (under 32
    /// bytes, or inline) is encoded in this same buffer: its reference joins the computed ones
    /// in nibble order, and the branch is written again.
    #[allow(clippy::too_many_arguments)]
    fn written_branch<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        id: NodeId,
        children: u32,
        touched: u16,
        refs_mark: usize,
        new_value: Value<'a>,
        crypto: &C,
        depth: usize,
    ) -> Result<(usize, usize), StateError> {
        let mut written = [0u8; WRITTEN_MAX];
        let value = self.value(new_value, &mut written)?;
        let payload_start = self.start + LIST_HEADER_MAX;
        let mut computed = touched;
        // The base's slots and encoding, read once: a placeholder's hash lies in the encoding.
        let mut slots = [Child::Empty; 16];
        for (slot, child) in slots
            .iter_mut()
            .zip(arena.children(children).ok_or_else(invariant)?)
        {
            *slot = child;
        }
        let base = arena.encoding(id).ok_or_else(invariant)?;
        let end = loop {
            let mut out = NodeWriter {
                bytes: self
                    .buffer
                    .get_mut(..payload_start + PAYLOAD_MAX)
                    .ok_or_else(invariant)?,
                at: payload_start,
            };
            let mut next_ref = refs_mark;
            let unhashed = 'slots: {
                for (nibble, &slot) in (0..16u8).zip(slots.iter()) {
                    if computed & (1 << nibble) != 0 {
                        let reference = self.refs.get(next_ref).ok_or_else(invariant)?;
                        next_ref += 1;
                        out.reference(reference).ok_or_else(invariant)?;
                        continue;
                    }
                    match slot {
                        Child::Empty => out.byte(0x80),
                        Child::Placeholder(offset) => {
                            let start = usize::from(offset);
                            let hash = base.get(start..start + 32).ok_or_else(invariant)?;
                            out.byte(0x80 + 32).and_then(|()| out.slice(hash))
                        }
                        Child::Node(child) => {
                            let encoding = arena.encoding(child).ok_or_else(invariant)?;
                            let hash = match arena.entry_hash_ref(child) {
                                Some(hash) if encoding.len() >= 32 => hash,
                                _ => break 'slots Some((nibble, child)),
                            };
                            out.byte(0x80 + 32).and_then(|()| out.slice(&hash.0))
                        }
                    }
                    .ok_or_else(invariant)?;
                }
                out.string(value).ok_or_else(invariant)?;
                None
            };
            let Some((nibble, child)) = unhashed else {
                break out.at;
            };
            let reference = self.reference(arena, Post::Clean(child), crypto, depth + 1)?;
            let below = computed & ((1u16 << nibble) - 1);
            self.refs
                .insert(refs_mark + below.count_ones() as usize, reference);
            computed |= 1 << nibble;
        };
        let payload = end - payload_start;
        let header: &[u8] = match payload {
            0..56 => &[0xc0 + payload as u8],
            56..256 => &[0xf8, payload as u8],
            256..65536 => &[0xf9, (payload >> 8) as u8, payload as u8],
            _ => return Err(invariant()),
        };
        let begin = payload_start - header.len();
        self.buffer
            .get_mut(begin..payload_start)
            .ok_or_else(invariant)?
            .copy_from_slice(header);
        Ok((begin, end))
    }

    /// `_collapse_branch` onto the only child left, at `nibble`.
    fn collapse_onto(
        &mut self,
        arena: &mut Arena<'a>,
        nibble: u8,
        out: Out<'a>,
    ) -> Result<Out<'a>, StateError> {
        match out {
            Out::Empty | Out::Delivered => Err(invariant()),
            Out::Leaf { path, value } => Ok(Out::Leaf {
                path: self.prepend(nibble, &path)?,
                value,
            }),
            Out::Extension { path, child } => Ok(Out::Extension {
                path: self.prepend(nibble, &path)?,
                child,
            }),
            Out::Done(reference) => Ok(Out::Extension {
                path: self.prepend(nibble, &Path::EMPTY)?,
                child: Below::Done(reference),
            }),
            Out::Clean(post) => {
                let id = match post {
                    Post::Hashed { .. } => return Err(StateError::Placeholder),
                    Post::Clean(id) => id,
                    Post::Empty | Post::Dirty(_) => return Err(invariant()),
                };
                match arena.node(id).ok_or_else(invariant)?.kind {
                    NodeKind::Leaf { path, value } => Ok(Out::Leaf {
                        path: self.prepend(nibble, &Path::witness(id, path.len()))?,
                        value: Value::Witness(value),
                    }),
                    NodeKind::Extension { path, child } => Ok(Out::Extension {
                        path: self.prepend(nibble, &Path::witness(id, path.len()))?,
                        child: Below::Post(Post::of(child, id)),
                    }),
                    NodeKind::Branch { .. } => Ok(Out::Extension {
                        path: self.prepend(nibble, &Path::EMPTY)?,
                        child: Below::Post(post),
                    }),
                }
            }
        }
    }

    /// `prefix` in front of what a subtree became: an extension's path over its child.
    fn merge(
        &mut self,
        arena: &mut Arena<'a>,
        prefix: &Path,
        out: Out<'a>,
    ) -> Result<Out<'a>, StateError> {
        if prefix.len() == 0 {
            return Ok(out);
        }
        Ok(match out {
            Out::Empty => Out::Empty,
            Out::Delivered => return Err(invariant()),
            Out::Clean(post) => Out::Extension {
                path: *prefix,
                child: Below::Post(post),
            },
            Out::Done(reference) => Out::Extension {
                path: *prefix,
                child: Below::Done(reference),
            },
            Out::Leaf { path, value } => Out::Leaf {
                path: self.join(arena, prefix, &path)?,
                value,
            },
            Out::Extension { path, child } => Out::Extension {
                path: self.join(arena, prefix, &path)?,
                child,
            },
        })
    }

    /// The reference a parent embeds for `out`, encoding it if it is a leaf or an extension.
    fn finish<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        out: Out<'a>,
        crypto: &C,
        depth: usize,
    ) -> Result<ChildRef, StateError> {
        match out {
            Out::Empty => Ok(ChildRef::empty()),
            Out::Delivered => Err(invariant()),
            Out::Done(reference) => Ok(reference),
            Out::Clean(post) => match post {
                Post::Empty => Ok(ChildRef::empty()),
                Post::Hashed { parent, offset } => arena
                    .hash_at(parent, offset)
                    .map(ChildRef::hash)
                    .ok_or_else(invariant),
                Post::Clean(id) => {
                    let encoding = arena.encoding(id).ok_or_else(invariant)?;
                    match (encoding.len() >= 32, arena.entry_hash(id)) {
                        (true, Some(hash)) => Ok(ChildRef::hash(hash)),
                        _ => self.reference(arena, post, crypto, depth + 1),
                    }
                }
                Post::Dirty(_) => Err(invariant()),
            },
            Out::Leaf { path, value } => {
                // A leaf kept in place with its own value may re-encode to its witness bytes.
                let kept = matches!(value, Value::Witness(_));
                let source = || {
                    kept.then(|| whole_witness_path(arena, &path))
                        .flatten()
                        .and_then(|id| source_of(arena, id))
                };
                let mut written = [0u8; WRITTEN_MAX];
                let value = self.value(value, &mut written)?;
                let shape = Shape::Leaf {
                    path: view(&self.heads, &self.keys, arena, &path).ok_or_else(invariant)?,
                    value,
                };
                encode_from(&mut self.buffer, self.start, &shape, crypto, source)
                    .ok_or_else(invariant)
            }
            Out::Extension { path, child } => {
                let (child, kept) = match child {
                    Below::Done(reference) => (reference, false),
                    Below::Same(reference) => (reference, true),
                    Below::Post(post) => (
                        self.finish(arena, Out::Clean(post), crypto, depth + 1)?,
                        true,
                    ),
                };
                let source = || {
                    kept.then(|| whole_witness_path(arena, &path))
                        .flatten()
                        .and_then(|id| source_of(arena, id))
                };
                let shape = Shape::Extension {
                    path: view(&self.heads, &self.keys, arena, &path).ok_or_else(invariant)?,
                    child,
                };
                encode_from(&mut self.buffer, self.start, &shape, crypto, source)
                    .ok_or_else(invariant)
            }
        }
    }

    /// The subtree of items `start..end` (sorted, sharing their first `level` nibbles).
    fn build<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        start: usize,
        end: usize,
        level: usize,
        crypto: &C,
        depth: usize,
    ) -> Result<Out<'a>, StateError> {
        if depth > MAX_DEPTH {
            return Err(invariant());
        }
        match end.saturating_sub(start) {
            0 => return Ok(Out::Empty),
            1 => {
                let item = *self.items.get(start).ok_or_else(invariant)?;
                return self.single(arena, &item, level);
            }
            _ => {}
        }
        let first = *self.items.get(start).ok_or_else(invariant)?;
        let last = *self.items.get(end - 1).ok_or_else(invariant)?;
        let mut common = 0;
        loop {
            let a = self.item_nibble(arena, &first, level + common)?;
            let b = self.item_nibble(arena, &last, level + common)?;
            match (a, b) {
                (Some(a), Some(b)) if a == b => common += 1,
                _ => break,
            }
        }
        let branch = self.build_branch(arena, start, end, level + common, crypto, depth)?;
        if common == 0 {
            return Ok(Out::Done(branch));
        }
        Ok(Out::Extension {
            path: self.item_path(arena, &first, level, level + common)?,
            child: Below::Done(branch),
        })
    }

    fn build_branch<C: Crypto>(
        &mut self,
        arena: &mut Arena<'a>,
        start: usize,
        end: usize,
        level: usize,
        crypto: &C,
        depth: usize,
    ) -> Result<ChildRef, StateError> {
        let mut references = [ChildRef::empty(); 16];
        let mut value = Value::EMPTY;
        let mut index = start;
        while index < end {
            let item = *self.items.get(index).ok_or_else(invariant)?;
            let Some(nibble) = self.item_nibble(arena, &item, level)? else {
                value = match item {
                    Item::Written(write) => write.value,
                    Item::Leaf { value, .. } => value,
                    Item::Subtree { .. } => return Err(invariant()),
                };
                index += 1;
                continue;
            };
            let mut run_end = index + 1;
            while run_end < end {
                let next = *self.items.get(run_end).ok_or_else(invariant)?;
                if self.item_nibble(arena, &next, level)? != Some(nibble) {
                    break;
                }
                run_end += 1;
            }
            let out = self.build(arena, index, run_end, level + 1, crypto, depth + 1)?;
            *references
                .get_mut(usize::from(nibble))
                .ok_or_else(invariant)? = self.finish(arena, out, crypto, depth + 1)?;
            index = run_end;
        }
        let mut written = [0u8; WRITTEN_MAX];
        let value = self.value(value, &mut written)?;
        let shape = Shape::Branch {
            children: references,
            value,
        };
        encode(&mut self.buffer, self.start, &shape, crypto).ok_or_else(invariant)
    }

    /// One item alone below nibble `level`.
    fn single(
        &mut self,
        arena: &mut Arena<'a>,
        item: &Item<'a>,
        level: usize,
    ) -> Result<Out<'a>, StateError> {
        match *item {
            Item::Written(write) => {
                let key = *self.keys.get(write.key).ok_or_else(invariant)?;
                Ok(Out::Leaf {
                    path: Path::key(write.key, &key, level),
                    value: write.value,
                })
            }
            Item::Leaf { node, base, value } => {
                let len = witness_path(arena, node).ok_or_else(invariant)?.len();
                let from = level.checked_sub(base as usize).ok_or_else(invariant)?;
                Ok(Out::Leaf {
                    path: Path::witness(node, len).slice(from, len),
                    value,
                })
            }
            Item::Subtree {
                node,
                base,
                content,
            } => {
                let len = witness_path(arena, node).ok_or_else(invariant)?.len();
                let from = level.checked_sub(base as usize).ok_or_else(invariant)?;
                let rest = Path::witness(node, len).slice(from, len);
                self.merge(arena, &rest, content)
            }
        }
    }

    /// Nibble `at` of an item's key, `None` where its key ends. A subtree's key is known only
    /// through its extension's path, which every other item leaves before its end.
    fn item_nibble(
        &self,
        arena: &mut Arena<'a>,
        item: &Item<'a>,
        at: usize,
    ) -> Result<Option<u8>, StateError> {
        match *item {
            Item::Written(write) => Ok(self.keys.get(write.key).ok_or_else(invariant)?.nibble(at)),
            Item::Leaf { node, base, .. } => {
                let path = witness_path(arena, node).ok_or_else(invariant)?;
                let at = at.checked_sub(base as usize).ok_or_else(invariant)?;
                Ok(path.get(at))
            }
            Item::Subtree { node, base, .. } => {
                let path = witness_path(arena, node).ok_or_else(invariant)?;
                let at = at.checked_sub(base as usize).ok_or_else(invariant)?;
                path.get(at).map(Some).ok_or_else(invariant)
            }
        }
    }

    /// The key order of two items that share their first `level` nibbles: a key that ends first
    /// comes first.
    fn item_order(
        &self,
        arena: &mut Arena<'a>,
        a: &Item<'a>,
        b: &Item<'a>,
        level: usize,
    ) -> Result<core::cmp::Ordering, StateError> {
        let mut at = level;
        loop {
            if at > level + 2 * MAX_DEPTH {
                return Err(invariant());
            }
            match (
                self.item_nibble(arena, a, at)?,
                self.item_nibble(arena, b, at)?,
            ) {
                (None, None) => return Ok(core::cmp::Ordering::Equal),
                (None, Some(_)) => return Ok(core::cmp::Ordering::Less),
                (Some(_), None) => return Ok(core::cmp::Ordering::Greater),
                (Some(x), Some(y)) if x != y => return Ok(x.cmp(&y)),
                _ => at += 1,
            }
        }
    }

    /// Nibbles `from..to` of an item's key as a path.
    fn item_path(
        &self,
        arena: &mut Arena<'a>,
        item: &Item<'a>,
        from: usize,
        to: usize,
    ) -> Result<Path, StateError> {
        match *item {
            Item::Written(write) => {
                let key = *self.keys.get(write.key).ok_or_else(invariant)?;
                Ok(Path::key(write.key, &key, from).slice(0, to - from))
            }
            Item::Leaf { node, base, .. } | Item::Subtree { node, base, .. } => {
                let len = witness_path(arena, node).ok_or_else(invariant)?.len();
                let from = from.checked_sub(base as usize).ok_or_else(invariant)?;
                let to = to.checked_sub(base as usize).ok_or_else(invariant)?;
                Ok(Path::witness(node, len).slice(from, to))
            }
        }
    }
}

/// The walk [`Mutation::patched_branch`] runs on a branch whose decode left `shaped` clear:
/// whether its slots lie in `items`, its witness payload, as the writer writes them. Each slot is
/// read where the one before it ends: an item starting `0x80` is one byte and one starting
/// `0x80 + 32` is 33, so every slot starts where this walk looks for it. A touched slot is
/// written over, so any node may lie in it.
#[inline(never)]
fn slots_in_witness_shape(
    arena: &Arena<'_>,
    children: u32,
    items: &[u8],
    touched: u16,
) -> Option<()> {
    let mut at = 0;
    for (nibble, slot) in arena.children(children)?.enumerate() {
        let first = *items.get(at)?;
        at += match slot {
            Child::Empty if first == 0x80 => 1,
            Child::Placeholder(_) if first == 0x80 + 32 => 33,
            Child::Node(_) if first == 0x80 + 32 && touched & (1 << nibble) != 0 => 33,
            Child::Node(child) if first == 0x80 + 32 && arena.encoding(child)?.len() >= 32 => 33,
            _ => return None,
        };
    }
    Some(())
}

/// A decoded node's witness bytes and entry hash, when it has an entry; the hash by reference,
/// so a caller compares the bytes before copying it.
/// `_resolve` of the reference at `offset` of `parent`'s encoding, a branch slot or an
/// extension's child reached at `depth`: the node it names, checked; a placeholder when the
/// witness lacks it, a malformed node when it breaks the rules.
fn resolve_hashed(
    arena: &mut Arena<'_>,
    parent: NodeId,
    offset: u16,
    depth: usize,
) -> Result<NodeId, StateError> {
    match arena.reach_placeholder(parent, offset, depth) {
        Ok(Child::Node(id)) => Ok(id),
        Ok(_) => Err(StateError::Placeholder),
        Err(_) => Err(StateError::MalformedNode),
    }
}

/// `_resolve_extension_child`: the child of an extension a write reaches at `depth` through the
/// extension's view, which must be a branch. A placeholder resolves through
/// [`resolve_hashed`], which applies the same rule.
fn extension_child(arena: &mut Arena<'_>, child: Post, depth: usize) -> Result<Post, StateError> {
    if let Post::Clean(id) = child {
        let node = arena
            .reach_node(id, depth)
            .map_err(|_| StateError::MalformedNode)?;
        if !matches!(node.kind, NodeKind::Branch { .. }) {
            return Err(StateError::MalformedNode);
        }
    }
    Ok(child)
}

/// The hash of a live frame, branch `id`'s witness encoding with touched slots spliced in: one
/// place for the lean pass and the general walk, so a hash resumed from the node's witness
/// state has the node's entry at hand.
#[inline(always)]
fn frame_hash<C: Crypto>(arena: &Arena<'_>, id: NodeId, encoded: &[u8], crypto: &C) -> B256 {
    arena.index().keccak256_edited(id, encoded, crypto)
}

fn source_of<'b, 'a>(arena: &'b Arena<'a>, id: NodeId) -> Option<(&'a [u8], &'b B256)> {
    let node = arena.node(id)?;
    Some((node.encoding, arena.entry_hash_ref(id)?))
}

/// The decoded node whose whole path `path` is, if it is one: the source of a leaf or an
/// extension the batch kept in place. A leaf's path is only ever a leaf's, and an extension's
/// an extension's, so the kinds match.
fn whole_witness_path(arena: &Arena<'_>, path: &Path) -> Option<NodeId> {
    match path.tail {
        Tail::Witness { node, from: 0, len } if path.head_len == 0 => {
            (witness_path(arena, node)?.len() == len as usize).then_some(node)
        }
        _ => None,
    }
}

/// `staged`'s writes in key order ([`key_order`]) into `order`, each its index under its key's
/// first four bytes ([`key_prefix`]): sorted as integers first, since comparing two keys where
/// they lie takes two lookups and a byte compare, and then in full only where keys share those
/// bytes. `None` for a write whose key is missing.
fn order_by_key(order: &mut Vec<u64>, staged: &[Write<'_>], keys: &Chunks<Key>) -> Option<()> {
    order.clear();
    for (index, write) in staged.iter().enumerate() {
        let key = keys.get(write.key)?;
        order.push((u64::from(key_prefix(key)) << 32) | index as u64);
    }
    order.sort_unstable();
    let key_of = |packed: &u64| {
        staged
            .get(*packed as u32 as usize)
            .and_then(|write| keys.get(write.key))
    };
    let mut found = true;
    for run in order.chunk_by_mut(|a, b| a >> 32 == b >> 32) {
        if run.len() > 1 {
            run.sort_unstable_by(|a, b| match (key_of(a), key_of(b)) {
                (Some(a), Some(b)) => key_order(a, b),
                _ => {
                    found = false;
                    core::cmp::Ordering::Equal
                }
            });
        }
    }
    found.then_some(())
}

/// A key's first four bytes, big-endian, zeros past its end: keys whose prefixes differ are in
/// [`key_order`] as their prefixes are.
fn key_prefix(key: &Key) -> u32 {
    let bytes = key.bytes.0.get(..key.nibbles / 2).unwrap_or_default();
    if let Some(head) = bytes.first_chunk::<4>() {
        return u32::from_be_bytes(*head);
    }
    let mut prefix = [0u8; 4];
    for (byte, key_byte) in prefix.iter_mut().zip(bytes) {
        *byte = *key_byte;
    }
    u32::from_be_bytes(prefix)
}

/// Key order: nibble by nibble, a key that ends first before the keys it starts.
fn key_order(a: &Key, b: &Key) -> core::cmp::Ordering {
    let a_bytes = a.bytes.0.get(..a.nibbles / 2).unwrap_or_default();
    let b_bytes = b.bytes.0.get(..b.nibbles / 2).unwrap_or_default();
    a_bytes.cmp(b_bytes)
}

/// `encode_account(account, storage_root)` into `out`, cleared first:
/// `[nonce, balance, storage_root, code_hash]`, the integers minimal.
pub(crate) fn encode_account(account: &Account, storage_root: &B256, out: &mut Vec<u8>) {
    out.clear();
    let payload = rlp::u256_len(&account.nonce) + rlp::u256_len(&account.balance) + 2 * 33;
    rlp::write_list_header(out, payload);
    rlp::write_u256(out, &account.nonce);
    rlp::write_u256(out, &account.balance);
    rlp::write_bytes(out, &storage_root.0);
    rlp::write_bytes(out, &account.code_hash.0);
}

/// `encode_node(value)` of a storage value into `out`, cleared first: `rlp(U256)`, empty for
/// zero, which deletes the slot.
pub(crate) fn encode_storage_value(value: &U256, out: &mut Vec<u8>) {
    out.clear();
    if !value.is_zero() {
        rlp::write_u256(out, value);
    }
}

/// A buffer for any value [`encode_account`] or [`encode_storage_value`] writes, allocated once.
pub(crate) fn value_buffer() -> Vec<u8> {
    Vec::with_capacity(WRITTEN_MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::{TrieKind, Tries};
    use crate::state::decode_account;
    use crate::witness::WitnessIndex;
    use crypto::HostCrypto;
    use primitives::rlp::{write_bytes, write_list_header};

    fn string(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        write_bytes(&mut out, bytes);
        out
    }

    fn list(items: &[Vec<u8>]) -> Vec<u8> {
        let payload: usize = items.iter().map(Vec::len).sum();
        let mut out = Vec::new();
        write_list_header(&mut out, payload);
        items.iter().for_each(|item| out.extend(item));
        out
    }

    /// `nibble_list_to_compact`.
    fn compact(nibbles: &[u8], leaf: bool) -> Vec<u8> {
        let flag = if leaf { 2 } else { 0 };
        let mut out = Vec::new();
        let rest = if nibbles.len() % 2 == 1 {
            out.push(16 * (flag + 1) + nibbles[0]);
            &nibbles[1..]
        } else {
            out.push(16 * flag);
            nibbles
        };
        out.extend(rest.chunks(2).map(|pair| 16 * pair[0] + pair[1]));
        out
    }

    fn leaf(path: &[u8], value: &[u8]) -> Vec<u8> {
        list(&[string(&compact(path, true)), string(value)])
    }

    fn nibbles(key: &B256) -> Vec<u8> {
        key.0
            .iter()
            .flat_map(|byte| [byte >> 4, byte & 0x0f])
            .collect()
    }

    fn decoded<'a>(tries: &mut Tries<'a>, root: &[u8]) -> Post {
        Post::root(tries.decode(&HostCrypto.keccak256(root)).unwrap()).unwrap()
    }

    /// The reference a parent embeds for `encoding`.
    fn reference_of(encoding: &[u8]) -> ChildRef {
        ChildRef::inline(encoding).unwrap_or_else(|| ChildRef::hash(HostCrypto.keccak256(encoding)))
    }

    /// `encode` into a buffer of [`Mutation`]'s size from `start`.
    fn encoded(shape: &Shape<'_>, start: usize) -> Option<ChildRef> {
        let mut buffer = vec![0u8; BUFFER_LEN];
        encode(&mut buffer, start, shape, &HostCrypto)
    }

    /// `shared` one nibble at a time, through `View::get`.
    fn shared_by_nibble(path: &View<'_>, key: &Key, level: usize) -> usize {
        let mut at = 0;
        while at < path.len() && path.get(at).is_some() && path.get(at) == key.nibble(level + at) {
            at += 1;
        }
        at
    }

    /// A key whose neighboring bytes differ in both nibbles, so a read off by a nibble or a
    /// byte gives other nibbles.
    fn pattern_key(seed: u8) -> B256 {
        let mut bytes = [0u8; 32];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = (index as u8).wrapping_mul(37).wrapping_add(seed);
        }
        B256(bytes)
    }

    /// Checks a path's hex-prefix encoding in a leaf and an extension, and `shared` against the
    /// key it came from and against that key with each nibble changed.
    fn check_path(view: &View<'_>, nibbles: &[u8], key: &Key, level: usize) {
        assert_eq!(view.len(), nibbles.len());
        let value = [0x42; 3];
        let leaf_shape = Shape::Leaf {
            path: *view,
            value: &value,
        };
        let expected = list(&[string(&compact(nibbles, true)), string(&value)]);
        assert_eq!(
            encoded(&leaf_shape, 0),
            Some(reference_of(&expected)),
            "leaf {nibbles:?}"
        );
        let child = ChildRef::hash(B256([7; 32]));
        let extension_shape = Shape::Extension { path: *view, child };
        let expected = list(&[string(&compact(nibbles, false)), string(&[7; 32])]);
        assert_eq!(encoded(&extension_shape, 5), Some(reference_of(&expected)));
        let matching = key_nibbles(key).get(level..).unwrap_or_default().to_vec();
        assert_eq!(
            shared(view, key, level),
            shared_by_nibble(view, key, level),
            "{nibbles:?} at {level}"
        );
        for changed in 0..nibbles.len().min(matching.len()) {
            let mut bytes = key.bytes;
            let at = level + changed;
            bytes.0[at / 2] ^= if at.is_multiple_of(2) { 0x10 } else { 0x01 };
            let other = Key {
                bytes,
                nibbles: key.nibbles,
            };
            assert_eq!(
                shared(view, &other, level),
                shared_by_nibble(view, &other, level),
                "{nibbles:?} at {level} changed {changed}"
            );
        }
    }

    fn key_nibbles(key: &Key) -> Vec<u8> {
        (0..key.nibbles)
            .map(|index| key.nibble(index).unwrap())
            .collect()
    }

    #[test]
    fn paths_encode_and_match_by_byte_from_any_start_and_parity() {
        let key = Key::secured(pattern_key(3));
        let all = key_nibbles(&key);
        let mut mutation = Mutation::new();
        let key_index = mutation.keys.push(key).unwrap();
        // A decoded leaf whose path is the key's nibbles 1..64, odd, and one whose path is
        // nibbles 2..64, even.
        let odd_compact = compact(&all[1..], true);
        let even_compact = compact(&all[2..], true);
        let leaves = [
            list(&[string(&odd_compact), string(b"")]),
            list(&[string(&even_compact), string(b"")]),
        ];
        let index = WitnessIndex::build(
            leaves.iter().map(Vec::as_slice),
            [].iter().copied(),
            &HostCrypto,
        );
        let mut arena = Arena::over(index, false);
        let mut decoded_leaf = |leaf: &[u8]| match arena.root(&HostCrypto.keccak256(leaf)) {
            Ok(Some(Child::Node(id))) => id,
            other => panic!("a leaf root: {other:?}"),
        };
        let odd_leaf = decoded_leaf(&leaves[0]);
        let even_leaf = decoded_leaf(&leaves[1]);
        // One and three nibbles of their own in front of the tails.
        let one_head = mutation.prepend(all[0], &Path::EMPTY).unwrap();
        let three_heads = mutation
            .join(
                &mut arena,
                &Path::key(key_index, &key, 0).slice(0, 2),
                &one_head,
            )
            .unwrap();
        let mut checked = 0;
        for from in 0..=64 {
            for len in 0..=64 - from {
                let nibbles = &all[from..from + len];
                let path = Path::key(key_index, &key, from).slice(0, len);
                let path_view = view(&mutation.heads, &mutation.keys, &arena, &path).unwrap();
                check_path(&path_view, nibbles, &key, from);
                for (leaf, first) in [(odd_leaf, 1), (even_leaf, 2)] {
                    if from < first {
                        continue;
                    }
                    let path =
                        Path::witness(leaf, 64 - first).slice(from - first, from - first + len);
                    let witness = view(&mutation.heads, &mutation.keys, &arena, &path).unwrap();
                    check_path(&witness, nibbles, &key, from);
                }
                checked += 1;
            }
        }
        assert_eq!(checked, 65 * 66 / 2);
        // Paths with nibbles of their own: the head, then the key's tail or a decoded one.
        for len in 0..=63 {
            let tail = Path::key(key_index, &key, 1).slice(0, len);
            let path = mutation.prepend(all[0], &tail).unwrap();
            let joined = view(&mutation.heads, &mutation.keys, &arena, &path).unwrap();
            check_path(&joined, &all[..1 + len], &key, 0);
            let witness = Path::witness(odd_leaf, 63).slice(0, len);
            let path = mutation.prepend(all[0], &witness).unwrap();
            let joined = view(&mutation.heads, &mutation.keys, &arena, &path).unwrap();
            check_path(&joined, &all[..1 + len], &key, 0);
        }
        let heads = view(&mutation.heads, &mutation.keys, &arena, &three_heads).unwrap();
        check_path(&heads, &[all[0], all[1], all[0]], &key, 0);
        // A whole decoded path, odd and even, read through `nibbles_view`.
        for compact_path in [&odd_compact, &even_compact] {
            let (path, _) = crate::node::compact_to_nibbles(compact_path).unwrap();
            let start = 64 - path.len();
            check_path(&nibbles_view(path), &all[start..], &key, start);
        }
    }

    #[test]
    fn encoded_headers_switch_length_at_56_and_256_bytes() {
        let key = Key::secured(pattern_key(9));
        let mut mutation = Mutation::new();
        let key_index = mutation.keys.push(key).unwrap();
        let arena = Arena::new();
        let path = Path::key(key_index, &key, 60);
        let path_view = view(&mutation.heads, &mutation.keys, &arena, &path).unwrap();
        let nibbles = key_nibbles(&key)[60..].to_vec();
        // A 4-nibble path is a 4-byte item, so a value of `len` bytes makes a payload of
        // 4 + 1 + len below 56 bytes, 4 + 2 + len below 256 and 4 + 3 + len above.
        for (len, payload, header) in [
            (50, 55, 1),
            (51, 56, 2),
            (55, 60, 2),
            (56, 62, 2),
            (249, 255, 2),
            (250, 256, 3),
            (255, 261, 3),
            (256, 263, 3),
            (1000, 1007, 3),
        ] {
            let value: Vec<u8> = (0..len).map(|byte| byte as u8 | 0x80).collect();
            let expected = list(&[string(&compact(&nibbles, true)), string(&value)]);
            assert_eq!(expected.len(), header + payload, "value of {len}");
            let shape = Shape::Leaf {
                path: path_view,
                value: &value,
            };
            for start in [0, 7] {
                let mut buffer = vec![0u8; BUFFER_LEN];
                let reference = encode(&mut buffer, start, &shape, &HostCrypto);
                assert_eq!(reference, Some(reference_of(&expected)), "value of {len}");
                // The header ends where the payload starts, after room for 3 bytes.
                let begin = start + LIST_HEADER_MAX - header;
                assert_eq!(&buffer[begin..begin + expected.len()], &expected[..]);
            }
        }
        // A branch: one hashed child, one inline child of `len` bytes and 14 empty slots,
        // then an empty value, so a payload of 48 + `len` bytes; and a full one of 529.
        for (len, header) in [(7, 1), (8, 2)] {
            let inline: Vec<u8> = vec![0xc0 + len as u8 - 1; len];
            let mut children = [ChildRef::empty(); 16];
            children[3] = ChildRef::hash(B256([5; 32]));
            children[9] = ChildRef::inline(&inline).unwrap();
            let mut items = vec![string(&[]); 17];
            items[3] = string(&[5; 32]);
            items[9] = inline.clone();
            let expected = list(&items);
            assert_eq!(expected.len(), header + 48 + len);
            let shape = Shape::Branch {
                children,
                value: &[],
            };
            assert_eq!(encoded(&shape, 2), Some(reference_of(&expected)));
        }
        let shape = Shape::Branch {
            children: [ChildRef::hash(B256([6; 32])); 16],
            value: &[],
        };
        let mut items = vec![string(&[6; 32]); 16];
        items.push(string(&[]));
        let expected = list(&items);
        let mut buffer = vec![0u8; BUFFER_LEN];
        let start = 3;
        assert_eq!(
            encode(&mut buffer, start, &shape, &HostCrypto),
            Some(reference_of(&expected))
        );
        // A node of 256 bytes or more starts at `start`, the 8-aligned offset for the hash.
        assert_eq!(&buffer[start..start + 3], &[0xf9, 0x02, 0x11]);
    }

    #[test]
    fn nodes_under_32_bytes_are_inlined_and_longer_ones_hashed() {
        let key = Key::secured(pattern_key(1));
        let mut mutation = Mutation::new();
        let key_index = mutation.keys.push(key).unwrap();
        let arena = Arena::new();
        let path = Path::key(key_index, &key, 60);
        let path_view = view(&mutation.heads, &mutation.keys, &arena, &path).unwrap();
        let nibbles = key_nibbles(&key)[60..].to_vec();
        // A list header, a 4-byte path item and a value item of 1 + `len` bytes.
        for (len, total) in [(25, 31), (26, 32)] {
            let value = vec![0x99; len];
            let expected = list(&[string(&compact(&nibbles, true)), string(&value)]);
            assert_eq!(expected.len(), total);
            let shape = Shape::Leaf {
                path: path_view,
                value: &value,
            };
            let reference = encoded(&shape, 0).unwrap();
            if total < 32 {
                assert_eq!(reference.as_slice(), &expected[..]);
                assert_eq!(reference.as_hash(), None);
            } else {
                assert_eq!(reference.as_hash(), Some(HostCrypto.keccak256(&expected)));
            }
        }
    }

    #[test]
    fn the_node_buffer_holds_the_longest_payload_and_refuses_one_byte_more() {
        let key = Key::secured(pattern_key(4));
        let mut mutation = Mutation::new();
        let key_index = mutation.keys.push(key).unwrap();
        let arena = Arena::new();
        let path = Path::key(key_index, &key, 60);
        let path_view = view(&mutation.heads, &mutation.keys, &arena, &path).unwrap();
        let nibbles = key_nibbles(&key)[60..].to_vec();
        // A 4-byte path item and a value with a 3-byte header fill the payload exactly.
        let value = vec![0x77; PAYLOAD_MAX - 4 - 3];
        let expected = list(&[string(&compact(&nibbles, true)), string(&value)]);
        assert_eq!(expected.len(), 3 + PAYLOAD_MAX);
        let shape = Shape::Leaf {
            path: path_view,
            value: &value,
        };
        for start in 0..=7 {
            assert_eq!(encoded(&shape, start), Some(reference_of(&expected)));
        }
        let longer = vec![0x77; value.len() + 1];
        let shape = Shape::Leaf {
            path: path_view,
            value: &longer,
        };
        for start in 0..=7 {
            assert_eq!(encoded(&shape, start), None);
        }
        // Every node a write can make is far shorter: 16 references and a decoded node's
        // value, the most a branch can hold.
        let decoded_value = vec![0x55; 1024 - 3 - 16 - 3];
        let shape = Shape::Branch {
            children: [ChildRef::hash(B256([1; 32])); 16],
            value: &decoded_value,
        };
        assert!(encoded(&shape, 7).is_some());
    }

    #[test]
    fn paths_slice_and_join_without_copying_their_tails() {
        let mut mutation = Mutation::new();
        let key = Key::secured(B256([0x12; 32]));
        let index = mutation.keys.push(key).unwrap();
        let mut arena = Arena::new();
        let path = Path::key(index, &key, 2);
        assert_eq!(path.len(), 62);
        let tail = path.slice(10, 62);
        assert_eq!(tail.len(), 52);
        // Nibble 12 of the key 0x1212..: even positions are 1.
        assert_eq!(mutation.nibble(&mut arena, &tail, 0), Ok(1));
        assert_eq!(mutation.nibble(&mut arena, &tail, 1), Ok(2));
        let joined = mutation.prepend(7, &tail).unwrap();
        assert_eq!(joined.len(), 53);
        assert_eq!(joined.head_len, 1);
        assert_eq!(mutation.nibble(&mut arena, &joined, 0), Ok(7));
        assert_eq!(mutation.nibble(&mut arena, &joined, 1), Ok(1));
        let prefix = path.slice(0, 3);
        let both = mutation.join(&mut arena, &prefix, &joined).unwrap();
        assert_eq!(both.len(), 56);
        let read: Vec<u8> = (0..6)
            .map(|index| mutation.nibble(&mut arena, &both, index).unwrap())
            .collect();
        assert_eq!(read, [1, 2, 1, 7, 1, 2]);
        // Only the joined prefixes were copied, never the tail.
        assert_eq!(mutation.heads.len(), 1 + 3 + 1);
        assert!(mutation.nibble(&mut arena, &both, 56).is_err());
        let empty = both.slice(56, 56);
        assert_eq!(empty.len(), 0);
    }

    #[test]
    fn a_write_copies_its_path_and_leaves_the_decoded_nodes_alone() {
        let crypto = HostCrypto;
        let keys: Vec<B256> = (0u8..3).map(|byte| crypto.keccak256(&[byte])).collect();
        let leaves: Vec<Vec<u8>> = keys
            .iter()
            .map(|key| leaf(&nibbles(key)[1..], &[0x42; 40]))
            .collect();
        let mut slots = vec![string(&[]); 17];
        for (key, leaf) in keys.iter().zip(&leaves) {
            slots[usize::from(key.0[0] >> 4)] = string(&crypto.keccak256(leaf).0);
        }
        let branch = list(&slots);
        let entries: Vec<Vec<u8>> = [vec![branch.clone()], leaves.clone()].concat();
        let index = WitnessIndex::build(
            entries.iter().map(Vec::as_slice),
            [].iter().copied(),
            &crypto,
        );
        let mut tries = Tries::new(index, TrieKind::Plain);
        let root = decoded(&mut tries, &branch);
        let mut mutation = Mutation::new();
        let written = mutation
            .set(tries.arena_mut(), root, &Key::secured(keys[0]), &[0x42; 40])
            .unwrap();
        // The branch and the leaf were copied; nothing else.
        assert_eq!(mutation.len(), 2);
        // An equal value still moves nothing here: every node is canonical.
        assert_eq!(
            mutation.root(tries.arena_mut(), written, &crypto),
            Ok(crypto.keccak256(&branch))
        );
        assert_eq!(
            mutation.root(tries.arena_mut(), root, &crypto),
            Ok(crypto.keccak256(&branch))
        );
        // A key into an empty slot adds one leaf to the copied branch.
        let fresh = (3u8..)
            .map(|byte| crypto.keccak256(&[byte]))
            .find(|key| keys.iter().all(|taken| taken.0[0] >> 4 != key.0[0] >> 4))
            .unwrap();
        mutation.reset();
        let inserted = mutation
            .set(tries.arena_mut(), root, &Key::secured(fresh), &[1])
            .unwrap();
        assert_eq!(mutation.len(), 2);
        assert_ne!(
            mutation.root(tries.arena_mut(), inserted, &crypto),
            Ok(crypto.keccak256(&branch))
        );
        // Deleting two of the three leaves collapses the branch onto the last one, a leaf
        // with the branch's nibble in front of its path.
        mutation.reset();
        let mut root_now = root;
        for key in &keys[..2] {
            root_now = mutation
                .set(tries.arena_mut(), root_now, &Key::secured(*key), &[])
                .unwrap();
        }
        let alone = leaf(&nibbles(&keys[2]), &[0x42; 40]);
        assert_eq!(
            mutation.root(tries.arena_mut(), root_now, &crypto),
            Ok(crypto.keccak256(&alone))
        );
    }

    #[test]
    fn a_long_witness_path_is_split_without_being_copied() {
        // A leaf whose path runs for 1,900 nibbles: a write whose key is its prefix splits
        // it at nibble 64, and the 1,836 nibbles below stay where they lie.
        let crypto = HostCrypto;
        let key = crypto.keccak256(b"long");
        let mut path = nibbles(&key);
        path.extend(core::iter::repeat_n(5, 1836));
        let long = leaf(&path, &[9; 40]);
        let index = WitnessIndex::build([long.as_slice()].into_iter(), [].iter().copied(), &crypto);
        let mut tries = Tries::new(index, TrieKind::Plain);
        let root = decoded(&mut tries, &long);
        let mut mutation = Mutation::new();
        let written = mutation
            .set(tries.arena_mut(), root, &Key::secured(key), &[7])
            .unwrap();
        assert_eq!(mutation.heads.len(), 0);
        let below = leaf(&path[65..], &[9; 40]);
        let mut slots = vec![string(&[]); 16];
        slots[5] = string(&crypto.keccak256(&below).0);
        slots.push(string(&[7]));
        let branch = list(&slots);
        let extension = list(&[
            string(&compact(&path[..64], false)),
            string(&crypto.keccak256(&branch).0),
        ]);
        assert_eq!(
            mutation.root(tries.arena_mut(), written, &crypto),
            Ok(crypto.keccak256(&extension))
        );
    }

    #[test]
    fn writes_into_placeholders_fail_and_deletes_of_absent_keys_do_not() {
        let crypto = HostCrypto;
        let mut slots = vec![string(&[]); 17];
        slots[1] = string(&[0x11; 32]);
        slots[2] = list(&[string(&compact(&[3], true)), string(&[1])]);
        let branch = list(&slots);
        let index =
            WitnessIndex::build([branch.as_slice()].into_iter(), [].iter().copied(), &crypto);
        let mut tries = Tries::new(index, TrieKind::Plain);
        let root = decoded(&mut tries, &branch);
        let mut mutation = Mutation::new();
        let into = |byte: u8| Key::plain(&[byte]).unwrap();
        assert_eq!(
            mutation.set(tries.arena_mut(), root, &into(0x15), &[1]),
            Err(StateError::Placeholder)
        );
        assert_eq!(
            mutation.set(tries.arena_mut(), root, &into(0x15), &[]),
            Err(StateError::Placeholder)
        );
        // Deleting the inline leaf leaves only the placeholder, which the collapse needs.
        assert_eq!(
            mutation.set(tries.arena_mut(), root, &into(0x23), &[]),
            Err(StateError::Placeholder)
        );
        // A key absent from an empty slot deletes nothing, but the branch is re-encoded.
        let unchanged = mutation
            .set(tries.arena_mut(), root, &into(0x45), &[])
            .unwrap();
        assert_eq!(
            mutation.root(tries.arena_mut(), unchanged, &crypto),
            Ok(crypto.keccak256(&branch))
        );
    }

    #[test]
    fn a_written_branch_takes_each_slot_from_its_base_or_its_override() {
        let crypto = HostCrypto;
        let first = leaf(&[1], &[0xa0; 40]);
        let deleted = leaf(&[5], &[0x50; 40]);
        let kept = leaf(&[9], &[0x90; 40]);
        let short = leaf(&[3], &[1]);
        // Inline in the witness and 31 bytes long, the most an inline node takes: no entry hash
        // to reuse.
        let embedded = leaf(&[7], &[0x70; 28]);
        let mut slots = vec![string(&[]); 17];
        slots[0] = string(&crypto.keccak256(&first).0);
        slots[2] = string(&[0x22; 32]);
        slots[4] = short.clone();
        slots[5] = string(&crypto.keccak256(&deleted).0);
        slots[7] = embedded.clone();
        slots[9] = string(&crypto.keccak256(&kept).0);
        let branch = list(&slots);
        let entries = [branch.clone(), first, deleted, kept.clone()];
        let index = WitnessIndex::build(
            entries.iter().map(Vec::as_slice),
            [].iter().copied(),
            &crypto,
        );
        let mut tries = Tries::new(index, TrieKind::Plain);
        let mut root = decoded(&mut tries, &branch);
        let arena = tries.arena_mut();
        let mut mutation = Mutation::new();
        let key = |byte: u8| Key::plain(&[byte]).unwrap();
        // Slot 0 twice, slot 5 emptied, slot 15 filled from empty.
        for (byte, value) in [
            (0x01, &[0xaa; 40][..]),
            (0x01, &[0xa1; 40]),
            (0x55, &[]),
            (0xf7, &[0xe0; 40]),
        ] {
            root = mutation.set(arena, root, &key(byte), value).unwrap();
        }
        let Post::Dirty(at) = root else {
            panic!("the root branch was not copied: {root:?}");
        };
        let Node::Branch {
            base, overrides, ..
        } = mutation.node(at).unwrap()
        else {
            panic!("the root is not a branch");
        };
        // The second write to slot 0 replaced its override, so the list holds one per nibble.
        assert_eq!(mutation.overrides.len(), 3);
        let children = mutation.children(arena, base, overrides).unwrap();
        for (nibble, child) in (0u8..).zip(children) {
            assert_eq!(
                Ok(child),
                mutation.child(arena, at, nibble),
                "nibble {nibble}"
            );
        }
        assert!(matches!(children[0], Post::Dirty(_)));
        let Post::Hashed { parent, offset } = children[2] else {
            panic!("slot 2 is not a placeholder: {:?}", children[2]);
        };
        assert_eq!(
            arena
                .node(parent)
                .and_then(|node| node.placeholder_hash(offset)),
            Some(B256([0x22; 32]))
        );
        let clean = |child: Post| match child {
            Post::Clean(id) => (arena.encoding(id).unwrap().len(), arena.entry_hash(id)),
            other => panic!("not a clean node: {other:?}"),
        };
        assert_eq!(clean(children[4]), (short.len(), None));
        assert_eq!(clean(children[7]), (embedded.len(), None));
        assert_eq!(embedded.len(), 31);
        // Untouched, the reference to a held entry stays unresolved: no operation reached it.
        let Post::Hashed { parent, offset } = children[9] else {
            panic!("slot 9 is not a placeholder: {:?}", children[9]);
        };
        assert_eq!(
            arena
                .node(parent)
                .and_then(|node| node.placeholder_hash(offset)),
            Some(crypto.keccak256(&kept))
        );
        assert_eq!(children[5], Post::Empty);
        assert_eq!(children[1], Post::Empty);
        assert!(matches!(children[15], Post::Dirty(_)));
        let mut expected = vec![string(&[]); 17];
        expected[0] = string(&crypto.keccak256(&leaf(&[1], &[0xa1; 40])).0);
        expected[2] = string(&[0x22; 32]);
        expected[4] = short;
        expected[7] = embedded;
        expected[9] = string(&crypto.keccak256(&kept).0);
        expected[15] = string(&crypto.keccak256(&leaf(&[7], &[0xe0; 40])).0);
        assert_eq!(
            mutation.root(arena, root, &crypto),
            Ok(crypto.keccak256(&list(&expected)))
        );
        // An inline node of 32 bytes in the slot fails at decode (`_decode_child_ref`).
        slots[7] = leaf(&[7], &[0x70; 29]);
        let branch = list(&slots);
        let entries = [
            branch.clone(),
            leaf(&[1], &[0xa0; 40]),
            leaf(&[5], &[0x50; 40]),
            kept,
        ];
        assert!(decode_fails(&entries, &branch));
    }

    /// Whether the plain trie at `root` over `entries` fails to decode as malformed.
    fn decode_fails(entries: &[Vec<u8>], root: &[u8]) -> bool {
        let index = WitnessIndex::build(
            entries.iter().map(Vec::as_slice),
            [].iter().copied(),
            &HostCrypto,
        );
        let mut tries = Tries::new(index, TrieKind::Plain);
        tries.resolve_all(&HostCrypto.keccak256(root)) == Err(crate::decode::DecodeError::Malformed)
    }

    /// The witness branch of `slots` (16 children and the value), decoded with `entries`, with
    /// `touched` (in nibble order) written over it: [`Mutation::patched_branch`]'s bytes, and
    /// [`Mutation::written_branch`]'s.
    fn rewritten(
        slots: &[Vec<u8>],
        entries: &[Vec<u8>],
        touched: &[(u8, ChildRef)],
    ) -> (Option<Vec<u8>>, Vec<u8>) {
        let branch = list(slots);
        let all = core::iter::once(&branch).chain(entries).map(Vec::as_slice);
        let index = WitnessIndex::build(all, [].iter().copied(), &HostCrypto);
        let mut tries = Tries::new(index, TrieKind::Plain);
        let Post::Clean(id) = decoded(&mut tries, &branch) else {
            panic!("the branch did not decode to a node");
        };
        let arena = tries.arena_mut();
        let NodeKind::Branch { children, .. } = arena.node(id).unwrap().kind else {
            panic!("not a branch");
        };
        let occupied = arena.occupied_mask(children).unwrap();
        let mut mutation = Mutation::new();
        let mut mask = 0u16;
        for (nibble, reference) in touched {
            mask |= 1 << nibble;
            mutation.refs.push(*reference);
        }
        let patched = mutation
            .patched_branch(arena, id, children, occupied, mask, 0)
            .map(|(begin, end)| mutation.buffer[begin..end].to_vec());
        let (begin, end) = mutation
            .written_branch(arena, id, children, mask, 0, Value::EMPTY, &HostCrypto, 0)
            .unwrap();
        (patched, mutation.buffer[begin..end].to_vec())
    }

    /// Children at slots 3, 6 and 12 by the hash of their entries, a placeholder at 9, the
    /// other slots and the value empty; and the entries.
    fn plain_branch() -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
        let leaves: Vec<Vec<u8>> = (0..3u8).map(|n| leaf(&[n], &[0x40 + n; 40])).collect();
        let mut slots = vec![string(&[]); 17];
        for (nibble, leaf) in [3, 6, 12].into_iter().zip(&leaves) {
            slots[nibble] = string(&HostCrypto.keccak256(leaf).0);
        }
        slots[9] = string(&[0x99; 32]);
        (slots, leaves)
    }

    #[test]
    fn a_patched_branch_is_the_branch_the_writer_writes() {
        let (slots, entries) = plain_branch();
        let hash = |byte: u8| ChildRef::hash(B256([byte; 32]));
        let with = |edits: &[(usize, Vec<u8>)]| {
            let mut slots = slots.clone();
            for (slot, item) in edits {
                slots[*slot] = item.clone();
            }
            list(&slots)
        };
        let own = ChildRef::hash(HostCrypto.keccak256(&entries[1]));
        let short = leaf(&[2], &[1]);
        let inline = ChildRef::inline(&short).unwrap();
        // Each case: what is touched, the branch the writer must give, and whether the patch
        // gives it too.
        let cases = [
            ("nothing touched", vec![], list(&slots), true),
            (
                "a changed child",
                vec![(6, hash(0x66))],
                with(&[(6, string(&[0x66; 32]))]),
                true,
            ),
            (
                "a child written back unchanged",
                vec![(6, own)],
                list(&slots),
                true,
            ),
            (
                "two changed children, the placeholder's neighbours",
                vec![(3, hash(0x33)), (12, hash(0x12))],
                with(&[(3, string(&[0x33; 32])), (12, string(&[0x12; 32]))]),
                true,
            ),
            (
                "an inserted child",
                vec![(1, hash(0x11))],
                with(&[(1, string(&[0x11; 32]))]),
                false,
            ),
            (
                "a removed child",
                vec![(6, ChildRef::empty())],
                with(&[(6, string(&[]))]),
                false,
            ),
            (
                "a child that shrank to an embedded node",
                vec![(6, inline)],
                with(&[(6, short.clone())]),
                false,
            ),
        ];
        for (case, touched, expected, patches) in cases {
            let (patched, written) = rewritten(&slots, &entries, &touched);
            assert_eq!(written, expected, "{case}: the writer");
            if patches {
                assert_eq!(patched, Some(written), "{case}: the patch");
            } else {
                assert_eq!(patched, None, "{case}: the patch");
            }
        }
        // A short node referenced by hash fails at decode (`_resolve`), so no write reaches it.
        let short = leaf(&[2], &[1]);
        let mut odd = slots.clone();
        odd[2] = string(&HostCrypto.keccak256(&short).0);
        let odd_branch = list(&odd);
        let odd_entries: Vec<Vec<u8>> = [odd_branch.clone(), short]
            .into_iter()
            .chain(entries.iter().cloned())
            .collect();
        assert!(decode_fails(&odd_entries, &odd_branch));
        // Sixteen children: a payload of 529 bytes behind a three-byte header, the first and the
        // last slot touched.
        let leaves: Vec<Vec<u8>> = (0..16u8).map(|n| leaf(&[n], &[n; 40])).collect();
        let mut full: Vec<Vec<u8>> = leaves
            .iter()
            .map(|leaf| string(&HostCrypto.keccak256(leaf).0))
            .collect();
        full.push(string(&[]));
        assert_eq!(list(&full).len(), 3 + 529);
        let mut expected = full.clone();
        expected[0] = string(&[0xa0; 32]);
        expected[15] = string(&[0xaf; 32]);
        let (patched, written) = rewritten(&full, &leaves, &[(0, hash(0xa0)), (15, hash(0xaf))]);
        assert_eq!(written, list(&expected));
        assert_eq!(patched, Some(written));
    }

    /// A short node that a sibling trie decoded first, or the entry `0x80`, behind a reference
    /// of the walk's expected length: a reference below the root to an entry shorter than a
    /// hash fails (`_resolve`), so no branch that decodes holds one, and each kind fails in the
    /// sibling and in the branch once reached.
    #[test]
    fn entries_a_sibling_decoded_first_still_clear_shaped() {
        let (slots, leaves) = plain_branch();
        let short = leaf(&[2], &[0x22; 28]);
        let empty = string(&[]);
        assert_eq!(short.len(), 31);
        let by_hash = |entry: &[u8]| string(&HostCrypto.keccak256(entry).0);
        for (case, entry) in [
            ("a short node by hash", &short),
            ("the entry 0x80 by hash", &empty),
        ] {
            // The sibling: the entry by hash, and a placeholder.
            let mut sibling = vec![string(&[]); 17];
            sibling[1] = by_hash(entry);
            sibling[7] = string(&[0x77; 32]);
            let sibling = list(&sibling);
            let mut branch = slots.clone();
            branch[2] = by_hash(entry);
            let branch = list(&branch);
            {
                let all = [&branch, &sibling, entry]
                    .into_iter()
                    .chain(&leaves)
                    .map(Vec::as_slice);
                let index = WitnessIndex::build(all, [].iter().copied(), &HostCrypto);
                let mut tries = Tries::new(index, TrieKind::Plain);
                for root in [&sibling, &branch] {
                    assert_eq!(
                        tries.resolve_all(&HostCrypto.keccak256(root)),
                        Err(crate::decode::DecodeError::Malformed),
                        "{case}"
                    );
                }
                let all = [&branch, entry]
                    .into_iter()
                    .chain(&leaves)
                    .map(Vec::as_slice);
                let index = WitnessIndex::build(all, [].iter().copied(), &HostCrypto);
                let mut tries = Tries::new(index, TrieKind::Plain);
                assert_eq!(
                    tries.resolve_all(&HostCrypto.keccak256(&branch)),
                    Err(crate::decode::DecodeError::Malformed),
                    "{case}: the branch alone"
                );
            }
        }
    }

    #[test]
    fn a_branch_with_embedded_children_or_odd_slots_is_left_to_the_writer() {
        let (slots, entries) = plain_branch();
        let touched = [(6, ChildRef::hash(B256([0x66; 32])))];
        let short = leaf(&[2], &[1]);
        assert!(short.len() < 32);
        let empty = string(&[]);
        let to_empty = string(&HostCrypto.keccak256(&empty).0);
        // Two embedded children 16 bytes short of a reference each make up for the 32 bytes the
        // reference to the `0x80` entry adds, so the payload has the length the walk expects.
        let (embedded_two, embedded_four) = (leaf(&[2], &[0x22; 14]), leaf(&[4], &[0x44; 14]));
        assert_eq!((embedded_two.len(), embedded_four.len()), (17, 17));
        let (long_embedded, short_31) = (leaf(&[2], &[0x22; 30]), leaf(&[2], &[0x22; 28]));
        assert_eq!((long_embedded.len(), short_31.len()), (33, 31));
        // Each case, and whether it decodes: a reference to an entry shorter than a hash fails
        // (`_resolve`), as do an inline node of 32 bytes or more and a list as the 17th item
        // (`_decode_witness_node`, `_decode_child_ref`).
        let cases = [
            ("an embedded child", vec![(2, short.clone())], vec![], true),
            (
                "two embedded children",
                vec![(2, embedded_two.clone()), (4, embedded_four.clone())],
                vec![],
                true,
            ),
            (
                "an empty slot that references the 0x80 entry",
                vec![(1, to_empty.clone())],
                vec![empty.clone()],
                false,
            ),
            (
                "an empty slot that references the 0x80 entry, the payload's length made up",
                vec![(1, to_empty), (2, embedded_two), (4, embedded_four)],
                vec![empty],
                false,
            ),
            (
                "a short node referenced by hash",
                vec![(2, string(&HostCrypto.keccak256(&short).0))],
                vec![short.clone()],
                false,
            ),
            // One slot each, the payload's length as the walk expects: only the walk, or
            // decode's `shaped`, tells them from a reference to a node of 32 bytes or more.
            (
                "an embedded child of 33 bytes",
                vec![(2, long_embedded)],
                vec![],
                false,
            ),
            (
                "a node of 31 bytes referenced by hash",
                vec![(2, string(&HostCrypto.keccak256(&short_31).0))],
                vec![short_31.clone()],
                false,
            ),
            (
                "an embedded child of 31 bytes",
                vec![(2, short_31)],
                vec![],
                true,
            ),
            ("a list as the value", vec![(16, list(&[]))], vec![], false),
            ("a value", vec![(16, string(&[0x01, 0x02]))], vec![], true),
        ];
        for (case, edits, extra, decodes) in cases {
            let mut odd = slots.clone();
            for (slot, item) in edits {
                odd[slot] = item;
            }
            let odd_branch = list(&odd);
            let odd_entries: Vec<Vec<u8>> = [odd_branch.clone()]
                .into_iter()
                .chain(entries.iter().cloned())
                .chain(extra)
                .collect();
            if !decodes {
                assert!(decode_fails(&odd_entries, &odd_branch), "{case}");
                continue;
            }
            let (patched, _) = rewritten(&odd, &odd_entries[1..], &touched);
            assert_eq!(patched, None, "{case}");
        }
        // The plain branch itself patches, and an embedded child that a write turned into a
        // hash reference is still the writer's.
        assert!(rewritten(&slots, &entries, &touched).0.is_some());
        let mut embedded = slots.clone();
        embedded[2] = short;
        let (patched, written) =
            rewritten(&embedded, &entries, &[(2, ChildRef::hash(B256([2; 32])))]);
        let mut expected = slots.clone();
        expected[2] = string(&[2; 32]);
        assert_eq!((patched, written), (None, list(&expected)));
    }

    /// `patched_branch` skips its walk for a branch decode marked `shaped`, so `shaped` must
    /// imply the walk passes on the same bytes. Random branches mix the slots decode reads in the
    /// witness shape (`0x80`, a reference the witness lacks, a reference to an entry of 32 bytes
    /// or more, once or twice) with the three it does not: an embedded node, a reference to an
    /// entry under 32 bytes (once or twice) and a reference to the entry `0x80`. Children are
    /// 31, 32 and 33 bytes long. Each branch decodes as a root and as a parent's child. A branch
    /// with a reference to an entry under 32 bytes, or an embedded node of 32 bytes or more,
    /// fails at decode (`_resolve`, `_decode_child_ref`), and so does one with fewer than two
    /// references; of the rest, `shaped` is
    /// exactly "no embedded node", the untouched walk passes exactly where it is set, and a
    /// patch, touched or not, is the writer's branch.
    #[test]
    fn a_shaped_branch_passes_the_walk_and_patches_as_the_writer_writes() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = |n: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize % n
        };
        // A leaf of exactly `len` bytes: a one-byte path, a value of `len - 3` bytes.
        let leaf_of = |len: usize, seed: u8| {
            let encoding = leaf(&[seed & 0x0f], &vec![seed; len - 3]);
            assert_eq!(encoding.len(), len);
            encoding
        };
        let by_hash = |entry: &[u8]| string(&HostCrypto.keccak256(entry).0);
        let empty_entry = string(&[]);
        let mut seen = [0usize; 4];
        for case in 0..1500u32 {
            let seed = |slot: usize| (case as u8).wrapping_mul(17).wrapping_add(slot as u8);
            let shared_len = [31, 32, 33][next(3)];
            let shared = leaf_of(shared_len, 0xd0 | seed(16) & 0x0f);
            // Case kinds: slots in the witness shape only, one slot out of it, or a mixture.
            let out_of_shape = match case % 3 {
                0 => 0,
                1 => 1,
                _ => 1 + next(4),
            };
            let mut kinds: Vec<usize> = (0..16).map(|_| next(5)).collect();
            for _ in 0..out_of_shape {
                kinds[next(16)] = 5 + next(4);
            }
            let mut slots = Vec::new();
            let mut entries = Vec::new();
            let (mut expected, mut decodes, mut occupied) = (true, true, 0);
            for (slot, kind) in kinds.iter().enumerate() {
                let item = match kind {
                    0 => string(&[]),
                    1 => by_hash(&[0xee, case as u8, (case >> 8) as u8, slot as u8]),
                    2 => {
                        let entry = leaf_of([32, 33, 40][next(3)], seed(slot));
                        entries.push(entry.clone());
                        by_hash(&entry)
                    }
                    3 | 4 if shared_len >= 32 => {
                        entries.push(shared.clone());
                        by_hash(&shared)
                    }
                    3 | 4 => string(&[]),
                    // Out of the witness shape: an embedded node of 5, 31, 32 or 33 bytes, a
                    // short node by hash, the shared short node by hash, the entry `0x80`.
                    5 => {
                        let len = [5, 31, 32, 33][next(4)];
                        decodes &= len < 32;
                        leaf_of(len, seed(slot))
                    }
                    6 => {
                        let entry = leaf_of(31, seed(slot));
                        entries.push(entry.clone());
                        decodes = false;
                        by_hash(&entry)
                    }
                    7 => {
                        let entry = leaf_of(31, 0xc0 | seed(16) & 0x0f);
                        entries.push(entry.clone());
                        decodes = false;
                        by_hash(&entry)
                    }
                    _ => {
                        entries.push(empty_entry.clone());
                        decodes = false;
                        by_hash(&empty_entry)
                    }
                };
                expected &= *kind < 5;
                occupied += usize::from(item != string(&[]));
                slots.push(item);
            }
            decodes &= occupied >= 2;
            slots.push(string(&[]));
            let branch = list(&slots);
            // The branch as the root, and as a parent's first child.
            let mut parent = vec![string(&[]); 17];
            parent[0] = by_hash(&branch);
            parent[15] = by_hash(&[0xef, case as u8, (case >> 8) as u8]);
            let parent = list(&parent);
            let roots = [&branch, &parent];
            for root in roots {
                let all = [&branch, &parent]
                    .into_iter()
                    .chain(&entries)
                    .map(Vec::as_slice);
                let index = WitnessIndex::build(all, [].iter().copied(), &HostCrypto);
                let mut tries = Tries::new(index, TrieKind::Plain);
                // The parent references the branch by hash, which needs 32 bytes or more.
                let decodes = decodes && (root == &branch || branch.len() >= 32);
                let decoded = tries.resolve_all(&HostCrypto.keccak256(root));
                assert_eq!(decoded.is_ok(), decodes, "case {case}: {kinds:?}");
                let Ok(Child::Node(mut id)) = decoded else {
                    seen[3] += 1;
                    continue;
                };
                let arena = tries.arena_mut();
                if root == &parent {
                    let NodeKind::Branch { children, .. } = arena.node(id).unwrap().kind else {
                        panic!("case {case}: the parent is not a branch");
                    };
                    let Some(Child::Node(child)) = arena.child(children, 0) else {
                        panic!("case {case}: the parent's first child is not a node");
                    };
                    id = child;
                }
                let node = arena.node(id).unwrap();
                let NodeKind::Branch {
                    children, shaped, ..
                } = node.kind
                else {
                    panic!("case {case}: not a branch");
                };
                assert_eq!(shaped, expected, "case {case}: {kinds:?}");
                let occupied = arena.occupied_mask(children).unwrap();
                let Ok(primitives::rlp::Item::List(items)) =
                    primitives::rlp::Decoder::new(&branch).item()
                else {
                    panic!("case {case}: not a list");
                };
                // Untouched, the walk fails on each slot out of the shape, so it passes exactly
                // where `shaped` is set.
                let walks = slots_in_witness_shape(arena, children, items, 0).is_some();
                assert_eq!(walks, expected, "case {case}: {kinds:?}");
                seen[usize::from(shaped)] += 1;
                // Touch an occupied slot, or none: whatever patches is the writer's branch.
                let touched = match (0..16)
                    .filter(|nibble| occupied & (1 << nibble) != 0)
                    .nth(next(3))
                {
                    Some(nibble) => vec![(nibble as u8, ChildRef::hash(B256([0x5c; 32])))],
                    None => vec![],
                };
                let mut mutation = Mutation::new();
                let mut mask = 0u16;
                for (nibble, reference) in &touched {
                    mask |= 1 << nibble;
                    mutation.refs.push(*reference);
                }
                let patched = mutation
                    .patched_branch(arena, id, children, occupied, mask, 0)
                    .map(|(begin, end)| mutation.buffer[begin..end].to_vec());
                let (begin, end) = mutation
                    .written_branch(arena, id, children, mask, 0, Value::EMPTY, &HostCrypto, 0)
                    .unwrap();
                let written = mutation.buffer[begin..end].to_vec();
                match patched {
                    Some(patched) => {
                        assert_eq!(patched, written, "case {case}: {kinds:?}");
                        seen[2] += 1;
                    }
                    None => assert!(!shaped, "case {case}: shaped, not patched"),
                }
            }
        }
        // Branches out of the shape, in it, patched and rejected each came up.
        assert!(seen.iter().all(|count| *count > 100), "{seen:?}");
    }

    #[test]
    fn writes_sort_in_key_order_whatever_their_first_four_bytes() {
        let mut keys = Chunks::new();
        let mut staged = Vec::new();
        let mut stage = |key: Key| {
            let key = keys.push(key).unwrap();
            staged.push(Write {
                key,
                value: Value::EMPTY,
                maybe_same: false,
            });
        };
        // Secured keys alike in their first four bytes, or in all but the last.
        for (fourth, last) in [(9, 3), (9, 1), (8, 7), (9, 2), (0xff, 0), (9, 1)] {
            let mut bytes = [0x5a; 32];
            bytes[3] = fourth;
            bytes[31] = last;
            stage(Key::secured(B256(bytes)));
        }
        // Plain keys shorter than four bytes, some prefixes of others or ending in zeros.
        for bytes in [
            &[0x01, 0x00][..],
            &[0x01],
            &[0x01, 0x00, 0x00, 0x00, 0x02],
            &[0x01, 0x00, 0x00, 0x00],
            &[0x00],
            &[0x01, 0x00, 0x00, 0x00, 0x01],
        ] {
            stage(Key::plain(bytes).unwrap());
        }
        let mut order = Vec::new();
        assert_eq!(order_by_key(&mut order, &staged, &keys), Some(()));
        let sorted: Vec<Key> = order
            .iter()
            .map(|packed| *keys.get(staged[*packed as u32 as usize].key).unwrap())
            .collect();
        let mut expected: Vec<Key> = staged
            .iter()
            .map(|write| *keys.get(write.key).unwrap())
            .collect();
        expected.sort_by(key_order);
        assert_eq!(sorted, expected);
        let mut indices: Vec<u32> = order.iter().map(|packed| *packed as u32).collect();
        indices.sort_unstable();
        assert_eq!(indices, (0..staged.len() as u32).collect::<Vec<_>>());
        // A write whose key is missing fails the order.
        staged.push(Write {
            key: 1000,
            value: Value::EMPTY,
            maybe_same: false,
        });
        assert_eq!(order_by_key(&mut order, &staged, &keys), None);
    }

    #[test]
    fn written_values_round_trip_through_the_account_decoder() {
        let account = Account {
            nonce: U256::from_u64(0x0102),
            balance: U256::MAX,
            code_hash: B256([0x33; 32]),
        };
        let mut out = value_buffer();
        let capacity = out.capacity();
        encode_account(&account, &B256([0x44; 32]), &mut out);
        assert_eq!(out.len(), 2 + 3 + 33 + 33 + 33);
        assert_eq!(decode_account(&out), Some((account, B256([0x44; 32]))));
        encode_storage_value(&U256::from_u64(5), &mut out);
        assert_eq!(out, [0x05]);
        encode_storage_value(&U256::ZERO, &mut out);
        assert!(out.is_empty());
        encode_account(
            &Account {
                nonce: U256::MAX,
                ..account
            },
            &B256::ZERO,
            &mut out,
        );
        assert_eq!(out.len(), WRITTEN_MAX);
        assert_eq!(out.capacity(), capacity, "sized once for the longest value");
    }
}
