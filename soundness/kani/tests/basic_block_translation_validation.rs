//! P1.1 / P1.G1 Alive2-Style Translation Validation for LEVM Compiled Basic-Block IR (`basic_block.rs`)
//! and Fused TCO Dispatch (`tco_dispatch.rs`).
//!
//! Deterministically proves semantic equivalence across:
//! - Default build (non-TCO, 4 distinct engines):
//!   1. **Compiled BB-IR** (`Code` with real keccak `code_hash != 0`, untraced; verified
//!      non-vacuously via `BasicBlockTable::analyze`, independent raw-EVM envelope verification
//!      `assert_bb_table_invariants`, per-PC `table.get(pc).is_some()`, AND `is_cached_compiled == true`)
//!   2. **Unfused Fast LEVM** (`Code` with `code_hash == H256::zero()`, untraced)
//!   3. **Canonical Single-Opcode LEVM** (`Code` with `code_hash == H256::zero()`,
//!      `vm.opcode_tracer.active = true`)
//!   4. **Independent Reference Oracle (`revm 43.0.3`)** (`SpecId::PRAGUE` / `SpecId::OSAKA`)
//! - `--features tco` build (3 distinct engines, avoiding duplicate TCO runs):
//!   1. **Fused TCO LEVM** (`run_dispatch_tco`, untraced; verified `!is_cached_compiled`)
//!   2. **Canonical Single-Opcode LEVM** (`vm.opcode_tracer.active = true`)
//!   3. **Independent Reference Oracle (`revm 43.0.3`)**
//!
//! Note: External tests stay strictly inside `soundness/` (zero production runtime changes).
//! Internal per-block execution-counter probes remain in `crates/vm/levm/src/basic_block.rs`
//! and `crates/vm/levm/src/tco_dispatch.rs`.

#![forbid(unsafe_code)]

use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    types::{
        AccountState, ChainConfig, Code, CodeMetadata, EIP1559Transaction, Fork, Log, Transaction,
        TxKind,
    },
};
use ethrex_crypto::{NativeCrypto, keccak::keccak_hash};
use ethrex_levm::{
    Environment,
    basic_block::{
        BasicBlockTable, FUSED_BLOCK_SENTINEL, QUICKENED_ESCAPE_SENTINEL, is_cached_compiled,
    },
    constants::STACK_LIMIT,
    db::{Database, gen_db::GeneralizedDatabase},
    errors::{DatabaseError, ExceptionalHalt, ExecutionReport, TxResult, VMError},
    tracing::LevmCallTracer,
    vm::{VM, VMType},
};
use ethrex_soundness_kani::{
    SplitMix64, assert_bb_table_invariants, compute_jumpdest_boundaries,
    compute_quickening_boundaries, reconstruct_raw_evm_block_envelope,
    verify_block_meta_against_raw_evm,
};
use revm::{
    Context, ExecuteEvm, MainBuilder, MainContext,
    context::{
        BlockEnv, CfgEnv, TxEnv,
        result::{ExecutionResult, HaltReason},
    },
    database::{CacheDB, EmptyDB},
    primitives::{
        Address as RAddress, Bytes as RBytes, TxKind as RTxKind, U256 as RU256, hardfork::SpecId,
    },
    state::{AccountInfo as RAccountInfo, Bytecode as RBytecode},
};

const SENDER_LOW: u64 = 0x1111;
const CONTRACT_LOW: u64 = 0x2222;
const COINBASE_LOW: u64 = 0x3333;
const TX_BASE_GAS: u64 = 21_000;
const BLOCK_NUMBER: u64 = 22_000_000;
const BLOCK_TIMESTAMP: u64 = 1_750_000_000;
const BLOCK_GAS_LIMIT: u64 = 30_000_000;
const BASE_FEE: u64 = 7;

#[derive(Clone)]
struct SingleContractDb {
    sender: Address,
    contract: Address,
    code: Code,
    contract_balance: U256,
}

impl Database for SingleContractDb {
    fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
        if address == self.sender {
            Ok(AccountState {
                nonce: 0,
                balance: U256::from(10u128.pow(22)),
                storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            })
        } else if address == self.contract {
            Ok(AccountState {
                nonce: 1,
                balance: self.contract_balance,
                storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                code_hash: self.code.hash,
            })
        } else {
            Ok(AccountState::default())
        }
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
            Ok(self.code.clone())
        } else {
            Ok(Code::default())
        }
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
        let length = if code_hash == self.code.hash {
            self.code.len() as u64
        } else {
            0
        };
        Ok(CodeMetadata { length })
    }
}

#[derive(Debug, Clone, Copy)]
enum LevmMode {
    Optimized,
    UnfusedFast,
    CanonicalTraced,
}

/// Auto-detects whether the linked `ethrex-levm` dependency was built with `nightly-tco`
/// (handles both isolated `make bounded-proofs` invocations AND workspace-wide feature
/// unification via `cargo test --workspace`), while enforcing explicit fail-closed CI guards
/// `ETHREX_REQUIRE_BB_IR=1` and `ETHREX_REQUIRE_TCO=1`.
fn linked_levm_uses_tco() -> bool {
    static USES_TCO: OnceLock<bool> = OnceLock::new();
    *USES_TCO.get_or_init(|| {
        let probe: &[u8] = &[0x60, 1, 0x60, 2, 0x01, 0x60, 3, 0x01, 0x00];
        let probe_hash = H256(keccak_hash(probe));
        let _ = run_levm(
            probe,
            &[],
            100_000,
            U256::zero(),
            Fork::Prague,
            LevmMode::Optimized,
        );
        let uses_tco = !is_cached_compiled(probe_hash);
        if std::env::var_os("ETHREX_REQUIRE_BB_IR").is_some() {
            assert!(
                !uses_tco,
                "ETHREX_REQUIRE_BB_IR=1 is set, but linked ethrex-levm used TCO instead of Compiled BB-IR!"
            );
        }
        if std::env::var_os("ETHREX_REQUIRE_TCO").is_some() {
            assert!(
                uses_tco,
                "ETHREX_REQUIRE_TCO=1 is set, but linked ethrex-levm did NOT use TCO!"
            );
        }
        uses_tco
    })
}

fn run_levm(
    bytecode: &[u8],
    calldata: &[u8],
    gas_limit: u64,
    value: U256,
    fork: Fork,
    mode: LevmMode,
) -> (ExecutionReport, u64, Option<u8>) {
    let sender = Address::from_low_u64_be(SENDER_LOW);
    let contract = Address::from_low_u64_be(CONTRACT_LOW);
    let coinbase = Address::from_low_u64_be(COINBASE_LOW);
    let code_hash = match mode {
        LevmMode::Optimized => H256(keccak_hash(bytecode)),
        LevmMode::UnfusedFast | LevmMode::CanonicalTraced => H256::zero(),
    };
    let code = Code::from_bytecode_unchecked(Bytes::copy_from_slice(bytecode), code_hash);
    let store = Arc::new(SingleContractDb {
        sender,
        contract,
        code,
        contract_balance: U256::from(123_456_789u64),
    });
    let mut db = GeneralizedDatabase::new(store);
    let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id: 1,
        nonce: 0,
        max_priority_fee_per_gas: U256::from(2u64),
        max_fee_per_gas: U256::from(BASE_FEE + 2),
        gas_limit,
        to: TxKind::Call(contract),
        value,
        data: Bytes::copy_from_slice(calldata),
        ..Default::default()
    });
    let mut env = Environment {
        origin: sender,
        gas_limit,
        block_gas_limit: BLOCK_GAS_LIMIT,
        block_number: BLOCK_NUMBER,
        coinbase,
        timestamp: BLOCK_TIMESTAMP,
        prev_randao: Some(H256::from_low_u64_be(0xdead_beef_cafe_1234)),
        chain_id: U256::from(1u64),
        base_fee_per_gas: U256::from(BASE_FEE),
        tx_max_fee_per_gas: Some(U256::from(BASE_FEE + 2)),
        gas_price: U256::from(BASE_FEE + 2),
        ..Default::default()
    };
    env.config.fork = fork;
    let mut vm = VM::new(
        env,
        &mut db,
        &tx,
        LevmCallTracer::disabled(),
        VMType::L1,
        &NativeCrypto,
        None,
    )
    .expect("LEVM VM::new");
    vm.debug_mode.enabled = false;
    if matches!(mode, LevmMode::CanonicalTraced) {
        vm.opcode_tracer.active = true;
        vm.opcode_tracer.cfg.disable_storage = true;
        vm.opcode_tracer.cfg.disable_stack = true;
    }
    let report = vm.execute().expect("LEVM execute");
    let pre_floor_gas = vm.pre_floor_gas_used.unwrap_or(report.gas_used);
    let last_op = vm.opcode_tracer.logs.last().map(|s| s.op);
    (report, pre_floor_gas, last_op)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NormalizedOutcome {
    Success,
    Revert,
    HaltStackUnderflow,
    HaltStackOverflow,
    HaltInvalidJump,
    HaltInvalidOpcode,
    HaltOutOfGas,
    HaltStaticViolation,
    HaltOther(String),
}

fn normalize_levm_result(res: &TxResult) -> NormalizedOutcome {
    match res {
        TxResult::Success => NormalizedOutcome::Success,
        TxResult::Revert(VMError::RevertOpcode) => NormalizedOutcome::Revert,
        TxResult::Revert(VMError::ExceptionalHalt(h)) => match h {
            ExceptionalHalt::StackUnderflow => NormalizedOutcome::HaltStackUnderflow,
            ExceptionalHalt::StackOverflow => NormalizedOutcome::HaltStackOverflow,
            ExceptionalHalt::InvalidJump => NormalizedOutcome::HaltInvalidJump,
            ExceptionalHalt::InvalidOpcode => NormalizedOutcome::HaltInvalidOpcode,
            // Memory-offset overflow (`VeryLargeNumber` / `OutOfBounds`) corresponds to
            // `HaltReason::OutOfGas(MemoryLimit)` in revm.
            ExceptionalHalt::OutOfGas
            | ExceptionalHalt::VeryLargeNumber
            | ExceptionalHalt::OutOfBounds => NormalizedOutcome::HaltOutOfGas,
            ExceptionalHalt::OpcodeNotAllowedInStaticContext => {
                NormalizedOutcome::HaltStaticViolation
            }
            other => NormalizedOutcome::HaltOther(format!("{other:?}")),
        },
        TxResult::Revert(other) => NormalizedOutcome::HaltOther(format!("{other:?}")),
    }
}

