//! The post-state root's account-trie dispatch through `post_state_root` and a block diff, so
//! the read that decides between the batch and one write at a time is the guest's own.

mod support;

use crypto::HostCrypto;
use primitives::{Address, B256, U256};
use support::{branch, compact, index, keccak, leaf, list, nibbles, reference, string};
use trie::post_state::{Dispatch, Taken};
use trie::{Account, BlockDiff, StateError, TrieKind, Tries, WitnessState};

fn account_value(account: &Account) -> Vec<u8> {
    let integer = |value: &U256| {
        let bytes = value.to_be_bytes();
        let start = bytes.iter().position(|byte| *byte != 0).unwrap_or(32);
        string(&bytes[start..])
    };
    list(&[
        integer(&account.nonce),
        integer(&account.balance),
        string(&trie::EMPTY_TRIE_ROOT.0),
        string(&account.code_hash.0),
    ])
}

struct AccountsDiff(Vec<(Address, Option<Account>)>);

impl BlockDiff for AccountsDiff {
    fn accounts(&self) -> impl Iterator<Item = (Address, Option<Account>)> {
        self.0.iter().copied()
    }

    fn storage_addresses(&self) -> impl Iterator<Item = Address> {
        std::iter::empty()
    }

    fn slots(&self, _: &Address) -> impl Iterator<Item = (B256, U256)> {
        std::iter::empty()
    }

    fn cleared(&self) -> impl Iterator<Item = Address> {
        std::iter::empty()
    }

    fn is_cleared(&self, _: &Address) -> bool {
        false
    }

    fn has_account_change(&self, address: &Address) -> bool {
        self.0.iter().any(|(changed, _)| changed == address)
    }

    fn has_storage_changes(&self, _: &Address) -> bool {
        false
    }
}

fn account(balance: u64) -> Account {
    Account {
        nonce: U256::from_u64(1),
        balance: U256::from_u64(balance),
        code_hash: crypto::KECCAK_EMPTY,
    }
}

/// Two addresses whose hashed keys start with different nibbles, and a third nibble for the
/// placeholder.
fn layout() -> (Address, Address, usize, usize, usize) {
    let first_nibble = |address: &Address| usize::from(keccak(&address.0).0[0] >> 4);
    let numbered = |i: u8| {
        let mut address = [0u8; 20];
        address[19] = i;
        Address(address)
    };
    let held = numbered(1);
    let held_nibble = first_nibble(&held);
    let created = (2..=255)
        .map(numbered)
        .find(|address| first_nibble(address) != held_nibble)
        .expect("an address under another nibble");
    let created_nibble = first_nibble(&created);
    let placeholder_nibble = (0..16)
        .find(|nibble| *nibble != held_nibble && *nibble != created_nibble)
        .expect("a free nibble");
    (
        held,
        created,
        held_nibble,
        created_nibble,
        placeholder_nibble,
    )
}

/// A root branch holding the leaf of `held` and a placeholder, the witness entries for it, and
/// the leaf `created` would get.
fn witness(
    held: &Address,
    created: &Address,
    held_nibble: usize,
    placeholder_nibble: usize,
) -> (Vec<Vec<u8>>, Vec<u8>, Vec<u8>) {
    let placeholder = string(&keccak(b"absent").0);
    let held_leaf = leaf(
        &nibbles(&keccak(&held.0).0)[1..],
        &account_value(&account(1)),
    );
    let root = branch(
        &[
            (held_nibble, reference(&held_leaf)),
            (placeholder_nibble, placeholder.clone()),
        ],
        &[],
    );
    let created_leaf = leaf(
        &nibbles(&keccak(&created.0).0)[1..],
        &account_value(&account(2)),
    );
    (vec![root.clone(), held_leaf], root, created_leaf)
}

fn post_state_root(order: &[(Address, Option<Account>)]) -> Result<B256, StateError> {
    let (held, created, held_nibble, _, placeholder_nibble) = layout();
    let (entries, root, _) = witness(&held, &created, held_nibble, placeholder_nibble);
    let mut state = WitnessState::new(index(&entries, &[]), keccak(&root));
    for address in [held, created] {
        state
            .account(&address, &crypto::HostCrypto)
            .expect("both accounts read");
    }
    state.post_state_root(&AccountsDiff(order.to_vec()), &crypto::HostCrypto)
}

