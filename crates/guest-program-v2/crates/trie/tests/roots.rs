//! The root builder against the spec's `merkle_patricia_trie.root`, on vectors computed with
//! execution-specs at tests-zkevm@v21.0.7 (`data/roots.json`).

use crypto::HostCrypto;
use primitives::{B256, hex};

const VECTORS: &str = include_str!("data/roots.json");

struct Vector {
    name: String,
    root: B256,
    entries: Vec<(Vec<u8>, Vec<u8>)>,
}

fn vectors() -> Vec<Vector> {
    let count: usize = VECTORS
        .lines()
        .find_map(|line| line.trim().strip_prefix("\"count\": "))
        .and_then(|count| count.trim_end_matches(',').parse().ok())
        .expect("roots.json has a count line");
    let vectors: Vec<Vector> = VECTORS
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("[\""))
        .map(|line| {
            // Every field is a quoted string without quotes inside, so the fields are the
            // odd pieces of a split on '"'.
            let fields: Vec<&str> = line.split('"').skip(1).step_by(2).collect();
            assert!(
                fields.len() >= 2 && fields.len().is_multiple_of(2),
                "{line}"
            );
            let bytes = |text: &str| hex::decode(text).unwrap_or_else(|| panic!("not hex: {text}"));
            Vector {
                name: fields[0].to_string(),
                root: B256::from_slice(&bytes(fields[1])).expect("32-byte root"),
                entries: fields[2..]
                    .chunks(2)
                    .map(|pair| (bytes(pair[0]), bytes(pair[1])))
                    .collect(),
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

#[test]
fn trie_roots_match_the_spec() {
    let vectors = vectors();
    assert!(vectors.len() >= 60, "only {} vectors", vectors.len());
    for vector in &vectors {
        let mut entries = vector.entries.clone();
        assert_eq!(
            trie::root(&mut entries, &HostCrypto),
            Some(vector.root),
            "{}",
            vector.name
        );
    }
}

#[test]
fn trie_root_vectors_cover_the_edge_shapes() {
    let vectors = vectors();
    let named = |name: &str| {
        vectors
            .iter()
            .find(|vector| vector.name == name)
            .unwrap_or_else(|| panic!("no vector {name}"))
    };
    assert!(named("empty").entries.is_empty());
    assert_eq!(named("one-empty-key").entries[0].0, b"");
    let chain = &named("prefix-chain").entries;
    assert!(
        chain
            .windows(2)
            .all(|pair| pair[1].0.starts_with(&pair[0].0))
    );
    let values = |name: &str| {
        named(name)
            .entries
            .iter()
            .map(|(_, value)| value.len())
            .collect::<Vec<_>>()
    };
    assert!(values("values-under-32-bytes").iter().all(|len| *len < 32));
    assert!(values("values-over-32-bytes").iter().all(|len| *len > 32));
    assert!(named("many-keys").entries.len() >= 1000);
    let index_keys = &named("index-keys-300").entries;
    for (index, (key, _)) in index_keys.iter().enumerate() {
        assert_eq!(key.as_slice(), trie::IndexKey::new(index as u64).as_ref());
    }
}

#[test]
fn index_root_matches_the_spec_on_index_key_vectors() {
    let vectors = vectors();
    let mut checked = 0;
    for vector in &vectors {
        let is_index_set =
            vector.entries.iter().enumerate().all(|(index, (key, _))| {
                key.as_slice() == trie::IndexKey::new(index as u64).as_ref()
            });
        if vector.entries.is_empty() || !is_index_set {
            continue;
        }
        let root = trie::index_root(
            vector.entries.len(),
            |index| vector.entries.get(index).map(|(_, value)| value),
            &HostCrypto,
        );
        assert_eq!(root, Some(vector.root), "{}", vector.name);
        checked += 1;
    }
    assert!(checked >= 10, "only {checked} index-key vectors");
}