/// Checks cross-engine outcome parity between LEVM and `revm 43.0.3`.
/// Keeps `StackUnderflow` and `StackOverflow` strictly distinct EXCEPT for the exact known
/// `revm-interpreter` `dup` quirk (`revm` maps `!stack.dup(N)` underflow to `StackOverflow`),
/// restricted strictly to when the actual failing opcode recorded by `CanonicalTraced` is a `DUP*`!
fn outcomes_match_revm(
    canon_last_op: Option<u8>,
    levm_norm: &NormalizedOutcome,
    revm_norm: &NormalizedOutcome,
) -> bool {
    if levm_norm == revm_norm {
        return true;
    }
    let failed_on_dup = canon_last_op.is_some_and(|op| (0x80..=0x8f).contains(&op));
    failed_on_dup
        && *levm_norm == NormalizedOutcome::HaltStackUnderflow
        && *revm_norm == NormalizedOutcome::HaltStackOverflow
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedLog {
    address: Address,
    topics: Vec<H256>,
    data: Vec<u8>,
}

fn normalize_levm_logs(logs: &[Log]) -> Vec<NormalizedLog> {
    logs.iter()
        .map(|l| NormalizedLog {
            address: l.address,
            topics: l.topics.clone(),
            data: l.data.to_vec(),
        })
        .collect()
}

fn run_revm(
    bytecode: &[u8],
    calldata: &[u8],
    gas_limit: u64,
    value: U256,
    spec: SpecId,
) -> (NormalizedOutcome, u64, u64, Vec<u8>, Vec<NormalizedLog>) {
    let sender = Address::from_low_u64_be(SENDER_LOW);
    let contract = Address::from_low_u64_be(CONTRACT_LOW);
    let coinbase = Address::from_low_u64_be(COINBASE_LOW);

    let mut rdb = CacheDB::new(EmptyDB::default());
    let rsender = RAddress::from_slice(sender.as_bytes());
    let rcontract = RAddress::from_slice(contract.as_bytes());
    let rcoinbase = RAddress::from_slice(coinbase.as_bytes());
    rdb.insert_account_info(
        rsender,
        RAccountInfo {
            balance: RU256::from(10u128.pow(22)),
            nonce: 0,
            ..Default::default()
        },
    );
    let rcode = RBytecode::new_raw(RBytes::copy_from_slice(bytecode));
    rdb.insert_account_info(
        rcontract,
        RAccountInfo {
            balance: RU256::from(123_456_789u64),
            nonce: 1,
            code_hash: rcode.hash_slow(),
            code: Some(rcode),
            account_id: None,
        },
    );
    let mut cfg = CfgEnv::new_with_spec(spec);
    cfg.chain_id = 1;
    let block_env = BlockEnv {
        number: RU256::from(BLOCK_NUMBER),
        beneficiary: rcoinbase,
        timestamp: RU256::from(BLOCK_TIMESTAMP),
        gas_limit: BLOCK_GAS_LIMIT,
        basefee: BASE_FEE,
        prevrandao: Some(revm::primitives::B256::from_slice(
            H256::from_low_u64_be(0xdead_beef_cafe_1234).as_bytes(),
        )),
        ..Default::default()
    };
    let revm_tx = TxEnv {
        tx_type: 2,
        caller: rsender,
        gas_limit,
        gas_price: u128::from(BASE_FEE + 2),
        gas_priority_fee: Some(2),
        kind: RTxKind::Call(rcontract),
        value: RU256::from_be_bytes(value.to_big_endian()),
        data: RBytes::copy_from_slice(calldata),
        nonce: 0,
        chain_id: Some(1),
        ..Default::default()
    };

    let mut evm = Context::mainnet()
        .with_db(rdb)
        .with_cfg(cfg)
        .with_block(block_env)
        .build_mainnet();
    let res = evm.transact_one(revm_tx).expect("revm transact_one");
    match res {
        ExecutionResult::Success {
            gas, output, logs, ..
        } => {
            let nlogs = logs
                .into_iter()
                .map(|l| NormalizedLog {
                    address: Address::from_slice(l.address.as_slice()),
                    topics: l
                        .data
                        .topics()
                        .iter()
                        .map(|t| H256::from_slice(t.as_slice()))
                        .collect(),
                    data: l.data.data.to_vec(),
                })
                .collect();
            (
                NormalizedOutcome::Success,
                gas.tx_gas_used(),
                gas.total_gas_spent(),
                output.into_data().to_vec(),
                nlogs,
            )
        }
        ExecutionResult::Revert { gas, output, .. } => (
            NormalizedOutcome::Revert,
            gas.tx_gas_used(),
            gas.total_gas_spent(),
            output.to_vec(),
            Vec::new(),
        ),
        ExecutionResult::Halt { reason, gas, .. } => {
            let norm = match reason {
                HaltReason::StackUnderflow => NormalizedOutcome::HaltStackUnderflow,
                HaltReason::StackOverflow => NormalizedOutcome::HaltStackOverflow,
                HaltReason::InvalidJump => NormalizedOutcome::HaltInvalidJump,
                HaltReason::InvalidFEOpcode
                | HaltReason::OpcodeNotFound
                | HaltReason::NotActivated => NormalizedOutcome::HaltInvalidOpcode,
                HaltReason::OutOfGas(_) => NormalizedOutcome::HaltOutOfGas,
                HaltReason::StateChangeDuringStaticCall => NormalizedOutcome::HaltStaticViolation,
                other => NormalizedOutcome::HaltOther(format!("{other:?}")),
            };
            (
                norm,
                gas.tx_gas_used(),
                gas.total_gas_spent(),
                Vec::new(),
                Vec::new(),
            )
        }
    }
}

/// Executes `bytecode` across all distinct active engines:
/// - Default (non-TCO): `Compiled BB-IR ≡ Unfused Fast ≡ Canonical Traced ≡ revm 43.0.3`
/// - `--features tco`: `Fused TCO ≡ Canonical Traced ≡ revm 43.0.3`
///
/// Also verifies independent raw-EVM gas/stack envelope soundness (`assert_bb_table_invariants`)
/// whenever `BasicBlockTable::analyze` produces a table, and checks every required entry PC in
/// `required_block_pcs` actually starts a compiled block!
#[allow(clippy::too_many_arguments)]
fn assert_engine_parity(
    label: &str,
    bytecode: &[u8],
    calldata: &[u8],
    gas_limit: u64,
    value: U256,
    fork: Fork,
    require_compiled: bool,
    required_block_pcs: &[usize],
) -> ExecutionReport {
    let table_opt = BasicBlockTable::analyze(bytecode);
    if let Some(table) = &table_opt {
        assert_bb_table_invariants(bytecode, table);
        for &pc in required_block_pcs {
            assert!(
                table.get(pc).is_some(),
                "{label}: expected compiled basic block starting at pc={pc}, but BasicBlockTable::get({pc}) was None!"
            );
        }
    } else {
        assert!(
            !require_compiled && required_block_pcs.is_empty(),
            "{label}: expected BasicBlockTable::analyze to compile at least one fused block!"
        );
    }

    let (opt, opt_pre_floor, _) = run_levm(
        bytecode,
        calldata,
        gas_limit,
        value,
        fork,
        LevmMode::Optimized,
    );
    let (canon, canon_pre_floor, canon_last_op) = run_levm(
        bytecode,
        calldata,
        gas_limit,
        value,
        fork,
        LevmMode::CanonicalTraced,
    );

    let uses_tco = linked_levm_uses_tco();
    if require_compiled {
        assert!(
            bytecode.len() >= 8,
            "{label}: bytecode length {} < 8 (below LEVM BB-IR compile threshold)",
            bytecode.len()
        );
        let code_hash = H256(keccak_hash(bytecode));
        if !uses_tco {
            assert!(
                is_cached_compiled(code_hash),
                "{label}: Compiled BB-IR global cache was NOT populated for code_hash={code_hash:#x}!"
            );
        } else {
            assert!(
                !is_cached_compiled(code_hash),
                "{label}: under TCO dispatch, expected TCO to bypass BB-IR cache!"
            );
        }
    }

    // 1. Exact LEVM bit-for-bit parity (`Optimized == CanonicalTraced`, plus `UnfusedFast` on non-TCO),
    //    including EXACT pre-floor execution gas (`vm.pre_floor_gas_used`) so EIP-7623 can never mask
    //    even a 1-gas discrepancy!
    assert_eq!(
        opt.result, canon.result,
        "{label}: Optimized vs Canonical Traced TxResult diverged!"
    );
    assert_eq!(
        opt.gas_used, canon.gas_used,
        "{label}: Optimized vs Canonical Traced gas_used diverged!"
    );
    assert_eq!(
        opt_pre_floor, canon_pre_floor,
        "{label}: Optimized vs Canonical Traced pre-floor execution gas diverged!"
    );
    assert_eq!(
        opt.gas_spent, canon.gas_spent,
        "{label}: Optimized vs Canonical Traced gas_spent diverged!"
    );
    assert_eq!(
        opt.output, canon.output,
        "{label}: Optimized vs Canonical Traced output diverged!"
    );
    assert_eq!(
        opt.logs, canon.logs,
        "{label}: Optimized vs Canonical Traced logs diverged!"
    );

    if !uses_tco {
        let (fast, fast_pre_floor, _) = run_levm(
            bytecode,
            calldata,
            gas_limit,
            value,
            fork,
            LevmMode::UnfusedFast,
        );
        assert_eq!(
            fast.result, canon.result,
            "{label}: Unfused Fast vs Canonical Traced TxResult diverged!"
        );
        assert_eq!(
            fast.gas_used, canon.gas_used,
            "{label}: Unfused Fast vs Canonical Traced gas_used diverged!"
        );
        assert_eq!(
            fast_pre_floor, canon_pre_floor,
            "{label}: Unfused Fast vs Canonical Traced pre-floor execution gas diverged!"
        );
        assert_eq!(
            fast.output, canon.output,
            "{label}: Unfused Fast vs Canonical Traced output diverged!"
        );
        assert_eq!(
            fast.logs, canon.logs,
            "{label}: Unfused Fast vs Canonical Traced logs diverged!"
        );
    }

    // 2. Independent `revm 43.0.3` reference oracle parity (outcome, floored & pre-floor gas,
    //    output, and logs).
    let spec = match fork {
        Fork::Osaka => SpecId::OSAKA,
        _ => SpecId::PRAGUE,
    };
    let (revm_outcome, revm_gas, revm_pre_floor, revm_out, revm_logs) =
        run_revm(bytecode, calldata, gas_limit, value, spec);
    let levm_norm = normalize_levm_result(&opt.result);
    assert!(
        outcomes_match_revm(canon_last_op, &levm_norm, &revm_outcome),
        "{label}: LEVM vs revm outcome diverged (levm={:?}, revm={revm_outcome:?}, last_op={canon_last_op:#x?})!",
        opt.result
    );
    assert_eq!(
        opt.gas_used, revm_gas,
        "{label}: LEVM vs revm gas_used diverged (levm={}, revm={revm_gas})!",
        opt.gas_used
    );
    assert_eq!(
        opt_pre_floor, revm_pre_floor,
        "{label}: LEVM vs revm PRE-FLOOR gas diverged (levm={opt_pre_floor}, revm={revm_pre_floor})!"
    );
    assert_eq!(
        opt.output.as_ref(),
        revm_out.as_slice(),
        "{label}: LEVM vs revm output bytes diverged!"
    );
    assert_eq!(
        normalize_levm_logs(&opt.logs),
        revm_logs,
        "{label}: LEVM vs revm logs diverged!"
    );

    opt
}

fn push1(buf: &mut Vec<u8>, v: u8) {
    buf.push(0x60);
    buf.push(v);
}

fn push2(buf: &mut Vec<u8>, v: u16) {
    buf.push(0x61);
    buf.extend_from_slice(&v.to_be_bytes());
}

fn push4(buf: &mut Vec<u8>, v: u32) {
    buf.push(0x63);
    buf.extend_from_slice(&v.to_be_bytes());
}

fn push32(buf: &mut Vec<u8>, v: U256) {
    buf.push(0x7f);
    buf.extend_from_slice(&v.to_big_endian());
}

fn emit_mstore_return_top(buf: &mut Vec<u8>) {
    buf.push(0x5f); // PUSH0
    buf.push(0x52); // MSTORE
    push1(buf, 0x20); // 32
    buf.push(0x5f); // PUSH0
    buf.push(0xf3); // RETURN
}

// ===========================================================================
// Test 1: Exhaustive Micro-Op Fusion, Peephole, Envelope Oracle, Terminator & Sentinel Escaping
// ===========================================================================

#[test]
fn bb_ir_all_microop_fusions_and_peepholes_translation_validation() {
    let gas = 500_000u64;
    let val = U256::from(42_000u64);

    // 1.0 Independent raw-EVM envelope oracle self-test (P0-1 planted corruption rejection +
    //     EIP-8024 1-byte immediate `[0x5f, 0x5f, 0x5f, 0xe6, 0xee, 0, 0, 0]` AND
    //     quickening-vs-JUMPDEST boundary divergence `[0x5f, 0x60, 0x07, 0x56, 0xe6, 0x60, 0x60, 0x5b]`).
    {
        // EIP-8024 quickening regression vector 1: 3x PUSH0 block + EIP-8024 `0xE6` (1-byte imm `0xEE`).
        let eip8024_vec1 = [0x5fu8, 0x5f, 0x5f, 0xe6, 0xee, 0x00, 0x00, 0x00];
        let tbl1 = BasicBlockTable::analyze(&eip8024_vec1)
            .expect("EIP-8024 regression vector 1 compiles prefix block");
        assert_bb_table_invariants(&eip8024_vec1, &tbl1);

        // EIP-8024 quickening vs JUMPDEST regression vector 2:
        // `PUSH0; PUSH1 7; JUMP; 0xE6; PUSH1 0x60; JUMPDEST` — PC 7 is a valid PUSH-only JUMPDEST
        // even though quickening skips 1 byte after `0xE6`!
        let eip8024_vec2 = [0x5fu8, 0x60, 0x07, 0x56, 0xe6, 0x60, 0x60, 0x5b];
        let tbl2 = BasicBlockTable::analyze(&eip8024_vec2)
            .expect("EIP-8024 regression vector 2 compiles PUSH0+PUSH1 7+JUMP");
        assert_bb_table_invariants(&eip8024_vec2, &tbl2);

        // Truncated trailing `PUSH32` regression (relies on exact 33-byte zero STOP padding in
        // `table.quickened()[code.len()..]`!):
        let trunc_push32 = [0x60u8, 1, 0x60, 2, 0x01, 0x50, 0x7f, 0xde, 0xad];
        let tbl_trunc = BasicBlockTable::analyze(&trunc_push32)
            .expect("truncated trailing PUSH32 compiles cleanly");
        assert_bb_table_invariants(&trunc_push32, &tbl_trunc);
        let _ = assert_engine_parity(
            "peephole_truncated_trailing_push32",
            &trunc_push32,
            &[],
            gas,
            val,
            Fork::Prague,
            true,
            &[0],
        );

        // Planted metadata corruption checks on an 8-`ADD` block (`gas=24, min_stack=9, max_growth=0`):
        let eight_adds = [0x01u8; 8];
        let add_tbl = BasicBlockTable::analyze(&eight_adds).expect("8-ADD block compiles");
        assert_bb_table_invariants(&eight_adds, &add_tbl);
        let good = add_tbl.get(0).expect("meta at 0");
        assert_eq!((good.gas, good.min_stack, good.max_growth), (24, 9, 0));
        let q_bounds = compute_quickening_boundaries(&eight_adds);
        let jd_bounds = compute_jumpdest_boundaries(&eight_adds);
        let mut bad_gas = good;
        bad_gas.gas -= 1;
        assert!(
            verify_block_meta_against_raw_evm(&eight_adds, &q_bounds, &jd_bounds, 0, bad_gas)
                .is_err()
        );
        let mut bad_min = good;
        bad_min.min_stack -= 1;
        assert!(
            verify_block_meta_against_raw_evm(&eight_adds, &q_bounds, &jd_bounds, 0, bad_min)
                .is_err()
        );
        let mut bad_max = good;
        bad_max.max_growth += 1;
        assert!(
            verify_block_meta_against_raw_evm(&eight_adds, &q_bounds, &jd_bounds, 0, bad_max)
                .is_err()
        );
        let mut bad_end = good;
        bad_end.end_pc -= 1;
        assert!(
            verify_block_meta_against_raw_evm(&eight_adds, &q_bounds, &jd_bounds, 0, bad_end)
                .is_err()
        );
    }

    // 1a. Compile-time constant folding (Solidity's `(1 << 160) - 1` address mask with non-zero
    //     high 96 bits AND non-zero low 160 bits!) + immediate-folded ALU/cmp/bitwise/shift +
    //     large-constant `AddConst`/`AndConst`/`OrConst`/`XorConst`/`EqConst` (both match & non-match!).
    {
        // Dedicated non-vacuous address-mask check: `(1 << 160) - 1` preserves low 160 bits and
        // strips high 96 bits!
        let mut mask_code = Vec::new();
        mask_code.push(0x5f);
        mask_code.push(0x35); // CALLDATALOAD(0)
        push1(&mut mask_code, 1);
        push1(&mut mask_code, 1);
        push1(&mut mask_code, 160);
        mask_code.push(0x1b); // SHL(160, 1)
        mask_code.push(0x03); // SUB(1<<160, 1)
        mask_code.push(0x16); // AND
        emit_mstore_return_top(&mut mask_code);

        let mut cd_a = [0u8; 32];
        cd_a[..12].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef, 0xaa, 0xbb, 0xcc, 0xdd, 1, 2, 3, 4]);
        cd_a[12..].copy_from_slice(&[0x11; 20]);
        let mut cd_b = cd_a;
        cd_b[0] ^= 0xff; // flip high-96 bits -> masked output MUST remain identical!
        let mut cd_c = cd_a;
        cd_c[31] ^= 0x01; // flip low-160 bit -> masked output MUST change!

        let rep_a = assert_engine_parity(
            "peephole_addr_mask_a",
            &mask_code,
            &cd_a,
            gas,
            val,
            Fork::Prague,
            true,
            &[0],
        );
        let rep_b = assert_engine_parity(
            "peephole_addr_mask_b",
            &mask_code,
            &cd_b,
            gas,
            val,
            Fork::Prague,
            true,
            &[0],
        );
        let rep_c = assert_engine_parity(
            "peephole_addr_mask_c",
            &mask_code,
            &cd_c,
            gas,
            val,
            Fork::Prague,
            true,
            &[0],
        );
        let out_a = U256::from_big_endian(&rep_a.output);
        let out_b = U256::from_big_endian(&rep_b.output);
        let out_c = U256::from_big_endian(&rep_c.output);
        assert!(
            !out_a.is_zero(),
            "address mask test must produce non-zero output"
        );
        assert_eq!(out_a, out_b, "high-96 bits must be masked off");
        assert_ne!(out_a, out_c, "low-160 bits must be preserved");

        // Full immediate-folded ALU + const-pool (`AddConst`, `AndConst`, `OrConst`, `XorConst`, `EqConst`):
        let eq_const_target = (U256::from(0x0123_4567_89ab_cdefu64) << 128usize)
            | U256::from(0xfedc_ba98_7654_3210u64);
        let mut code = Vec::new();
        code.push(0x5f);
        code.push(0x35); // CALLDATALOAD(0) -> [x]
        code.push(0x80); // DUP1 -> [x, x]
        push32(&mut code, eq_const_target);
        code.push(0x14); // EqConst(eq_const_target, x) -> [x, is_eq]
        code.push(0x90); // SWAP1 -> [is_eq, x]
        push1(&mut code, 17);
        code.push(0x01); // AddImm
        push1(&mut code, 9);
        code.push(0x03); // RevSubImm (9 - x1)
        push1(&mut code, 3);
        code.push(0x90); // SWAP1
        code.push(0x03); // SubImm (x2 - 3)
        push1(&mut code, 5);
        code.push(0x02); // MulImm
        push4(&mut code, 0x0f0f_f0f0);
        code.push(0x16); // AndImm
        push2(&mut code, 0xbeef);
        code.push(0x17); // OrImm
        push4(&mut code, 0x1234_5678);
        code.push(0x18); // XorImm
        push1(&mut code, 4);
        code.push(0x1b); // ShlImm
        push1(&mut code, 2);
        code.push(0x1c); // ShrImm
        push1(&mut code, 1);
        code.push(0x1d); // SarImm
        code.push(0x80);
        push1(&mut code, 31);
        code.push(0x1a); // ByteImm
        code.push(0x01);
        push32(&mut code, U256::from(0x1122_3344_5566_7788u64) << 128usize);
        code.push(0x01); // AddConst
        push32(&mut code, (U256::one() << 200usize) - U256::one());
        code.push(0x16); // AndConst
        push32(&mut code, U256::from(0xaa55u64) << 96usize);
        code.push(0x17); // OrConst
        push32(&mut code, U256::from(0x55aau64) << 112usize);
        code.push(0x18); // XorConst
        code.push(0x80);
        push2(&mut code, 0x1234);
        code.push(0x10); // LtImm
        code.push(0x15); // ISZERO
        code.push(0x19); // NOT
        code.push(0x18); // XOR
        code.push(0x80);
        push2(&mut code, 0x5678);
        code.push(0x11); // GtImm
        code.push(0x01);
        code.push(0x80);
        push1(&mut code, 7);
        code.push(0x14); // EqImm
        code.push(0x01);
        // Write BOTH `acc` (slot 0) and `is_eq` (slot 32) so EqConst is independently observable!
        code.push(0x5f);
        code.push(0x52); // MSTORE(0, acc)
        push1(&mut code, 32);
        code.push(0x52); // MSTORE(32, is_eq)
        push1(&mut code, 64);
        code.push(0x5f);
        code.push(0xf3); // RETURN(0, 64)

        let eq_cd = eq_const_target.to_big_endian();
        let rep_match = assert_engine_parity(
            "peephole_imm_and_const_pool_eq_match",
            &code,
            &eq_cd,
            gas,
            val,
            Fork::Prague,
            true,
            &[0],
        );
        assert_eq!(
            U256::from_big_endian(&rep_match.output[32..64]),
            U256::one()
        );

        let rep_nomatch = assert_engine_parity(
            "peephole_imm_and_const_pool_eq_nomatch",
            &code,
            &cd_a,
            gas,
            val,
            Fork::Prague,
            true,
            &[0],
        );
        assert_eq!(
            U256::from_big_endian(&rep_nomatch.output[32..64]),
            U256::zero()
        );
    }

    // 1b. Non-vacuous, individually observable runtime fixtures for:
    //     - `PopN(3)` (3 consecutive POPs after non-dead runtime ALU results, never folded as dead DUP/PUSH)
    //     - `Swap1Pop`, `Swap2Pop`, `Swap2Swap1`, `Dup2Swap1` on UNEQUAL distinct runtime words `[a, b, c, d]`
    //     - `DupAdd`, `DupSub`, `DupAnd`, `DupEq` on TWO UNEQUAL runtime operands (`DUP2; op`, where
    //       `a & b != a && a & b != b`!)
    //     - Dynamic non-immediate `CalldataLoad` (computed runtime offset via `ADD`, never `CalldataLoadImm`!)
    //     - Dead-op elimination (`PUSH+POP`, `DUP+POP`, `SWAP1+SWAP1`, `SWAP2+SWAP2`)
    {
        let word_a = U256::from(0x0f0f_1234_5678_9abcu64);
        let word_b = U256::from(0x3333_fedc_ba98_7654u64);
        let word_c = U256::from(0x5555_aaaa_1111_2222u64);
        let word_d = U256::from(0x7777_8888_9999_0001u64);
        assert_ne!(word_a & word_b, word_a);
        assert_ne!(word_a & word_b, word_b);
        let mut cd = [0u8; 128];
        cd[0..32].copy_from_slice(&word_a.to_big_endian());
        cd[32..64].copy_from_slice(&word_b.to_big_endian());
        cd[64..96].copy_from_slice(&word_c.to_big_endian());
        cd[96..128].copy_from_slice(&word_d.to_big_endian());

        // Fixture 1b-i: `PopN(3)` after 3 non-eliminable runtime ALU computations (`CALLDATALOAD + k`)!
        let mut popn_code = Vec::new();
        push1(&mut popn_code, 96);
        popn_code.push(0x35); // [d]
        for (off, k) in [(0u8, 1u8), (32, 2), (64, 3)] {
            push1(&mut popn_code, off);
            popn_code.push(0x35);
            push1(&mut popn_code, k);
            popn_code.push(0x01); // runtime AddImm -> NOT a dead PUSH or DUP!
        }
        popn_code.push(0x50);
        popn_code.push(0x50);
        popn_code.push(0x50); // PopN(3) -> leaves [d]
        emit_mstore_return_top(&mut popn_code);
        let rep = assert_engine_parity(
            "peephole_runtime_popn3",
            &popn_code,
            &cd,
            gas,
            val,
            Fork::Prague,
            true,
            &[0],
        );
        assert_eq!(U256::from_big_endian(&rep.output), word_d);

        // Fixture 1b-ii: `Swap1Pop`, `Swap2Pop`, `Swap2Swap1`, `Dup2Swap1` on UNEQUAL runtime words!
        // Pre-expand memory to 288 bytes BEFORE the `JUMPDEST` barrier so NONE of the subsequent
        // `MSTORE`s trigger a cold `MemGrow` bailout that would bypass `Swap2Pop`/`Swap2Swap1`/`Dup2Swap1`!
        let mut perm_code = Vec::new();
        perm_code.push(0x5f); // PUSH0
        push2(&mut perm_code, 256);
        perm_code.push(0x52); // MSTORE(256, 0) -> expands memory to 288 bytes upfront!
        let perm_pc = perm_code.len();
        perm_code.push(0x5b); // JUMPDEST barrier -> compiled block starts with 288B memory already allocated!
        // Dead-op elimination prefix:
        push1(&mut perm_code, 77);
        perm_code.push(0x50);
        // Swap1Pop on [a, b] (top = b): SWAP1 -> [b, a], POP -> [b]
        push1(&mut perm_code, 0);
        perm_code.push(0x35); // a
        push1(&mut perm_code, 32);
        perm_code.push(0x35); // b
        perm_code.push(0x90); // SWAP1
        perm_code.push(0x50); // POP -> leaves b
        push1(&mut perm_code, 0);
        perm_code.push(0x52); // slot 0 = b (in-bounds fast path!)
        // Swap2Pop on [a, b, c] (top = c): SWAP2 -> [c, b, a], POP -> [c, b] (top = b)
        push1(&mut perm_code, 0);
        perm_code.push(0x35); // a
        push1(&mut perm_code, 32);
        perm_code.push(0x35); // b
        push1(&mut perm_code, 64);
        perm_code.push(0x35); // c
        perm_code.push(0x91); // SWAP2
        perm_code.push(0x50); // POP -> [c, b]
        push1(&mut perm_code, 32);
        perm_code.push(0x52); // slot 32 = b (in-bounds fast path!)
        push1(&mut perm_code, 64);
        perm_code.push(0x52); // slot 64 = c (in-bounds fast path!)
        // Swap2Swap1 on [a, b, c] (top = c): SWAP2 -> [c, b, a], SWAP1 -> [c, a, b] (top = b)
        push1(&mut perm_code, 0);
        perm_code.push(0x35); // a
        push1(&mut perm_code, 32);
        perm_code.push(0x35); // b
        push1(&mut perm_code, 64);
        perm_code.push(0x35); // c
        perm_code.push(0x91); // SWAP2
        perm_code.push(0x90); // SWAP1 -> [c, a, b]
        push1(&mut perm_code, 96);
        perm_code.push(0x52); // slot 96 = b (in-bounds fast path!)
        push1(&mut perm_code, 128);
        perm_code.push(0x52); // slot 128 = a (in-bounds fast path!)
        push1(&mut perm_code, 160);
        perm_code.push(0x52); // slot 160 = c (in-bounds fast path!)
        // Dup2Swap1 on [a, d] (top = d): DUP2 -> [a, d, a], SWAP1 -> [a, a, d] (top = d)
        push1(&mut perm_code, 0);
        perm_code.push(0x35); // a
        push1(&mut perm_code, 96);
        perm_code.push(0x35); // d
        perm_code.push(0x81); // DUP2
        perm_code.push(0x90); // SWAP1 -> [a, a, d]
        push1(&mut perm_code, 192);
        perm_code.push(0x52); // slot 192 = d (in-bounds fast path!)
        push1(&mut perm_code, 224);
        perm_code.push(0x52); // slot 224 = a (in-bounds fast path!)
        push2(&mut perm_code, 256);
        perm_code.push(0x52); // slot 256 = a (in-bounds fast path!)
        push2(&mut perm_code, 288);
        perm_code.push(0x5f);
        perm_code.push(0xf3); // RETURN(0, 288)
        let rep = assert_engine_parity(
            "peephole_runtime_swap_dup_permutations_unequal",
            &perm_code,
            &cd,
            gas,
            val,
            Fork::Prague,
            true,
            &[perm_pc],
        );
        assert_eq!(U256::from_big_endian(&rep.output[0..32]), word_b);
        assert_eq!(U256::from_big_endian(&rep.output[32..64]), word_b);
        assert_eq!(U256::from_big_endian(&rep.output[64..96]), word_c);
        assert_eq!(U256::from_big_endian(&rep.output[96..128]), word_b);
        assert_eq!(U256::from_big_endian(&rep.output[128..160]), word_a);
        assert_eq!(U256::from_big_endian(&rep.output[160..192]), word_c);
        assert_eq!(U256::from_big_endian(&rep.output[192..224]), word_d);
        assert_eq!(U256::from_big_endian(&rep.output[224..256]), word_a);
        assert_eq!(U256::from_big_endian(&rep.output[256..288]), word_a);

        // Fixture 1b-iii: `DupAdd`, `DupSub`, `DupAnd`, `DupEq` using `DUP2` on TWO UNEQUAL words `(a, b)`!
        // Pre-expand memory to 128 bytes BEFORE the `JUMPDEST` barrier so NONE of `MSTORE(0..96)`
        // trigger cold `MemGrow` bailout mid-block!
        let mut dup_alu_code = Vec::new();
        dup_alu_code.push(0x5f);
        push1(&mut dup_alu_code, 96);
        dup_alu_code.push(0x52); // MSTORE(96, 0) -> expands memory to 128 bytes upfront!
        let dup_alu_pc = dup_alu_code.len();
        dup_alu_code.push(0x5b); // JUMPDEST barrier -> compiled block runs 100% in-bounds!
        push1(&mut dup_alu_code, 0);
        dup_alu_code.push(0x35); // [a]
        push1(&mut dup_alu_code, 32);
        dup_alu_code.push(0x35); // [a, b]
        dup_alu_code.push(0x81);
        dup_alu_code.push(0x01); // DupAdd(depth=1)
        push1(&mut dup_alu_code, 0);
        dup_alu_code.push(0x52); // slot 0 = a + b (in-bounds!)
        push1(&mut dup_alu_code, 32);
        dup_alu_code.push(0x35);
        dup_alu_code.push(0x81);
        dup_alu_code.push(0x03); // DupSub(depth=1)
        push1(&mut dup_alu_code, 32);
        dup_alu_code.push(0x52); // slot 32 = a - b (in-bounds!)
        push1(&mut dup_alu_code, 32);
        dup_alu_code.push(0x35);
        dup_alu_code.push(0x81);
        dup_alu_code.push(0x16); // DupAnd(depth=1)
        push1(&mut dup_alu_code, 64);
        dup_alu_code.push(0x52); // slot 64 = a & b (in-bounds!)
        push1(&mut dup_alu_code, 32);
        dup_alu_code.push(0x35);
        dup_alu_code.push(0x81);
        dup_alu_code.push(0x14); // DupEq(depth=1)
        push1(&mut dup_alu_code, 96);
        dup_alu_code.push(0x52); // slot 96 = (a == b) (in-bounds!)
        push1(&mut dup_alu_code, 128);
        dup_alu_code.push(0x5f);
        dup_alu_code.push(0xf3); // RETURN(0, 128)
        let rep = assert_engine_parity(
            "peephole_runtime_dup_add_sub_and_eq_unequal",
            &dup_alu_code,
            &cd,
            gas,
            val,
            Fork::Prague,
            true,
            &[dup_alu_pc],
        );
        assert_eq!(
            U256::from_big_endian(&rep.output[0..32]),
            word_a.overflowing_add(word_b).0
        );
        assert_eq!(
            U256::from_big_endian(&rep.output[32..64]),
            word_a.overflowing_sub(word_b).0
        );
        assert_eq!(U256::from_big_endian(&rep.output[64..96]), word_a & word_b);
        assert_eq!(U256::from_big_endian(&rep.output[96..128]), U256::zero());

        // Fixture 1b-iv: Dynamic non-immediate `CalldataLoad` (`CALLDATALOAD` preceded by runtime `ADD`,
        // NOT a constant push -> forces `MicroOpKind::CalldataLoad` instead of `CalldataLoadImm`!)
        let mut dyn_cd_code = Vec::new();
        dyn_cd_code.push(0x5f);
        dyn_cd_code.push(0x35); // CALLDATALOAD(0) = offset selector
        push1(&mut dyn_cd_code, 0x3f);
        dyn_cd_code.push(0x16); // & 63
        push1(&mut dyn_cd_code, 32);
        dyn_cd_code.push(0x01); // runtime ADD -> dynamic offset in 32..=95!
        dyn_cd_code.push(0x35); // dynamic CALLDATALOAD!
        emit_mstore_return_top(&mut dyn_cd_code);
        for off_byte in [0u8, 32u8, 64u8] {
            let mut dyn_cd = cd;
            dyn_cd[0..32].copy_from_slice(&U256::from(off_byte).to_big_endian());
            let rep = assert_engine_parity(
                &format!("peephole_dynamic_calldataload_off_{off_byte}"),
                &dyn_cd_code,
                &dyn_cd,
                gas,
                val,
                Fork::Prague,
                true,
                &[0],
            );
            assert_eq!(rep.result, TxResult::Success);
            assert_eq!(rep.output.len(), 32);
        }
    }

    // 1c. All 13 pure BB-IR env pushes INCLUDING `PC` (`0x58`), plus `CalldataSelector`
    //     (`CALLDATALOAD(0) >> 0xe0`), each stored in its OWN 32-byte slot (448 bytes total —
    //     zero XOR cancellation across `ORIGIN`/`CALLER`/`PC`!), with memory pre-expanded to
    //     448 bytes BEFORE the `JUMPDEST` barrier so ALL 13 env pushes execute inside the
    //     compiled block with ZERO `MemGrow` bailout! Plus `LOG1` verifying log parity vs `revm`!
    {
        let mut code = Vec::new();
        // Pre-expand memory to 448 bytes BEFORE the compiled env-push block!
        code.push(0x5f); // PUSH0
        push2(&mut code, 416);
        code.push(0x52); // MSTORE(416, 0) -> memory is now 448 bytes!
        let env_block_pc = code.len();
        code.push(0x5b); // JUMPDEST barrier -> compiled block starts with 448B memory already allocated!
        // Slot 0: CalldataSelector
        code.push(0x5f);
        code.push(0x35); // CALLDATALOAD(0)
        push1(&mut code, 0xe0);
        code.push(0x1c); // SHR -> CalldataSelector
        code.push(0x80); // DUP1 keep topic for LOG1
        code.push(0x5f);
        code.push(0x52); // MSTORE(0, selector) (in-bounds fast path!)
        // Slots 1..=13: EVERY SINGLE ONE of the 13 pure BB-IR env pushes stored separately (in-bounds!)
        let env_ops = [
            0x30u8, // ADDRESS
            0x32,   // ORIGIN
            0x33,   // CALLER
            0x34,   // CALLVALUE
            0x36,   // CALLDATASIZE
            0x38,   // CODESIZE
            0x3a,   // GASPRICE
            0x3d,   // RETURNDATASIZE
            0x43,   // NUMBER
            0x46,   // CHAINID
            0x48,   // BASEFEE
            0x58,   // PC (explicitly individually observable!)
            0x59,   // MSIZE
        ];
        for (idx, &env_op) in env_ops.iter().enumerate() {
            code.push(env_op);
            push2(&mut code, ((idx + 1) * 32) as u16);
            code.push(0x52); // MSTORE((idx+1)*32, env) (in-bounds fast path!)
        }
        // Emit LOG1(0, 448, topic=selector) + RETURN(0, 448)
        push2(&mut code, 448);
        code.push(0x5f);
        code.push(0xa1); // LOG1(offset=0, size=448, topic=selector)
        push2(&mut code, 448);
        code.push(0x5f);
        code.push(0xf3); // RETURN(0, 448)

        for cd in [
            &[][..],
            &[0xa9, 0x05][..],
            &[0xa9, 0x05, 0x9c, 0xbb, 0x11, 0x22, 0x33, 0x44][..],
        ] {
            let rep = assert_engine_parity(
                "peephole_all_13_env_pushes_incl_pc_and_log1",
                &code,
                cd,
                gas,
                val,
                Fork::Prague,
                true,
                &[env_block_pc],
            );
            assert_eq!(rep.result, TxResult::Success);
            assert_eq!(rep.output.len(), 448);
            assert_eq!(rep.logs.len(), 1);
            // Verify PC slot (index 12 -> offset 12*32 = 384) is non-zero!
            assert!(!U256::from_big_endian(&rep.output[384..416]).is_zero());
        }
    }

    // 1d. Dedicated Memory Fixture with EXPLICIT `JUMPDEST` block boundaries AND 100% observable
    //     intermediate memory values (fixes P1-4 & P1-5!):
    //     - Block 1 (`pc = 0`): initial `MstoreImm(0, 0x1122_3344)` triggers cold `MemGrow` (`0 -> 32`).
    //     - Block 2 (`fast_mem_pc`): strictly in-bounds compiled `MloadImm(0)` -> `sum` -> `MstoreImm(0, sum)`
    //       -> dynamic `Mload(dyn_0)` (kept as `dyn_loaded`, NEVER popped!) -> dynamic `Mstore(dyn_0, dyn_loaded ^ 0x7788_99aa)`!
    //     - Block 3 (`grow2_pc`): dynamic `Mstore(off, 0xcafe_babe)` (`off=0` fast path, `off=128/496` second `MemGrow`!).
    //     - Block 4 (`read_after_grow2_pc`): in-bounds `Mload(off)` + `MloadImm(0)`, returning ALL 4 distinct
    //       words `[sum, dyn_loaded, mload_off, mload_0]` (128 bytes — zero overwritten-before-observed stores!).
    {
        let mut code = Vec::new();
        // Block 1 (pc=0): cold MemGrow 0 -> 32
        push4(&mut code, 0x1122_3344);
        push1(&mut code, 0);
        code.push(0x52); // MstoreImm(0) -> MemGrow!

        // Block 2 (fast_mem_pc): strictly in-bounds compiled MloadImm/MstoreImm/Mload/Mstore!
        let fast_mem_pc = code.len();
        code.push(0x5b); // JUMPDEST
        push1(&mut code, 0);
        code.push(0x51); // MloadImm(0) -> 0x1122_3344 (fast path!)
        push4(&mut code, 0x5566_7788);
        code.push(0x01); // sum = 0x6688_aacc
        code.push(0x80); // DUP1 -> keep `sum` on stack!
        push1(&mut code, 0);
        code.push(0x52); // MstoreImm(0, sum) -> fast path! (stack: [sum])
        // Dynamic offset = CALLDATALOAD(0) & 0x0 (always 0 -> strictly in-bounds dynamic Mload/Mstore!)
        code.push(0x5f);
        code.push(0x35);
        push1(&mut code, 0);
        code.push(0x16); // [sum, 0]
        code.push(0x80); // [sum, 0, 0]
        code.push(0x51); // dynamic Mload(0) -> reads `sum` back! (stack: [sum, 0, dyn_loaded])
        code.push(0x80); // [sum, 0, dyn_loaded, dyn_loaded]
        push4(&mut code, 0x7788_99aa);
        code.push(0x18); // [sum, 0, dyn_loaded, dyn_loaded ^ 0x7788_99aa]
        code.push(0x82); // DUP3 -> [sum, 0, dyn_loaded, mixed, 0]
        code.push(0x52); // dynamic Mstore(0, mixed) -> fast path! (stack: [sum, 0, dyn_loaded])
        code.push(0x90); // SWAP1 -> [sum, dyn_loaded, 0]
        code.push(0x50); // POP 0 -> [sum, dyn_loaded]

        // Block 3 (grow2_pc): dynamic offset in 0..=511 (fast path at 0, second MemGrow at 128/496!)
        let grow2_pc = code.len();
        code.push(0x5b); // JUMPDEST
        code.push(0x5f);
        code.push(0x35); // CALLDATALOAD(0)
        push2(&mut code, 0x01ff);
        code.push(0x16); // [sum, dyn_loaded, off]
        code.push(0x80); // [sum, dyn_loaded, off, off]
        push4(&mut code, 0xcafe_babe);
        code.push(0x90); // [sum, dyn_loaded, off, 0xcafe_babe, off]
        code.push(0x52); // Mstore(off, 0xcafe_babe) -> second MemGrow bailout when off > 0!

        // Block 4 (read_after_grow2_pc): in-bounds Mload(off) + MloadImm(0), return ALL 4 words!
        let read_after_grow2_pc = code.len();
        code.push(0x5b); // JUMPDEST
        code.push(0x51); // Mload(off) -> [sum, dyn_loaded, mload_off]
        push1(&mut code, 0);
        code.push(0x51); // MloadImm(0) -> [sum, dyn_loaded, mload_off, mload_0]
        push1(&mut code, 96);
        code.push(0x52); // slot 96 = mload_0
        push1(&mut code, 64);
        code.push(0x52); // slot 64 = mload_off
        push1(&mut code, 32);
        code.push(0x52); // slot 32 = dyn_loaded
        push1(&mut code, 0);
        code.push(0x52); // slot 0 = sum
        push1(&mut code, 128);
        code.push(0x5f);
        code.push(0xf3); // RETURN(0, 128)

        for (case_idx, cd) in [
            &[0u8; 32][..],
            &{
                let mut b = [0u8; 32];
                b[31] = 0x80; // offset 128
                b
            }[..],
            &{
                let mut b = [0u8; 32];
                b[30] = 0x01;
                b[31] = 0xf0; // offset 496
                b
            }[..],
        ]
        .iter()
        .enumerate()
        {
            let rep = assert_engine_parity(
                &format!("peephole_mem_fast_and_cold_memgrow_bailout_{case_idx}"),
                &code,
                cd,
                gas,
                val,
                Fork::Prague,
                true,
                &[0, fast_mem_pc, grow2_pc, read_after_grow2_pc],
            );
            assert_eq!(rep.result, TxResult::Success);
            assert_eq!(rep.output.len(), 128);
            let sum = U256::from(0x1122_3344u64 + 0x5566_7788u64);
            assert_eq!(U256::from_big_endian(&rep.output[0..32]), sum);
            assert_eq!(U256::from_big_endian(&rep.output[32..64]), sum);
            assert_eq!(
                U256::from_big_endian(&rep.output[64..96]),
                U256::from(0xcafe_babeu64)
            );
            let expected_slot0 = if case_idx == 0 {
                U256::from(0xcafe_babeu64)
            } else {
                sum ^ U256::from(0x7788_99aau64)
            };
            assert_eq!(U256::from_big_endian(&rep.output[96..128]), expected_slot0);
        }

        // Huge-offset MLOAD inside compiled block must bail out cleanly to OOG/VeryLargeNumber!
        let mut huge_mem = Vec::new();
        push1(&mut huge_mem, 1);
        push1(&mut huge_mem, 2);
        huge_mem.push(0x01);
        push32(&mut huge_mem, U256::MAX - U256::from(15u64));
        huge_mem.push(0x51); // MLOAD(U256::MAX - 15) -> overflow/OOG!
        huge_mem.push(0x01);
        emit_mstore_return_top(&mut huge_mem);
        let rep = assert_engine_parity(
            "peephole_mem_huge_offset_bailout",
            &huge_mem,
            &[],
            gas,
            val,
            Fork::Prague,
            true,
            &[0],
        );
        assert_eq!(
            normalize_levm_result(&rep.result),
            NormalizedOutcome::HaltOutOfGas
        );
    }

    // 1e. COMPLETE Terminator Matrix (fixes P1-6!): tests EVERY compiled jump terminator family
    //     in BOTH taken AND fallthrough branches using runtime calldata operands:
    //     - `StaticJump`, `StaticJumpi`, `StaticJumpiInv`
    //     - Non-immediate `CmpStaticJumpi` (`EQ`, `LT`, `GT` + inverted `ISZERO`)
    //     - Immediate `CmpImmStaticJumpi` (`EQ`, `LT`, `GT`, `RevLT`, `RevGT` + inverted `ISZERO`)
    {
        // Helper builds a standalone contract whose block at PC 0 ends with the requested
        // terminator jumping to `taken_pc` (returns 1) vs falling through (returns 2).
        let build_term_contract = |body_prefix: &[u8]| -> Vec<u8> {
            let mut code = Vec::new();
            code.extend_from_slice(body_prefix);
            let patch = code.len() + 1;
            push2(&mut code, 0);
            code.push(0x57); // JUMPI
            // Fallthrough returns 2:
            push1(&mut code, 2);
            emit_mstore_return_top(&mut code);
            // Taken target returns 1:
            let taken_pc = code.len() as u16;
            code.push(0x5b); // JUMPDEST
            push1(&mut code, 1);
            emit_mstore_return_top(&mut code);
            code[patch..patch + 2].copy_from_slice(&taken_pc.to_be_bytes());
            code
        };

        // Two runtime operands: x = CALLDATALOAD(0), y = CALLDATALOAD(32)
        let load_x_y = [0x60u8, 32, 0x35, 0x5f, 0x35]; // stack: [y, x] (top = x, second = y)
        let load_x = [0x5fu8, 0x35]; // stack: [x]

        let cases: Vec<(&str, Vec<u8>)> = vec![
            // StaticJumpi & StaticJumpiInv
            ("static_jumpi", load_x.to_vec()),
            ("static_jumpi_inv", [load_x.as_slice(), &[0x15]].concat()),
            // Non-immediate CmpStaticJumpi (EQ, LT, GT) + inverted ISZERO
            ("cmp_eq_jumpi", [load_x_y.as_slice(), &[0x14]].concat()),
            (
                "cmp_eq_jumpi_inv",
                [load_x_y.as_slice(), &[0x14, 0x15]].concat(),
            ),
            ("cmp_lt_jumpi", [load_x_y.as_slice(), &[0x10]].concat()),
            (
                "cmp_lt_jumpi_inv",
                [load_x_y.as_slice(), &[0x10, 0x15]].concat(),
            ),
            ("cmp_gt_jumpi", [load_x_y.as_slice(), &[0x11]].concat()),
            (
                "cmp_gt_jumpi_inv",
                [load_x_y.as_slice(), &[0x11, 0x15]].concat(),
            ),
            // Immediate CmpImmStaticJumpi:
            //   `PUSH1 10; EQ` -> EQ(10, x)
            //   `PUSH1 10; LT` -> LT(10, x) (10 < x)
            //   `PUSH1 10; GT` -> GT(10, x) (10 > x)
            //   `PUSH1 10; SWAP1; LT` -> RevLT (x < 10)
            //   `PUSH1 10; SWAP1; GT` -> RevGT (x > 10)
            (
                "cmp_eq_imm_jumpi",
                [load_x.as_slice(), &[0x60, 10, 0x14]].concat(),
            ),
            (
                "cmp_eq_imm_jumpi_inv",
                [load_x.as_slice(), &[0x60, 10, 0x14, 0x15]].concat(),
            ),
            (
                "cmp_lt_imm_jumpi",
                [load_x.as_slice(), &[0x60, 10, 0x10]].concat(),
            ),
            (
                "cmp_lt_imm_jumpi_inv",
                [load_x.as_slice(), &[0x60, 10, 0x10, 0x15]].concat(),
            ),
            (
                "cmp_gt_imm_jumpi",
                [load_x.as_slice(), &[0x60, 10, 0x11]].concat(),
            ),
            (
                "cmp_gt_imm_jumpi_inv",
                [load_x.as_slice(), &[0x60, 10, 0x11, 0x15]].concat(),
            ),
            (
                "cmp_rev_lt_imm_jumpi",
                [load_x.as_slice(), &[0x60, 10, 0x90, 0x10]].concat(),
            ),
            (
                "cmp_rev_lt_imm_jumpi_inv",
                [load_x.as_slice(), &[0x60, 10, 0x90, 0x10, 0x15]].concat(),
            ),
            (
                "cmp_rev_gt_imm_jumpi",
                [load_x.as_slice(), &[0x60, 10, 0x90, 0x11]].concat(),
            ),
            (
                "cmp_rev_gt_imm_jumpi_inv",
                [load_x.as_slice(), &[0x60, 10, 0x90, 0x11, 0x15]].concat(),
            ),
        ];

        // 4 input pairs `(x, y)` covering `x == 0`, `x < 10`, `x == 10`, `x > 10`, and `x < y`, `x == y`, `x > y`
        // so EVERY single terminator hits BOTH taken (returns 1) AND fallthrough (returns 2)!
        let input_pairs: [(u64, u64); 4] = [(0, 10), (5, 10), (10, 10), (20, 10)];
        for (name, prefix) in cases {
            let code = build_term_contract(&prefix);
            let expected_term_end_pc = prefix.len() + 4; // PUSH2 (3B) + JUMPI (1B)
            let tbl = BasicBlockTable::analyze(&code)
                .unwrap_or_else(|| panic!("terminator {name} failed to compile"));
            let meta0 = tbl
                .get(0)
                .unwrap_or_else(|| panic!("terminator {name} missing block @0"));
            assert_eq!(
                meta0.end_pc as usize, expected_term_end_pc,
                "terminator {name} block @0 must include PUSH2+JUMPI terminator (end_pc={}, expected={expected_term_end_pc})",
                meta0.end_pc
            );
            let jd_bounds = compute_jumpdest_boundaries(&code);
            let env0 =
                reconstruct_raw_evm_block_envelope(&code, &jd_bounds, 0, meta0.end_pc as usize)
                    .unwrap_or_else(|e| panic!("terminator {name} envelope: {e}"));
            assert!(
                env0.ends_with_static_jump,
                "terminator {name} block @0 must compile as a static jump terminator!"
            );

            let mut saw_taken = false;
            let mut saw_fallthrough = false;
            for (x, y) in input_pairs {
                let mut cd = [0u8; 64];
                cd[..32].copy_from_slice(&U256::from(x).to_big_endian());
                cd[32..64].copy_from_slice(&U256::from(y).to_big_endian());
                let rep = assert_engine_parity(
                    &format!("term_{name}_x{x}_y{y}"),
                    &code,
                    &cd,
                    gas,
                    val,
                    Fork::Prague,
                    true,
                    &[0],
                );
                assert_eq!(rep.result, TxResult::Success);
                let out = U256::from_big_endian(&rep.output);
                if out == U256::from(1u64) {
                    saw_taken = true;
                } else if out == U256::from(2u64) {
                    saw_fallthrough = true;
                }
            }
            assert!(
                saw_taken && saw_fallthrough,
                "terminator {name} did not cover BOTH taken and fallthrough branches!"
            );
        }

        // StaticJump + loop countdown (sums 1..=N):
        let mut loop_code = Vec::new();
        loop_code.push(0x5f);
        loop_code.push(0x35);
        push1(&mut loop_code, 0x0f);
        loop_code.push(0x16);
        push1(&mut loop_code, 1);
        loop_code.push(0x01); // [N]
        loop_code.push(0x5f); // [N, acc=0]
        let jump_patch = loop_code.len() + 1;
        push2(&mut loop_code, 0);
        loop_code.push(0x56); // StaticJump!
        let static_jump_end_pc = loop_code.len();
        loop_code.push(0xfe); // unreachable
        let loop_pc = loop_code.len() as u16;
        loop_code.push(0x5b); // JUMPDEST
        loop_code.push(0x81);
        loop_code.push(0x01);
        loop_code.push(0x90);
        push1(&mut loop_code, 1);
        loop_code.push(0x90);
        loop_code.push(0x03);
        loop_code.push(0x90);
        loop_code.push(0x81);
        push1(&mut loop_code, 0);
        loop_code.push(0x10); // LT(0, i-1)
        push2(&mut loop_code, loop_pc);
        loop_code.push(0x57); // JUMPI
        let loop_body_end_pc = loop_code.len();
        emit_mstore_return_top(&mut loop_code);
        loop_code[jump_patch..jump_patch + 2].copy_from_slice(&loop_pc.to_be_bytes());
        let loop_tbl = BasicBlockTable::analyze(&loop_code).expect("loop_code compiles");
        let loop_jd = compute_jumpdest_boundaries(&loop_code);
        for (pc, exp_end) in [
            (0usize, static_jump_end_pc),
            (loop_pc as usize, loop_body_end_pc),
        ] {
            let m = loop_tbl.get(pc).expect("loop block present");
            assert_eq!(m.end_pc as usize, exp_end);
            let e = reconstruct_raw_evm_block_envelope(&loop_code, &loop_jd, pc, m.end_pc as usize)
                .expect("loop block envelope");
            assert!(
                e.ends_with_static_jump,
                "loop block @{pc} must compile static jump terminator"
            );
        }
        let mut cd = [0u8; 32];
        cd[31] = 9; // N = 10 -> sum = 55
        let rep = assert_engine_parity(
            "term_static_jump_countdown_loop",
            &loop_code,
            &cd,
            gas,
            val,
            Fork::Prague,
            true,
            &[0, loop_pc as usize],
        );
        assert_eq!(U256::from_big_endian(&rep.output), U256::from(55u64));
    }

    // 1f. Invalid `JUMPDEST` (into `PUSH1 0x5B` data + OOB) and raw `0xEE`/`0xEF` sentinel escaping!
    {
        let mut fake_jd = Vec::new();
        push1(&mut fake_jd, 0x5b);
        push1(&mut fake_jd, 1);
        fake_jd.push(0x01);
        fake_jd.push(0x50);
        push1(&mut fake_jd, 1);
        fake_jd.push(0x56);
        let rep = assert_engine_parity(
            "peephole_jump_into_push_data_0x5b",
            &fake_jd,
            &[],
            gas,
            val,
            Fork::Prague,
            true,
            &[0],
        );
        assert_eq!(
            rep.result,
            TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::InvalidJump))
        );

        let mut oob_jump = Vec::new();
        push1(&mut oob_jump, 1);
        push1(&mut oob_jump, 2);
        oob_jump.push(0x01);
        oob_jump.push(0x50);
        push2(&mut oob_jump, 0x0999);
        oob_jump.push(0x56);
        let rep = assert_engine_parity(
            "peephole_jump_oob_target",
            &oob_jump,
            &[],
            gas,
            val,
            Fork::Prague,
            true,
            &[0],
        );
        assert_eq!(
            rep.result,
            TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::InvalidJump))
        );

        for &(sentinel_name, sentinel_byte) in &[
            ("raw_0xEE_sentinel_escape", FUSED_BLOCK_SENTINEL),
            ("raw_0xEF_sentinel_escape", QUICKENED_ESCAPE_SENTINEL),
        ] {
            let mut code = Vec::new();
            push1(&mut code, 3);
            push1(&mut code, 4);
            code.push(0x01);
            push1(&mut code, 5);
            code.push(0x02);
            code.push(0x50);
            code.push(sentinel_byte);
            let table = BasicBlockTable::analyze(&code).expect("compiled block before sentinel");
            if sentinel_byte == FUSED_BLOCK_SENTINEL {
                assert_eq!(table.quickened()[code.len() - 1], QUICKENED_ESCAPE_SENTINEL);
            }
            let rep = assert_engine_parity(
                sentinel_name,
                &code,
                &[],
                gas,
                val,
                Fork::Prague,
                true,
                &[0],
            );
            assert_eq!(
                rep.result,
                TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::InvalidOpcode))
            );
        }

        let mut ee_in_push = Vec::new();
        push4(&mut ee_in_push, 0xeeef_eeef);
        push4(&mut ee_in_push, 0x0000_0001);
        ee_in_push.push(0x01);
        emit_mstore_return_top(&mut ee_in_push);
        let rep = assert_engine_parity(
            "peephole_0xEE_0xEF_inside_push_immediate",
            &ee_in_push,
            &[],
            gas,
            val,
            Fork::Prague,
            true,
            &[0],
        );
        assert_eq!(rep.result, TxResult::Success);
        assert_eq!(
            U256::from_big_endian(&rep.output),
            U256::from(0xeeef_eef0u64)
        );
    }
}

