//! Gas-literal parity: every dispatch path charges what `gas_cost` says.
//!
//! LEVM has several execution paths and each one hard-codes some gas costs instead of
//! reading them from [`crate::gas_cost`]:
//!
//! - the plain interpreter (`run_dispatch::<true, false>`, reached here by enabling the
//!   opcode tracer), which calls the opcode handlers;
//! - `run_dispatch_fast`, whose inline match arms and `PUSH1`/`PUSH2` superinstructions carry
//!   their own literals, and which on Shanghai+ also runs basic blocks fused by
//!   [`crate::basic_block`] with a block gas total summed from `classify_pure_op`'s literals;
//! - the tail-call interpreter (`run_dispatch_tco`, nightly builds on x86_64/aarch64,
//!   Shanghai+), whose handlers and fused pairs carry their own literals as well.
//!
//! For every fork and every byte `0x00..=0xFF`, [`all_dispatch_paths_charge_gas_cost_for_every_opcode_and_fork`]
//! executes the opcode with a minimal stack setup through every path available for that
//! fork, in a layout that lets the fuser and the superinstructions take the opcode and in one
//! that keeps them off it, once and (for opcodes with warm/cold or memory state) twice in a
//! row. It asserts that the gas consumed is identical on every path and, where the cost is
//! defined by `gas_cost`, equal to the cost computed from `gas_cost`'s constants and
//! functions. The opcode is executed rather than its source parsed, so a literal that
//! disagrees with `gas_cost` fails the test whichever path holds it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::as_conversions,
    clippy::arithmetic_side_effects
)]

use crate::{
    Environment,
    basic_block::BasicBlockTable,
    db::{Database, gen_db::GeneralizedDatabase},
    errors::{ContextResult, DatabaseError, InternalError, TxResult, VMError},
    gas_cost,
    opcodes::is_instruction,
    vm::{VM, VMType},
};
use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    types::{
        AccountState, ChainConfig, Code, CodeMetadata, FakeExponentialError, Fork,
        LegacyTransaction, Transaction, TxKind,
    },
};
use std::collections::BTreeSet;
use std::sync::Arc;

const SENDER: u64 = 0x1001;
const TARGET: u64 = 0x2002;
/// An address that is never warm: not the sender, target, coinbase or a precompile, and
/// absent from the database (an empty account).
const COLD: u64 = 0xC01D_C01D;
const TX_GAS_LIMIT: u64 = 1_000_000;
/// The `gas_left` passed to the call-family `gas_cost` functions. With a zero gas argument it
/// only feeds the 63/64 cap, which then has no effect.
const CALL_GAS_LEFT: u64 = 900_000;
/// A slot of the target that already holds a value before the transaction, so `SSTORE`
/// can clear it and restore it (every other slot starts at zero).
const SET_SLOT: u64 = 7;
const SET_SLOT_VALUE: u64 = 5;
/// The value `PREVRANDAO` must push. Its bytes are all distinct, so a path that pushes it
/// with the wrong byte order, or pushes a zero or default, is caught.
const PREV_RANDAO: [u8; 32] = {
    let mut b = [0u8; 32];
    let mut i = 0;
    while i < 32 {
        b[i] = 0xA0 ^ (i as u8 * 7);
        i += 1;
    }
    b
};

const ALL_FORKS: [Fork; 28] = [
    Fork::Frontier,
    Fork::FrontierThawing,
    Fork::Homestead,
    Fork::DaoFork,
    Fork::Tangerine,
    Fork::SpuriousDragon,
    Fork::Byzantium,
    Fork::Constantinople,
    Fork::Petersburg,
    Fork::Istanbul,
    Fork::MuirGlacier,
    Fork::Berlin,
    Fork::London,
    Fork::ArrowGlacier,
    Fork::GrayGlacier,
    Fork::Paris,
    Fork::Shanghai,
    Fork::Cancun,
    Fork::Prague,
    Fork::Osaka,
    Fork::BPO1,
    Fork::BPO2,
    Fork::BPO3,
    Fork::BPO4,
    Fork::BPO5,
    Fork::Amsterdam,
    Fork::Hegota,
    Fork::LStar,
];

struct OneContractDb {
    code: Code,
}

impl Database for OneContractDb {
    fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
        if addr == Address::from_low_u64_be(SENDER) {
            return Ok(AccountState {
                nonce: 0,
                balance: U256::from(10u64).pow(U256::from(18)),
                storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            });
        }
        if addr == Address::from_low_u64_be(TARGET) {
            return Ok(AccountState {
                nonce: 1,
                balance: U256::from(7u64),
                storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                code_hash: self.code.hash,
            });
        }
        Ok(AccountState::default())
    }

    fn get_storage_value(&self, addr: Address, key: H256) -> Result<U256, DatabaseError> {
        if addr == Address::from_low_u64_be(TARGET) && key == H256::from_low_u64_be(SET_SLOT) {
            return Ok(U256::from(SET_SLOT_VALUE));
        }
        Ok(U256::zero())
    }

    fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
        Ok(H256::zero())
    }

    fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
        Ok(ChainConfig::default())
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
        if code_hash == self.code.hash {
            return Ok(self.code.clone());
        }
        Ok(Code::default())
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
        if code_hash == self.code.hash {
            return Ok(CodeMetadata {
                length: self.code.len() as u64,
            });
        }
        Ok(CodeMetadata { length: 0 })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Path {
    /// `run_dispatch::<true, false>` (opcode tracer on): the opcode handlers.
    Plain,
    /// `run_dispatch_fast`: inline arms, superinstructions and, Shanghai+, fused blocks.
    Fast,
    /// `run_dispatch_fast` with `code.hash == H256::zero()` (no `BasicBlockTable`), exercising
    /// `run_dispatch_fast`'s own inline superinstruction arms without BB-IR absorption.
    FastUnfused,
    /// `run_dispatch_tco`: the tail-call interpreter.
    #[cfg_attr(
        not(all(
            feature = "nightly-tco",
            not(feature = "perf_opcode_timings"),
            not(target_os = "zkvm"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        )),
        allow(dead_code)
    )]
    Tco,
}

