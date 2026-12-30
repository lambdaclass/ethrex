//! The batch's splice frames (`Mutation::open_frame`, `Mutation::splice`): a dirty branch decoded
//! in the witness shape is copied once and each touched child's reference written over its slot.
//! On plain tries of 32-byte keys under one root branch, the batch's root must equal the
//! sequential one's, and where the expected encoding is simple to write, the root hashed by hand:
//! a touched child that keeps its length beside empty sibling slots, every occupied slot touched
//! alone and in pairs, a branch under a branch, an emptied child after a spliced one, an insert
//! into an empty slot, an equal value, and a branch whose slots the writer would not copy. A
//! frame that falls back after splicing has its spliced slots read back, under a two-byte and
//! a three-byte list header. A short node by hash and a list as the 17th item fail at decode
//! (`_resolve`, `_decode_witness_node`), before any write.

mod support;

use crypto::HostCrypto;
use primitives::B256;
use support::{branch, index, keccak, leaf, nibbles, reference};
use trie::post_state::{Dispatch, Taken};
use trie::{StateError, TrieKind, Tries};

const VALUE: [u8; 40] = [0x4a; 40];

/// A write: a 32-byte key and its value, empty to delete.
type Write = ([u8; 32], Vec<u8>);

/// Writes in replay order.
type Writes = Vec<Write>;

/// A 32-byte key whose first nibble is `slot` and second `second`, the rest distinct per salt.
fn key(slot: u8, second: u8, salt: u8) -> [u8; 32] {
    let mut key = [0u8; 32];
    for (at, byte) in key.iter_mut().enumerate() {
        *byte = (at as u8).wrapping_mul(29).wrapping_add(salt);
    }
    key[0] = (slot << 4) | second;
    key
}

/// A leaf for `key` below `depth` nibbles of branches, holding `value`.
fn leaf_at(key: &[u8; 32], depth: usize, value: &[u8]) -> Vec<u8> {
    leaf(&nibbles(key)[depth..], value)
}

/// One child of the root: a leaf, or (`nested`) a branch of two leaves at second nibbles 3 and 9.
struct Child {
    slot: u8,
    nested: bool,
}

/// The keys of a child: one for a leaf, two for a nested branch.
fn child_keys(child: &Child) -> Vec<[u8; 32]> {
    if child.nested {
        vec![
            key(child.slot, 3, child.slot),
            key(child.slot, 9, child.slot),
        ]
    } else {
        vec![key(child.slot, 1, child.slot)]
    }
}

/// How the root holds a leaf under 32 bytes at slot 7: not at all, inline (a slot decode leaves
/// unshaped, since the writer's own encoding of that child is what the post-state copies), or
/// by hash, which fails at decode (`_resolve`).
#[derive(Clone, Copy, PartialEq)]
enum Short {
    None,
    Inline,
    ByHash,
}

/// The witness entries and root of a root branch over `children`, each leaf holding
/// `values(key)`, with `short` at slot 7.
fn trie(
    children: &[Child],
    values: &dyn Fn(&[u8; 32]) -> Option<Vec<u8>>,
    short: Short,
) -> (Vec<Vec<u8>>, B256) {
    let mut entries = Vec::new();
    let mut slots = Vec::new();
    for child in children {
        let keys = child_keys(child);
        if child.nested {
            let mut inner = Vec::new();
            for key in &keys {
                if let Some(value) = values(key) {
                    let encoding = leaf_at(key, 2, &value);
                    inner.push((usize::from(key[0] & 0x0f), reference(&encoding)));
                    entries.push(encoding);
                }
            }
            match inner.len() {
                0 => {}
                1 => {
                    // A branch left with one leaf collapses into a leaf one nibble longer.
                    let key = keys.iter().find(|key| values(key).is_some()).copied();
                    let key = key.expect("one leaf left");
                    let encoding = leaf_at(&key, 1, &values(&key).expect("a value"));
                    slots.push((usize::from(child.slot), reference(&encoding)));
                    entries.push(encoding);
                }
                _ => {
                    let encoding = branch(&inner, &[]);
                    slots.push((usize::from(child.slot), reference(&encoding)));
                    entries.push(encoding);
                }
            }
        } else if let Some(value) = values(&keys[0]) {
            let encoding = leaf_at(&keys[0], 1, &value);
            slots.push((usize::from(child.slot), reference(&encoding)));
            entries.push(encoding);
        }
    }
    let encoding = leaf(&[1], &[0x33]);
    assert!(encoding.len() < 32);
    match short {
        Short::None => {}
        Short::Inline => slots.push((7, encoding)),
        Short::ByHash => {
            slots.push((7, support::string(&keccak(&encoding).0)));
            entries.push(encoding);
        }
    }
    slots.sort_by_key(|(slot, _)| *slot);
    let root = branch(&slots, &[]);
    let hash = keccak(&root);
    entries.insert(0, root);
    (entries, hash)
}