// ===========================================================================
// Test 2: Exact Gas Exhaustion, Stack 0..=1024 Boundaries & Halt-Priority Parity
// ===========================================================================

#[test]
fn bb_ir_exact_gas_and_stack_1024_boundary_bailout_parity() {
    let val = U256::zero();

    // 2a. Exact gas exhaustion sweep (`TX_BASE_GAS..=exact_total_gas + 4`, covering
    //     `exact - 1`, `exact`, `exact + 1`, and every intermediate mid-block gas bailout).
    {
        let mut code = Vec::new();
        push1(&mut code, 10);
        push1(&mut code, 20);
        code.push(0x01);
        push1(&mut code, 3);
        code.push(0x02);
        code.push(0x80);
        push1(&mut code, 90);
        code.push(0x14);
        let target_patch = code.len() + 1;
        push2(&mut code, 0);
        code.push(0x57);
        code.push(0xfe);
        let target_pc = code.len() as u16;
        code.push(0x5b);
        push1(&mut code, 7);
        code.push(0x01);
        emit_mstore_return_top(&mut code);
        code[target_patch..target_patch + 2].copy_from_slice(&target_pc.to_be_bytes());

        let full = assert_engine_parity(
            "exact_gas_baseline",
            &code,
            &[],
            200_000,
            val,
            Fork::Prague,
            true,
            &[0, target_pc as usize],
        );
        assert_eq!(full.result, TxResult::Success);
        assert_eq!(U256::from_big_endian(&full.output), U256::from(97u64));
        let exact_total_gas = full.gas_used;
        assert!(exact_total_gas > TX_BASE_GAS);

        for g in TX_BASE_GAS..=(exact_total_gas + 4) {
            let rep = assert_engine_parity(
                &format!("exact_gas_sweep_g{g}"),
                &code,
                &[],
                g,
                val,
                Fork::Prague,
                true,
                &[0, target_pc as usize],
            );
            if g < exact_total_gas {
                assert_eq!(
                    rep.result,
                    TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::OutOfGas)),
                    "gas={g} < exact={exact_total_gas} must halt with OutOfGas"
                );
            } else {
                assert_eq!(
                    rep.result,
                    TxResult::Success,
                    "gas={g} >= exact={exact_total_gas} must succeed"
                );
                assert_eq!(rep.gas_used, exact_total_gas);
                assert_eq!(U256::from_big_endian(&rep.output), U256::from(97u64));
            }
        }
    }

    // 2b. Exact stack-depth underflow boundaries (`min_stack - 1` vs `min_stack` for compiled blocks).
    {
        let block_body: &[u8] = &[0x82, 0x01, 0x02, 0x60, 0x01, 0x01, 0x60, 0x02, 0x01];
        let meta = BasicBlockTable::analyze(block_body)
            .expect("block_body compiles")
            .get(0)
            .expect("block at pc 0");
        assert_eq!(meta.min_stack, 3, "expected min_stack == 3");

        for depth in 0..=4usize {
            let mut code = Vec::new();
            for i in 0..depth {
                push1(&mut code, (i + 1) as u8);
            }
            let barrier_pc = code.len();
            code.push(0x5b); // JUMPDEST barrier
            code.extend_from_slice(block_body);
            emit_mstore_return_top(&mut code);

            let rep = assert_engine_parity(
                &format!("stack_underflow_boundary_depth_{depth}"),
                &code,
                &[],
                200_000,
                val,
                Fork::Prague,
                true,
                &[barrier_pc],
            );
            if depth < 3 {
                assert_eq!(
                    rep.result,
                    TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::StackUnderflow)),
                    "depth={depth} < min_stack=3 must halt with StackUnderflow"
                );
            } else {
                assert_eq!(
                    rep.result,
                    TxResult::Success,
                    "depth={depth} >= min_stack=3 must succeed"
                );
            }
        }
    }

    // 2c. Exact stack-depth 1024 overflow boundaries (`1024 - max_growth` vs `1024 - max_growth + 1`)
    //     AND dead `PUSH1 1; POP` at depth 1024 (proving peak-stack overflow is preserved!).
    {
        assert_eq!(STACK_LIMIT, 1024);

        let emit_fill_stack = |code: &mut Vec<u8>, target_depth: u16| {
            if target_depth == 0 {
                return;
            }
            push2(code, target_depth);
            let loop_pc = code.len() as u16;
            code.push(0x5b);
            push1(code, 1);
            code.push(0x90);
            push1(code, 1);
            code.push(0x90);
            code.push(0x03);
            code.push(0x80);
            push2(code, loop_pc);
            code.push(0x57);
            code.push(0x50);
            code.push(0x5b);
        };
        let emit_exact_stack_depth = |code: &mut Vec<u8>, target_depth: u16| {
            let loop_part = target_depth.saturating_sub(6);
            emit_fill_stack(code, loop_part);
            for _ in 0..(target_depth - loop_part) {
                code.push(0x5f);
            }
        };

        let growth3_block: &[u8] = &[0x60, 1, 0x60, 2, 0x60, 3, 0x01, 0x01, 0x01];
        let g3_meta = BasicBlockTable::analyze(growth3_block)
            .expect("growth3_block compiles")
            .get(0)
            .expect("meta at 0");
        assert_eq!(g3_meta.max_growth, 3, "expected max_growth == 3");

        for &depth in &[1020u16, 1021u16, 1022u16] {
            let mut code = Vec::new();
            emit_exact_stack_depth(&mut code, depth);
            let barrier_pc = code.len();
            code.push(0x5b);
            code.extend_from_slice(growth3_block);
            code.push(0x50);
            code.push(0x50);
            code.push(0x50);
            emit_mstore_return_top(&mut code);

            let rep = assert_engine_parity(
                &format!("stack_1024_growth3_depth_{depth}"),
                &code,
                &[],
                500_000,
                val,
                Fork::Prague,
                true,
                &[barrier_pc],
            );
            if depth <= 1021 {
                assert_eq!(rep.result, TxResult::Success, "depth={depth} must succeed");
            } else {
                assert_eq!(
                    rep.result,
                    TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::StackOverflow)),
                    "depth={depth} with max_growth=3 must halt with StackOverflow"
                );
            }
        }

        let dead_push_pop_block: &[u8] = &[
            0x60, 0x01, 0x50, // PUSH1 1; POP (dead, peak +1!)
            0x60, 0x02, 0x50, 0x60, 0x03, 0x50,
        ];
        let dpp_meta = BasicBlockTable::analyze(dead_push_pop_block)
            .expect("dead_push_pop_block compiles")
            .get(0)
            .expect("meta at 0");
        assert_eq!(
            dpp_meta.max_growth, 1,
            "dead PUSH+POP block MUST preserve max_growth == 1!"
        );

        for &depth in &[1023u16, 1024u16] {
            let mut code = Vec::new();
            emit_exact_stack_depth(&mut code, depth);
            let barrier_pc = code.len();
            code.push(0x5b);
            code.extend_from_slice(dead_push_pop_block);
            code.push(0x50);
            code.push(0x50);
            code.push(0x50);
            emit_mstore_return_top(&mut code);

            let rep = assert_engine_parity(
                &format!("dead_push_pop_at_stack_depth_{depth}"),
                &code,
                &[],
                500_000,
                val,
                Fork::Prague,
                true,
                &[barrier_pc],
            );
            if depth == 1023 {
                assert_eq!(rep.result, TxResult::Success, "depth=1023 must succeed");
            } else {
                assert_eq!(
                    rep.result,
                    TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::StackOverflow)),
                    "depth=1024 + dead PUSH1;POP MUST halt with StackOverflow!"
                );
            }
        }
    }

    // 2d. Exceptional-halt priority parity:
    //     (i) `OutOfGas` vs `StackUnderflow` across `frame_gas in 0..=25`
    //     (ii) `OutOfGas` vs `InvalidJump` across `frame_gas in 0..=30` (on a block with valid stack!)
    {
        let mut oog_vs_uf = Vec::new();
        push1(&mut oog_vs_uf, 1);
        push1(&mut oog_vs_uf, 2);
        oog_vs_uf.push(0x01); // depth 2 -> 1
        oog_vs_uf.push(0x01); // depth 1 -> StackUnderflow!
        oog_vs_uf.push(0x01);
        push1(&mut oog_vs_uf, 99);
        oog_vs_uf.push(0x56);
        for frame_gas in 0..=25u64 {
            let _ = assert_engine_parity(
                &format!("halt_priority_oog_vs_underflow_g{frame_gas}"),
                &oog_vs_uf,
                &[],
                TX_BASE_GAS + frame_gas,
                val,
                Fork::Prague,
                true,
                &[0],
            );
        }

        let mut oog_vs_ij = Vec::new();
        push1(&mut oog_vs_ij, 1);
        push1(&mut oog_vs_ij, 2);
        oog_vs_ij.push(0x01); // depth 1
        oog_vs_ij.push(0x50); // depth 0
        push1(&mut oog_vs_ij, 99);
        oog_vs_ij.push(0x56); // JUMP to invalid PC 99 (no prior underflow!)
        for frame_gas in 0..=30u64 {
            let _ = assert_engine_parity(
                &format!("halt_priority_oog_vs_invalid_jump_g{frame_gas}"),
                &oog_vs_ij,
                &[],
                TX_BASE_GAS + frame_gas,
                val,
                Fork::Prague,
                true,
                &[0],
            );
        }
    }
}

