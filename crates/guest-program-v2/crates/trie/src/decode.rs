//! Trie decoding at the spec's decode points (`incremental_mpt.py:decode_witness_to_mpt`,
//! `_decode_witness_node`, `_decode_child_ref`, `_resolve`, `_resolve_extension_child`,
//! `_check_secured_path`, execution-specs at tests-zkevm@v21.0.7).
//!
//! Lazy, as the spec's `decode_witness_to_mpt` is: decoding a trie checks its root node alone,
//! and each node below is checked when a read, a write or a collapse first reaches it, at the
//! depth of that reach ([`Arena`]'s `reach_*`). A malformed node no operation reaches has no
//! effect. A node is a view on its witness entry's bytes: its check keeps only a summary, in its
//! entry, and each branch keeps a memo of the children its reaches resolved.

use crypto::Crypto;

use primitives::B256;

use crate::node::{Arena, Child, Malformed, Placeholder, ReadError};
use crate::post_state::{Dispatch, Key, Mutation, Taken};
use crate::root_builder::EMPTY_TRIE_ROOT;
use crate::state::StateError;
use crate::witness::WitnessIndex;

#[cfg(any(test, feature = "test-hooks"))]
mod frames;

#[cfg(any(test, feature = "test-hooks"))]
pub use frames::check_views;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The root is not the empty-trie root and the witness has no node for it
    /// (`node_db[root_hash]`).
    MissingRoot,
    /// A node an operation reached breaks the RLP, the node rules or the depth rules.
    Malformed,
}

/// What a trie's keys are (`IncrementalMPT.secured`), fixed for a [`Tries`]' lifetime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrieKind {
    /// Keys are keccak hashes of 64 nibbles: every path ends at nibble 64 and no branch holds a
    /// value (`_check_secured_path`). The guest's state and storage tries.
    Secured,
    /// Keys of any length, and no depth rule.
    Plain,
}

/// The witness index and the tries decoded from it, which the arena holds together.
pub struct Tries<'a> {
    arena: Arena<'a>,
    /// A reach found a malformed node: the input is already false, and every later decode
    /// fails.
    poisoned: bool,
    /// [`EMPTY_TRIE_ROOT`], which every decode and storage read compares with. The constant's
    /// own address takes an `auipc` and an `addi` whose low part, and so ZisK's op for it,
    /// changes with where the code and the data land; this copy's is one `addi` from the
    /// struct's.
    pub(crate) empty_root: B256,
}

impl<'a> Tries<'a> {
    pub fn new(index: WitnessIndex<'a>, kind: TrieKind) -> Self {
        Self {
            arena: Arena::over(index, kind == TrieKind::Secured),
            poisoned: false,
            empty_root: EMPTY_TRIE_ROOT,
        }
    }

