//! Heap spent on the witness index and on decoding stays linear in the witness, whatever its
//! shape: empty and duplicated entries add nothing to the index, no entry is copied, and a deep
//! reference chain costs a fixed amount per level. Decoding is lazy, so each test reaches every
//! node ([`Tries::resolve_all`]), the most any block's reads and writes can reach; the count
//! includes that traversal's own bookkeeping, which only raises it. ZisK's bump allocator never frees and its
//! heap is about 507 MiB, so every structure must be paid for by the input's own bytes.
//!
//! The global allocator counts the way the bump allocator spends: every allocation adds its
//! size, a reallocation adds its new size, nothing is given back. Counts are per thread, so the
//! tests can run in parallel.

mod support;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use primitives::{Address, B256, U256};
use support::*;
use trie::{Account, BlockDiff, TrieKind, Tries, WitnessIndex, WitnessState};

struct BumpCounter;

thread_local! {
    static SPENT: Cell<usize> = const { Cell::new(0) };
}

fn spend(bytes: usize) {
    let _ = SPENT.try_with(|spent| spent.set(spent.get() + bytes));
}

// SAFETY: every call is forwarded to the system allocator unchanged; only a count is kept.
unsafe impl GlobalAlloc for BumpCounter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        spend(layout.size());
        // SAFETY: the caller's contract is the system allocator's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        spend(layout.size());
        // SAFETY: as above.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: as above.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        spend(new_size);
        // SAFETY: as above.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: BumpCounter = BumpCounter;

const KIB: usize = 1 << 10;
const MIB: usize = 1 << 20;

/// The witness bytes an SSZ list of `entries` takes: a 4-byte offset and the bytes of each.
fn witness_bytes(entries: &[Vec<u8>]) -> usize {
    entries.iter().map(|entry| 4 + entry.len()).sum()
}

/// Heap spent building the index of `state` and `codes` and decoding the trie of `kind` at
/// `root`, every node of it reached.
fn spent_on(state: &[Vec<u8>], codes: &[Vec<u8>], root: Option<&[u8]>, kind: TrieKind) -> usize {
    let before = SPENT.with(Cell::get);
    let index = WitnessIndex::build(
        state.iter().map(Vec::as_slice),
        codes.iter().map(Vec::as_slice),
        &crypto::HostCrypto,
    );
    let mut tries = Tries::new(index, kind);
    if let Some(root) = root {
        assert!(tries.resolve_all(&keccak(root)).is_ok());
    }
    let spent = SPENT.with(Cell::get) - before;
    drop(tries);
    spent
}

#[test]
fn memory_bound_very_many_empty_and_tiny_entries() {
    // Two million empty entries and two million one-byte entries: at most 257 distinct.
    let mut state = vec![vec![]; 2_000_000];
    state.extend((0..2_000_000u32).map(|i| vec![i as u8]));
    let codes = vec![vec![]; 1_000_000];
    let input = witness_bytes(&state) + witness_bytes(&codes);
    let spent = spent_on(&state, &codes, None, TrieKind::Secured);
    eprintln!("tiny entries: {input} witness bytes, {spent} heap bytes");
    assert!(
        spent < 256 * KIB,
        "{spent} bytes spent on 257 distinct entries"
    );
}

#[test]
fn memory_bound_many_duplicates_of_one_node() {
    // 300,000 copies of one 200-byte leaf, the root of a secured trie: the index holds one
    // entry, and its presized table is paid for by the copies' bytes.
    let node = leaf(&[1; 64], &[0x5a; 162]);
    assert_eq!(node.len(), 200);
    let state = vec![node.clone(); 300_000];
    let input = witness_bytes(&state);
    let spent = spent_on(&state, &[], Some(&node), TrieKind::Secured);
    eprintln!("duplicates: {input} witness bytes, {spent} heap bytes");
    assert!(
        spent < input,
        "{spent} bytes spent on {input} witness bytes"
    );
}

#[test]
fn memory_bound_many_distinct_small_entries() {
    // 500,000 distinct 4-byte entries: the index grows with them, by a fixed amount each.
    let state: Vec<Vec<u8>> = (0..500_000u32).map(|i| i.to_be_bytes().to_vec()).collect();
    let input = witness_bytes(&state);
    let spent = spent_on(&state, &[], None, TrieKind::Secured);
    let per_entry = spent / state.len();
    eprintln!(
        "distinct small entries: {input} witness bytes, {spent} heap bytes, {per_entry} per entry"
    );
    assert!(per_entry <= 256, "{per_entry} bytes per distinct entry");
}

