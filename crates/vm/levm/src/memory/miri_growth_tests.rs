//! Memory-growth tests sized for Miri (`.github/scripts/miri.sh levm`).
//!
//! [`Memory::cached_base`] is a raw pointer into the call frames' shared `Vec<u8>`. Any
//! growth past the `Vec`'s capacity reallocates it, so a frame whose pointer is not
//! refreshed afterwards reads or writes freed memory. That is undefined behaviour a normal
//! test run may not notice (the old allocation often still holds the old bytes), but Miri
//! reports it. These tests grow memory past capacity in every way the interpreter can
//! (MSTORE, a CALL's return region, a child frame's own growth, RETURNDATACOPY, MCOPY, and
//! a child that reverts), and then read and write the grown memory through the in-bounds
//! fast paths that use the cached pointer. Each transaction runs on the three dispatch
//! loops (TCO, `run_dispatch_fast`, and the traced reference loop) and its output is
//! checked byte for byte.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]

use super::*;
use crate::{
    Environment,
    db::{Database, gen_db::GeneralizedDatabase},
    errors::{DatabaseError, TxResult},
    vm::{VM, VMType},
};
use ethrex_common::{
    Address, H256,
    types::{
        AccountState, ChainConfig, Code, CodeMetadata, EIP1559Transaction, Fork, Transaction,
        TxKind,
    },
};
use std::sync::Arc;

// --- Direct `Memory` tests -------------------------------------------------------------

/// A 32-byte word with no zero bytes whose bytes depend on `tag`.
fn word(tag: u8) -> [u8; 32] {
    core::array::from_fn(|i| tag ^ (i as u8) | 1)
}

#[test]
fn cached_accessors_follow_reallocation_by_own_growth() {
    let mut mem = Memory::new();
    mem.store_data(0, &word(0x10)).unwrap();
    let mut grown_to = 32;
    for (i, target) in [0x100usize, 0x800, 0x2000].into_iter().enumerate() {
        let before = mem.buffer_addr();
        mem.resize(target).unwrap();
        // Under Miri a reallocation always moves the buffer; natively `realloc` may grow
        // it in place.
        if cfg!(miri) {
            assert_ne!(
                mem.buffer_addr(),
                before,
                "growth to {target:#x} did not move"
            );
        }
        let tag = 0x20 + i as u8;
        // SAFETY: `resize` set `cached_base` and every range is below `mem.len()`.
        #[expect(unsafe_code, reason = "cached accessors under test")]
        unsafe {
            assert_eq!(mem.load_word_cached(0), U256::from_big_endian(&word(0x10)));
            // The bytes grown into are zero.
            assert_eq!(mem.load_word_cached(target - 32), U256::zero());
            assert_eq!(mem.load_word_cached(grown_to), U256::zero());
            mem.store_word_cached(target - 32, U256::from_big_endian(&word(tag)));
            mem.store_byte_cached(target - 33, tag);
            mem.copy_within_cached(target - 32, 32, 32);
            mem.store_slice_zero_padded_cached(64, &word(tag), 16, 32);
        }
        let mut padded = [0u8; 32];
        padded[..16].copy_from_slice(&word(tag)[16..]);
        assert_eq!(mem.load_range(32, 32).unwrap().as_ref(), &word(tag));
        assert_eq!(mem.load_range(64, 32).unwrap().as_ref(), &padded);
        assert_eq!(mem.load_range(target - 33, 1).unwrap().as_ref(), &[tag]);
        grown_to = target;
        // Leave no spare capacity so the next resize must reallocate.
        mem.buffer.borrow_mut().shrink_to_fit();
        mem.refresh_cached_base().unwrap();
    }
}

#[test]
fn cached_accessors_follow_reallocation_by_child_frame() {
    let mut parent = Memory::new();
    parent.store_data(0, &word(0x31)).unwrap();
    parent.store_data(32, &word(0x32)).unwrap();
    parent.buffer.borrow_mut().shrink_to_fit();
    parent.refresh_cached_base().unwrap();
    let before = parent.buffer_addr();

    // The child shares the buffer and grows it far past its capacity: the parent's cached
    // pointer now points into the freed allocation.
    let mut child = parent.next_memory();
    child.store_data(0x3000, &word(0x41)).unwrap();
    // `store_data` wrote through a `&mut` borrow after setting `cached_base`; refresh before
    // using the cached accessors, as the interpreter does.
    child.refresh_cached_base().unwrap();
    if cfg!(miri) {
        assert_ne!(
            parent.buffer_addr(),
            before,
            "child growth did not move the buffer"
        );
    }
    // SAFETY: the child's `resize` set its `cached_base`; 0x3000 + 32 <= child.len().
    #[expect(unsafe_code, reason = "cached accessors under test")]
    unsafe {
        assert_eq!(
            child.load_word_cached(0x3000),
            U256::from_big_endian(&word(0x41))
        );
    }
    let child_bytes = child.load_range(0x3000, 32).unwrap();
    child.truncate_to_base();
    drop(child);

    // What a frame does when a child returns: refresh, then use the fast paths.
    parent.refresh_cached_base().unwrap();
    // SAFETY: refreshed above; every range is below `parent.len()` (64).
    #[expect(unsafe_code, reason = "cached accessors under test")]
    unsafe {
        assert_eq!(
            parent.load_word_cached(0),
            U256::from_big_endian(&word(0x31))
        );
        assert_eq!(
            parent.load_word_cached(32),
            U256::from_big_endian(&word(0x32))
        );
        parent.store_slice_zero_padded_cached(0, &child_bytes, 0, 32);
        parent.copy_within_cached(0, 32, 32);
    }
    assert_eq!(
        parent.load_range(0, 64).unwrap().as_ref(),
        &[word(0x41), word(0x41)].concat()
    );
}