fn paths_for(fork: Fork) -> Vec<Path> {
    #[allow(unused_mut)]
    let mut paths = vec![Path::Plain, Path::Fast];
    #[cfg(all(
        feature = "nightly-tco",
        not(feature = "perf_opcode_timings"),
        not(target_os = "zkvm"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    if fork >= Fork::Shanghai {
        paths.push(Path::Tco);
    }
    let _ = fork;
    paths
}

/// What one path did with one program.
struct Run {
    /// The root frame's gas after `prepare_execution` minus its gas when the path returned.
    consumed: u64,
    /// The root frame's gas when the path returned.
    gas_left: i64,
    result: ContextResult,
    refunded: u64,
    state_gas_used: i64,
    /// Whether the frame carried a basic-block table, i.e. whether `run_dispatch_fast` was
    /// dispatching over the quickened (fused) bytecode.
    had_block_table: bool,
    /// On the TCO path, the bit set of opcodes a TCO handler handed to the opcode table
    /// instead of running them itself; empty on the other paths.
    slow_ops: [u64; 4],
}

impl Run {
    /// Whether the TCO path handed `op` to the opcode table.
    fn went_slow(&self, op: u8) -> bool {
        self.slow_ops[usize::from(op >> 6)] & (1 << (op & 63)) != 0
    }
}

impl Run {
    /// The observable effects that every path must reproduce.
    fn effects(&self) -> (u64, &ContextResult, u64, i64) {
        (
            self.consumed,
            &self.result,
            self.refunded,
            self.state_gas_used,
        )
    }
}

fn code_of(bytecode: &[u8]) -> Code {
    Code::from_bytecode_unchecked(
        Bytes::copy_from_slice(bytecode),
        H256(ethrex_crypto::keccak::keccak_hash(bytecode)),
    )
}

/// Runs `bytecode` as the target's code through `path`.
fn run(fork: Fork, bytecode: &[u8], path: Path) -> Run {
    let code = match path {
        // A zero code hash builds no `BasicBlockTable` (see `Path::FastUnfused`).
        Path::FastUnfused => {
            Code::from_bytecode_unchecked(Bytes::copy_from_slice(bytecode), H256::zero())
        }
        _ => code_of(bytecode),
    };
    run_on(fork, OneContractDb { code }, path)
}

/// Runs a call from the sender to the target, whose code `db` provides, through `path`.
fn run_on(fork: Fork, db: impl Database + 'static, path: Path) -> Run {
    try_run_on(fork, db, path, Some(U256::zero()))
        .unwrap_or_else(|e| panic!("{path:?} returned an error on {fork:?}: {e:?}"))
}

/// [`run_on`] in a block of the given blob base fee, `None` when it does not fit in 256 bits,
/// with the error of a path that fails the transaction.
fn try_run_on(
    fork: Fork,
    db: impl Database + 'static,
    path: Path,
    base_blob_fee_per_gas: Option<U256>,
) -> Result<Run, VMError> {
    let sender = Address::from_low_u64_be(SENDER);
    let tx = Transaction::LegacyTransaction(LegacyTransaction {
        nonce: 0,
        gas_price: U256::from(1u64),
        gas: TX_GAS_LIMIT,
        to: TxKind::Call(Address::from_low_u64_be(TARGET)),
        value: U256::from(3u64),
        data: Bytes::from_static(&[0x11; 40]),
        ..Default::default()
    });
    let mut env = Environment {
        origin: sender,
        gas_limit: TX_GAS_LIMIT,
        block_gas_limit: 30_000_000,
        block_number: 22_000_123,
        coinbase: Address::from_low_u64_be(0xC0C0),
        chain_id: U256::from(1),
        gas_price: U256::from(1u64),
        base_blob_fee_per_gas: base_blob_fee_per_gas.unwrap_or(U256::MAX),
        base_blob_fee_overflow: base_blob_fee_per_gas.is_none(),
        ..Default::default()
    };
    env.config.fork = fork;
    // Without a `prev_randao` the TCO `PREVRANDAO` handler falls back to the opcode handler,
    // and its own gas literal would go unchecked.
    env.prev_randao = Some(H256(PREV_RANDAO));
    let mut db = GeneralizedDatabase::new(Arc::new(db));
    let mut vm = VM::new(
        env,
        &mut db,
        &tx,
        crate::tracing::LevmCallTracer::disabled(),
        VMType::L1,
        ethrex_crypto::native_crypto(),
        None,
    )
    .unwrap_or_else(|e| panic!("VM::new failed on {fork:?}: {e:?}"));
    #[cfg(feature = "debug")]
    {
        vm.debug_mode.enabled = false;
    }
    vm.prepare_execution()
        .unwrap_or_else(|e| panic!("prepare_execution failed on {fork:?}: {e:?}"));
    let gas_before = vm.current_call_frame.gas_remaining;
    #[allow(unused_mut)]
    let mut slow_ops = [0u64; 4];
    let result = match path {
        Path::Plain => {
            vm.opcode_tracer.active = true;
            vm.opcode_tracer.cfg.disable_storage = true;
            vm.run_execution()
        }
        Path::Fast | Path::FastUnfused => vm.run_dispatch_fast(),
        #[cfg(all(
            feature = "nightly-tco",
            not(feature = "perf_opcode_timings"),
            not(target_os = "zkvm"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        Path::Tco => {
            crate::tco_dispatch::test_probe::take();
            let result = vm.run_dispatch_tco();
            slow_ops = crate::tco_dispatch::test_probe::take().slow_ops;
            result
        }
        #[cfg(not(all(
            feature = "nightly-tco",
            not(feature = "perf_opcode_timings"),
            not(target_os = "zkvm"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        )))]
        Path::Tco => unreachable!("TCO path not compiled in"),
    }?;
    let gas_after = vm.current_call_frame.gas_remaining;
    assert!(gas_after >= 0 && gas_after <= gas_before);
    Ok(Run {
        consumed: (gas_before - gas_after) as u64,
        gas_left: gas_after,
        result,
        refunded: vm.substate.refunded_gas,
        state_gas_used: vm.state_gas_used,
        had_block_table: vm.current_call_frame.basic_blocks.is_some(),
        slow_ops,
    })
}

/// One stack input. Inputs are listed top of stack first.
#[derive(Clone, Copy)]
enum Arg {
    Val(u64),
    /// `U256::MAX` (a `PUSH32`), an operand that does not fit in a `usize`.
    Max,
    /// The program counter of the `JUMPDEST` placed right after the opcode under test.
    NextJumpdest,
}

/// What the opcode must cost.
#[derive(Clone, Copy, Debug)]
enum Cost {
    /// Exactly this much, as computed from `gas_cost`.
    Exact(u64),
    /// An exceptional halt: all the gas the frame had.
    AllGas,
    /// Not modelled here (CREATE*, SELFDESTRUCT, frame-transaction opcodes, state-gas
    /// writes): only cross-path agreement is checked.
    Unchecked,
}

/// How the execution must end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Success,
    /// A `REVERT`, which returns the unused gas.
    Revert,
    /// An exceptional halt, which burns all the gas the frame had.
    Halt,
    /// Not checked beyond cross-path agreement.
    Any,
}

fn outcome_of(result: &ContextResult) -> Outcome {
    match &result.result {
        TxResult::Success => Outcome::Success,
        TxResult::Revert(VMError::RevertOpcode) => Outcome::Revert,
        TxResult::Revert(_) => Outcome::Halt,
    }
}

#[derive(Clone)]
struct Case {
    label: String,
    /// Code run once before everything else (to grow memory, fill return data, dirty a
    /// slot), and its cost.
    setup: Vec<u8>,
    setup_cost: u64,
    outcome: Outcome,
    args: Vec<Arg>,
    imm: Vec<u8>,
    /// Cost of the first execution: cold accounts and slots, empty memory.
    first: Cost,
    /// Cost of an immediate second execution (warm, memory already grown); `None` when the
    /// opcode ends or diverts execution and is run once.
    second: Option<u64>,
    /// Places a `JUMPDEST` right after the opcode (and its immediate). It is executed by the
    /// jump opcodes, whose expected cost includes it.
    jumpdest_after: bool,
    /// The refund counter the transaction must end with, setup included, on every path and
    /// for every repetition (a repeated `SSTORE` finds `current == new` and refunds nothing
    /// more). `None` leaves the refund to the cross-path check.
    refund: Option<u64>,
}

fn vals(values: &[u64]) -> Vec<Arg> {
    values.iter().map(|v| Arg::Val(*v)).collect()
}

fn exact(label: &str, args: Vec<Arg>, cost: u64, second: Option<u64>) -> Case {
    Case {
        label: label.to_owned(),
        setup: Vec::new(),
        setup_cost: 0,
        outcome: Outcome::Success,
        args,
        imm: Vec::new(),
        first: Cost::Exact(cost),
        second,
        jumpdest_after: false,
        refund: None,
    }
}

impl Case {
    fn with_setup(mut self, setup: Vec<u8>, setup_cost: u64) -> Self {
        self.setup = setup;
        self.setup_cost = setup_cost;
        self
    }

    fn with_refund(mut self, refund: u64) -> Self {
        self.refund = Some(refund);
        self
    }
}

/// A side-effect-free opcode with a constant cost, safe to repeat.
fn pure(label: &str, args: &[u64], cost: u64) -> Case {
    exact(label, vals(args), cost, Some(cost))
}

fn unchecked(label: &str, args: &[u64]) -> Case {
    Case {
        label: label.to_owned(),
        setup: Vec::new(),
        setup_cost: 0,
        outcome: Outcome::Any,
        args: vals(args),
        imm: Vec::new(),
        first: Cost::Unchecked,
        second: None,
        jumpdest_after: false,
        refund: None,
    }
}

fn ok(cost: Result<u64, crate::errors::VMError>) -> u64 {
    cost.expect("gas_cost function failed")
}

/// `MSTORE(0, 0x2a)`: grows memory to one word.
fn grow_one_word() -> (Vec<u8>, u64) {
    (
        vec![0x60, 0x2a, 0x60, 0x00, 0x52],
        2 * gas_cost::PUSHN + ok(gas_cost::mstore(32, 0)),
    )
}

/// Grows memory to one word, then `STATICCALL`s the identity precompile on it so the
/// return-data buffer holds 32 bytes, then pops the success flag.
fn fill_return_data(fork: Fork) -> (Vec<u8>, u64) {
    let (mut code, mut cost) = grow_one_word();
    // retLen, retOff, argLen, argOff, address, gas (pushed bottom first).
    code.extend_from_slice(&[
        0x60, 0x00, 0x60, 0x00, 0x60, 0x20, 0x60, 0x00, 0x60, 0x04, 0x61, 0xff, 0xff, 0xFA, 0x50,
    ]);
    // Precompiles are always warm; with no expansion the call's own charge is the access.
    let access =
        ok(gas_cost::staticcall(32, 32, false, U256::zero(), CALL_GAS_LEFT, fork).map(|(c, _)| c));
    cost += 6 * gas_cost::PUSHN + access + ok(gas_cost::identity(32)) + gas_cost::POP;
    (code, cost)
}

/// The gas a CALL keeps for itself: its charge minus what it hands the callee (which, for
/// an account without code, all comes back, stipend included).
fn call_net(cost: Result<(u64, u64), crate::errors::VMError>) -> u64 {
    let (charged, callee_limit) = cost.expect("gas_cost function failed");
    charged - callee_limit
}

