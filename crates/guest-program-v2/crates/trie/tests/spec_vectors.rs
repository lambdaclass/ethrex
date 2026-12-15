//! Witness decoding and reads against the spec, on vectors computed with execution-specs at
//! tests-zkevm@v21.0.7 (`data/spec-decode-read.json`): the decode and read cases of the spec's
//! `test_incremental_mpt.py` and `test_witness_state.py`, the node shapes of
//! `_decode_witness_node`, `_resolve`, `_check_secured_path` and `mpt_get`, the witness entries
//! `build_node_db` accepts, and the leniencies of `compact_to_nibbles` and
//! `_decode_account_from_leaf` with what still fails.
//!
//! The spec decodes a node when a read reaches it, and so does the guest, which checks the root
//! when the trie is decoded and each node below when a read reaches it: every read's outcome is
//! the spec's, `malformed` where the read reaches a malformed node.

use crypto::{Crypto, HostCrypto};
use primitives::{Address, B256, U256, hex};
use trie::{
    DecodeError, ReadError, StateError, TrieKind, Tries, WitnessIndex, WitnessState,
    compact_to_nibbles, decode_account, decode_storage_value,
};

const VECTORS: &str = include_str!("data/spec-decode-read.json");

struct Vector {
    kind: String,
    name: String,
    fields: Vec<String>,
}

