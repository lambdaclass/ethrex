//! End-to-end tests for the `KECCAKF1600` (`0x21`) opcode on Hegotá.
//!
//! Covers every official test case in EIPs#12961, fork activation boundaries,
//! `STATICCALL` and EIP-8141 `VERIFY` execution contexts, overflow and
//! exact out-of-gas atomicity, and `structLogger` opcode tracing.

use super::test_db::TestDatabase;
use bytes::Bytes;
use ethrex_common::tracing::{StructLoggerEmit, StructLoggerResult};
use ethrex_common::types::{
    APPROVE_EXECUTION, APPROVE_PAYMENT, Account, Code, EIP1559Transaction, Fork, Frame, FrameMode,
    FrameTransaction, Transaction, TxKind,
};
use ethrex_common::utils::keccak;
use ethrex_common::{Address, U256};
use ethrex_crypto::native_crypto;
use ethrex_levm::db::gen_db::GeneralizedDatabase;
use ethrex_levm::environment::Environment;
use ethrex_levm::errors::{ExceptionalHalt, ExecutionReport, TxResult};
use ethrex_levm::tracing::{LevmCallTracer, OpcodeTracerConfig};
use ethrex_levm::vm::{VM, VMType};
use once_cell::sync::OnceCell;
use rustc_hash::FxHashMap;
use serde_json::Value;
use std::sync::Arc;

const KECCAKF1600: u8 = 0x21;
const SENDER: Address = Address::repeat_byte(0x11);
const CONTRACT: Address = Address::repeat_byte(0x22);
const CALLEE: Address = Address::repeat_byte(0x33);

const CASE1_OUT: &str = concat!(
    "e7dde140798f25f18a47c033f9ccd584eea95aa61e2698d54d49806f304715bd",
    "57d05362054e288bd46f8e7f2da497ffc44746a4a0e5fe90762e19d60cda5b8c",
    "9c05191bf7a630ad64fc8fd0b75a933035d617233fa95aeb0321710d26e6a6a9",
    "5f55cfdb167ca58126c84703cd31b8439f56a5111a2ff20161aed9215a63e505",
    "f270c98cf2febe641166c47b95703661cb0ed04f555a7cb8c832cf1c8ae83e8c",
    "14263aae22790c94e409c5a224f94118c26504e72635f5163ba1307fe944f675",
    "49a2ec5c7bfff1ea"
);

const CASE2_OUT: &str = concat!(
    "c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470",
    "3dbb9a2cd87ca974b9a2b0ec61119bcb5cedf9c0c411221f6141a25f17c60d82",
    "d24680abbcbfba815b762b24b751d5b1e85325ba5e6df23c10725bfe986ace3b",
    "a2d24535a79f7dbabb153bb0d33c0dfa09cec712ebd7fe3b49a9194e859c82eb",
    "ff11a645651a5d1b726be100f44641069fab7164e13487fe3609bbeebd88309c",
    "baacb2a7ecb8e8de2145cf1db7623b16916d7210991b576bbe182362cf22fab7",
    "d7af9f77f71afea3"
);

const CASE3_OUT: &str = concat!(
    "a7ffc6f8bf1ed76651c14756a061d662f580ff4de43b49fa82d80a4b80f8434a",
    "5266beb7346bf3e26695ccca215987ff89bab376577bd9803b316afc55bdde28",
    "cc8ee4f1193dac03e934e4c1ec3a1978791ee8af23a987c2331f6001e34a6821",
    "5fe7099e467e2e28b8b682c2d21e7dd14e43afadd2e050f0b089a96afbf67553",
    "1ef1fa3260b9c6c2b2a155f0d34d6863b2c28e988b3908d926d30b3e90103f91",
    "1798474d6634fc3358de8f071a5c712b79973651927c0b145eebbdaaa7437385",
    "e5707bfb0e6e1392"
);

