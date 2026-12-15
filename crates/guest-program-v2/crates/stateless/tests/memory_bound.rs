//! Heap use before execution stays under a constant: it grows neither with the number of
//! payload transactions, withdrawals or requests nor with the size of any one of them, and no
//! SSZ bound limits either. ZisK's bump allocator never frees and its heap is about 507 MiB,
//! so a guest that keeps something per item, or copies one large item, can be driven out of
//! memory by a crafted invalid input, and a ZisK panic yields no output at all.
//!
//! The global allocator here counts the way the bump allocator spends: every allocation adds
//! its size, a reallocation adds its new size, nothing is given back. Counts are per thread, so
//! the tests can run in parallel.

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use common::*;
use crypto::{Crypto, HostCrypto};
use primitives::rlp;
use stateless::Stage;
use stateless::block;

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

const MIB: usize = 1 << 20;
/// Per witness header the guest keeps its 32-byte hash; this leaves room for any growth policy.
const PER_HEADER: usize = 4096;

/// One witness header and a payload that follows it, with `transactions` and `withdrawals`,
/// sealed so the block hash matches.
fn crafted(transactions: Vec<Vec<u8>>, withdrawals: Vec<Vec<u8>>) -> Shape {
    let mut shape = passing_shape(vec![TestHeader::amsterdam()]);
    shape.transactions = transactions;
    shape.withdrawals = withdrawals;
    seal(&mut shape);
    shape
}

/// The guest's output, stage and heap spent on `shape`.
fn run_counted(shape: &Shape) -> ([u8; 43], Stage, usize) {
    let input = shape.input();
    let before = SPENT.with(Cell::get);
    let (output, stage) = stateless::run_with_stage(&input, &HostCrypto);
    let spent = SPENT.with(Cell::get) - before;
    (output, stage, spent)
}

fn assert_bounded(name: &str, shape: &Shape, stage: Stage) {
    let (output, reached, spent) = run_counted(shape);
    eprintln!("{name}: stage {reached:?}, heap spent {spent} bytes");
    assert_eq!(reached, stage, "{name}");
    assert_eq!(output[32], 0, "{name}");
    let bound = MIB + PER_HEADER * shape.headers.len();
    assert!(spent < bound, "{name}: {spent} bytes spent, bound {bound}");
}

/// The 10-byte legacy transaction `[0, 0, 0, "", 0, "", 0, 0, 0]`: it decodes, so the
/// versioned-hashes check passes and the block size decides.
const LEGACY: [u8; 10] = [0xc9, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80];

/// The most 10-byte legacy transactions whose block still fits `MAX_RLP_BLOCK_SIZE`.
fn legacy_count_at_the_limit() -> usize {
    let header_len = {
        let body = crafted(vec![], vec![]).body();
        let input = ssz::decode_stateless_input(&body).unwrap();
        block::rebuild_header(&input.new_payload_request, &HostCrypto)
            .unwrap()
            .len()
    };
    // [header, [transactions], [], []]: the transaction list and the block both take a
    // four-byte header at this size.
    (block::MAX_RLP_BLOCK_SIZE - 4 - header_len - 4 - 1 - 1) / LEGACY.len()
}

#[test]
fn memory_bound_unknown_type_transactions() {
    // The spec fails the first one at `decode_transaction` (type 0x05).
    let shape = crafted(vec![vec![0x05]; 1_300_000], vec![]);
    assert_bounded(
        "1.3M one-byte 0x05 transactions",
        &shape,
        Stage::VersionedHashes,
    );
}

#[test]
fn memory_bound_legacy_transactions_under_the_block_size_limit() {
    let count = legacy_count_at_the_limit();
    assert!(count > 830_000, "{count}");
    let shape = crafted(vec![LEGACY.to_vec(); count], vec![]);
    let body = shape.body();
    let input = ssz::decode_stateless_input(&body).unwrap();
    let header_len = block::rebuild_header(&input.new_payload_request, &HostCrypto)
        .unwrap()
        .len();
    let block_len = block::block_rlp_len(header_len, &input.new_payload_request.execution_payload);
    assert!(block_len <= block::MAX_RLP_BLOCK_SIZE);
    assert!(block::MAX_RLP_BLOCK_SIZE - block_len < LEGACY.len());
    // The block passes every check before execution; the spec then rejects the first
    // transaction (r = 0 is no signature).
    assert_bounded(
        "legacy transactions at the block-size limit",
        &shape,
        Stage::Execution,
    );
}