// --- Whole transactions on every dispatch loop -------------------------------------------

const SENDER: u64 = 0x1001;
const ENTRY: u64 = 0xA000;
const CHILD_RETURNS: u64 = 0xB000;
const CHILD_REVERTS: u64 = 0xC000;
const MIDDLE: u64 = 0xD000;
const CHILD_CALLDATA_GROW: u64 = 0xE000;

/// Minimal bytecode builder.
#[derive(Default)]
struct Asm(Vec<u8>);

impl Asm {
    fn push(mut self, v: u64) -> Self {
        if v == 0 {
            self.0.push(0x5F); // PUSH0
        } else if v <= 0xFF {
            self.0.extend([0x60, v as u8]); // PUSH1
        } else {
            assert!(v <= 0xFFFF);
            self.0.extend([0x61, (v >> 8) as u8, v as u8]); // PUSH2
        }
        self
    }
    fn push_word(mut self, w: [u8; 32]) -> Self {
        self.0.push(0x7F); // PUSH32
        self.0.extend(w);
        self
    }
    fn op(mut self, op: u8) -> Self {
        self.0.push(op);
        self
    }
    /// MSTORE(offset, w)
    fn mstore(self, offset: u64, w: [u8; 32]) -> Self {
        self.push_word(w).push(offset).op(0x52)
    }
    /// MSTORE(to, MLOAD(from))
    fn mload_to(self, from: u64, to: u64) -> Self {
        self.push(from).op(0x51).push(to).op(0x52)
    }
    /// MSTORE8(offset, b)
    fn mstore8(self, offset: u64, b: u8) -> Self {
        self.push(u64::from(b)).push(offset).op(0x53)
    }
    /// POP(CALL(GAS, to, 0, 0, 0, ret_offset, ret_size))
    fn call(self, to: u64, ret_offset: u64, ret_size: u64) -> Self {
        self.push(ret_size)
            .push(ret_offset)
            .push(0)
            .push(0)
            .push(0)
            .push(to)
            .op(0x5A) // GAS
            .op(0xF1) // CALL
            .op(0x50) // POP
    }
    /// MSTORE(at, CALL(GAS, to, 0, 0, 0, 0, 0))
    fn call_status_to(self, to: u64, at: u64) -> Self {
        self.push(0)
            .push(0)
            .push(0)
            .push(0)
            .push(0)
            .push(to)
            .op(0x5A) // GAS
            .op(0xF1) // CALL
            .push(at)
            .op(0x52) // MSTORE
    }
    /// RETURNDATACOPY(dst, src, len)
    fn returndatacopy(self, dst: u64, src: u64, len: u64) -> Self {
        self.push(len).push(src).push(dst).op(0x3E)
    }
    /// MCOPY(dst, src, len)
    fn mcopy(self, dst: u64, src: u64, len: u64) -> Self {
        self.push(len).push(src).push(dst).op(0x5E)
    }
    fn ret(self, offset: u64, len: u64) -> Vec<u8> {
        self.push(len).push(offset).op(0xF3).0
    }
    fn revert(self, offset: u64, len: u64) -> Vec<u8> {
        self.push(len).push(offset).op(0xFD).0
    }
}

/// Grows its own memory to 0x4020 bytes (reallocating the buffer it shares with its
/// caller), then returns `word(0xB0)`.
fn child_returns() -> Vec<u8> {
    Asm::default()
        .mstore(0x4000, word(0xBF))
        .mstore(0, word(0xB0))
        .mload_to(0x4000, 0x20) // in-bounds read after its own growth
        .ret(0, 0x20)
}

/// Grows its own memory to 0x6020 bytes, then reverts with `word(0xC0)`.
fn child_reverts() -> Vec<u8> {
    Asm::default()
        .mstore(0x6000, word(0xCF))
        .mstore(0, word(0xC0))
        .revert(0, 0x20)
}