#[test]
fn a_held_account_deletion_before_an_insert_fails_on_the_collapse() {
    // The spec deletes the held account first: the root branch keeps only the placeholder and
    // collapses onto it, which fails. A batch would keep the placeholder beside the new leaf
    // and return a root; the dispatcher must replay the writes one at a time.
    let (held, created, ..) = layout();
    let outcome = post_state_root(&[(held, None), (created, Some(account(2)))]);
    assert!(
        matches!(outcome, Err(StateError::Placeholder)),
        "got {outcome:?}"
    );
}

#[test]
fn the_same_writes_with_the_insert_first_give_the_branch_root() {
    // Inserted first, the new leaf keeps the branch at two children when the held account goes.
    let (held, created, _, created_nibble, placeholder_nibble) = layout();
    let (_, _, created_leaf) = witness(&held, &created, 0, placeholder_nibble);
    let expected = keccak(&branch(
        &[
            (created_nibble, reference(&created_leaf)),
            (placeholder_nibble, string(&keccak(b"absent").0)),
        ],
        &[],
    ));
    let outcome = post_state_root(&[(created, Some(account(2))), (held, None)]);
    assert_eq!(outcome.expect("a root"), expected);
}

/// A 32-byte key whose first nibble is `slot`, the rest set by it.
fn slot_key(slot: u8) -> [u8; 32] {
    let mut key = [0u8; 32];
    for (at, byte) in key.iter_mut().enumerate() {
        *byte = (at as u8).wrapping_mul(37).wrapping_add(slot);
    }
    key[0] = (slot << 4) | 5;
    key
}

/// A plain trie whose root branch holds a leaf of 40 bytes under each of `leaves`' slots and a
/// placeholder under each of `placeholders`': its witness entries, root first, and root hash.
fn root_of(leaves: &[u8], placeholders: &[u8]) -> (Vec<Vec<u8>>, B256) {
    let mut slots = Vec::new();
    let mut entries = Vec::new();
    for &slot in leaves {
        let encoding = leaf(&nibbles(&slot_key(slot))[1..], &[0x4a; 40]);
        slots.push((usize::from(slot), reference(&encoding)));
        entries.push(encoding);
    }
    for &slot in placeholders {
        slots.push((usize::from(slot), string(&keccak(&[slot]).0)));
    }
    slots.sort_by_key(|(slot, _)| *slot);
    let root = branch(&slots, &[]);
    let hash = keccak(&root);
    entries.insert(0, root);
    (entries, hash)
}

/// `writes` (a slot's key, deleted when the value is empty) on the trie, dispatched as asked:
/// the outcome and the path taken, each on a fresh decode.
fn dispatched(
    entries: &[Vec<u8>],
    root: &B256,
    writes: &[(u8, &[u8])],
    dispatch: Dispatch,
) -> (Result<B256, StateError>, Taken) {
    let keys: Vec<[u8; 32]> = writes.iter().map(|(slot, _)| slot_key(*slot)).collect();
    let writes: Vec<(&[u8], &[u8])> = keys
        .iter()
        .zip(writes)
        .map(|(key, (_, value))| (key.as_slice(), *value))
        .collect();
    let mut tries = Tries::new(index(entries, &[]), TrieKind::Plain);
    tries.root_after_writes_with(root, false, &writes, &HostCrypto, dispatch)
}

/// The automatic dispatch's outcome and path, and the outcome of the writes in order.
fn auto_and_in_order(
    leaves: &[u8],
    placeholders: &[u8],
    writes: &[(u8, &[u8])],
) -> ((Result<B256, StateError>, Taken), Result<B256, StateError>) {
    let (entries, root) = root_of(leaves, placeholders);
    let auto = dispatched(&entries, &root, writes, Dispatch::Auto);
    let (in_order, _) = dispatched(&entries, &root, writes, Dispatch::Sequential);
    (auto, in_order)
}

#[test]
fn a_held_deletion_before_an_insert_batches_when_its_branch_keeps_two_children() {
    // The root keeps slots 2 and 9 when slot 4's leaf goes: no collapse to resolve.
    let ((auto, taken), in_order) =
        auto_and_in_order(&[2, 4, 9], &[], &[(4, &[]), (12, &[0x51; 40])]);
    assert_eq!(taken, Taken::Batch);
    assert_eq!(auto.expect("a root"), in_order.expect("a root"));
}

#[test]
fn a_held_deletion_before_an_insert_batches_when_the_other_child_resolves() {
    // The spec collapses the root onto slot 9's leaf, which the witness holds, before the
    // insert refills it: that resolve cannot fail, so the batch's root is the spec's.
    let ((auto, taken), in_order) = auto_and_in_order(&[4, 9], &[], &[(4, &[]), (12, &[0x51; 40])]);
    assert_eq!(taken, Taken::Batch);
    assert_eq!(auto.expect("a root"), in_order.expect("a root"));
}

