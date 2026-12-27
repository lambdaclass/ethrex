//! Transient storage spends at most one transaction's table over a whole block: one `State`
//! runs many transactions, each storing as many transient keys as its execution gas can pay
//! for, and only the first allocates. ZisK's bump allocator never frees and its heap is about
//! 507 MiB, so a table left full by one transaction, or abandoned for a larger one as it grows,
//! would add up across a block's transactions.
//!
//! The frames of a transaction, too: a call chain as deep as its gas allows spends a stack and
//! a parked frame a level, not the memory each level could buy, and a frame that creates a
//! contract and reverts, over and over, gives back what the creation took.
//!
//! The global allocator here counts the way the bump allocator spends: every allocation adds
//! its size, a reallocation adds its new size, nothing is given back. Counts are per thread, so
//! the tests can run in parallel.

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use crypto::Crypto;
use evm::code::CODE_CACHE_BUDGET;
use evm::fork::{Amsterdam, Fork};
use evm::interpreter::STACK_LIMIT;
use evm::memory::FRAME_POOL_WORDS;
use evm::state::{Account, SlotKey, State, StateError, StateSource, TRANSIENT_KEYS};
use primitives::{Address, B256, U256};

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

struct Empty;

impl StateSource<'static> for Empty {
    fn account<C: Crypto>(&mut self, _: &Address, _: &C) -> Result<Option<Account>, StateError> {
        Ok(None)
    }

    fn storage<C: Crypto>(&mut self, _: &Address, _: &B256, _: &C) -> Result<U256, StateError> {
        Ok(U256::ZERO)
    }

    fn code(&mut self, _: &B256) -> Result<&'static [u8], StateError> {
        Err(StateError::MissingCode)
    }
}

fn spent() -> usize {
    SPENT.with(Cell::get)
}

fn slot(tx: u64, index: u64) -> B256 {
    let mut key = [0u8; 32];
    key[..8].copy_from_slice(&tx.to_be_bytes());
    key[24..].copy_from_slice(&index.to_be_bytes());
    B256(key)
}

/// Runs `transactions` transactions on one state, each against its own contract, storing
/// `keys` transient keys, and returns the heap each spent.
fn fill(transactions: u64, keys: u64) -> Vec<usize> {
    let mut state = State::new(Empty, 4, 4);
    let mut spent_by = Vec::new();
    for tx in 0..transactions {
        let before = spent();
        state.begin_transaction();
        let contract = Address([tx as u8 + 1; 20]);
        // Nothing an earlier transaction stored is left.
        if tx > 0 {
            let earlier = Address([tx as u8; 20]);
            assert_eq!(state.transient(&earlier, &slot(tx - 1, 0)), U256::ZERO);
            assert_eq!(
                state.transient(&earlier, &slot(tx - 1, keys - 1)),
                U256::ZERO
            );
        }
        for index in 0..keys {
            state.set_transient(&contract, &slot(tx, index), U256::from_u64(index + 1));
        }
        assert_eq!(
            state.transient(&contract, &slot(tx, keys - 1)),
            U256::from_u64(keys)
        );
        state.commit_transaction(&crypto::HostCrypto).unwrap();
        spent_by.push(spent() - before);
    }
    // The state's tables and lists stay allocated past the loop, so the counts above are what
    // the bump allocator would hold.
    drop(state);
    spent_by
}

#[test]
fn transient_storage_spends_one_transaction_table_per_block() {
    // A transaction's whole execution gas in TSTOREs, against eight contracts in a row: about
    // 125M gas of blocks.
    let keys = (Amsterdam::TX_MAX_GAS_LIMIT / Amsterdam::GAS_TSTORE) as usize;
    let spent_by = fill(8, keys as u64);
    let first = spent_by[0];
    let rest: usize = spent_by[1..].iter().sum();
    assert_eq!(rest, 0, "later transactions allocate nothing: {spent_by:?}");
    // The table's slots at the cap, its entries, the overflow's nodes for the keys past it and
    // the journal of the stores: a few hundred bytes a key, never a table sized from the gas.
    let table = 2 * TRANSIENT_KEYS * size_of::<u64>();
    let entries = keys * size_of::<(SlotKey, U256)>();
    assert!(first >= table + entries, "{first} < {table} + {entries}");
    assert!(first <= table + keys * 256, "{first} bytes for {keys} keys");
}