/// Writes a marker, calls `CHILD_RETURNS` (whose growth reallocates the shared buffer
/// under this frame too), then reads the marker and copies the child's output, and
/// returns `[child word, marker]`.
///
/// Calls with an empty return region here and below on purpose: copying a return region
/// into memory goes through `Memory::resize`, which itself refreshes the cached pointer
/// and would hide a missing refresh after the child returns.
fn middle() -> Vec<u8> {
    Asm::default()
        .mstore(0x20, word(0xD0))
        .call(CHILD_RETURNS, 0, 0)
        .mload_to(0x20, 0x20) // first access after the child returned
        .returndatacopy(0, 0, 0x20)
        .ret(0, 0x40)
}

/// Child called with 96 bytes of `CallData::CallerMemory`:
/// 1. Runs Solidity's `PUSH1 0x80; PUSH1 0x40; MSTORE` cold 0->96B grow prologue.
/// 2. Reads calldata via `PUSH0; CALLDATALOAD; PUSH1 0xE0; SHR` + `CALLDATALOAD(32)`.
/// 3. Grows its own memory past Vec capacity via `MSTORE(0x4000)`, `MLOAD(0x8000)`, `MSTORE8(0xC000)`,
///    re-reading `CallerMemory` via `CALLDATALOAD` and `CALLDATACOPY` after every reallocation!
fn child_calldata_grow() -> Vec<u8> {
    let mut bc = vec![
        // Solidity prologue: `60 80 60 40 52` (cold 0 -> 96 B grow + shared calldata refresh)
        0x60, 0x80, 0x60, 0x40, 0x52,
        // Read selector from word 0: PUSH0; CALLDATALOAD; PUSH1 0xE0; SHR -> store at 0x00
        0x5F, 0x35, 0x60, 0xE0, 0x1C, 0x5F, 0x52,
        // Grow past Vec capacity via MSTORE at 0x4000 (reallocates shared buffer!)
        0x60, 0x77, 0x61, 0x40, 0x00, 0x52,
        // Read calldata word 0 and word 1 after MSTORE grow -> store at 0x20 and 0x40
        0x5F, 0x35, 0x60, 0x20, 0x52, 0x60, 0x20, 0x35, 0x60, 0x40, 0x52,
        // Grow again via MLOAD at 0x8000 (reallocates shared buffer!)
        0x61, 0x80, 0x00, 0x51, 0x50,
        // CALLDATACOPY(dst=0x60, src=0x40, len=0x20) after MLOAD grow
        0x60, 0x20, 0x60, 0x40, 0x60, 0x60, 0x37,
        // Grow again via MSTORE8 at 0xC000 (reallocates shared buffer!)
        0x60, 0xAB, 0x61, 0xC0, 0x00, 0x53,
        // CALLDATALOAD(0x20) after MSTORE8 grow -> store at 0x80
        0x60, 0x20, 0x35, 0x60, 0x80, 0x52, // RETURN(0x00, 0xA0) (5 words = 160 bytes)
        0x60, 0xA0, 0x5F, 0xF3,
    ];
    let _ = &mut bc;
    bc
}

struct Db {
    contracts: Vec<(Address, Code)>,
}

impl Database for Db {
    fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
        if addr == Address::from_low_u64_be(SENDER) {
            return Ok(AccountState {
                balance: U256::from(10u64.pow(18)),
                ..Default::default()
            });
        }
        Ok(match self.contracts.iter().find(|(a, _)| *a == addr) {
            Some((_, code)) => AccountState {
                nonce: 1,
                code_hash: code.hash,
                ..Default::default()
            },
            None => AccountState::default(),
        })
    }
    fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
        Ok(U256::zero())
    }
    fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
        Ok(H256::zero())
    }
    fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
        Ok(ChainConfig::default())
    }
    fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
        Ok(self
            .contracts
            .iter()
            .find(|(_, c)| c.hash == code_hash)
            .map(|(_, c)| c.clone())
            .unwrap_or_default())
    }
    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
        let length = self
            .contracts
            .iter()
            .find(|(_, c)| c.hash == code_hash)
            .map_or(0, |(_, c)| c.len() as u64);
        Ok(CodeMetadata { length })
    }
}

#[derive(Clone, Copy, Debug)]
enum Dispatch {
    /// `VM::execute`, which takes `run_dispatch_tco` when it is compiled in.
    Default,
    /// `run_dispatch_fast`, the non-TCO register loop.
    #[cfg(not(feature = "perf_opcode_timings"))]
    Fast,
    /// The traced reference loop, which never uses the cached pointer.
    Traced,
}

