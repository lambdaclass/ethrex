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
    errors::{ContextResult, DatabaseError},
    gas_cost,
    opcodes::is_instruction,
    vm::{VM, VMType},
};
use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    types::{
        AccountState, ChainConfig, Code, CodeMetadata, Fork, LegacyTransaction, Transaction, TxKind,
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

/// Runs `bytecode` as the target's code and returns the gas the execution consumed (the
/// root frame's gas after `prepare_execution` minus the gas left when the path returns)
/// together with the path's result.
fn run(fork: Fork, bytecode: &[u8], path: Path) -> (u64, ContextResult) {
    let code = Code::from_bytecode_unchecked(
        Bytes::copy_from_slice(bytecode),
        H256(ethrex_crypto::keccak::keccak_hash(bytecode)),
    );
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
        ..Default::default()
    };
    env.config.fork = fork;
    let mut db = GeneralizedDatabase::new(Arc::new(OneContractDb { code }));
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
    vm.prepare_execution()
        .unwrap_or_else(|e| panic!("prepare_execution failed on {fork:?}: {e:?}"));
    let gas_before = vm.current_call_frame.gas_remaining;
    let result = match path {
        Path::Plain => {
            vm.opcode_tracer.active = true;
            vm.opcode_tracer.cfg.disable_storage = true;
            vm.run_execution()
        }
        Path::Fast => vm.run_dispatch_fast(),
        #[cfg(all(
            feature = "nightly-tco",
            not(feature = "perf_opcode_timings"),
            not(target_os = "zkvm"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        Path::Tco => vm.run_dispatch_tco(),
        #[cfg(not(all(
            feature = "nightly-tco",
            not(feature = "perf_opcode_timings"),
            not(target_os = "zkvm"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        )))]
        Path::Tco => unreachable!("TCO path not compiled in"),
    }
    .unwrap_or_else(|e| panic!("{path:?} returned an error on {fork:?}: {e:?}"));
    let gas_after = vm.current_call_frame.gas_remaining;
    assert!(gas_after >= 0 && gas_after <= gas_before);
    ((gas_before - gas_after) as u64, result)
}

