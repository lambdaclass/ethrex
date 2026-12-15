//! The batch post-state root against the sequential one, on random partial tries with
//! placeholders, inline nodes, shared nodes and lenient encodings, and random write sets in random
//! replay orders. Where the guest takes the batch, its outcome must equal the sequential one's;
//! forcing the batch where the guest would not shows why it does not. Odd references and a list
//! value fail where an operation reaches them (`_resolve`, `_decode_witness_node`), which a loop
//! of their own checks by reaching every node.

mod support;

use std::cell::Cell;

use crypto::{Crypto, HostCrypto};
use primitives::B256;
use support::{list, string};
use trie::post_state::{Dispatch, Taken};
use trie::{StateError, TrieKind, Tries};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

struct Shape {
    lenient: u64,
    drop: u64,
    /// Odd encodings the spec rejects once reached (`_decode_child_ref`, `_resolve`, its node
    /// rules): a short node referenced by hash, a node of 32 bytes or more inlined, an empty slot
    /// referencing the `0x80` entry, a list as a branch's 17th item.
    odd: u64,
    /// The odd encodings written.
    odd_written: Cell<usize>,
}

/// Hex-prefix of `nibbles`, with the ignored bits set at random when lenient.
fn compact(nibbles: &[u8], leaf: bool, rng: &mut Rng, shape: &Shape) -> Vec<u8> {
    let mut out = support::compact(nibbles, leaf);
    if rng.chance(shape.lenient) {
        out[0] |= [0x40, 0x80, 0xc0][rng.below(3) as usize];
    }
    if nibbles.len().is_multiple_of(2) && rng.chance(shape.lenient) {
        out[0] |= 1 + rng.below(15) as u8;
    }
    out
}

/// The item a parent embeds for `node`; a node of 32 bytes or more becomes a witness entry,
/// unless dropped (a placeholder).
fn embed(node: Vec<u8>, entries: &mut Vec<Vec<u8>>, rng: &mut Rng, shape: &Shape) -> Vec<u8> {
    let odd = rng.chance(shape.odd);
    shape
        .odd_written
        .set(shape.odd_written.get() + usize::from(odd));
    if (node.len() < 32) != odd {
        return node;
    }
    let reference = string(&HostCrypto.keccak256(&node).0);
    if !rng.chance(shape.drop) {
        entries.push(node);
    }
    reference
}

/// The trie over `items` (nibble keys sorted, unique; each sharing the first `level` nibbles).
fn encode(
    items: &[(Vec<u8>, Vec<u8>)],
    level: usize,
    entries: &mut Vec<Vec<u8>>,
    rng: &mut Rng,
    shape: &Shape,
) -> Vec<u8> {
    if items.len() == 1 {
        let (key, value) = &items[0];
        return list(&[
            string(&compact(&key[level..], true, rng, shape)),
            string(value),
        ]);
    }
    let shortest = items.iter().map(|(key, _)| key.len()).min().unwrap();
    let (first, last) = (&items[0].0, &items[items.len() - 1].0);
    let mut common = 0;
    while level + common < shortest && first[level + common] == last[level + common] {
        common += 1;
    }
    if common > 0 {
        let child = encode_branch(items, level + common, entries, rng, shape);
        let child = embed(child, entries, rng, shape);
        return list(&[
            string(&compact(&first[level..level + common], false, rng, shape)),
            child,
        ]);
    }
    encode_branch(items, level, entries, rng, shape)
}

fn encode_branch(
    items: &[(Vec<u8>, Vec<u8>)],
    level: usize,
    entries: &mut Vec<Vec<u8>>,
    rng: &mut Rng,
    shape: &Shape,
) -> Vec<u8> {
    let mut slots: Vec<Vec<u8>> = (0..16)
        .map(|_| {
            if rng.chance(shape.odd) {
                entries.push(string(&[]));
                string(&HostCrypto.keccak256(&string(&[])).0)
            } else {
                string(&[])
            }
        })
        .collect();
    let mut value: Option<Vec<u8>> = None;
    let mut at = 0;
    while at < items.len() {
        let key = &items[at].0;
        if key.len() == level {
            value = Some(items[at].1.clone());
            at += 1;
            continue;
        }
        let nibble = key[level];
        let mut end = at + 1;
        while end < items.len() && items[end].0[level] == nibble {
            end += 1;
        }
        let child = encode(&items[at..end], level + 1, entries, rng, shape);
        slots[nibble as usize] = embed(child, entries, rng, shape);
        at = end;
    }
    // The references to the `0x80` entry no child took the place of.
    let to_empty = string(&HostCrypto.keccak256(&string(&[])).0);
    let left = slots.iter().filter(|slot| **slot == to_empty).count();
    shape.odd_written.set(shape.odd_written.get() + left);
    slots.push(match value {
        Some(value) => string(&value),
        None if rng.chance(shape.odd) => {
            shape.odd_written.set(shape.odd_written.get() + 1);
            list(&[])
        }
        None => string(&[]),
    });
    list(&slots)
}