const CASE4_OUT: &str = concat!(
    "3ccb6ef94d955c2d6db55770d02c336a6c6bd770128d3d0994d06955b2d9208a",
    "56f1e7e5994f9c4f38fb65daa2b957f90daf7512ae3d7785f710d8c347f2f4fa",
    "59879af7e69e1b1f25b498ee0fccfee4a168ceb9b661ce684f978fbac466eade",
    "f5b1af6e833dc433d9db1927045406e065128309f0a9f87c434717bfa64954fd",
    "404b99d833addd9774e70b5dfcd5ea483cb0b755eec8b8e3e9429e646e22a091",
    "7bddbae729310e90e8cca3fac59e2a20b63d1c4e4602345b59104ca4624e9f60",
    "5cbf8f6ad26cd020"
);

fn hex_bytes(s: &str) -> Vec<u8> {
    hex::decode(s).expect("valid hex")
}

fn make_db(contracts: &[(Address, Vec<u8>)]) -> GeneralizedDatabase {
    let mut accounts = FxHashMap::default();
    accounts.insert(
        SENDER,
        Account::new(
            U256::from(10u64.pow(18)),
            Code::default(),
            0,
            FxHashMap::default(),
        ),
    );
    for (addr, bc) in contracts {
        let code = Code::from_bytecode(Bytes::from(bc.clone()), native_crypto());
        let (balance, nonce) = if *addr == SENDER {
            (U256::from(10u64.pow(18)), 0)
        } else {
            (U256::zero(), 1)
        };
        accounts.insert(
            *addr,
            Account::new(balance, code, nonce, FxHashMap::default()),
        );
    }
    GeneralizedDatabase::new(Arc::new(TestDatabase { accounts }))
}

fn run_call(fork: Fork, bytecode: Vec<u8>, gas_limit: u64) -> ExecutionReport {
    run_call_with_contracts(fork, &[(CONTRACT, bytecode)], CONTRACT, gas_limit)
}

fn run_call_with_contracts(
    fork: Fork,
    contracts: &[(Address, Vec<u8>)],
    to: Address,
    gas_limit: u64,
) -> ExecutionReport {
    let mut db = make_db(contracts);
    let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id: 1,
        nonce: 0,
        max_priority_fee_per_gas: 1,
        max_fee_per_gas: 10,
        gas_limit,
        to: TxKind::Call(to),
        value: U256::zero(),
        data: Bytes::new(),
        access_list: vec![],
        signature_y_parity: 0u8.into(),
        signature_r: U256::one(),
        signature_s: U256::one(),
        inner_hash: OnceCell::new(),
        sender_cache: {
            let cell = OnceCell::new();
            let _ = cell.set(SENDER);
            cell
        },
        cached_canonical: OnceCell::new(),
        verified_digest: Default::default(),
    });
    let mut env = Environment {
        origin: SENDER,
        gas_limit,
        block_gas_limit: 30_000_000,
        chain_id: U256::from(1),
        base_fee_per_gas: U256::from(1),
        gas_price: U256::from(1),
        ..Default::default()
    };
    env.config.fork = fork;
    let mut vm = VM::new(
        env,
        &mut db,
        &tx,
        LevmCallTracer::disabled(),
        VMType::L1,
        native_crypto(),
        None,
    )
    .expect("vm init");
    vm.execute().expect("vm execute")
}

