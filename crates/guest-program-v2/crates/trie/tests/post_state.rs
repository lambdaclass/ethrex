//! Writes into decoded tries and the post-state root against the spec, on vectors computed
//! with execution-specs at tests-zkevm@v21.0.7 (`data/spec-mutation-root.json`): the mutation
//! and root cases of the spec's `test_incremental_mpt.py` and
//! `test_witness_state.py::TestComputeStateRoot`, the replay order of `compute_state_root`, and
//! one `trie_case_*` test per child-reference case of `_encode_mutable_node_to_extended` and per
//! node shape of `_decode_witness_node` and `_resolve` under writes. A vector's `not` roots are
//! what a guest with the case's mistake computes; each must differ from the spec's.
//!
//! The `sharing_` tests run the vectors of `data/sharing.json`: writes through nodes two
//! positions share, two accounts with one storage root or two parents of one node, which the
//! guest decodes once and the spec once per position. One `sharing_` test per vector.
//!
//! The spec decodes a node when a write reaches it, and so does the guest: a malformed node no
//! write reaches leaves the root to be computed, and one a write reaches fails it as `error`.

use crypto::{Crypto, HostCrypto};
use primitives::{Address, B256, U256, hex};
use trie::{
    Account, BlockDiff, DecodeError, StateError, TrieKind, Tries, WitnessIndex, WitnessState,
};

const VECTORS: &str = include_str!("data/spec-mutation-root.json");
const SHARING: &str = include_str!("data/sharing.json");

struct Vector {
    kind: String,
    name: String,
    fields: Vec<String>,
}

fn vectors() -> Vec<Vector> {
    parse(VECTORS, "spec-mutation-root.json")
}

fn sharing_vectors() -> Vec<Vector> {
    parse(SHARING, "sharing.json")
}

fn parse(text: &str, file: &str) -> Vec<Vector> {
    let count: usize = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("\"count\": "))
        .and_then(|count| count.trim_end_matches(',').parse().ok())
        .unwrap_or_else(|| panic!("{file} has a count line"));
    let vectors: Vec<Vector> = text
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("[\""))
        .map(|line| {
            // Every field is a quoted string without quotes inside.
            let mut fields: Vec<String> = line
                .split('"')
                .skip(1)
                .step_by(2)
                .map(str::to_string)
                .collect();
            let rest = fields.split_off(2);
            Vector {
                kind: fields[0].clone(),
                name: fields[1].clone(),
                fields: rest,
            }
        })
        .collect();
    assert_eq!(
        vectors.len(),
        count,
        "vector lines and the count line disagree"
    );
    vectors
}

fn bytes(text: &str) -> Vec<u8> {
    hex::decode(text).unwrap_or_else(|| panic!("not hex: {text}"))
}

fn b256(text: &str) -> B256 {
    B256::from_slice(&bytes(text)).expect("32 bytes")
}

fn address(text: &str) -> Address {
    Address::from_slice(&bytes(text)).expect("20 bytes")
}

fn u256(text: &str) -> U256 {
    let padded = format!("{text:0>64}");
    U256::from_be_slice(&bytes(&padded)).expect("at most 32 bytes")
}

/// `(tag, values)` items after the leading fields.
fn tagged(fields: &[String]) -> Vec<(&str, &[String])> {
    let arity = |tag: &str| match tag {
        "entry" | "delete" | "not" | "read" | "account-deleted" | "storage" | "clear" => 1,
        "set" | "slot" => 2,
        "account" => 4,
        other => panic!("unknown item {other}"),
    };
    let mut items = Vec::new();
    let mut at = 0;
    while at < fields.len() {
        let tag = fields[at].as_str();
        let count = arity(tag);
        items.push((tag, &fields[at + 1..at + 1 + count]));
        at += 1 + count;
    }
    items
}

fn of(items: &[(&str, &[String])], wanted: &str) -> Vec<Vec<u8>> {
    items
        .iter()
        .filter(|(tag, _)| *tag == wanted)
        .map(|(_, values)| bytes(&values[0]))
        .collect()
}

fn index(entries: &[Vec<u8>]) -> WitnessIndex<'_> {
    WitnessIndex::build(
        entries.iter().map(Vec::as_slice),
        [].iter().copied(),
        &HostCrypto,
    )
}

fn root_outcome(result: Result<B256, StateError>) -> String {
    match result {
        Ok(root) => format!("root:{}", hex::encode(&root.0)),
        Err(StateError::Placeholder) => "placeholder".to_string(),
        Err(_) => "error".to_string(),
    }
}