/// `(calls to run_dispatch_tco, handler chains it entered)` on this thread since the last
/// call, or `None` when the TCO loop is not compiled in.
#[cfg(all(
    feature = "nightly-tco",
    not(feature = "perf_opcode_timings"),
    not(target_os = "zkvm"),
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn take_tco_probe() -> Option<(u64, u64)> {
    let probe = crate::tco_dispatch::test_probe::take();
    Some((probe.runs, probe.chains))
}

#[cfg(not(all(
    feature = "nightly-tco",
    not(feature = "perf_opcode_timings"),
    not(target_os = "zkvm"),
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
fn take_tco_probe() -> Option<(u64, u64)> {
    None
}

/// Runs a call to `ENTRY` (whose code is `entry`) and returns (success, output).
fn run(entry: &[u8], dispatch: Dispatch) -> (bool, Vec<u8>) {
    let code = |bc: Vec<u8>| {
        let hash = H256(ethrex_crypto::keccak::keccak_hash(&bc));
        Code::from_bytecode_unchecked(Bytes::from(bc), hash)
    };
    let contracts = vec![
        (Address::from_low_u64_be(ENTRY), code(entry.to_vec())),
        (
            Address::from_low_u64_be(CHILD_RETURNS),
            code(child_returns()),
        ),
        (
            Address::from_low_u64_be(CHILD_REVERTS),
            code(child_reverts()),
        ),
        (Address::from_low_u64_be(MIDDLE), code(middle())),
        (
            Address::from_low_u64_be(CHILD_CALLDATA_GROW),
            code(child_calldata_grow()),
        ),
    ];
    let mut db = GeneralizedDatabase::new(Arc::new(Db { contracts }));
    let gas_limit = 1_000_000;
    let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id: 1,
        max_fee_per_gas: 1,
        gas_limit,
        to: TxKind::Call(Address::from_low_u64_be(ENTRY)),
        ..Default::default()
    });
    let mut env = Environment {
        origin: Address::from_low_u64_be(SENDER),
        gas_limit,
        block_gas_limit: 30_000_000,
        chain_id: U256::from(1),
        ..Default::default()
    };
    // Prague: has MCOPY, and is >= Shanghai, so `VM::execute` takes the TCO loop.
    env.config.fork = Fork::Prague;
    let mut vm = VM::new(
        env,
        &mut db,
        &tx,
        crate::tracing::LevmCallTracer::disabled(),
        VMType::L1,
        ethrex_crypto::native_crypto(),
        None,
    )
    .unwrap();
    match dispatch {
        Dispatch::Default => {
            take_tco_probe();
            let report = vm.execute().unwrap();
            // With TCO compiled in, Prague takes `run_dispatch_tco`: it must have been called
            // once and have entered at least one handler chain. It never builds the
            // basic-block table that `run_dispatch_fast` uses.
            if let Some((runs, chains)) = take_tco_probe() {
                assert_eq!(runs, 1, "VM::execute did not run the TCO loop");
                assert!(chains >= 1, "the TCO loop entered no handler chain");
                assert!(
                    vm.current_call_frame.basic_blocks.is_none(),
                    "VM::execute did not take the TCO loop"
                );
            }
            (
                matches!(report.result, TxResult::Success),
                report.output.to_vec(),
            )
        }
        Dispatch::Traced => {
            vm.opcode_tracer.active = true;
            vm.opcode_tracer.cfg.disable_storage = true;
            take_tco_probe();
            let report = vm.execute().unwrap();
            if let Some((runs, _)) = take_tco_probe() {
                assert_eq!(runs, 0, "the traced loop ran the TCO loop");
            }
            (
                matches!(report.result, TxResult::Success),
                report.output.to_vec(),
            )
        }
        #[cfg(not(feature = "perf_opcode_timings"))]
        Dispatch::Fast => {
            vm.prepare_execution().unwrap();
            take_tco_probe();
            let ctx = vm.run_dispatch_fast().unwrap();
            if let Some((runs, _)) = take_tco_probe() {
                assert_eq!(runs, 0, "run_dispatch_fast ran the TCO loop");
            }
            (ctx.is_success(), ctx.output.to_vec())
        }
    }
}

/// Runs `entry` on every dispatch loop and checks each against the expected result.
fn assert_all_dispatches(entry: &[u8], success: bool, output: &[u8]) {
    for dispatch in [
        Dispatch::Default,
        #[cfg(not(feature = "perf_opcode_timings"))]
        Dispatch::Fast,
        Dispatch::Traced,
    ] {
        let (ok, out) = run(entry, dispatch);
        assert_eq!(ok, success, "{dispatch:?}: success");
        assert_eq!(out, output, "{dispatch:?}: output");
    }
}

