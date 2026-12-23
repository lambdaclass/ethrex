//! Wave 1.5 hot-path Miri UB audit & consensus torture suite (`#7919`–`#7926`).
//!
//! Covers every hot-path optimization landed in `#7919`, `#7920`, `#7921`, `#7925`, and `#7926`
//! under Miri (both Stacked Borrows and Tree Borrows, strict provenance) while asserting exact
//! consensus parity (`TxResult`, `gas_used`, `gas_refunded`, `output`, `logs`) across the TCO,
//! `run_dispatch_fast`, and traced reference dispatch loops:
//!
//! 1. Uninitialized `MaybeUninit<U256>` `Stack` (`#7920`): exact boundaries (`0`, `1`, `16`,
//!    `1023`, `1024`, overflow, underflow), `Stack::clear`, and `VmScratch` pool reuse across
//!    transactions and nested `CALL`/`REVERT` frames.
//! 2. Compact `CallFrame` / `ReturnData` & cached `calldata_ptr` (`#7920`, `#7921`):
//!    `CALLDATALOAD`, `CALLDATACOPY`, `RETURNDATACOPY`, `CODECOPY`, `MCOPY` across empty calldata,
//!    partial tails, unaligned offsets, `offset + len` overflow (`usize::MAX` / `U256::MAX`), and
//!    nested `CALL` / `DELEGATECALL` / `STATICCALL` / `CREATE` / `CREATE2` frame push/pop/revert.
//! 3. 8-slot inline `TransientStorage` (`#7920`): `0..=8` inline, `9..=32` heap spill, overwrite,
//!    zero-clear, nested `CALL` + `REVERT` rollback across the 8↔9 spill boundary (including
//!    `TRANSIENT_SPILLED_EMPTY`), `STATICCALL` rejection, and cross-tx clearing.
//! 4. 4-slot `SLOAD` cache (`#7921`): eviction (`5+` slots), `SSTORE` invalidation/update,
//!    `REVERT` rollback, `SELFDESTRUCT` + recreate (`EIP-6780` same-tx vs pre-existing &
//!    pre-Cancun `Shanghai` rollback), EIP-2929 warm/cold + EIP-2930 access-list gas parity, and
//!    disjoint `db_ptr` projections with `tx_reads`/`tx_touched`/`accessed_accounts`/`bal_recorder`.
//! 5. Lazy `CREATE` / `CREATE2` JUMPDEST bitmap (`#7926`) & zero-loop `PUSH3..31` / `DUP`
//!    (`#7919`): `0x5b` inside `PUSH1..32` immediates vs real `JUMPDEST`s, same-tx call into
//!    freshly deployed code, `JUMPDEST` at exact end-of-code & 8/32-byte boundaries, truncated
//!    trailing `PUSH3..32` at EOF, and all `PUSH3..31` + `DUP1..16` / `sp_in_range` edges.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::too_many_arguments
)]

use super::*;
use crate::{
    Environment,
    call_frame::Stack,
    constants::STACK_LIMIT,
    db::{
        Database,
        gen_db::{GeneralizedDatabase, TxReads, TxTouched},
    },
    environment::TransientStorage,
    errors::{DatabaseError, ExceptionalHalt, TxResult},
    vm::{Substate, VM, VMType, VmScratch},
};
use ethrex_common::{
    Address, H256, U256,
    seeded_hash::SeededHashSet,
    types::{
        AccessList, AccountState, ChainConfig, Code, CodeMetadata, EIP1559Transaction, Fork, Log,
        Transaction, TxKind, block_access_list::BlockAccessListRecorder,
    },
};
use std::{
    collections::{BTreeMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    sync::Arc,
};

const SENDER: u64 = 0x1001;
const ENTRY: u64 = 0xA000;
const CHILD_A: u64 = 0xB001;
const CHILD_B: u64 = 0xB002;
const CHILD_C: u64 = 0xB003;
const CHILD_D: u64 = 0xB004;
const PREEXIST_SD: u64 = 0xC001;
const BENEFICIARY: u64 = 0xD001;

#[derive(Clone)]
struct TortureDb {
    contracts: Vec<(Address, Code)>,
    balances: BTreeMap<Address, U256>,
    storage: BTreeMap<(Address, H256), U256>,
}

impl TortureDb {
    fn new(contracts: Vec<(Address, Vec<u8>)>) -> Self {
        let code = |bc: Vec<u8>| {
            let hash = H256(ethrex_crypto::keccak::keccak_hash(&bc));
            Code::from_bytecode_unchecked(Bytes::from(bc), hash)
        };
        let mut balances = BTreeMap::new();
        balances.insert(Address::from_low_u64_be(SENDER), U256::from(10u64.pow(18)));
        Self {
            contracts: contracts.into_iter().map(|(a, bc)| (a, code(bc))).collect(),
            balances,
            storage: BTreeMap::new(),
        }
    }
}

impl Database for TortureDb {
    fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
        let balance = self.balances.get(&addr).copied().unwrap_or_default();
        if let Some((_, code)) = self.contracts.iter().find(|(a, _)| *a == addr) {
            return Ok(AccountState {
                nonce: 1,
                balance,
                code_hash: code.hash,
                ..Default::default()
            });
        }
        Ok(AccountState {
            balance,
            ..Default::default()
        })
    }

    fn get_storage_value(&self, addr: Address, key: H256) -> Result<U256, DatabaseError> {
        Ok(self.storage.get(&(addr, key)).copied().unwrap_or_default())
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dispatch {
    Default,
    #[cfg(not(feature = "perf_opcode_timings"))]
    Fast,
    #[cfg(not(feature = "perf_opcode_timings"))]
    TracedPreFinalize,
    Traced,
}

#[derive(Debug, PartialEq, Eq)]
struct RunOutcome {
    result: TxResult,
    gas_used: u64,
    gas_refunded: u64,
    output: Vec<u8>,
    logs: Vec<Log>,
}

fn make_tx(
    to: Address,
    calldata: &[u8],
    gas_limit: u64,
    nonce: u64,
    access_list: AccessList,
) -> Transaction {
    Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id: 1,
        nonce,
        max_fee_per_gas: U256::from(1u64),
        gas_limit,
        to: TxKind::Call(to),
        data: Bytes::copy_from_slice(calldata),
        access_list,
        ..Default::default()
    })
}

fn make_env(fork: Fork, gas_limit: u64, nonce: u64) -> Environment {
    let mut env = Environment {
        origin: Address::from_low_u64_be(SENDER),
        gas_limit,
        block_gas_limit: 30_000_000,
        chain_id: U256::from(1),
        base_blob_fee_per_gas: Some(U256::from(3u64)),
        tx_nonce: nonce,
        ..Default::default()
    };
    env.config.fork = fork;
    env
}

fn run_single(
    store: &TortureDb,
    fork: Fork,
    to: Address,
    calldata: &[u8],
    gas_limit: u64,
    access_list: AccessList,
    enable_observers: bool,
    dispatch: Dispatch,
) -> (RunOutcome, GeneralizedDatabase) {
    let mut db = GeneralizedDatabase::new(Arc::new(store.clone()));
    if enable_observers {
        db.tx_reads = Some(TxReads::default());
        db.tx_touched = Some(TxTouched::default());
        db.accessed_accounts = Some(SeededHashSet::default());
        db.bal_recorder = Some(BlockAccessListRecorder::new());
    }
    let tx = make_tx(to, calldata, gas_limit, 0, access_list);
    let env = make_env(fork, gas_limit, 0);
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
    #[cfg(feature = "debug")]
    {
        vm.debug_mode.enabled = false;
    }

    let outcome = match dispatch {
        Dispatch::Default => {
            #[cfg(all(
                feature = "nightly-tco",
                not(feature = "perf_opcode_timings"),
                not(target_os = "zkvm"),
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            let _ = crate::tco_dispatch::test_probe::take();
            let report = vm.execute().unwrap();
            #[cfg(all(
                feature = "nightly-tco",
                not(feature = "perf_opcode_timings"),
                not(target_os = "zkvm"),
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            if fork >= Fork::Shanghai {
                let probe = crate::tco_dispatch::test_probe::take();
                assert!(
                    probe.runs >= 1 && probe.chains >= 1,
                    "VM::execute did not take the TCO loop (probe={probe:?})"
                );
            }
            RunOutcome {
                result: report.result,
                gas_used: report.gas_used,
                gas_refunded: report.gas_refunded,
                output: report.output.to_vec(),
                logs: report.logs,
            }
        }
        Dispatch::Traced => {
            vm.opcode_tracer.active = true;
            vm.opcode_tracer.cfg.disable_storage = true;
            let report = vm.execute().unwrap();
            RunOutcome {
                result: report.result,
                gas_used: report.gas_used,
                gas_refunded: report.gas_refunded,
                output: report.output.to_vec(),
                logs: report.logs,
            }
        }
        #[cfg(not(feature = "perf_opcode_timings"))]
        Dispatch::Fast => {
            vm.prepare_execution().unwrap();
            let ctx = vm.run_dispatch_fast().unwrap();
            RunOutcome {
                result: ctx.result,
                gas_used: ctx.gas_used,
                gas_refunded: vm.substate.refunded_gas,
                output: ctx.output.to_vec(),
                logs: vm.substate.extract_logs(),
            }
        }
        #[cfg(not(feature = "perf_opcode_timings"))]
        Dispatch::TracedPreFinalize => {
            vm.opcode_tracer.active = true;
            vm.opcode_tracer.cfg.disable_storage = true;
            vm.prepare_execution().unwrap();
            let ctx = vm.run_execution().unwrap();
            RunOutcome {
                result: ctx.result,
                gas_used: ctx.gas_used,
                gas_refunded: vm.substate.refunded_gas,
                output: ctx.output.to_vec(),
                logs: vm.substate.extract_logs(),
            }
        }
    };
    (outcome, db)
}

fn assert_all_dispatches_eq(
    label: &str,
    store: &TortureDb,
    fork: Fork,
    to: Address,
    calldata: &[u8],
    gas_limit: u64,
    access_list: AccessList,
    enable_observers: bool,
) -> (RunOutcome, GeneralizedDatabase) {
    let (traced, traced_db) = run_single(
        store,
        fork,
        to,
        calldata,
        gas_limit,
        access_list.clone(),
        enable_observers,
        Dispatch::Traced,
    );
    let (default, default_db) = run_single(
        store,
        fork,
        to,
        calldata,
        gas_limit,
        access_list.clone(),
        enable_observers,
        Dispatch::Default,
    );
    assert_eq!(default, traced, "{label}: TCO/Default != Traced");
    if enable_observers {
        assert_eq!(
            default_db.tx_reads.as_ref().map(|r| r.slots.len()),
            traced_db.tx_reads.as_ref().map(|r| r.slots.len()),
            "{label}: tx_reads slot count mismatch"
        );
        assert_eq!(
            default_db.accessed_accounts.as_ref().map(|a| a.len()),
            traced_db.accessed_accounts.as_ref().map(|a| a.len()),
            "{label}: accessed_accounts mismatch"
        );
    }
    #[cfg(not(feature = "perf_opcode_timings"))]
    {
        let (fast, _) = run_single(
            store,
            fork,
            to,
            calldata,
            gas_limit,
            access_list.clone(),
            enable_observers,
            Dispatch::Fast,
        );
        let (traced_pre, _) = run_single(
            store,
            fork,
            to,
            calldata,
            gas_limit,
            access_list,
            enable_observers,
            Dispatch::TracedPreFinalize,
        );
        assert_eq!(
            fast, traced_pre,
            "{label}: Fast != TracedPreFinalize (result, gas_used, gas_refunded, output, logs)"
        );
    }
    (default, default_db)
}