/// Measures the exact gas consumed by `KECCAKF1600` (excluding setup/measurement opcodes)
/// and returns `(gas_delta, msize_after, memory_output)`.
fn measure_keccakf1600(
    setup: &[u8],
    offset_push: &[u8],
    ret_off: u16,
    ret_len: u16,
) -> (u64, u64, Vec<u8>) {
    // Gas/MSIZE and output memory are measured in two separate executions so the measurement
    // stores at 0x400..0x460 do not perturb memory expansion or the returned output slice.
    let mut gas_code = setup.to_vec();
    gas_code.extend_from_slice(offset_push);
    gas_code.extend_from_slice(&[
        0x5A, // GAS (2 gas; records remaining gas AFTER GAS executes)
        0x90, // SWAP1 (3 gas)
        KECCAKF1600,
        0x5A, // GAS (2 gas; gas_before - gas_after = 3(SWAP1) + gas(KECCAKF1600) + 2(GAS))
        0x59, // MSIZE
        0x61,
        0x04,
        0x40,
        0x52, // MSTORE(0x440, msize)
        0x61,
        0x04,
        0x20,
        0x52, // MSTORE(0x420, gas_after)
        0x61,
        0x04,
        0x00,
        0x52, // MSTORE(0x400, gas_before)
        0x60,
        0x60,
        0x61,
        0x04,
        0x00,
        0xF3, // RETURN(0x400, 96)
    ]);
    let gas_rep = run_call(Fork::Hegota, gas_code, 1_000_000);
    assert!(
        gas_rep.is_success(),
        "gas probe failed: {:?}",
        gas_rep.result
    );
    let gas_before = U256::from_big_endian(&gas_rep.output[0..32]).as_u64();
    let gas_after = U256::from_big_endian(&gas_rep.output[32..64]).as_u64();
    let msize = U256::from_big_endian(&gas_rep.output[64..96]).as_u64();
    let op_gas = gas_before - gas_after - 5; // subtract SWAP1(3) + GAS(2)

    let mut out_code = setup.to_vec();
    out_code.extend_from_slice(offset_push);
    out_code.push(KECCAKF1600);
    out_code.extend_from_slice(&[
        0x61,
        (ret_len >> 8) as u8,
        ret_len as u8,
        0x61,
        (ret_off >> 8) as u8,
        ret_off as u8,
        0xF3,
    ]);
    let out_rep = run_call(Fork::Hegota, out_code, 1_000_000);
    assert!(
        out_rep.is_success(),
        "output probe failed: {:?}",
        out_rep.result
    );
    (op_gas, msize, out_rep.output.to_vec())
}

#[test]
fn eip12961_case1_all_zero_empty_memory() {
    let (gas, msize, out) = measure_keccakf1600(&[], &[0x5F], 0, 200);
    assert_eq!(msize, 224);
    assert_eq!(gas, 81);
    assert_eq!(out, hex_bytes(CASE1_OUT));
}

#[test]
fn eip12961_case2_padded_empty_keccak256_partial_expansion() {
    // MSTORE8(0, 0x01); MSTORE8(135, 0x80) -> len(memory) = 160 (5 words)
    let setup = [0x60, 0x01, 0x5F, 0x53, 0x60, 0x80, 0x60, 0x87, 0x53];
    let (gas, msize, out) = measure_keccakf1600(&setup, &[0x5F], 0, 200);
    assert_eq!(msize, 224);
    assert_eq!(gas, 66);
    assert_eq!(out, hex_bytes(CASE2_OUT));
    assert_eq!(&out[0..32], keccak([]).as_bytes());
}

#[test]
fn eip12961_case3_padded_empty_sha3_256_pre_expanded() {
    // Pre-expand to 224 bytes (MSTORE8(223, 0)), then write B[0]=0x06, B[135]=0x80.
    let setup = [
        0x5F, 0x60, 0xDF, 0x53, // MSTORE8(223, 0) -> MSIZE = 224
        0x60, 0x06, 0x5F, 0x53, // MSTORE8(0, 0x06)
        0x60, 0x80, 0x60, 0x87, 0x53, // MSTORE8(135, 0x80)
    ];
    let (gas, msize, out) = measure_keccakf1600(&setup, &[0x5F], 0, 200);
    assert_eq!(msize, 224);
    assert_eq!(gas, 60);
    assert_eq!(out, hex_bytes(CASE3_OUT));
}

#[test]
fn eip12961_case4_chained_unaligned_offset25_adjacent_preservation() {
    // Fill [0..256] with 0xFF, write Case 1 output into [25..225], run KECCAKF1600(25).
    let case1 = hex_bytes(CASE1_OUT);
    let mut setup = Vec::new();
    for word_off in (0..256u16).step_by(32) {
        setup.push(0x7F);
        setup.extend([0xFFu8; 32]);
        setup.extend([0x61, (word_off >> 8) as u8, word_off as u8, 0x52]);
    }
    for (i, &b) in case1.iter().enumerate() {
        let off = 25 + i;
        setup.extend([0x60, b, 0x60, off as u8, 0x53]);
    }
    let (gas, msize, out) = measure_keccakf1600(&setup, &[0x60, 25], 0, 256);
    assert_eq!(msize, 256);
    assert_eq!(gas, 60);
    assert_eq!(&out[0..25], &[0xFFu8; 25]);
    assert_eq!(&out[225..256], &[0xFFu8; 31]);
    assert_eq!(&out[25..225], &hex_bytes(CASE4_OUT)[..]);
}