fn kind_of(secured: &str) -> TrieKind {
    if secured == "secured" {
        TrieKind::Secured
    } else {
        TrieKind::Plain
    }
}

/// The guest's outcome of a `mutation` vector.
fn run_mutation(vector: &Vector) -> String {
    let [secured, root, _, rest @ ..] = vector.fields.as_slice() else {
        panic!("{}: short mutation vector", vector.name);
    };
    let items = tagged(rest);
    let entries = of(&items, "entry");
    let root = b256(root);
    let mut tries = Tries::new(index(&entries), kind_of(secured));
    match tries.decode(&root) {
        Err(DecodeError::MissingRoot) => return "missing-root".to_string(),
        // Where the spec's write reaches the malformed node, it fails: `error`.
        Err(DecodeError::Malformed) => return "error".to_string(),
        Ok(_) => {}
    }
    let writes: Vec<(Vec<u8>, Vec<u8>)> = items
        .iter()
        .filter_map(|(tag, values)| match *tag {
            "set" => Some((bytes(&values[0]), bytes(&values[1]))),
            "delete" => Some((bytes(&values[0]), Vec::new())),
            _ => None,
        })
        .collect();
    let writes: Vec<(&[u8], &[u8])> = writes
        .iter()
        .map(|(key, value)| (key.as_slice(), value.as_slice()))
        .collect();
    root_outcome(tries.root_after_writes(&root, secured == "secured", &writes, &HostCrypto))
}

/// A block diff read from a `state-root` vector's items.
#[derive(Default)]
struct VectorDiff {
    accounts: Vec<(Address, Option<Account>)>,
    storage: Vec<(Address, Vec<(B256, U256)>)>,
    cleared: Vec<Address>,
}

impl BlockDiff for VectorDiff {
    fn accounts(&self) -> impl Iterator<Item = (Address, Option<Account>)> {
        self.accounts.iter().copied()
    }

    fn storage_addresses(&self) -> impl Iterator<Item = Address> {
        self.storage.iter().map(|(address, _)| *address)
    }

    fn slots(&self, address: &Address) -> impl Iterator<Item = (B256, U256)> {
        self.storage
            .iter()
            .filter(move |(owner, _)| owner == address)
            .flat_map(|(_, slots)| slots.iter().copied())
    }

    fn cleared(&self) -> impl Iterator<Item = Address> {
        self.cleared.iter().copied()
    }

    fn is_cleared(&self, address: &Address) -> bool {
        self.cleared.contains(address)
    }

    fn has_account_change(&self, address: &Address) -> bool {
        self.accounts.iter().any(|(changed, _)| changed == address)
    }

    fn has_storage_changes(&self, address: &Address) -> bool {
        self.storage.iter().any(|(owner, _)| owner == address)
    }
}

/// The guest's outcome of a `state-root` vector.
fn run_state_root(vector: &Vector) -> String {
    let [root, _, rest @ ..] = vector.fields.as_slice() else {
        panic!("{}: short state-root vector", vector.name);
    };
    let items = tagged(rest);
    let entries = of(&items, "entry");
    let mut state = WitnessState::new(index(&entries), b256(root));
    let mut diff = VectorDiff::default();
    for (tag, values) in &items {
        match *tag {
            "read" => {
                if state.account(&address(&values[0]), &HostCrypto).is_err() {
                    return "error".to_string();
                }
            }
            "account" => diff.accounts.push((
                address(&values[0]),
                Some(Account {
                    nonce: u256(&values[1]),
                    balance: u256(&values[2]),
                    code_hash: b256(&values[3]),
                }),
            )),
            "account-deleted" => diff.accounts.push((address(&values[0]), None)),
            "storage" => diff.storage.push((address(&values[0]), Vec::new())),
            "slot" => diff
                .storage
                .last_mut()
                .expect("a slot follows its storage item")
                .1
                .push((b256(&values[0]), u256(&values[1]))),
            "clear" => diff.cleared.push(address(&values[0])),
            _ => {}
        }
    }
    match state.post_state_root(&diff, &HostCrypto) {
        Ok(root) => format!("root:{}", hex::encode(&root.0)),
        // The generator does not tell `compute_state_root`'s failures apart.
        Err(_) => "error".to_string(),
    }
}