#[test]
fn mstore_growth_then_cached_mload_and_mstore() {
    // Grow step by step; after each growth read and write the new memory in bounds.
    // Output: [word(1), word(tag) x3, byte-word x3], where a byte-word is the word below
    // each grown region, all zero but its last byte, written by MSTORE8.
    let mut asm = Asm::default().mstore(0, word(0x01));
    let mut expected = vec![word(0x01)];
    let mut byte_words = Vec::new();
    for (i, offset) in [0x200u64, 0x1000, 0x3000].into_iter().enumerate() {
        let tag = 0x10 + i as u8;
        asm = asm
            .mstore(offset, word(tag)) // grows past capacity
            .mload_to(offset, 0x20 * (i as u64 + 1)) // in-bounds load and store
            .mstore8(offset - 1, tag) // in-bounds byte store just below it
            .mload_to(offset - 32, 0x80 + 0x20 * i as u64) // the word holding that byte
            .mload_to(0, 0); // and the first word, written before every growth
        expected.push(word(tag));
        let mut w = [0u8; 32];
        w[31] = tag;
        byte_words.push(w);
    }
    expected.extend(byte_words);
    let entry = asm.ret(0, 0xE0);
    assert_all_dispatches(&entry, true, &expected.concat());
}

#[test]
fn call_return_data_after_child_reallocates() {
    let entry = Asm::default()
        .mstore(0x60, word(0xA1)) // our memory: 0x80 bytes
        // Return region in bounds; the child grows the shared buffer to ~0x40a0.
        .call(CHILD_RETURNS, 0x20, 0x20)
        // Return region past our size: we grow first, then the child grows again.
        .call(CHILD_RETURNS, 0x5000, 0x20)
        .mload_to(0x5000, 0x40) // in-bounds load from the second return region
        .returndatacopy(0, 0, 0x20) // in bounds
        .mload_to(0x60, 0x60) // marker written before both calls
        .ret(0, 0x80);
    let expected = [word(0xB0), word(0xB0), word(0xB0), word(0xA1)].concat();
    assert_all_dispatches(&entry, true, &expected);
}

#[test]
fn cached_access_right_after_child_reallocates() {
    let entry = Asm::default()
        .mstore(0x80, word(0xA7)) // our memory: 0xa0 bytes
        .mstore(0x60, word(0xA6))
        // No return region: nothing in CALL touches our memory after the child returns.
        // Its status (1) is stored at 0x80: the first access after the child moved the
        // buffer, an in-bounds cached store.
        .call_status_to(CHILD_RETURNS, 0x80)
        .mload_to(0x60, 0x60)
        .returndatacopy(0, 0, 0x20) // in bounds
        .mcopy(0x20, 0, 0x20) // in bounds
        .mcopy(0x40, 0, 0x20)
        .ret(0, 0xA0);
    let mut one = [0u8; 32];
    one[31] = 1;
    let expected = [word(0xB0), word(0xB0), word(0xB0), word(0xA6), one].concat();
    assert_all_dispatches(&entry, true, &expected);
}

#[test]
fn returndatacopy_and_mcopy_grow_then_cached_copies() {
    let entry = Asm::default()
        .mstore(0, word(0xA2))
        // The child leaves the shared buffer with about 0x4040 bytes of capacity, so both
        // copies below must grow it past that and reallocate.
        .call(CHILD_RETURNS, 0, 0)
        .returndatacopy(0x9000, 0, 0x20) // grows to 0x9020, past capacity
        .returndatacopy(0x20, 0, 0x20) // in bounds
        .mcopy(0xC000, 0, 0x20) // grows to 0xC020, past the doubled capacity
        .mcopy(0x40, 0x9000, 0x20) // in bounds, after both growths
        .mcopy(0x60, 0xC000, 0x20) // in bounds
        .mcopy(0x10, 0x20, 0x20) // in bounds, overlapping
        .ret(0, 0x80);
    let mut expected = [word(0xA2), word(0xB0), word(0xB0), word(0xA2)].concat();
    expected.copy_within(0x20..0x40, 0x10);
    assert_all_dispatches(&entry, true, &expected);
}

#[test]
fn child_revert_after_growth_then_top_level_revert() {
    let entry = Asm::default()
        .mstore(0x60, word(0xA3))
        // The child grows the shared buffer to ~0x60a0, then reverts with data. CALL's
        // status (0) goes to 0x80; MSTORE there is an in-bounds cached store (memory is
        // 0xa0 bytes), the first access after the child moved the buffer.
        .mstore(0x80, [0xFF; 32])
        .call_status_to(CHILD_REVERTS, 0x80)
        .mload_to(0x60, 0x60)
        .returndatacopy(0x20, 0, 0x20)
        .returndatacopy(0, 0, 0x20)
        .mcopy(0x40, 0x20, 0x20)
        // Grow ourselves after the revert, then revert the transaction with our data.
        .mstore(0x7000, word(0xA4))
        .mload_to(0x7000, 0x7000)
        .revert(0, 0xA0);
    let expected = [word(0xC0), word(0xC0), word(0xC0), word(0xA3), [0; 32]].concat();
    assert_all_dispatches(&entry, false, &expected);
}