fn push_bytes(bc: &mut Vec<u8>, bytes: &[u8]) {
    assert!(!bytes.is_empty() && bytes.len() <= 32);
    bc.push(0x5F + bytes.len() as u8);
    bc.extend_from_slice(bytes);
}

fn push_u64(bc: &mut Vec<u8>, v: u64) {
    if v == 0 {
        bc.push(0x5F); // PUSH0
    } else if v <= 0xFF {
        bc.extend_from_slice(&[0x60, v as u8]);
    } else if v <= 0xFFFF {
        bc.extend_from_slice(&[0x61, (v >> 8) as u8, v as u8]);
    } else {
        let be = v.to_be_bytes();
        let first = be.iter().position(|&b| b != 0).unwrap_or(7);
        push_bytes(bc, &be[first..]);
    }
}

/// Builds minimal initcode that returns `runtime` verbatim via CODECOPY + RETURN.
fn make_deploy_initcode(runtime: &[u8]) -> Vec<u8> {
    // Prefix: PUSH2 len; DUP1; PUSH1 <offset>; PUSH0; CODECOPY; PUSH0; RETURN
    let mut init = Vec::with_capacity(11 + runtime.len());
    let len = runtime.len();
    assert!(len <= 0xFFFF);
    let prefix_len: u8 = 10;
    init.extend_from_slice(&[
        0x61,
        (len >> 8) as u8,
        (len & 0xFF) as u8, // PUSH2 len
        0x80,               // DUP1
        0x60,
        prefix_len, // PUSH1 code_offset (= 10)
        0x5F,       // PUSH0 (mem dst = 0)
        0x39,       // CODECOPY
        0x5F,       // PUSH0
        0xF3,       // RETURN
    ]);
    assert_eq!(init.len(), usize::from(prefix_len));
    init.extend_from_slice(runtime);
    init
}

// ============================================================================
// 1. Uninitialized `Stack` (`#7920`) — exact boundaries & pool reuse
// ============================================================================

#[test]
fn uninit_stack_exact_boundaries_and_overflow_underflow() {
    let mut stack = Stack::default();
    assert_eq!(stack.values.as_ptr().addr() & 31, 0);
    assert_eq!(stack.offset(), STACK_LIMIT);
    assert_eq!(stack.len(), 0);
    assert!(stack.is_empty());

    // Depth 0: every read/pop/dup/swap/exchange must underflow without reading uninit slots.
    assert_eq!(stack.pop1(), Err(ExceptionalHalt::StackUnderflow));
    assert_eq!(stack.pop::<1>(), Err(ExceptionalHalt::StackUnderflow));
    assert_eq!(stack.peek::<1>(), Err(ExceptionalHalt::StackUnderflow));
    assert_eq!(stack.top_mut(), Err(ExceptionalHalt::StackUnderflow));
    assert_eq!(
        stack.pop1_and_top_mut(),
        Err(ExceptionalHalt::StackUnderflow)
    );
    assert_eq!(stack.dup::<0>(), Err(ExceptionalHalt::StackUnderflow));
    assert_eq!(stack.dup_dyn(0), Err(ExceptionalHalt::StackUnderflow));
    assert_eq!(stack.swap::<1>(), Err(ExceptionalHalt::StackUnderflow));
    assert_eq!(stack.swap_dyn(1), Err(ExceptionalHalt::StackUnderflow));
    assert_eq!(stack.exchange(0, 0), Err(ExceptionalHalt::StackUnderflow));

    // Depth 1 boundary.
    stack.push_u64(0x1111).unwrap();
    assert_eq!(stack.len(), 1);
    assert_eq!(stack.dup::<1>(), Err(ExceptionalHalt::StackUnderflow));
    assert_eq!(stack.swap::<1>(), Err(ExceptionalHalt::StackUnderflow));
    assert_eq!(stack.pop::<2>(), Err(ExceptionalHalt::StackUnderflow));
    assert_eq!(
        stack.pop1_and_top_mut(),
        Err(ExceptionalHalt::StackUnderflow)
    );
    stack.dup::<0>().unwrap(); // depth 2: [0x1111, 0x1111]
    assert_eq!(stack.len(), 2);
    assert_eq!(stack.pop1().unwrap(), U256::from(0x1111u64));

    // Fill to exact depth 16: test DUP16 (dup::<15>), SWAP15 (swap::<15>), SWAP16 underflow.
    for i in 1u64..16 {
        if i % 3 == 0 {
            stack.push_zero().unwrap();
        } else if i % 3 == 1 {
            stack.push(U256([i, i << 8, i << 16, i << 24])).unwrap();
        } else {
            stack.push_u64(i * 100).unwrap();
        }
    }
    assert_eq!(stack.len(), 16);
    assert_eq!(stack.swap::<16>(), Err(ExceptionalHalt::StackUnderflow));
    assert_eq!(stack.dup::<16>(), Err(ExceptionalHalt::StackUnderflow));
    stack.swap::<15>().unwrap(); // swaps top (0) with bottom (15)
    stack.exchange(0, 15).unwrap(); // swaps back
    stack.dup::<15>().unwrap(); // depth 17: duplicates bottom item (0x1111)
    assert_eq!(stack.len(), 17);
    assert_eq!(stack.peek::<1>().unwrap()[0], U256::from(0x1111u64));
    stack.swap::<16>().unwrap(); // now depth 17 so SWAP16 succeeds!

    // Fill monotonically to exact depth 1023 (`offset == 1`).
    while stack.len() < STACK_LIMIT - 1 {
        let v = stack.len() as u64;
        stack.push_u64(v).unwrap();
    }
    assert_eq!(stack.len(), 1023);
    assert_eq!(stack.offset(), 1);
    let top_1023 = stack.peek::<1>().unwrap()[0];

    // Push 1024th item via `dup::<0>` -> exact depth 1024 (`offset == 0`).
    stack.dup::<0>().unwrap();
    assert_eq!(stack.len(), STACK_LIMIT);
    assert_eq!(stack.offset(), 0);
    assert_eq!(stack.peek::<1>().unwrap()[0], top_1023);

    // Overflow at 1024: every push/dup must fail WITHOUT modifying stack contents or offset.
    assert_eq!(
        stack.push(U256::from(99u64)),
        Err(ExceptionalHalt::StackOverflow)
    );
    assert_eq!(stack.push_u64(99), Err(ExceptionalHalt::StackOverflow));
    assert_eq!(stack.push_zero(), Err(ExceptionalHalt::StackOverflow));
    assert_eq!(stack.dup::<0>(), Err(ExceptionalHalt::StackOverflow));
    assert_eq!(stack.dup::<15>(), Err(ExceptionalHalt::StackOverflow));
    assert_eq!(stack.dup_dyn(0), Err(ExceptionalHalt::StackOverflow));
    assert_eq!(stack.len(), STACK_LIMIT);
    assert_eq!(stack.offset(), 0);

    // Operations at exact depth 1024 (full backing initialized).
    stack.swap::<16>().unwrap();
    stack.swap_dyn(STACK_LIMIT - 1).unwrap();
    stack.exchange(0, STACK_LIMIT - 1).unwrap();
    let cloned = stack.clone();
    assert_eq!(stack, cloned);
    let mut h1 = DefaultHasher::new();
    let mut h2 = DefaultHasher::new();
    stack.hash(&mut h1);
    cloned.hash(&mut h2);
    assert_eq!(h1.finish(), h2.finish());

    let (&a, b) = stack.pop1_and_top_mut().unwrap();
    *b = a ^ *b;
    assert_eq!(stack.len(), STACK_LIMIT - 1);
    let popped4 = *stack.pop::<4>().unwrap();
    assert_eq!(
        popped4[0],
        *cloned.as_slice().first().unwrap() ^ cloned.as_slice()[1]
    );

    // `clear()` + reuse: stale initialized values below new offset must never leak into traits.
    stack.clear();
    assert_eq!(stack.len(), 0);
    assert_eq!(stack.offset(), STACK_LIMIT);
    assert_eq!(stack, Stack::default());
    stack.push_u64(0xCAFE).unwrap();
    assert_eq!(stack.as_slice(), &[U256::from(0xCAFEu64)]);
    let mut fresh = Stack::default();
    fresh.push_u64(0xCAFE).unwrap();
    assert_eq!(stack, fresh);
    let mut h3 = DefaultHasher::new();
    let mut h4 = DefaultHasher::new();
    stack.hash(&mut h3);
    fresh.hash(&mut h4);
    assert_eq!(h3.finish(), h4.finish());
}