    pub fn index(&self) -> &WitnessIndex<'a> {
        self.arena.index()
    }

    pub fn arena(&self) -> &Arena<'a> {
        &self.arena
    }

    pub(crate) fn arena_mut(&mut self) -> &mut Arena<'a> {
        &mut self.arena
    }

    /// `decode_witness_to_mpt(node_db, root)` and the root's `_resolve(root, 0)`: the root of the
    /// trie, [`Child::Empty`] for the empty-trie root, which needs no witness node.
    pub fn decode(&mut self, root: &B256) -> Result<Child, DecodeError> {
        if self.poisoned {
            return Err(DecodeError::Malformed);
        }
        if *root == self.empty_root {
            return Ok(Child::Empty);
        }
        match self.arena.root(root) {
            Ok(Some(child)) => Ok(child),
            Ok(None) => Err(DecodeError::MissingRoot),
            Err(Malformed) => {
                self.poisoned = true;
                Err(DecodeError::Malformed)
            }
        }
    }

    /// `mpt_get` on a decoded trie, each node on the path checked as it is reached.
    pub fn get(&mut self, root: Child, key: &[u8]) -> Result<Option<&'a [u8]>, Placeholder> {
        self.read(root, key).map_err(|_| Placeholder)
    }

    /// [`Tries::get`], telling a missing node from a malformed one.
    pub fn read(&mut self, root: Child, key: &[u8]) -> Result<Option<&'a [u8]>, ReadError> {
        let read = self.arena.get(root, key);
        if read == Err(ReadError::Malformed) {
            self.poisoned = true;
        }
        read
    }

    /// `decode_witness_to_mpt(node_db, root)`, then `mpt_set(trie, key, value)` for each
    /// write in order (an empty value deletes), then `mpt_root`: what the post-state root does
    /// to each trie (`post_state`). A secured trie hashes each key; a plain one takes keys of at
    /// most 32 bytes. A value is at most 134 bytes, an account's encoding.
    pub fn root_after_writes<C: Crypto>(
        &mut self,
        root: &B256,
        secured: bool,
        writes: &[(&[u8], &[u8])],
        crypto: &C,
    ) -> Result<B256, StateError> {
        self.root_after_dispatched_writes(root, secured, writes, crypto, Dispatch::Auto)
            .0
    }

    /// [`Tries::root_after_writes`] on the path `dispatch` asks for, and the path taken.
    #[cfg(feature = "test-hooks")]
    pub fn root_after_writes_with<C: Crypto>(
        &mut self,
        root: &B256,
        secured: bool,
        writes: &[(&[u8], &[u8])],
        crypto: &C,
        dispatch: Dispatch,
    ) -> (Result<B256, StateError>, Taken) {
        self.root_after_dispatched_writes(root, secured, writes, crypto, dispatch)
    }

    /// [`Tries::root_after_writes_with`] without the post-state's lean pass, the general walk
    /// alone: the reference the tests compare the lean pass with.
    #[cfg(feature = "test-hooks")]
    pub fn root_after_writes_general<C: Crypto>(
        &mut self,
        root: &B256,
        secured: bool,
        writes: &[(&[u8], &[u8])],
        crypto: &C,
        dispatch: Dispatch,
    ) -> (Result<B256, StateError>, Taken) {
        self.root_after_writes_in(
            Mutation::new().without_lean(),
            root,
            secured,
            writes,
            crypto,
            dispatch,
        )
    }

    fn root_after_dispatched_writes<C: Crypto>(
        &mut self,
        root: &B256,
        secured: bool,
        writes: &[(&[u8], &[u8])],
        crypto: &C,
        dispatch: Dispatch,
    ) -> (Result<B256, StateError>, Taken) {
        self.root_after_writes_in(Mutation::new(), root, secured, writes, crypto, dispatch)
    }

    fn root_after_writes_in<C: Crypto>(
        &mut self,
        mut mutation: Mutation<'a>,
        root: &B256,
        secured: bool,
        writes: &[(&[u8], &[u8])],
        crypto: &C,
        dispatch: Dispatch,
    ) -> (Result<B256, StateError>, Taken) {
        let decoded = match self.decode(root) {
            Ok(decoded) => decoded,
            Err(DecodeError::MissingRoot) => {
                return (Err(StateError::MissingStorageRoot), Taken::Sequential);
            }
            Err(DecodeError::Malformed) => {
                return (Err(StateError::MalformedNode), Taken::Sequential);
            }
        };
        for (key, value) in writes {
            let key = if secured {
                Key::secured(crypto.keccak256(key))
            } else {
                match Key::plain(key) {
                    Some(key) => key,
                    None => return (Err(StateError::MalformedNode), Taken::Sequential),
                }
            };
            if let Err(error) = mutation.stage(&key, value, true) {
                return (Err(error), Taken::Sequential);
            }
        }
        mutation.staged_root(&mut self.arena, decoded, dispatch, crypto)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::NodeKind;
    use crypto::{Crypto, HostCrypto};
    use primitives::rlp::{write_bytes, write_list_header};

    /// An RLP list of already encoded items.
    fn list(items: &[Vec<u8>]) -> Vec<u8> {
        let payload: usize = items.iter().map(Vec::len).sum();
        let mut out = Vec::new();
        write_list_header(&mut out, payload);
        items.iter().for_each(|item| out.extend(item));
        out
    }

    fn string(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        write_bytes(&mut out, bytes);
        out
    }

    /// `root` over `entries` with every position reached ([`Tries::resolve_all`]), the verdict
    /// of the node rules wherever they lie.
    fn decode(entries: &[Vec<u8>], root: &[u8]) -> Result<Child, DecodeError> {
        let refs: Vec<&[u8]> = entries.iter().map(Vec::as_slice).collect();
        let index = WitnessIndex::build(refs.iter().copied(), [].iter().copied(), &HostCrypto);
        let mut tries = Tries::new(index, TrieKind::Plain);
        tries.resolve_all(&HostCrypto.keccak256(root))
    }

    fn leaf(path: &[u8], value: &[u8]) -> Vec<u8> {
        list(&[string(path), string(value)])
    }

    fn tries_of(entries: &[Vec<u8>]) -> Tries<'_> {
        tries_of_kind(entries, TrieKind::Plain)
    }

    fn tries_of_kind(entries: &[Vec<u8>], kind: TrieKind) -> Tries<'_> {
        let index = WitnessIndex::build(
            entries.iter().map(Vec::as_slice),
            [].iter().copied(),
            &HostCrypto,
        );
        Tries::new(index, kind)
    }

    #[test]
    fn a_branch_needs_two_occupied_entries_wherever_they_lie() {
        let empty = string(b"");
        let reference = |node: &[u8]| string(&HostCrypto.keccak256(node).0);
        let held = [leaf(&[0x20, 0x01], &[1; 40]), leaf(&[0x20, 0x02], &[2; 40])];
        let inline = leaf(&[0x20], b"x");
        // The witness entry `0x80`: a reference to it counts, and fails as a reference to an
        // entry shorter than a hash (`_resolve`), which a held leaf in its place passes.
        let empty_entry = vec![0x80];
        let absent = |tag: u8| string(&HostCrypto.keccak256(&[0xee, tag]).0);
        let branch = |slots: &[(usize, &Vec<u8>)], value: Vec<u8>| {
            let mut items = vec![empty.clone(); 17];
            for (slot, item) in slots {
                items[*slot] = (*item).clone();
            }
            items[16] = value;
            list(&items)
        };
        let (first, last) = (reference(&held[0]), reference(&held[1]));
        let to_empty = reference(&empty_entry);
        let (absent_a, absent_b) = (absent(1), absent(2));
        let empty_list = list(&[]);
        let cases: [(&str, Vec<Vec<u8>>, bool); 12] = [
            (
                "the first and the last slot",
                vec![branch(&[(0, &first), (15, &last)], empty.clone())],
                true,
            ),
            (
                "the last slot alone",
                vec![branch(&[(15, &last)], empty.clone())],
                false,
            ),
            (
                "the first slot alone",
                vec![branch(&[(0, &first)], empty.clone())],
                false,
            ),
            (
                "one slot and a value",
                vec![branch(&[(0, &first)], string(b"v"))],
                true,
            ),
            (
                "one slot and a list as the value",
                vec![branch(&[(7, &first)], list(&[string(b"v")]))],
                false,
            ),
            (
                "a placeholder and a slot",
                vec![branch(&[(3, &absent_a), (15, &last)], empty.clone())],
                true,
            ),
            (
                "two placeholders",
                vec![branch(&[(14, &absent_a), (15, &absent_b)], empty.clone())],
                true,
            ),
            (
                "an inline leaf and the entry 0x80, decoded there",
                vec![branch(&[(0, &to_empty), (9, &inline)], empty.clone())],
                false,
            ),
            (
                "an inline leaf and the entry 0x80, decoded before",
                vec![
                    branch(&[(0, &to_empty), (1, &first), (2, &last)], empty.clone()),
                    branch(&[(0, &to_empty), (9, &inline)], empty.clone()),
                ],
                false,
            ),
            (
                "an inline leaf and a held leaf, the 0x80 cases' control",
                vec![branch(&[(0, &first), (9, &inline)], empty.clone())],
                true,
            ),
            (
                "the entry 0x80 alone, with two held leaves",
                vec![branch(
                    &[(0, &to_empty), (1, &first), (2, &last)],
                    empty.clone(),
                )],
                false,
            ),
            // `c0` counts toward occupancy, then fails as a list of no items.
            (
                "an inline empty list and a held leaf",
                vec![branch(&[(0, &empty_list), (1, &first)], empty.clone())],
                false,
            ),
        ];
        for (name, roots, decodes) in cases {
            let mut entries = held.to_vec();
            entries.push(empty_entry.clone());
            entries.extend(roots.iter().cloned());
            let roots: Vec<&[u8]> = roots.iter().map(Vec::as_slice).collect();
            let results = decoders_agree(&entries, &roots, TrieKind::Plain);
            assert_eq!(results.last().unwrap().is_ok(), decodes, "{name}");
        }
    }

    #[test]
    fn the_empty_trie_root_needs_no_witness_node() {
        let index = WitnessIndex::build([].iter().copied(), [].iter().copied(), &HostCrypto);
        let mut tries = Tries::new(index, TrieKind::Plain);
        assert_eq!(tries.decode(&EMPTY_TRIE_ROOT), Ok(Child::Empty));
        assert_eq!(tries.decode(&B256([1; 32])), Err(DecodeError::MissingRoot));
    }

    #[test]
    fn the_empty_trie_root_is_decided_before_the_index_is_asked() {
        // `0x80`, the empty string, hashes to the empty-trie root, so the index holds an entry
        // for it; the decode must return before it ever looks that entry up.
        let entries = [vec![0x80]];
        let mut tries = tries_of(&entries);
        assert_eq!(tries.empty_root, EMPTY_TRIE_ROOT);
        assert_eq!(tries.decode(&EMPTY_TRIE_ROOT), Ok(Child::Empty));
        let (_, entry) = tries.index().node_entry(&EMPTY_TRIE_ROOT).unwrap();
        assert_eq!(entry.summary, 0);
    }

    #[test]
    fn a_leaf_root_decodes_and_reads() {
        let root = leaf(&[0x20, 0xab], b"value");
        let entries = [root.clone()];
        let refs: Vec<&[u8]> = entries.iter().map(Vec::as_slice).collect();
        let index = WitnessIndex::build(refs.iter().copied(), [].iter().copied(), &HostCrypto);
        let mut tries = Tries::new(index, TrieKind::Plain);
        let decoded = tries.decode(&HostCrypto.keccak256(&root)).unwrap();
        assert_eq!(tries.get(decoded, &[0xab]), Ok(Some(&b"value"[..])));
        assert_eq!(tries.get(decoded, &[0xac]), Ok(None));
        // Checked once: the second decode reads the summary.
        assert_eq!(tries.decode(&HostCrypto.keccak256(&root)), Ok(decoded));
    }

    #[test]
    fn a_branch_fills_each_slot_with_its_child_whatever_the_slots_around_it() {
        // Slot kinds: an empty string, a reference the witness lacks, a reference to a leaf it
        // holds, and an inline leaf, in 300 orders from a fixed generator.
        let held = leaf(&[0x20, 0x01], &[1; 40]);
        let inline = leaf(&[0x20], b"x");
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) as usize
        };
        for case in 0..300 {
            let kinds: Vec<usize> = (0..16).map(|_| next() % 4).collect();
            let mut items: Vec<Vec<u8>> = kinds
                .iter()
                .enumerate()
                .map(|(slot, kind)| match kind {
                    0 => string(b""),
                    1 => string(&HostCrypto.keccak256(&[0xee, case as u8, slot as u8]).0),
                    2 => string(&HostCrypto.keccak256(&held).0),
                    _ => inline.clone(),
                })
                .collect();
            items.push(string(b""));
            let root = list(&items);
            let entries = [held.clone(), root.clone()];
            let occupied = kinds.iter().filter(|kind| **kind != 0).count();
            {
                let mut tries = tries_of(&entries);
                let decoded = tries.resolve_all(&HostCrypto.keccak256(&root));
                if occupied < 2 {
                    assert_eq!(decoded, Err(DecodeError::Malformed), "case {case}");
                    continue;
                }
                let Ok(Child::Node(id)) = decoded else {
                    panic!("case {case}: a branch, got {decoded:?}");
                };
                let node = tries.arena().node(id).unwrap();
                let NodeKind::Branch { children, .. } = node.kind else {
                    panic!("case {case}: a branch");
                };
                for (slot, (kind, child)) in kinds
                    .iter()
                    .zip(tries.arena().children(children).unwrap())
                    .enumerate()
                {
                    let expected = match (kind, child) {
                        (0, Child::Empty) => true,
                        (1, Child::Placeholder(offset)) => {
                            node.placeholder_hash(offset)
                                == Some(HostCrypto.keccak256(&[0xee, case as u8, slot as u8]))
                        }
                        (2 | 3, Child::Node(_)) => true,
                        _ => false,
                    };
                    assert!(expected, "case {case}, slot {slot}: {child:?}");
                }
            }
        }
    }

    #[test]
    fn a_two_item_node_reads_its_items_whatever_their_headers() {
        // A leaf whose path is 32 bytes (`0xa0` and its bytes): 63 nibbles, a leaf one level down.
        let mut compact = vec![0x3a];
        compact.extend_from_slice(&[0x5a; 31]);
        let long_path = leaf(&compact, b"long");
        let index = WitnessIndex::build(
            [long_path.as_slice()].into_iter(),
            [].iter().copied(),
            &HostCrypto,
        );
        let mut tries = Tries::new(index, TrieKind::Plain);
        let Child::Node(id) = tries.decode(&HostCrypto.keccak256(&long_path)).unwrap() else {
            panic!("a leaf node");
        };
        let NodeKind::Leaf { path, value } = tries.arena().node(id).unwrap().kind else {
            panic!("a leaf");
        };
        assert_eq!(
            (path.len(), path.get(0), path.get(62)),
            (63, Some(0xa), Some(0xa))
        );
        assert_eq!(value, b"long");
        // An empty value (`0x80`) decodes; the account or slot decode fails it later.
        let empty_value = list(&[string(&[0x20, 0xab]), string(b"")]);
        let index = WitnessIndex::build(
            [empty_value.as_slice()].into_iter(),
            [].iter().copied(),
            &HostCrypto,
        );
        let mut tries = Tries::new(index, TrieKind::Plain);
        let root = tries.decode(&HostCrypto.keccak256(&empty_value)).unwrap();
        assert_eq!(tries.get(root, &[0xab]), Ok(Some(&b""[..])));
        // An extension with a 32-byte path to a placeholder, its child the second item.
        let mut compact = vec![0x1a];
        compact.extend_from_slice(&[0x5a; 31]);
        let absent = HostCrypto.keccak256(&[0xee, 0x01]);
        let extension = list(&[string(&compact), string(&absent.0)]);
        let index = WitnessIndex::build(
            [extension.as_slice()].into_iter(),
            [].iter().copied(),
            &HostCrypto,
        );
        let mut tries = Tries::new(index, TrieKind::Plain);
        let Child::Node(id) = tries.decode(&HostCrypto.keccak256(&extension)).unwrap() else {
            panic!("an extension node");
        };
        let node = tries.arena().node(id).unwrap();
        let NodeKind::Extension {
            path,
            child: Child::Placeholder(offset),
        } = node.kind
        else {
            panic!("an extension to a placeholder");
        };
        assert_eq!(path.len(), 63);
        assert_eq!(node.placeholder_hash(offset), Some(absent));
        // A 32-byte string header with fewer bytes behind it than it announces.
        let mut truncated = vec![0xc0 + 2 + 1 + 10, 0x82, 0x20, 0xab, 0xa0];
        truncated.extend_from_slice(&[7; 10]);
        for (name, node) in [
            ("no items", list(&[])),
            ("one item", list(&[string(&[0x20, 0xab])])),
            ("a list as the path", list(&[list(&[]), string(b"v")])),
            ("an empty path", list(&[string(b""), string(b"v")])),
            (
                "an empty path and an empty value",
                list(&[string(b""), string(b"")]),
            ),
            ("a truncated 32-byte value", truncated),
        ] {
            assert_eq!(
                decode(core::slice::from_ref(&node), &node),
                Err(DecodeError::Malformed),
                "{name}"
            );
        }
    }

    #[test]
    fn shape_rules_reject_what_the_spec_rejects() {
        let empty = string(b"");
        let mut branch_one = vec![empty.clone(); 17];
        branch_one[0] = leaf(&[0x20], b"x");
        let one_entry = list(&branch_one);
        let three_items = list(&[string(&[1]), string(&[2]), string(&[3])]);
        let extension_to_leaf = list(&[string(&[0x11]), leaf(&[0x20], b"x")]);
        let empty_extension_child = list(&[string(&[0x11]), empty.clone()]);
        let short_child = list(&[string(&[0x11]), string(&[1])]);
        let mut two = vec![empty.clone(); 17];
        two[0] = leaf(&[0x20], b"x");
        two[1] = leaf(&[0x20], b"y");
        let empty_path_extension = list(&[string(&[0x00]), list(&two)]);
        for (name, node) in [
            ("malformed rlp", vec![0xc1]),
            ("non-empty string", string(&[1])),
            ("one-entry branch", one_entry),
            ("3 items", three_items),
            ("extension to a leaf", extension_to_leaf),
            ("extension with an empty child", empty_extension_child),
            ("1-byte child reference", short_child),
            ("empty extension path", empty_path_extension),
            ("empty path string", list(&[string(b""), string(b"v")])),
            ("leaf value list", list(&[string(&[0x20]), list(&[])])),
            ("a list as the 17th item", {
                let mut items = two.clone();
                items[16] = list(&[]);
                list(&items)
            }),
            ("a slot's inline node of 32 bytes", {
                let mut items = two.clone();
                items[2] = leaf(&[0x20], &[7; 29]);
                assert_eq!(items[2].len(), 32);
                list(&items)
            }),
            (
                "an extension's inline branch of 32 bytes",
                list(&[string(&[0x11]), list(&inline_branch(32))]),
            ),
            ("an inline empty list in a slot", {
                let mut items = two.clone();
                items[2] = list(&[]);
                list(&items)
            }),
            (
                "an extension's inline empty list",
                list(&[string(&[0x11]), list(&[])]),
            ),
        ] {
            assert_eq!(
                decode(core::slice::from_ref(&node), &node),
                Err(DecodeError::Malformed),
                "{name}"
            );
        }
        assert!(decode(&[list(&two)], &list(&two)).is_ok());
        // The controls: inline nodes of 31 bytes, in a slot and as an extension's branch.
        let mut items = two.clone();
        items[2] = leaf(&[0x20], &[7; 28]);
        assert_eq!(items[2].len(), 31);
        assert!(decode(&[list(&items)], &list(&items)).is_ok());
        let extension = list(&[string(&[0x11]), list(&inline_branch(31))]);
        assert!(decode(core::slice::from_ref(&extension), &extension).is_ok());
    }

    /// The items of a branch of two inline leaves whose encoding is `len` bytes, 24 to 55.
    fn inline_branch(len: usize) -> Vec<Vec<u8>> {
        let mut items = vec![string(b""); 17];
        items[0] = leaf(&[0x20], b"x");
        items[1] = leaf(&[0x20], &vec![7; len - 22]);
        assert_eq!(list(&items).len(), len);
        items
    }

    #[test]
    fn a_list_of_three_items_or_more_is_malformed_unless_it_has_seventeen() {
        let empty = string(b"");
        let mut two = vec![empty.clone(); 17];
        two[0] = leaf(&[0x20], b"x");
        two[1] = leaf(&[0x20], b"y");
        assert!(decode(&[list(&two)], &list(&two)).is_ok());
        // Two children first, so the branch path decodes them before it runs out or over.
        for len in [3, 4, 16, 18, 19, 40] {
            let mut items = two.clone();
            items.resize(len, empty.clone());
            let node = list(&items);
            assert_eq!(
                decode(core::slice::from_ref(&node), &node),
                Err(DecodeError::Malformed),
                "{len} items"
            );
        }
        // A non-canonical header past the third item, in a child slot and as the value: only
        // the branch's own parse reads it now.
        for at in [5, 16] {
            let mut items = two.clone();
            items[at] = vec![0xb8, 0x01, 0x05];
            let node = list(&items);
            assert_eq!(
                decode(core::slice::from_ref(&node), &node),
                Err(DecodeError::Malformed),
                "bad header at {at}"
            );
        }
    }

    /// The guest and the eager reference on `root` over `entries`: the result, on which they
    /// must agree, and when it decodes, every node's view the reference's decode of its bytes.
    fn walk_agrees(entries: &[Vec<u8>], root: &[u8]) -> Result<Child, DecodeError> {
        decoders_agree(entries, &[root], TrieKind::Plain)
            .pop()
            .unwrap()
    }

    /// The guest reaching every position ([`Tries::resolve_all`]) and the eager reference
    /// ([`Tries::check_with_frames`]), on each of `roots` of `kind` in turn over `entries`, until
    /// one fails: the guest's results, on whose verdicts both must agree, and while all decode,
    /// every node of the guest's arena its views the reference's decode of its bytes
    /// ([`check_views`]).
    fn decoders_agree(
        entries: &[Vec<u8>],
        roots: &[&[u8]],
        kind: TrieKind,
    ) -> Vec<Result<Child, DecodeError>> {
        decoders_agree_on(entries, roots, kind, "")
    }

    /// [`decoders_agree`], `case` naming the case in a failure.
    fn decoders_agree_on(
        entries: &[Vec<u8>],
        roots: &[&[u8]],
        kind: TrieKind,
        case: &str,
    ) -> Vec<Result<Child, DecodeError>> {
        let mut guest = tries_of_kind(entries, kind);
        let reference = tries_of_kind(entries, kind);
        let mut results = Vec::new();
        for root in roots {
            let hash = HostCrypto.keccak256(root);
            let (new, old) = (guest.resolve_all(&hash), reference.check_with_frames(&hash));
            assert_eq!(
                new.map(|_| ()),
                old,
                "{case}: guest {new:?}, reference {old:?}"
            );
            results.push(new);
            let Ok(new) = new else {
                break;
            };
            if let Err(difference) = check_views(&guest, new) {
                panic!("{case}: {difference}");
            }
        }
        results
    }

    #[test]
    fn a_placeholder_lies_within_16_bits_on_both_decoders() {
        // An inline node is under 32 bytes and a branch's slots come before its value, so only a
        // long path puts a reference this far: a plain extension's, its child absent.
        let absent = HostCrypto.keccak256(&[0xee, 0x01]);
        let reference_at = |target: usize| {
            (target - 20..target)
                .map(|len| {
                    let mut path = vec![0x00];
                    path.extend(vec![0x5a; len]);
                    list(&[string(&path), string(&absent.0)])
                })
                .find(|node| node.windows(32).position(|bytes| bytes == absent.0) == Some(target))
                .unwrap()
        };
        for (target, decodes) in [(usize::from(u16::MAX), true), (1 << 16, false)] {
            let node = reference_at(target);
            let entries = [node.clone()];
            assert_eq!(walk_agrees(&entries, &node).is_ok(), decodes, "{target}");
            if !decodes {
                continue;
            }
            let mut tries = tries_of(&entries);
            let Ok(Child::Node(id)) = tries.decode(&HostCrypto.keccak256(&node)) else {
                panic!("{target}: an extension");
            };
            let extension = tries.arena().node(id).unwrap();
            let NodeKind::Extension {
                child: Child::Placeholder(offset),
                ..
            } = extension.kind
            else {
                panic!("an extension to a placeholder");
            };
            assert_eq!(usize::from(offset), target);
            assert_eq!(extension.placeholder_hash(offset), Some(absent));
        }
    }

    #[test]
    fn a_node_reads_its_list_header_strictly_and_its_first_item_whatever_it_is() {
        let reference = |node: &[u8]| string(&HostCrypto.keccak256(node).0);
        let held = leaf(&[0x20, 0x01], &[1; 40]);
        let other = leaf(&[0x20, 0x02], &[2; 40]);
        // A leaf and an extension whose compact paths are 32 bytes: their first item reads as
        // a branch's 32-byte reference would.
        let mut long_path = vec![0x31];
        long_path.extend([0xab; 31]);
        let long_leaf = leaf(&long_path, &[3; 40]);
        let mut long_extension_path = vec![0x11];
        long_extension_path.extend([0xcd; 31]);
        let pair = branch(
            &[(0, reference(&held)), (1, reference(&other))],
            string(b""),
        );
        let long_extension = list(&[string(&long_extension_path), reference(&pair)]);
        // Branches whose first slot is empty, a reference, or an inline node, and one under a
        // long list header.
        let empty_first = branch(
            &[(1, reference(&held)), (2, reference(&other))],
            string(b""),
        );
        let inline_first = branch(
            &[(0, leaf(&[0x30], b"x")), (1, reference(&held))],
            string(b""),
        );
        let long_value = branch(
            &[(0, reference(&held)), (1, reference(&other))],
            string(&[7; 300]),
        );
        assert_eq!(long_value[0], 0xf9);
        let entries = vec![held.clone(), other.clone(), pair.clone()];
        for (name, node) in [
            ("a leaf with a 32-byte path", &long_leaf),
            ("an extension with a 32-byte path", &long_extension),
            ("a branch whose first slot is a reference", &pair),
            ("a branch whose first slot is empty", &empty_first),
            ("a branch whose first slot is inline", &inline_first),
            ("a branch under a two-byte list length", &long_value),
        ] {
            let mut all = entries.clone();
            all.push(node.clone());
            assert!(walk_agrees(&all, node).is_ok(), "{name}");
        }
        // Headers strict RLP rejects: a long form for a short list, a length with a leading
        // zero, a length that runs past the node or stops short of it.
        let payload = &pair[2..];
        assert_eq!(pair[0..2], [0xf8, payload.len() as u8]);
        let mut non_minimal = vec![0xf9, 0x00, payload.len() as u8];
        non_minimal.extend(payload);
        let small = leaf(&[0x20, 0x01], b"vv");
        assert!(small[0] < 0xf8);
        let mut long_form = vec![0xf8, small.len() as u8 - 1];
        long_form.extend(&small[1..]);
        let short = &empty_first[2..];
        let mut short_form = vec![0xc0 + 50];
        short_form.extend(&short[..50]);
        let mut trailing = pair.clone();
        trailing.push(0x80);
        let mut cut = pair.clone();
        cut.pop();
        for (name, node) in [
            ("a two-byte length with a leading zero", &non_minimal),
            ("a short list in the long form", &long_form),
            ("a short list that stops short of its slots", &short_form),
            ("a byte past the list", &trailing),
            ("a list cut short", &cut),
        ] {
            let mut all = entries.clone();
            all.push(node.clone());
            assert!(walk_agrees(&all, node).is_err(), "{name}");
        }
    }

    /// The spec's decode is lazy: a malformed node fails only the operation that reaches it, and
    /// the input is then false, so every later decode fails too (`decode_witness_to_mpt`).
    #[test]
    fn a_malformed_node_fails_the_read_that_reaches_it_and_every_later_decode() {
        // Slot 15 holds a leaf of path [0, 0, 1], slot 0 a leaf whose value is a list.
        let held = leaf(&[0x30, 0x01], &[1; 40]);
        let malformed = list(&[string(&[0x20, 0xab]), list(&[string(&[7; 40])])]);
        let mut items = vec![string(b""); 17];
        items[0] = string(&HostCrypto.keccak256(&malformed).0);
        items[15] = string(&HostCrypto.keccak256(&held).0);
        let root = list(&items);
        let other = leaf(&[0x20, 0x02], &[2; 40]);
        let entries = vec![held.clone(), malformed, root.clone(), other.clone()];
        let mut tries = tries_of(&entries);
        let decode = |tries: &mut Tries, node: &[u8]| tries.decode(&HostCrypto.keccak256(node));
        // The root decodes, and a read that does not reach slot 0 reads.
        let top = decode(&mut tries, &root).unwrap();
        assert_eq!(tries.read(top, &[0xf0, 0x01]), Ok(Some(&[1u8; 40][..])));
        assert_eq!(tries.read(top, &[0x70]), Ok(None));
        assert!(decode(&mut tries, &held).is_ok());
        // The read that reaches it fails, and every decode after it.
        assert_eq!(tries.read(top, &[0x0a, 0xb0]), Err(ReadError::Malformed));
        assert_eq!(decode(&mut tries, &root), Err(DecodeError::Malformed));
        assert_eq!(decode(&mut tries, &held), Err(DecodeError::Malformed));
        assert_eq!(decode(&mut tries, &other), Err(DecodeError::Malformed));
        assert_eq!(tries.decode(&EMPTY_TRIE_ROOT), Err(DecodeError::Malformed));
        // Reaching every position fails the same way.
        let mut eager = tries_of(&entries);
        assert_eq!(
            eager.resolve_all(&HostCrypto.keccak256(&root)),
            Err(DecodeError::Malformed)
        );
        assert_eq!(decode(&mut eager, &other), Err(DecodeError::Malformed));
        // Without the failure, both decode.
        let mut fresh = tries_of(&entries);
        assert!(decode(&mut fresh, &held).is_ok());
        assert!(decode(&mut fresh, &other).is_ok());
    }

    /// The node rules of a child an operation reaches run at that reach, not at its parent's
    /// decode: an extension's inline leaf (not a branch), a slot's inline list of no items, and a
    /// reference to the entry `0x80` each fail the read through them and nothing before it.
    #[test]
    fn a_child_breaks_the_rules_only_when_an_operation_reaches_it() {
        let held = leaf(&[0x30, 0x01], &[1; 40]);
        let empty_entry = vec![0x80];
        let reference = |node: &[u8]| string(&HostCrypto.keccak256(node).0);
        let cases: [(&str, Vec<u8>); 3] = [
            (
                "an extension's inline leaf",
                list(&[string(&[0x00, 0x12]), leaf(&[0x20], b"x")]),
            ),
            ("a slot's inline list of no items", {
                let mut items = vec![string(b""); 17];
                items[1] = list(&[]);
                items[15] = reference(&held);
                list(&items)
            }),
            ("a slot's reference to the entry 0x80", {
                let mut items = vec![string(b""); 17];
                items[1] = reference(&empty_entry);
                items[15] = reference(&held);
                list(&items)
            }),
        ];
        for (name, root) in cases {
            let entries = vec![held.clone(), empty_entry.clone(), root.clone()];
            let mut tries = tries_of(&entries);
            let top = tries.decode(&HostCrypto.keccak256(&root)).unwrap();
            assert!(tries.read(top, &[0xf0, 0x01]).is_ok(), "{name}");
            assert_eq!(
                tries.read(top, &[0x12, 0x00]),
                Err(ReadError::Malformed),
                "{name}"
            );
            assert_eq!(
                walk_agrees(&entries, &root),
                Err(DecodeError::Malformed),
                "{name}"
            );
        }
    }

    /// A minimal case of a lazy read: a plain trie whose root, one short branch, holds
    /// inline leaves in slots 1 and 7 and the list `c3 81 46 01` (`81 46` wraps a single byte) in
    /// slot 15. The spec's `rlp.decode` of the root rejects it at the trie's first operation: the
    /// read of key `1a` (slot 1's leaf, 07) fails, and so does the write set `8b: 7a`, `1a`
    /// deleted. The guest resolves the root at its decode (`_resolve(root, 0)`), which fails,
    /// and so does the post-state root over it.
    #[test]
    fn a_root_with_rlp_not_canonical_in_an_unread_inline_slot_fails() {
        let entry =
            primitives::hex::decode("d880c23a078080808080c2301580808080808080c381460180").unwrap();
        let root = HostCrypto.keccak256(&entry);
        assert_eq!(
            primitives::hex::encode(&root.0),
            "08ae951d7bcc40e1aa3328514e92537f63567d7089924b7ad0aed484687708ba"
        );
        let entries = vec![entry];
        assert_eq!(
            tries_of(&entries).decode(&root),
            Err(DecodeError::Malformed)
        );
        let writes: [(&[u8], &[u8]); 2] = [(&[0x8b], &[0x7a]), (&[0x1a], &[])];
        assert!(
            tries_of(&entries)
                .root_after_writes(&root, false, &writes, &HostCrypto)
                .is_err()
        );
        // The same root with the canonical list `c2 46 01` reads 07 and takes the writes.
        let canonical =
            primitives::hex::decode("d780c23a078080808080c2301580808080808080c2460180").unwrap();
        let canonical_root = HostCrypto.keccak256(&canonical);
        let entries = vec![canonical];
        let mut tries = tries_of(&entries);
        let top = tries.decode(&canonical_root).unwrap();
        assert_eq!(tries.read(top, &[0x1a]), Ok(Some(&[0x07][..])));
        assert!(
            tries_of(&entries)
                .root_after_writes(&canonical_root, false, &writes, &HostCrypto)
                .is_ok()
        );
    }

    /// The spec's `_decode_witness_node` reads a node with `rlp.decode`, which decodes every list
    /// nested in it strictly: RLP that is not canonical inside an inline child fails when the
    /// child's parent is resolved, whether or not an operation reaches the child, while the
    /// child's node rules wait for a reach
    /// ([`a_child_breaks_the_rules_only_when_an_operation_reaches_it`]). Three parents under a
    /// root's slot 2, each read through: a branch with the list in a slot the read does not take;
    /// a branch whose inline child holds the list in another slot (a grandchild), read through
    /// the inline child and through another slot that never reaches it; and an extension whose
    /// inline branch holds the list the same way, read through the inline branch and by a key
    /// that leaves the extension's path, which never reaches its child. Each parent as a root,
    /// too, resolved at its decode. The lists are a wrapped single byte (`81 20`) and a long
    /// string header for one byte (`b8 01 ff`); the canonical `c2 20 01` reads as before.
    #[test]
    fn rlp_nested_in_an_inline_child_is_strict_when_its_parent_is_resolved() {
        let reference = |node: &[u8]| string(&HostCrypto.keccak256(node).0);
        let branch = |slots: &[(usize, Vec<u8>)]| {
            let mut items = vec![string(b""); 17];
            for (slot, item) in slots {
                items[*slot] = item.clone();
            }
            list(&items)
        };
        // The bytes of an even number of nibbles.
        let key = |nibbles: &[u8]| -> Vec<u8> {
            nibbles
                .chunks(2)
                .map(|pair| (pair[0] << 4) | pair[1])
                .collect()
        };
        // Under the root's slot 15, at path [0, 0, 1]: a read that never meets the parent.
        let held = leaf(&[0x30, 0x01], &[1; 40]);
        // At path [0, 1] under a parent's slot 0 or 15.
        let near = leaf(&[0x20, 0x01], &[2; 40]);
        let good = vec![0xc2, 0x20, 0x01];
        let lists = [
            good.clone(),
            vec![0xc3, 0x81, 0x20, 0x01],
            vec![0xc4, 0xb8, 0x01, 0xff, 0x01],
        ];
        let far: &[u8] = &[2; 40];
        let v: &[u8] = b"v";
        for inline in &lists {
            let canonical = *inline == good;
            let sibling = branch(&[(0, reference(&near)), (1, inline.clone())]);
            // An inline branch: an inline leaf at path [5] in slot 0, the list in slot 1.
            let inner = branch(&[(0, leaf(&[0x35], b"v")), (1, inline.clone())]);
            let grandchild = branch(&[(0, inner), (15, reference(&near))]);
            // An extension over 20 zero nibbles to an inline branch: an inline leaf at path
            // [5, 6] in slot 0, the list in slot 1.
            let below = branch(&[(0, leaf(&[0x20, 0x56], b"v")), (1, inline.clone())]);
            let extension = list(&[string(&[0; 11]), below]);
            let mut long = vec![2];
            long.extend([0; 21]);
            long.extend([5, 6]);
            // Each parent, and its reads: a key and what it reads when the list is canonical.
            let cases = [
                (
                    "a sibling slot",
                    sibling,
                    vec![(key(&[2, 0, 0, 1]), Some(far))],
                ),
                (
                    "a grandchild",
                    grandchild,
                    vec![
                        (key(&[2, 0, 0, 5]), Some(v)),
                        (key(&[2, 15, 0, 1]), Some(far)),
                    ],
                ),
                (
                    "an extension's inline branch",
                    extension,
                    vec![(key(&long), Some(v)), (key(&[2, 1]), None)],
                ),
            ];
            for (name, parent, reads) in cases {
                let name = format!("{name}, {inline:02x?}");
                let root = branch(&[(2, reference(&parent)), (15, reference(&held))]);
                let entries = vec![held.clone(), near.clone(), parent.clone(), root.clone()];
                for (path, value) in reads {
                    let mut tries = tries_of(&entries);
                    let top = tries.decode(&HostCrypto.keccak256(&root)).unwrap();
                    assert_eq!(
                        tries.read(top, &[0xf0, 0x01]),
                        Ok(Some(&[1; 40][..])),
                        "{name}"
                    );
                    let read = tries.read(top, &path);
                    if canonical {
                        assert_eq!(read, Ok(value), "{name}, {path:02x?}");
                    } else {
                        assert_eq!(read, Err(ReadError::Malformed), "{name}, {path:02x?}");
                    }
                }
                let mut alone = tries_of(&entries);
                let decoded = alone.decode(&HostCrypto.keccak256(&parent));
                assert_eq!(decoded.is_ok(), canonical, "{name}, the parent as a root");
                assert_eq!(walk_agrees(&entries, &root).is_ok(), canonical, "{name}");
            }
        }
    }

    #[test]
    fn every_edge_into_a_shared_entry_is_checked_on_its_own() {
        let reference = |node: &[u8]| string(&HostCrypto.keccak256(node).0);
        let branch = |slots: &[(usize, Vec<u8>)]| {
            let mut items = vec![string(b""); 17];
            for (slot, item) in slots {
                items[*slot] = item.clone();
            }
            list(&items)
        };
        let extension = |path: u8, child: &[u8]| list(&[string(&[0x00, path]), reference(child)]);
        let held = [leaf(&[0x20, 0x01], &[1; 40]), leaf(&[0x20, 0x02], &[2; 40])];
        let [first, second] = &held;
        let pair = branch(&[(0, reference(first)), (1, reference(second))]);
        let to_leaf = extension(0x12, first);
        let (to_pair, also_to_pair) = (extension(0x34, &pair), extension(0x56, &pair));
        let empty_entry = vec![0x80];
        let with_empty = |slots: &[(usize, &Vec<u8>)]| {
            let mut all = vec![(0, reference(&empty_entry))];
            all.extend(slots.iter().map(|(slot, node)| (*slot, reference(node))));
            branch(&all)
        };
        let (one_left, two_left) = (
            with_empty(&[(5, first)]),
            with_empty(&[(5, first), (6, second)]),
        );
        let held_left = branch(&[
            (0, reference(second)),
            (5, reference(first)),
            (6, reference(second)),
        ]);
        let cases: [(&str, Vec<u8>, bool); 10] = [
            (
                "a leaf visited from a slot, then reached by an extension",
                branch(&[(0, reference(&to_leaf)), (15, reference(first))]),
                false,
            ),
            (
                "a leaf pushed from a slot, reached by an extension first",
                branch(&[(0, reference(first)), (15, reference(&to_leaf))]),
                false,
            ),
            (
                "a leaf in two slots of one branch",
                branch(&[(3, reference(first)), (4, reference(first))]),
                true,
            ),
            (
                "a branch visited from a slot, then reached by an extension",
                branch(&[(0, reference(&to_pair)), (15, reference(&pair))]),
                true,
            ),
            (
                "a branch pushed from a slot, reached by an extension first",
                branch(&[(0, reference(&pair)), (15, reference(&to_pair))]),
                true,
            ),
            (
                "one branch under two extensions",
                branch(&[(0, reference(&to_pair)), (1, reference(&also_to_pair))]),
                true,
            ),
            (
                "the entry 0x80 resolved in one branch, then left one child in another",
                branch(&[(0, reference(&one_left)), (15, reference(&two_left))]),
                false,
            ),
            // A reference below the root to an entry shorter than a hash fails (`_resolve`); the
            // next case is its control.
            (
                "the entry 0x80 resolved in two branches, each with two children",
                branch(&[(0, reference(&two_left)), (15, reference(&two_left))]),
                false,
            ),
            (
                "a held leaf in place of the entry 0x80, in two branches",
                branch(&[(0, reference(&held_left)), (15, reference(&held_left))]),
                true,
            ),
            (
                "an extension to the entry 0x80",
                branch(&[(0, reference(first)), (1, extension(0x78, &empty_entry))]),
                false,
            ),
        ];
        for (name, root, decodes) in cases {
            let mut entries = held.to_vec();
            entries.extend([
                pair.clone(),
                to_leaf.clone(),
                to_pair.clone(),
                also_to_pair.clone(),
                empty_entry.clone(),
                one_left.clone(),
                two_left.clone(),
                held_left.clone(),
                root.clone(),
            ]);
            assert_eq!(walk_agrees(&entries, &root).is_ok(), decodes, "{name}");
        }
    }

    fn hash(seed: u8) -> Vec<u8> {
        string(&HostCrypto.keccak256(&[seed, 0x5a]).0)
    }

    fn branch(slots: &[(usize, Vec<u8>)], value: Vec<u8>) -> Vec<u8> {
        let mut items = vec![string(b""); 17];
        for (slot, item) in slots {
            items[*slot] = item.clone();
        }
        items[16] = value;
        list(&items)
    }

    /// A small deterministic generator of nodes and their one-byte mutations, so the guest and
    /// the reference are compared on the shapes a witness can hold and the ways each can break.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    fn random_node(rng: &mut Rng, depth: u32) -> Vec<u8> {
        let path = |rng: &mut Rng, leaf: bool| {
            let odd = rng.below(2) == 1;
            let len = rng.below(5) as usize;
            let flag = (u8::from(leaf) << 1 | u8::from(odd)) << 4;
            let mut bytes = vec![flag | if odd { rng.below(16) as u8 } else { 0 }];
            bytes.extend((0..len).map(|_| rng.below(256) as u8));
            string(&bytes)
        };
        match rng.below(if depth == 0 { 2 } else { 3 }) {
            0 => {
                let value = (0..rng.below(40))
                    .map(|_| rng.below(256) as u8)
                    .collect::<Vec<_>>();
                list(&[path(rng, true), string(&value)])
            }
            1 => {
                let child = if depth > 0 && rng.below(4) == 0 {
                    random_node(rng, depth - 1)
                } else {
                    hash(rng.below(256) as u8)
                };
                list(&[path(rng, false), child])
            }
            _ => {
                let mut slots = Vec::new();
                for slot in 0..16 {
                    match rng.below(6) {
                        0 | 1 => slots.push((slot, hash(rng.below(256) as u8))),
                        2 if depth > 0 && rng.below(3) == 0 => {
                            slots.push((slot, random_node(rng, depth - 1)));
                        }
                        _ => {}
                    }
                }
                let value = match rng.below(4) {
                    0 => string(&[rng.below(256) as u8]),
                    1 => list(&[string(&[1])]),
                    _ => string(b""),
                };
                branch(&slots, value)
            }
        }
    }

    /// The guest and the reference on `node` as the only witness entry and the root, where
    /// every 32-byte reference is absent: the node-local rules alone. The entry `0x80` hashes to
    /// the empty-trie root, which neither opens.
    fn agree_alone(node: &[u8]) {
        let entries = [node.to_vec()];
        let hash = HostCrypto.keccak256(node);
        let (mut guest, reference) = (tries_of(&entries), tries_of(&entries));
        let (new, old) = (guest.resolve_all(&hash), reference.check_with_frames(&hash));
        assert_eq!(
            new.map(|_| ()),
            old,
            "node {}: guest {new:?}, reference {old:?}",
            primitives::hex::encode(node)
        );
        if let Ok(new) = new
            && let Err(difference) = check_views(&guest, new)
        {
            panic!("node {}: {difference}", primitives::hex::encode(node));
        }
    }

    #[test]
    fn the_guest_agrees_with_the_reference_on_random_nodes_and_their_mutations() {
        let mut rng = Rng(0x5eed_0fd0_c0de);
        for _ in 0..4_000 {
            let node = random_node(&mut rng, 2);
            agree_alone(&node);
            for _ in 0..8 {
                let mut mutated = node.clone();
                match rng.below(4) {
                    0 if !mutated.is_empty() => {
                        let at = rng.below(mutated.len() as u64) as usize;
                        mutated[at] = rng.below(256) as u8;
                    }
                    1 if !mutated.is_empty() => {
                        let at = rng.below(mutated.len() as u64) as usize;
                        mutated.truncate(at);
                    }
                    2 => mutated.push(rng.below(256) as u8),
                    _ if !mutated.is_empty() => {
                        let at = rng.below(mutated.len() as u64) as usize;
                        mutated.remove(at);
                    }
                    _ => {}
                }
                agree_alone(&mutated);
            }
        }
    }

    /// `nibble_list_to_compact`.
    fn compact(nibbles: &[u8], is_leaf: bool) -> Vec<u8> {
        let flag = if is_leaf { 2 } else { 0 };
        let (mut out, rest) = match nibbles {
            [first, rest @ ..] if nibbles.len() % 2 == 1 => (vec![16 * (flag + 1) + first], rest),
            _ => (vec![16 * flag], nibbles),
        };
        out.extend(rest.chunks(2).map(|pair| 16 * pair[0] + pair[1]));
        out
    }

    fn leaf_of(nibbles: &[u8], value: &[u8]) -> Vec<u8> {
        list(&[string(&compact(nibbles, true)), string(value)])
    }

    fn extension_of(nibbles: &[u8], child: Vec<u8>) -> Vec<u8> {
        list(&[string(&compact(nibbles, false)), child])
    }

    fn reference_to(node: &[u8]) -> Vec<u8> {
        string(&HostCrypto.keccak256(node).0)
    }

    /// A reference to no witness entry.
    fn absent_reference(tag: u32) -> Vec<u8> {
        let mut bytes = vec![0xab];
        bytes.extend(tag.to_be_bytes());
        reference_to(&bytes)
    }

    /// A branch whose two children are absent: it fits every depth below 64.
    fn placeholder_branch(tag: u32) -> Vec<u8> {
        branch(
            &[(0, absent_reference(tag)), (1, absent_reference(tag + 1))],
            string(b""),
        )
    }

    /// A branch holding a leaf by hash and an absent child, the leaf's path ending at nibble 64
    /// when the branch lies at `depth` and nowhere else; and the leaf.
    fn leaf_branch(depth: usize, tag: u32) -> (Vec<u8>, Vec<u8>) {
        let leaf = leaf_of(&vec![7; 63 - depth], &[tag as u8; 40]);
        let node = branch(
            &[(0, reference_to(&leaf)), (1, absent_reference(tag))],
            string(b""),
        );
        (node, leaf)
    }

    /// The shared entry of [`a_shared_entry_is_checked_at_each_depth_on_each_link_site`]'s
    /// cases, built for the depth it is first reached at: one that fits every depth, or one
    /// whose leaf fits that depth only. Its entries, the shared node first.
    fn shared(fits_both: bool, first_depth: usize) -> Vec<Vec<u8>> {
        if fits_both {
            vec![placeholder_branch(10)]
        } else {
            let (node, leaf) = leaf_branch(first_depth, 20);
            vec![node, leaf]
        }
    }

    /// Each way a shared entry is reached at a second depth (each site where a node reached
    /// before is linked again): what lies below it is checked again there, so the entry passes
    /// when it fits both depths and fails when its leaf fits the first only, on the guest and
    /// the reference.
    #[test]
    fn a_shared_entry_is_checked_at_each_depth_on_each_link_site() {
        // Each site: the depth the shared entry is first reached at, and the entries and roots
        // in decode order around it.
        type Site = fn(&[u8]) -> (Vec<Vec<u8>>, Vec<Vec<u8>>);
        let sites: [(&str, usize, Site); 5] = [
            ("a root visited before as an inner node", 1, |shared| {
                let root = branch(
                    &[(0, reference_to(shared)), (1, absent_reference(1))],
                    string(b""),
                );
                (vec![root.clone()], vec![root, shared.to_vec()])
            }),
            ("an inner node decoded before as a root", 0, |shared| {
                let root = branch(
                    &[(0, reference_to(shared)), (1, absent_reference(1))],
                    string(b""),
                );
                (vec![root.clone()], vec![shared.to_vec(), root])
            }),
            // Pushed from slot 0 at depth 1, then from the extension in slot 1 at depth 2,
            // which pops first.
            ("the second pop of an entry pushed twice", 2, |shared| {
                let extension = extension_of(&[3], reference_to(shared));
                let root = branch(
                    &[(0, reference_to(shared)), (1, reference_to(&extension))],
                    string(b""),
                );
                (vec![extension, root.clone()], vec![root])
            }),
            // Slot 1 visits the entry at depth 1; then the extension in slot 0 reaches it at 2.
            ("an extension's edge to a visited branch", 1, |shared| {
                let extension = extension_of(&[3], reference_to(shared));
                let root = branch(
                    &[(0, reference_to(&extension)), (1, reference_to(shared))],
                    string(b""),
                );
                (vec![extension, root.clone()], vec![root])
            }),
            ("a branch slot to a visited node", 1, |shared| {
                let inner = branch(
                    &[(0, reference_to(shared)), (1, absent_reference(2))],
                    string(b""),
                );
                let root = branch(
                    &[(0, reference_to(&inner)), (1, reference_to(shared))],
                    string(b""),
                );
                (vec![inner, root.clone()], vec![root])
            }),
        ];
        for (name, first_depth, site) in sites {
            for fits_both in [true, false] {
                let shared = shared(fits_both, first_depth);
                let (mut entries, roots) = site(&shared[0]);
                entries.extend(shared.iter().cloned());
                let roots: Vec<&[u8]> = roots.iter().map(Vec::as_slice).collect();
                let results = decoders_agree(&entries, &roots, TrieKind::Secured);
                assert_eq!(results.len(), roots.len(), "{name}, fits both {fits_both}");
                let decoded = results.iter().all(Result::is_ok);
                assert_eq!(decoded, fits_both, "{name}");
                // Plain, a node fits every depth.
                let plain = decoders_agree(&entries, &roots, TrieKind::Plain);
                assert!(plain.iter().all(Result::is_ok), "{name}: plain");
            }
        }
    }

    /// A node of 32 bytes or more reached again at the depth it was first reached at reads
    /// through its memo.
    #[test]
    fn an_entry_reached_twice_at_one_depth_decodes() {
        let (shared, leaf) = leaf_branch(1, 30);
        let root = branch(
            &[(0, reference_to(&shared)), (1, reference_to(&shared))],
            string(b""),
        );
        let entries = vec![root.clone(), shared, leaf];
        let results = decoders_agree(&entries, &[&root, &root], TrieKind::Secured);
        assert!(results.iter().all(Result::is_ok));
    }

    /// The depth rules of `_check_secured_path` at their bounds: a leaf ends at nibble 64, an
    /// extension before it, and a branch lies above it with no value; a plain trie has none.
    #[test]
    fn a_secured_node_fits_its_depth_and_a_plain_one_any() {
        let at_one = |node: &[u8]| {
            branch(
                &[(0, reference_to(node)), (1, absent_reference(3))],
                string(b""),
            )
        };
        // A branch at depth 63, under an extension at depth 1, holding `below` in slot 0.
        let at_63 = |below: Vec<u8>| {
            let deepest = branch(&[(0, below), (1, absent_reference(41))], string(b""));
            let extension = extension_of(&[1; 62], reference_to(&deepest));
            (at_one(&extension), vec![extension, deepest])
        };
        // Each case: its name, its root, the other entries, and whether it fits.
        type Case = (&'static str, Vec<u8>, Vec<Vec<u8>>, bool);
        let mut cases: Vec<Case> = Vec::new();
        for (len, fits) in [(63, true), (62, false), (64, false)] {
            let leaf = leaf_of(&vec![5; len], &[1; 40]);
            cases.push(("a leaf at depth 1", at_one(&leaf), vec![leaf], fits));
        }
        for (len, fits) in [(62, true), (63, false)] {
            let target = placeholder_branch(50);
            let extension = extension_of(&vec![2; len], reference_to(&target));
            cases.push((
                "an extension at depth 1",
                at_one(&extension),
                vec![extension, target],
                fits,
            ));
        }
        let (root, entries) = at_63(absent_reference(42));
        cases.push(("a branch at depth 63", root, entries, true));
        let (root, entries) = at_63(leaf_of(&[], &[1]));
        cases.push(("a leaf of no nibbles at depth 64", root, entries, true));
        let (root, entries) = at_63(leaf_of(&[2], &[1]));
        cases.push(("a leaf of one nibble at depth 64", root, entries, false));
        let lowest = placeholder_branch(43);
        let (root, mut entries) = at_63(reference_to(&lowest));
        entries.push(lowest);
        cases.push(("a branch at depth 64", root, entries, false));
        let valued = branch(
            &[(0, absent_reference(60)), (1, absent_reference(61))],
            string(b"v"),
        );
        cases.push((
            "a branch with a value",
            at_one(&valued),
            vec![valued],
            false,
        ));
        let empty_value = leaf_of(&[6; 63], b"");
        cases.push((
            "a leaf with an empty value",
            at_one(&empty_value),
            vec![empty_value],
            true,
        ));
        for (name, root, mut entries, fits) in cases {
            entries.push(root.clone());
            let secured = decoders_agree(&entries, &[&root], TrieKind::Secured);
            assert_eq!(secured[0].is_ok(), fits, "{name}");
            let plain = decoders_agree(&entries, &[&root], TrieKind::Plain);
            assert!(plain[0].is_ok(), "{name}: plain");
        }
    }

    /// A branch at depth 56 holds a 30-byte inline extension over a 28-byte inline branch over two
    /// inline leaves of 5 nibbles, which end at nibble 64 there. Reached again at depth 55, the
    /// leaves would need 6 nibbles: the reach at the second depth must check the inline nodes
    /// below the inline one again, at their own depths.
    #[test]
    fn a_second_depth_checks_inline_nodes_nested_below_inline_nodes() {
        let tiny = |nibble: u8| leaf_of(&[nibble, 1, 2, 3, 4], &[0x01]);
        assert_eq!(tiny(0).len(), 6);
        let inner = branch(&[(0, tiny(0)), (1, tiny(1))], string(b""));
        assert_eq!(inner.len(), 28);
        let extension = extension_of(&[4], inner);
        assert_eq!(extension.len(), 30);
        let deep = branch(&[(0, extension), (1, absent_reference(70))], string(b""));
        assert!(deep.len() >= 32);
        let to = |depth: usize| extension_of(&vec![9; depth - 1], reference_to(&deep));
        let (fits, short) = (to(56), to(55));
        // Slot 15 reaches the branch at 56 first, then slot 0 at 55.
        let both = branch(
            &[(0, reference_to(&short)), (15, reference_to(&fits))],
            string(b""),
        );
        let alone = branch(
            &[(0, absent_reference(71)), (15, reference_to(&fits))],
            string(b""),
        );
        let entries = vec![deep.clone(), fits, short, both.clone(), alone.clone()];
        assert!(decoders_agree(&entries, &[&alone], TrieKind::Secured)[0].is_ok());
        assert_eq!(
            decoders_agree(&entries, &[&both], TrieKind::Secured)[0],
            Err(DecodeError::Malformed)
        );
        // After the trie that fits, as a second decode.
        let results = decoders_agree(&entries, &[&alone, &both], TrieKind::Secured);
        assert_eq!(results[1], Err(DecodeError::Malformed));
        assert!(decoders_agree(&entries, &[&both], TrieKind::Plain)[0].is_ok());
    }

    /// An extension whose path runs far past nibble 64 (a 1 KiB entry holds about 2,000 nibbles)
    /// over a branch an earlier slot visited: the extension fails on its own path before its edge
    /// is linked or marked, so no depth past 64 is ever formed.
    #[test]
    fn an_extension_past_nibble_64_over_a_visited_branch_fails_without_a_panic() {
        let target = placeholder_branch(80);
        let extension = extension_of(&vec![3; 2000], reference_to(&target));
        assert!(extension.len() > 1000);
        let root = branch(
            &[(0, reference_to(&extension)), (1, reference_to(&target))],
            string(b""),
        );
        let entries = vec![target, extension.clone(), root.clone()];
        assert_eq!(
            decoders_agree(&entries, &[&root], TrieKind::Secured)[0],
            Err(DecodeError::Malformed)
        );
        assert_eq!(
            decoders_agree(&entries, &[&extension], TrieKind::Secured)[0],
            Err(DecodeError::Malformed)
        );
        assert!(decoders_agree(&entries, &[&root], TrieKind::Plain)[0].is_ok());
    }

    /// Random secured witnesses for the seeded secured-DAG differential: every node is built for
    /// the depth it is first placed at, and a reference to an entry built before may be placed at
    /// another depth, where its subtree fits or not. Extensions jump to depth 56 and below, where
    /// inline nodes nest.
    struct Dag {
        rng: Rng,
        entries: Vec<Vec<u8>>,
        /// Entries built so far: the encoding, the depth it was built for, whether a branch, and
        /// whether an inline node at depth 56 or deeper lies below it.
        pool: Vec<(Vec<u8>, usize, bool, bool)>,
        budget: usize,
        absent: u32,
        /// An entry with a deep inline node below it was placed at another depth.
        shared_deep_inline: bool,
    }

    impl Dag {
        fn absent(&mut self) -> Vec<u8> {
            self.absent += 1;
            absent_reference(1_000_000 + self.absent)
        }

        fn nibbles(&mut self, len: usize) -> Vec<u8> {
            (0..len).map(|_| self.rng.below(16) as u8).collect()
        }

        /// A node for `depth`: its encoding, whether a branch, and whether a deep inline node
        /// lies in it.
        fn node(&mut self, depth: usize) -> (Vec<u8>, bool, bool) {
            if depth == 64 || self.budget == 0 {
                return self.leaf(depth);
            }
            self.budget -= 1;
            match self.rng.below(10) {
                0..=2 => self.leaf(depth),
                3 | 4 if depth <= 62 => self.extension(depth),
                _ => self.branch(depth),
            }
        }

        fn leaf(&mut self, depth: usize) -> (Vec<u8>, bool, bool) {
            let path = self.nibbles(64usize.saturating_sub(depth));
            let len = [1, 1, 2, 30][self.rng.below(4) as usize];
            let value: Vec<u8> = (0..len).map(|_| self.rng.below(0x80) as u8).collect();
            (leaf_of(&path, &value), false, false)
        }

        fn extension(&mut self, depth: usize) -> (Vec<u8>, bool, bool) {
            let most = 63 - depth;
            let len = if depth < 50 && self.rng.below(3) == 0 {
                56 + self.rng.below(5) as usize - depth
            } else {
                1 + self.rng.below(3) as usize
            };
            let path = self.nibbles(len.min(most));
            let (child, deep) = self.branch_child(depth + path.len());
            (extension_of(&path, child), false, deep)
        }

        fn branch(&mut self, depth: usize) -> (Vec<u8>, bool, bool) {
            let mut slots: Vec<usize> = (0..16).collect();
            for at in (1..16).rev() {
                slots.swap(at, self.rng.below(at as u64 + 1) as usize);
            }
            let count = 2 + self.rng.below(3) as usize;
            let mut items = Vec::new();
            let mut deep = false;
            for slot in slots.into_iter().take(count) {
                let (child, below) = self.slot_child(depth + 1);
                deep |= below;
                items.push((slot, child));
            }
            (branch(&items, string(b"")), true, deep)
        }

        /// A branch at `depth`, 55 to 61, whose first child is inline and holds inline leaves
        /// below it (under an inline extension, half the time from depth 56), and whose second is
        /// absent: reached again at another depth, only the inline nodes below an inline node
        /// tell the depths apart.
        fn nest(&mut self, depth: usize) -> Vec<u8> {
            let through_extension = depth >= 56 && self.rng.below(2) == 0;
            let leaves = depth + if through_extension { 3 } else { 2 };
            let path = self.nibbles(64 - leaves);
            let inner = branch(
                &[(0, leaf_of(&path, &[1])), (1, leaf_of(&path, &[2]))],
                string(b""),
            );
            let child = if through_extension {
                let nibble = self.nibbles(1);
                extension_of(&nibble, inner)
            } else {
                inner
            };
            assert!(child.len() < 32, "{depth}: {}", child.len());
            branch(&[(0, child), (1, self.absent())], string(b""))
        }

        /// A branch slot's child at `depth`.
        fn slot_child(&mut self, depth: usize) -> (Vec<u8>, bool) {
            match self.rng.below(10) {
                0 | 1 => (self.absent(), false),
                2 | 3 if !self.pool.is_empty() => self.reuse(depth, false),
                5 if (55..=61).contains(&depth) => {
                    let node = self.nest(depth);
                    self.embed(node, depth, true, true)
                }
                4 if depth <= 61 => {
                    let node = self.present(depth);
                    self.embed(node, depth, true, false)
                }
                _ => {
                    let (node, is_branch, deep) = self.node(depth);
                    self.embed(node, depth, is_branch, deep)
                }
            }
        }

        /// A present subtree at `depth`: branches down to absent references, which fit every
        /// depth that keeps its branches above 64.
        fn present(&mut self, depth: usize) -> Vec<u8> {
            let count = 2 + self.rng.below(2) as usize;
            let mut items = Vec::new();
            for slot in 0..count {
                let child = if depth < 61 && self.rng.below(3) == 0 {
                    let node = self.present(depth + 1);
                    self.embed(node, depth + 1, true, false).0
                } else {
                    self.absent()
                };
                items.push((slot * 5, child));
            }
            branch(&items, string(b""))
        }

        /// An extension's child at `depth`: a branch.
        fn branch_child(&mut self, depth: usize) -> (Vec<u8>, bool) {
            match self.rng.below(6) {
                0 => (self.absent(), false),
                1 if self.pool.iter().any(|(_, _, is_branch, _)| *is_branch) => {
                    self.reuse(depth, true)
                }
                2 if (55..=61).contains(&depth) => {
                    let node = self.nest(depth);
                    self.embed(node, depth, true, true)
                }
                _ => {
                    let (node, _, deep) = self.branch(depth.min(63));
                    self.embed(node, depth, true, deep)
                }
            }
        }

        /// `node` as its parent at `depth - 1` holds it: inline under 32 bytes, else by hash.
        fn embed(
            &mut self,
            node: Vec<u8>,
            depth: usize,
            is_branch: bool,
            deep: bool,
        ) -> (Vec<u8>, bool) {
            if node.len() < 32 {
                return (node, deep || depth >= 56);
            }
            let reference = reference_to(&node);
            self.entries.push(node.clone());
            self.pool.push((node, depth, is_branch, deep));
            (reference, deep)
        }

        /// A reference to an entry built before, half the time one built for `depth`.
        fn reuse(&mut self, depth: usize, branch_only: bool) -> (Vec<u8>, bool) {
            let any_depth = self.rng.below(2) == 0;
            let fits: Vec<usize> = (0..self.pool.len())
                .filter(|at| {
                    let (_, built, is_branch, _) = &self.pool[*at];
                    (!branch_only || *is_branch) && (any_depth || *built == depth)
                })
                .collect();
            let candidates: Vec<usize> = if fits.is_empty() {
                (0..self.pool.len())
                    .filter(|at| !branch_only || self.pool[*at].2)
                    .collect()
            } else {
                fits
            };
            let at = candidates[self.rng.below(candidates.len() as u64) as usize];
            let (node, built, _, deep) = &self.pool[at];
            if *deep && *built != depth {
                self.shared_deep_inline = true;
            }
            (reference_to(node), false)
        }
    }

    /// The seeded secured-DAG differential, the test of reaches at a second depth: random secured
    /// witnesses whose entries are shared at random depths, some fitting each depth and some not,
    /// with present subtrees and inline nodes nested at depth 56 or deeper, each reached in full
    /// by the guest and checked by the reference, roots in random orders (an entry decoded as a
    /// root before or after the trie that holds it); verdicts and views compared.
    #[test]
    fn the_guest_agrees_with_the_reference_on_secured_dags() {
        let (mut accepted, mut rejected, mut deep_shared) = (0, 0, 0);
        for seed in 0..3_000u64 {
            let mut dag = Dag {
                rng: Rng(0x05ee_dda9 ^ seed.wrapping_mul(0x9e37_79b9_7f4a_7c15)),
                entries: Vec::new(),
                pool: Vec::new(),
                budget: 30,
                absent: 0,
                shared_deep_inline: false,
            };
            let (root, _, _) = dag.branch(0);
            dag.entries.push(root.clone());
            let mut roots = vec![root];
            if !dag.pool.is_empty() {
                let at = dag.rng.below(dag.pool.len() as u64) as usize;
                let other = dag.pool[at].0.clone();
                match dag.rng.below(4) {
                    0 => roots.insert(0, other),
                    1 => roots.push(other),
                    _ => {}
                }
            }
            let roots: Vec<&[u8]> = roots.iter().map(Vec::as_slice).collect();
            let results = decoders_agree_on(
                &dag.entries,
                &roots,
                TrieKind::Secured,
                &format!("seed {seed}"),
            );
            if results.iter().all(Result::is_ok) {
                accepted += 1;
            } else {
                rejected += 1;
            }
            deep_shared += usize::from(dag.shared_deep_inline);
        }
        eprintln!(
            "secured DAGs: {accepted} accepted, {rejected} rejected, {deep_shared} with a deep \
             inline node shared"
        );
        assert!(accepted > 300, "{accepted} accepted");
        assert!(rejected > 300, "{rejected} rejected");
        assert!(
            deep_shared > 100,
            "{deep_shared} with a deep inline node shared"
        );
    }
}