#[test]
fn memory_bound_one_huge_entry_is_not_copied() {
    // A node and a code at their SSZ size limits (1 KiB and 64 KiB), read where they lie: the
    // heap holds the two tables and the arena's first chunk. The node is a secured trie's root.
    let node = leaf(&[7; 64], &[0x77; 1024 - 41]);
    assert!(node.len() <= 1024);
    let code = vec![0x5b; 64 * KIB];
    let spent = spent_on(
        std::slice::from_ref(&node),
        &[code],
        Some(&node),
        TrieKind::Secured,
    );
    eprintln!("huge entries: {spent} heap bytes");
    assert!(spent < 32 * KIB, "{spent} bytes spent");
}

#[test]
fn memory_bound_10000_level_reference_chain() {
    // A plain trie has no depth bound: reaching each level costs a level's.
    let entries = reference_chain(10_000);
    let input = witness_bytes(&entries);
    let spent = spent_on(&entries, &[], Some(&entries[0]), TrieKind::Plain);
    let per_level = spent / entries.len();
    eprintln!(
        "10,000-level chain: {input} witness bytes, {spent} heap bytes, {per_level} per level"
    );
    assert!(per_level <= 1024, "{per_level} bytes per level");
    assert!(spent < 16 * MIB);
    // A secured chain's deepest branch may lie at depth 63 (`_check_secured_path`), and one a level
    // deeper fails.
    let decodes = |levels: usize| {
        let entries = reference_chain(levels);
        let mut tries = Tries::new(index(&entries, &[]), TrieKind::Secured);
        tries.resolve_all(&keccak(&entries[0])).is_ok()
    };
    assert!(decodes(64));
    assert!(!decodes(65));
}

#[test]
fn memory_bound_inline_nodes_packed_into_one_entry() {
    // A branch of 16 inline branches, each holding 6 three-byte inline leaves, the most an
    // inline node of under 32 bytes holds (18 bytes of leaves and 12 of empty slots, value and
    // header): the most nodes a 1 KiB entry can carry, 113 of them. A plain trie; a secured one
    // only rules shapes out, and a reach at another depth adds no node.
    let tiny = list(&[string(&[0x20]), string(&[0x01])]);
    assert_eq!(tiny.len(), 3);
    let inner = branch(
        &(0..6).map(|slot| (slot, tiny.clone())).collect::<Vec<_>>(),
        &[],
    );
    assert_eq!(inner.len(), 30);
    let outer = branch(
        &(0..16)
            .map(|slot| (slot, inner.clone()))
            .collect::<Vec<_>>(),
        &[],
    );
    assert!(outer.len() <= 1024, "{}", outer.len());
    // 127 distinct entries: the last leaf's one-byte value, the last byte 0x01, differs.
    let at = outer.iter().rposition(|byte| *byte == 0x01).unwrap();
    let copies: Vec<Vec<u8>> = (1..=0x7fu8)
        .map(|value| {
            let mut node = outer.clone();
            node[at] = value;
            node
        })
        .collect();
    let input = witness_bytes(&copies);
    let before = SPENT.with(Cell::get);
    let index = WitnessIndex::build(
        copies.iter().map(Vec::as_slice),
        [].iter().copied(),
        &crypto::HostCrypto,
    );
    let mut tries = Tries::new(index, TrieKind::Plain);
    for copy in &copies {
        assert!(tries.resolve_all(&keccak(copy)).is_ok());
    }
    let spent = SPENT.with(Cell::get) - before;
    let decoded = 127 * outer.len();
    eprintln!(
        "inline nodes: {decoded} decoded bytes, {} nodes, {spent} heap bytes",
        tries.arena().checked_nodes()
    );
    assert_eq!(tries.arena().checked_nodes(), 127 * (1 + 16 * 7));
    assert!(spent < input + 64 * decoded, "{spent} bytes spent");
}