fn check(vector: &Vector) {
    let (got, want, rest) = match vector.kind.as_str() {
        "mutation" => (run_mutation(vector), &vector.fields[2], &vector.fields[3..]),
        "state-root" => (
            run_state_root(vector),
            &vector.fields[1],
            &vector.fields[2..],
        ),
        other => panic!("{}: unknown vector kind {other}", vector.name),
    };
    assert_eq!(&got, want, "{}", vector.name);
    for (_, wrong) in tagged(rest).iter().filter(|(tag, _)| *tag == "not") {
        assert_ne!(
            got,
            format!("root:{}", wrong[0]),
            "{}: the mistake's root",
            vector.name
        );
    }
}

fn named(name: &str) -> Vector {
    vectors()
        .into_iter()
        .find(|vector| vector.name == name)
        .unwrap_or_else(|| panic!("no vector {name}"))
}

fn check_named(name: &str) {
    check(&named(name));
}

/// Checks every vector, then fails naming each that does not match, not only the first.
fn check_all(vectors: &[Vector]) {
    let failed: Vec<&str> = vectors
        .iter()
        .filter(|vector| std::panic::catch_unwind(|| check(vector)).is_err())
        .map(|vector| vector.name.as_str())
        .collect();
    assert!(
        failed.is_empty(),
        "{} vectors differ: {failed:?}",
        failed.len()
    );
}

/// A vector the spec's write fails on a malformed node it reaches.
fn check_rejected(name: &str) {
    let vector = named(name);
    assert_eq!(run_mutation(&vector), "error", "{name}");
    check(&vector);
}

#[test]
fn mutation_root_vectors_match_the_spec() {
    let vectors = vectors();
    check_all(&vectors);
    let ported = vectors
        .iter()
        .filter(|vector| vector.name.starts_with("ported-"))
        .count();
    assert!(ported >= 24, "{ported} ported vectors");
}

#[test]
fn every_case_vector_has_its_own_test() {
    let source = include_str!("post_state.rs");
    for vector in vectors()
        .iter()
        .filter(|vector| vector.name.starts_with("case-"))
    {
        let test = format!(
            "fn trie_case_{}()",
            vector.name["case-".len()..].replace(['-'], "_")
        );
        assert!(source.contains(&test), "{} has no test {test}", vector.name);
    }
}

/// A 20-byte branch the witness references by hash, under a root branch an SSTORE into an
/// empty slot re-encodes. A reference below the root to a node shorter than a hash fails where
/// it is reached (`_resolve`): the spec's write does not reach it and keeps its witness hash
/// (root 17444f55), and so does the guest's lazy decode.
#[test]
fn trie_case_short_node_reached_by_hash_is_inlined() {
    let vector = named("case-short-node-reached-by-hash-is-inlined");
    assert!(run_mutation(&vector).starts_with("root:17444f55"));
    check(&vector);
}

/// A short node by hash (`_resolve`), which the spec's write does not reach.
#[test]
fn trie_case_short_branch_by_hash_beside_a_leaf_of_a_real_key() {
    check_named("case-short-branch-by-hash-beside-a-leaf-of-a-real-key");
}

/// An inline node of 32 bytes or more (`_decode_child_ref`: embedded exactly when shorter than
/// a hash), which the spec's write reaches.
#[test]
fn trie_case_inline_node_of_32_bytes_is_referenced_by_hash() {
    check_rejected("case-inline-node-of-32-bytes-is-referenced-by-hash");
}

/// A secured leaf whose path ends before nibble 64 (`_check_secured_path`), which the spec's write
/// does not reach.
#[test]
fn trie_case_short_leaf_with_ignored_hex_prefix_bits_is_re_encoded() {
    check_named("case-short-leaf-with-ignored-hex-prefix-bits-is-re-encoded");
}

#[test]
fn trie_case_node_shared_by_two_parents_changes_under_one() {
    check_named("case-node-shared-by-two-parents-changes-under-one");
}

#[test]
fn trie_case_equal_value_write_over_a_lenient_account_leaf() {
    check_named("case-equal-value-write-over-a-lenient-account-leaf");
}

/// A list as a branch's 17th item (`_decode_witness_node`), which the spec's write reaches.
#[test]
fn trie_case_equal_value_write_through_a_branch_with_a_list_value() {
    check_rejected("case-equal-value-write-through-a-branch-with-a-list-value");
}