#[test]
fn a_larger_transaction_keeps_the_table_of_the_first() {
    // Small transactions, then ones that store past the table's keys: the slots stay those the
    // first store made, and only the keys the largest transaction stores add to them.
    let small = fill(4, 100);
    assert_eq!(small[1..].iter().sum::<usize>(), 0, "{small:?}");
    let mut state = State::new(Empty, 4, 4);
    let mut spent_by = Vec::new();
    for (tx, keys) in [(0u64, 100u64), (1, 100), (2, 25_000), (3, 25_000), (4, 100)] {
        let before = spent();
        state.begin_transaction();
        let contract = Address([tx as u8 + 1; 20]);
        for index in 0..keys {
            state.set_transient(&contract, &slot(tx, index), U256::ONE);
        }
        state.commit_transaction(&crypto::HostCrypto).unwrap();
        spent_by.push(spent() - before);
    }
    let table = 2 * TRANSIENT_KEYS * size_of::<u64>();
    assert!(spent_by[0] >= table, "{spent_by:?}");
    assert_eq!((spent_by[1], spent_by[4]), (0, 0), "{spent_by:?}");
    // Another 25,000 keys may need a few more overflow nodes than the last.
    assert!(spent_by[3] < 16 << 10, "{spent_by:?}");
    let total: usize = spent_by.iter().sum();
    assert!(total <= table + 25_000 * 256, "{total} bytes");
}

/// Keys whose words XOR to one fold, so they share one home slot and all but the first few
/// land in the table's overflow map.
fn colliding(index: u64) -> B256 {
    let mut key = [0u8; 32];
    key[..8].copy_from_slice(&0x1234u64.to_le_bytes());
    key[8..16].copy_from_slice(&index.to_le_bytes());
    key[16..24].copy_from_slice(&index.to_le_bytes());
    B256(key)
}

#[test]
fn transient_keys_in_one_probe_window_reuse_the_overflow_each_transaction() {
    let mut state = State::new(Empty, 4, 4);
    let contract = Address([0xcc; 20]);
    let mut spent_by = Vec::new();
    for _ in 0..4 {
        let before = spent();
        state.begin_transaction();
        for index in 0..5_000 {
            state.set_transient(&contract, &colliding(index), U256::from_u64(index + 1));
        }
        assert_eq!(
            state.transient(&contract, &colliding(4_999)),
            U256::from_u64(5_000)
        );
        state.commit_transaction(&crypto::HostCrypto).unwrap();
        spent_by.push(spent() - before);
    }
    drop(state);
    // The first transaction allocates the table and about 5,000 overflow nodes; the next ones
    // fill the same nodes. A map that freed them would spend some 850 KB each time.
    assert!(spent_by[0] > 5_000 * 100, "{spent_by:?}");
    assert!(
        spent_by[1..].iter().all(|spent| *spent < 4_096),
        "{spent_by:?}"
    );
}

/// A contract that takes its depth as calldata (the transaction's empty calldata is depth 0),
/// calls itself with all its gas and its depth plus one, and returns the deepest depth below it,
/// or its own when its child fails: no storage, transient or not, which the transaction's tables
/// would hold beside the frames.
fn self_caller() -> Vec<u8> {
    vec![
        0x5f, 0x35, 0x60, 0x01, 0x01, // CALLDATALOAD 0, +1
        0x80, 0x5f, 0x52, // MSTORE it at 0
        0x60, 0x20, 0x5f, 0x60, 0x20, 0x5f, 0x5f, 0x30, 0x5a,
        0xf1, // CALL(GAS, self, 0, 0..32, 0..32)
        0x50, 0x60, 0x20, 0x5f, 0xf3, // RETURN 0..32
    ]
}

