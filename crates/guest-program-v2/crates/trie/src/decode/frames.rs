//! The eager reference: the spec's node and depth rules at tests-zkevm@v21.0.7, ported from its
//! text (`incremental_mpt.py:_decode_witness_node`, `_decode_child_ref`, `compact_to_nibbles`,
//! `_resolve`, `_resolve_extension_child`, `_check_secured_path`), applied at every position
//! below a root at decode, as if every position were reached. The guest checks a node only when
//! an operation reaches it; [`Tries::resolve_all`] reaches every position, so its verdict must
//! be this one's, and [`check_views`] compares each node the arena then holds with this
//! decoder's own decode of its bytes. Test builds and `test-hooks` only.
//!
//! The spec resolves every position afresh. Here an entry is decoded once per depth it is
//! reached at in a secured trie (a set of (entry, depth, branch only)), since what lies below an
//! entry at one depth is checked the same way each time; in a plain trie the depth plays no
//! part.

use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use primitives::B256;
use primitives::rlp::{self, Decoder, Item};

use super::{DecodeError, Tries};
use crate::node::{Child, Malformed, Nibbles, NodeId, NodeKind, compact_to_nibbles};

/// `SECURED_TRIE_KEY_NIBBLES`: a secured trie's keys are keccak hashes.
const SECURED_TRIE_KEY_NIBBLES: usize = 64;

/// `_decode_child_ref`'s placeholder for a child reference.
#[derive(Clone, Copy)]
enum ChildRef<'a> {
    /// The empty string: no child.
    None,
    /// A 32-byte reference (`HashedNode`), and where it lies in its parent's encoding, when that
    /// fits the 16 bits [`Child::Placeholder`] keeps.
    Hashed(&'a [u8; 32], Option<u16>),
    /// An inline list (`EmbeddedNode`): its encoding, shorter than a hash.
    Embedded(&'a [u8]),
}

/// `_decode_witness_node`'s node, its children placeholders.
enum WitnessNode<'a> {
    /// An empty string, which only the entry `0x80` is, whose hash is the empty-trie root that no
    /// decode looks up.
    Empty,
    Leaf {
        path: Nibbles<'a>,
        value: &'a [u8],
    },
    Extension {
        path: Nibbles<'a>,
        child: ChildRef<'a>,
    },
    Branch {
        children: Box<[ChildRef<'a>; 16]>,
        value: &'a [u8],
    },
}

/// A position to resolve: the node's encoding, its depth in nibbles, and whether it must be a
/// branch (an extension's child).
struct Position<'a> {
    encoding: &'a [u8],
    depth: usize,
    branch_only: bool,
}

impl<'a> Tries<'a> {
    /// `decode_witness_to_mpt(node_db, root)`, then `_resolve` at every position below it: the
    /// verdict of checking every node at decode, which [`Tries::resolve_all`] must give.
    pub fn check_with_frames(&self, root: &B256) -> Result<(), DecodeError> {
        if *root == self.empty_root {
            return Ok(());
        }
        let (_, entry) = self
            .arena
            .index()
            .node_entry(root)
            .ok_or(DecodeError::MissingRoot)?;
        self.check_every_position(entry.bytes)
            .map_err(|Malformed| DecodeError::Malformed)
    }