#[test]
fn nested_frames_all_see_reallocation_by_grandchild() {
    // ENTRY -> MIDDLE -> CHILD_RETURNS: the grandchild's growth moves the buffer under
    // both suspended frames.
    let entry = Asm::default()
        .mstore(0x60, word(0xA5))
        .call(MIDDLE, 0, 0)
        .mload_to(0x60, 0x60) // first access after the grandchild moved the buffer
        .returndatacopy(0, 0, 0x40)
        .mcopy(0x40, 0, 0x20)
        .ret(0, 0x80);
    let expected = [word(0xB0), word(0xD0), word(0xB0), word(0xA5)].concat();
    assert_all_dispatches(&entry, true, &expected);
}

#[test]
fn caller_memory_calldata_survives_prologue_and_reallocation_grows() {
    // ENTRY writes 3 words (96 bytes) at 0x00..0x60, calls CHILD_CALLDATA_GROW passing 0x00..0x60
    // as CallerMemory calldata, copies 0xA0 bytes of return data into 0x80..0x120, and returns it.
    let w0 = word(0x11);
    let w1 = word(0x22);
    let w2 = word(0x33);
    let mut entry = Vec::new();
    // MSTORE(0x00, w0), MSTORE(0x20, w1), MSTORE(0x40, w2)
    for (off, w) in [(0x00u8, w0), (0x20, w1), (0x40, w2)] {
        entry.push(0x7F);
        entry.extend_from_slice(&w);
        entry.extend_from_slice(&[0x60, off, 0x52]);
    }
    // CALL(gas=0x40000, addr=CHILD_CALLDATA_GROW, val=0, argsOff=0, argsLen=0x60, retOff=0x80, retLen=0xA0)
    entry.extend_from_slice(&[
        0x60, 0xA0, // retLen
        0x60, 0x80, // retOff
        0x60, 0x60, // argsLen
        0x5F, // argsOff
        0x5F, // value
        0x61, 0xE0, 0x00, // addr = CHILD_CALLDATA_GROW
        0x62, 0x04, 0x00, 0x00, // gas
        0xF1, // CALL
        0x50, // POP status
        0x60, 0xA0, 0x60, 0x80, 0xF3, // RETURN(0x80, 0xA0)
    ]);
    let mut sel_word = [0u8; 32];
    sel_word[28..32].copy_from_slice(&w0[..4]);
    let expected = [sel_word, w0, w1, w2, w1].concat();
    assert_all_dispatches(&entry, true, &expected);
}

#[test]
fn tco_slot4_and_warm_env_queries_no_aliasing() {
    // Exercises 4-slot SLOAD/SSTORE cache, SELFBALANCE, warm BALANCE/EXTCODESIZE/EXTCODEHASH
    // on both self (with live last_slot_ptr) and another warm account (SENDER), plus LOG2, EXP,
    // and 64-byte KECCAK256 in one uninterrupted TCO chain (no Stacked/Tree Borrows aliasing!).
    let mut bc = vec![
        // Solidity prologue `60 80 60 40 52`
        0x60, 0x80, 0x60, 0x40, 0x52,
        // Warm 4 slots via SSTORE: slot 0..3 = 10, 20, 30, 40
        0x60, 10, 0x60, 0, 0x55, 0x60, 20, 0x60, 1, 0x55, 0x60, 30, 0x60, 2, 0x55, 0x60, 40, 0x60,
        3, 0x55, // Re-read all 4 slots (hits 4-slot value cache!) + EXP(3, 4) = 81
        0x60, 0, 0x54, 0x60, 1, 0x54, 0x01, 0x60, 2, 0x54, 0x01, 0x60, 3, 0x54, 0x01, 0x60, 4,
        0x60, 3, 0x0A, 0x01, // + 3^4 = +81 => 181
        // Update slot 2 via SSTORE (sets last_slot_ptr to slot 2)
        0x60, 99, 0x60, 2, 0x55,
        // While last_slot_ptr is live: SELFBALANCE, BALANCE(self), EXTCODESIZE(self), EXTCODEHASH(self)
        0x47, 0x50, 0x30, 0x31, 0x50, 0x30, 0x3B, 0x50, 0x30, 0x3F, 0x50,
        // Write again through last_slot_ptr (SSTORE slot 2 = 100) — tests disjoint `info` projection!
        0x60, 100, 0x60, 2, 0x55,
        // Query another warm address (SENDER = ORIGIN, pre-warmed by tx entry)
        0x32, 0x31, 0x50, // BALANCE(origin)
        0x32, 0x3B, 0x50, // EXTCODESIZE(origin)
        0x32, 0x3F, 0x50, // EXTCODEHASH(origin)
        // Re-read slot 0 and slot 2 after cross-account queries, add to accumulator
        0x60, 0, 0x54, 0x01, // + 10 => 191
        0x60, 2, 0x54, 0x01, // + 100 => 291
        // Emit LOG2(0x40, 0x20, topic0=1, topic1=2)
        0x60, 2, 0x60, 1, 0x60, 0x20, 0x60, 0x40, 0xA2,
        // KECCAK256(0x00, 0x40) twice (miss + hit)
        0x60, 0x40, 0x5F, 0x20, 0x50, 0x60, 0x40, 0x5F, 0x20, 0x50,
        // Store accumulator at 0x00 and RETURN(0x00, 0x20)
        0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3,
    ];
    let _ = &mut bc;
    let mut expected = [0u8; 32];
    expected[30..32].copy_from_slice(&291u16.to_be_bytes());
    assert_all_dispatches(&bc, true, &expected);
}

