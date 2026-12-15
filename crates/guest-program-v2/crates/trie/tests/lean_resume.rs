//! The post-state's lean pass over full branches, whose frames it copies from the 136-byte block
//! of their first change on and whose hashes it resumes from the states the witness index kept
//! for them: against the general walk, on a plain trie of two levels of full branches. Single
//! writes into every slot put the first change in each of the four blocks at both levels; the
//! deletions, new keys and write sets around them take the other paths through the same branches.

mod support;

use crypto::HostCrypto;
use primitives::B256;
use support::{branch, leaf, nibbles, reference};
use trie::post_state::Dispatch;
use trie::{StateError, TrieKind, Tries};

/// A 32-byte key whose first two nibbles are `top` and `under`, the rest from `seed`.
fn key(top: u8, under: u8, seed: u8) -> Vec<u8> {
    let mut key: Vec<u8> = (0..32u8)
        .map(|at| seed.wrapping_mul(31).wrapping_add(at.wrapping_mul(7)))
        .collect();
    key[0] = (top << 4) | under;
    key
}

/// The witness of a trie whose root is a full branch over 16 full branches, each over 16 leaves
/// (every encoding 32 bytes or more, so every one is a witness entry), and its root.
fn two_levels() -> (Vec<Vec<u8>>, B256) {
    let mut entries = Vec::new();
    let mut top_slots = Vec::new();
    for top in 0..16u8 {
        let mut slots = Vec::new();
        for under in 0..16u8 {
            let node = leaf(
                &nibbles(&key(top, under, 1))[2..],
                &[top, under, 0xaa, 0xbb],
            );
            slots.push((usize::from(under), reference(&node)));
            entries.push(node);
        }
        let node = branch(&slots, &[]);
        assert_eq!(node.len(), 532);
        top_slots.push((usize::from(top), reference(&node)));
        entries.push(node);
    }
    let root = branch(&top_slots, &[]);
    assert_eq!(root.len(), 532);
    let hash = support::keccak(&root);
    entries.push(root);
    (entries, hash)
}

fn outcome(result: Result<B256, StateError>) -> String {
    match result {
        Ok(root) => format!("{:?}", root.0),
        Err(error) => format!("{error:?}"),
    }
}

/// The root after `writes` with the lean pass, which must be the general walk's.
fn check(entries: &[Vec<u8>], root: &B256, writes: &[(Vec<u8>, Vec<u8>)], what: &str) {
    let writes: Vec<(&[u8], &[u8])> = writes
        .iter()
        .map(|(key, value)| (key.as_slice(), value.as_slice()))
        .collect();
    for dispatch in [Dispatch::Auto, Dispatch::Sequential] {
        let mut tries = Tries::new(support::index(entries, &[]), TrieKind::Plain);
        assert!(tries.decode(root).is_ok());
        let (lean, lean_taken) =
            tries.root_after_writes_with(root, false, &writes, &HostCrypto, dispatch);
        let mut tries = Tries::new(support::index(entries, &[]), TrieKind::Plain);
        assert!(tries.decode(root).is_ok());
        let (general, general_taken) =
            tries.root_after_writes_general(root, false, &writes, &HostCrypto, dispatch);
        assert!(lean.is_ok(), "{what} {dispatch:?}: {lean:?}");
        assert_eq!(
            (outcome(lean), lean_taken),
            (outcome(general), general_taken),
            "{what} {dispatch:?}"
        );
    }
}

#[test]
fn a_changed_slot_in_every_block_hashes_as_the_general_walk() {
    let (entries, root) = two_levels();
    for top in 0..16u8 {
        for under in 0..16u8 {
            let value = vec![top ^ 0x55, under, 0x01];
            check(
                &entries,
                &root,
                &[(key(top, under, 1), value)],
                &format!("write at {top}/{under}"),
            );
        }
    }
}

#[test]
fn deletions_and_new_keys_through_full_branches_hash_as_the_general_walk() {
    let (entries, root) = two_levels();
    for top in 0..16u8 {
        for under in [0u8, 3, 4, 8, 9, 12, 13, 15] {
            // A deletion empties the lower branch's slot and changes the root's.
            check(
                &entries,
                &root,
                &[(key(top, under, 1), Vec::new())],
                &format!("deletion at {top}/{under}"),
            );
            // A new key under a leaf turns the slot into a deeper node.
            check(
                &entries,
                &root,
                &[(key(top, under, 2), vec![0x42; 40])],
                &format!("new key at {top}/{under}"),
            );
        }
    }
}

#[test]
fn write_sets_across_full_branches_hash_as_the_general_walk() {
    let (entries, root) = two_levels();
    let mut state = 0x6c65_616e_u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for round in 0..400 {
        let count = 1 + (next() % 12) as usize;
        let writes: Vec<(Vec<u8>, Vec<u8>)> = (0..count)
            .map(|_| {
                let (top, under) = ((next() % 16) as u8, (next() % 16) as u8);
                let seed = if next() % 4 == 0 { 3 } else { 1 };
                let value = match next() % 5 {
                    0 => Vec::new(),
                    length => vec![(next() % 251) as u8; length as usize * 9],
                };
                (key(top, under, seed), value)
            })
            .collect();
        check(&entries, &root, &writes, &format!("round {round}"));
    }
}
