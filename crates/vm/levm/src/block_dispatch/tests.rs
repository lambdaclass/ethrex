//! Differential tests: every program runs once on the opcode table alone and once on the
//! block dispatch, and everything observable must match: the result and error kind, gas used,
//! spent and refunded, state gas, return data, logs, the state changes, and the top frame's
//! stack, memory, pc and gas left.
//!
//! Gas sweeps run a program at every gas limit up to what it needs, so an out-of-gas error
//! lands on every opcode of every block, and on every exit of the fast path.
//!
//! The quick tests run in the regular suite. `block_dispatch_fuzz_long` generates random
//! programs until a deadline, set through `BLOCK_DIFFFUZZ_SECS` (default 60) and
//! `BLOCK_DIFFFUZZ_SEED` (default 1):
//!
//! ```text
//! BLOCK_DIFFFUZZ_SECS=600 cargo test --release -p ethrex-levm block_dispatch_fuzz_long -- --ignored
//! ```

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::as_conversions,
    clippy::arithmetic_side_effects,
    clippy::panic,
    reason = "test harness"
)]

use crate::{
    EVMConfig, Environment,
    db::{Database, gen_db::GeneralizedDatabase},
    errors::DatabaseError,
    tracing::LevmCallTracer,
    vm::{VM, VMType},
};
use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    constants::EMPTY_TRIE_HASH,
    types::{
        Account, AccountState, AccountUpdate, ChainConfig, Code, CodeMetadata, Fork,
        LegacyTransaction, Log, Transaction, TxKind,
    },
};
use ethrex_crypto::NativeCrypto;
use rustc_hash::FxHashMap;
use std::sync::Arc;

const CONTRACT: u64 = 0xC0DE;
const CALLEE: u64 = 0xCA11;
const SENDER: u64 = 0x5E4D;

/// Forks the block dispatch runs on, plus Paris, where it is off.
const FORKS: [Fork; 6] = [
    Fork::Paris,
    Fork::Shanghai,
    Fork::Cancun,
    Fork::Prague,
    Fork::Osaka,
    Fork::Amsterdam,
];

#[derive(Default)]
struct Store {
    accounts: FxHashMap<Address, Account>,
}

impl Database for Store {
    fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
        Ok(self
            .accounts
            .get(&address)
            .map(|account| AccountState {
                nonce: account.info.nonce,
                balance: account.info.balance,
                storage_root: *EMPTY_TRIE_HASH,
                code_hash: account.info.code_hash,
            })
            .unwrap_or_default())
    }

    fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
        Ok(self
            .accounts
            .get(&address)
            .and_then(|account| account.storage.get(&key).copied())
            .unwrap_or_default())
    }

    fn get_block_hash(&self, block_number: u64) -> Result<H256, DatabaseError> {
        Ok(H256::from_low_u64_be(
            block_number.wrapping_mul(0x9e37_79b9),
        ))
    }

    fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
        Ok(ChainConfig::default())
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
        Ok(self
            .accounts
            .values()
            .find(|account| account.info.code_hash == code_hash)
            .map(|account| account.code.clone())
            .unwrap_or_default())
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
        let length = self
            .accounts
            .values()
            .find(|account| account.info.code_hash == code_hash)
            .map_or(0, |account| account.code.len() as u64);
        Ok(CodeMetadata { length })
    }
}

/// Everything a run leaves behind that the two dispatches must agree on.
#[derive(Debug, PartialEq)]
struct Outcome {
    result: String,
    gas_used: u64,
    gas_spent: u64,
    gas_refunded: u64,
    state_gas_used: u64,
    output: Bytes,
    logs: Vec<Log>,
    stack: Vec<U256>,
    memory: Vec<u8>,
    pc: usize,
    gas_left: i64,
    updates: Vec<AccountUpdate>,
}

#[derive(Clone, Debug)]
struct Case {
    code: Vec<u8>,
    callee: Vec<u8>,
    calldata: Vec<u8>,
    fork: Fork,
    gas_limit: u64,
}

impl Case {
    fn new(code: Vec<u8>, fork: Fork) -> Self {
        Self {
            code,
            callee: callee_returning_gas(),
            calldata: vec![0x11; 40],
            fork,
            gas_limit: 1_000_000,
        }
    }
}

fn address(n: u64) -> Address {
    Address::from_low_u64_be(n)
}

fn run(case: &Case, analyzed: bool) -> Outcome {
    let storage: FxHashMap<H256, U256> = (0..4u64)
        .map(|slot| (H256::from_low_u64_be(slot), U256::from(slot * 7 + 1)))
        .collect();
    let mut store = Store::default();
    store.accounts.insert(
        address(CONTRACT),
        Account::new(
            U256::from(1_000_000),
            Code::from_bytecode(Bytes::from(case.code.clone()), &NativeCrypto),
            1,
            storage.clone(),
        ),
    );
    store.accounts.insert(
        address(CALLEE),
        Account::new(
            U256::zero(),
            Code::from_bytecode(Bytes::from(case.callee.clone()), &NativeCrypto),
            1,
            storage,
        ),
    );
    store.accounts.insert(
        address(SENDER),
        Account::new(U256::MAX >> 8, Code::default(), 0, FxHashMap::default()),
    );
    let mut db = GeneralizedDatabase::new(Arc::new(store));
    let env = Environment {
        origin: address(SENDER),
        gas_limit: case.gas_limit,
        block_gas_limit: 60_000_000,
        config: EVMConfig::new(case.fork, EVMConfig::canonical_values(case.fork)),
        chain_id: U256::one(),
        block_number: 1000,
        timestamp: 1_700_000_000,
        coinbase: address(0xC014),
        disable_balance_check: true,
        disable_nonce_check: true,
        ..Default::default()
    };
    let tx = Transaction::LegacyTransaction(LegacyTransaction {
        gas: case.gas_limit,
        to: TxKind::Call(address(CONTRACT)),
        data: Bytes::from(case.calldata.clone()),
        ..Default::default()
    });
    let mut vm = VM::new(
        env,
        &mut db,
        &tx,
        LevmCallTracer::disabled(),
        VMType::L1,
        &NativeCrypto,
        None,
    )
    .expect("vm");
    vm.analyzed_dispatch = analyzed;
    let report = vm.execute();
    let frame = &vm.current_call_frame;
    let stack = frame
        .stack
        .values
        .get(frame.stack.offset..)
        .map(<[U256]>::to_vec)
        .unwrap_or_default();
    let memory = frame.memory.live_bytes();
    let (pc, gas_left) = (frame.pc, frame.gas_remaining);
    drop(vm);
    let mut updates = db.get_state_transitions().unwrap_or_default();
    updates.sort_by_key(|update| update.address);
    match report {
        Ok(report) => Outcome {
            result: format!("{:?}", report.result),
            gas_used: report.gas_used,
            gas_spent: report.gas_spent,
            gas_refunded: report.gas_refunded,
            state_gas_used: report.state_gas_used,
            output: report.output,
            logs: report.logs,
            stack,
            memory,
            pc,
            gas_left,
            updates,
        },
        Err(error) => Outcome {
            result: format!("Err({error:?})"),
            gas_used: 0,
            gas_spent: 0,
            gas_refunded: 0,
            state_gas_used: 0,
            output: Bytes::new(),
            logs: Vec::new(),
            stack,
            memory,
            pc,
            gas_left,
            updates,
        },
    }
}