    fn check_every_position(&self, root: &'a [u8]) -> Result<(), Malformed> {
        let secured = self.arena.secured();
        let mut seen = BTreeSet::new();
        let mut stack = vec![Position {
            encoding: root,
            depth: 0,
            branch_only: false,
        }];
        while let Some(position) = stack.pop() {
            let node = decode_witness_node(position.encoding)?;
            // "ExtensionNode child must be a BranchNode" (`_resolve_extension_child`).
            if position.branch_only && !matches!(node, WitnessNode::Branch { .. }) {
                return Err(Malformed);
            }
            if secured {
                check_secured_path(&node, position.depth)?;
            }
            let mut open = |child: ChildRef<'a>, depth: usize, branch_only: bool| {
                let encoding = match child {
                    ChildRef::None => return Ok(()),
                    ChildRef::Embedded(encoding) => encoding,
                    ChildRef::Hashed(hash, offset) => {
                        // "Witness is missing a trie node", when an operation reaches it. The
                        // guest keeps where the reference lies in 16 bits, and fails a reach of
                        // one past them (a plain trie's long path only).
                        let Some((at, entry)) = self.arena.index().node_in_place(hash) else {
                            return offset.map(|_| ()).ok_or(Malformed);
                        };
                        // "Hash reference points to a node short enough to embed".
                        if entry.bytes.len() < 32 {
                            return Err(Malformed);
                        }
                        if !seen.insert((at, if secured { depth } else { 0 }, branch_only)) {
                            return Ok(());
                        }
                        entry.bytes
                    }
                };
                stack.push(Position {
                    encoding,
                    depth,
                    branch_only,
                });
                Ok(())
            };
            match node {
                WitnessNode::Empty | WitnessNode::Leaf { .. } => {}
                WitnessNode::Extension { path, child } => {
                    open(child, position.depth + path.len(), true)?;
                }
                WitnessNode::Branch { children, .. } => {
                    for child in children.iter() {
                        open(*child, position.depth + 1, false)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// [`Tries::decode`], then a reach of every position below the root, each at its depth, as
    /// reads and writes reaching every key would: the verdict [`Tries::check_with_frames`] gives,
    /// and every node of the trie checked.
    pub fn resolve_all(&mut self, root: &B256) -> Result<Child, DecodeError> {
        let top = self.decode(root)?;
        let secured = self.arena.secured();
        let mut seen = BTreeSet::new();
        let mut stack = Vec::new();
        if let Child::Node(id) = top {
            stack.push((id, 0usize));
        }
        while let Some((id, depth)) = stack.pop() {
            if !seen.insert((id, if secured { depth } else { 0 })) {
                continue;
            }
            let node = self.arena.node(id).ok_or(DecodeError::Malformed)?;
            let mut reached = Vec::new();
            match node.kind {
                NodeKind::Leaf { .. } => {}
                NodeKind::Extension { path, .. } => {
                    let depth = depth + path.len();
                    reached.push((self.arena.reach_extension_child(id, depth), depth));
                }
                NodeKind::Branch { .. } => {
                    for nibble in 0..16 {
                        reached.push((self.arena.reach_child(id, nibble, depth + 1), depth + 1));
                    }
                }
            }
            for (child, depth) in reached {
                match child {
                    Ok(Child::Node(child)) => stack.push((child, depth)),
                    Ok(_) => {}
                    Err(Malformed) => {
                        self.poisoned = true;
                        return Err(DecodeError::Malformed);
                    }
                }
            }
        }
        Ok(top)
    }
}

/// Compares every node the arena of `tries` holds below `root`, through its views and without a
/// reach, with the reference's decode of the same bytes: the same kind, path, value and shape
/// bit, and children slot by slot (an empty slot, a reference to the same entry or left as a
/// placeholder at the same offset when the witness lacks it, an inline node of the same bytes).
/// Run after [`Tries::resolve_all`], which leaves no reference to a present entry unresolved. The
/// nodes compared, or the first difference.
pub fn check_views(tries: &Tries<'_>, root: Child) -> Result<usize, String> {
    let arena = tries.arena();
    let same_bytes =
        |a: &[u8], b: &[u8]| a.len() == b.len() && (a.is_empty() || a.as_ptr() == b.as_ptr());
    let mut seen = BTreeSet::new();
    let mut stack = vec![root];
    // A slot as the reference decodes it against the view's child: the child to walk, if any.
    let pair = |reference: ChildRef<'_>, view: Child| -> Result<Option<NodeId>, String> {
        match (reference, view) {
            (ChildRef::None, Child::Empty) => Ok(None),
            (ChildRef::Hashed(hash, _), Child::Node(id))
                if arena.entry_hash(id).is_some_and(|entry| entry.0 == *hash) =>
            {
                Ok(Some(id))
            }
            (ChildRef::Hashed(hash, offset), Child::Placeholder(at)) if offset == Some(at) => {
                match arena.index().node_in_place(hash) {
                    None => Ok(None),
                    Some(_) => Err(format!("a present reference left at {at}")),
                }
            }
            (ChildRef::Embedded(encoding), Child::Node(id))
                if arena
                    .encoding(id)
                    .is_some_and(|view| same_bytes(view, encoding)) =>
            {
                Ok(Some(id))
            }
            (_, view) => Err(format!("a slot differs: {view:?}")),
        }
    };
    while let Some(child) = stack.pop() {
        let Child::Node(id) = child else { continue };
        if !seen.insert(id) {
            continue;
        }
        let encoding = arena
            .encoding(id)
            .ok_or(format!("node {id} has no entry"))?;
        let view = arena
            .node(id)
            .ok_or(format!("node {id} was reached unchecked"))?;
        if !same_bytes(view.encoding, encoding) {
            return Err(format!("node {id}: the view's bytes are not its entry's"));
        }
        let reference = decode_witness_node(encoding)
            .map_err(|_| format!("node {id}: the reference rejects a node the arena holds"))?;
        match (reference, view.kind) {
            (
                WitnessNode::Leaf { path, value },
                NodeKind::Leaf {
                    path: view_path,
                    value: view_value,
                },
            ) if path == view_path && same_bytes(value, view_value) => {}
            (
                WitnessNode::Extension { path, child },
                NodeKind::Extension {
                    path: view_path,
                    child: view_child,
                },
            ) if path == view_path => {
                if let Some(child) =
                    pair(child, view_child).map_err(|why| format!("node {id}: {why}"))?
                {
                    stack.push(Child::Node(child));
                }
            }
            (
                WitnessNode::Branch { children, value },
                NodeKind::Branch {
                    children: slots,
                    value: view_value,
                    shaped,
                    mask,
                },
            ) => {
                let references = children
                    .iter()
                    .enumerate()
                    .filter(|(_, child)| matches!(child, ChildRef::Hashed(..)))
                    .fold(0u16, |mask, (nibble, _)| mask | 1 << nibble);
                let embedded = children
                    .iter()
                    .any(|child| matches!(child, ChildRef::Embedded(_)));
                if !same_bytes(value, view_value) || mask != references || shaped == embedded {
                    return Err(format!(
                        "node {id}: the branch's value, mask or shape differs"
                    ));
                }
                for (nibble, reference) in children.iter().enumerate() {
                    let view = arena
                        .child(slots, nibble as u8)
                        .ok_or(format!("node {id}: slot {nibble} unreadable"))?;
                    if let Some(child) =
                        pair(*reference, view).map_err(|why| format!("node {id}: {why}"))?
                    {
                        stack.push(Child::Node(child));
                    }
                }
            }
            (_, kind) => return Err(format!("node {id}: kinds differ, the view's {kind:?}")),
        }
    }
    Ok(seen.len())
}

/// `_decode_witness_node`: one strict RLP item, everything nested in it strict too, as
/// `rlp.decode` decodes it; an empty string is the empty node, and a list of 2 items is a leaf
/// or an extension, one of 17 a branch.
fn decode_witness_node(encoding: &[u8]) -> Result<WitnessNode<'_>, Malformed> {
    rlp::validate(encoding)?;
    let mut outer = Decoder::new(encoding);
    let item = outer.item()?;
    outer.finish()?;
    let payload = match item {
        Item::Bytes([]) => return Ok(WitnessNode::Empty),
        // "Expected empty node".
        Item::Bytes(_) => return Err(Malformed),
        Item::List(payload) => payload,
    };
    // Each item, its whole encoding and what follows it, up to one past 17.
    let mut items = Decoder::new(payload);
    let mut decoded = Vec::new();
    while !items.is_empty() && decoded.len() <= 17 {
        let (item, whole) = items.item_encoded()?;
        decoded.push((item, whole, items.remaining()));
    }
    match decoded.as_slice() {
        [(path, _, _), (second, whole, rest)] => {
            let Item::Bytes(compact) = path else {
                return Err(Malformed);
            };
            let (path, leaf) = compact_to_nibbles(compact).ok_or(Malformed)?;
            if leaf {
                let Item::Bytes(value) = second else {
                    return Err(Malformed);
                };
                return Ok(WitnessNode::Leaf { path, value });
            }
            // "ExtensionNode must have a non-empty path".
            if path.is_empty() {
                return Err(Malformed);
            }
            let child = decode_child_ref(encoding, *second, whole, rest)?;
            // "ExtensionNode child must be a BranchNode": not the empty string.
            if matches!(child, ChildRef::None) {
                return Err(Malformed);
            }
            Ok(WitnessNode::Extension { path, child })
        }
        items if items.len() == 17 => {
            let mut children = Box::new([ChildRef::None; 16]);
            for (child, (item, whole, rest)) in children.iter_mut().zip(items) {
                *child = decode_child_ref(encoding, *item, whole, rest)?;
            }
            // "BranchNode value must be a byte string".
            let Some((Item::Bytes(value), _, _)) = items.last() else {
                return Err(Malformed);
            };
            let occupied = children
                .iter()
                .filter(|child| !matches!(child, ChildRef::None))
                .count()
                + usize::from(!value.is_empty());
            // "BranchNode must have at least 2 occupied entries".
            if occupied < 2 {
                return Err(Malformed);
            }
            Ok(WitnessNode::Branch { children, value })
        }
        // "Invalid RLP node length".
        _ => Err(Malformed),
    }
}

/// `_decode_child_ref` of `item`, whose whole encoding is `whole` and which `rest` follows in
/// `parent`: an empty string is no child, 32 bytes a hash, and a list embedded in its parent
/// exactly when its encoding is shorter than a hash.
fn decode_child_ref<'a>(
    parent: &'a [u8],
    item: Item<'a>,
    whole: &'a [u8],
    rest: &'a [u8],
) -> Result<ChildRef<'a>, Malformed> {
    match item {
        Item::Bytes([]) => Ok(ChildRef::None),
        // "Unexpected child ref length".
        Item::Bytes(bytes) => {
            let hash = <&[u8; 32]>::try_from(bytes).map_err(|_| Malformed)?;
            let offset = match rest {
                [] => placeholder_offset(parent, bytes),
                _ => placeholder_offset_before(parent, rest),
            };
            Ok(ChildRef::Hashed(hash, offset.ok()))
        }
        // "Embedded node must be shorter than a hash".
        Item::List(_) if whole.len() < 32 => Ok(ChildRef::Embedded(whole)),
        Item::List(_) => Err(Malformed),
    }
}