#[test]
fn tco_uninit_stack_pushes_and_tstore_soundness() {
    // Exercises every TCO stack-push path on genuinely never-written `MaybeUninit<U256>` slots
    // (starting from an empty `Stack::default()` and growing monotonically through every push
    // handler before folding all pushed words back out via XOR), plus `TLOAD`/`TSTORE` inline
    // and overflow spill, `LOG0..LOG4`, `EXP`, warm env queries, and warm Solidity prologue.
    let mut bc = Vec::new();
    let mut depth: usize = 0;

    // Cold Solidity prologue `60 80 60 40 52` (grows memory 0 -> 96 bytes, writes 0x80 at 0x40).
    bc.extend_from_slice(&[0x60, 0x80, 0x60, 0x40, 0x52]);

    // PUSH0 superinstructions & standalone PUSH0 into fresh uninitialized slots:
    // 1) PUSH0 + PUSH0 (followed by ADDRESS so fused pair fires)
    bc.extend_from_slice(&[0x5F, 0x5F]);
    depth += 2;
    // 2) ADDRESS
    bc.push(0x30);
    depth += 1;
    // 3) PUSH0 + DUP1
    bc.extend_from_slice(&[0x5F, 0x80]);
    depth += 2;
    // 4) PUSH0 + MLOAD
    bc.extend_from_slice(&[0x5F, 0x51]);
    depth += 1;
    // 5) PUSH0 + CALLDATALOAD
    bc.extend_from_slice(&[0x5F, 0x35]);
    depth += 1;
    // 6) PUSH0 + CALLDATALOAD + PUSH1 0xE0 + SHR
    bc.extend_from_slice(&[0x5F, 0x35, 0x60, 0xE0, 0x1C]);
    depth += 1;
    // 7) Standalone PUSH0 (followed by ORIGIN)
    bc.push(0x5F);
    depth += 1;

    // All zero-arg env/block/frame push opcodes into fresh uninitialized slots:
    for op in [
        0x32, // ORIGIN
        0x33, // CALLER
        0x34, // CALLVALUE
        0x36, // CALLDATASIZE
        0x38, // CODESIZE
        0x3A, // GASPRICE
        0x3D, // RETURNDATASIZE
        0x41, // COINBASE
        0x42, // TIMESTAMP
        0x43, // NUMBER
        0x44, // PREVRANDAO
        0x45, // GASLIMIT
        0x46, // CHAINID
        0x47, // SELFBALANCE
        0x48, // BASEFEE
        0x4A, // BLOBBASEFEE
        0x58, // PC
        0x59, // MSIZE
        0x5A, // GAS
    ] {
        bc.push(op);
        depth += 1;
    }

    // PUSH1 superinstructions & standalone PUSH1 into fresh uninitialized slots:
    // PUSH1 + MLOAD
    bc.extend_from_slice(&[0x60, 0x40, 0x51]);
    depth += 1;
    // PUSH1 + DUP2 (2 uninit slots written!)
    bc.extend_from_slice(&[0x60, 0x11, 0x81]);
    depth += 2;
    // PUSH1 + PUSH1 (followed by PC so fused pair fires; 2 uninit slots written!)
    bc.extend_from_slice(&[0x60, 0x22, 0x60, 0x33, 0x58]);
    depth += 3;
    // Standalone PUSH1 (followed by PC)
    bc.extend_from_slice(&[0x60, 0x44, 0x58]);
    depth += 2;
    // Standalone PUSH2 (followed by PC)
    bc.extend_from_slice(&[0x61, 0x12, 0x34, 0x58]);
    depth += 2;

    // PUSH3..PUSH32 covering every limb tier (<=8, <=16, ==20, <=24, <32, ==32):
    for n in [3usize, 8, 9, 16, 17, 20, 24, 25, 31, 32] {
        bc.push(0x5F + n as u8);
        for b in 0..n {
            bc.push((0xA0 + b) as u8);
        }
        depth += 1;
    }

    // DUP1, DUP2+SWAP1, DUP2, DUP3, DUP16, SWAP1+PUSH1 into fresh uninitialized slots:
    bc.push(0x80); // DUP1 (followed by DUP2+SWAP1)
    depth += 1;
    bc.extend_from_slice(&[0x81, 0x90]); // DUP2 + SWAP1
    depth += 1;
    bc.extend_from_slice(&[0x81, 0x58]); // DUP2 (followed by PC)
    depth += 2;
    bc.push(0x82); // DUP3
    depth += 1;
    bc.push(0x8F); // DUP16
    depth += 1;
    bc.extend_from_slice(&[0x90, 0x60, 0x55]); // SWAP1 + PUSH1
    depth += 1;

    // Fold every single pushed word into one accumulator via XOR so Miri validates every read
    // of every formerly-uninitialized slot (except `GAS` which varies across dispatchers? No:
    // gas is identical across TCO, Fast, and Traced!).
    bc.extend(std::iter::repeat_n(0x18, depth - 1)); // XOR

    // Exercise PUSH0 + MSTORE, warm prologue, EXP, LOG0..LOG4, warm account queries,
    // and TLOAD/TSTORE (empty, inline hit/miss/update, overflow spill past 8 keys):
    bc.extend_from_slice(&[0x80, 0x5F, 0x52]); // DUP1; PUSH0; MSTORE(0, acc)
    bc.extend_from_slice(&[0x60, 0x80, 0x60, 0x40, 0x52]); // warm Solidity prologue
    bc.extend_from_slice(&[0x60, 0x05, 0x60, 0x03, 0x0A, 0x18]); // XOR 3^5
    // LOG0..LOG4 (32 bytes at 0x00)
    bc.extend_from_slice(&[0x60, 0x20, 0x5F, 0xA0]); // LOG0
    bc.extend_from_slice(&[0x60, 0x01, 0x60, 0x20, 0x5F, 0xA1]); // LOG1
    bc.extend_from_slice(&[0x60, 0x02, 0x60, 0x01, 0x60, 0x20, 0x5F, 0xA2]); // LOG2
    bc.extend_from_slice(&[0x60, 0x03, 0x60, 0x02, 0x60, 0x01, 0x60, 0x20, 0x5F, 0xA3]); // LOG3
    bc.extend_from_slice(&[
        0x60, 0x04, 0x60, 0x03, 0x60, 0x02, 0x60, 0x01, 0x60, 0x20, 0x5F, 0xA4,
    ]); // LOG4
    // Warm BALANCE / EXTCODESIZE / EXTCODEHASH on self & origin
    bc.extend_from_slice(&[
        0x30, 0x31, 0x18, 0x30, 0x3B, 0x18, 0x30, 0x3F, 0x18, 0x32, 0x31, 0x18, 0x32, 0x3B, 0x18,
        0x32, 0x3F, 0x18,
    ]);
    // TLOAD empty -> TSTORE 0..9 (spills past 8-slot inline cap) -> TLOAD inline & overflow
    bc.extend_from_slice(&[0x60, 0x01, 0x5C, 0x18]); // TLOAD(1) while empty
    for k in 1u8..=10 {
        bc.extend_from_slice(&[0x60, k * 7, 0x60, k, 0x5D]); // TSTORE(k, k*7)
        if k == 3 {
            // Inline hit + inline miss + inline update before spilling
            bc.extend_from_slice(&[0x60, 0x02, 0x5C, 0x18]); // TLOAD(2) inline hit
            bc.extend_from_slice(&[0x60, 0x77, 0x5C, 0x18]); // TLOAD(0x77) inline miss
            bc.extend_from_slice(&[0x60, 0x99, 0x60, 0x02, 0x5D]); // TSTORE(2, 0x99) update
        }
    }
    // Overflow hit + overflow miss
    bc.extend_from_slice(&[0x60, 0x02, 0x5C, 0x18]); // TLOAD(2) == 0x99
    bc.extend_from_slice(&[0x60, 0x0A, 0x5C, 0x18]); // TLOAD(10) == 70
    bc.extend_from_slice(&[0x60, 0x77, 0x5C, 0x18]); // TLOAD(0x77) == 0

    // Store final accumulator at 0x00 and RETURN(0x00, 0x20)
    bc.extend_from_slice(&[0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3]);

    // Reference output from traced dispatcher must match both TCO and Fast byte-for-byte.
    let (ok_traced, out_traced) = run(&bc, Dispatch::Traced);
    assert!(ok_traced && out_traced.len() == 32);
    assert_all_dispatches(&bc, true, &out_traced);
}