/// Runs `case` on both dispatches; the opcode-table outcome when they agree.
fn check(case: &Case) -> Outcome {
    let classic = run(case, false);
    let blocks = run(case, true);
    if std::env::var_os("BLOCK_DIFFTEST_VERBOSE").is_some() {
        eprintln!(
            "{:?} gas {}: {} used {} output {} stack {}",
            case.fork,
            case.gas_limit,
            classic.result,
            classic.gas_used,
            classic.output.len(),
            classic.stack.len()
        );
    }
    assert_eq!(
        classic,
        blocks,
        "block dispatch diverges\nfork {:?}, gas limit {}\ncode {}\ncallee {}\ncalldata {}",
        case.fork,
        case.gas_limit,
        hex(&case.code),
        hex(&case.callee),
        hex(&case.calldata),
    );
    classic
}

/// Checks `case` at every gas limit from the intrinsic cost up to what it needs.
fn sweep(case: &Case) {
    sweep_last(case, u64::MAX);
}

/// Checks `case` at every gas limit in the last `window` gas below what it needs. A program
/// that halts uses all the gas it gets, so its sweep stops once 64 limits in a row end the way
/// the full run does: past that point more gas changes nothing but the gas burned.
fn sweep_last(case: &Case, window: u64) {
    let full = check(case);
    let needed = (full.gas_used + full.gas_refunded + 8).min(case.gas_limit);
    let lowest = needed.saturating_sub(window).max(21_000);
    let mut same = 0;
    for gas_limit in lowest..=needed {
        let outcome = check(&Case {
            gas_limit,
            ..case.clone()
        });
        if outcome.result == full.result {
            same += 1;
            if same == 64 {
                break;
            }
        } else {
            same = 0;
        }
    }
}

fn sweep_all_forks(code: &[u8]) {
    for fork in FORKS {
        sweep(&Case::new(code.to_vec(), fork));
    }
}