// ===========================================================================
// Test 3: 160 Deterministic Seeded Random EVM Programs (with Exact `GAS` Oracle!)
// ===========================================================================

/// Generates a deterministic, architecture-independent random EVM program rich in fusible basic
/// blocks. Every `RETURN` and `REVERT` epilogue explicitly captures `GAS` (`0x5a`) into the
/// returned bytes so EIP-7623 calldata floor gas can NEVER mask even a 1-gas discrepancy!
fn generate_seeded_program(rng: &mut SplitMix64, osaka: bool, allow_underflow: bool) -> Vec<u8> {
    let mut code = Vec::new();
    for slot in 0..4u8 {
        push1(&mut code, slot * 8);
        code.push(0x35); // CALLDATALOAD
    }
    let mut depth: i32 = 4;

    let num_blocks = 3 + rng.next_usize(4); // 3..=6 basic blocks
    let mut jumpdest_pcs = Vec::new();

    for b in 0..num_blocks {
        if b > 0 {
            jumpdest_pcs.push(code.len() as u16);
            code.push(0x5b); // JUMPDEST
        }
        let ops_in_block = 6 + rng.next_usize(14); // 6..=19 ops per block
        for _ in 0..ops_in_block {
            let choice = if !allow_underflow && depth < 4 {
                rng.next_usize(7)
            } else {
                rng.next_usize(28)
            };
            match choice {
                0..=3 => {
                    let v = (rng.next_u64() & 0xff) as u8;
                    push1(&mut code, v);
                    depth += 1;
                }
                4 => {
                    push4(&mut code, rng.next_u64() as u32);
                    depth += 1;
                }
                5 => {
                    code.push(0x5f); // PUSH0
                    depth += 1;
                }
                6 => {
                    let max_dup = if allow_underflow {
                        4
                    } else {
                        depth.clamp(1, 4) as usize
                    };
                    code.push(0x80 + rng.next_usize(max_dup) as u8);
                    depth += 1;
                }
                7 => {
                    let max_swap = if allow_underflow {
                        4
                    } else {
                        (depth - 1).clamp(1, 4) as usize
                    };
                    if allow_underflow || depth >= 2 {
                        code.push(0x90 + rng.next_usize(max_swap) as u8);
                    }
                }
                8 => {
                    code.push(0x50); // POP
                    depth -= 1;
                }
                9..=13 => {
                    let ops = [0x01u8, 0x02, 0x03, 0x04, 0x06, 0x05, 0x07];
                    code.push(ops[rng.next_usize(ops.len())]);
                    depth -= 1;
                }
                14..=17 => {
                    let ops = [0x10u8, 0x11, 0x12, 0x13, 0x14, 0x16, 0x17, 0x18];
                    code.push(ops[rng.next_usize(ops.len())]);
                    depth -= 1;
                }
                18..=20 => {
                    if osaka && rng.next_usize(4) == 0 {
                        code.push(0x1e); // CLZ
                    } else {
                        let ops = [0x15u8, 0x19, 0x1a, 0x1b, 0x1c, 0x1d];
                        let op = ops[rng.next_usize(ops.len())];
                        code.push(op);
                        if !matches!(op, 0x15 | 0x19) {
                            depth -= 1;
                        }
                    }
                }
                21 => {
                    push1(&mut code, (rng.next_u64() & 0x3f) as u8);
                    code.push(0x35);
                    depth += 1;
                }
                22 => {
                    push1(&mut code, (rng.next_u64() & 0x7f) as u8);
                    code.push(0x52);
                    depth -= 1;
                }
                23 => {
                    push1(&mut code, (rng.next_u64() & 0x7f) as u8);
                    code.push(0x51);
                    depth += 1;
                }
                24 => {
                    let envs = [
                        0x30u8, 0x32, 0x33, 0x34, 0x36, 0x38, 0x42, 0x43, 0x46, 0x48, 0x58, 0x59,
                    ];
                    code.push(envs[rng.next_usize(envs.len())]);
                    depth += 1;
                }
                25 => {
                    if rng.next_usize(2) == 0 {
                        push1(&mut code, (rng.next_u64() & 0xff) as u8);
                        code.push(0x50);
                    } else {
                        code.push(0x90);
                        code.push(0x90);
                    }
                }
                26 => {
                    let skip_target = (code.len() + 7) as u16;
                    push2(&mut code, skip_target);
                    code.push(0x57); // JUMPI
                    push1(&mut code, 7);
                    code.push(0x01);
                    code.push(0x5b); // JUMPDEST at skip_target
                    depth -= 1;
                }
                _ => {
                    code.push(if rng.next_usize(2) == 0 { 0x08 } else { 0x09 });
                    depth -= 2;
                }
            }
        }
    }

    if !allow_underflow && depth < 1 {
        push1(&mut code, 0x42);
    }

    // Epilogue ALWAYS writes exact `GAS` (`0x5a`) into memory[64..96] (or memory[32..64] on
    // REVERT) so even a 1-gas error inside any compiled basic block or TCO fusion is immediately
    // exposed in `output` regardless of EIP-7623 calldata gas floor!
    match rng.next_usize(10) {
        0 => {
            push1(&mut code, 0);
            code.push(0x52); // MSTORE(0, top)
            code.push(0x5a); // GAS
            push1(&mut code, 32);
            code.push(0x52); // MSTORE(32, GAS)
            push1(&mut code, 64);
            push1(&mut code, 0);
            code.push(0xf3); // RETURN(0, 64)
        }
        1..=2 => {
            push1(&mut code, 0);
            code.push(0x52); // MSTORE(0, top)
            code.push(0x5a); // GAS
            push1(&mut code, 32);
            code.push(0x52); // MSTORE(32, GAS)
            push1(&mut code, 64);
            push1(&mut code, 0);
            code.push(0xfd); // REVERT(0, 64)
        }
        _ => {
            push1(&mut code, 0);
            code.push(0x52); // MSTORE(0, top)
            code.push(0x5a); // GAS
            push1(&mut code, 64);
            code.push(0x52); // MSTORE(64, GAS)
            push1(&mut code, 96);
            push1(&mut code, 0);
            code.push(0xf3); // RETURN(0, 96)
        }
    }

    code
}