/// The cases for `op` under `fork`. Bytes that are not instructions on `fork` must halt
/// exceptionally on every path.
fn cases(fork: Fork, op: u8) -> Vec<Case> {
    use gas_cost as g;
    if !is_instruction(fork, op) {
        return vec![Case {
            label: format!("undefined 0x{op:02x}"),
            setup: Vec::new(),
            setup_cost: 0,
            outcome: Outcome::Halt,
            args: Vec::new(),
            imm: Vec::new(),
            first: Cost::AllGas,
            second: None,
            jumpdest_after: false,
            refund: None,
        }];
    }
    let cold = COLD;
    match op {
        0x00 => vec![exact("STOP", Vec::new(), g::STOP, None)],
        0x01 => vec![pure("ADD", &[1, 2], g::ADD)],
        0x02 => vec![pure("MUL", &[3, 2], g::MUL)],
        0x03 => vec![pure("SUB", &[3, 2], g::SUB)],
        0x04 => vec![pure("DIV", &[7, 2], g::DIV)],
        0x05 => vec![pure("SDIV", &[7, 2], g::SDIV)],
        0x06 => vec![pure("MOD", &[7, 2], g::MOD)],
        0x07 => vec![pure("SMOD", &[7, 2], g::SMOD)],
        0x08 => vec![pure("ADDMOD", &[7, 2, 5], g::ADDMOD)],
        0x09 => vec![pure("MULMOD", &[7, 2, 5], g::MULMOD)],
        0x0A => {
            // A two-byte exponent exercises the dynamic part.
            let e = 0x0102;
            vec![
                pure("EXP", &[3, e], ok(g::exp(U256::from(e)))),
                pure("EXP zero exponent", &[3, 0], ok(g::exp(U256::zero()))),
            ]
        }
        0x0B => vec![pure("SIGNEXTEND", &[0, 0xff], g::SIGNEXTEND)],
        0x10 => vec![pure("LT", &[1, 2], g::LT)],
        0x11 => vec![pure("GT", &[1, 2], g::GT)],
        0x12 => vec![pure("SLT", &[1, 2], g::SLT)],
        0x13 => vec![pure("SGT", &[1, 2], g::SGT)],
        0x14 => vec![pure("EQ", &[1, 2], g::EQ)],
        0x15 => vec![pure("ISZERO", &[1], g::ISZERO)],
        0x16 => vec![pure("AND", &[1, 3], g::AND)],
        0x17 => vec![pure("OR", &[1, 2], g::OR)],
        0x18 => vec![pure("XOR", &[1, 2], g::XOR)],
        0x19 => vec![pure("NOT", &[1], g::NOT)],
        0x1A => vec![pure("BYTE", &[31, 0xab], g::BYTE)],
        0x1B => vec![pure("SHL", &[4, 1], g::SHL)],
        0x1C => vec![pure("SHR", &[4, 0x100], g::SHR)],
        0x1D => vec![pure("SAR", &[4, 0x100], g::SAR)],
        0x1E => vec![pure("CLZ", &[0x100], g::CLZ)],
        0x20 => vec![exact(
            "KECCAK256",
            vals(&[0, 32]),
            ok(g::keccak256(32, 0, 32)),
            Some(ok(g::keccak256(32, 32, 32))),
        )],
        0x30 => vec![pure("ADDRESS", &[], g::ADDRESS)],
        0x31 => vec![exact(
            "BALANCE",
            vals(&[cold]),
            ok(g::balance(true, fork)),
            Some(ok(g::balance(false, fork))),
        )],
        0x32 => vec![pure("ORIGIN", &[], g::ORIGIN)],
        0x33 => vec![pure("CALLER", &[], g::CALLER)],
        0x34 => vec![pure("CALLVALUE", &[], g::CALLVALUE)],
        0x35 => vec![pure("CALLDATALOAD", &[0], g::CALLDATALOAD), {
            let mut c = pure("CALLDATALOAD offset > usize", &[], g::CALLDATALOAD);
            c.args = vec![Arg::Max];
            c
        }],
        0x36 => vec![pure("CALLDATASIZE", &[], g::CALLDATASIZE)],
        0x37 => vec![
            exact(
                "CALLDATACOPY",
                vals(&[0, 0, 32]),
                ok(g::calldatacopy(32, 0, 32)),
                Some(ok(g::calldatacopy(32, 32, 32))),
            ),
            exact(
                "CALLDATACOPY two words",
                vals(&[0, 0, 64]),
                ok(g::calldatacopy(64, 0, 64)),
                Some(ok(g::calldatacopy(64, 64, 64))),
            ),
            pure(
                "CALLDATACOPY empty",
                &[0, 0, 0],
                ok(g::calldatacopy(0, 0, 0)),
            ),
        ],
        0x38 => vec![pure("CODESIZE", &[], g::CODESIZE)],
        0x39 => vec![
            exact(
                "CODECOPY",
                vals(&[0, 0, 32]),
                ok(g::codecopy(32, 0, 32)),
                Some(ok(g::codecopy(32, 32, 32))),
            ),
            exact(
                "CODECOPY two words",
                vals(&[0, 0, 64]),
                ok(g::codecopy(64, 0, 64)),
                Some(ok(g::codecopy(64, 64, 64))),
            ),
            pure("CODECOPY empty", &[0, 0, 0], ok(g::codecopy(0, 0, 0))),
        ],
        0x3A => vec![pure("GASPRICE", &[], g::GASPRICE)],
        0x3B => vec![exact(
            "EXTCODESIZE",
            vals(&[cold]),
            ok(g::extcodesize(true, fork)),
            Some(ok(g::extcodesize(false, fork))),
        )],
        0x3C => vec![exact(
            "EXTCODECOPY",
            vals(&[cold, 0, 0, 32]),
            ok(g::extcodecopy(32, 32, 0, true, fork)),
            Some(ok(g::extcodecopy(32, 32, 32, false, fork))),
        )],
        0x3D => vec![pure("RETURNDATASIZE", &[], g::RETURNDATASIZE)],
        0x3E => {
            let (setup, setup_cost) = fill_return_data(fork);
            vec![
                pure(
                    "RETURNDATACOPY empty",
                    &[0, 0, 0],
                    ok(g::returndatacopy(0, 0, 0)),
                ),
                exact(
                    "RETURNDATACOPY 32 bytes",
                    vals(&[32, 0, 32]),
                    ok(g::returndatacopy(64, 32, 32)),
                    Some(ok(g::returndatacopy(64, 64, 32))),
                )
                .with_setup(setup, setup_cost),
            ]
        }
        0x3F => vec![exact(
            "EXTCODEHASH",
            vals(&[cold]),
            ok(g::extcodehash(true, fork)),
            Some(ok(g::extcodehash(false, fork))),
        )],
        0x40 => vec![pure("BLOCKHASH", &[1], g::BLOCKHASH)],
        0x41 => vec![pure("COINBASE", &[], g::COINBASE)],
        0x42 => vec![pure("TIMESTAMP", &[], g::TIMESTAMP)],
        0x43 => vec![pure("NUMBER", &[], g::NUMBER)],
        0x44 => vec![pure("PREVRANDAO", &[], g::PREVRANDAO)],
        0x45 => vec![pure("GASLIMIT", &[], g::GASLIMIT)],
        0x46 => vec![pure("CHAINID", &[], g::CHAINID)],
        0x47 => vec![pure("SELFBALANCE", &[], g::SELFBALANCE)],
        0x48 => vec![pure("BASEFEE", &[], g::BASEFEE)],
        0x49 => vec![pure("BLOBHASH", &[0], g::BLOBHASH)],
        0x4A => vec![pure("BLOBBASEFEE", &[], g::BLOBBASEFEE)],
        0x4B => vec![pure("SLOTNUM", &[], g::SLOTNUM)],
        0x50 => vec![pure("POP", &[1], g::POP)],
        0x51 => vec![exact(
            "MLOAD",
            vals(&[0]),
            ok(g::mload(32, 0)),
            Some(ok(g::mload(32, 32))),
        )],
        0x52 => vec![exact(
            "MSTORE",
            vals(&[0, 0xab]),
            ok(g::mstore(32, 0)),
            Some(ok(g::mstore(32, 32))),
        )],
        0x53 => vec![exact(
            "MSTORE8",
            vals(&[0, 0xab]),
            ok(g::mstore8(32, 0)),
            Some(ok(g::mstore8(32, 32))),
        )],
        0x54 => vec![exact(
            "SLOAD",
            vals(&[1]),
            ok(g::sload(true, fork)),
            Some(ok(g::sload(false, fork))),
        )],
        0x55 => {
            let zero = U256::zero();
            let one = U256::one();
            // EIP-3529 refunds, which `refunded_gas` holds from London until Amsterdam moves
            // them. Earlier forks and Amsterdam+ are left to the cross-path check.
            let refunds = fork >= Fork::London && fork < Fork::Amsterdam;
            let refund = |c: Case, r: u64| if refunds { c.with_refund(r) } else { c };
            let mut v = vec![refund(
                exact(
                    "SSTORE no-op",
                    vals(&[1, 0]),
                    ok(g::sstore(zero, zero, zero, true, fork)),
                    Some(ok(g::sstore(zero, zero, zero, false, fork))),
                ),
                0,
            )];
            // A real write. From Amsterdam a new slot also charges state gas, which this
            // test does not model, so only cross-path agreement is checked there.
            if fork < Fork::Amsterdam {
                v.push(refund(
                    exact(
                        "SSTORE create",
                        vals(&[1, 1]),
                        ok(g::sstore(zero, zero, one, true, fork)),
                        Some(ok(g::sstore(zero, one, one, false, fork))),
                    ),
                    0,
                ));
            } else {
                v.push(unchecked("SSTORE create", &[1, 1]));
            }
            // Warm writes to a slot this transaction already dirtied (original 0, current 1):
            // a further change, and a reset to the original value, which refunds
            // `SSTORE_SET - WARM_READ`.
            let dirty = vec![0x60, 0x01, 0x60, 0x01, 0x55];
            for (label, new, refunded) in [
                ("SSTORE warm dirty change", 2u64, 0u64),
                ("SSTORE warm reset", 0, 19_900),
            ] {
                if fork < Fork::Amsterdam {
                    let dirty_cost = 2 * g::PUSHN + ok(g::sstore(zero, zero, one, true, fork));
                    let new_u = U256::from(new);
                    // The second execution finds `current == new`.
                    v.push(refund(
                        exact(
                            label,
                            vals(&[1, new]),
                            ok(g::sstore(zero, one, new_u, false, fork)),
                            Some(ok(g::sstore(zero, new_u, new_u, false, fork))),
                        )
                        .with_setup(dirty.clone(), dirty_cost),
                        refunded,
                    ));
                } else {
                    let mut c = unchecked(label, &[1, new]);
                    c.setup = dirty.clone();
                    v.push(c);
                }
            }
            // Writes to `SET_SLOT`, which holds `SET_SLOT_VALUE` (original 5):
            // - clear it (5 -> 0): refunds `SSTORE_CLEARS_SCHEDULE`;
            // - restore it after a change (5 -> 6 -> 5): refunds `SSTORE_RESET - WARM_READ`;
            // - un-clear it (5 -> 0 -> 6): the clear's refund is taken back, net 0.
            let slot = SET_SLOT;
            let orig = U256::from(SET_SLOT_VALUE);
            let six = U256::from(6u64);
            // PUSH1 value, PUSH1 SET_SLOT, SSTORE.
            let write = |value: u8| vec![0x60, value, 0x60, SET_SLOT as u8, 0x55];
            if fork < Fork::Amsterdam {
                // Cold, and after an SLOAD, which leaves the slot resident in the VM's storage
                // cache: only a resident slot is cleared by the TCO handler itself.
                v.push(refund(
                    exact(
                        "SSTORE clear",
                        vals(&[slot, 0]),
                        ok(g::sstore(orig, orig, zero, true, fork)),
                        Some(ok(g::sstore(orig, zero, zero, false, fork))),
                    ),
                    4_800,
                ));
                let sload_cost = g::PUSHN + ok(g::sload(true, fork)) + g::POP;
                v.push(refund(
                    exact(
                        "SSTORE clear resident",
                        vals(&[slot, 0]),
                        ok(g::sstore(orig, orig, zero, false, fork)),
                        Some(ok(g::sstore(orig, zero, zero, false, fork))),
                    )
                    .with_setup(vec![0x60, SET_SLOT as u8, 0x54, 0x50], sload_cost),
                    4_800,
                ));
                let changed_cost = 2 * g::PUSHN + ok(g::sstore(orig, orig, six, true, fork));
                v.push(refund(
                    exact(
                        "SSTORE restore",
                        vals(&[slot, SET_SLOT_VALUE]),
                        ok(g::sstore(orig, six, orig, false, fork)),
                        Some(ok(g::sstore(orig, orig, orig, false, fork))),
                    )
                    .with_setup(write(6), changed_cost),
                    2_800,
                ));
                let cleared_cost = 2 * g::PUSHN + ok(g::sstore(orig, orig, zero, true, fork));
                v.push(refund(
                    exact(
                        "SSTORE un-clear",
                        vals(&[slot, 6]),
                        ok(g::sstore(orig, zero, six, false, fork)),
                        Some(ok(g::sstore(orig, six, six, false, fork))),
                    )
                    .with_setup(write(0), cleared_cost),
                    0,
                ));
            } else {
                v.push(unchecked("SSTORE clear", &[slot, 0]));
                let mut c = unchecked("SSTORE clear resident", &[slot, 0]);
                c.setup = vec![0x60, SET_SLOT as u8, 0x54, 0x50];
                v.push(c);
                let mut c = unchecked("SSTORE restore", &[slot, SET_SLOT_VALUE]);
                c.setup = write(6);
                v.push(c);
                let mut c = unchecked("SSTORE un-clear", &[slot, 6]);
                c.setup = write(0);
                v.push(c);
            }
            v
        }
        0x56 => vec![Case {
            label: "JUMP".to_owned(),
            setup: Vec::new(),
            setup_cost: 0,
            outcome: Outcome::Success,
            args: vec![Arg::NextJumpdest],
            imm: Vec::new(),
            first: Cost::Exact(g::JUMP + g::JUMPDEST),
            second: Some(g::JUMP + g::JUMPDEST),
            jumpdest_after: true,
            refund: None,
        }],
        0x57 => vec![
            Case {
                label: "JUMPI taken".to_owned(),
                setup: Vec::new(),
                setup_cost: 0,
                outcome: Outcome::Success,
                args: vec![Arg::NextJumpdest, Arg::Val(1)],
                imm: Vec::new(),
                first: Cost::Exact(g::JUMPI + g::JUMPDEST),
                second: Some(g::JUMPI + g::JUMPDEST),
                jumpdest_after: true,
                refund: None,
            },
            Case {
                label: "JUMPI not taken".to_owned(),
                setup: Vec::new(),
                setup_cost: 0,
                outcome: Outcome::Success,
                args: vec![Arg::NextJumpdest, Arg::Val(0)],
                imm: Vec::new(),
                first: Cost::Exact(g::JUMPI + g::JUMPDEST),
                second: Some(g::JUMPI + g::JUMPDEST),
                jumpdest_after: true,
                refund: None,
            },
        ],
        0x58 => vec![pure("PC", &[], g::PC)],
        0x59 => vec![pure("MSIZE", &[], g::MSIZE)],
        0x5A => vec![pure("GAS", &[], g::GAS)],
        0x5B => vec![pure("JUMPDEST", &[], g::JUMPDEST)],
        0x5C => vec![pure("TLOAD", &[1], g::TLOAD)],
        0x5D => vec![pure("TSTORE", &[1, 2], g::TSTORE)],
        0x5E => vec![
            exact(
                "MCOPY",
                vals(&[0, 0, 32]),
                ok(g::mcopy(32, 0, 32)),
                Some(ok(g::mcopy(32, 32, 32))),
            ),
            exact(
                "MCOPY two words",
                vals(&[0, 0, 64]),
                ok(g::mcopy(64, 0, 64)),
                Some(ok(g::mcopy(64, 64, 64))),
            ),
            pure("MCOPY empty", &[0, 0, 0], ok(g::mcopy(0, 0, 0))),
        ],
        0x5F => vec![pure("PUSH0", &[], g::PUSH0)],
        0x60..=0x7F => {
            let n = usize::from(op - 0x5F);
            let mut c = pure(&format!("PUSH{n}"), &[], g::PUSHN);
            c.imm = (1..=n as u8).collect();
            vec![c]
        }
        0x80..=0x8F => {
            let n = usize::from(op - 0x7F);
            vec![pure(&format!("DUP{n}"), &vec![1; n], g::DUPN)]
        }
        0x90..=0x9F => {
            let n = usize::from(op - 0x8F);
            vec![pure(&format!("SWAP{n}"), &vec![1; n + 1], g::SWAPN)]
        }
        0xA0..=0xA4 => {
            let topics = usize::from(op - 0xA0);
            let mut args = vec![0, 32];
            args.extend(std::iter::repeat_n(0xbeef, topics));
            vec![exact(
                &format!("LOG{topics}"),
                vals(&args),
                ok(g::log(32, 0, 32, topics)),
                Some(ok(g::log(32, 32, 32, topics))),
            )]
        }
        // EIP-8024: 0x80 decodes to DUPN 17 / SWAPN 17; 0x8E to EXCHANGE (1, 2).
        0xE6 => {
            let mut c = pure("DUPN 17", &[1; 20], g::DUPN);
            c.imm = vec![0x80];
            vec![c]
        }
        0xE7 => {
            let mut c = pure("SWAPN 17", &[1; 20], g::SWAPN);
            c.imm = vec![0x80];
            vec![c]
        }
        0xE8 => {
            let mut c = pure("EXCHANGE 1 2", &[1; 20], g::EXCHANGE);
            c.imm = vec![0x8E];
            vec![c]
        }
        0xF1 => {
            let first = ok(g::call(
                0,
                0,
                true,
                true,
                U256::zero(),
                U256::zero(),
                CALL_GAS_LEFT,
                fork,
            )
            .map(|(cost, _)| cost));
            let second = ok(g::call(
                0,
                0,
                false,
                true,
                U256::zero(),
                U256::zero(),
                CALL_GAS_LEFT,
                fork,
            )
            .map(|(cost, _)| cost));
            let mut v = vec![exact(
                "CALL",
                vals(&[0, cold, 0, 0, 0, 0, 0]),
                first,
                Some(second),
            )];
            // All the gas on the stack: the 63/64 cap decides what the callee gets, and it
            // all comes back.
            let max_net = |was_cold| {
                call_net(g::call(
                    0,
                    0,
                    was_cold,
                    true,
                    U256::zero(),
                    U256::MAX,
                    CALL_GAS_LEFT,
                    fork,
                ))
            };
            let mut all_gas = exact(
                "CALL all gas",
                vals(&[0, cold, 0, 0, 0, 0, 0]),
                max_net(true),
                Some(max_net(false)),
            );
            all_gas.args[0] = Arg::Max;
            v.push(all_gas);
            // Value to a new account, forwarded gas, a stipend and return-memory expansion.
            // From Amsterdam the new account is charged as state gas, not modelled here.
            let args = [0x1000, cold, 1, 0, 0, 0, 32];
            if fork < Fork::Amsterdam {
                let net = |new_mem, cur_mem, was_cold, is_empty| {
                    call_net(g::call(
                        new_mem,
                        cur_mem,
                        was_cold,
                        is_empty,
                        U256::one(),
                        U256::from(0x1000u64),
                        CALL_GAS_LEFT,
                        fork,
                    ))
                };
                v.push(exact(
                    "CALL value to new account",
                    vals(&args),
                    net(32, 0, true, true),
                    // The account now exists and is warm, and memory is grown.
                    Some(net(32, 32, false, false)),
                ));
            } else {
                v.push(unchecked("CALL value to new account", &args));
            }
            v
        }
        0xF2 => {
            let cost = |was_cold| {
                ok(g::callcode(
                    0,
                    0,
                    was_cold,
                    U256::zero(),
                    U256::zero(),
                    CALL_GAS_LEFT,
                    fork,
                )
                .map(|(c, _)| c))
            };
            vec![exact(
                "CALLCODE",
                vals(&[0, cold, 0, 0, 0, 0, 0]),
                cost(true),
                Some(cost(false)),
            )]
        }
        0xF4 => {
            let cost = |was_cold| {
                ok(
                    g::delegatecall(0, 0, was_cold, U256::zero(), CALL_GAS_LEFT, fork)
                        .map(|(c, _)| c),
                )
            };
            vec![exact(
                "DELEGATECALL",
                vals(&[0, cold, 0, 0, 0, 0]),
                cost(true),
                Some(cost(false)),
            )]
        }
        0xFA => {
            let cost = |was_cold| {
                ok(
                    g::staticcall(0, 0, was_cold, U256::zero(), CALL_GAS_LEFT, fork)
                        .map(|(c, _)| c),
                )
            };
            vec![exact(
                "STATICCALL",
                vals(&[0, cold, 0, 0, 0, 0]),
                cost(true),
                Some(cost(false)),
            )]
        }
        0xF3 | 0xFD => {
            let name = if op == 0xF3 { "RETURN" } else { "REVERT" };
            let outcome = if op == 0xF3 {
                Outcome::Success
            } else {
                Outcome::Revert
            };
            let (grow, grow_cost) = grow_one_word();
            let mut v = vec![
                exact(name, vals(&[0, 32]), ok(g::exit_opcode(32, 0)), None),
                exact(
                    &format!("{name} in bounds"),
                    vals(&[0, 32]),
                    ok(g::exit_opcode(32, 32)),
                    None,
                )
                .with_setup(grow.clone(), grow_cost),
                exact(
                    &format!("{name} empty"),
                    vals(&[0, 0]),
                    ok(g::exit_opcode(0, 32)),
                    None,
                )
                .with_setup(grow, grow_cost),
            ];
            for c in &mut v {
                c.outcome = outcome;
            }
            v
        }
        0xF0 => vec![unchecked("CREATE", &[0, 0, 0])],
        0xF5 => vec![unchecked("CREATE2", &[0, 0, 0, 0])],
        0xFF => vec![unchecked("SELFDESTRUCT", &[cold])],
        // EIP-7851 SETSELFDELEGATE halts unless the executing account's code is a
        // delegation indicator, which the code under test here is not.
        0xA7 => vec![unchecked("SETSELFDELEGATE", &[0])],
        // EIP-8565 VOUCH writes no state, so it costs the same every time.
        0xA5 => vec![pure("VOUCH", &[1, 2], g::VOUCH)],
        // EIP-8141 frame-transaction opcodes (APPROVE, TXPARAM, FRAMEDATALOAD,
        // FRAMEDATACOPY, FRAMEPARAM, HASCLAIM) need a frame transaction context.
        0xAA | 0xB0..=0xB4 => vec![unchecked(
            &format!("frame opcode 0x{op:02x}"),
            &[0, 0, 0, 0],
        )],
        _ => panic!("0x{op:02x} is an instruction on {fork:?} but has no case in this test"),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Layout {
    /// A fusible preamble and the stack inputs run straight into the opcode, so the
    /// Shanghai+ fuser and the `PUSH1`/`PUSH2` superinstructions can take it.
    Fused,
    /// A `JUMPDEST` precedes every input and the opcode. A `JUMPDEST` ends any block, so no
    /// fused block holds more than two ops and none is formed (the fuser needs three), and
    /// every `PUSHn + op` superinstruction is broken: each opcode runs on its own.
    Unfused,
}

/// Fusible ops ahead of the inputs so that a block of at least three ops reaches the
/// opcode under test even when it takes no inputs.
const PREAMBLE: [u8; 6] = [0x60, 0x01, 0x60, 0x01, 0x50, 0x50];
const PREAMBLE_COST: u64 = gas_cost::PUSHN * 2 + gas_cost::POP * 2;

struct Program {
    code: Vec<u8>,
    /// Gas of everything except the opcode under test.
    overhead: u64,
    /// Program counter of each execution of the opcode under test.
    op_pcs: Vec<usize>,
}

fn push_len(arg: &Arg) -> usize {
    match arg {
        Arg::Val(v) => {
            let lead = v.to_be_bytes().iter().take_while(|b| **b == 0).count();
            1 + 8 - lead.min(7)
        }
        Arg::Max => 33,
        Arg::NextJumpdest => 3,
    }
}

fn build(case: &Case, op: u8, layout: Layout, reps: usize) -> Program {
    let unfused = layout == Layout::Unfused;
    let mut code = case.setup.clone();
    let mut overhead = case.setup_cost;
    if layout == Layout::Fused {
        code.extend_from_slice(&PREAMBLE);
        overhead += PREAMBLE_COST;
    }
    let mut op_pcs = Vec::new();
    for _ in 0..reps {
        // Resolve `NextJumpdest` before emitting the inputs.
        let inputs_len: usize = case
            .args
            .iter()
            .map(|a| push_len(a) + usize::from(unfused))
            .sum();
        let op_pc = code.len() + inputs_len + usize::from(unfused);
        let dest = op_pc + 1 + case.imm.len();
        for arg in case.args.iter().rev() {
            if unfused {
                code.push(0x5B);
                overhead += gas_cost::JUMPDEST;
            }
            match arg {
                Arg::Val(v) => {
                    let bytes = v.to_be_bytes();
                    let skip = bytes.iter().take_while(|b| **b == 0).count().min(7);
                    code.push(0x5F + (8 - skip) as u8);
                    code.extend_from_slice(&bytes[skip..]);
                }
                Arg::Max => {
                    code.push(0x7F);
                    code.extend_from_slice(&[0xFF; 32]);
                }
                Arg::NextJumpdest => {
                    code.push(0x61);
                    code.extend_from_slice(&u16::try_from(dest).unwrap().to_be_bytes());
                }
            }
            overhead += gas_cost::PUSHN;
        }
        if unfused {
            code.push(0x5B);
            overhead += gas_cost::JUMPDEST;
        }
        assert_eq!(code.len(), op_pc);
        op_pcs.push(op_pc);
        code.push(op);
        code.extend_from_slice(&case.imm);
        if case.jumpdest_after {
            assert_eq!(code.len(), dest);
            code.push(0x5B);
        }
    }
    code.push(0x00);
    // The fuser only analyzes code of at least 8 bytes.
    while code.len() < 8 {
        code.push(0x00);
    }
    Program {
        code,
        overhead,
        op_pcs,
    }
}

/// Whether the byte at `pc` sits inside a block the fuser forms (and the quickened
/// bytecode `run_dispatch_fast` dispatches over executes as one unit).
fn fused_at(code: &[u8], pc: usize) -> bool {
    let Some(table) = BasicBlockTable::analyze(code) else {
        return false;
    };
    (0..=pc).any(|start| table.get(start).is_some_and(|bb| pc < bb.end_pc as usize))
}

/// Opcodes whose fork of introduction this test states independently of the production
/// opcode tables, so a table that enables or drops one on the wrong fork fails here instead
/// of silently changing which cases run.
fn introduced_in(op: u8) -> Option<Fork> {
    match op {
        0x5F => Some(Fork::Shanghai),
        0x49 | 0x4A | 0x5C | 0x5D | 0x5E => Some(Fork::Cancun),
        0x1E => Some(Fork::Osaka),
        0x4B | 0xE6 | 0xE7 | 0xE8 => Some(Fork::Amsterdam),
        0xA7 | 0xAA | 0xB0..=0xB4 => Some(Fork::Hegota),
        _ => None,
    }
}

#[test]
fn opcode_availability_matches_the_forks_that_introduced_them() {
    for fork in ALL_FORKS {
        for op in 0u8..=0xFF {
            if let Some(since) = introduced_in(op) {
                assert_eq!(
                    is_instruction(fork, op),
                    fork >= since,
                    "0x{op:02x} availability on {fork:?}"
                );
            }
        }
    }
}

#[test]
fn all_dispatch_paths_charge_gas_cost_for_every_opcode_and_fork() {
    let mut fused_ops = BTreeSet::new();
    let mut checked_exact = 0usize;
    let mut refund_checks = 0usize;
    let mut failures = Vec::new();

    for fork in ALL_FORKS {
        let paths = paths_for(fork);
        for op in 0u8..=0xFF {
            for case in cases(fork, op) {
                for layout in [Layout::Fused, Layout::Unfused] {
                    let mut reps = vec![1];
                    if case.second.is_some() {
                        reps.push(2);
                    }
                    for reps in reps {
                        let program = build(&case, op, layout, reps);
                        let ctx = format!(
                            "{} (0x{op:02x}) on {fork:?}, {layout:?}, x{reps}, code {:02x?}",
                            case.label, program.code
                        );
                        if fork >= Fork::Shanghai {
                            let fused =
                                program.op_pcs.iter().all(|pc| fused_at(&program.code, *pc));
                            match layout {
                                Layout::Fused if fused => {
                                    fused_ops.insert(op);
                                }
                                Layout::Unfused => assert!(
                                    !program.op_pcs.iter().any(|pc| fused_at(&program.code, *pc)),
                                    "{ctx}: the unfused layout was fused"
                                ),
                                Layout::Fused => {}
                            }
                        }

                        let runs: Vec<(Path, Run)> = paths
                            .iter()
                            .map(|path| (*path, run(fork, &program.code, *path)))
                            .collect();

                        for (path, r) in &runs {
                            // From Shanghai on, the fast path dispatches over the quickened
                            // bytecode of the basic-block table; make sure it had one.
                            if *path == Path::Fast
                                && fork >= Fork::Shanghai
                                && layout == Layout::Fused
                                && fused_ops.contains(&op)
                                && !r.had_block_table
                            {
                                failures.push(format!("{ctx}: Fast ran without a block table"));
                            }
                        }

                        // Every path agrees with the plain interpreter: gas, result and
                        // output, refund counter and state gas.
                        let (_, base) = &runs[0];
                        for (path, r) in &runs[1..] {
                            if r.effects() != base.effects() {
                                failures.push(format!(
                                    "{ctx}: {path:?} {:?} differs from Plain {:?}",
                                    r.effects(),
                                    base.effects()
                                ));
                            }
                        }

                        // Every path ends with the refund the EIPs give.
                        if let Some(refund) = case.refund {
                            refund_checks += 1;
                            for (path, r) in &runs {
                                if r.refunded != refund {
                                    failures.push(format!(
                                        "{ctx}: {path:?} refunded {}, expected {refund}",
                                        r.refunded
                                    ));
                                }
                            }
                        }

                        // Before Amsterdam a resident slot is cleared by the TCO handler
                        // itself (from Amsterdam on it hands every SSTORE to the opcode table):
                        // the opcode handler charges and refunds the same, so only this shows
                        // the TCO refund arm ran.
                        if case.label == "SSTORE clear resident" && fork < Fork::Amsterdam {
                            for (path, r) in &runs {
                                if *path == Path::Tco && r.went_slow(0x55) {
                                    failures.push(format!(
                                        "{ctx}: the TCO handler handed SSTORE to the opcode table"
                                    ));
                                }
                            }
                        }

                        // Every path agrees with gas_cost and ends the right way.
                        let expected = match case.first {
                            Cost::Exact(first) => Some(
                                program.overhead
                                    + first
                                    + case.second.unwrap_or(0) * (reps as u64 - 1),
                            ),
                            Cost::AllGas => None,
                            Cost::Unchecked => continue,
                        };
                        for (path, r) in &runs {
                            let outcome = outcome_of(&r.result);
                            if case.outcome != Outcome::Any && outcome != case.outcome {
                                failures.push(format!(
                                    "{ctx}: {path:?} ended {outcome:?} ({:?}), expected {:?}",
                                    r.result.result, case.outcome
                                ));
                            }
                            match expected {
                                Some(expected) => {
                                    checked_exact += 1;
                                    if r.consumed != expected {
                                        failures.push(format!(
                                            "{ctx}: {path:?} consumed {}, gas_cost says {expected}",
                                            r.consumed
                                        ));
                                    }
                                }
                                None => {
                                    if r.gas_left != 0 {
                                        failures.push(format!(
                                            "{ctx}: {path:?} halted with {} gas left",
                                            r.gas_left
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    assert!(
        failures.is_empty(),
        "{} gas mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );

    // The fuser must have taken every opcode it claims to fuse.
    let mut expected_fused: BTreeSet<u8> = [
        0x01, 0x02, 0x03, 0x04, 0x06, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19,
        0x1A, 0x1B, 0x1C, 0x1D, 0x30, 0x33, 0x34, 0x36, 0x38, 0x3D, 0x50, 0x58, 0x59, 0x5F,
    ]
    .into_iter()
    .collect();
    expected_fused.extend(0x60..=0x9F);
    let missing: Vec<_> = expected_fused.difference(&fused_ops).collect();
    assert!(
        missing.is_empty(),
        "the fuser never took these opcodes, so their fused gas went unchecked: {missing:02x?}"
    );
    assert!(
        checked_exact > 10_000,
        "only {checked_exact} exact checks ran"
    );
    // 8 SSTORE cases x 2 layouts x 2 repetitions on each of the London..Amsterdam forks.
    let refund_forks = ALL_FORKS
        .iter()
        .filter(|f| **f >= Fork::London && **f < Fork::Amsterdam)
        .count();
    assert_eq!(
        refund_checks,
        8 * 2 * 2 * refund_forks,
        "not every SSTORE refund case ran"
    );
}

/// `PREVRANDAO` pushes the block's `prev_randao` on every path, fused and unfused. The gas
/// test above only sees what the opcode costs, and `PREVRANDAO` takes no inputs and leaves
/// its word on the stack, so a path pushing the wrong value would pass it.
#[test]
fn prevrandao_pushes_prev_randao_on_every_path() {
    let mut checked = 0usize;
    let mut tco_checked = 0usize;
    for fork in ALL_FORKS.into_iter().filter(|f| *f >= Fork::Paris) {
        for layout in [Layout::Fused, Layout::Unfused] {
            let mut code = Vec::new();
            match layout {
                Layout::Fused => code.extend_from_slice(&PREAMBLE),
                Layout::Unfused => code.push(0x5B),
            }
            let op_pc = code.len();
            // PREVRANDAO; MSTORE(0); RETURN(0, 32).
            code.extend_from_slice(&[0x44, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3]);
            if fork >= Fork::Shanghai && layout == Layout::Unfused {
                assert!(
                    !fused_at(&code, op_pc),
                    "{fork:?}: the unfused layout was fused"
                );
            }
            for path in paths_for(fork) {
                let r = run(fork, &code, path);
                assert_eq!(
                    outcome_of(&r.result),
                    Outcome::Success,
                    "{fork:?} {layout:?} {path:?}: {:?}",
                    r.result.result
                );
                assert_eq!(
                    r.result.output.as_ref(),
                    &PREV_RANDAO[..],
                    "{fork:?} {layout:?} {path:?}: PREVRANDAO pushed the wrong word"
                );
                // The TCO handler must run PREVRANDAO itself: the opcode handler it would hand
                // it to pushes the same word for the same gas, so only this tells them apart.
                if path == Path::Tco {
                    assert!(
                        !r.went_slow(0x44),
                        "{fork:?} {layout:?}: the TCO handler handed PREVRANDAO to the opcode table"
                    );
                    tco_checked += 1;
                }
                checked += 1;
            }
        }
    }
    assert!(checked > 0);
    // With the TCO loop compiled in, every Shanghai+ fork ran it in both layouts.
    if paths_for(Fork::Shanghai).contains(&Path::Tco) {
        let tco_forks = ALL_FORKS.iter().filter(|f| **f >= Fork::Shanghai).count();
        assert_eq!(tco_checked, 2 * tco_forks);
    }
}

/// `BLOBBASEFEE` pushes any blob base fee that fits in 256 bits, `U256::MAX` included, on
/// every path and, for one that does not, fails the transaction on every path rather than
/// halting its frame or pushing a fee the block does not have. Code that does not ask for it
/// runs either way.
#[test]
fn blobbasefee_fails_the_transaction_past_256_bits_on_every_path() {
    // BLOBBASEFEE; MSTORE(0); RETURN(0, 32).
    const READER: [u8; 9] = [0x4A, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3];
    for fork in ALL_FORKS.into_iter().filter(|f| *f >= Fork::Cancun) {
        for path in paths_for(fork) {
            let run_at = |code: &[u8], fee: Option<U256>| {
                let code = code_of(code);
                try_run_on(fork, OneContractDb { code }, path, fee)
            };

            for fee in [U256::MAX - 1, U256::MAX] {
                let read = run_at(&READER, Some(fee)).unwrap();
                assert_eq!(
                    outcome_of(&read.result),
                    Outcome::Success,
                    "{fork:?} {path:?} {fee}"
                );
                assert_eq!(
                    read.result.output.as_ref(),
                    &fee.to_big_endian()[..],
                    "{fork:?} {path:?} {fee}"
                );
                if path == Path::Tco {
                    assert!(
                        !read.went_slow(0x4A),
                        "{fork:?} {fee}: handed to the opcode table"
                    );
                }
            }
            assert_eq!(
                run_at(&READER, None).err(),
                Some(
                    InternalError::FakeExponentialError(FakeExponentialError::ResultOverflow)
                        .into()
                ),
                "{fork:?} {path:?}"
            );
            // NUMBER; POP; STOP.
            let other = run_at(&[0x43, 0x50, 0x00], None).unwrap();
            assert_eq!(
                outcome_of(&other.result),
                Outcome::Success,
                "{fork:?} {path:?}"
            );
        }
    }
}

/// One item of a hand-assembled sequence.
#[derive(Clone, Copy)]
enum Asm {
    Op(u8),
    Push1(u8),
    /// `PUSH1`/`PUSH2` of the label's program counter.
    Push1To(&'static str),
    Push2To(&'static str),
    /// A `JUMPDEST` carrying the label.
    Label(&'static str),
}

fn assemble(items: &[Asm]) -> (Vec<u8>, std::collections::BTreeMap<&'static str, usize>) {
    let mut labels = std::collections::BTreeMap::new();
    let mut pc = 0usize;
    for item in items {
        match item {
            Asm::Op(_) => pc += 1,
            Asm::Push1(_) | Asm::Push1To(_) => pc += 2,
            Asm::Push2To(_) => pc += 3,
            Asm::Label(name) => {
                labels.insert(*name, pc);
                pc += 1;
            }
        }
    }
    let mut code = Vec::new();
    for item in items {
        match item {
            Asm::Op(op) => code.push(*op),
            Asm::Push1(v) => code.extend_from_slice(&[0x60, *v]),
            Asm::Push1To(name) => {
                code.extend_from_slice(&[0x60, u8::try_from(labels[name]).unwrap()])
            }
            Asm::Push2To(name) => {
                code.push(0x61);
                code.extend_from_slice(&u16::try_from(labels[name]).unwrap().to_be_bytes());
            }
            Asm::Label(_) => code.push(0x5B),
        }
    }
    while code.len() < 8 {
        code.push(0x00);
    }
    (code, labels)
}

/// What the fuser must do with a sequence from Shanghai on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fusion {
    /// Whatever it does; the sequence targets the TCO superinstruction.
    Any,
    /// Nothing anywhere: the sequence targets `run_dispatch_fast`'s own superinstruction.
    None,
    /// A fused block starts at label `"f"`.
    AtF,
}

/// The multi-opcode superinstructions of `run_dispatch_fast` and the TCO interpreter
/// (`PUSHn + MLOAD/MSTORE/JUMP/JUMPI`, `EQ/ISZERO + PUSHn + JUMPI`, `DUP2 + SWAP1`,
/// `SWAP1 + POP`), and a fused block entered at a `JUMPDEST`, each charge one literal for
/// several opcodes. Each sequence must cost the sum of its opcodes' `gas_cost` constants on
/// every path and every fork. Where applicable, `GASLIMIT` (never fused) breaks block fusion for
/// `Fusion::None` sequences, and every sequence is also run via `Path::FastUnfused`
/// (`code.hash == H256::zero()`, asserted to have `!had_block_table`) so `run_dispatch_fast`'s
/// independent superinstruction arms (including `ISZERO + PUSHn + JUMPI` and `PUSHn + JUMP/JUMPI`)
/// always execute on Shanghai+ without being absorbed by `BasicBlockTable`.
#[test]
fn superinstructions_charge_the_sum_of_their_opcodes_on_every_path() {
    use Asm::*;
    use gas_cost as g;
    const STOP: u8 = 0x00;
    const INVALID: u8 = 0xFE;
    const CALLDATALOAD: u8 = 0x35;
    // Grows memory to 96 bytes so the PUSH1 + MLOAD/MSTORE superinstructions stay in bounds.
    let grow = [Push1(0x2a), Push1(0x40), Op(0x52)];
    let grow_cost = 2 * g::PUSHN + ok(g::mstore(96, 0));
    // Unfused memory-grow prelude (max 2 consecutive fusible ops so BasicBlockTable stays off it).
    let grow_unfused = [Op(0x45), Push1(0x40), Op(0x52)];
    let grow_unfused_cost = g::GASLIMIT + g::PUSHN + ok(g::mstore(96, 0));
    // Calldata is 40 bytes of 0x11: a load at 0 is nonzero, a load at 0x60 is zero.
    let nonzero_at = 0x00;
    let zero_at = 0x60;
    let cdl = g::PUSHN + g::CALLDATALOAD; // PUSH1 + CALLDATALOAD

    let mut seqs: Vec<(String, Vec<Asm>, u64, Fusion)> = vec![
        (
            "PUSH1+MLOAD in bounds".into(),
            [&grow[..], &[Push1(0x20), Op(0x51), Op(STOP)]].concat(),
            grow_cost + g::PUSHN + ok(g::mload(96, 96)),
            Fusion::Any,
        ),
        (
            "PUSH1+MLOAD in bounds unfused".into(),
            [
                &grow_unfused[..],
                &[Op(0x45), Push1(0x20), Op(0x51), Op(STOP)],
            ]
            .concat(),
            grow_unfused_cost + g::GASLIMIT + g::PUSHN + ok(g::mload(96, 96)),
            Fusion::None,
        ),
        (
            "PUSH1+MSTORE in bounds".into(),
            [&grow[..], &[Push1(7), Push1(0x20), Op(0x52), Op(STOP)]].concat(),
            grow_cost + 2 * g::PUSHN + ok(g::mstore(96, 96)),
            Fusion::Any,
        ),
        (
            "PUSH1+MSTORE in bounds unfused".into(),
            [
                &grow_unfused[..],
                &[Op(0x45), Push1(0x20), Op(0x52), Op(STOP)],
            ]
            .concat(),
            grow_unfused_cost + g::GASLIMIT + g::PUSHN + ok(g::mstore(96, 96)),
            Fusion::None,
        ),
        (
            "PUSH1+JUMP".into(),
            vec![Push1To("a"), Op(0x56), Op(INVALID), Label("a"), Op(STOP)],
            g::PUSHN + g::JUMP + g::JUMPDEST,
            Fusion::None,
        ),
        (
            "PUSH2+JUMP".into(),
            vec![Push2To("a"), Op(0x56), Op(INVALID), Label("a"), Op(STOP)],
            g::PUSHN + g::JUMP + g::JUMPDEST,
            Fusion::None,
        ),
        (
            "DUP2+SWAP1".into(),
            vec![Push1(1), Push1(2), Op(0x81), Op(0x90), Op(STOP)],
            2 * g::PUSHN + g::DUPN + g::SWAPN,
            Fusion::Any,
        ),
        (
            "SWAP1+POP".into(),
            vec![Push1(1), Push1(2), Op(0x90), Op(0x50), Op(STOP)],
            2 * g::PUSHN + g::SWAPN + g::POP,
            Fusion::Any,
        ),
        (
            "DUP2+SWAP1 unfused".into(),
            vec![
                Push1(1),
                Op(0x45), // GASLIMIT (never fused by BasicBlockTable)
                Op(0x81),
                Op(0x90),
                Op(STOP),
            ],
            g::PUSHN + g::GASLIMIT + g::DUPN + g::SWAPN,
            Fusion::None,
        ),
        (
            "SWAP1+POP unfused".into(),
            vec![
                Push1(1),
                Op(0x45), // GASLIMIT (never fused by BasicBlockTable)
                Op(0x90),
                Op(0x50),
                Op(STOP),
            ],
            g::PUSHN + g::GASLIMIT + g::SWAPN + g::POP,
            Fusion::None,
        ),
        (
            "fused block entered at a JUMPDEST".into(),
            vec![
                Push1To("f"),
                Op(0x56),
                Op(INVALID),
                Label("f"),
                Push1(1),
                Push1(2),
                Op(0x01),
                Op(STOP),
            ],
            g::PUSHN + g::JUMP + g::JUMPDEST + 2 * g::PUSHN + g::ADD,
            Fusion::AtF,
        ),
    ];
    for (push_name, wide) in [("PUSH1", false), ("PUSH2", true)] {
        let to = |l| if wide { Push2To(l) } else { Push1To(l) };
        for taken in [true, false] {
            // On the taken branch the fallthrough byte would halt; on the untaken one the
            // fallthrough STOP ends the run before the label.
            let fallthrough = if taken { INVALID } else { STOP };
            let land = if taken { g::JUMPDEST } else { 0 };
            seqs.push((
                format!("{push_name}+JUMPI taken={taken}"),
                vec![
                    Push1(u8::from(taken)),
                    to("a"),
                    Op(0x57),
                    Op(fallthrough),
                    Label("a"),
                    Op(STOP),
                ],
                2 * g::PUSHN + g::JUMPI + land,
                Fusion::Any,
            ));
            seqs.push((
                format!("{push_name}+JUMPI taken={taken} unfused"),
                vec![
                    Op(if taken { 0x45 } else { 0x42 }), // GASLIMIT (nonzero) / TIMESTAMP (0)
                    to("a"),
                    Op(0x57),
                    Op(fallthrough),
                    Label("a"),
                    Op(STOP),
                ],
                (if taken { g::GASLIMIT } else { g::TIMESTAMP }) + g::PUSHN + g::JUMPI + land,
                Fusion::None,
            ));
            seqs.push((
                format!("EQ+{push_name}+JUMPI taken={taken}"),
                vec![
                    Push1(5),
                    Push1(if taken { 5 } else { 6 }),
                    Op(0x14),
                    to("a"),
                    Op(0x57),
                    Op(fallthrough),
                    Label("a"),
                    Op(STOP),
                ],
                3 * g::PUSHN + g::EQ + g::JUMPI + land,
                Fusion::Any,
            ));
            seqs.push((
                format!("EQ+{push_name}+JUMPI taken={taken} unfused"),
                vec![
                    Push1(nonzero_at),
                    Op(CALLDATALOAD),
                    Push1(if taken { nonzero_at } else { zero_at }),
                    Op(CALLDATALOAD),
                    Op(0x14),
                    to("a"),
                    Op(0x57),
                    Op(fallthrough),
                    Label("a"),
                    Op(STOP),
                ],
                2 * cdl + g::EQ + g::PUSHN + g::JUMPI + land,
                Fusion::Any,
            ));
            seqs.push((
                format!("ISZERO+{push_name}+JUMPI taken={taken}"),
                vec![
                    Push1(if taken { zero_at } else { nonzero_at }),
                    Op(CALLDATALOAD),
                    Op(0x15),
                    to("a"),
                    Op(0x57),
                    Op(fallthrough),
                    Label("a"),
                    Op(STOP),
                ],
                cdl + g::ISZERO + g::PUSHN + g::JUMPI + land,
                Fusion::Any,
            ));
        }
    }

    let mut failures = Vec::new();
    for fork in ALL_FORKS {
        for (label, items, expected, fusion) in &seqs {
            let (code, labels) = assemble(items);
            if fork >= Fork::Shanghai {
                match fusion {
                    Fusion::Any => {}
                    Fusion::None => assert!(
                        !(0..code.len()).any(|pc| fused_at(&code, pc)),
                        "{label}: expected no fused block in {code:02x?}"
                    ),
                    Fusion::AtF => assert!(
                        BasicBlockTable::analyze(&code)
                            .and_then(|t| t.get(labels["f"]))
                            .is_some(),
                        "{label}: expected a fused block at the JUMPDEST in {code:02x?}"
                    ),
                }
            }
            let mut paths = paths_for(fork);
            paths.push(Path::FastUnfused);
            let runs: Vec<(Path, Run)> = paths
                .into_iter()
                .map(|path| (path, run(fork, &code, path)))
                .collect();
            for (path, r) in &runs {
                if *path == Path::FastUnfused {
                    assert!(
                        !r.had_block_table,
                        "{label} on {fork:?}: FastUnfused unexpectedly populated a block table"
                    );
                }
                if r.consumed != *expected || !r.result.is_success() {
                    failures.push(format!(
                        "{label} on {fork:?} via {path:?}: consumed {} ({:?}), gas_cost says \
                         {expected}, code {code:02x?}",
                        r.consumed, r.result.result
                    ));
                }
                if r.effects() != runs[0].1.effects() {
                    failures.push(format!("{label} on {fork:?}: {path:?} differs from Plain"));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// The account the target delegates to in [`setselfdelegate_charges_the_same_on_every_path`].
const DELEGATED_TO: u64 = 0x3003;

/// The sender, and a target whose code is the delegation indicator `prefix || DELEGATED_TO`,
/// with `DELEGATED_TO` holding the code under test: EIP-7851 `SETSELFDELEGATE` runs only in
/// an account whose own code is a delegation indicator.
struct DelegatedTargetDb {
    indicator: Code,
    code: Code,
}

impl Database for DelegatedTargetDb {
    fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
        let (nonce, code_hash) = if addr == Address::from_low_u64_be(SENDER) {
            (0, *ethrex_common::constants::EMPTY_KECCAK_HASH)
        } else if addr == Address::from_low_u64_be(TARGET) {
            (0, self.indicator.hash)
        } else if addr == Address::from_low_u64_be(DELEGATED_TO) {
            (1, self.code.hash)
        } else {
            return Ok(AccountState::default());
        };
        Ok(AccountState {
            nonce,
            balance: U256::from(10u64).pow(U256::from(18)),
            storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
            code_hash,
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
        Ok([&self.indicator, &self.code]
            .into_iter()
            .find(|code| code.hash == code_hash)
            .cloned()
            .unwrap_or_default())
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
        Ok(CodeMetadata {
            length: self.get_account_code(code_hash)?.len() as u64,
        })
    }
}

/// EIP-7851 `SETSELFDELEGATE` costs `SETSELFDELEGATE_ACCESS_GAS`, plus
/// `SETSELFDELEGATE_WRITE_GAS` when `0xef0101 || delegate` differs from the account's code
/// (nothing is pending in a fresh transaction), then ends the frame with empty output, as
/// `RETURN(0, 0)` would, on every dispatch path. Pure blocks around it, which
/// `run_dispatch_fast` fuses, and an `SSTORE` after it must not run.
#[test]
fn setselfdelegate_charges_the_same_on_every_path() {
    const ECDSA_ENABLED: [u8; 3] = [0xef, 0x01, 0x00];
    const ECDSA_DISABLED: [u8; 3] = [0xef, 0x01, 0x01];
    let delegated_to = Address::from_low_u64_be(DELEGATED_TO);
    let other = Address::from_low_u64_be(0x4004);
    let access = gas_cost::SETSELFDELEGATE_ACCESS_GAS;
    let access_and_write = access + gas_cost::SETSELFDELEGATE_WRITE_GAS;
    let cases = [
        (ECDSA_ENABLED, other, Some(access_and_write)),
        // Disabling ECDSA for the same delegate changes the indicator.
        (ECDSA_ENABLED, delegated_to, Some(access_and_write)),
        (ECDSA_DISABLED, other, Some(access_and_write)),
        // The indicator the account already holds.
        (ECDSA_DISABLED, delegated_to, Some(access)),
        // A zero delegate halts.
        (ECDSA_ENABLED, Address::zero(), None),
    ];

    for fork in [Fork::Hegota, Fork::LStar] {
        for (prefix, delegate, cost) in cases {
            let code = [
                // A pure block before the instruction: 3 + 3 + 3 + 2.
                &[0x60, 0x01, 0x60, 0x02, 0x01, 0x50][..],
                // PUSH20 delegate; SETSELFDELEGATE
                &[0x73],
                delegate.as_bytes(),
                &[0xA7],
                // A pure block and an SSTORE after it, which must not run.
                &[0x60, 0x01, 0x60, 0x02, 0x01, 0x50],
                &[0x60, 0x01, 0x60, 0x00, 0x55, 0x00],
            ]
            .concat();
            let indicator = [&prefix[..], delegated_to.as_bytes()].concat();
            let label = format!("{fork:?} {prefix:02x?} -> {delegate:?}");

            let runs: Vec<(Path, Run)> = paths_for(fork)
                .into_iter()
                .map(|path| {
                    let db = DelegatedTargetDb {
                        indicator: code_of(&indicator),
                        code: code_of(&code),
                    };
                    (path, run_on(fork, db, path))
                })
                .collect();
            let (_, first) = &runs[0];
            for (path, run) in &runs {
                assert_eq!(run.effects(), first.effects(), "{label}: {path:?}");
                assert_eq!(run.state_gas_used, 0, "{label}: {path:?} ran the SSTORE");
                match cost {
                    Some(cost) => {
                        assert_eq!(outcome_of(&run.result), Outcome::Success, "{label}");
                        assert!(run.result.output.as_slice().is_empty(), "{label}");
                        assert_eq!(run.consumed, 11 + 3 + cost, "{label}: {path:?}");
                    }
                    None => {
                        assert_eq!(outcome_of(&run.result), Outcome::Halt, "{label}");
                        assert_eq!(run.gas_left, 0, "{label}: {path:?}");
                    }
                }
            }
        }
    }
}