fn check_all_forks(code: &[u8]) {
    for fork in FORKS {
        check(&Case::new(code.to_vec(), fork));
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

// ---------------------------------------------------------------- program building

mod op {
    pub const STOP: u8 = 0x00;
    pub const ADD: u8 = 0x01;
    pub const MUL: u8 = 0x02;
    pub const SUB: u8 = 0x03;
    pub const LT: u8 = 0x10;
    pub const ISZERO: u8 = 0x15;
    pub const KECCAK256: u8 = 0x20;
    pub const CALLDATALOAD: u8 = 0x35;
    pub const RETURNDATASIZE: u8 = 0x3D;
    pub const RETURNDATACOPY: u8 = 0x3E;
    pub const POP: u8 = 0x50;
    pub const MLOAD: u8 = 0x51;
    pub const MSTORE: u8 = 0x52;
    pub const SLOAD: u8 = 0x54;
    pub const SSTORE: u8 = 0x55;
    pub const JUMP: u8 = 0x56;
    pub const JUMPI: u8 = 0x57;
    pub const GAS: u8 = 0x5A;
    pub const JUMPDEST: u8 = 0x5B;
    pub const PUSH0: u8 = 0x5F;
    pub const PUSH1: u8 = 0x60;
    pub const PUSH2: u8 = 0x61;
    pub const PUSH32: u8 = 0x7F;
    pub const DUP1: u8 = 0x80;
    pub const SWAP1: u8 = 0x90;
    pub const LOG1: u8 = 0xA1;
    pub const CREATE: u8 = 0xF0;
    pub const CALL: u8 = 0xF1;
    pub const RETURN: u8 = 0xF3;
    pub const REVERT: u8 = 0xFD;
    pub const INVALID: u8 = 0xFE;
}

#[derive(Default)]
struct Asm {
    code: Vec<u8>,
    /// (position of a PUSH2 immediate, label index) pairs patched by `finish`.
    fixups: Vec<(usize, usize)>,
    labels: Vec<usize>,
}

impl Asm {
    fn op(&mut self, op: u8) -> &mut Self {
        self.code.push(op);
        self
    }

    fn ops(&mut self, ops: &[u8]) -> &mut Self {
        self.code.extend_from_slice(ops);
        self
    }

    /// The shortest PUSH1..PUSH32 of `value` (not PUSH0, so the programs also run before
    /// Shanghai, where the block dispatch is off).
    fn push(&mut self, value: U256) -> &mut Self {
        let bytes = value.to_big_endian();
        let skip = bytes.iter().take_while(|byte| **byte == 0).count().min(31);
        self.op(op::PUSH1 + (31 - skip) as u8);
        self.ops(&bytes[skip..])
    }

    fn push_u64(&mut self, value: u64) -> &mut Self {
        self.push(U256::from(value))
    }

    fn new_label(&mut self) -> usize {
        self.labels.push(usize::MAX);
        self.labels.len() - 1
    }

    fn mark(&mut self, label: usize) -> &mut Self {
        self.labels[label] = self.code.len();
        self.op(op::JUMPDEST)
    }

    fn push_label(&mut self, label: usize) -> &mut Self {
        self.op(op::PUSH2);
        self.fixups.push((self.code.len(), label));
        self.ops(&[0, 0])
    }

    /// Stores the top of the stack in memory word `slot`.
    fn store_word(&mut self, slot: u64) -> &mut Self {
        self.push_u64(slot * 32).op(op::MSTORE)
    }

    /// RETURNs memory words `0..words`.
    fn return_words(&mut self, words: u64) -> &mut Self {
        self.push_u64(words * 32).push_u64(0).op(op::RETURN)
    }

    fn finish(mut self) -> Vec<u8> {
        for (at, label) in std::mem::take(&mut self.fixups) {
            let target = self.labels[label];
            let target = u16::try_from(target).unwrap_or(u16::MAX).to_be_bytes();
            self.code[at..at + 2].copy_from_slice(&target);
        }
        self.code
    }
}

/// A callee that returns the gas it had left after a few opcodes.
fn callee_returning_gas() -> Vec<u8> {
    let mut asm = Asm::default();
    asm.push_u64(3).push_u64(4).op(op::ADD).op(op::POP);
    asm.op(op::GAS).store_word(0).return_words(1);
    asm.finish()
}

// ---------------------------------------------------------------- deterministic cases

#[test]
fn out_of_gas_at_every_opcode_of_straight_line_code() {
    let mut asm = Asm::default();
    asm.push_u64(1).push_u64(2).op(op::ADD);
    asm.push_u64(3)
        .op(op::MUL)
        .op(op::DUP1)
        .op(op::SWAP1)
        .op(op::SUB);
    asm.push(U256::MAX).op(op::ISZERO).op(op::ADD);
    asm.op(op::GAS).op(op::ADD).store_word(0);
    asm.push_u64(5).push_u64(6).op(op::LT).store_word(1);
    asm.return_words(2);
    sweep_all_forks(&asm.finish());
}

#[test]
fn out_of_gas_across_blocks_jumps_and_loops() {
    let mut asm = Asm::default();
    let (body, done, skip) = (asm.new_label(), asm.new_label(), asm.new_label());
    // A counter in memory word 0, a loop of 5 iterations with a static backward JUMPI.
    asm.push_u64(5).store_word(0);
    asm.push_label(skip).op(op::JUMP);
    asm.op(op::INVALID);
    asm.mark(skip).push_u64(9).op(op::POP);
    asm.mark(body);
    asm.push_u64(0)
        .op(op::MLOAD)
        .push_u64(1)
        .op(op::SWAP1)
        .op(op::SUB);
    asm.op(op::DUP1).store_word(0);
    asm.op(op::ISZERO).push_label(done).op(op::JUMPI);
    asm.op(op::GAS).op(op::POP).push_label(body).op(op::JUMP);
    asm.mark(done).op(op::GAS).store_word(1).return_words(2);
    sweep_all_forks(&asm.finish());
}

#[test]
fn out_of_gas_around_dynamic_gas_opcodes() {
    let mut asm = Asm::default();
    // Memory expansion, KECCAK256, SLOAD/SSTORE (cold, warm, refunds), LOG.
    asm.push_u64(7).push_u64(200).op(op::MSTORE);
    asm.push_u64(64).push_u64(0).op(op::KECCAK256).store_word(1);
    asm.push_u64(1).op(op::SLOAD).push_u64(2).op(op::SSTORE);
    asm.push_u64(0).push_u64(3).op(op::SSTORE);
    asm.push_u64(9).push_u64(9).op(op::SSTORE);
    asm.push_u64(0xAB).push_u64(32).push_u64(0).op(op::LOG1);
    asm.push_u64(0).op(op::CALLDATALOAD).store_word(2);
    asm.op(op::GAS).store_word(3).return_words(4);
    sweep_all_forks(&asm.finish());
}

#[test]
fn sstore_sentry_sees_exact_gas() {
    // A cheap block before and after the SSTORE: the sentry must see the gas the opcode
    // table gives it, not what is left after the next block's charge.
    let mut asm = Asm::default();
    asm.push_u64(1).push_u64(2).op(op::ADD).op(op::POP);
    asm.push_u64(42).push_u64(5).op(op::SSTORE);
    asm.push_u64(1).push_u64(2).op(op::ADD).op(op::POP);
    asm.push_u64(43).push_u64(6).op(op::SSTORE);
    asm.op(op::STOP);
    sweep_all_forks(&asm.finish());
}

#[test]
fn call_forwards_exactly_63_64ths() {
    let mut asm = Asm::default();
    // CALL(gas = GAS, callee, 0, 0, 0, 0, 0), then return what the callee returned (its
    // gas left) and our own GAS.
    asm.push_u64(0)
        .push_u64(0)
        .push_u64(0)
        .push_u64(0)
        .push_u64(0);
    asm.push_u64(CALLEE).op(op::GAS).op(op::CALL).op(op::POP);
    asm.op(op::RETURNDATASIZE)
        .push_u64(0)
        .push_u64(0)
        .op(op::RETURNDATACOPY);
    asm.push_u64(1).push_u64(2).op(op::ADD).op(op::POP);
    asm.op(op::GAS).store_word(1).return_words(2);
    let code = asm.finish();
    sweep_all_forks(&code);
    // A fixed request above what is left, and one below it.
    for request in [1_000_000u64, 3_000] {
        let mut asm = Asm::default();
        asm.push_u64(0)
            .push_u64(0)
            .push_u64(0)
            .push_u64(0)
            .push_u64(0);
        asm.push_u64(CALLEE)
            .push_u64(request)
            .op(op::CALL)
            .store_word(2);
        asm.op(op::RETURNDATASIZE)
            .push_u64(0)
            .push_u64(0)
            .op(op::RETURNDATACOPY);
        asm.op(op::GAS).store_word(1).return_words(3);
        sweep_all_forks(&asm.finish());
    }
}

#[test]
fn stack_bounds_at_block_boundaries() {
    // A block needing `need` items entered with `have` items, for have = need - 1 ..= need + 1.
    for need in 1..=17usize {
        for have in need.saturating_sub(1)..=need + 1 {
            let mut asm = Asm::default();
            let target = asm.new_label();
            for i in 0..have {
                asm.push_u64(i as u64 + 1);
            }
            asm.push_label(target).op(op::JUMP);
            asm.mark(target);
            // DUPn / SWAPn reach `need` deep; ADD chains consume.
            if need <= 16 {
                asm.op(op::DUP1 + (need - 1) as u8);
            } else {
                asm.op(op::SWAP1 + (need - 2) as u8);
            }
            asm.op(op::GAS).store_word(0).return_words(1);
            check_all_forks(&asm.finish());
        }
    }
    // Overflow: fill the stack with 1020 items, then a block pushing 3 to 6 more: the
    // stack ends exactly full, or one or two items past the limit.
    for extra in 3..=6u64 {
        let mut asm = Asm::default();
        let (top, fill) = (asm.new_label(), asm.new_label());
        // 340 iterations of a loop pushing 3 items, with a counter in memory.
        asm.push_u64(340).store_word(0);
        asm.mark(fill);
        asm.push_u64(1).push_u64(2).push_u64(3);
        asm.push_u64(0)
            .op(op::MLOAD)
            .push_u64(1)
            .op(op::SWAP1)
            .op(op::SUB);
        asm.op(op::DUP1).store_word(0);
        asm.push_label(fill).op(op::JUMPI);
        asm.push_label(top).op(op::JUMP);
        asm.mark(top);
        for _ in 0..extra {
            asm.op(op::PUSH0);
        }
        asm.op(op::GAS).op(op::STOP);
        let code = asm.finish();
        for fork in FORKS {
            sweep_last(
                &Case {
                    gas_limit: 200_000,
                    ..Case::new(code.clone(), fork)
                },
                300,
            );
        }
    }
}

#[test]
fn invalid_and_conditional_jumps() {
    let targets: [U256; 7] = [
        U256::from(1),        // a PUSH immediate below
        U256::from(3),        // a non-JUMPDEST opcode
        U256::from(0x40),     // past the code
        U256::from(u64::MAX), // does not fit a pc
        U256::MAX,            // nor this
        U256::one() << 64,    // nor this
        U256::from(0x5B),     // a JUMPDEST byte inside PUSH data (built below)
    ];
    for target in targets {
        for conditional in [None, Some(0u64), Some(1), Some(u64::MAX)] {
            let mut asm = Asm::default();
            // A JUMPDEST byte inside a PUSH immediate, so it is no jump destination.
            asm.ops(&[op::PUSH1, op::JUMPDEST, op::POP]);
            asm.push_u64(1).push_u64(2).op(op::ADD);
            if let Some(condition) = conditional {
                asm.push_u64(condition);
                asm.push(target).op(op::JUMPI);
            } else {
                asm.push(target).op(op::JUMP);
            }
            asm.op(op::GAS).store_word(0).return_words(1);
            sweep_all_forks(&asm.finish());
        }
    }
    // A JUMPDEST reachable both by falling through and by jumping.
    let mut asm = Asm::default();
    let (shared, end) = (asm.new_label(), asm.new_label());
    asm.push_u64(0)
        .op(op::CALLDATALOAD)
        .push_label(shared)
        .op(op::JUMPI);
    asm.push_u64(1).op(op::POP);
    asm.mark(shared).op(op::GAS).store_word(0);
    asm.push_label(end).push_u64(1).op(op::JUMPI);
    asm.op(op::INVALID);
    asm.mark(end).return_words(1);
    let code = asm.finish();
    for calldata in [vec![0u8; 32], vec![1u8; 32]] {
        for fork in FORKS {
            sweep(&Case {
                calldata: calldata.clone(),
                ..Case::new(code.clone(), fork)
            });
        }
    }
}

#[test]
fn truncated_push_at_the_end_of_the_code() {
    for (push, given) in [
        (op::PUSH32, 3usize),
        (op::PUSH2, 1),
        (op::PUSH1, 0),
        (0x67, 5),
    ] {
        let mut asm = Asm::default();
        asm.push_u64(1).push_u64(2).op(op::ADD);
        asm.op(push);
        asm.ops(&vec![0xAB; given]);
        sweep_all_forks(&asm.finish());
    }
}

#[test]
fn eip8024_immediates_and_jumps_into_them() {
    // DUPN / SWAPN / EXCHANGE with accepted and rejected immediates, after enough items
    // for the deepest reach, then a jump to the byte after the opcode.
    for opcode in [0xE6u8, 0xE7, 0xE8] {
        for immediate in [0x00u8, 0x01, 0x52, 0x5A, 0x5B, 0x7F, 0x80, 0xFF] {
            let mut asm = Asm::default();
            for i in 0..240u64 {
                asm.push_u64(i);
            }
            let at = asm.code.len();
            asm.ops(&[opcode, immediate]);
            asm.op(op::GAS).store_word(0);
            asm.push_u64(at as u64 + 1).op(op::JUMP);
            asm.op(op::GAS).store_word(1).return_words(2);
            check_all_forks(&asm.finish());
        }
    }
}

#[test]
fn create_runs_initcode_and_its_calls() {
    // Initcode that calls the callee, then deploys a runtime that returns GAS.
    let mut initcode = Asm::default();
    initcode
        .push_u64(0)
        .push_u64(0)
        .push_u64(0)
        .push_u64(0)
        .push_u64(0);
    initcode
        .push_u64(CALLEE)
        .op(op::GAS)
        .op(op::CALL)
        .op(op::POP);
    let runtime = callee_returning_gas();
    for (i, byte) in runtime.iter().enumerate() {
        initcode
            .push_u64(u64::from(*byte))
            .push_u64(i as u64)
            .op(0x53); // MSTORE8
    }
    initcode
        .push_u64(runtime.len() as u64)
        .push_u64(0)
        .op(op::RETURN);
    let initcode = initcode.finish();

    let mut asm = Asm::default();
    for (i, chunk) in initcode.chunks(32).enumerate() {
        let mut word = [0u8; 32];
        word[..chunk.len()].copy_from_slice(chunk);
        asm.push(U256::from_big_endian(&word)).store_word(i as u64);
    }
    asm.push_u64(initcode.len() as u64)
        .push_u64(0)
        .push_u64(0)
        .op(op::CREATE);
    // Call the new contract twice: its second run uses the analysis of the first.
    for _ in 0..2 {
        asm.push_u64(0)
            .push_u64(0)
            .push_u64(0)
            .push_u64(0)
            .push_u64(0);
        asm.op(op::DUP1 + 5).op(op::GAS).op(op::CALL).op(op::POP);
    }
    asm.op(op::RETURNDATASIZE)
        .push_u64(0)
        .push_u64(0)
        .op(op::RETURNDATACOPY);
    asm.return_words(1);
    let code = asm.finish();
    for fork in FORKS {
        let full = check(&Case::new(code.clone(), fork));
        // A few limits around where the deployment runs out.
        for gas_limit in (full.gas_used.saturating_sub(40_000)..=full.gas_used).step_by(997) {
            check(&Case {
                gas_limit,
                ..Case::new(code.clone(), fork)
            });
        }
    }
}

#[test]
fn memory_words_inside_and_past_the_memory() {
    // Offsets right at, just inside and just past the memory's end, unaligned ones, and ones
    // too large for any memory, read and written as memory grows.
    let mut asm = Asm::default();
    asm.push_u64(0xAA).push_u64(64).op(op::MSTORE);
    for offset in [0u64, 1, 31, 32, 33, 63, 64, 65, 95, 96, 200, 4096] {
        asm.push_u64(offset).op(op::MLOAD).op(op::POP);
        asm.push_u64(offset + 7).push_u64(offset).op(op::MSTORE);
        asm.push_u64(offset)
            .op(op::MLOAD)
            .store_word(offset / 32 + 1);
    }
    asm.op(op::GAS).store_word(0).return_words(4);
    let code = asm.finish();
    sweep_all_forks(&code);
    for offset in [U256::from(u64::MAX), U256::one() << 64, U256::MAX] {
        for op_byte in [op::MLOAD, op::MSTORE] {
            let mut asm = Asm::default();
            asm.push_u64(1).push(offset).op(op_byte);
            asm.op(op::GAS).store_word(0).return_words(1);
            check_all_forks(&asm.finish());
        }
    }
}

#[test]
fn constant_jumps_to_valid_and_invalid_destinations() {
    // PUSH1/PUSH2 + JUMP/JUMPI to a JUMPDEST, to a JUMPDEST byte inside PUSH data, past the
    // code, and to a JUMPDEST reached with too few or too many items for its block.
    for (push, jumpi) in [
        (op::PUSH1, false),
        (op::PUSH2, false),
        (op::PUSH1, true),
        (op::PUSH2, true),
    ] {
        for destination in 0..48u16 {
            let mut asm = Asm::default();
            // pc 0..=2: a JUMPDEST byte inside a PUSH immediate.
            asm.ops(&[op::PUSH1, op::JUMPDEST, op::POP]);
            asm.push_u64(1).push_u64(2);
            if jumpi {
                asm.push_u64(1);
            }
            asm.op(push);
            if push == op::PUSH2 {
                asm.ops(&destination.to_be_bytes());
            } else {
                asm.op(destination as u8);
            }
            asm.op(if jumpi { op::JUMPI } else { op::JUMP });
            // Destinations past here: JUMPDESTs needing 1, 2 and 3 items.
            asm.op(op::JUMPDEST)
                .op(op::ADD)
                .op(op::GAS)
                .store_word(0)
                .return_words(1);
            asm.op(op::JUMPDEST)
                .op(op::ADD)
                .op(op::ADD)
                .op(op::GAS)
                .store_word(0);
            asm.return_words(1);
            asm.op(op::JUMPDEST)
                .op(op::POP)
                .op(op::GAS)
                .store_word(0)
                .return_words(1);
            sweep_all_forks(&asm.finish());
        }
    }
}

#[test]
fn constant_jumps_only_when_the_push_is_the_operand() {
    // PUSH of a valid destination, then something that replaces or moves the top of the
    // stack, then the jump: the jump must go where the stack says, not to the constant.
    let middles: [&[u8]; 12] = [
        &[op::GAS],
        &[op::SLOAD],
        &[0x31], // BALANCE
        &[0x40], // BLOCKHASH
        &[0x5C], // TLOAD
        &[0x1E], // CLZ
        &[op::MLOAD],
        &[op::ISZERO],
        &[op::CALLDATALOAD],
        &[op::DUP1, op::POP],
        &[op::PUSH1, 0, op::SWAP1],     // the constant goes one deeper
        &[op::GAS, op::SWAP1, op::POP], // the constant replaced by GAS
    ];
    for middle in middles {
        for conditional in [false, true] {
            let mut asm = Asm::default();
            let (pushed, other) = (asm.new_label(), asm.new_label());
            if conditional {
                asm.push_u64(1);
            }
            asm.push_label(pushed).ops(middle);
            asm.op(if conditional { op::JUMPI } else { op::JUMP });
            asm.op(op::GAS).store_word(0).return_words(1);
            asm.mark(pushed)
                .push_u64(0xAA)
                .store_word(0)
                .return_words(1);
            asm.mark(other).push_u64(0xBB).store_word(0).return_words(1);
            sweep_all_forks(&asm.finish());
        }
    }
    // Two constants, swapped: the jump takes the first.
    for conditional in [false, true] {
        let mut asm = Asm::default();
        let (first, second) = (asm.new_label(), asm.new_label());
        if conditional {
            asm.push_u64(1);
        }
        asm.push_label(first).push_label(second).op(op::SWAP1);
        asm.op(if conditional { op::JUMPI } else { op::JUMP });
        asm.op(op::INVALID);
        asm.mark(first).push_u64(0xAA).store_word(0).return_words(1);
        asm.mark(second)
            .push_u64(0xBB)
            .store_word(0)
            .return_words(1);
        sweep_all_forks(&asm.finish());
    }
}

// ---------------------------------------------------------------- inline opcode semantics

/// Operands at the edges the implementations branch on.
fn edge_values() -> Vec<U256> {
    let mut values = vec![
        U256::zero(),
        U256::one(),
        U256::from(2),
        U256::from(31),
        U256::from(32),
        U256::from(255),
        U256::from(256),
        U256::MAX,
        U256::MAX - 1,
        U256::one() << 255,
        (U256::one() << 255) - 1,
        U256::from(u64::MAX),
        U256::one() << 64,
        U256::one() << 128,
    ];
    let mut rng = Rng(7);
    for _ in 0..6 {
        values.push(rng.word());
    }
    values
}

const INLINE_BINARY: [u8; 19] = [
    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x0B, 0x10, 0x11, 0x12, 0x13, 0x14, 0x16, 0x17, 0x18,
    0x1A, 0x1B, 0x1C,
];

#[test]
fn inline_opcodes_compute_what_their_handlers_compute() {
    let values = edge_values();
    let mut ops: Vec<u8> = INLINE_BINARY.to_vec();
    ops.push(0x1D); // SAR
    for op_byte in ops {
        let mut asm = Asm::default();
        let mut slot = 0;
        for a in &values {
            for b in &values {
                asm.push(*b).push(*a).op(op_byte).store_word(slot);
                slot += 1;
            }
        }
        asm.return_words(slot);
        check_all_forks(&asm.finish());
    }
    // Unary and ternary opcodes.
    for op_byte in [0x15u8, 0x19] {
        let mut asm = Asm::default();
        for (slot, a) in values.iter().enumerate() {
            asm.push(*a).op(op_byte).store_word(slot as u64);
        }
        asm.return_words(values.len() as u64);
        check_all_forks(&asm.finish());
    }
    for op_byte in [0x08u8, 0x09] {
        let mut asm = Asm::default();
        let mut slot = 0;
        for a in values.iter().step_by(2) {
            for b in values.iter().step_by(3) {
                for m in &values {
                    asm.push(*m).push(*b).push(*a).op(op_byte).store_word(slot);
                    slot += 1;
                }
            }
        }
        asm.return_words(slot);
        check_all_forks(&asm.finish());
    }
    // Frame reads, PC, MSIZE, PUSH widths, DUP and SWAP depths.
    let mut asm = Asm::default();
    for op_byte in [0x30u8, 0x33, 0x34, 0x36, 0x38, 0x3D, 0x58, 0x59] {
        asm.op(op_byte);
    }
    for offset in [0u64, 1, 8, 31, 32, 39, 40, 1000, u64::MAX] {
        asm.push_u64(offset).op(op::CALLDATALOAD);
    }
    for n in 1..=32u8 {
        asm.op(op::PUSH0 + n);
        asm.ops(
            &(0..n)
                .map(|i| i.wrapping_mul(37).wrapping_add(n))
                .collect::<Vec<_>>(),
        );
    }
    for n in 0..16u8 {
        asm.op(op::DUP1 + n).op(op::SWAP1 + n);
    }
    for slot in 0..40u64 {
        asm.store_word(slot);
    }
    asm.return_words(40);
    check_all_forks(&asm.finish());
}

// ---------------------------------------------------------------- random programs

/// xorshift64*.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    fn word(&mut self) -> U256 {
        let limbs = [self.next(), self.next(), self.next(), self.next()];
        let bits = self.below(257) as usize;
        let value = U256(limbs);
        if bits == 256 {
            value
        } else {
            value & ((U256::one() << bits) - 1)
        }
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize]
    }
}