#[test]
fn memory_bound_legacy_transactions_over_the_block_size_limit() {
    let shape = crafted(vec![LEGACY.to_vec(); 1_300_000], vec![]);
    assert_bounded("1.3M legacy transactions", &shape, Stage::BlockSize);
}

#[test]
fn memory_bound_withdrawals_over_the_block_size_limit() {
    // Each zero withdrawal is 25 bytes of block RLP, so 400K of them pass 8 MiB.
    let shape = crafted(vec![], vec![vec![0; 44]; 400_000]);
    assert_bounded("400K withdrawals", &shape, Stage::BlockSize);
}

fn rlp_header_len(len: usize) -> usize {
    if len < 56 {
        1
    } else {
        1 + (8 - (len as u64).leading_zeros() as usize / 8)
    }
}

/// The encoded size of a leaf whose path is one byte and whose value is `len` bytes.
fn leaf_len(len: usize) -> usize {
    let payload = 1 + rlp_header_len(len) + len;
    rlp_header_len(payload) + payload
}

#[test]
fn memory_bound_growing_transaction_leaves() {
    // The leaves are encoded in key order, rlp(1), rlp(2), ...; each needs one byte more than a
    // node buffer grown by doubling would hold, so such a buffer would double at every leaf
    // and spend about 4 times the largest transaction (2 times all of them), and a buffer
    // sized for the largest leaf would still spend it once.
    const BASE: usize = 16 * 1024;
    let mut sizes = vec![1usize, BASE];
    let mut capacity = leaf_len(BASE);
    for _ in 0..8 {
        let mut size = capacity + 1;
        while leaf_len(size) > capacity + 1 {
            size -= 1;
        }
        sizes.push(size);
        capacity = (2 * capacity).max(leaf_len(size));
    }
    // A first byte of 0x05 is no transaction type: the spec stops at the versioned hashes.
    let transactions: Vec<Vec<u8>> = sizes
        .iter()
        .map(|size| [vec![0x05], vec![0xab; size - 1]].concat())
        .collect();
    let largest = *sizes.iter().max().unwrap();
    let total: usize = sizes.iter().sum();
    let shape = crafted(transactions, vec![]);
    let (output, stage, spent) = run_counted(&shape);
    eprintln!(
        "growing leaves: largest {largest}, total {total}, spent {spent}, spent/largest {:.2}, \
         spent/total {:.2}",
        spent as f64 / largest as f64,
        spent as f64 / total as f64
    );
    assert_eq!(stage, Stage::VersionedHashes);
    assert_eq!(output[32], 0);
    assert_constant("growing leaves", spent, &shape);
}

#[test]
fn memory_bound_growing_request_lists() {
    // Each request list, with its type byte, is just over twice the one before, so a buffer
    // grown list by list would be reallocated at every list.
    let sizes = [192usize, 76, 116, 184, 68];
    let mut lists: Vec<Vec<Vec<u8>>> = Vec::new();
    let mut previous = 64 * 1024;
    for size in sizes {
        let count = 2 * previous / size + 1;
        lists.push(vec![vec![0x5a; size]; count]);
        previous = 1 + count * size;
    }
    let largest = previous;
    let total: usize = lists
        .iter()
        .zip(sizes)
        .map(|(list, size)| 1 + list.len() * size)
        .sum();
    let mut shape = passing_shape(vec![TestHeader::amsterdam()]);
    shape.deposits = lists[0].clone();
    shape.withdrawal_requests = lists[1].clone();
    shape.consolidations = lists[2].clone();
    shape.builder_deposits = lists[3].clone();
    shape.builder_exits = lists[4].clone();
    seal(&mut shape);
    let (output, stage, spent) = run_counted(&shape);
    eprintln!(
        "growing request lists: largest {largest}, total {total}, spent {spent}, \
         spent/largest {:.2}, spent/total {:.2}",
        spent as f64 / largest as f64,
        spent as f64 / total as f64
    );
    // The requests are only hashed into the header, so the block passes every check before
    // execution.
    assert_eq!(stage, Stage::Execution);
    assert_eq!(output[32], 0);
    assert!(largest > 2 * MIB, "{largest}");
    assert_constant("growing request lists", spent, &shape);
}

fn assert_constant(name: &str, spent: usize, shape: &Shape) {
    let bound = MIB + PER_HEADER * shape.headers.len();
    assert!(spent < bound, "{name}: {spent} bytes spent, bound {bound}");
}