/// A branch at the top of `height` levels of branches, two children each, the lowest holding
/// two absent references: present descendants down to placeholders, which fit every depth that
/// keeps the lowest branch above nibble 64. Its entries are pushed to `entries`, the top last.
fn present_branches(height: usize, tag: &mut u32, entries: &mut Vec<Vec<u8>>) -> Vec<u8> {
    let mut child = |entries: &mut Vec<Vec<u8>>| {
        if height == 1 {
            *tag += 1;
            string(&keccak(&tag.to_be_bytes()).0)
        } else {
            reference(&present_branches(height - 1, tag, entries))
        }
    };
    let (first, second) = (child(entries), child(entries));
    let node = branch(&[(0, first), (1, second)], &[]);
    entries.push(node.clone());
    node
}

#[test]
fn memory_bound_entries_reached_at_many_depths() {
    // A secured chain of 63 branches, at depths 0 to 62, each sharing in slot `height` the
    // branches of `height` levels for heights 1 to 4, wherever their lowest branch stays at
    // depth 63 or above (`_check_secured_path`: a branch needs `d < 64`): from the levels 0 to
    // 63 - height. Every shared entry is checked once and its depth rules again at each other
    // depth, through its parent's memo, which keeps one depth and adds no allocation for others.
    const LEVELS: usize = 63;
    const HEIGHTS: usize = 4;
    let mut tag = 0u32;
    let mut entries = Vec::new();
    let shared: Vec<Vec<u8>> = (1..=HEIGHTS)
        .map(|height| present_branches(height, &mut tag, &mut entries))
        .collect();
    let shared_entries = entries.len();
    assert_eq!(
        shared_entries,
        (1..=HEIGHTS).map(|height| (1 << height) - 1).sum()
    );
    let shares = |level: usize, height: usize| level + height <= LEVELS;
    let mut chain = Vec::new();
    let mut next = string(&keccak(b"the end").0);
    for level in (0..LEVELS).rev() {
        let mut slots = vec![(0, next), (15, string(&keccak(&[level as u8]).0))];
        for (height, root) in (1..=HEIGHTS).zip(&shared) {
            if shares(level, height) {
                slots.push((height, reference(root)));
            }
        }
        let node = branch(&slots, &[]);
        next = reference(&node);
        chain.push(node);
    }
    let root = chain.last().unwrap().clone();
    entries.extend(chain);
    let decode = |kind: TrieKind| {
        let mut tries = Tries::new(index(&entries, &[]), kind);
        let decoded = tries.resolve_all(&keccak(&root)).is_ok();
        (decoded, tries)
    };
    let (plain_decodes, _) = decode(TrieKind::Plain);
    let (decodes, tries) = decode(TrieKind::Secured);
    assert!(plain_decodes && decodes);
    // Each node checked once, whatever the depths it is reached at.
    assert_eq!(tries.arena().checked_nodes(), LEVELS + shared_entries);
    // Shared one level deeper, the lowest branch of the tallest lies at depth 64 and fails.
    let mut deeper = entries.clone();
    let lowest = branch(
        &[
            (0, string(&keccak(b"a").0)),
            (HEIGHTS, reference(&shared[HEIGHTS - 1])),
        ],
        &[],
    );
    let extension = list(&[
        string(&compact(&[1; 64 - HEIGHTS - 1], false)),
        reference(&lowest),
    ]);
    let top = branch(
        &[(0, reference(&extension)), (1, string(&keccak(b"b").0))],
        &[],
    );
    deeper.extend([lowest, extension, top.clone()]);
    let mut tries = Tries::new(index(&deeper, &[]), TrieKind::Secured);
    assert!(tries.resolve_all(&keccak(&top)).is_err());
}

/// The encoding of the trie node over `pairs` (sorted by key, distinct, each key's nibbles
/// from `depth` on), every node of 32 bytes or more pushed to `entries`; `patricialize`.
fn node_over(pairs: &[(Vec<u8>, Vec<u8>)], depth: usize, entries: &mut Vec<Vec<u8>>) -> Vec<u8> {
    if let [(key, value)] = pairs {
        return leaf(&key[depth..], value);
    }
    let first = &pairs[0].0;
    let last = &pairs[pairs.len() - 1].0;
    let shared = (depth..first.len())
        .take_while(|&at| first[at] == last[at])
        .count();
    if shared > 0 {
        let child = node_over(pairs, depth + shared, entries);
        return list(&[
            string(&compact(&first[depth..depth + shared], false)),
            embed(child, entries),
        ]);
    }
    let mut slots = Vec::new();
    for nibble in 0..16u8 {
        let group: Vec<_> = pairs
            .iter()
            .filter(|(key, _)| key[depth] == nibble)
            .cloned()
            .collect();
        if !group.is_empty() {
            let child = node_over(&group, depth + 1, entries);
            slots.push((usize::from(nibble), embed(child, entries)));
        }
    }
    branch(&slots, &[])
}