/// The root after `writes` over `entries`, by the batch (asserted taken) and in order.
fn roots(entries: &[Vec<u8>], root: &B256, writes: &[Write]) -> (B256, B256) {
    let writes: Vec<(&[u8], &[u8])> = writes
        .iter()
        .map(|(key, value)| (key.as_slice(), value.as_slice()))
        .collect();
    let mut tries = Tries::new(index(entries, &[]), TrieKind::Plain);
    let (batch, taken) =
        tries.root_after_writes_with(root, false, &writes, &HostCrypto, Dispatch::Batch);
    assert_eq!(taken, Taken::Batch);
    let mut tries = Tries::new(index(entries, &[]), TrieKind::Plain);
    let (sequential, _) =
        tries.root_after_writes_with(root, false, &writes, &HostCrypto, Dispatch::Sequential);
    (
        batch.expect("a batch root"),
        sequential.expect("a sequential root"),
    )
}

fn leaves(slots: &[u8]) -> Vec<Child> {
    slots
        .iter()
        .map(|&slot| Child {
            slot,
            nested: false,
        })
        .collect()
}

/// A touched child keeps its 33-byte reference beside empty slots on both sides: the splice
/// steps over the `0x80` slots to it, and the root equals the branch hashed by hand.
#[test]
fn a_touched_child_keeps_its_length_beside_empty_siblings() {
    let children = leaves(&[2, 5, 11]);
    let original = |_: &[u8; 32]| Some(VALUE.to_vec());
    let (entries, root) = trie(&children, &original, Short::None);
    let touched = key(5, 1, 5);
    let new = vec![0x5b; 40];
    let (batch, sequential) = roots(&entries, &root, &[(touched, new.clone())]);
    let updated = |key: &[u8; 32]| {
        Some(if *key == touched {
            new.clone()
        } else {
            VALUE.to_vec()
        })
    };
    let (_, expected) = trie(&children, &updated, Short::None);
    assert_eq!(batch, expected);
    assert_eq!(sequential, expected);
}

/// Every occupied slot of a sparse and a full root, touched alone and in pairs, the first and
/// the last slot included.
#[test]
fn every_slot_alone_and_in_pairs_splices_as_written_in_order() {
    for slots in [vec![0u8, 2, 5, 11, 15], (0..16).collect()] {
        let children = leaves(&slots);
        let (entries, root) = trie(&children, &|_| Some(VALUE.to_vec()), Short::None);
        for (i, &a) in slots.iter().enumerate() {
            for &b in std::iter::once(&a).chain(&slots[i + 1..]) {
                let mut writes = vec![(key(a, 1, a), vec![0x60 + a; 40])];
                if b != a {
                    writes.push((key(b, 1, b), vec![0x60 + b; 40]));
                }
                let (batch, sequential) = roots(&entries, &root, &writes);
                assert_eq!(batch, sequential, "slots {slots:?}, touched {a} and {b}");
                assert_ne!(batch, root);
            }
        }
    }
}

/// A branch under the root: its frame sits above the root's on the frame stack, and both are
/// spliced, one leaf or both touched below it, with a sibling of the root touched too.
#[test]
fn a_branch_under_a_branch_splices_on_its_own_frame() {
    let children = vec![
        Child {
            slot: 1,
            nested: false,
        },
        Child {
            slot: 5,
            nested: true,
        },
        Child {
            slot: 9,
            nested: false,
        },
    ];
    let (entries, root) = trie(&children, &|_| Some(VALUE.to_vec()), Short::None);
    let below = [key(5, 3, 5), key(5, 9, 5)];
    let cases: Vec<Writes> = vec![
        vec![(below[0], vec![0x71; 40])],
        vec![(below[1], vec![0x72; 40])],
        vec![(below[0], vec![0x71; 40]), (below[1], vec![0x72; 40])],
        vec![(key(1, 1, 1), vec![0x73; 40]), (below[1], vec![0x72; 40])],
        vec![(below[0], vec![0x71; 40]), (key(9, 1, 9), vec![0x74; 40])],
    ];
    for writes in cases {
        let (batch, sequential) = roots(&entries, &root, &writes);
        assert_eq!(batch, sequential, "{writes:?}");
    }
}