#[test]
fn a_deep_call_chain_spends_a_stack_a_level() {
    let contract = Address([0xc0; 20]);
    let mut source = common::Source::default();
    source.account(contract, U256::ZERO, &self_caller());
    let before = spent();
    let run = common::run(source, Some(&contract), 30_000_000, 0, &[]);
    let spent = spent() - before;
    assert!(run.executed.unwrap().succeeded);
    let output: [u8; 32] = run.pool.last_output().try_into().unwrap();
    let depth = U256::from_be_bytes(&output).to_u64().unwrap() as usize;
    assert!(depth > 400, "{depth}");
    // A 32 KiB stack and a few hundred bytes of parked frame a level, plus the transaction's
    // tables and the frame pool, which the memory takes at once when a second frame expands
    // it. Reserving each frame the memory its gas could buy would take about 127x the top
    // frame's 2.9 MB.
    let stacks = (depth + 1) * STACK_LIMIT * 32;
    let pool = FRAME_POOL_WORDS * 32;
    assert!(spent >= stacks + pool, "{spent} < {stacks} + {pool}");
    assert!(
        spent <= stacks + pool + (4 << 20),
        "{spent} bytes for {depth} levels"
    );
}

/// A transaction whose contract calls a child `iterations` times; the child creates a contract
/// from a 40-byte initcode that deploys 4,096 bytes starting with the iteration's number, so
/// every deployment differs, then reverts with the address CREATE returned, which the
/// contract counts in slot 1 when it is not zero.
fn create_and_revert(iterations: u16) -> usize {
    let child = Address([0xc1; 20]);
    let top = Address([0xc0; 20]);
    let mut init = vec![0x7f];
    init.extend([0; 32]);
    init.extend([0x5f, 0x52, 0x61, 0x10, 0x00, 0x5f, 0xf3]);
    assert_eq!(init.len(), 40);
    // CODECOPY the initcode, write the number over its PUSH32, CREATE, then REVERT with the
    // address.
    let mut child_code = vec![0x60, 40, 0x60, 22, 0x5f, 0x39, 0x5f, 0x35, 0x60, 0x01, 0x52];
    child_code.extend([
        0x60, 40, 0x5f, 0x5f, 0xf0, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xfd,
    ]);
    assert_eq!(child_code.len(), 22);
    child_code.extend(&init);
    // For `iterations` down to 1: MSTORE the number at 0, CALL the child with it and 32 bytes
    // out, and add 1 to slot 1 when the address it returned is not zero.
    let [high, low] = iterations.to_be_bytes();
    let mut top_code = vec![0x61, high, low, 0x5b, 0x80, 0x5f, 0x52];
    top_code.extend([0x60, 0x20, 0x5f, 0x60, 0x20, 0x5f, 0x5f, 0x73]);
    top_code.extend(child.0);
    top_code.extend([0x5a, 0xf1, 0x50]);
    top_code.extend([
        0x5f, 0x51, 0x15, 0x15, 0x60, 0x01, 0x54, 0x01, 0x60, 0x01, 0x55,
    ]);
    top_code.extend([0x60, 0x01, 0x90, 0x03, 0x80, 0x61, 0x00, 0x03, 0x57]);
    top_code.push(0x00);
    let mut source = common::Source::default();
    source
        .account(top, U256::ZERO, &top_code)
        .account(child, U256::ZERO, &child_code);
    let before = spent();
    // Each deployment holds 6.3 M of state gas until its revert gives it back.
    let mut run = common::run(source, Some(&top), (1 << 24) + 7_000_000, 0, &[]);
    let spent = spent() - before;
    let executed = run.executed.unwrap();
    assert!(executed.succeeded);
    assert!(executed.gas_used > u64::from(iterations) * 10_000);
    // Every CREATE deployed before its revert undid it.
    assert_eq!(run.slot(top, 1), U256::from_u64(u64::from(iterations)));
    // The deployment is undone: the address it took holds nothing.
    let mut encoding = vec![0xd6, 0x94];
    encoding.extend(child.0);
    encoding.push(0x01);
    let created = Address::from_slice(&crypto::HostCrypto.keccak256(&encoding).0[12..]).unwrap();
    assert!(run.account(created).is_none());
    spent
}