/// A child as its parent holds it: inline under 32 bytes, else by hash, pushed as an entry.
fn embed(node: Vec<u8>, entries: &mut Vec<Vec<u8>>) -> Vec<u8> {
    if node.len() < 32 {
        return node;
    }
    let reference = reference(&node);
    entries.push(node);
    reference
}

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

#[test]
fn memory_bound_post_state_root_rewrites_every_account() {
    // A state of 20,000 accounts, every one of them written: each write copies the nodes on
    // its path that no earlier write copied (about 4 levels of branches here and its leaf) and
    // adds its new leaf value.
    const ACCOUNTS: u32 = 20_000;
    let account = |i: u32| Account {
        nonce: U256::from_u64(1),
        balance: U256::from_u64(u64::from(i)),
        code_hash: crypto::KECCAK_EMPTY,
    };
    let addresses: Vec<Address> = (0..ACCOUNTS)
        .map(|i| {
            let mut address = [0u8; 20];
            address[16..].copy_from_slice(&i.to_be_bytes());
            Address(address)
        })
        .collect();
    let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = addresses
        .iter()
        .zip(0..)
        .map(|(address, i)| (nibbles(&keccak(&address.0).0), account_value(&account(i))))
        .collect();
    pairs.sort();
    let mut entries = Vec::new();
    let root = node_over(&pairs, 0, &mut entries);
    entries.push(root.clone());
    let input = witness_bytes(&entries);
    let mut state = WitnessState::new(index(&entries, &[]), keccak(&root));
    for address in &addresses {
        assert!(
            state
                .account(address, &crypto::HostCrypto)
                .unwrap()
                .is_some()
        );
    }
    let diff = AccountsDiff(
        addresses
            .iter()
            .zip(0..)
            .map(|(address, i)| {
                let mut written = account(i);
                written.balance = U256::from_u64(u64::from(i) + 1);
                (*address, Some(written))
            })
            .collect(),
    );
    let before = SPENT.with(Cell::get);
    let post = state.post_state_root(&diff, &crypto::HostCrypto).unwrap();
    let spent = SPENT.with(Cell::get) - before;
    let per_write = spent / ACCOUNTS as usize;
    eprintln!(
        "20,000 account writes: {input} witness bytes, {} entries, {spent} heap bytes, \
         {per_write} per write",
        entries.len()
    );
    assert_ne!(post, keccak(&root));
    // About 70 bytes per copied branch and 60 per copied leaf, 110 for the account value.
    assert!(per_write <= 512, "{per_write} bytes per write");
}

#[test]
fn memory_bound_post_state_root_through_64_shared_branches() {
    // The worst path per write: 64 levels of branches whose two children are the same node
    // below, so a witness of 64 entries holds a trie of 2^64 keys, and each written key whose
    // nibbles are 0 or 1 walks 64 branches. A write copies every node on its path that no
    // earlier write copied, so the arena grows by up to 64 copies a write, never with the size
    // of the trie the witness describes.
    let mut node = list(&[string(&compact(&[], true)), string(&[0x01])]);
    let mut entries = Vec::new();
    for _ in 0..64 {
        let child = if node.len() < 32 {
            node.clone()
        } else {
            entries.push(node.clone());
            reference(&node)
        };
        node = branch(&[(0, child.clone()), (1, child)], &[]);
    }
    entries.push(node.clone());
    let root = keccak(&node);
    // 1,000 keys of 0 and 1 nibbles, apart from their first ten bits.
    let keys: Vec<[u8; 32]> = (0..1000u32)
        .map(|i| {
            let mut key = [0u8; 32];
            for bit in 0..64 {
                let one = if bit < 10 {
                    (i >> bit) & 1 == 1
                } else {
                    (i.wrapping_mul(2_654_435_761) >> (bit % 32)) & 1 == 1
                };
                if one {
                    key[bit / 2] |= if bit % 2 == 0 { 0x10 } else { 0x01 };
                }
            }
            key
        })
        .collect();
    let writes: Vec<(&[u8], &[u8])> = keys.iter().map(|key| (&key[..], &[0x02][..])).collect();
    // A valid secured trie: its keys are 64 nibbles, its deepest branch at depth 63.
    let mut tries = Tries::new(index(&entries, &[]), TrieKind::Secured);
    tries.decode(&root).unwrap();
    let before = SPENT.with(Cell::get);
    let post = tries
        .root_after_writes(&root, false, &writes, &crypto::HostCrypto)
        .unwrap();
    let spent = SPENT.with(Cell::get) - before;
    let per_write = spent / keys.len();
    eprintln!("64-level shared path: {spent} heap bytes for 1,000 writes, {per_write} per write");
    assert_ne!(post, root);
    assert!(per_write <= 64 * 96, "{per_write} bytes per write");
}