fn vectors() -> Vec<Vector> {
    let count: usize = VECTORS
        .lines()
        .find_map(|line| line.trim().strip_prefix("\"count\": "))
        .and_then(|count| count.trim_end_matches(',').parse().ok())
        .expect("spec-decode-read.json has a count line");
    let vectors: Vec<Vector> = VECTORS
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("[\""))
        .map(|line| {
            // Every field is a quoted string without quotes inside, so the fields are the
            // odd pieces of a split on '"'.
            let mut fields: Vec<String> = line
                .split('"')
                .skip(1)
                .step_by(2)
                .map(str::to_string)
                .collect();
            assert!(fields.len() >= 3, "{line}");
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

fn u256(text: &str) -> U256 {
    let digits = bytes(&format!("{text:0>64}"));
    U256::from_be_slice(&digits).expect("at most 32 bytes")
}

/// `(tag, values)` items after the leading fields; `arity` gives each tag's value count.
fn tagged(fields: &[String], arity: impl Fn(&str) -> usize) -> Vec<(&str, &[String])> {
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

fn index_of<'a>(entries: &'a [Vec<u8>], codes: &'a [Vec<u8>]) -> WitnessIndex<'a> {
    WitnessIndex::build(
        entries.iter().map(Vec::as_slice),
        codes.iter().map(Vec::as_slice),
        &HostCrypto,
    )
}

/// A trie vector's verdict: `missing-root`, or `malformed` when a read of the spec's reaches a
/// malformed node, or `ok`.
fn trie_verdict(vector: &Vector) -> &'static str {
    let [_, _, verdict, rest @ ..] = vector.fields.as_slice() else {
        panic!("{}: short trie vector", vector.name);
    };
    let items = tagged(rest, |tag| if tag == "read" { 2 } else { 1 });
    let malformed_read = items
        .iter()
        .any(|(tag, read)| *tag == "read" && read[1] == "malformed");
    match verdict.as_str() {
        "missing-root" => "missing-root",
        "malformed" => "malformed",
        _ if malformed_read => "malformed",
        _ => "ok",
    }
}

fn kind_of(secured: &str) -> TrieKind {
    if secured == "secured" {
        TrieKind::Secured
    } else {
        TrieKind::Plain
    }
}

fn check_trie(vector: &Vector) {
    let name = &vector.name;
    let [secured, root, _, rest @ ..] = vector.fields.as_slice() else {
        panic!("{name}: short trie vector");
    };
    let items = tagged(rest, |tag| if tag == "read" { 2 } else { 1 });
    let entries: Vec<Vec<u8>> = items
        .iter()
        .filter(|(tag, _)| *tag == "entry")
        .map(|(_, values)| bytes(&values[0]))
        .collect();
    let mut tries = Tries::new(index_of(&entries, &[]), kind_of(secured));
    let reads: Vec<&[String]> = items
        .iter()
        .filter(|(tag, _)| *tag == "read")
        .map(|(_, read)| *read)
        .collect();
    let root = match (trie_verdict(vector), tries.decode(&b256(root))) {
        ("missing-root", Err(DecodeError::MissingRoot)) => return,
        (_, Ok(root)) => root,
        // The guest checks the root at decode, where the spec checks it at the first read: every
        // read reaches it.
        (_, Err(DecodeError::Malformed)) => {
            assert!(
                reads.first().is_some_and(|read| read[1] == "malformed"),
                "{name}: the root is malformed, the spec's first read is not"
            );
            return;
        }
        (want, got) => panic!("{name}: the spec says {want}, the guest {got:?}"),
    };
    // The reads in order on one decoded trie, as the spec's.
    for read in reads {
        let key = bytes(&read[0]);
        let key = if secured == "secured" {
            HostCrypto.keccak256(&key).0.to_vec()
        } else {
            key
        };
        let got = match tries.read(root, &key) {
            Ok(None) => "absent".to_string(),
            Ok(Some(value)) => format!("value:{}", hex::encode(value)),
            Err(ReadError::Placeholder) => "placeholder".to_string(),
            Err(ReadError::Malformed) => "malformed".to_string(),
        };
        assert_eq!(got, read[1], "{name}: read {}", read[0]);
    }
}

fn check_state(vector: &Vector) {
    let name = &vector.name;
    let [root, rest @ ..] = vector.fields.as_slice() else {
        panic!("{name}: short state vector");
    };
    let items = tagged(rest, |tag| match tag {
        "entry" | "code-entry" => 1,
        "account" | "code" | "node" => 2,
        "storage" => 3,
        other => panic!("{name}: unknown item {other}"),
    });
    let of = |wanted: &str| -> Vec<Vec<u8>> {
        items
            .iter()
            .filter(|(tag, _)| *tag == wanted)
            .map(|(_, values)| bytes(&values[0]))
            .collect()
    };
    let (entries, codes) = (of("entry"), of("code-entry"));
    for (tag, read) in &items {
        // A fresh state per read, as the generator runs each read on a fresh WitnessState.
        let mut state = WitnessState::new(index_of(&entries, &codes), b256(root));
        let crypto = &HostCrypto;
        let got = match *tag {
            "entry" | "code-entry" => continue,
            "account" => {
                let address = Address::from_slice(&bytes(&read[0])).expect("20 bytes");
                match state.account(&address, crypto) {
                    Err(_) => "error".to_string(),
                    Ok(None) => "absent".to_string(),
                    Ok(Some(account)) => {
                        let storage_root = state.storage_root(&address, crypto).unwrap();
                        format!(
                            "account:{}:{}:{}:{}",
                            hex::encode(&account.nonce.to_be_bytes()),
                            hex::encode(&account.balance.to_be_bytes()),
                            hex::encode(&account.code_hash.0),
                            hex::encode(&storage_root.0)
                        )
                    }
                }
            }
            "storage" => {
                let address = Address::from_slice(&bytes(&read[0])).expect("20 bytes");
                match state.storage(&address, &b256(&read[1]), crypto) {
                    Err(_) => "error".to_string(),
                    Ok(value) => format!("value:{}", hex::encode(&value.to_be_bytes())),
                }
            }
            "code" => match state.code(&b256(&read[0])) {
                Err(StateError::MissingCode) => "error".to_string(),
                Err(other) => panic!("{name}: a code read failed with {other:?}"),
                Ok(code) => format!("code:{}", hex::encode(code)),
            },
            "node" => match state.tries().index().node(&b256(&read[0])) {
                None => "absent".to_string(),
                Some(entry) => format!("entry:{}", hex::encode(entry)),
            },
            other => panic!("{name}: unknown read {other}"),
        };
        assert_eq!(&got, read.last().unwrap(), "{name}: {tag} {}", read[0]);
    }
}

/// A deliberate divergence: an account nonce past 256 bits, which the spec accepts, fails.
const NONCE_PAST_256_BITS: &str = "lenient-account-nonce-over-256-bits";

fn check_account(vector: &Vector) {
    let name = &vector.name;
    let leaf = bytes(&vector.fields[0]);
    let got = decode_account(&leaf);
    match vector.fields[1..]
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()[..]
    {
        ["error"] => assert_eq!(got, None, "{name}"),
        ["ok", nonce, ..] if nonce.len() > 64 => {
            assert_eq!(
                name, NONCE_PAST_256_BITS,
                "only the nonce-past-256-bits vector has such a nonce"
            );
            assert_eq!(
                got, None,
                "{name}: the guest refuses it (a deliberate divergence)"
            );
        }
        ["ok", nonce, balance, storage_root, code_hash] => {
            let (account, root) = got.unwrap_or_else(|| panic!("{name}: the spec accepts it"));
            assert_eq!(account.nonce, u256(nonce), "{name}");
            assert_eq!(account.balance, u256(balance), "{name}");
            assert_eq!(root, b256(storage_root), "{name}");
            assert_eq!(account.code_hash, b256(code_hash), "{name}");
        }
        _ => panic!("{name}: bad account vector"),
    }
}

fn check_storage_value(vector: &Vector) {
    let name = &vector.name;
    let got = decode_storage_value(&bytes(&vector.fields[0]));
    match vector.fields[1..]
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()[..]
    {
        ["error"] => assert_eq!(got, None, "{name}"),
        ["ok", value] => assert_eq!(got, Some(u256(value)), "{name}"),
        _ => panic!("{name}: bad storage-value vector"),
    }
}

fn check_compact(vector: &Vector) {
    let name = &vector.name;
    let compact = bytes(&vector.fields[0]);
    let got = compact_to_nibbles(&compact);
    match vector.fields[1..]
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()[..]
    {
        ["error"] => assert!(got.is_none(), "{name}"),
        ["ok", nibbles, kind] => {
            let (path, leaf) = got.unwrap_or_else(|| panic!("{name}: the spec accepts it"));
            let got: String = (0..path.len())
                .map(|index| format!("{:x}", path.get(index).unwrap()))
                .collect();
            assert_eq!(got, nibbles, "{name}");
            assert_eq!(leaf, kind == "leaf", "{name}");
        }
        _ => panic!("{name}: bad compact vector"),
    }
}

fn check(vector: &Vector) {
    match vector.kind.as_str() {
        "trie" => check_trie(vector),
        "state" => check_state(vector),
        "account" => check_account(vector),
        "storage-value" => check_storage_value(vector),
        "compact" => check_compact(vector),
        other => panic!("{}: unknown kind {other}", vector.name),
    }
}

fn named(name: &str) -> Vector {
    vectors()
        .into_iter()
        .find(|vector| vector.name == name)
        .unwrap_or_else(|| panic!("no vector {name}"))
}

/// The spec's verdict of a trie vector, from its reads.
fn verdict(vector: &Vector) -> &str {
    assert_eq!(vector.kind, "trie", "{}", vector.name);
    trie_verdict(vector)
}

/// Checks every vector, then fails naming each that does not match, not only the first.
fn check_all<'a>(vectors: impl IntoIterator<Item = &'a Vector>) {
    let failed: Vec<String> = vectors
        .into_iter()
        .filter(|vector| std::panic::catch_unwind(|| check(vector)).is_err())
        .map(|vector| vector.name.clone())
        .collect();
    assert!(
        failed.is_empty(),
        "{} vectors differ: {failed:?}",
        failed.len()
    );
}

/// The spec's outcome for the read of `key` (hex) in a trie or state vector.
fn outcome<'a>(vector: &'a Vector, tag: &str, key: &str) -> &'a str {
    let at = vector
        .fields
        .windows(2)
        .position(|pair| pair[0] == tag && pair[1] == key)
        .unwrap_or_else(|| panic!("{}: no {tag} {key}", vector.name));
    let arity = if tag == "storage" { 3 } else { 2 };
    &vector.fields[at + arity]
}