/// A reference to the held entry `0x80` (`_resolve`), which the spec's write does not reach.
#[test]
fn trie_case_write_next_to_a_reference_to_a_present_0x80_entry() {
    check_named("case-write-next-to-a-reference-to-a-present-0x80-entry");
}

/// A value in a secured branch (`_check_secured_path`), which the spec's write reaches.
#[test]
fn trie_case_secured_branch_value_survives_an_equal_write_and_a_delete() {
    check_rejected("case-secured-branch-value-survives-an-equal-write-and-a-delete");
}

/// A value in a secured branch (`_check_secured_path`), which the spec's write reaches.
#[test]
fn trie_case_valued_branch_without_children_becomes_a_leaf() {
    check_rejected("case-valued-branch-without-children-becomes-a-leaf");
}

/// A secured leaf whose path ends before nibble 64 (`_check_secured_path`), which the spec's write
/// does not reach.
#[test]
fn trie_case_write_next_to_a_short_leaf() {
    check_named("case-write-next-to-a-short-leaf");
}

/// A secured leaf whose path ends before nibble 64 (`_check_secured_path`), which the spec's write
/// reaches.
#[test]
fn trie_case_write_diverging_inside_a_short_leaf() {
    check_rejected("case-write-diverging-inside-a-short-leaf");
}

/// A secured leaf whose path ends before nibble 64 (`_check_secured_path`), which the spec's write
/// reaches.
#[test]
fn trie_case_write_through_a_short_leaf_makes_a_valued_branch() {
    check_rejected("case-write-through-a-short-leaf-makes-a-valued-branch");
}

/// A secured leaf whose path runs past nibble 64 (`_check_secured_path`), which the spec's write
/// reaches.
#[test]
fn trie_case_key_ends_inside_a_65_nibble_leaf() {
    check_rejected("case-key-ends-inside-a-65-nibble-leaf");
}

/// A secured extension whose path runs past nibble 64 (`_check_secured_path`), which the spec's
/// write reaches.
#[test]
fn trie_case_key_ends_inside_a_65_nibble_extension() {
    check_rejected("case-key-ends-inside-a-65-nibble-extension");
}

/// An inline child no write reaches keeps its witness bytes, lenient hex-prefix flags included,
/// in its re-encoded parent (`_encode_mutable_node_to_extended`).
#[test]
fn trie_case_unreached_inline_child_keeps_its_witness_bytes() {
    check_named("case-unreached-inline-child-keeps-its-witness-bytes");
}

/// An equal-value write re-encodes the lenient extension it passes through, so the root moves.
#[test]
fn trie_case_equal_value_write_through_a_lenient_extension_re_encodes_it() {
    check_named("case-equal-value-write-through-a-lenient-extension-re-encodes-it");
}

/// A collapse onto an extension merges paths without resolving the extension's child, which
/// the witness does not hold.
#[test]
fn trie_case_collapse_onto_an_extension_over_an_absent_branch() {
    check_named("case-collapse-onto-an-extension-over-an-absent-branch");
}

#[test]
fn sharing_vectors_match_the_spec() {
    let vectors = sharing_vectors();
    check_all(&vectors);
    assert!(vectors.len() >= 9, "{} sharing vectors", vectors.len());
}

#[test]
fn every_sharing_vector_has_its_own_test() {
    let source = include_str!("post_state.rs");
    for vector in sharing_vectors() {
        let test = format!("fn {}()", vector.name.replace(['-'], "_"));
        assert!(source.contains(&test), "{} has no test {test}", vector.name);
    }
}

fn check_sharing(name: &str) {
    let vector = sharing_vectors()
        .into_iter()
        .find(|vector| vector.name == name)
        .unwrap_or_else(|| panic!("no sharing vector {name}"));
    check(&vector);
}

#[test]
fn sharing_one_storage_trie_written_at_different_slots() {
    check_sharing("sharing-one-storage-trie-written-at-different-slots");
}

#[test]
fn sharing_one_storage_trie_written_at_one_slot_with_two_values() {
    check_sharing("sharing-one-storage-trie-written-at-one-slot-with-two-values");
}

#[test]
fn sharing_a_deletion_collapses_onto_a_sibling_the_other_account_writes_through() {
    check_sharing("sharing-a-deletion-collapses-onto-a-sibling-the-other-account-writes-through");
}

#[test]
fn sharing_an_equal_value_write_in_one_account_and_a_changed_one_in_the_other() {
    check_sharing("sharing-an-equal-value-write-in-one-account-and-a-changed-one-in-the-other");
}

