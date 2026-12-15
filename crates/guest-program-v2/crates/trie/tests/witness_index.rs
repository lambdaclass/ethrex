//! The witness index and decoding beyond the spec's own vectors (`build_node_db`,
//! `build_code_db`, `decode_witness_to_mpt`, `_check_secured_path`): two separate databases,
//! duplicated and empty entries, nodes shared between tries, and a reference chain of any depth
//! in a plain trie, which a secured one ends at depth 64.

mod support;

use crypto::{HostCrypto, KECCAK_EMPTY};
use primitives::{Address, B256, U256};
use support::*;
use trie::{DecodeError, Placeholder, StateError, TrieKind, Tries, WitnessState};

/// Two leaves of at least 32 bytes under slots 1 and 2 of a root branch, and their keys.
struct TwoLeaves {
    root: Vec<u8>,
    one: Vec<u8>,
    two: Vec<u8>,
    key_one: [u8; 32],
    key_two: [u8; 32],
}

fn two_leaf_trie() -> TwoLeaves {
    let key_one = [0x1a; 32];
    let key_two = [0x2b; 32];
    let one = leaf(&nibbles(&key_one)[1..], &[0x01; 40]);
    let two = leaf(&nibbles(&key_two)[1..], &[0x02; 40]);
    let root = branch(&[(1, reference(&one)), (2, reference(&two))], &[]);
    TwoLeaves {
        root,
        one,
        two,
        key_one,
        key_two,
    }
}

#[test]
fn witness_index_trie_reference_never_resolves_to_a_code_entry() {
    let TwoLeaves {
        root,
        one,
        two,
        key_one,
        key_two,
    } = two_leaf_trie();
    // The leaf under slot 1 is a code entry only: the trie sees a placeholder there.
    let state = vec![root.clone(), two.clone()];
    let codes = vec![one.clone()];
    let mut tries = Tries::new(index(&state, &codes), TrieKind::Secured);
    let decoded = tries.decode(&keccak(&root)).unwrap();
    assert_eq!(tries.get(decoded, &key_one), Err(Placeholder));
    assert_eq!(tries.get(decoded, &key_two), Ok(Some(&[0x02; 40][..])));
    assert_eq!(tries.index().code(&keccak(&one)), Some(&one[..]));
    assert_eq!(tries.index().node(&keccak(&one)), None);
    // A root that is only a code entry is missing from the node database.
    assert_eq!(tries.decode(&keccak(&one)), Err(DecodeError::MissingRoot));
    // As a state entry it resolves, and a code hash never resolves to a state entry.
    let state = vec![root.clone(), one.clone(), two.clone()];
    let mut tries = Tries::new(index(&state, &[]), TrieKind::Secured);
    let decoded = tries.decode(&keccak(&root)).unwrap();
    assert_eq!(tries.get(decoded, &key_one), Ok(Some(&[0x01; 40][..])));
    let witness = WitnessState::new(index(&state, &[]), B256::ZERO);
    assert_eq!(witness.code(&keccak(&one)), Err(StateError::MissingCode));
}

#[test]
fn witness_index_duplicated_entry_decodes() {
    let TwoLeaves {
        root,
        one,
        two,
        key_one,
        key_two,
    } = two_leaf_trie();
    let once = [root.clone(), one.clone(), two.clone()];
    let twice: Vec<Vec<u8>> = once.iter().chain(once.iter().rev()).cloned().collect();
    let mut tries = Tries::new(index(&twice, &[]), TrieKind::Secured);
    assert_eq!(tries.index().node_count(), 3);
    let decoded = tries.decode(&keccak(&root)).unwrap();
    assert_eq!(tries.get(decoded, &key_one), Ok(Some(&[0x01; 40][..])));
    assert_eq!(tries.get(decoded, &key_two), Ok(Some(&[0x02; 40][..])));
    assert_eq!(
        tries.arena().checked_nodes(),
        3,
        "each distinct node is checked once"
    );
}