#[test]
fn uninit_stack_evm_1024_boundary_overflow_and_pool_reuse_across_txs() {
    // CHILD_A: pushes exact 1024 items straight-line (hitting every slot 1023..0 with 10x fewer
    // interpreted ops under Miri than a loop), executes SWAP16 at exact depth 1024, POPs to 1023,
    // DUP1s back to 1024, then PUSH0s a 1025th item -> StackOverflow (status 0).
    let mut child_overflow = Vec::with_capacity(STACK_LIMIT + 8);
    child_overflow.extend(std::iter::repeat_n(0x5Fu8, STACK_LIMIT)); // depth 0 -> 1024!
    child_overflow.extend_from_slice(&[
        0x9F, // SWAP16 at exact depth 1024!
        0x50, // POP -> depth 1023
        0x80, // DUP1 -> depth 1024!
        0x5F, // PUSH0 -> StackOverflow (1025)!
        0x00, // STOP
    ]);

    // CHILD_B: pushes 64 values onto a pooled stack, XORs half, then REVERTs with top word.
    let mut child_revert = Vec::new();
    for i in 1u8..=64 {
        child_revert.extend_from_slice(&[0x60, i]);
    }
    child_revert.extend(std::iter::repeat_n(0x18, 32)); // 32 XORs -> depth 32 left on stack when reverting
    child_revert.extend_from_slice(&[0x5F, 0x52, 0x60, 0x20, 0x5F, 0xFD]); // MSTORE(0, top); REVERT(0, 32)

    // CHILD_C: immediate StackUnderflow (`POP` on empty pooled stack!).
    let child_underflow = vec![0x50];

    // ENTRY: calls CHILD_A (overflow -> 0), CHILD_B (revert -> 0), CHILD_C (underflow -> 0),
    // packs statuses + CHILD_B revert word into 64 bytes and returns.
    let mut entry = Vec::new();
    for (idx, target) in [(0u64, CHILD_A), (1, CHILD_B), (2, CHILD_C)] {
        push_u64(&mut entry, 0); // retLen
        push_u64(&mut entry, 0); // retOff
        push_u64(&mut entry, 0); // argsLen
        push_u64(&mut entry, 0); // argsOff
        push_u64(&mut entry, 0); // value
        push_u64(&mut entry, target);
        push_u64(&mut entry, 200_000); // gas
        entry.push(0xF1); // CALL
        push_u64(&mut entry, idx * 32);
        entry.push(0x52); // MSTORE
        if target == CHILD_B {
            // Capture revert word at 0x60
            entry.extend_from_slice(&[0x60, 0x20, 0x5F, 0x60, 0x60, 0x3E]);
        }
    }
    entry.extend_from_slice(&[0x60, 0x80, 0x5F, 0xF3]); // RETURN(0, 128)

    let store = TortureDb::new(vec![
        (Address::from_low_u64_be(ENTRY), entry),
        (Address::from_low_u64_be(CHILD_A), child_overflow),
        (Address::from_low_u64_be(CHILD_B), child_revert),
        (Address::from_low_u64_be(CHILD_C), child_underflow),
    ]);

    // 1. Consensus parity across TCO, Fast, and Traced on a fresh VM.
    let (expected, _) = assert_all_dispatches_eq(
        "uninit_stack_1024_boundary",
        &store,
        Fork::Prague,
        Address::from_low_u64_be(ENTRY),
        &[],
        1_000_000,
        Vec::new(),
        false,
    );
    assert_eq!(expected.result, TxResult::Success);
    assert_eq!(expected.output.len(), 128);
    // All 3 child calls halted (overflow, revert, underflow) -> status words 0..96 are all 0.
    assert_eq!(&expected.output[..96], &[0u8; 96]);
    // Word 3 (bytes 96..128) is XOR(32..=64) = 0x20 ^ ... ^ 0x40.
    let expected_xor: u8 = (32u8..=64).fold(0u8, |acc, x| acc ^ x);
    assert_eq!(expected.output[127], expected_xor);

    // 2. Pooled `VmScratch` reuse across 3 sequential transactions (reusing dirty stacks &
    //    substate & memory & call_frames from previous txs!).
    let mut db = GeneralizedDatabase::new(Arc::new(store));
    let mut scratch = VmScratch::new();
    for nonce in 0u64..3 {
        let tx = make_tx(
            Address::from_low_u64_be(ENTRY),
            &[],
            1_000_000,
            nonce,
            Vec::new(),
        );
        let env = make_env(Fork::Prague, 1_000_000, nonce);
        let mut vm = VM::new_pooled_with_substate(
            env,
            &mut db,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
            &mut scratch.stack_pool,
            &mut scratch.memory_pool,
            &mut scratch.initcode_pool,
            Some(&mut scratch.substate_pool),
        )
        .unwrap();
        #[cfg(feature = "debug")]
        {
            vm.debug_mode.enabled = false;
        }
        let report = vm.execute().unwrap();
        vm.reclaim_into_with_substate(
            &mut scratch.stack_pool,
            &mut scratch.memory_pool,
            &mut scratch.initcode_pool,
            Some(&mut scratch.substate_pool),
        );
        assert_eq!(report.result, expected.result, "pooled tx {nonce} result");
        assert_eq!(
            report.output.as_ref(),
            expected.output.as_slice(),
            "pooled tx {nonce} output"
        );
        assert!(
            !scratch.stack_pool.is_empty(),
            "stack pool must retain reclaimed stacks across txs"
        );
    }
}

// ============================================================================
// 2. Compact `CallFrame` / `ReturnData` & `cached calldata_ptr` (`#7920`, `#7921`)
// ============================================================================