#[test]
fn eip12961_case5_boundaries_oog_overflow_underflow_and_staticcall() {
    // 1. Word-expansion boundary: offset=24 -> MSIZE=224, gas=81; offset=25 -> MSIZE=256, gas=84.
    let (gas24, msize24, _) = measure_keccakf1600(&[], &[0x60, 24], 0, 224);
    assert_eq!((gas24, msize24), (81, 224));
    let (gas25, msize25, _) = measure_keccakf1600(&[], &[0x60, 25], 0, 256);
    assert_eq!((gas25, msize25), (84, 256));

    // 2. Stack underflow (even at minimal gas).
    let rep_underflow = run_call(Fork::Hegota, vec![KECCAKF1600], 100_000);
    assert_eq!(
        rep_underflow.result,
        TxResult::Revert(ethrex_levm::errors::VMError::ExceptionalHalt(
            ExceptionalHalt::StackUnderflow
        ))
    );

    // 3. Exact OOG inside subcall (empty memory: 80 fails, 81 succeeds; pre-expanded: 59 fails, 60 succeeds).
    let child_empty = vec![0x5F, KECCAKF1600, 0x00]; // PUSH0(2) + KECCAKF1600(81) = 83
    let child_pre = vec![
        0x5F,
        0x60,
        0xDF,
        0x53, // PUSH0(2) + PUSH1(3) + MSTORE8(3+21=24) = 29 gas -> MSIZE=224
        0x5F,
        KECCAKF1600,
        0x00, // PUSH0(2) + KECCAKF1600(60) = 62 -> total 91
    ];
    let call_with_gas = |g: u64| -> Vec<u8> {
        vec![
            0x5F,
            0x5F,
            0x5F,
            0x5F, // retSize, retOff, argSize, argOff
            0x73, // PUSH20 CALLEE
            0x33,
            0x33,
            0x33,
            0x33,
            0x33,
            0x33,
            0x33,
            0x33,
            0x33,
            0x33,
            0x33,
            0x33,
            0x33,
            0x33,
            0x33,
            0x33,
            0x33,
            0x33,
            0x33,
            0x33,
            0x61,
            (g >> 8) as u8,
            g as u8, // PUSH2 g
            0xFA,    // STATICCALL
            0x5F,
            0x52, // MSTORE(0, status)
            0x60,
            0x20,
            0x5F,
            0xF3, // RETURN(0, 32)
        ]
    };
    let rep_80 = run_call_with_contracts(
        Fork::Hegota,
        &[(CONTRACT, call_with_gas(82)), (CALLEE, child_empty.clone())],
        CONTRACT,
        500_000,
    );
    assert_eq!(U256::from_big_endian(&rep_80.output), U256::zero());
    let rep_81 = run_call_with_contracts(
        Fork::Hegota,
        &[(CONTRACT, call_with_gas(83)), (CALLEE, child_empty)],
        CONTRACT,
        500_000,
    );
    assert_eq!(U256::from_big_endian(&rep_81.output), U256::one());

    let rep_59 = run_call_with_contracts(
        Fork::Hegota,
        &[(CONTRACT, call_with_gas(90)), (CALLEE, child_pre.clone())],
        CONTRACT,
        500_000,
    );
    assert_eq!(U256::from_big_endian(&rep_59.output), U256::zero());
    let rep_60 = run_call_with_contracts(
        Fork::Hegota,
        &[(CONTRACT, call_with_gas(91)), (CALLEE, child_pre)],
        CONTRACT,
        500_000,
    );
    assert_eq!(U256::from_big_endian(&rep_60.output), U256::one());

    // 4. Overflow bounds MUST halt with exact OutOfGas (never VeryLargeNumber / OutOfBounds).
    let overflow_offsets: [U256; 6] = [
        U256::from(1u64 << 32),
        U256::from(u64::MAX - 199),  // 2^64 - 200
        U256::MAX - U256::from(230), // 2^256 - 231
        U256::MAX - U256::from(200), // 2^256 - 201
        U256::MAX - U256::from(199), // 2^256 - 200
        U256::MAX,                   // 2^256 - 1
    ];
    for off in overflow_offsets {
        let mut bc = vec![0x7F];
        bc.extend(off.to_big_endian());
        bc.push(KECCAKF1600);
        let rep = run_call(Fork::Hegota, bc, 1_000_000);
        assert_eq!(
            rep.result,
            TxResult::Revert(ethrex_levm::errors::VMError::ExceptionalHalt(
                ExceptionalHalt::OutOfGas
            )),
            "offset {off:#x} must halt with OutOfGas"
        );
    }

    // 5. STATICCALL returning Case 1 output succeeds identically.
    let static_callee = vec![0x5F, KECCAKF1600, 0x60, 0xC8, 0x5F, 0xF3];
    let static_caller = vec![
        0x60, 0xC8, 0x5F, 0x5F, 0x5F, // retSize=200, retOff=0, argSize=0, argOff=0
        0x73, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33, 0x33,
        0x33, 0x33, 0x33, 0x33, 0x33, 0x33, // CALLEE
        0x5A, // GAS
        0xFA, // STATICCALL
        0x50, // POP
        0x60, 0xC8, 0x5F, 0xF3, // RETURN(0, 200)
    ];
    let rep_static = run_call_with_contracts(
        Fork::Hegota,
        &[(CONTRACT, static_caller), (CALLEE, static_callee)],
        CONTRACT,
        500_000,
    );
    assert!(rep_static.is_success());
    assert_eq!(rep_static.output.as_ref(), &hex_bytes(CASE1_OUT)[..]);
}