#[test]
fn every_decode_and_read_vector_matches_the_spec() {
    let vectors = vectors();
    check_all(&vectors);
    let count = |prefix: &str| {
        vectors
            .iter()
            .filter(|vector| vector.name.starts_with(prefix))
            .count()
    };
    assert!(
        count("ported-") >= 39,
        "{} ported vectors",
        count("ported-")
    );
    assert!(count("shape-") >= 33, "{} shape vectors", count("shape-"));
    assert!(
        count("lenient-") >= 19,
        "{} lenient vectors",
        count("lenient-")
    );
    assert!(
        count("strict-") >= 21,
        "{} strict vectors",
        count("strict-")
    );
}

#[test]
fn ported_malformed_witness_nodes_are_rejected() {
    // TestMalformedWitnessNodes, every case.
    let malformed: Vec<Vector> = vectors()
        .into_iter()
        .filter(|vector| vector.name.starts_with("ported-malformed-"))
        .collect();
    assert_eq!(malformed.len(), 12);
    for vector in &malformed {
        assert_eq!(verdict(vector), "malformed", "{}", vector.name);
    }
    check_all(&malformed);
}

#[test]
fn ported_reads_agree_with_the_spec() {
    for name in [
        "ported-decode-empty-trie",
        "ported-decode-single-entry",
        "ported-mpt-get-built-and-decoded-agree-plain",
        "ported-mpt-get-built-and-decoded-agree-secured",
        "ported-decode-multiple-entries",
        "ported-decode-secured-trie",
        "ported-partial-witness",
        "ported-edge-branch-with-value",
        "ported-build-node-and-code-db",
        "ported-get-account-existing",
        "ported-get-account-missing",
        "ported-get-account-multiple",
        "ported-get-storage-existing-and-missing-slot",
        "ported-get-storage-no-storage-account",
        "ported-get-storage-multiple-slots",
        "ported-get-code",
        "ported-account-trie-rejects-zero-length-extension-path",
        "ported-storage-trie-rejects-zero-length-extension-path",
        "ported-account-trie-rejects-unresolved-hashed-node",
        "ported-storage-trie-rejects-unresolved-hashed-node",
    ] {
        check(&named(name));
    }
    // TestPartialWitness: the unvisited half reads as a placeholder.
    let partial = named("ported-partial-witness");
    assert_eq!(
        outcome(&partial, "read", &hex::encode(b"ba")),
        "placeholder"
    );
    assert_eq!(
        outcome(&partial, "read", &hex::encode(b"aa")),
        "value:76616c5f61"
    );
}