fn nibbles(bytes: &[u8]) -> Vec<u8> {
    support::nibbles(bytes)
}

fn outcome(result: Result<B256, StateError>) -> String {
    match result {
        Ok(root) => format!("{:?}", root.0),
        Err(StateError::Placeholder) => "placeholder".to_string(),
        Err(error) => format!("{error:?}"),
    }
}

struct Tally {
    cases: usize,
    batched: usize,
    fallback: usize,
    placeholder: usize,
    batched_roots: usize,
    forced_differs: usize,
    duplicated: usize,
    /// With `odd`: tries with an odd encoding, each rejected once reached, and tries without.
    rejected: usize,
    clean: usize,
}

/// One random case: the batch against the sequential root on a trie without odd encodings, or,
/// with `odd`, a reach of every node of a trie that may hold them, every node present, which fails exactly
/// when one was written.
fn one_case(seed: u64, secured: bool, odd: bool, tally: &mut Tally) {
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let lenient = [0, 5, 20][rng.below(3) as usize];
    let drop = [0, 10, 40][rng.below(3) as usize];
    let odd_chance = [0, 0, 5, 15][rng.below(4) as usize];
    let shape = Shape {
        lenient,
        drop: if odd { 0 } else { drop },
        odd: if odd { odd_chance.max(5) } else { 0 },
        odd_written: Cell::new(0),
    };
    let key_count = 1 + rng.below(if secured { 40 } else { 14 }) as usize;
    let random_key = |rng: &mut Rng| -> Vec<u8> {
        let len = 1 + rng.below(3) as usize;
        // A small alphabet, so keys share prefixes and some are prefixes of others.
        (0..len)
            .map(|_| [0x00, 0x01, 0x10, 0x11, 0xf0][rng.below(5) as usize])
            .collect()
    };
    let random_value = |rng: &mut Rng| -> Vec<u8> {
        let len = 1 + rng.below(40) as usize;
        vec![[1u8, 2, 0x80][rng.below(3) as usize]; len]
    };
    let mut keys: Vec<Vec<u8>> = Vec::new();
    while keys.len() < key_count {
        let key = random_key(&mut rng);
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    let trie_key = |key: &[u8]| -> Vec<u8> {
        if secured {
            nibbles(&HostCrypto.keccak256(key).0)
        } else {
            nibbles(key)
        }
    };
    let mut items: Vec<(Vec<u8>, Vec<u8>)> = keys
        .iter()
        .map(|key| (trie_key(key), random_value(&mut rng)))
        .collect();
    items.sort();
    let mut entries = Vec::new();
    let root_node = encode(&items, 0, &mut entries, &mut rng, &shape);
    entries.push(root_node.clone());
    let root = HostCrypto.keccak256(&root_node);

    // Writes: updates (some equal), deletes, inserts of new keys, deletes of absent keys.
    let mut writes: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for (index, key) in keys.iter().enumerate() {
        match rng.below(4) {
            0 => writes.push((key.clone(), Vec::new())),
            1 => writes.push((key.clone(), items_value(&items, &trie_key(key), index))),
            2 => writes.push((key.clone(), random_value(&mut rng))),
            _ => {}
        }
    }
    for _ in 0..rng.below(6) {
        let key = random_key(&mut rng);
        if keys.contains(&key) || writes.iter().any(|(written, _)| *written == key) {
            continue;
        }
        let value = if rng.chance(30) {
            Vec::new()
        } else {
            random_value(&mut rng)
        };
        writes.push((key, value));
    }
    // Some cases stage one key twice, which the guest must replay one write at a time.
    let duplicated = !writes.is_empty() && rng.chance(10);
    if duplicated {
        let (key, _) = writes[rng.below(writes.len() as u64) as usize].clone();
        let value = if rng.chance(30) {
            Vec::new()
        } else {
            random_value(&mut rng)
        };
        writes.push((key, value));
    }
    for at in (1..writes.len()).rev() {
        let other = rng.below(at as u64 + 1) as usize;
        writes.swap(at, other);
    }
    // Half the cases in the storage tries' order: every insert before every delete.
    if seed.is_multiple_of(2) {
        writes.sort_by_key(|(_, value)| value.is_empty());
    }
    let writes: Vec<(&[u8], &[u8])> = writes
        .iter()
        .map(|(key, value)| (key.as_slice(), value.as_slice()))
        .collect();

    let index = support::index(&entries, &[]);
    let mut tries = Tries::new(index, TrieKind::Plain);
    if odd {
        // Every node reached, so every odd encoding is.
        let decoded = tries.resolve_all(&root);
        let written = shape.odd_written.get();
        assert_eq!(
            decoded.is_err(),
            written > 0,
            "seed {seed} secured {secured}"
        );
        if written > 0 {
            tally.rejected += 1;
        } else {
            tally.clean += 1;
        }
        return;
    }
    let decoded = tries.decode(&root);
    assert!(
        decoded.is_ok(),
        "seed {seed} secured {secured}: {decoded:?}"
    );
    let run = |tries: &mut Tries<'_>, dispatch| {
        let (root, taken) =
            tries.root_after_writes_with(&root, secured, &writes, &HostCrypto, dispatch);
        (outcome(root), taken)
    };
    let (sequential, _) = run(&mut tries, Dispatch::Sequential);
    let (auto, taken) = run(&mut tries, Dispatch::Auto);
    let took_batch = taken == Taken::Batch;
    assert_eq!(
        auto, sequential,
        "seed {seed} secured {secured} batch {took_batch}"
    );
    if duplicated {
        tally.duplicated += 1;
        assert!(
            !took_batch,
            "seed {seed} secured {secured}: a key staged twice batched"
        );
    }
    let (forced, _) = run(&mut tries, Dispatch::Batch);
    // The lean pass against the general walk alone, on each dispatch that batches.
    for dispatch in [Dispatch::Auto, Dispatch::Batch] {
        let (lean, lean_taken) = run(&mut tries, dispatch);
        let (general, general_taken) =
            tries.root_after_writes_general(&root, secured, &writes, &HostCrypto, dispatch);
        assert_eq!(
            (lean, lean_taken),
            (outcome(general), general_taken),
            "seed {seed} secured {secured} {dispatch:?}: lean pass against the general walk"
        );
    }
    tally.cases += 1;
    if took_batch {
        tally.batched += 1;
    } else {
        tally.fallback += 1;
        if forced != sequential && !duplicated {
            tally.forced_differs += 1;
            eprintln!(
                "  forced batch differs: seed {seed} secured {secured}: {forced} against {sequential}"
            );
        }
    }
    if sequential == "placeholder" {
        tally.placeholder += 1;
    } else if took_batch {
        tally.batched_roots += 1;
    }
}