/// Opcodes the random programs draw from, besides PUSHes and control flow.
const RANDOM_OPS: &[u8] = &[
    // Inline.
    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0B, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15,
    0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B, 0x1C, 0x1D, 0x30, 0x33, 0x34, 0x35, 0x36, 0x38, 0x3D, 0x50,
    0x58, 0x59, 0x80, 0x81, 0x82, 0x83, 0x8F, 0x90, 0x91, 0x92, 0x9F,
    // On the opcode table: dynamic gas, gas reads, state, fork-gated, invalid.
    0x0A, 0x1E, 0x20, 0x31, 0x32, 0x37, 0x39, 0x3A, 0x3B, 0x3E, 0x3F, 0x40, 0x41, 0x42, 0x43, 0x44,
    0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x4B, 0x51, 0x52, 0x53, 0x54, 0x55, 0x5A, 0x5C, 0x5D, 0x5E,
    0xA0, 0xA1, 0xFE, 0x0C, 0xEF,
];

/// A random program of `blocks` labeled blocks with random bodies and endings.
fn random_program(rng: &mut Rng, blocks: usize) -> Vec<u8> {
    let mut asm = Asm::default();
    let labels: Vec<usize> = (0..blocks).map(|_| asm.new_label()).collect();
    // Some items to work on, small and large.
    for _ in 0..rng.below(12) {
        if rng.chance(70) {
            asm.push_u64(rng.below(64));
        } else {
            asm.push(rng.word());
        }
    }
    for &label in &labels {
        if rng.chance(85) {
            asm.mark(label);
        } else {
            // A label without a JUMPDEST: jumping to it is invalid.
            asm.labels[label] = asm.code.len();
        }
        for _ in 0..rng.below(14) {
            match rng.below(10) {
                0..=3 => {
                    if rng.chance(10) {
                        asm.op(op::PUSH0);
                        continue;
                    }
                    let value = if rng.chance(75) {
                        U256::from(rng.below(96))
                    } else {
                        rng.word()
                    };
                    asm.push(value);
                }
                4..=8 => {
                    asm.op(rng.pick(RANDOM_OPS));
                }
                _ => match rng.below(6) {
                    0 => {
                        // MSTORE/MLOAD, mostly inside memory, sometimes far out.
                        let offset = if rng.chance(80) {
                            rng.below(128)
                        } else {
                            rng.below(1 << 20)
                        };
                        asm.push(rng.word()).push_u64(offset).op(op::MSTORE);
                        asm.push_u64(offset).op(op::MLOAD);
                    }
                    1 => {
                        // CALL the callee with a random gas request.
                        asm.push_u64(32)
                            .push_u64(0)
                            .push_u64(0)
                            .push_u64(0)
                            .push_u64(0);
                        asm.push_u64(CALLEE);
                        if rng.chance(50) {
                            asm.op(op::GAS);
                        } else {
                            asm.push_u64(rng.below(60_000));
                        }
                        asm.op(op::CALL);
                    }
                    2 => {
                        asm.push_u64(rng.below(8)).op(op::SLOAD);
                        asm.push_u64(rng.below(3))
                            .push_u64(rng.below(8))
                            .op(op::SSTORE);
                    }
                    3 => {
                        // An EIP-8024 opcode with a random immediate.
                        asm.ops(&[0xE6 + rng.below(3) as u8, rng.next() as u8]);
                    }
                    4 => {
                        asm.op(rng.next() as u8);
                    }
                    _ => {
                        asm.op(op::GAS);
                    }
                },
            }
        }
        // The block's ending.
        match rng.below(12) {
            0..=2 => {
                let target = rng.pick(&labels);
                asm.push_label(target).op(op::JUMP);
            }
            3..=5 => {
                let target = rng.pick(&labels);
                if rng.chance(50) {
                    asm.push_u64(rng.below(2));
                } else {
                    asm.op(op::DUP1);
                }
                asm.push_label(target).op(op::JUMPI);
            }
            6 => {
                // A dynamic jump: a label plus zero, or somewhere arbitrary.
                let target = rng.pick(&labels);
                asm.push_label(target).push_u64(rng.below(2)).op(op::ADD);
                asm.op(op::JUMP);
            }
            7 if rng.chance(50) => {
                // A label pushed, then any opcode, then the jump: the jump's operand is
                // whatever that opcode left on top.
                let target = rng.pick(&labels);
                if rng.chance(50) {
                    asm.push_u64(1);
                    asm.push_label(target)
                        .op(rng.pick(RANDOM_OPS))
                        .op(op::JUMPI);
                } else {
                    asm.push_label(target).op(rng.pick(RANDOM_OPS)).op(op::JUMP);
                }
            }
            7 => {
                asm.op(op::GAS).store_word(0).return_words(1);
            }
            8 => {
                asm.push_u64(rng.below(64)).push_u64(0).op(op::REVERT);
            }
            9 => {
                asm.op(op::STOP);
            }
            _ => {}
        }
    }
    if rng.chance(20) {
        // End on a truncated PUSH.
        asm.op(op::PUSH1 + rng.below(32) as u8);
    }
    asm.finish()
}