/// A child spliced into the frame, then a later one emptied: the branch goes the general way
/// with the first child's change; with one child left it collapses onto that child, written.
#[test]
fn an_emptied_child_after_a_spliced_one_keeps_the_spliced_change() {
    let cases: Vec<(Vec<u8>, Writes)> = vec![
        (
            vec![2, 5, 11],
            vec![(key(2, 1, 2), vec![0x81; 40]), (key(11, 1, 11), vec![])],
        ),
        (
            vec![2, 11],
            vec![(key(2, 1, 2), vec![0x82; 40]), (key(11, 1, 11), vec![])],
        ),
        (
            vec![2, 11],
            vec![(key(2, 1, 2), vec![]), (key(11, 1, 11), vec![0x83; 40])],
        ),
        (
            vec![2, 5, 11],
            vec![(key(5, 1, 5), vec![]), (key(11, 1, 11), vec![0x84; 40])],
        ),
    ];
    for (slots, writes) in cases {
        let (entries, root) = trie(&leaves(&slots), &|_| Some(VALUE.to_vec()), Short::None);
        let (batch, sequential) = roots(&entries, &root, &writes);
        assert_eq!(batch, sequential, "{slots:?} {writes:?}");
    }
    // A full root, whose list header is three bytes: two slots spliced, then one emptied.
    let full: Vec<u8> = (0..16).collect();
    let (entries, root) = trie(&leaves(&full), &|_| Some(VALUE.to_vec()), Short::None);
    let writes = vec![
        (key(3, 1, 3), vec![0x86; 40]),
        (key(9, 1, 9), vec![0x87; 40]),
        (key(12, 1, 12), vec![]),
    ];
    let (batch, sequential) = roots(&entries, &root, &writes);
    assert_eq!(batch, sequential);
    // A nested branch emptied to one leaf collapses into the root's slot.
    let children = vec![
        Child {
            slot: 4,
            nested: true,
        },
        Child {
            slot: 12,
            nested: false,
        },
    ];
    let (entries, root) = trie(&children, &|_| Some(VALUE.to_vec()), Short::None);
    let writes = vec![(key(12, 1, 12), vec![0x85; 40]), (key(4, 9, 4), vec![])];
    let (batch, sequential) = roots(&entries, &root, &writes);
    assert_eq!(batch, sequential);
}

/// An insert into a slot the witness left empty changes the branch's length: the writer writes
/// it, with the slots spliced before the insert read back, under a two-byte list header and,
/// with nine children, a three-byte one.
#[test]
fn an_insert_into_an_empty_slot_leaves_the_frame() {
    let nine: Vec<u8> = (0..9).collect();
    let (entries, root) = trie(&leaves(&nine), &|_| Some(VALUE.to_vec()), Short::None);
    let writes = vec![
        (key(1, 1, 1), vec![0x95; 40]),
        (key(4, 1, 4), vec![0x96; 40]),
        (key(12, 1, 12), vec![0x97; 40]),
    ];
    let (batch, sequential) = roots(&entries, &root, &writes);
    assert_eq!(batch, sequential);
    let (entries, root) = trie(&leaves(&[2, 5, 11]), &|_| Some(VALUE.to_vec()), Short::None);
    for writes in [
        vec![(key(7, 1, 7), vec![0x91; 40])],
        vec![
            (key(5, 1, 5), vec![0x92; 40]),
            (key(7, 1, 7), vec![0x91; 40]),
        ],
        vec![
            (key(0, 1, 0), vec![0x93; 40]),
            (key(11, 1, 11), vec![0x94; 40]),
        ],
        vec![
            (key(2, 1, 2), vec![0x98; 40]),
            (key(5, 1, 5), vec![0x99; 40]),
            (key(8, 1, 8), vec![0x9a; 40]),
        ],
    ] {
        let (batch, sequential) = roots(&entries, &root, &writes);
        assert_eq!(batch, sequential, "{writes:?}");
    }
}

/// An equal value re-encodes its canonical leaf to the witness bytes: the frame equals the
/// witness branch and the root stays, in both orders.
#[test]
fn an_equal_value_keeps_the_root() {
    let (entries, root) = trie(&leaves(&[2, 5, 11]), &|_| Some(VALUE.to_vec()), Short::None);
    let (batch, sequential) = roots(&entries, &root, &[(key(5, 1, 5), VALUE.to_vec())]);
    assert_eq!(batch, root);
    assert_eq!(sequential, root);
}