/// One stack input. Inputs are listed top of stack first.
#[derive(Clone, Copy)]
enum Arg {
    Val(u64),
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

#[derive(Clone)]
struct Case {
    label: String,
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
}

fn vals(values: &[u64]) -> Vec<Arg> {
    values.iter().map(|v| Arg::Val(*v)).collect()
}

fn exact(label: &str, args: Vec<Arg>, cost: u64, second: Option<u64>) -> Case {
    Case {
        label: label.to_owned(),
        args,
        imm: Vec::new(),
        first: Cost::Exact(cost),
        second,
        jumpdest_after: false,
    }
}

/// A side-effect-free opcode with a constant cost, safe to repeat.
fn pure(label: &str, args: &[u64], cost: u64) -> Case {
    exact(label, vals(args), cost, Some(cost))
}

fn unchecked(label: &str, args: &[u64]) -> Case {
    Case {
        label: label.to_owned(),
        args: vals(args),
        imm: Vec::new(),
        first: Cost::Unchecked,
        second: None,
        jumpdest_after: false,
    }
}

fn ok(cost: Result<u64, crate::errors::VMError>) -> u64 {
    cost.expect("gas_cost function failed")
}

/// The cases for `op` under `fork`. Bytes that are not instructions on `fork` must halt
/// exceptionally on every path.
fn cases(fork: Fork, op: u8) -> Vec<Case> {
    use gas_cost as g;
    if !is_instruction(fork, op) {
        return vec![Case {
            label: format!("undefined 0x{op:02x}"),
            args: Vec::new(),
            imm: Vec::new(),
            first: Cost::AllGas,
            second: None,
            jumpdest_after: false,
        }];
    }
    let cold = COLD;
    let ccost = g::cold_account_access_cost(fork);
    let _ = ccost;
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
        0x35 => vec![pure("CALLDATALOAD", &[0], g::CALLDATALOAD)],
        0x36 => vec![pure("CALLDATASIZE", &[], g::CALLDATASIZE)],
        0x37 => vec![exact(
            "CALLDATACOPY",
            vals(&[0, 0, 32]),
            ok(g::calldatacopy(32, 0, 32)),
            Some(ok(g::calldatacopy(32, 32, 32))),
        )],
        0x38 => vec![pure("CODESIZE", &[], g::CODESIZE)],
        0x39 => vec![exact(
            "CODECOPY",
            vals(&[0, 0, 32]),
            ok(g::codecopy(32, 0, 32)),
            Some(ok(g::codecopy(32, 32, 32))),
        )],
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
        0x3E => vec![pure(
            "RETURNDATACOPY empty",
            &[0, 0, 0],
            ok(g::returndatacopy(0, 0, 0)),
        )],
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
            let mut v = vec![exact(
                "SSTORE no-op",
                vals(&[1, 0]),
                ok(g::sstore(zero, zero, zero, true, fork)),
                Some(ok(g::sstore(zero, zero, zero, false, fork))),
            )];
            // A real write. From Amsterdam a new slot also charges state gas, which this
            // test does not model, so only cross-path agreement is checked there.
            if fork < Fork::Amsterdam {
                v.push(exact(
                    "SSTORE create",
                    vals(&[1, 1]),
                    ok(g::sstore(zero, zero, one, true, fork)),
                    Some(ok(g::sstore(zero, one, one, false, fork))),
                ));
            } else {
                v.push(unchecked("SSTORE create", &[1, 1]));
            }
            v
        }
        0x56 => vec![Case {
            label: "JUMP".to_owned(),
            args: vec![Arg::NextJumpdest],
            imm: Vec::new(),
            first: Cost::Exact(g::JUMP + g::JUMPDEST),
            second: Some(g::JUMP + g::JUMPDEST),
            jumpdest_after: true,
        }],
        0x57 => vec![
            Case {
                label: "JUMPI taken".to_owned(),
                args: vec![Arg::NextJumpdest, Arg::Val(1)],
                imm: Vec::new(),
                first: Cost::Exact(g::JUMPI + g::JUMPDEST),
                second: Some(g::JUMPI + g::JUMPDEST),
                jumpdest_after: true,
            },
            Case {
                label: "JUMPI not taken".to_owned(),
                args: vec![Arg::NextJumpdest, Arg::Val(0)],
                imm: Vec::new(),
                first: Cost::Exact(g::JUMPI + g::JUMPDEST),
                second: Some(g::JUMPI + g::JUMPDEST),
                jumpdest_after: true,
            },
        ],
        0x58 => vec![pure("PC", &[], g::PC)],
        0x59 => vec![pure("MSIZE", &[], g::MSIZE)],
        0x5A => vec![pure("GAS", &[], g::GAS)],
        0x5B => vec![pure("JUMPDEST", &[], g::JUMPDEST)],
        0x5C => vec![pure("TLOAD", &[1], g::TLOAD)],
        0x5D => vec![pure("TSTORE", &[1, 2], g::TSTORE)],
        0x5E => vec![exact(
            "MCOPY",
            vals(&[0, 0, 32]),
            ok(g::mcopy(32, 0, 32)),
            Some(ok(g::mcopy(32, 32, 32))),
        )],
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
            vec![exact(
                "CALL",
                vals(&[0, cold, 0, 0, 0, 0, 0]),
                first,
                Some(second),
            )]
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
        0xF3 => vec![exact(
            "RETURN",
            vals(&[0, 32]),
            ok(g::exit_opcode(32, 0)),
            None,
        )],
        0xFD => vec![exact(
            "REVERT",
            vals(&[0, 32]),
            ok(g::exit_opcode(32, 0)),
            None,
        )],
        0xF0 => vec![unchecked("CREATE", &[0, 0, 0])],
        0xF5 => vec![unchecked("CREATE2", &[0, 0, 0, 0])],
        0xFF => vec![unchecked("SELFDESTRUCT", &[cold])],
        // EIP-8141 frame-transaction opcodes (APPROVE, TXPARAM, FRAMEDATALOAD,
        // FRAMEDATACOPY, FRAMEPARAM, SIGPARAM) need a frame transaction context.
        0xAA | 0xB0..=0xB4 => vec![unchecked(&format!("frame opcode 0x{op:02x}"), &[0, 0, 0])],
        _ => panic!("0x{op:02x} is an instruction on {fork:?} but has no case in this test"),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Layout {
    /// A fusible preamble and the stack inputs run straight into the opcode, so the
    /// Shanghai+ fuser and the `PUSH1`/`PUSH2` superinstructions can take it.
    Fused,
    /// A `JUMPDEST` sits between the inputs and the opcode, which ends any fused block and
    /// breaks every `PUSHn + op` superinstruction, so the opcode runs on its own.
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

fn push_bytes(code: &mut Vec<u8>, value: u64) {
    let bytes = value.to_be_bytes();
    let skip = bytes.iter().take_while(|b| **b == 0).count().min(7);
    let width = 8 - skip;
    code.push(0x5F + width as u8);
    code.extend_from_slice(&bytes[skip..]);
}

fn build(case: &Case, op: u8, layout: Layout, reps: usize) -> Program {
    let mut code = Vec::new();
    let mut overhead = 0;
    if layout == Layout::Fused {
        code.extend_from_slice(&PREAMBLE);
        overhead += PREAMBLE_COST;
    }
    let mut op_pcs = Vec::new();
    for _ in 0..reps {
        // Length of the inputs, so `NextJumpdest` can be resolved before emitting them.
        let inputs_len: usize = case
            .args
            .iter()
            .map(|a| match a {
                Arg::Val(v) => {
                    let lead = v.to_be_bytes().iter().take_while(|b| **b == 0).count();
                    1 + 8 - lead.min(7)
                }
                Arg::NextJumpdest => 3,
            })
            .sum();
        let jd = usize::from(layout == Layout::Unfused);
        let op_pc = code.len() + inputs_len + jd;
        let dest = op_pc + 1 + case.imm.len();
        for arg in case.args.iter().rev() {
            match arg {
                Arg::Val(v) => push_bytes(&mut code, *v),
                Arg::NextJumpdest => {
                    let d = u16::try_from(dest).unwrap();
                    code.push(0x61);
                    code.extend_from_slice(&d.to_be_bytes());
                }
            }
            overhead += gas_cost::PUSHN;
        }
        if layout == Layout::Unfused {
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

/// Whether the opcode at `pc` sits inside a block the fuser would execute as one unit.
fn fused_at(code: &[u8], pc: usize) -> bool {
    let Some(table) = BasicBlockTable::analyze(code) else {
        return false;
    };
    (0..=pc).any(|start| {
        table
            .get(start)
            .is_some_and(|bb| pc < bb.end_pc as usize && start <= pc)
    })
}

#[test]
fn all_dispatch_paths_charge_gas_cost_for_every_opcode_and_fork() {
    let mut fused_ops = BTreeSet::new();
    let mut checked_exact = 0usize;
    let mut tco_runs = 0usize;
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
                        if fork >= Fork::Shanghai
                            && layout == Layout::Fused
                            && program.op_pcs.iter().all(|pc| fused_at(&program.code, *pc))
                        {
                            fused_ops.insert(op);
                        }
                        let ctx = format!(
                            "{} (0x{op:02x}) on {fork:?}, {layout:?}, x{reps}, code {:02x?}",
                            case.label, program.code
                        );

                        let mut runs = Vec::new();
                        for path in &paths {
                            if *path == Path::Tco {
                                tco_runs += 1;
                            }
                            runs.push((*path, run(fork, &program.code, *path)));
                        }

                        // Every path agrees with the plain interpreter.
                        let (_, (base_gas, base_result)) = &runs[0];
                        for (path, (gas, result)) in &runs[1..] {
                            if gas != base_gas || result.result != base_result.result {
                                failures.push(format!(
                                    "{ctx}: {path:?} consumed {gas} ({:?}), Plain consumed \
                                     {base_gas} ({:?})",
                                    result.result, base_result.result
                                ));
                            }
                        }

                        // Every path agrees with gas_cost.
                        let expected = match case.first {
                            Cost::Exact(first) => Some(
                                program.overhead
                                    + first
                                    + case.second.unwrap_or(0) * (reps as u64 - 1),
                            ),
                            Cost::AllGas => None,
                            Cost::Unchecked => continue,
                        };
                        for (path, (gas, result)) in &runs {
                            match expected {
                                Some(expected) => {
                                    checked_exact += 1;
                                    if *gas != expected {
                                        failures.push(format!(
                                            "{ctx}: {path:?} consumed {gas}, gas_cost says \
                                             {expected} ({:?})",
                                            result.result
                                        ));
                                    }
                                }
                                None => {
                                    if result.is_success() || result.gas_used == 0 {
                                        failures.push(format!(
                                            "{ctx}: {path:?} expected an exceptional halt, got \
                                             {:?} consuming {gas}",
                                            result.result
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

    // The test is only as good as the paths it reached. The fuser must have taken every
    // opcode it claims to fuse, and the TCO interpreter must have run when compiled in.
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
    #[cfg(all(
        feature = "nightly-tco",
        not(feature = "perf_opcode_timings"),
        not(target_os = "zkvm"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    assert!(tco_runs > 0, "the TCO interpreter never ran");
    let _ = tco_runs;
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

fn assemble(items: &[Asm]) -> Vec<u8> {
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
    code
}

/// The multi-opcode superinstructions of `run_dispatch_fast` and the TCO interpreter
/// (`PUSHn + MLOAD/MSTORE/JUMP/JUMPI`, `EQ/ISZERO + PUSHn + JUMPI`, `DUP2 + SWAP1`,
/// `SWAP1 + POP`) charge one literal for several opcodes. Each sequence below must cost the
/// sum of its opcodes' `gas_cost` constants on every path and every fork. Before Shanghai
/// there is no fuser, so `run_dispatch_fast`'s own superinstructions run there; from
/// Shanghai on the TCO ones run as well.
#[test]
fn superinstructions_charge_the_sum_of_their_opcodes_on_every_path() {
    use Asm::*;
    use gas_cost as g;
    const STOP: u8 = 0x00;
    const INVALID: u8 = 0xFE;
    // Grows memory to 96 bytes so the PUSH1 + MLOAD/MSTORE superinstructions stay in bounds.
    let grow = [Push1(0x2a), Push1(0x40), Op(0x52)];
    let grow_cost = 2 * g::PUSHN + ok(g::mstore(96, 0));

    let mut seqs: Vec<(String, Vec<Asm>, u64)> = vec![
        (
            "PUSH1+MLOAD in bounds".into(),
            [&grow[..], &[Push1(0x20), Op(0x51), Op(STOP)]].concat(),
            grow_cost + g::PUSHN + ok(g::mload(96, 96)),
        ),
        (
            "PUSH1+MSTORE in bounds".into(),
            [&grow[..], &[Push1(7), Push1(0x20), Op(0x52), Op(STOP)]].concat(),
            grow_cost + 2 * g::PUSHN + ok(g::mstore(96, 96)),
        ),
        (
            "PUSH1+JUMP".into(),
            vec![Push1To("a"), Op(0x56), Op(INVALID), Label("a"), Op(STOP)],
            g::PUSHN + g::JUMP + g::JUMPDEST,
        ),
        (
            "PUSH2+JUMP".into(),
            vec![Push2To("a"), Op(0x56), Op(INVALID), Label("a"), Op(STOP)],
            g::PUSHN + g::JUMP + g::JUMPDEST,
        ),
        (
            "DUP2+SWAP1".into(),
            vec![Push1(1), Push1(2), Op(0x81), Op(0x90), Op(STOP)],
            2 * g::PUSHN + g::DUPN + g::SWAPN,
        ),
        (
            "SWAP1+POP".into(),
            vec![Push1(1), Push1(2), Op(0x90), Op(0x50), Op(STOP)],
            2 * g::PUSHN + g::SWAPN + g::POP,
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
            ));
            seqs.push((
                format!("ISZERO+{push_name}+JUMPI taken={taken}"),
                vec![
                    Push1(if taken { 0 } else { 9 }),
                    Op(0x15),
                    to("a"),
                    Op(0x57),
                    Op(fallthrough),
                    Label("a"),
                    Op(STOP),
                ],
                2 * g::PUSHN + g::ISZERO + g::JUMPI + land,
            ));
        }
    }

    let mut failures = Vec::new();
    for fork in ALL_FORKS {
        for (label, items, expected) in &seqs {
            let code = assemble(items);
            for path in paths_for(fork) {
                let (gas, result) = run(fork, &code, path);
                if gas != *expected || !result.is_success() {
                    failures.push(format!(
                        "{label} on {fork:?} via {path:?}: consumed {gas} ({:?}), gas_cost says \
                         {expected}, code {code:02x?}",
                        result.result
                    ));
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