#[test]
fn witness_index_empty_and_unreferenced_entries_are_accepted() {
    let TwoLeaves {
        root,
        one,
        two,
        key_one,
        ..
    } = two_leaf_trie();
    let unreferenced = leaf(&[1, 2, 3], &[0x09; 40]);
    let state = vec![
        vec![],
        two.clone(),
        unreferenced.clone(),
        one.clone(),
        root.clone(),
        vec![],
    ];
    let codes = vec![vec![], vec![0x60, 0x00]];
    let mut witness = WitnessState::new(index(&state, &codes), keccak(&root));
    let root_child = witness.decode_state_trie().unwrap();
    assert_eq!(witness.tries().index().node(&KECCAK_EMPTY), Some(&[][..]));
    assert_eq!(witness.code(&KECCAK_EMPTY), Ok(&[][..]));
    assert_eq!(witness.code(&keccak(&[0x60, 0x00])), Ok(&[0x60, 0x00][..]));
    // The decode checks the root alone, a read the nodes it reaches, and the unreferenced
    // entry is never checked.
    assert_eq!(witness.tries().arena().checked_nodes(), 1);
    assert_eq!(
        witness.tries_mut().get(root_child, &key_one),
        Ok(Some(&[0x01; 40][..]))
    );
    assert_eq!(witness.tries().arena().checked_nodes(), 2);
}

#[test]
fn witness_index_10000_level_reference_chain_decodes() {
    // A plain trie has no depth bound: reaching every position checks each node, on the heap.
    let entries = reference_chain(10_000);
    let mut tries = Tries::new(index(&entries, &[]), TrieKind::Plain);
    let root = tries.decode(&keccak(&entries[0])).unwrap();
    assert_eq!(tries.arena().checked_nodes(), 1);
    assert_eq!(tries.resolve_all(&keccak(&entries[0])), Ok(root));
    assert_eq!(tries.arena().checked_nodes(), 10_000);
    // The walk down slot 0 ends at depth 64 on a branch without a value; slot 1 at any level
    // is the absent node.
    assert_eq!(tries.get(root, &[0x00; 32]), Ok(None));
    let mut through_one = [0x00; 32];
    through_one[20] = 0x01;
    assert_eq!(tries.get(root, &through_one), Err(Placeholder));
    // Decoding again reads the root's summary.
    assert_eq!(tries.decode(&keccak(&entries[0])), Ok(root));
    assert_eq!(tries.arena().checked_nodes(), 10_000);
    // Secured, its branch at depth 64 fails (`_check_secured_path`): a branch needs `d < 64`, and a
    // read down slot 0 reaches it. The chain of 64 branches ends at depth 63 and decodes.
    let mut secured = Tries::new(index(&entries, &[]), TrieKind::Secured);
    let top = secured.decode(&keccak(&entries[0])).unwrap();
    assert_eq!(secured.get(top, &[0x00; 32]), Err(Placeholder));
    assert_eq!(
        secured.decode(&keccak(&entries[0])),
        Err(DecodeError::Malformed)
    );
    let mut secured = Tries::new(index(&entries, &[]), TrieKind::Secured);
    assert_eq!(
        secured.resolve_all(&keccak(&entries[0])),
        Err(DecodeError::Malformed)
    );
    let entries = reference_chain(64);
    let mut secured = Tries::new(index(&entries, &[]), TrieKind::Secured);
    assert!(secured.resolve_all(&keccak(&entries[0])).is_ok());
    let entries = reference_chain(65);
    let mut secured = Tries::new(index(&entries, &[]), TrieKind::Secured);
    assert_eq!(
        secured.resolve_all(&keccak(&entries[0])),
        Err(DecodeError::Malformed)
    );
}

#[test]
fn witness_index_node_shared_by_two_tries_decodes_once() {
    // Two storage tries whose roots share a subtree: the second trie's reach reuses its check.
    let shared = leaf(&[3; 63], &[0x33; 40]);
    let left = branch(
        &[
            (3, reference(&shared)),
            (4, reference(&leaf(&[4; 63], &[4; 40]))),
        ],
        &[],
    );
    let right = branch(
        &[
            (3, reference(&shared)),
            (5, reference(&leaf(&[5; 63], &[5; 40]))),
        ],
        &[],
    );
    let state = vec![
        left.clone(),
        right.clone(),
        shared.clone(),
        leaf(&[4; 63], &[4; 40]),
        leaf(&[5; 63], &[5; 40]),
    ];
    let mut tries = Tries::new(index(&state, &[]), TrieKind::Secured);
    tries.resolve_all(&keccak(&left)).unwrap();
    assert_eq!(tries.arena().checked_nodes(), 3);
    let right_root = tries.resolve_all(&keccak(&right)).unwrap();
    assert_eq!(
        tries.arena().checked_nodes(),
        5,
        "the shared leaf is not checked again"
    );
    let key = [0x33; 32];
    assert_eq!(tries.get(right_root, &key), Ok(Some(&[0x33; 40][..])));
}