#[test]
fn trie_shape_reference_to_present_0x80_is_no_child() {
    // The entry 0x80 is a node shorter than a hash, so a reference to it below the root fails
    // where it is reached (`_resolve`), and counts toward its branch's occupancy until then
    // (`_decode_witness_node`). Without the entry the reference is a placeholder that counts.
    let present = named("shape-reference-to-present-0x80");
    let slot_5 = "51".to_string() + &"55".repeat(31);
    assert_eq!(outcome(&present, "read", &slot_5), "malformed");
    let absent = named("shape-reference-to-absent-empty-root");
    assert_eq!(outcome(&absent, "read", &slot_5), "placeholder");
    for (name, want) in [
        ("shape-reference-to-present-0x80", "malformed"),
        ("shape-reference-to-absent-empty-root", "ok"),
        (
            "shape-reference-to-present-0x80-leaves-one-child",
            "malformed",
        ),
        ("shape-reference-to-absent-empty-root-counts", "ok"),
        ("shape-extension-to-present-0x80", "malformed"),
        ("shape-extension-to-absent-empty-root", "ok"),
    ] {
        let vector = named(name);
        assert_eq!(verdict(&vector), want, "{name}");
        check(&vector);
    }
}

#[test]
fn trie_shape_reference_to_empty_entry_is_malformed() {
    // `_resolve`: the empty entry, referenced by keccak(""), is no node of 32 bytes or more. The
    // spec's read of key 1 does not reach the reference, and reads on.
    assert_eq!(
        verdict(&named("shape-root-is-the-empty-entry")),
        "malformed"
    );
    assert_eq!(
        verdict(&named("shape-reference-to-absent-empty-string-hash")),
        "ok"
    );
    assert_eq!(verdict(&named("shape-root-missing")), "missing-root");
    for name in [
        "shape-reference-to-empty-entry",
        "shape-root-is-the-empty-entry",
        "shape-reference-to-absent-empty-string-hash",
        "shape-root-missing",
    ] {
        check(&named(name));
    }
}

#[test]
fn trie_shape_branch_value_is_read_at_depth_64() {
    // `_check_secured_path`: in a secured trie no branch lies at depth 64 and none holds a value,
    // so a read that reaches such a branch fails.
    let deep = named("shape-branch-value-read-at-depth-64");
    assert_eq!(
        outcome(&deep, "read", &hex::encode(b"depth-64")),
        "malformed"
    );
    for name in [
        "shape-branch-value-read-at-depth-64",
        "shape-branch-value-counts-as-occupied",
        "shape-branch-with-only-a-value",
    ] {
        let vector = named(name);
        assert_eq!(verdict(&vector), "malformed", "{name}");
        check(&vector);
    }
}

#[test]
fn trie_shape_short_leaf_never_matches() {
    // `_check_secured_path`: a secured leaf's path ends at nibble 64, so a read that reaches a
    // leaf ending before or after it fails. The account read that reaches the short leaf fails,
    // and the other reads on.
    let short = named("shape-short-leaf-never-matches");
    assert_eq!(outcome(&short, "read", &hex::encode(b"short")), "malformed");
    let account = named("shape-short-account-leaf-reads-absent");
    assert_eq!(outcome(&account, "account", &"11".repeat(20)), "error");
    for name in [
        "shape-short-leaf-never-matches",
        "shape-long-leaf-never-matches",
        "shape-short-account-leaf-reads-absent",
    ] {
        check(&named(name));
    }
}