#[test]
fn keccakf1600_rejected_on_all_pre_hegota_forks() {
    let pre_forks = [
        Fork::Frontier,
        Fork::Homestead,
        Fork::Byzantium,
        Fork::Istanbul,
        Fork::Berlin,
        Fork::London,
        Fork::Paris,
        Fork::Shanghai,
        Fork::Cancun,
        Fork::Prague,
        Fork::Osaka,
        Fork::BPO2,
        Fork::Amsterdam,
    ];
    // Use `PUSH1 0x00` (valid on every fork from Frontier onward, unlike `PUSH0`) so pre-Shanghai
    // forks reach `0x21` at PC 2 rather than halting earlier at PC 0.
    for fork in pre_forks {
        let rep = run_call(fork, vec![0x60, 0x00, KECCAKF1600, 0x00], 200_000);
        assert_eq!(
            rep.result,
            TxResult::Revert(ethrex_levm::errors::VMError::ExceptionalHalt(
                ExceptionalHalt::InvalidOpcode
            )),
            "0x21 must be InvalidOpcode on {fork:?}"
        );
    }
}

#[test]
fn keccakf1600_opcode_tracer_emits_mnemonic_and_gas() {
    let bc = vec![0x5F, KECCAKF1600, 0x5F, KECCAKF1600, 0x00];
    let mut db = make_db(&[(CONTRACT, bc)]);
    let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id: 1,
        nonce: 0,
        max_priority_fee_per_gas: 1,
        max_fee_per_gas: 10,
        gas_limit: 200_000,
        to: TxKind::Call(CONTRACT),
        value: U256::zero(),
        data: Bytes::new(),
        access_list: vec![],
        signature_y_parity: 0u8.into(),
        signature_r: U256::one(),
        signature_s: U256::one(),
        inner_hash: OnceCell::new(),
        sender_cache: {
            let cell = OnceCell::new();
            let _ = cell.set(SENDER);
            cell
        },
        cached_canonical: OnceCell::new(),
        verified_digest: Default::default(),
    });
    let cfg = OpcodeTracerConfig {
        enable_memory: true,
        disable_stack: false,
        disable_storage: true,
        enable_return_data: false,
        limit: 0,
    };
    let mut env = Environment {
        origin: SENDER,
        gas_limit: 200_000,
        block_gas_limit: 30_000_000,
        config: ethrex_levm::EVMConfig::new(
            Fork::Hegota,
            ethrex_levm::EVMConfig::canonical_values(Fork::Hegota),
        ),
        chain_id: U256::from(1),
        base_fee_per_gas: U256::from(1),
        gas_price: U256::from(1),
        ..Default::default()
    };
    env.config.fork = Fork::Hegota;
    let mut vm = VM::new(
        env,
        &mut db,
        &tx,
        LevmCallTracer::disabled(),
        VMType::L1,
        native_crypto(),
        None,
    )
    .expect("vm");
    vm.opcode_tracer.active = true;
    vm.opcode_tracer.cfg = cfg;
    let rep = vm.execute().expect("execute");
    assert!(rep.is_success());
    let trace_result = ethrex_common::tracing::OpcodeTraceResult {
        gas_used: rep.gas_used,
        pass: rep.is_success(),
        output: rep.output.clone(),
        steps: std::mem::take(&mut vm.opcode_tracer.logs),
    };
    let emit = StructLoggerEmit {
        mem_size: true,
        return_data: false,
        refund: false,
    };
    let json: Value = serde_json::to_value(StructLoggerResult {
        result: &trace_result,
        emit,
    })
    .expect("serialize");
    let logs = json["structLogs"].as_array().expect("structLogs");
    assert_eq!(logs[1]["op"], "KECCAKF1600");
    assert_eq!(logs[1]["gasCost"], 81);
    assert_eq!(logs[3]["op"], "KECCAKF1600");
    assert_eq!(logs[3]["gasCost"], 60);
}