#[test]
fn memory_bound_large_transaction_and_deposits() {
    // A transaction and a deposit list of 16 MiB each, with a block hash that matches neither:
    // the spec stops at the block hash, after building the header that hashes both.
    let transaction = [vec![0x05], vec![0xab; 16 * MIB - 1]].concat();
    let mut shape = crafted(vec![transaction], vec![]);
    shape.deposits = vec![vec![0x5a; 192]; 16 * MIB / 192];
    let (output, stage, spent) = run_counted(&shape);
    eprintln!("16 MiB transaction and deposits: stage {stage:?}, heap spent {spent} bytes");
    assert_eq!(stage, Stage::BlockHash);
    assert_eq!(output[32], 0);
    assert_constant("large transaction and deposits", spent, &shape);
}

#[test]
fn memory_bound_single_very_large_transaction() {
    let transaction = [vec![0x05], vec![0xcd; 48 * MIB]].concat();
    let shape = crafted(vec![transaction], vec![]);
    let (output, stage, spent) = run_counted(&shape);
    eprintln!("48 MiB transaction: stage {stage:?}, heap spent {spent} bytes");
    assert_eq!(stage, Stage::VersionedHashes);
    assert_eq!(output[32], 0);
    assert_constant("one very large transaction", spent, &shape);
}

/// A withdrawal of `amount` Gwei to the address whose last four bytes are `account`.
fn withdrawal(account: u32, amount: u64) -> Vec<u8> {
    let mut withdrawal = vec![0u8; 44];
    withdrawal[32..36].copy_from_slice(&account.to_be_bytes());
    withdrawal[36..44].copy_from_slice(&amount.to_le_bytes());
    withdrawal
}

#[test]
fn memory_bound_withdrawals_to_distinct_accounts() {
    // 300,000 withdrawals of 25 bytes of RLP each fit the block, each to an absent account of
    // the empty parent state, and cost no gas. The 30,000,000-gas block's access list names at
    // most 15,000 items, so the block fails once the withdrawals have read 15,001 accounts;
    // reading all of them would keep an overlay and a witness cache entry for each, hundreds
    // of MB.
    let shape = crafted(
        vec![],
        (0..300_000).map(|account| withdrawal(account, 1)).collect(),
    );
    let (output, stage, spent) = run_counted(&shape);
    eprintln!("300K withdrawals to distinct accounts: stage {stage:?}, heap spent {spent} bytes");
    assert_eq!(stage, Stage::Execution);
    assert_eq!(output[32], 0);
    assert!(spent < 64 * MIB, "{spent} bytes spent");
}

#[test]
fn memory_bound_zero_withdrawals_to_one_absent_account() {
    // Each touches the absent account and deletes it again, three journaled changes; one
    // transaction state for all of them would journal 900,000. The block then fails at the
    // EIP-7002 system call, whose contract the empty state lacks.
    let shape = crafted(vec![], vec![withdrawal(7, 0); 300_000]);
    let (output, stage, spent) = run_counted(&shape);
    eprintln!("300K zero withdrawals to one account: stage {stage:?}, heap spent {spent} bytes");
    assert_eq!(stage, Stage::Execution);
    assert_eq!(output[32], 0);
    assert!(spent < 8 * MIB, "{spent} bytes spent");
}

fn string(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    rlp::write_bytes(&mut out, bytes);
    out
}

fn list(items: &[Vec<u8>]) -> Vec<u8> {
    let payload: usize = items.iter().map(Vec::len).sum();
    let mut out = Vec::new();
    rlp::write_list_header(&mut out, payload);
    items.iter().for_each(|item| out.extend(item));
    out
}