#[test]
fn trie_shape_account_leaf_with_empty_value_fails_the_read() {
    // `mpt_get`, `_decode_account_from_leaf`: the leaf matches and returns its empty value; the
    // account decode fails it, so the input is false rather than the account absent.
    let vector = named("shape-account-leaf-with-empty-value");
    assert_eq!(outcome(&vector, "account", &"11".repeat(20)), "error");
    assert!(outcome(&vector, "account", &"22".repeat(20)).starts_with("account:"));
    check(&vector);
}

#[test]
fn trie_shape_storage_leaf_with_empty_value_fails_the_read() {
    // `mpt_get`, `get_storage`: an empty storage leaf value is no RLP integer.
    let vector = named("shape-storage-leaf-with-empty-value");
    let slot = format!("{}01", "00".repeat(31));
    let at = vector
        .fields
        .windows(3)
        .position(|items| items[0] == "storage" && items[2] == slot)
        .expect("the slot's read");
    assert_eq!(vector.fields[at + 3], "error");
    check(&vector);
}

#[test]
fn trie_shape_lenient_hex_prefix_paths_read() {
    // `compact_to_nibbles`: flag bits 0x4 and 0x8 and an even path's padding nibble are ignored in
    // leaves and extensions.
    for name in [
        "shape-lenient-even-leaf-path",
        "shape-lenient-odd-leaf-path",
        "shape-lenient-odd-extension-path",
    ] {
        let vector = named(name);
        assert_eq!(verdict(&vector), "ok", "{name}");
        check(&vector);
    }
}

#[test]
fn trie_shape_strict_rlp_and_item_counts() {
    for name in [
        "shape-non-canonical-rlp-in-the-17th-item",
        "shape-trailing-byte-after-the-node",
        "shape-leaf-value-list",
        "shape-child-reference-of-31-bytes",
        "shape-child-reference-of-33-bytes",
        "shape-18-items",
        "shape-empty-list-child",
        "shape-path-is-a-list",
        "shape-empty-path-string",
        // `_decode_witness_node`: a branch's 17th item is a byte string.
        "shape-inline-children-and-list-value",
        "shape-extension-with-an-inline-child-of-32-bytes",
    ] {
        let vector = named(name);
        assert_eq!(verdict(&vector), "malformed", "{name}");
        check(&vector);
    }
    for name in [
        "shape-node-shared-by-two-parents",
        "shape-duplicated-unordered-and-extra-entries",
        // `_resolve`: only a root may be referenced by hash although shorter than a hash.
        "shape-root-shorter-than-a-hash",
    ] {
        let vector = named(name);
        assert_eq!(verdict(&vector), "ok", "{name}");
        check(&vector);
    }
}

#[test]
fn trie_shape_entry_shared_at_two_depths_fits_each() {
    // `_check_secured_path`: a secured entry two positions reach at different depths must fit each,
    // its inline nodes below inline nodes included; a branch of placeholders fits any depth.
    for (name, want) in [
        (
            "shape-branch-shared-at-two-depths-with-a-leaf-that-fits-one",
            "malformed",
        ),
        ("shape-placeholder-branch-shared-at-two-depths", "ok"),
        (
            "shape-nested-inline-nodes-reached-again-one-level-shallower",
            "malformed",
        ),
    ] {
        let vector = named(name);
        assert_eq!(verdict(&vector), want, "{name}");
        check(&vector);
    }
}

#[test]
fn account_leniencies_and_what_still_fails() {
    // `_decode_account_from_leaf`: leading zeros, empty strings and empty lists are accepted;
    // non-empty lists, wrong hash lengths, a balance of 2^256 and a wrong field count fail.
    let accounts: Vec<Vector> = vectors()
        .into_iter()
        .filter(|vector| vector.kind == "account")
        .collect();
    assert!(accounts.iter().filter(|v| v.fields[1] == "ok").count() >= 9);
    assert!(accounts.iter().filter(|v| v.fields[1] == "error").count() >= 13);
    for vector in &accounts {
        check(vector);
    }
    assert_eq!(
        named(NONCE_PAST_256_BITS).fields[1],
        "ok",
        "the spec's nonce is unbounded"
    );
}

#[test]
fn storage_value_and_compact_leniencies_and_what_still_fails() {
    // `get_storage`: a canonical integer of at most 32 bytes; `compact_to_nibbles`: only bits 0x2
    // and 0x1 of the flag.
    for vector in vectors()
        .iter()
        .filter(|vector| vector.kind == "storage-value" || vector.kind == "compact")
    {
        check(vector);
    }
    let compact = named("lenient-compact-even-padding-nibble");
    assert_eq!(compact.fields[1..], ["ok", "12", "leaf"]);
}