/// Inline opcodes as (opcode, inputs, outputs), for programs that keep their stack valid.
const TAME_INLINE: &[(u8, i64, i64)] = &[
    (0x01, 2, 1),
    (0x02, 2, 1),
    (0x03, 2, 1),
    (0x04, 2, 1),
    (0x05, 2, 1),
    (0x06, 2, 1),
    (0x07, 2, 1),
    (0x08, 3, 1),
    (0x09, 3, 1),
    (0x0B, 2, 1),
    (0x10, 2, 1),
    (0x11, 2, 1),
    (0x12, 2, 1),
    (0x13, 2, 1),
    (0x14, 2, 1),
    (0x15, 1, 1),
    (0x16, 2, 1),
    (0x17, 2, 1),
    (0x18, 2, 1),
    (0x19, 1, 1),
    (0x1A, 2, 1),
    (0x1B, 2, 1),
    (0x1C, 2, 1),
    (0x1D, 2, 1),
    (0x30, 0, 1),
    (0x33, 0, 1),
    (0x34, 0, 1),
    (0x35, 1, 1),
    (0x36, 0, 1),
    (0x38, 0, 1),
    (0x3D, 0, 1),
    (0x50, 1, 0),
    (0x58, 0, 1),
    (0x59, 0, 1),
    (0x5F, 0, 1),
    (0x80, 1, 2),
    (0x81, 2, 3),
    (0x84, 5, 6),
    (0x87, 8, 9),
    (0x90, 2, 2),
    (0x91, 3, 3),
    (0x95, 7, 7),
    (0x97, 9, 9),
];