/// A partial witness shaped like a large state trie's: every written key's path runs through
/// `levels` branches, each holding the written keys' children and placeholders in every other
/// slot, then a leaf (the nodes pushed to `entries`).
fn full_branch_path(
    keys: &[(Vec<u8>, Vec<u8>)],
    depth: usize,
    levels: usize,
    absent: &mut u64,
    entries: &mut Vec<Vec<u8>>,
) -> Vec<u8> {
    if depth >= levels && keys.len() == 1 {
        return leaf(&keys[0].0[depth..], &keys[0].1);
    }
    let mut slots = Vec::new();
    for nibble in 0..16u8 {
        let group: Vec<_> = keys
            .iter()
            .filter(|(key, _)| key[depth] == nibble)
            .cloned()
            .collect();
        let child = if group.is_empty() {
            *absent += 1;
            string(&keccak(&absent.to_be_bytes()).0)
        } else {
            let node = full_branch_path(&group, depth + 1, levels, absent, entries);
            let child = reference(&node);
            entries.push(node);
            child
        };
        slots.push((usize::from(nibble), child));
    }
    branch(&slots, &[])
}

#[test]
fn memory_bound_post_state_root_scattered_writes_through_8_full_branch_levels() {
    // 30,000 accounts, the most a 60,000,000-gas block's access list lets it write, each at
    // the end of 8 levels of full branches, as in a large state trie: the writes share little
    // of their paths, so each copies most of its branches.
    const ACCOUNTS: u32 = 30_000;
    let account = |i: u32| Account {
        nonce: U256::from_u64(1),
        balance: U256::from_u64(u64::from(i)),
        code_hash: crypto::KECCAK_EMPTY,
    };
    let addresses: Vec<Address> = (0..ACCOUNTS)
        .map(|i| {
            let mut address = [0u8; 20];
            address[16..].copy_from_slice(&i.to_be_bytes());
            Address(address)
        })
        .collect();
    let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = addresses
        .iter()
        .zip(0..)
        .map(|(address, i)| (nibbles(&keccak(&address.0).0), account_value(&account(i))))
        .collect();
    pairs.sort();
    let mut entries = Vec::new();
    let root = full_branch_path(&pairs, 0, 8, &mut 0, &mut entries);
    entries.push(root.clone());
    let mut state = WitnessState::new(index(&entries, &[]), keccak(&root));
    for address in &addresses {
        assert!(
            state
                .account(address, &crypto::HostCrypto)
                .unwrap()
                .is_some()
        );
    }
    let diff = AccountsDiff(
        addresses
            .iter()
            .zip(0..)
            .map(|(address, i)| {
                let mut written = account(i);
                written.balance = U256::from_u64(u64::from(i) + 1);
                (*address, Some(written))
            })
            .collect(),
    );
    let before = SPENT.with(Cell::get);
    let post = state.post_state_root(&diff, &crypto::HostCrypto).unwrap();
    let spent = SPENT.with(Cell::get) - before;
    let per_write = spent / ACCOUNTS as usize;
    eprintln!(
        "30,000 writes through 8 full branch levels: {} entries, {spent} heap bytes, \
         {per_write} per write",
        entries.len()
    );
    assert_ne!(post, keccak(&root));
    assert!(per_write <= 450, "{per_write} bytes per write");
}