/// `_check_secured_path`: at `depth` nibbles below the root, a leaf's path ends at nibble 64, an
/// extension's before it, and a branch lies above it with no value.
fn check_secured_path(node: &WitnessNode<'_>, depth: usize) -> Result<(), Malformed> {
    // `None`: the depth is past the key's end, where nothing fits.
    let remaining = SECURED_TRIE_KEY_NIBBLES.checked_sub(depth);
    let fits = match node {
        WitnessNode::Empty => true,
        WitnessNode::Leaf { path, .. } => remaining == Some(path.len()),
        WitnessNode::Extension { path, .. } => remaining.is_some_and(|left| path.len() < left),
        WitnessNode::Branch { value, .. } => {
            remaining.is_some_and(|left| left > 0) && value.is_empty()
        }
    };
    if fits { Ok(()) } else { Err(Malformed) }
}

/// Where `reference` lies in `parent`, the encoding that holds it: what
/// [`Child::Placeholder`] keeps.
#[inline(always)]
fn placeholder_offset(parent: &[u8], reference: &[u8]) -> Result<u16, Malformed> {
    let offset = (reference.as_ptr() as usize).checked_sub(parent.as_ptr() as usize);
    offset
        .and_then(|offset| u16::try_from(offset).ok())
        .ok_or(Malformed)
}