/// A random program whose blocks are stack-neutral and whose opcodes get valid operands, so
/// it runs long: through loops until a GAS-based condition lets it out, or until it runs out
/// of gas. Every block starts with the same 10 items below it.
fn tame_program(rng: &mut Rng, blocks: usize) -> Vec<u8> {
    const BASE: i64 = 10;
    let mut asm = Asm::default();
    let labels: Vec<usize> = (0..blocks).map(|_| asm.new_label()).collect();
    for _ in 0..BASE {
        asm.push_u64(rng.below(40));
    }
    for (position, &label) in labels.iter().enumerate() {
        asm.mark(label);
        // Height relative to the block's entry.
        let mut height = 0i64;
        for _ in 0..rng.below(24) {
            match rng.below(12) {
                0..=2 if height < 12 => {
                    let value = if rng.chance(80) {
                        U256::from(rng.below(96))
                    } else {
                        rng.word()
                    };
                    asm.push(value);
                    height += 1;
                }
                3..=7 => {
                    let (op_byte, inputs, outputs) = rng.pick(TAME_INLINE);
                    if inputs <= BASE + height && height + outputs - inputs < 14 {
                        asm.op(op_byte);
                        height += outputs - inputs;
                    }
                }
                8 => {
                    let offset = rng.below(160);
                    asm.push_u64(offset).op(op::MLOAD).op(op::POP);
                    asm.push(rng.word()).push_u64(rng.below(160)).op(op::MSTORE);
                }
                9 => match rng.below(5) {
                    0 => {
                        asm.push_u64(rng.below(6)).op(op::SLOAD);
                        asm.push_u64(rng.below(6)).op(op::SSTORE);
                    }
                    1 => {
                        asm.push_u64(rng.below(64))
                            .push_u64(rng.below(64))
                            .op(op::KECCAK256);
                        asm.op(op::POP);
                    }
                    2 => {
                        asm.push_u64(rng.below(40)).push_u64(rng.below(64)).op(0xA0);
                    }
                    3 => {
                        asm.push_u64(rng.below(3))
                            .push_u64(rng.below(4))
                            .op(0x0A)
                            .op(op::POP);
                    }
                    _ => {
                        asm.op(op::GAS).op(op::POP);
                    }
                },
                10 => {
                    asm.push_u64(32)
                        .push_u64(rng.below(64))
                        .push_u64(0)
                        .push_u64(0);
                    asm.push_u64(0).push_u64(CALLEE);
                    if rng.chance(50) {
                        asm.op(op::GAS);
                    } else {
                        asm.push_u64(rng.below(40_000));
                    }
                    asm.op(op::CALL).op(op::POP);
                }
                _ => {}
            }
        }
        while height > 0 {
            asm.op(op::POP);
            height -= 1;
        }
        while height < 0 {
            asm.push_u64(rng.below(8));
            height += 1;
        }
        let target = rng.pick(&labels);
        match rng.below(8) {
            0 | 1 => {
                // Loop while plenty of gas is left.
                asm.push_u64(20_000 + rng.below(200_000))
                    .op(op::GAS)
                    .op(0x11);
                asm.push_label(target).op(op::JUMPI);
            }
            2 => {
                asm.push_label(target).op(op::JUMP);
            }
            3 => {
                // A dynamic jump to the label.
                asm.push_u64(0).op(op::CALLDATALOAD).push_u64(0).op(op::MUL);
                asm.push_label(target).op(op::ADD).op(op::JUMP);
            }
            4 if position + 1 == blocks => {
                asm.op(op::GAS).store_word(0).return_words(1);
            }
            5 => {
                asm.push_u64(rng.below(2));
                asm.push_label(target).op(op::JUMPI);
            }
            6 => {
                // A label pushed, then something that replaces the top or leaves it, then the
                // jump.
                let middle: &[u8] = rng.pick(&[
                    &[op::SLOAD][..],
                    &[op::ISZERO],
                    &[0x19],
                    &[op::CALLDATALOAD],
                    &[op::MLOAD],
                    &[0x31],
                    &[0x3B],
                    &[0x40],
                    &[0x5C],
                    &[0x1E],
                    &[op::DUP1, op::POP],
                    &[op::GAS, op::SWAP1, op::POP],
                    &[op::GAS, op::POP],
                ]);
                if rng.chance(50) {
                    asm.push_u64(1);
                    asm.push_label(target).ops(middle).op(op::JUMPI);
                } else {
                    asm.push_label(target).ops(middle).op(op::JUMP);
                }
            }
            _ => {}
        }
    }
    asm.op(op::GAS).store_word(0).return_words(1);
    asm.finish()
}