#[test]
fn compact_return_data_and_calldata_ptr_provenance_torture() {
    // --- A. Direct `ReturnData` variant transitions (Empty / Inline 1..=64 / Heap 65+) ---
    let mut rd = ReturnData::default();
    assert!(rd.is_empty());
    assert_eq!(rd.len(), 0);
    assert!(rd.as_slice().is_empty());
    assert!(rd.as_bytes_ref().is_none());
    assert_eq!(rd.clone().into_bytes(), Bytes::new());

    // ZERO_WORD and ONE_WORD static fast paths inside `into_bytes`.
    let zero_rd = ReturnData::from_slice(&[0u8; 32]);
    assert_eq!(zero_rd.len(), 32);
    assert_eq!(zero_rd.into_bytes().as_ref(), &[0u8; 32]);
    let mut one_word = [0u8; 32];
    one_word[31] = 1;
    let one_rd = ReturnData::from_slice(&one_word);
    assert_eq!(one_rd.into_bytes().as_ref(), &one_word);

    for sz in [0usize, 1, 31, 32, 33, 63, 64, 65, 128] {
        let data: Vec<u8> = (0..sz).map(|i| (i.wrapping_mul(37) ^ 0xA5) as u8).collect();
        let mut r = ReturnData::from_slice(&data);
        assert_eq!(r.len(), sz);
        assert_eq!(r.as_slice(), data.as_slice());
        assert_eq!(r.as_bytes_ref().is_some(), sz > 64);
        assert_eq!(r.clone().into_bytes().as_ref(), data.as_slice());
        r.clear();
        assert!(r.is_empty());
        assert!(r.as_slice().is_empty());
    }
    rd = ReturnData::from_bytes(Bytes::from_static(b"heap-backed"));
    assert!(rd.as_bytes_ref().is_some());
    assert_eq!(rd.as_slice(), b"heap-backed");
    rd.clear();
    assert!(rd.is_empty());

    // --- B. Empty calldata & partial/unaligned offsets across TCO, Fast, Traced ---
    // Tests: PUSH0+CALLDATALOAD, PUSH0+CALLDATALOAD+PUSH1 0xE0+SHR, CALLDATALOAD(offset),
    // CALLDATALOAD(offset)+PUSH1 0xE0+SHR, CALLDATALOAD(U256::MAX), CALLDATACOPY zero-fill,
    // CODECOPY past-EOF zero-fill, MCOPY overlapping & zero-len with U256::MAX offset.
    let mut cd_probe = Vec::new();
    // Pre-dirty memory 0x00..0x80 with 0xFF so zero-fill bugs cannot hide behind fresh zeros!
    push_bytes(&mut cd_probe, &[0xFF; 32]);
    cd_probe.extend_from_slice(&[0x5F, 0x52]); // MSTORE(0x00, 0xFF..FF)
    push_bytes(&mut cd_probe, &[0xFF; 32]);
    cd_probe.extend_from_slice(&[0x60, 0x20, 0x52]); // MSTORE(0x20, 0xFF..FF)
    push_bytes(&mut cd_probe, &[0xFF; 32]);
    cd_probe.extend_from_slice(&[0x60, 0x40, 0x52]); // MSTORE(0x40, 0xFF..FF)
    push_bytes(&mut cd_probe, &[0xFF; 32]);
    cd_probe.extend_from_slice(&[0x60, 0x60, 0x52]); // MSTORE(0x60, 0xFF..FF)

    // Zero-len CALLDATACOPY / CODECOPY / MCOPY with huge U256::MAX offsets (must be no-ops!).
    cd_probe.push(0x5F); // len = 0
    push_bytes(&mut cd_probe, &[0xFF; 32]); // src = U256::MAX
    push_bytes(&mut cd_probe, &[0xFF; 32]); // dst = U256::MAX
    cd_probe.push(0x37); // CALLDATACOPY(U256::MAX, U256::MAX, 0)
    cd_probe.push(0x5F);
    push_bytes(&mut cd_probe, &[0xFF; 32]);
    push_bytes(&mut cd_probe, &[0xFF; 32]);
    cd_probe.push(0x39); // CODECOPY(U256::MAX, U256::MAX, 0)
    cd_probe.push(0x5F);
    push_bytes(&mut cd_probe, &[0xFF; 32]);
    push_bytes(&mut cd_probe, &[0xFF; 32]);
    cd_probe.push(0x5E); // MCOPY(U256::MAX, U256::MAX, 0)

    // In-bounds CALLDATACOPY(dst=0x00, src=1, len=32) + CALLDATACOPY(dst=0x20, src=usize::MAX, len=32)
    cd_probe.extend_from_slice(&[0x60, 0x20, 0x60, 0x01, 0x5F, 0x37]);
    cd_probe.extend_from_slice(&[0x60, 0x20]);
    push_u64(&mut cd_probe, usize::MAX as u64);
    cd_probe.extend_from_slice(&[0x60, 0x20, 0x37]);

    // Fold PUSH0+CALLDATALOAD, PUSH0+CALLDATALOAD+PUSH1 0xE0+SHR, CALLDATALOAD(1/3/7/31/33/U256::MAX),
    // and CALLDATALOAD(1)+PUSH1 0xE0+SHR into an XOR accumulator at 0x40.
    cd_probe.extend_from_slice(&[0x5F, 0x35]); // PUSH0 + CALLDATALOAD
    cd_probe.extend_from_slice(&[0x5F, 0x35, 0x60, 0xE0, 0x1C, 0x18]); // + selector + XOR
    for off in [1u64, 3, 7, 31, 33] {
        push_u64(&mut cd_probe, off);
        cd_probe.extend_from_slice(&[0x35, 0x18]); // CALLDATALOAD(off); XOR
    }
    cd_probe.extend_from_slice(&[0x60, 0x01, 0x35, 0x60, 0xE0, 0x1C, 0x18]); // unaligned selector
    push_bytes(&mut cd_probe, &[0xFF; 32]);
    cd_probe.extend_from_slice(&[0x35, 0x18]); // CALLDATALOAD(U256::MAX); XOR
    cd_probe.extend_from_slice(&[0x60, 0x40, 0x52]); // MSTORE(0x40, acc)

    // CODECOPY crossing actual EOF (`CODESIZE - 4`, len = 32 -> 4 real tail bytes + 28 zero bytes)
    // into 0x60..0x80, then overlapping MCOPY strictly inside 0x00..0x20 so word 1 (0x20..0x40)
    // stays untouched from the usize::MAX zero-fill.
    cd_probe.extend_from_slice(&[0x60, 0x20, 0x60, 0x04, 0x38, 0x03, 0x60, 0x60, 0x39]);
    cd_probe.extend_from_slice(&[0x60, 0x10, 0x60, 0x04, 0x60, 0x00, 0x5E]); // backward overlap (0x00..0x10)
    cd_probe.extend_from_slice(&[0x60, 0x10, 0x60, 0x00, 0x60, 0x08, 0x5E]); // forward overlap (0x08..0x18)
    cd_probe.extend_from_slice(&[0x60, 0x80, 0x5F, 0xF3]); // RETURN(0, 128)
    let tail4 = [
        cd_probe[cd_probe.len() - 4],
        cd_probe[cd_probe.len() - 3],
        cd_probe[cd_probe.len() - 2],
        cd_probe[cd_probe.len() - 1],
    ];

    let store_probe = TortureDb::new(vec![(Address::from_low_u64_be(ENTRY), cd_probe)]);
    for cd_len in [0usize, 1, 3, 4, 5, 31, 32, 33, 67] {
        let cd: Vec<u8> = (0..cd_len)
            .map(|i| (i as u8).wrapping_mul(13) ^ 0x5A)
            .collect();
        let (out, _) = assert_all_dispatches_eq(
            &format!("calldata_probe_len_{cd_len}"),
            &store_probe,
            Fork::Prague,
            Address::from_low_u64_be(ENTRY),
            &cd,
            500_000,
            Vec::new(),
            false,
        );
        assert_eq!(out.result, TxResult::Success);
        assert_eq!(out.output.len(), 128);
        // Word 1 (0x20..0x40) was filled from src = usize::MAX -> must be 32 zero bytes!
        assert_eq!(&out.output[32..64], &[0u8; 32]);
        // Word 3 (0x60..0x80) crossed EOF via CODECOPY(0x60, CODESIZE - 4, 32): 4 tail bytes + 28 zeros!
        assert_eq!(&out.output[96..100], &tail4);
        assert_eq!(&out.output[100..128], &[0u8; 28]);
    }

    // --- C. Nested CALL -> DELEGATECALL -> STATICCALL + CallerMemory reallocation + overflow halts ---
    // CHILD_C (grandchild, called via STATICCALL):
    //   1. Reads CALLDATALOAD(0) while own memory.len() == 0!
    //   2. Grows shared buffer to 0x6020 (forcing Vec reallocation under parent & middle!).
    //   3. Re-reads CALLDATALOAD(0) and CALLDATACOPY(0x20, 3, 32) after reallocation!
    //   4. Reverts with 65-byte Heap ReturnData (bytes 0..65).
    let child_c = vec![
        0x5F, 0x35, // CALLDATALOAD(0) BEFORE memory growth (len == 0!)
        0x60, 0xAA, 0x61, 0x60, 0x00, 0x52, // MSTORE(0x6000, 0xAA) -> reallocates shared Vec!
        0x5F, 0x35, // CALLDATALOAD(0) AFTER reallocation
        0x18, // XOR (should be 0 if identical!)
        0x5F, 0x52, // MSTORE(0x00, xor_diff)
        0x60, 0x20, 0x60, 0x03, 0x60, 0x20, 0x37, // CALLDATACOPY(0x20, 3, 32)
        0x60, 0x77, 0x60, 0x40, 0x53, // MSTORE8(0x40, 0x77) -> byte 64 = 0x77
        0x60, 0x41, 0x5F, 0xFD, // REVERT(0, 65) -> ReturnDataInner::Heap
    ];

    // CHILD_D: tests `offset + len` overflow in RETURNDATACOPY / CALLDATACOPY / CODECOPY / MCOPY
    // dispatched by first calldata byte (0..=5). Every case ends with `STOP` (`0x00`) so any
    // erroneously succeeding case returns status 1 instead of falling through into the next case.
    let mut child_d = Vec::new();
    child_d.extend_from_slice(&[0x5F, 0x35, 0x5F, 0x1A]); // byte(0, calldataload(0)) -> [sel]
    let mut cases: Vec<Vec<u8>> = Vec::new();
    // case 0: RETURNDATACOPY(0, usize::MAX, 1) -> OutOfBounds
    {
        let mut c = Vec::new();
        c.extend_from_slice(&[0x60, 0x01]);
        push_u64(&mut c, usize::MAX as u64);
        c.extend_from_slice(&[0x5F, 0x3E, 0x00]);
        cases.push(c);
    }
    // case 1: RETURNDATACOPY(0, 1, usize::MAX) -> OutOfBounds
    {
        let mut c = Vec::new();
        push_u64(&mut c, usize::MAX as u64);
        c.extend_from_slice(&[0x60, 0x01, 0x5F, 0x3E, 0x00]);
        cases.push(c);
    }
    // case 2: RETURNDATACOPY(0, u32::MAX, 1) -> OutOfBounds (32-bit checked_add regression!)
    {
        let mut c = Vec::new();
        c.extend_from_slice(&[0x60, 0x01]);
        push_u64(&mut c, u64::from(u32::MAX));
        c.extend_from_slice(&[0x5F, 0x3E, 0x00]);
        cases.push(c);
    }
    // case 3: CALLDATACOPY(usize::MAX, 0, 1) -> OutOfBounds/OOG
    {
        let mut c = Vec::new();
        c.extend_from_slice(&[0x60, 0x01, 0x5F]);
        push_u64(&mut c, usize::MAX as u64);
        c.extend_from_slice(&[0x37, 0x00]);
        cases.push(c);
    }
    // case 4: CODECOPY(usize::MAX, 0, 1) -> OutOfBounds/OOG
    {
        let mut c = Vec::new();
        c.extend_from_slice(&[0x60, 0x01, 0x5F]);
        push_u64(&mut c, usize::MAX as u64);
        c.extend_from_slice(&[0x39, 0x00]);
        cases.push(c);
    }
    // case 5: MCOPY(0, usize::MAX, 1) -> OutOfBounds/OOG
    {
        let mut c = Vec::new();
        c.extend_from_slice(&[0x60, 0x01]);
        push_u64(&mut c, usize::MAX as u64);
        c.extend_from_slice(&[0x5F, 0x5E, 0x00]);
        cases.push(c);
    }
    let header_len = child_d.len() + cases.len() * 8 + 1;
    let mut offsets = Vec::with_capacity(cases.len());
    let mut cursor = header_len;
    for c in &cases {
        offsets.push(cursor);
        cursor += 1 + c.len();
    }
    for (i, &off) in offsets.iter().enumerate() {
        child_d.extend_from_slice(&[
            0x80,
            0x60,
            i as u8,
            0x14,
            0x61,
            (off >> 8) as u8,
            (off & 0xFF) as u8,
            0x57,
        ]);
    }
    child_d.push(0x00); // fallback STOP
    for c in cases {
        child_d.push(0x5B); // JUMPDEST
        child_d.extend_from_slice(&c);
    }

    // CHILD_B (middle, called via DELEGATECALL with CallerMemory from ENTRY):
    //   1. Reads CALLDATALOAD(0) BEFORE own memory growth (memory.len() == 0!).
    //   2. Runs Solidity prologue `60 80 60 40 52` (grows 0 -> 96B, refreshes shared calldata_ptr).
    //   3. Stores CALLDATALOAD(0) at 0x00, grows to 0x2000 via MSTORE8, copies own calldata into 0x100..0x140.
    //   4. STATICCALLs CHILD_C passing 0x100..0x140 (64 bytes CallerMemory), retLen=0!
    //   5. Immediately after CHILD_C reverts (having reallocated shared Vec to 0x6020!):
    //      reads own CALLDATALOAD(0) (from ENTRY's memory!), own MLOAD(0x00), and
    //      RETURNDATACOPY(0x20, 0, 65) from CHILD_C's 65-byte Heap revert output.
    //   6. Returns 64-byte Inline ReturnData `[CALLDATALOAD(0) ^ MLOAD(0), byte64_of_revert_data_word]`.
    let mut child_b = Vec::new();
    child_b.extend_from_slice(&[
        0x5F, 0x35, // CALLDATALOAD(0) while len == 0
        0x60, 0x80, 0x60, 0x40, 0x52, // Solidity prologue (0 -> 96B)
        0x5F, 0x52, // MSTORE(0x00, pre_grow_cd0)
        0x60, 0xCC, 0x61, 0x20, 0x00, 0x53, // MSTORE8(0x2000, 0xCC) -> reallocates Vec!
        0x60, 0x40, 0x5F, 0x61, 0x01, 0x00, 0x37, // CALLDATACOPY(0x100, 0, 64)
        // STATICCALL(gas=200000, to=CHILD_C, argsOff=0x100, argsLen=0x40, retOff=0, retLen=0)
        0x5F, 0x5F, 0x60, 0x40, 0x61, 0x01, 0x00, 0x61, 0xB0, 0x03, 0x62, 0x03, 0x0D, 0x40, 0xFA,
        // Status must be 0 (CHILD_C reverted) -> MSTORE(0x80, status)
        0x60, 0x80, 0x52,
        // Immediately read CALLDATALOAD(0) from ENTRY's CallerMemory + MLOAD(0x00) after grandchild realloc!
        0x5F, 0x35, 0x5F, 0x51, 0x18, // diff (must be 0!)
        0x5F, 0x52, // MSTORE(0x00, diff)
        // RETURNDATACOPY(dst=0x20, src=0, len=65) -> copies CHILD_C's 65-byte revert data
        0x60, 0x41, 0x5F, 0x60, 0x20, 0x3E,
        // Read word at 0x20 + 0x20 (= 0x40, which holds CHILD_C's CALLDATACOPY(3, 32)) -> put at 0x20
        // and verify byte at 0x60 (= 0x20 + 64) is 0x77 by folding MLOAD(0x41).
        0x60, 0x41, 0x51, 0x60, 0x20, 0x52, // MSTORE(0x20, MLOAD(0x41))
        0x60, 0x40, 0x5F, 0xF3, // RETURN(0x00, 64) -> ReturnDataInner::Inline (64B)
    ]);

    // ENTRY: writes 64 bytes at 0x00..0x40, DELEGATECALLs CHILD_B passing 0x00..0x40,
    // also calls CHILD_D with each overflow selector 0..5 confirming all 5 return status 0,
    // then verifies own MLOAD(0x00) survived grandchild reallocation and returns 96 bytes!
    let mut entry = Vec::new();
    let marker0: [u8; 32] = core::array::from_fn(|i| 0x10 + i as u8);
    let marker1: [u8; 32] = core::array::from_fn(|i| 0x50 + i as u8);
    push_bytes(&mut entry, &marker0);
    entry.extend_from_slice(&[0x5F, 0x52]);
    push_bytes(&mut entry, &marker1);
    entry.extend_from_slice(&[0x60, 0x20, 0x52]);

    // DELEGATECALL(gas=400000, to=CHILD_B, argsOff=0, argsLen=0x40, retOff=0, retLen=0)
    entry.extend_from_slice(&[
        0x5F, 0x5F, 0x60, 0x40, 0x5F, 0x61, 0xB0, 0x02, 0x62, 0x06, 0x1A, 0x80, 0xF4, 0x60, 0x40,
        0x52, // MSTORE(0x40, delegatecall_status == 1)
        0x60, 0x40, 0x5F, 0x60, 0x60, 0x3E, // RETURNDATACOPY(0x60, 0, 64)
    ]);
    // Call CHILD_D for overflow cases 0..6 (1-byte CallerMemory calldata at 0xA0)
    for case_id in 0u8..6 {
        entry.extend_from_slice(&[
            0x60, case_id, 0x60, 0xA0, 0x53, // MSTORE8(0xA0, case_id)
            0x5F, 0x5F, 0x60, 0x01, 0x60, 0xA0, 0x5F, 0x61, 0xB0, 0x04, 0x61, 0xC3, 0x50,
            0xF1, // CALL(50_000, CHILD_D, 0, 0xA0, 1, 0, 0)
            0x60, 0x40, 0x51, 0x01, // accumulate status into word at 0x40 (must stay 1!)
            0x60, 0x40, 0x52,
        ]);
    }
    // Return [marker0, status_sum (==1), child_b_word0 (==0), child_b_word1 (ends in 0x77)] (128B)
    entry.extend_from_slice(&[
        0x5F, 0x51, 0x60, 0xC0, 0x52, // 0xC0 = marker0
        0x60, 0x40, 0x51, 0x60, 0xE0, 0x52, // 0xE0 = status_sum (must be 1)
        0x60, 0x60, 0x51, 0x61, 0x01, 0x00, 0x52, // 0x100 = child_b diff (must be 0)
        0x60, 0x80, 0x51, 0x61, 0x01, 0x20,
        0x52, // 0x120 = child_b word1 (MLOAD(0x41) ending in 0x77!)
        0x60, 0x80, 0x60, 0xC0, 0xF3, // RETURN(0xC0, 128)
    ]);

    let store_nested = TortureDb::new(vec![
        (Address::from_low_u64_be(ENTRY), entry),
        (Address::from_low_u64_be(CHILD_B), child_b),
        (Address::from_low_u64_be(CHILD_C), child_c),
        (Address::from_low_u64_be(CHILD_D), child_d),
    ]);

    let (out, _) = assert_all_dispatches_eq(
        "nested_delegatecall_staticcall_calldata_ptr_provenance",
        &store_nested,
        Fork::Prague,
        Address::from_low_u64_be(ENTRY),
        &[],
        1_500_000,
        Vec::new(),
        false,
    );
    assert_eq!(out.result, TxResult::Success);
    assert_eq!(&out.output[0..32], &marker0);
    let mut one_be = [0u8; 32];
    one_be[31] = 1;
    assert_eq!(&out.output[32..64], &one_be);
    assert_eq!(&out.output[64..96], &[0u8; 32]);
    // Word 3 (bytes 96..128) is CHILD_B's MLOAD(0x41) over CHILD_C's 65-byte Heap revert data:
    // bytes 0..31 come from CHILD_C's CALLDATACOPY(3, 32)[1..32] (= marker0[4..32] ++ marker1[0..3]),
    // and byte 31 is CHILD_C's byte 64 marker `0x77`!
    let mut expected_grandchild_word = [0u8; 32];
    expected_grandchild_word[..28].copy_from_slice(&marker0[4..32]);
    expected_grandchild_word[28..31].copy_from_slice(&marker1[0..3]);
    expected_grandchild_word[31] = 0x77;
    assert_eq!(&out.output[96..128], &expected_grandchild_word);
}