/// A branch with an inline child: its decode is not shaped, so no frame copies it, and the root
/// equals the one in order. The same node by hash fails where a write reaches it (`_resolve`): a
/// write into another slot computes the root on every path, and one into its slot fails on every
/// path.
#[test]
fn a_branch_with_a_slot_the_writer_rewrites_is_not_spliced() {
    let (entries, root) = trie(
        &leaves(&[2, 5, 11]),
        &|_| Some(VALUE.to_vec()),
        Short::Inline,
    );
    let (batch, sequential) = roots(&entries, &root, &[(key(5, 1, 5), vec![0xa5; 40])]);
    assert_eq!(batch, sequential);
    let (entries, root) = trie(
        &leaves(&[2, 5, 11]),
        &|_| Some(VALUE.to_vec()),
        Short::ByHash,
    );
    let (batch, sequential) = roots(&entries, &root, &[(key(5, 1, 5), vec![0xa5; 40])]);
    assert_eq!(batch, sequential);
    assert_rejected(&entries, &root, &[(key(7, 1, 7), vec![0xa5; 40])]);
}

/// Every path fails a write that reaches a malformed node, as malformed.
fn assert_rejected(entries: &[Vec<u8>], root: &B256, writes: &[Write]) {
    let writes: Vec<(&[u8], &[u8])> = writes
        .iter()
        .map(|(key, value)| (key.as_slice(), value.as_slice()))
        .collect();
    for dispatch in [Dispatch::Batch, Dispatch::Sequential, Dispatch::Auto] {
        let mut tries = Tries::new(index(entries, &[]), TrieKind::Plain);
        let (result, _) = tries.root_after_writes_with(root, false, &writes, &HostCrypto, dispatch);
        assert_eq!(result, Err(StateError::MalformedNode), "{dispatch:?}");
    }
}

/// A branch whose 17th item is a list fails at decode (`_decode_witness_node`), on every path: no
/// write reaches a branch the writer would re-encode from it.
#[test]
fn a_branch_whose_value_is_a_list_is_written_as_the_writer_writes() {
    let (mut entries, _) = trie(&leaves(&[2, 5, 11]), &|_| Some(VALUE.to_vec()), Short::None);
    let canonical = entries[0].clone();
    // The root's items, its 17th the list [""] (`0xc1 0x80`) instead of the empty string.
    let mut items = Vec::new();
    let mut rest = &canonical[2..];
    for _ in 0..16 {
        let size = if rest[0] == 0x80 { 1 } else { 33 };
        items.push(rest[..size].to_vec());
        rest = &rest[size..];
    }
    assert_eq!(rest, [0x80]);
    items.push(support::list(&[support::string(&[])]));
    entries[0] = support::list(&items);
    let root = keccak(&entries[0]);
    for value in [vec![0x5c; 40], VALUE.to_vec()] {
        assert_rejected(&entries, &root, &[(key(5, 1, 5), value)]);
    }
}

/// A branch child that writes its reference straight into the root's frame, then a later child
/// that does not fit: the general way reads the delivered reference back, and when the
/// delivered branch is the only child left, the root collapses onto it.
#[test]
fn a_delivered_branch_is_read_back_when_the_frame_falls_back() {
    let children = vec![
        Child {
            slot: 3,
            nested: true,
        },
        Child {
            slot: 9,
            nested: false,
        },
        Child {
            slot: 12,
            nested: false,
        },
    ];
    let (entries, root) = trie(&children, &|_| Some(VALUE.to_vec()), Short::None);
    let below = [key(3, 3, 3), key(3, 9, 3)];
    let cases: Vec<Writes> = vec![
        vec![(below[0], vec![0xb1; 40]), (key(9, 1, 9), vec![])],
        vec![
            (below[0], vec![0xb2; 40]),
            (below[1], vec![0xb3; 40]),
            (key(9, 1, 9), vec![]),
            (key(12, 1, 12), vec![]),
        ],
        vec![(below[1], vec![0xb4; 40]), (key(14, 1, 14), vec![0xb5; 40])],
    ];
    for writes in cases {
        let (batch, sequential) = roots(&entries, &root, &writes);
        assert_eq!(batch, sequential, "{writes:?}");
    }
}