#[test]
fn memory_bound_system_call_reads_past_the_item_limit() {
    // The parent state holds one account, the EIP-4788 contract, whose code reads slot i and
    // the balance of address i for i = 0, 1, 2, ... until its 30,000,000 gas run out: about
    // 11,700 distinct slots and accounts, which no block gas pays for. The 4,000,000-gas
    // block's access list may name 2,000 items, so the read that passes them fails the block;
    // reading on would keep an overlay and a witness cache entry for every one.
    let code = [
        0x5f, // PUSH0
        0x5b, // JUMPDEST
        0x80, 0x54, 0x50, // DUP1 SLOAD POP
        0x80, 0x31, 0x50, // DUP1 BALANCE POP
        0x60, 0x01, 0x01, // PUSH1 1 ADD
        0x60, 0x01, 0x56, // PUSH1 1 JUMP
    ];
    let account = list(&[
        string(&[]),
        string(&[]),
        string(&trie::EMPTY_TRIE_ROOT.0),
        string(&HostCrypto.keccak256(&code).0),
    ]);
    let key = HostCrypto.keccak256(&stateless::execution::BEACON_ROOTS_ADDRESS.0);
    let path = [&[0x20][..], &key.0[..]].concat();
    let leaf = list(&[string(&path), string(&account)]);
    let parent = TestHeader::amsterdam()
        .set(STATE_ROOT, HostCrypto.keccak256(&leaf).0.to_vec())
        .set(GAS_LIMIT, int(4_000_000))
        .set(GAS_USED, int(2_000_000));
    let mut shape = passing_shape(vec![TestHeader::amsterdam()]);
    shape.headers = chain(vec![TestHeader::amsterdam(), parent]);
    shape.parent_hash = HostCrypto.keccak256(shape.headers.last().unwrap()).0;
    shape.gas_limit = 4_000_000;
    shape.state = vec![leaf];
    shape.codes = vec![code.to_vec()];
    seal(&mut shape);
    let (output, stage, spent) = run_counted(&shape);
    eprintln!("system call reading past the item limit: stage {stage:?}, heap spent {spent} bytes");
    assert_eq!(stage, Stage::Execution);
    assert_eq!(output[32], 0);
    // About 2 KB for each item read, tables grown by doubling included: 4 MB here, 27 MB
    // without the limit.
    assert!(spent < 8 * MIB, "{spent} bytes spent");
}

/// `nibble_list_to_compact`.
fn compact(nibbles: &[u8], leaf: bool) -> Vec<u8> {
    let flag = if leaf { 2 } else { 0 };
    let mut out = Vec::new();
    let rest = if nibbles.len() % 2 == 1 {
        out.push(16 * (flag + 1) + nibbles[0]);
        &nibbles[1..]
    } else {
        out.push(16 * flag);
        nibbles
    };
    out.extend(rest.chunks(2).map(|pair| 16 * pair[0] + pair[1]));
    out
}

fn nibbles(bytes: &[u8]) -> Vec<u8> {
    bytes
        .iter()
        .flat_map(|byte| [byte >> 4, byte & 0x0f])
        .collect()
}

/// The encoding of the secured trie node over `pairs` (sorted by key nibbles, distinct, each
/// key's nibbles from `depth` on), every node of 32 bytes or more added to `entries`.
fn trie_node(pairs: &[(Vec<u8>, Vec<u8>)], depth: usize, entries: &mut Vec<Vec<u8>>) -> Vec<u8> {
    if let [(key, value)] = pairs {
        return list(&[string(&compact(&key[depth..], true)), string(value)]);
    }
    let (first, last) = (&pairs[0].0, &pairs[pairs.len() - 1].0);
    let shared = (depth..first.len())
        .take_while(|&at| first[at] == last[at])
        .count();
    let embed = |node: Vec<u8>, entries: &mut Vec<Vec<u8>>| {
        if node.len() < 32 {
            return node;
        }
        let reference = string(&HostCrypto.keccak256(&node).0);
        entries.push(node);
        reference
    };
    if shared > 0 {
        let child = trie_node(pairs, depth + shared, entries);
        let child = embed(child, entries);
        return list(&[
            string(&compact(&first[depth..depth + shared], false)),
            child,
        ]);
    }
    let mut items = vec![string(&[]); 17];
    for nibble in 0..16u8 {
        let group: Vec<_> = pairs
            .iter()
            .filter(|(key, _)| key[depth] == nibble)
            .cloned()
            .collect();
        if !group.is_empty() {
            let child = trie_node(&group, depth + 1, entries);
            items[usize::from(nibble)] = embed(child, entries);
        }
    }
    list(&items)
}

/// The root node of the secured trie of `pairs` (raw keys), every node added to `entries`.
fn secured_trie(pairs: &[(Vec<u8>, Vec<u8>)], entries: &mut Vec<Vec<u8>>) -> Vec<u8> {
    let mut hashed: Vec<(Vec<u8>, Vec<u8>)> = pairs
        .iter()
        .map(|(key, value)| (nibbles(&HostCrypto.keccak256(key).0), value.clone()))
        .collect();
    hashed.sort();
    let root = trie_node(&hashed, 0, entries);
    entries.push(root.clone());
    root
}