fn random_case(rng: &mut Rng) -> Case {
    let blocks = 1 + rng.below(10) as usize;
    let code = if rng.chance(60) {
        tame_program(rng, blocks)
    } else {
        random_program(rng, blocks)
    };
    let callee = if rng.chance(70) {
        callee_returning_gas()
    } else {
        let blocks = 1 + rng.below(4) as usize;
        random_program(rng, blocks)
    };
    let calldata = (0..rng.below(80)).map(|_| rng.next() as u8).collect();
    Case {
        code,
        callee,
        calldata,
        fork: rng.pick(&FORKS),
        gas_limit: 21_000 + rng.below(400_000),
    }
}

/// Checks a random program at its gas limit and at a few limits below what it used.
fn check_random(rng: &mut Rng) {
    let case = random_case(rng);
    let full = check(&case);
    for _ in 0..4 {
        let gas_limit = 21_000 + rng.below((full.gas_used + 50).saturating_sub(21_000));
        check(&Case {
            gas_limit,
            ..case.clone()
        });
    }
}

#[test]
fn random_programs() {
    let mut rng = Rng(0x0123_4567_89AB_CDEF);
    for _ in 0..4000 {
        check_random(&mut rng);
    }
}

#[test]
#[ignore = "long-running; set BLOCK_DIFFFUZZ_SECS"]
fn block_dispatch_fuzz_long() {
    let seconds: u64 = std::env::var("BLOCK_DIFFFUZZ_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(60);
    let seed: u64 = std::env::var("BLOCK_DIFFFUZZ_SEED")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut programs = 0u64;
    while std::time::Instant::now() < deadline {
        check_random(&mut rng);
        programs += 1;
    }
    eprintln!("block dispatch fuzz: {programs} programs, seed {seed}");
}