#[test]
fn creating_and_reverting_again_and_again_reuses_the_same_memory() {
    let few = create_and_revert(50);
    let many = create_and_revert(400);
    // A copy of each 4 KiB code kept past its revert would add 1.4 MB; what grows is the
    // table of the codes' hashes, a few dozen bytes a deployment.
    assert!(
        many <= few + (256 << 10),
        "{few} bytes for 50, {many} for 400"
    );
}

/// A block of `transactions` transactions, each of which cold-calls `per_transaction` distinct
/// contracts of `size` bytes (a STOP, then bytes naming the contract) at consecutive
/// addresses: the heap the block spends.
fn cold_calls_to_distinct_codes(transactions: u32, per_transaction: u32, size: usize) -> usize {
    let base = 0xd0_0000_0000u64;
    let address = |index: u32| {
        let mut address = [0u8; 20];
        address[12..].copy_from_slice(&(base + u64::from(index)).to_be_bytes());
        Address(address)
    };
    // For n down to 1: CALL(GAS, base + offset + n), the offset the calldata's word.
    let [high, low] = (per_transaction as u16).to_be_bytes();
    let mut driver = vec![0x61, high, low, 0x5b, 0x5f, 0x5f, 0x5f, 0x5f, 0x5f, 0x85];
    driver.extend([0x5f, 0x35, 0x01, 0x73]);
    driver.extend(address(0).0);
    driver.extend([0x01, 0x5a, 0xf1, 0x50]);
    driver.extend([0x60, 0x01, 0x90, 0x03, 0x80, 0x61, 0x00, 0x03, 0x57, 0x00]);
    let driver_address = Address([0xc0; 20]);
    let mut source = common::Source::default();
    source.account(driver_address, U256::ZERO, &driver);
    for index in 1..=transactions * per_transaction {
        let mut code = vec![0x5b; size];
        code[0] = 0x00;
        code[1..5].copy_from_slice(&index.to_be_bytes());
        source.account(address(index), U256::ZERO, &code);
    }
    let block: Vec<_> = (0..transactions)
        .map(|tx| {
            let offset = U256::from_u64(u64::from(tx * per_transaction)).to_be_bytes();
            (Some(driver_address), 15_000_000, 0, offset.to_vec())
        })
        .collect();
    let before = spent();
    let ended = common::run_block(source, &block);
    let spent = spent() - before;
    for executed in ended {
        let executed = executed.unwrap();
        assert!(executed.succeeded);
        // Each call reached a cold account.
        assert!(executed.gas_used > u64::from(per_transaction) * 3_000);
    }
    spent
}

#[test]
fn a_block_of_cold_calls_to_distinct_codes_holds_the_code_cache_to_its_budget() {
    // Three transactions of 3,000 distinct 24 KiB codes, 221 MB of code: past the budget
    // within the first transaction, and again across them. The same block over 64-byte codes
    // spends what is not code: the overlay of 9,000 accounts, the frames' buffers.
    let small = cold_calls_to_distinct_codes(3, 3_000, 64);
    let large = cold_calls_to_distinct_codes(3, 3_000, 24 << 10);
    // A cache that took every code would hold about 250 MB more.
    let bound = small + CODE_CACHE_BUDGET + (4 << 20);
    assert!(
        large <= bound,
        "{large} bytes, {small} without code, bound {bound}"
    );
}