// ============================================================================
// 3. 8-Slot Inline `TransientStorage` (`#7920`)
// ============================================================================

#[test]
fn transient_storage_8slot_inline_spill_revert_static_and_cross_tx_torture() {
    // --- A. Direct unit torture of `TransientStorage` + `Substate` checkpoints ---
    let addr = Address::from_low_u64_be(ENTRY);
    let mut sub = Substate::default();
    assert!(sub.transient_storage.is_empty());
    assert!(sub.transient_storage.is_inline());

    // Fill exact 0..=8 inline slots; verify zero spill.
    sub.push_backup();
    for k in 1u64..=8 {
        sub.set_transient(&addr, &U256::from(k), U256::from(k * 10));
        assert!(
            sub.transient_storage.is_inline(),
            "key {k} must remain inline"
        );
    }
    // Overwrite same key & clear to zero while inline (must not spill).
    sub.set_transient(&addr, &U256::from(3u64), U256::from(333u64));
    sub.set_transient(&addr, &U256::from(4u64), U256::zero());
    assert!(sub.transient_storage.is_inline());
    assert_eq!(
        sub.get_transient(&addr, &U256::from(3u64)),
        U256::from(333u64)
    );
    assert_eq!(sub.get_transient(&addr, &U256::from(4u64)), U256::zero());

    // Push nested checkpoint, spill on 9th..32nd keys, overwrite key 1, clear key 2.
    sub.push_backup();
    for k in 9u64..=32 {
        sub.set_transient(&addr, &U256::from(k), U256::from(k * 100));
    }
    assert!(sub.transient_storage.is_spilled());
    sub.set_transient(&addr, &U256::from(1u64), U256::from(999u64));
    sub.set_transient(&addr, &U256::from(1u64), U256::from(888u64)); // epoch-deduped overwrite
    sub.set_transient(&addr, &U256::from(2u64), U256::zero());
    assert_eq!(
        sub.get_transient(&addr, &U256::from(32u64)),
        U256::from(3200u64)
    );

    // Revert inner checkpoint (spilled -> restores keys 1..8, removes 9..32).
    sub.revert_backup();
    assert_eq!(
        sub.get_transient(&addr, &U256::from(1u64)),
        U256::from(10u64)
    );
    assert_eq!(
        sub.get_transient(&addr, &U256::from(2u64)),
        U256::from(20u64)
    );
    assert_eq!(
        sub.get_transient(&addr, &U256::from(3u64)),
        U256::from(333u64)
    );
    assert_eq!(sub.get_transient(&addr, &U256::from(4u64)), U256::zero());
    for k in 9u64..=32 {
        assert_eq!(sub.get_transient(&addr, &U256::from(k)), U256::zero());
    }

    // Revert outer checkpoint -> empties overflow completely (`TRANSIENT_SPILLED_EMPTY`).
    sub.revert_backup();
    assert!(sub.transient_storage.is_empty());
    assert!(sub.transient_storage.is_spilled_empty());
    assert_eq!(sub.get_transient(&addr, &U256::from(1u64)), U256::zero());

    // Writing after `TRANSIENT_SPILLED_EMPTY` re-enters `TRANSIENT_SPILLED` cleanly,
    // and `clear_transient_storage()` inside a checkpoint + revert restores across spill!
    sub.push_backup();
    for k in 1u64..=10 {
        sub.set_transient(&addr, &U256::from(k), U256::from(k + 50));
    }
    sub.push_backup();
    sub.clear_transient_storage();
    assert!(sub.transient_storage.is_empty());
    assert!(sub.transient_storage.is_inline());
    sub.revert_backup();
    for k in 1u64..=10 {
        assert_eq!(sub.get_transient(&addr, &U256::from(k)), U256::from(k + 50));
    }

    // `clear_for_pool` resets back to inline empty for the next transaction.
    sub.clear_for_pool();
    assert!(sub.transient_storage.is_empty());
    assert!(sub.transient_storage.is_inline());
    assert!(!sub.transient_storage.is_spilled());

    // Direct `TransientStorage::insert` + `remove` across 8->9 spill and back to empty.
    let mut ts = TransientStorage::default();
    for k in 1u64..=10 {
        assert_eq!(ts.insert((addr, U256::from(k)), U256::from(k)), None);
    }
    assert!(ts.is_spilled());
    for k in 1u64..=10 {
        assert_eq!(ts.remove(&(addr, U256::from(k))), Some(U256::from(k)));
    }
    assert!(ts.is_empty());
    assert!(ts.is_spilled_empty());

    // --- B. Full EVM torture: inline -> spill -> revert -> commit -> STATICCALL reject -> next tx ---
    // CHILD_A (DELEGATECALL): writes keys 7..=12 (spilling ENTRY's 6 inline keys past 8!),
    // overwrites key 1, clears key 2 to 0, then REVERTs!
    let mut child_spill_revert = Vec::new();
    for k in 7u8..=12 {
        child_spill_revert.extend_from_slice(&[0x60, k * 10, 0x60, k, 0x5D]);
    }
    child_spill_revert.extend_from_slice(&[0x60, 0xEE, 0x60, 0x01, 0x5D]); // overwrite k1
    child_spill_revert.extend_from_slice(&[0x5F, 0x60, 0x02, 0x5D]); // clear k2
    child_spill_revert.extend_from_slice(&[0x5F, 0x5F, 0xFD]); // REVERT(0, 0)

    // CHILD_B (DELEGATECALL): writes keys 7..=10 (spills again) and succeeds (STOP).
    let mut child_spill_commit = Vec::new();
    for k in 7u8..=10 {
        child_spill_commit.extend_from_slice(&[0x60, k * 3, 0x60, k, 0x5D]);
    }
    child_spill_commit.push(0x00);

    // CHILD_C (STATICCALL): attempts TSTORE(1, 0xFF) -> must halt WriteInStaticContext!
    let child_static_tstore = vec![0x60, 0xFF, 0x60, 0x01, 0x5D, 0x00];

    // ENTRY:
    //   1. Checks TLOAD(1) == 0 at start (verifies cross-tx clearing on tx 2!).
    //   2. Writes keys 1..=6 inline.
    //   3. DELEGATECALL CHILD_A (spills & reverts) -> verifies k1..k6 intact, k7..k12 == 0!
    //   4. DELEGATECALL CHILD_B (spills & commits) -> verifies k1..k10!
    //   5. STATICCALL CHILD_C (attempts TSTORE) -> status must be 0, k1 unchanged!
    //   6. Returns [initial_k1, post_revert_sum, post_commit_sum, static_status] (128 bytes).
    let mut entry = Vec::new();
    // initial_k1 at 0x00
    entry.extend_from_slice(&[0x60, 0x01, 0x5C, 0x5F, 0x52]);
    // Write keys 1..=6 = 10, 20, ..., 60
    for k in 1u8..=6 {
        entry.extend_from_slice(&[0x60, k * 10, 0x60, k, 0x5D]);
    }
    // DELEGATECALL CHILD_A (reverts)
    entry.extend_from_slice(&[
        0x5F, 0x5F, 0x5F, 0x5F, 0x61, 0xB0, 0x01, 0x62, 0x03, 0x0D, 0x40, 0xF4, 0x50,
    ]);
    // Sum TLOAD(1..=12) -> store at 0x20 (must be 10+20+30+40+50+60 = 210!)
    entry.push(0x5F); // acc = 0
    for k in 1u8..=12 {
        entry.extend_from_slice(&[0x60, k, 0x5C, 0x01]);
    }
    entry.extend_from_slice(&[0x60, 0x20, 0x52]);
    // DELEGATECALL CHILD_B (commits k7..=k10 = 21, 24, 27, 30 -> +102 = 312)
    entry.extend_from_slice(&[
        0x5F, 0x5F, 0x5F, 0x5F, 0x61, 0xB0, 0x02, 0x62, 0x03, 0x0D, 0x40, 0xF4, 0x50,
    ]);
    // STATICCALL CHILD_C (must return 0 and not mutate k1)
    entry.extend_from_slice(&[
        0x5F, 0x5F, 0x5F, 0x5F, 0x61, 0xB0, 0x03, 0x62, 0x03, 0x0D, 0x40, 0xFA, 0x60, 0x60, 0x52,
    ]);
    // Sum TLOAD(1..=12) -> store at 0x40 (must be 312!)
    entry.push(0x5F);
    for k in 1u8..=12 {
        entry.extend_from_slice(&[0x60, k, 0x5C, 0x01]);
    }
    entry.extend_from_slice(&[0x60, 0x40, 0x52]);
    entry.extend_from_slice(&[0x60, 0x80, 0x5F, 0xF3]); // RETURN(0, 128)

    let store = TortureDb::new(vec![
        (Address::from_low_u64_be(ENTRY), entry),
        (Address::from_low_u64_be(CHILD_A), child_spill_revert),
        (Address::from_low_u64_be(CHILD_B), child_spill_commit),
        (Address::from_low_u64_be(CHILD_C), child_static_tstore),
    ]);

    let (out, _) = assert_all_dispatches_eq(
        "transient_8slot_inline_spill_revert_static",
        &store,
        Fork::Prague,
        Address::from_low_u64_be(ENTRY),
        &[],
        1_000_000,
        Vec::new(),
        false,
    );
    assert_eq!(out.result, TxResult::Success);
    assert_eq!(U256::from_big_endian(&out.output[0..32]), U256::zero());
    assert_eq!(
        U256::from_big_endian(&out.output[32..64]),
        U256::from(210u64)
    );
    assert_eq!(
        U256::from_big_endian(&out.output[64..96]),
        U256::from(312u64)
    );
    assert_eq!(U256::from_big_endian(&out.output[96..128]), U256::zero());

    // Cross-tx clearing with pooled `VmScratch`: tx 2 must see `initial_k1 == 0`!
    let mut db = GeneralizedDatabase::new(Arc::new(store));
    let mut scratch = VmScratch::new();
    for nonce in 0u64..2 {
        let tx = make_tx(
            Address::from_low_u64_be(ENTRY),
            &[],
            1_000_000,
            nonce,
            Vec::new(),
        );
        let env = make_env(Fork::Prague, 1_000_000, nonce);
        let mut vm = VM::new_pooled_with_substate(
            env,
            &mut db,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
            &mut scratch.stack_pool,
            &mut scratch.memory_pool,
            &mut scratch.initcode_pool,
            Some(&mut scratch.substate_pool),
        )
        .unwrap();
        #[cfg(feature = "debug")]
        {
            vm.debug_mode.enabled = false;
        }
        let report = vm.execute().unwrap();
        vm.reclaim_into_with_substate(
            &mut scratch.stack_pool,
            &mut scratch.memory_pool,
            &mut scratch.initcode_pool,
            Some(&mut scratch.substate_pool),
        );
        assert_eq!(report.output.as_ref(), out.output.as_slice());
    }
}