#[test]
fn memory_bound_system_call_updating_many_slots() {
    // A write-heavy block: the EIP-4788 contract's storage holds 8,000 slots, and its code
    // stores 2 into slot i for i = 0, 1, 2, ... while more than 100,000 gas is left, about
    // 2,500 updates out of its 30,000,000 gas. Each update joins the block diff and copies its
    // path in the storage trie for the post-state root; the request contracts stop at once,
    // so the block reaches the root and fails the comparisons after it.
    let code = [
        0x5f, // PUSH0
        0x5b, // JUMPDEST
        0x60, 0x02, 0x81, 0x55, // PUSH1 2 DUP2 SSTORE
        0x60, 0x01, 0x01, // PUSH1 1 ADD
        0x5a, 0x62, 0x01, 0x86, 0xa0, 0x10, // GAS PUSH3 100000 LT
        0x60, 0x01, 0x57, // PUSH1 1 JUMPI
        0x00, // STOP
    ];
    let mut entries = Vec::new();
    let slots: Vec<(Vec<u8>, Vec<u8>)> = (0..8000u32)
        .map(|slot| {
            let mut key = vec![0u8; 28];
            key.extend(slot.to_be_bytes());
            (key, vec![0x01])
        })
        .collect();
    let storage_root = HostCrypto.keccak256(&secured_trie(&slots, &mut entries));
    let account = |storage_root: &[u8], code: &[u8]| {
        list(&[
            string(&[0x01]),
            string(&[]),
            string(storage_root),
            string(&HostCrypto.keccak256(code).0),
        ])
    };
    let stop = [0x00u8];
    let mut accounts = vec![(
        stateless::execution::BEACON_ROOTS_ADDRESS.0.to_vec(),
        account(&storage_root.0, &code),
    )];
    for address in [
        stateless::execution::WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
        stateless::execution::CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS,
        stateless::execution::BUILDER_DEPOSIT_CONTRACT_ADDRESS,
        stateless::execution::BUILDER_EXIT_CONTRACT_ADDRESS,
    ] {
        accounts.push((address.0.to_vec(), account(&trie::EMPTY_TRIE_ROOT.0, &stop)));
    }
    let state_root = HostCrypto.keccak256(&secured_trie(&accounts, &mut entries));
    let parent = TestHeader::amsterdam()
        .set(STATE_ROOT, state_root.0.to_vec())
        .set(GAS_LIMIT, int(60_000_000))
        .set(GAS_USED, int(30_000_000));
    let mut shape = passing_shape(vec![TestHeader::amsterdam()]);
    shape.headers = chain(vec![TestHeader::amsterdam(), parent]);
    shape.parent_hash = HostCrypto.keccak256(shape.headers.last().unwrap()).0;
    shape.gas_limit = 60_000_000;
    shape.state = entries;
    shape.codes = vec![code.to_vec(), stop.to_vec()];
    seal(&mut shape);
    let witness: usize = shape.state.iter().map(Vec::len).sum();
    let input = shape.input();
    let (mut writes, mut at_root) = (0usize, 0usize);
    let before = SPENT.with(Cell::get);
    let (output, stage) = stateless::run_with_diff(&input, &HostCrypto, |diff| {
        writes = trie::BlockDiff::slots(diff, &stateless::execution::BEACON_ROOTS_ADDRESS).count();
        at_root = SPENT.with(Cell::get);
    });
    let after = SPENT.with(Cell::get);
    let (spent, root_spent) = (after - before, after - at_root);
    eprintln!(
        "system call updating slots: {writes} slots, {witness} witness bytes, stage {stage:?}, \
         heap spent {spent} bytes, {root_spent} of them from the post-state root on, {} per \
         slot",
        root_spent / writes.max(1)
    );
    assert!(stage > Stage::PostStateRoot, "{stage:?}");
    assert_eq!(output[32], 0);
    assert!(writes > 2000, "{writes} slots written");
    // The root copies about three branches and a leaf per slot, at about 70 bytes each, plus
    // its fixed buffers.
    assert!(
        root_spent < 512 * writes + MIB,
        "{root_spent} bytes spent on the root"
    );
    // Decoding the 8,000-slot trie and the overlay's entries for each slot read and written,
    // about 2 KB an item (the module documentation of `execution`), take the rest.
    assert!(spent < 6 * 1024 * writes + 8 * MIB, "{spent} bytes spent");
}