#[test]
fn witness_index_failed_decode_leaves_the_input_false() {
    // A malformed node below a valid root: the read that reaches it fails, and every decode
    // after it.
    let bad = list(&[string(&[1]), string(&[2]), string(&[3])]);
    let root = branch(
        &[
            (1, reference(&bad)),
            (2, reference(&leaf(&[2; 63], &[2; 40]))),
        ],
        &[],
    );
    let state = vec![root.clone(), bad.clone(), leaf(&[2; 63], &[2; 40])];
    let mut tries = Tries::new(index(&state, &[]), TrieKind::Secured);
    let top = tries.decode(&keccak(&root)).unwrap();
    assert_eq!(tries.get(top, &[0x22; 32]), Ok(Some(&[2; 40][..])));
    assert_eq!(tries.get(top, &[0x11; 32]), Err(Placeholder));
    assert_eq!(tries.decode(&keccak(&root)), Err(DecodeError::Malformed));
    assert_eq!(tries.decode(&keccak(&root)), Err(DecodeError::Malformed));
}

#[test]
fn witness_state_reads_accounts_and_slots_through_the_caches() {
    let address = Address([0x42; 20]);
    let slot = B256([0x07; 32]);
    let storage_leaf = leaf(&nibbles(&keccak(&slot.0).0), &string(&[0x2a]));
    let mut account = Vec::new();
    for field in [
        string(&[0x01]),
        string(&[0x03, 0xe8]),
        reference(&storage_leaf),
        string(&[]),
    ] {
        account.extend(field);
    }
    let mut account_rlp = Vec::new();
    primitives::rlp::write_list_header(&mut account_rlp, account.len());
    account_rlp.extend(account);
    let account_leaf = leaf(&nibbles(&keccak(&address.0).0), &account_rlp);
    let state = vec![account_leaf.clone(), storage_leaf.clone()];
    let mut witness = WitnessState::new(index(&state, &[]), keccak(&account_leaf));
    let read = witness.account(&address, &HostCrypto).unwrap().unwrap();
    assert_eq!(read.nonce, U256::ONE);
    assert_eq!(read.balance, U256::from_u64(1000));
    assert_eq!(read.code_hash, KECCAK_EMPTY);
    assert_eq!(
        witness.storage_root(&address, &HostCrypto),
        Ok(keccak(&storage_leaf))
    );
    assert_eq!(
        witness.storage(&address, &slot, &HostCrypto),
        Ok(U256::from_u64(42))
    );
    assert_eq!(
        witness.storage(&address, &B256::ZERO, &HostCrypto),
        Ok(U256::ZERO)
    );
    let other = Address([0x43; 20]);
    assert_eq!(witness.account(&other, &HostCrypto), Ok(None));
    assert_eq!(witness.storage(&other, &slot, &HostCrypto), Ok(U256::ZERO));
    // A storage root the witness lacks fails at its first read, not before.
    let missing = leaf(&nibbles(&keccak(&address.0).0), &{
        let mut fields = Vec::new();
        for field in [string(&[]), string(&[]), string(&[0x99; 32]), string(&[])] {
            fields.extend(field);
        }
        let mut out = Vec::new();
        primitives::rlp::write_list_header(&mut out, fields.len());
        out.extend(fields);
        out
    });
    let state = vec![missing.clone()];
    let mut witness = WitnessState::new(index(&state, &[]), keccak(&missing));
    assert!(witness.account(&address, &HostCrypto).unwrap().is_some());
    assert_eq!(
        witness.storage(&address, &slot, &HostCrypto),
        Err(StateError::MissingStorageRoot)
    );
    let mut empty = WitnessState::new(index(&[], &[]), keccak(b"no such root"));
    assert_eq!(empty.decode_state_trie(), Err(StateError::MissingStateRoot));
    assert_eq!(
        empty.account(&address, &HostCrypto),
        Err(StateError::MissingStateRoot)
    );
}