// ============================================================================
// 4. 4-Slot `SLOAD` Cache (`#7921`) — eviction, SSTORE, REVERT, SELFDESTRUCT,
//    EIP-2929 / EIP-2930 gas parity, and live DB observers
// ============================================================================

#[test]
fn sload_4slot_cache_eviction_revert_selfdestruct_eip6780_and_observers_torture() {
    // --- A. 8-slot cyclic eviction + SSTORE hit/non-last/evicted + REVERT + EIP-2930 access list + observers ---
    // CHILD_A (DELEGATECALL): overwrites slots 0..6 and REVERTs.
    let mut child_sstore_revert = Vec::new();
    for s in 0u8..6 {
        child_sstore_revert.extend_from_slice(&[0x60, 0xEE, 0x60, s, 0x55]);
    }
    child_sstore_revert.extend_from_slice(&[0x5F, 0x5F, 0xFD]);

    // ENTRY:
    //   1. Reads pre-populated slots 0..8 (0..2 pre-warmed via EIP-2930 access list, 2..8 cold!).
    //   2. Cyclic SLOAD pattern forcing 4-slot ring eviction: 0,1,2,3,4,0,5,1,6,2,7,3.
    //   3. SSTORE on `last_slot_ptr` (slot 3, hit_cache == true) -> 303.
    //   4. SSTORE on another cached slot (slot 6, hit_cache == false, updates table entry!) -> 606.
    //   5. SSTORE on an evicted slot (slot 0, miss + re-insert) -> 101.
    //   6. Re-read slots 0, 3, 6 (hits updated 4-slot cache!), plus warm BALANCE/EXTCODESIZE/EXTCODEHASH
    //      on self & origin while `last_slot_ptr` is live, then SSTORE slot 0 again -> 102!
    //   7. DELEGATECALL CHILD_A (modifies slots 0..6 and REVERTs) -> verify slots 0..8 restored!
    //   8. Return sum of all 8 final slot values.
    let mut entry = Vec::new();
    // Phase 0: populate all 8 slots into `account.storage.entries` so Phase 1 runs as ONE
    // uninterrupted TCO chain (zero cold-DB bailouts clearing `tco_cache` mid-sequence!).
    for s in 0u8..8 {
        entry.extend_from_slice(&[0x60, s, 0x54, 0x50]); // SLOAD(s); POP
    }
    entry.push(0x5F); // acc = 0
    // Phase 1: uninterrupted cyclic eviction over 8 resident warm slots -> 4-slot cache ring eviction!
    // After [0,1,2,3,4,0,5,1,6,2,7,3], ring holds slots {6, 2, 7, 3} with last_slot_ptr = slot 3.
    for s in [0u8, 1, 2, 3, 4, 0, 5, 1, 6, 2, 7, 3] {
        entry.extend_from_slice(&[0x60, s, 0x54, 0x01]); // SLOAD(s); ADD
    }
    // SSTORE slot 3 = 303 (last_slot_ptr hit)
    push_u64(&mut entry, 303);
    entry.extend_from_slice(&[0x60, 3, 0x55]);
    // SSTORE slot 6 = 606 (in 4-slot table, not last_slot_ptr)
    push_u64(&mut entry, 606);
    entry.extend_from_slice(&[0x60, 6, 0x55]);
    // SSTORE slot 0 = 101 (evicted from 4-slot table)
    push_u64(&mut entry, 101);
    entry.extend_from_slice(&[0x60, 0, 0x55]);
    // SSTORE slot 7 = 0 (non-zero -> 0 clear, producing a nonzero EIP-3529 gas refund!)
    entry.extend_from_slice(&[0x5F, 0x60, 7, 0x55]);
    // Warm env queries on self & origin while last_slot_ptr (slot 7) is live
    entry.extend_from_slice(&[
        0x47, 0x50, 0x30, 0x31, 0x50, 0x30, 0x3B, 0x50, 0x30, 0x3F, 0x50, 0x32, 0x31, 0x50, 0x32,
        0x3B, 0x50, 0x32, 0x3F, 0x50,
    ]);
    // SSTORE slot 0 = 102 (after cross-account queries cleared cached_to_account & last_slot_ptr)
    push_u64(&mut entry, 102);
    entry.extend_from_slice(&[0x60, 0, 0x55]);
    // Re-read slots 0, 3, 6, 7
    for s in [0u8, 3, 6, 7] {
        entry.extend_from_slice(&[0x60, s, 0x54, 0x01]);
    }
    // DELEGATECALL CHILD_A (modifies slots 0..6 and REVERTs)
    entry.extend_from_slice(&[
        0x5F, 0x5F, 0x5F, 0x5F, 0x61, 0xB0, 0x01, 0x62, 0x03, 0x0D, 0x40, 0xF4, 0x50,
    ]);
    // Re-read all 8 slots after revert
    for s in 0u8..8 {
        entry.extend_from_slice(&[0x60, s, 0x54, 0x01]);
    }
    entry.extend_from_slice(&[0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3]); // RETURN(0, 32)

    let mut store = TortureDb::new(vec![
        (Address::from_low_u64_be(ENTRY), entry),
        (Address::from_low_u64_be(CHILD_A), child_sstore_revert),
    ]);
    for s in 0u64..8 {
        store.storage.insert(
            (Address::from_low_u64_be(ENTRY), H256::from_low_u64_be(s)),
            U256::from((s + 1) * 10),
        );
    }
    let access_list: AccessList = vec![(
        Address::from_low_u64_be(ENTRY),
        vec![H256::from_low_u64_be(0), H256::from_low_u64_be(1)],
    )];

    // Verify EIP-2930 access list gas delta vs no access list (+ exact parity across all 3 dispatchers).
    let (out_no_al, _) = assert_all_dispatches_eq(
        "sload_4slot_cache_no_access_list",
        &store,
        Fork::Prague,
        Address::from_low_u64_be(ENTRY),
        &[],
        1_000_000,
        Vec::new(),
        false,
    );
    assert!(
        out_no_al.gas_refunded > 0,
        "clearing slot 7 must produce a nonzero EIP-3529 gas refund"
    );

    // Run WITHOUT observers AND WITH all 4 observers active (tx_reads, tx_touched,
    // accessed_accounts, bal_recorder) — directly testing disjoint `db_ptr` projections under Miri!
    for enable_observers in [false, true] {
        let (out, db) = assert_all_dispatches_eq(
            &format!("sload_4slot_cache_observers_{enable_observers}"),
            &store,
            Fork::Prague,
            Address::from_low_u64_be(ENTRY),
            &[],
            1_000_000,
            access_list.clone(),
            enable_observers,
        );
        assert_eq!(out.result, TxResult::Success);
        assert!(out.gas_refunded > 0);
        // Access list charges 2400 (addr) + 2*1900 (slots) = +6200 intrinsic, saving 2*2000 = -4000
        // cold SLOAD penalties => exact +2200 net gas difference (address ENTRY is already tx-warm).
        assert_eq!(out.gas_used, out_no_al.gas_used + 2200);
        if enable_observers {
            assert!(db.tx_reads.as_ref().unwrap().slots.len() >= 8);
            assert!(!db.tx_touched.as_ref().unwrap().slots.is_empty());
        }
        // Expected sum:
        // Cyclic reads [0,1,2,3,4,0,5,1,6,2,7,3] -> [10,20,30,40,50,10,60,20,70,30,80,40] = 460
        // Re-reads [0,3,6,7] -> 102 + 303 + 606 + 0 = 1011
        // Post-revert reads [0..8] -> 102 + 20 + 30 + 303 + 50 + 60 + 606 + 0 = 1171
        // Total = 460 + 1011 + 1171 = 2642
        assert_eq!(U256::from_big_endian(&out.output), U256::from(2642u64));
    }

    // --- B. SELFDESTRUCT + EIP-6780 (same-tx CREATE2 vs pre-existing) + Shanghai revert rollback ---
    // Runtime of self-destructing contract: writes 5 slots (evicting 4-slot cache!), reads slot 0,
    // then SELFDESTRUCTs to BENEFICIARY.
    let mut sd_runtime = Vec::new();
    for s in 0u8..5 {
        sd_runtime.extend_from_slice(&[0x60, s + 11, 0x60, s, 0x55]);
    }
    sd_runtime.extend_from_slice(&[0x5F, 0x54, 0x50]); // SLOAD(0); POP
    push_u64(&mut sd_runtime, BENEFICIARY);
    sd_runtime.push(0xFF); // SELFDESTRUCT(BENEFICIARY)

    let sd_init = make_deploy_initcode(&sd_runtime);

    // ENTRY for EIP-6780 + Shanghai test:
    //   1. Calls PREEXIST_SD (which writes 5 slots + SELFDESTRUCTs).
    //   2. Calls PREEXIST_SD a second time in the SAME tx (verifying code/storage still execute
    //      mid-tx on both Prague and Shanghai, and warm/cold gas matches across all dispatchers!).
    //   3. Deploys a fresh contract via CREATE2 (same-tx created!), calls it (writes 5 slots +
    //      SELFDESTRUCTs -> EIP-6780 destroys code & storage at end of tx!).
    //   4. Returns [preexist_call1_ok, preexist_call2_ok, created_addr].
    let mut sd_entry = Vec::new();
    // Call PREEXIST_SD twice
    for idx in 0u64..2 {
        sd_entry.extend_from_slice(&[
            0x5F, 0x5F, 0x5F, 0x5F, 0x5F, 0x61, 0xC0, 0x01, 0x62, 0x03, 0x0D, 0x40, 0xF1,
        ]);
        push_u64(&mut sd_entry, idx * 32);
        sd_entry.push(0x52);
    }
    // Store sd_init in memory at 0x100
    for (i, &b) in sd_init.iter().enumerate() {
        sd_entry.push(0x60);
        sd_entry.push(b);
        push_u64(&mut sd_entry, 0x100 + i as u64);
        sd_entry.push(0x53); // MSTORE8
    }
    // CREATE2(value=0, offset=0x100, size=sd_init.len(), salt=0x42)
    sd_entry.extend_from_slice(&[0x60, 0x42]); // salt
    push_u64(&mut sd_entry, sd_init.len() as u64);
    push_u64(&mut sd_entry, 0x100);
    sd_entry.extend_from_slice(&[0x5F, 0xF5]); // CREATE2 -> [created_addr]
    sd_entry.extend_from_slice(&[0x80, 0x60, 0x40, 0x52]); // DUP1; MSTORE(0x40, created_addr)
    // CALL(gas=200000, addr=created_addr, 0, 0, 0, 0, 0)
    sd_entry.extend_from_slice(&[
        0x5F, 0x5F, 0x5F, 0x5F, 0x5F, 0x85, // DUP6 = created_addr
        0x62, 0x03, 0x0D, 0x40, 0xF1, 0x60, 0x60, 0x52, // MSTORE(0x60, created_call_ok)
        0x60, 0x80, 0x5F, 0xF3, // RETURN(0, 128)
    ]);

    let mut sd_store = TortureDb::new(vec![
        (Address::from_low_u64_be(ENTRY), sd_entry),
        (Address::from_low_u64_be(PREEXIST_SD), sd_runtime),
    ]);
    sd_store
        .balances
        .insert(Address::from_low_u64_be(PREEXIST_SD), U256::from(500u64));
    sd_store.storage.insert(
        (
            Address::from_low_u64_be(PREEXIST_SD),
            H256::from_low_u64_be(0),
        ),
        U256::from(77u64),
    );

    // Prague (EIP-6780): PREEXIST_SD keeps code/storage, same-tx CREATE2 contract is destroyed!
    let (prague_out, prague_db) = assert_all_dispatches_eq(
        "selfdestruct_eip6780_prague",
        &sd_store,
        Fork::Prague,
        Address::from_low_u64_be(ENTRY),
        &[],
        1_500_000,
        Vec::new(),
        false,
    );
    assert_eq!(prague_out.result, TxResult::Success);
    assert_eq!(
        U256::from_big_endian(&prague_out.output[0..32]),
        U256::from(1u64)
    );
    assert_eq!(
        U256::from_big_endian(&prague_out.output[32..64]),
        U256::from(1u64)
    );
    assert_eq!(
        U256::from_big_endian(&prague_out.output[96..128]),
        U256::from(1u64)
    );
    let created_addr = Address::from_slice(&prague_out.output[76..96]);
    assert_ne!(created_addr, Address::zero());
    // Beneficiary received PREEXIST_SD's 500 wei.
    assert_eq!(
        prague_db
            .current_accounts_state
            .get(&Address::from_low_u64_be(BENEFICIARY))
            .unwrap()
            .info
            .balance,
        U256::from(500u64)
    );
    // Under EIP-6780, PREEXIST_SD was NOT created in this tx -> storage & code survive!
    let pre_acc = prague_db
        .current_accounts_state
        .get(&Address::from_low_u64_be(PREEXIST_SD))
        .unwrap();
    assert_ne!(
        pre_acc.info.code_hash,
        *ethrex_common::constants::EMPTY_KECCAK_HASH
    );
    assert_eq!(
        pre_acc.storage.get(&H256::from_low_u64_be(0)).copied(),
        Some(U256::from(11u64))
    );
    // Same-tx CREATE2 contract WAS destroyed under EIP-6780 -> empty code hash!
    let created_acc = prague_db.current_accounts_state.get(&created_addr).unwrap();
    assert_eq!(
        created_acc.info.code_hash,
        *ethrex_common::constants::EMPTY_KECCAK_HASH
    );

    // Pre-Cancun Shanghai: PREEXIST_SD IS destroyed at end of tx (exercises displaced_storage)!
    let (shanghai_out, shanghai_db) = assert_all_dispatches_eq(
        "selfdestruct_pre_cancun_shanghai",
        &sd_store,
        Fork::Shanghai,
        Address::from_low_u64_be(ENTRY),
        &[],
        1_500_000,
        Vec::new(),
        false,
    );
    assert_eq!(shanghai_out.result, TxResult::Success);
    assert_eq!(
        shanghai_db
            .current_accounts_state
            .get(&Address::from_low_u64_be(BENEFICIARY))
            .unwrap()
            .info
            .balance,
        U256::from(500u64)
    );
    let shanghai_pre = shanghai_db
        .current_accounts_state
        .get(&Address::from_low_u64_be(PREEXIST_SD))
        .unwrap();
    assert_eq!(
        shanghai_pre.info.code_hash,
        *ethrex_common::constants::EMPTY_KECCAK_HASH
    );

    // Reverted SELFDESTRUCT on Shanghai: wrapper calls PREEXIST_SD then REVERTs -> balance, code,
    // and original storage slot 0 (77) must all survive intact!
    let sd_revert_wrapper = vec![
        0x5F, 0x5F, 0x5F, 0x5F, 0x5F, 0x61, 0xC0, 0x01, 0x62, 0x03, 0x0D, 0x40, 0xF1, 0x50, 0x5F,
        0x5F, 0xFD,
    ];
    let sd_revert_entry = vec![
        0x5F, 0x5F, 0x5F, 0x5F, 0x5F, 0x61, 0xB0, 0x01, 0x62, 0x04, 0x93, 0xE0, 0xF1, 0x5F, 0x52,
        0x60, 0x20, 0x5F, 0xF3,
    ];
    let mut sd_rev_store = TortureDb::new(vec![
        (Address::from_low_u64_be(ENTRY), sd_revert_entry),
        (Address::from_low_u64_be(CHILD_A), sd_revert_wrapper),
        (
            Address::from_low_u64_be(PREEXIST_SD),
            sd_store
                .contracts
                .iter()
                .find(|(a, _)| *a == Address::from_low_u64_be(PREEXIST_SD))
                .unwrap()
                .1
                .code()
                .to_vec(),
        ),
    ]);
    sd_rev_store
        .balances
        .insert(Address::from_low_u64_be(PREEXIST_SD), U256::from(500u64));
    sd_rev_store.storage.insert(
        (
            Address::from_low_u64_be(PREEXIST_SD),
            H256::from_low_u64_be(0),
        ),
        U256::from(77u64),
    );
    let (rev_out, rev_db) = assert_all_dispatches_eq(
        "selfdestruct_reverted_shanghai",
        &sd_rev_store,
        Fork::Shanghai,
        Address::from_low_u64_be(ENTRY),
        &[],
        1_000_000,
        Vec::new(),
        false,
    );
    assert_eq!(rev_out.result, TxResult::Success);
    assert_eq!(U256::from_big_endian(&rev_out.output), U256::zero());
    let rev_pre = rev_db
        .current_accounts_state
        .get(&Address::from_low_u64_be(PREEXIST_SD))
        .unwrap();
    assert_eq!(rev_pre.info.balance, U256::from(500u64));
    assert_ne!(
        rev_pre.info.code_hash,
        *ethrex_common::constants::EMPTY_KECCAK_HASH
    );
    assert_eq!(
        rev_pre.storage.get(&H256::from_low_u64_be(0)).copied(),
        Some(U256::from(77u64))
    );
}