#[test]
fn sharing_equal_value_writes_in_both_accounts() {
    check_sharing("sharing-equal-value-writes-in-both-accounts");
}

#[test]
fn sharing_a_two_parent_node_written_through_both_parents() {
    check_sharing("sharing-a-two-parent-node-written-through-both-parents");
}

/// A parent's write inside an inline extension must not show under the other
/// parent, whose re-encoding of the node beside it inlines the extension as the witness had it.
#[test]
fn sharing_an_inline_extension_written_inside_by_one_parent_and_beside_by_the_other() {
    check_sharing(
        "sharing-an-inline-extension-written-inside-by-one-parent-and-beside-by-the-other",
    );
}

/// One parent's collapse merges the 32-byte extension the other parent writes into,
/// in both orders.
#[test]
fn sharing_a_deletion_collapses_onto_a_32_byte_extension_the_other_parent_writes_into() {
    check_sharing(
        "sharing-a-deletion-collapses-onto-a-32-byte-extension-the-other-parent-writes-into",
    );
}

#[test]
fn sharing_a_write_into_a_32_byte_extension_the_other_parent_collapses_onto() {
    check_sharing("sharing-a-write-into-a-32-byte-extension-the-other-parent-collapses-onto");
}

/// A node two tries share at different depths (`_check_secured_path`): its leaf fits the depth it
/// is decoded at first, and a later trie's write reaches it at another, where it fails.
#[test]
fn sharing_a_state_trie_inner_node_becomes_a_storage_root_through_a_slot() {
    check_sharing("sharing-a-state-trie-inner-node-becomes-a-storage-root-through-a-slot");
}

#[test]
fn sharing_a_state_trie_inner_node_becomes_a_storage_root_through_an_extension() {
    check_sharing("sharing-a-state-trie-inner-node-becomes-a-storage-root-through-an-extension");
}

#[test]
fn sharing_a_storage_root_becomes_an_inner_node_of_another_storage_trie_through_a_slot() {
    check_sharing(
        "sharing-a-storage-root-becomes-an-inner-node-of-another-storage-trie-through-a-slot",
    );
}

#[test]
fn sharing_a_storage_root_becomes_an_inner_node_of_another_storage_trie_through_an_extension() {
    check_sharing(
        "sharing-a-storage-root-becomes-an-inner-node-of-another-storage-trie-through-an-extension",
    );
}

#[test]
fn sharing_a_storage_trie_inner_node_is_another_accounts_storage_root_through_a_slot() {
    check_sharing(
        "sharing-a-storage-trie-inner-node-is-another-accounts-storage-root-through-a-slot",
    );
}

/// The shared node's leaf is inline at depth 10 in the first trie.
#[test]
fn sharing_a_storage_trie_inner_node_is_another_accounts_storage_root_through_an_extension() {
    check_sharing(
        "sharing-a-storage-trie-inner-node-is-another-accounts-storage-root-through-an-extension",
    );
}

/// The decoded arena is shared: writing a copy of a trie leaves the decoded trie as the reads
/// see it, and a second write from the same root starts from the witness again.
#[test]
fn writes_never_change_the_decoded_trie() {
    let vectors = vectors();
    let vector = vectors
        .iter()
        .find(|vector| vector.name == "case-node-shared-by-two-parents-changes-under-one")
        .unwrap();
    let items = tagged(&vector.fields[3..]);
    let entries = of(&items, "entry");
    let root = b256(&vector.fields[1]);
    let mut tries = Tries::new(index(&entries), kind_of(&vector.fields[0]));
    let decoded = tries.decode(&root).unwrap();
    let key = bytes("0333333333333333333333333333333333333333333333333333333333333333");
    let before = tries.get(decoded, &key).unwrap().map(<[u8]>::to_vec);
    let first = tries
        .root_after_writes(&root, false, &[(&key, &[0x0f; 40])], &HostCrypto)
        .unwrap();
    assert_eq!(
        tries.get(decoded, &key).unwrap().map(<[u8]>::to_vec),
        before
    );
    let again = tries
        .root_after_writes(&root, false, &[(&key, &[0x0f; 40])], &HostCrypto)
        .unwrap();
    assert_eq!(first, again);
    // No write gives the decoded root back, its hash kept.
    assert_eq!(
        tries.root_after_writes(&root, false, &[], &HostCrypto),
        Ok(root)
    );
    assert_eq!(HostCrypto.keccak256(&entries[0]), root);
}