#[test]
fn keccakf1600_permitted_in_eip8141_verify_frame() {
    // VERIFY frame runs KECCAKF1600(0) then APPROVE(APPROVE_EXECUTION | APPROVE_PAYMENT).
    let scope = APPROVE_EXECUTION | APPROVE_PAYMENT;
    let verify_code = vec![
        0x5F,
        KECCAKF1600,
        0x60,
        scope,
        0x5F,
        0x5F,
        0xAA, // APPROVE(0, 0, scope)
    ];
    let mut db = make_db(&[(SENDER, verify_code)]);
    let frame_tx = FrameTransaction {
        chain_id: 1,
        nonce_keys: vec![],
        nonce: 0,
        sender: SENDER,
        frames: vec![Frame {
            mode: u8::from(FrameMode::Verify),
            flags: scope,
            target: None,
            gas_limit: 100_000,
            state_gas_limit: 100_000,
            value: U256::zero(),
            data: Bytes::new(),
        }],
        max_fee: U256::from(10u64.pow(15)),
        max_priority_fee_per_gas: U256::one(),
        blob_versioned_hashes: vec![],
        inner_hash: Default::default(),
        cached_canonical: Default::default(),
    };
    let env = Environment {
        origin: SENDER,
        gas_limit: frame_tx.max_gas(),
        block_gas_limit: 30_000_000,
        config: ethrex_levm::EVMConfig::new(
            Fork::Hegota,
            ethrex_levm::EVMConfig::canonical_values(Fork::Hegota),
        ),
        chain_id: U256::from(1),
        base_fee_per_gas: U256::from(10),
        gas_price: frame_tx
            .fee_budget(U256::from(10), U256::zero())
            .map_or(U256::from(10), |b| b.gas_price),
        ..Default::default()
    };
    let tx = Transaction::FrameTransaction(frame_tx);
    let mut vm = VM::new(
        env,
        &mut db,
        &tx,
        LevmCallTracer::disabled(),
        VMType::L1,
        native_crypto(),
        None,
    )
    .expect("vm init");
    let report = vm.execute().expect("frame tx execute");
    assert!(
        report.is_success(),
        "KECCAKF1600 must succeed in EIP-8141 VERIFY frame: {:?}",
        report.result
    );
}