#[test]
fn a_held_deletion_before_an_insert_replays_when_the_other_child_is_absent() {
    // The collapse resolves the placeholder in slot 9 and fails; the batch would not reach it.
    let ((auto, taken), in_order) = auto_and_in_order(&[4], &[9], &[(4, &[]), (12, &[0x51; 40])]);
    assert_eq!(taken, Taken::Sequential);
    assert!(matches!(auto, Err(StateError::Placeholder)), "got {auto:?}");
    assert!(
        matches!(in_order, Err(StateError::Placeholder)),
        "got {in_order:?}"
    );
}

#[test]
fn two_held_deletions_before_an_insert_replay() {
    // Two deletions may empty a branch between them; the dispatcher does not weigh them.
    let ((auto, taken), in_order) =
        auto_and_in_order(&[2, 4, 9], &[], &[(4, &[]), (9, &[]), (12, &[0x51; 40])]);
    assert_eq!(taken, Taken::Sequential);
    assert_eq!(auto.expect("a root"), in_order.expect("a root"));
}

#[test]
fn a_held_deletion_after_the_last_insert_batches_beside_an_absent_child() {
    // Inserted first, the new leaf keeps the root at two children when slot 4's goes: the spec
    // never resolves the placeholder, and the batch gives its root.
    let ((auto, taken), in_order) = auto_and_in_order(&[4], &[9], &[(12, &[0x51; 40]), (4, &[])]);
    assert_eq!(taken, Taken::Batch);
    assert_eq!(auto.expect("a root"), in_order.expect("a root"));
}

#[test]
fn a_held_deletion_before_an_insert_replays_when_the_other_childs_path_is_lenient() {
    // Slot 9's leaf spells its odd path's flag with bit 0x4 set, which decode reads past
    // (`compact_to_nibbles`). The spec's collapse onto it, and the split the insert makes after,
    // write it again in the canonical form; a batch keeps its witness bytes, so its root differs.
    let leaf_for = |slot: u8, lenient: bool| {
        let mut path = compact(&nibbles(&slot_key(slot))[1..], true);
        if lenient {
            path[0] |= 0x40;
        }
        list(&[string(&path), string(&[0x4a; 40])])
    };
    let held = leaf_for(4, false);
    let other = leaf_for(9, true);
    let root = branch(&[(4, reference(&held)), (9, reference(&other))], &[]);
    let hash = keccak(&root);
    let entries = vec![root, held, other];
    let writes: &[(u8, &[u8])] = &[(4, &[]), (12, &[0x51; 40])];
    let (auto, taken) = dispatched(&entries, &hash, writes, Dispatch::Auto);
    let (in_order, _) = dispatched(&entries, &hash, writes, Dispatch::Sequential);
    let (forced, _) = dispatched(&entries, &hash, writes, Dispatch::Batch);
    assert_eq!(taken, Taken::Sequential);
    let in_order = in_order.expect("a root");
    assert_eq!(auto.expect("a root"), in_order);
    assert_ne!(forced.expect("a root"), in_order);
}

#[test]
fn a_held_deletion_replays_when_the_other_child_is_malformed_where_the_spec_never_reaches_it() {
    // Slot 9 holds a node of three items, malformed, which only a reach checks. Inserted first,
    // slot 12's leaf keeps the root at two children when slot 4's goes, so the spec never
    // resolves slot 9 and the writes succeed. The dispatcher's check reaches it, finds it
    // malformed and replays the writes, which must leave nothing behind that changes them.
    let held = leaf(&nibbles(&slot_key(4))[1..], &[0x4a; 40]);
    let malformed = list(&[string(&[1; 12]), string(&[2; 12]), string(&[3; 12])]);
    assert!(malformed.len() >= 32);
    let root = branch(&[(4, reference(&held)), (9, reference(&malformed))], &[]);
    let hash = keccak(&root);
    let entries = vec![root, held, malformed];
    let writes: &[(u8, &[u8])] = &[(12, &[0x51; 40]), (4, &[]), (13, &[0x52; 40])];
    let (auto, taken) = dispatched(&entries, &hash, writes, Dispatch::Auto);
    let (in_order, _) = dispatched(&entries, &hash, writes, Dispatch::Sequential);
    assert_eq!(taken, Taken::Sequential);
    assert_eq!(auto.expect("a root"), in_order.expect("a root"));
}