fn items_value(items: &[(Vec<u8>, Vec<u8>)], key: &[u8], _: usize) -> Vec<u8> {
    items
        .iter()
        .find(|(item, _)| item == key)
        .map(|(_, value)| value.clone())
        .unwrap_or_default()
}

fn new_tally() -> Tally {
    Tally {
        cases: 0,
        batched: 0,
        fallback: 0,
        placeholder: 0,
        batched_roots: 0,
        forced_differs: 0,
        duplicated: 0,
        rejected: 0,
        clean: 0,
    }
}

#[test]
fn batch_matches_sequential_on_random_partial_tries() {
    use core::sync::atomic::Ordering;
    use trie::post_state::lean_counts;
    let counts = || {
        [
            &lean_counts::BRANCHES,
            &lean_counts::BRANCHES_LEFT,
            &lean_counts::CHILDREN_LEFT,
            &lean_counts::BRANCHES_REWRITTEN,
        ]
        .map(|counter| counter.load(Ordering::Relaxed))
    };
    let before = counts();
    for secured in [false, true] {
        let mut tally = new_tally();
        for seed in 1..=20_000u64 {
            one_case(seed, secured, false, &mut tally);
        }
        eprintln!(
            "secured {secured}: {} cases, {} batched ({} of them a root, the rest a failure), {} fallback ({} where a forced batch differs, {} with a key staged twice), {} placeholder failures",
            tally.cases,
            tally.batched,
            tally.batched_roots,
            tally.fallback,
            tally.forced_differs,
            tally.duplicated,
            tally.placeholder
        );
        assert!(tally.batched * 5 > tally.cases * 2);
        // The same tries with odd encodings, every node present and reached: each one fails.
        let mut odd = new_tally();
        for seed in 1..=5_000u64 {
            one_case(seed, secured, true, &mut odd);
        }
        eprintln!(
            "secured {secured}: {} tries with an odd encoding rejected, {} without",
            odd.rejected, odd.clean
        );
        assert!(
            odd.rejected > 1_000 && odd.clean > 200,
            "{} and {}",
            odd.rejected,
            odd.clean
        );
    }
    // Both the lean pass and its fallbacks ran (other tests may add to the totals).
    let after = counts();
    let [branches, branches_left, children_left, rewritten] =
        [0, 1, 2, 3].map(|at| after[at] - before[at]);
    eprintln!(
        "lean pass: {branches} branches taken, {rewritten} of them rewritten slot by slot, {branches_left} left to the caller, {children_left} children left to the general walk"
    );
    assert!(branches > 10_000 && rewritten > 1_000 && branches_left > 100 && children_left > 1_000);
}