#[test]
fn bb_ir_seeded_random_program_translation_validation() {
    let mut rng = SplitMix64::new(0x4242_4952_5456_5031);
    let mut compiled_programs = 0usize;
    let mut total_executions = 0usize;
    let mut observed_success = 0usize;
    let mut observed_revert = 0usize;
    let mut observed_oog = 0usize;
    let mut observed_underflow = 0usize;

    for prog_idx in 0..160usize {
        let osaka = prog_idx >= 80;
        let fork = if osaka { Fork::Osaka } else { Fork::Prague };
        let allow_underflow = prog_idx % 7 == 0;
        let code = generate_seeded_program(&mut rng, osaka, allow_underflow);
        let is_compiled = code.len() >= 8 && BasicBlockTable::analyze(&code).is_some();
        if is_compiled {
            compiled_programs += 1;
        }

        let mut cd = [0u8; 64];
        for chunk in cd.as_chunks_mut::<8>().0 {
            *chunk = rng.next_u64().to_be_bytes();
        }

        // Run 1: generous gas with 64-byte random calldata (exact pre-floor gas exposed via `GAS`!)
        let rep1 = assert_engine_parity(
            &format!("seeded_prog_{prog_idx}_generous"),
            &code,
            &cd,
            200_000,
            U256::from(prog_idx as u64 * 1000),
            fork,
            is_compiled,
            &[],
        );
        total_executions += 1;
        match &rep1.result {
            TxResult::Success => observed_success += 1,
            TxResult::Revert(VMError::RevertOpcode) => observed_revert += 1,
            TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::OutOfGas)) => {
                observed_oog += 1;
            }
            TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::StackUnderflow)) => {
                observed_underflow += 1;
            }
            _ => {}
        }

        // Run 2: tight gas budget with empty calldata (probes mid-block gas bailouts!)
        let tight_frame_gas = 12 + (rng.next_u64() % 180);
        let rep2 = assert_engine_parity(
            &format!("seeded_prog_{prog_idx}_tight_g{tight_frame_gas}"),
            &code,
            &[],
            TX_BASE_GAS + tight_frame_gas,
            U256::zero(),
            fork,
            is_compiled,
            &[],
        );
        total_executions += 1;
        match &rep2.result {
            TxResult::Success => observed_success += 1,
            TxResult::Revert(VMError::RevertOpcode) => observed_revert += 1,
            TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::OutOfGas)) => {
                observed_oog += 1;
            }
            TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::StackUnderflow)) => {
                observed_underflow += 1;
            }
            _ => {}
        }
    }

    assert!(
        compiled_programs >= 150,
        "expected >= 150/160 programs to compile BB-IR tables, got {compiled_programs}"
    );
    assert_eq!(total_executions, 320);
    assert!(
        observed_success >= 50,
        "expected >= 50 Success outcomes, got {observed_success}"
    );
    assert!(
        observed_oog >= 30,
        "expected >= 30 OutOfGas mid-block bailouts, got {observed_oog}"
    );
    assert!(
        observed_revert >= 5,
        "expected >= 5 Revert outcomes, got {observed_revert}"
    );
    assert!(
        observed_underflow >= 5,
        "expected >= 5 StackUnderflow outcomes, got {observed_underflow}"
    );
}