// ============================================================================
// 5. Lazy `CREATE` / `CREATE2` JUMPDEST Bitmap (`#7926`) &
//    Zero-Loop `PUSH3..31` / `DUP` (`#7919`)
// ============================================================================

#[test]
fn lazy_create_jumpdest_and_zero_loop_push_dup_torture() {
    // --- A. Lazy `Code::from_bytecode` + `CREATE` / `CREATE2` with 0x5b inside PUSH1..32 ---
    // Runtime contract takes a 32-byte jump target in calldata[0..32], jumps to it!
    // Layout:
    //   0..4:   PUSH0; CALLDATALOAD; JUMP  (4 bytes)
    //   4..?:   PUSH1 0x5b, PUSH2 0x5b5b, PUSH7 [0x5b;7], PUSH16 [0x5b;16], PUSH32 [0x5b;32]
    //           (all 0x5b bytes inside immediates MUST be rejected as InvalidJump!)
    //   real_jd: JUMPDEST; PUSH1 0x42; PUSH0; MSTORE; PUSH1 0x20; PUSH0; RETURN
    let mut rt_immediates = vec![0x5F, 0x35, 0x56]; // 0: PUSH0, 1: CALLDATALOAD, 2: JUMP
    let mut fake_jd_offsets = Vec::new();
    for n in [1usize, 2, 7, 16, 20, 31, 32] {
        rt_immediates.push(0x5F + n as u8); // PUSH<n>
        let first_imm = rt_immediates.len();
        fake_jd_offsets.push(first_imm);
        fake_jd_offsets.push(first_imm + n - 1);
        rt_immediates.extend(std::iter::repeat_n(0x5Bu8, n));
    }
    let real_jd_offset = rt_immediates.len();
    rt_immediates.extend_from_slice(&[
        0x5B, // real JUMPDEST!
        0x60, 0x42, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3, // RETURN(0x42)
    ]);

    // Verify lazy construction directly: `has_jumpdests()` is false until first query!
    let lazy_code = Code::from_bytecode(
        Bytes::copy_from_slice(&rt_immediates),
        ethrex_crypto::native_crypto(),
    );
    assert!(!lazy_code.has_computed_jumpdests());
    assert!(lazy_code.is_valid_jumpdest(real_jd_offset));
    assert!(lazy_code.has_computed_jumpdests());
    for &fake in &fake_jd_offsets {
        assert!(
            !lazy_code.is_valid_jumpdest(fake),
            "0x5b inside PUSH immediate at offset {fake} must NOT be a valid jumpdest"
        );
    }

    // Build exact end-of-code boundary runtimes of lengths 8, 9, 31, 32, 33, 64, 65
    // whose VERY LAST byte (`len - 1`) is `0x5b` (JUMPDEST), falling through into
    // `BYTECODE_PADDING` `STOP`!
    let make_eof_jd_runtime = |target_len: usize| -> Vec<u8> {
        // 0: PUSH0; 1: CALLDATALOAD; 2: JUMP; 3..target_len-1: STOP (0x00); target_len-1: JUMPDEST (0x5b)
        assert!(target_len >= 4);
        let mut bc = vec![0u8; target_len];
        bc[0] = 0x5F;
        bc[1] = 0x35;
        bc[2] = 0x56;
        bc[target_len - 1] = 0x5B;
        bc
    };

    // Truncated trailing PUSH32 runtime with `0x5b` inside the truncated immediate followed by
    // `0x00` (`STOP`) so an erroneously accepted jump to offset 5 would succeed (status 1) instead
    // of halting on an invalid opcode!
    let trunc_rt = vec![
        0x5F, 0x35, 0x56, // 0..3: PUSH0; CALLDATALOAD; JUMP
        0x5B, // 3: real JUMPDEST -> executes truncated PUSH32 at offset 4!
        0x7F, 0x5B, 0x00, // 4: PUSH32, 5: 0x5B (inside truncated immediate!), 6: STOP
    ];
    let trunc_code = Code::from_bytecode(
        Bytes::copy_from_slice(&trunc_rt),
        ethrex_crypto::native_crypto(),
    );
    assert!(!trunc_code.has_computed_jumpdests());
    assert!(trunc_code.is_valid_jumpdest(3));
    assert!(!trunc_code.is_valid_jumpdest(5));

    // ENTRY deploys `rt_immediates` via CREATE, exact EOF JUMPDEST boundary runtimes of lengths
    // 8, 9, 31, 32, 33, 64, 65 via CREATE2, and `trunc_rt` via CREATE, then calls EVERY newly
    // deployed contract in the SAME tx!
    let init_imm = make_deploy_initcode(&rt_immediates);
    let eof_lens: [usize; 7] = [8, 9, 31, 32, 33, 64, 65];
    let eof_inits: Vec<(Vec<u8>, u64)> = eof_lens
        .iter()
        .map(|&l| (make_deploy_initcode(&make_eof_jd_runtime(l)), l as u64))
        .collect();
    let init_trunc = make_deploy_initcode(&trunc_rt);

    let mut entry = Vec::new();
    let emit_store_bytes = |bc: &mut Vec<u8>, mem_off: u64, data: &[u8]| {
        for (i, &b) in data.iter().enumerate() {
            bc.extend_from_slice(&[0x60, b]);
            push_u64(bc, mem_off + i as u64);
            bc.push(0x53); // MSTORE8
        }
    };
    let emit_call_with_u64 = |bc: &mut Vec<u8>, addr_slot: u64, arg: u64, result_slot: u64| {
        // Store arg at 0x00, CALL(gas=100_000, MLOAD(addr_slot), 0, 0x00, 32, 0x20, 32)
        push_u64(bc, arg);
        bc.extend_from_slice(&[0x5F, 0x52]); // MSTORE(0x00, arg)
        bc.extend_from_slice(&[0x60, 0x20, 0x60, 0x20, 0x60, 0x20, 0x5F, 0x5F]);
        push_u64(bc, addr_slot);
        bc.push(0x51); // MLOAD(addr_slot)
        push_u64(bc, 100_000);
        bc.push(0xF1); // CALL
        push_u64(bc, result_slot);
        bc.push(0x52); // MSTORE(result_slot, status)
    };

    // Reserve 0x100..0x360 for 19 status words; place initcode staging cleanly at 0x800.
    let mut next_res_slot = 0x100u64;
    let mut expected_statuses = Vec::new();

    // 1) CREATE `rt_immediates` -> store addr at 0x40
    emit_store_bytes(&mut entry, 0x800, &init_imm);
    push_u64(&mut entry, init_imm.len() as u64);
    push_u64(&mut entry, 0x800);
    entry.extend_from_slice(&[0x5F, 0xF0, 0x60, 0x40, 0x52]); // CREATE -> 0x40
    emit_call_with_u64(&mut entry, 0x40, real_jd_offset as u64, next_res_slot);
    next_res_slot += 32;
    expected_statuses.push(1u64);
    emit_call_with_u64(&mut entry, 0x40, fake_jd_offsets[0] as u64, next_res_slot);
    next_res_slot += 32;
    expected_statuses.push(0u64);
    emit_call_with_u64(
        &mut entry,
        0x40,
        *fake_jd_offsets.last().unwrap() as u64,
        next_res_slot,
    );
    next_res_slot += 32;
    expected_statuses.push(0u64);

    // 2) CREATE2 for all 7 exact EOF boundaries (8, 9, 31, 32, 33, 64, 65):
    //    `len - 1` MUST succeed (1) and `len` MUST fail (0).
    for (idx, (init, len)) in eof_inits.iter().enumerate() {
        emit_store_bytes(&mut entry, 0x800, init);
        push_u64(&mut entry, (idx + 1) as u64); // salt
        push_u64(&mut entry, init.len() as u64);
        push_u64(&mut entry, 0x800);
        entry.extend_from_slice(&[0x5F, 0xF5, 0x60, 0x60, 0x52]); // CREATE2 -> 0x60
        emit_call_with_u64(&mut entry, 0x60, len - 1, next_res_slot);
        next_res_slot += 32;
        expected_statuses.push(1u64);
        emit_call_with_u64(&mut entry, 0x60, *len, next_res_slot);
        next_res_slot += 32;
        expected_statuses.push(0u64);
    }

    // 3) CREATE `trunc_rt`: jump to 3 (valid JUMPDEST -> truncated PUSH32 -> STOP: 1)
    //    and jump to 5 (0x5b inside truncated PUSH32 followed by STOP -> MUST fail InvalidJump: 0)
    emit_store_bytes(&mut entry, 0x800, &init_trunc);
    push_u64(&mut entry, init_trunc.len() as u64);
    push_u64(&mut entry, 0x800);
    entry.extend_from_slice(&[0x5F, 0xF0, 0x60, 0x80, 0x52]); // CREATE -> 0x80
    emit_call_with_u64(&mut entry, 0x80, 3, next_res_slot);
    next_res_slot += 32;
    expected_statuses.push(1u64);
    emit_call_with_u64(&mut entry, 0x80, 5, next_res_slot);
    next_res_slot += 32;
    expected_statuses.push(0u64);

    push_u64(&mut entry, next_res_slot - 0x100);
    push_u64(&mut entry, 0x100);
    entry.push(0xF3); // RETURN(0x100, 19 * 32)

    let store_create = TortureDb::new(vec![(Address::from_low_u64_be(ENTRY), entry)]);
    let (create_out, _) = assert_all_dispatches_eq(
        "lazy_create_create2_jumpdest_boundaries",
        &store_create,
        Fork::Prague,
        Address::from_low_u64_be(ENTRY),
        &[],
        3_000_000,
        Vec::new(),
        false,
    );
    assert_eq!(create_out.result, TxResult::Success);
    let statuses: Vec<u64> = (0..expected_statuses.len())
        .map(|i| U256::from_big_endian(&create_out.output[i * 32..(i + 1) * 32]).low_u64())
        .collect();
    assert_eq!(statuses, expected_statuses);

    // --- B. Zero-loop `PUSH3..PUSH31` (every single N = 3..=31 + PUSH20+AND) & `DUP1..DUP16` ---
    let mut push_dup_bc = Vec::new();
    // Push EVERY single PUSH3..PUSH32 with distinct non-symmetric bytes and fold via ADD+XOR
    push_dup_bc.push(0x5F); // initial acc = 0
    for n in 3usize..=32 {
        push_dup_bc.push(0x5F + n as u8);
        for b in 0..n {
            push_dup_bc.push(((n * 7 + b * 13 + 1) & 0xFF) as u8);
        }
        // Alternate ADD and XOR
        push_dup_bc.push(if n % 2 == 0 { 0x01 } else { 0x18 });
    }
    // PUSH20 + AND fusion (Solidity address mask)
    push_dup_bc.push(0x73); // PUSH20
    push_dup_bc.extend_from_slice(&[0xFF; 20]);
    push_dup_bc.push(0x16); // AND

    // Push 16 distinct values and exercise EVERY DUP1..DUP16 (0x80..=0x8F) + DUP1 fusions + DUP2+SWAP1
    for i in 1u8..=16 {
        push_dup_bc.extend_from_slice(&[0x60, i * 11]);
    }
    for d in 0u8..16 {
        push_dup_bc.push(0x80 + d); // DUP1..DUP16
        push_dup_bc.push(0x18); // XOR into top (keeps depth == 16!)
    }
    // DUP2 + SWAP1 fusion
    push_dup_bc.extend_from_slice(&[0x81, 0x90, 0x18, 0x18]);
    // DUP1 + ISZERO + PUSH2 dest + JUMPI (not taken, since top != 0; then push 0 and taken!)
    push_dup_bc.extend_from_slice(&[0x60, 0x07]); // non-zero
    let not_taken_target = push_dup_bc.len() + 6;
    push_dup_bc.extend_from_slice(&[
        0x80,
        0x15,
        0x61,
        (not_taken_target >> 8) as u8,
        (not_taken_target & 0xFF) as u8,
        0x57,
        0x5B,
    ]);
    push_dup_bc.push(0x5F); // zero -> taken!
    let taken_target = push_dup_bc.len() + 7;
    push_dup_bc.extend_from_slice(&[
        0x80,
        0x15,
        0x61,
        (taken_target >> 8) as u8,
        (taken_target & 0xFF) as u8,
        0x57,
        0xFE, // skipped INVALID!
        0x5B,
    ]);
    // Fold remaining 18 items on stack into 1 word
    push_dup_bc.extend(std::iter::repeat_n(0x18, 17));
    push_dup_bc.extend_from_slice(&[0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3]);

    let store_pd = TortureDb::new(vec![(Address::from_low_u64_be(ENTRY), push_dup_bc)]);
    let (pd_out, _) = assert_all_dispatches_eq(
        "zero_loop_push3_31_and_dup1_16",
        &store_pd,
        Fork::Prague,
        Address::from_low_u64_be(ENTRY),
        &[],
        500_000,
        Vec::new(),
        false,
    );
    assert_eq!(pd_out.result, TxResult::Success);
    assert_eq!(pd_out.output.len(), 32);

    // Truncated trailing PUSH3, PUSH8, PUSH16, PUSH20, PUSH24, PUSH31, PUSH32 at exact EOF
    // (0 bytes after opcode, verifying zero OOB reads into BYTECODE_PADDING under Miri!).
    for n in [3usize, 8, 9, 16, 17, 20, 24, 25, 31, 32] {
        let bc = vec![0x5F + n as u8]; // single truncated PUSH<n> at EOF!
        let store_eof = TortureDb::new(vec![(Address::from_low_u64_be(ENTRY), bc)]);
        let (eof_out, _) = assert_all_dispatches_eq(
            &format!("truncated_eof_push_{n}"),
            &store_eof,
            Fork::Prague,
            Address::from_low_u64_be(ENTRY),
            &[],
            100_000,
            Vec::new(),
            false,
        );
        assert_eq!(eof_out.result, TxResult::Success);
    }
}