/// [`placeholder_offset`] of the 32-byte reference just before `rest`, a tail of `parent`, as a
/// node's items are of its encoding (a node is one exact item): from the lengths, with no
/// pointer compare. A `rest` too long for that wraps the subtraction, which then fails the `u16`
/// check as an offset too large does.
#[inline(always)]
fn placeholder_offset_before(parent: &[u8], rest: &[u8]) -> Result<u16, Malformed> {
    u16::try_from(parent.len().wrapping_sub(rest.len() + 32)).map_err(|_| Malformed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `_decode_witness_node`'s `rlp.decode` decodes every list nested in the node strictly: a
    /// branch or an extension whose inline child holds RLP that is not canonical (a wrapped single
    /// byte, a long string header for one byte) fails, and the canonical child decodes.
    #[test]
    fn a_node_decodes_everything_nested_in_it_strictly() {
        let short_list = |payload: Vec<u8>| {
            let mut node = vec![0xc0 + u8::try_from(payload.len()).unwrap()];
            node.extend(payload);
            node
        };
        for (inline, canonical) in [
            (vec![0xc2, 0x20, 0x01], true),
            (vec![0xc3, 0x81, 0x20, 0x01], false),
            (vec![0xc4, 0xb8, 0x01, 0xff, 0x01], false),
        ] {
            let mut slots = vec![vec![0x80]; 17];
            slots[0] = [vec![0xa0], vec![0x11; 32]].concat();
            slots[1] = inline.clone();
            let branch = short_list(slots.concat());
            let extension = short_list([vec![0x82, 0x00, 0x12], inline].concat());
            for node in [branch, extension] {
                assert_eq!(decode_witness_node(&node).is_ok(), canonical, "{node:02x?}");
            }
        }
    }

    #[test]
    fn a_placeholder_offset_is_where_the_reference_lies_within_u16() {
        let parent = vec![0u8; usize::from(u16::MAX) + 33];
        let at = |offset: usize| placeholder_offset(&parent, &parent[offset..offset + 32]).ok();
        assert_eq!(at(0), Some(0));
        assert_eq!(at(35), Some(35));
        assert_eq!(at(usize::from(u16::MAX)), Some(u16::MAX));
        assert_eq!(at(usize::from(u16::MAX) + 1), None);
        assert!(placeholder_offset(&parent[1..], &parent[..32]).is_err());
    }

    #[test]
    fn a_placeholder_offset_from_the_lengths_is_the_one_from_the_pointers() {
        let parent = vec![0u8; usize::from(u16::MAX) + 34];
        let before =
            |offset: usize| placeholder_offset_before(&parent, &parent[offset + 32..]).ok();
        for offset in [0, 1, 35, 500, usize::from(u16::MAX)] {
            let expected = placeholder_offset(&parent, &parent[offset..offset + 32]).ok();
            assert_eq!(before(offset), expected, "{offset}");
            assert_eq!(before(offset), u16::try_from(offset).ok());
        }
        assert_eq!(before(usize::from(u16::MAX) + 1), None);
        // A `rest` longer than the parent allows wraps and fails.
        assert!(placeholder_offset_before(&parent[..40], &parent[10..]).is_err());
        assert!(placeholder_offset_before(&parent[..31], &[]).is_err());
    }
}
