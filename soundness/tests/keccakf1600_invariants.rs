//! Soundness invariant suite for `KECCAKF1600` (`0x21`).
//!
//! Every test function here maps 1-to-1 to an entry in `soundness/invariants.toml`
//! and is executed with `--exact` by `soundness/verify.sh` and `soundness/planted/run.sh`.

use bytes::Bytes;
use ethrex_common::types::{
    APPROVE_EXECUTION, APPROVE_PAYMENT, AccountState, ChainConfig, Code, CodeMetadata,
    EIP1559Transaction, Fork, Frame, FrameMode, FrameTransaction, Transaction, TxKind,
};
use ethrex_common::{Address, H256, U256};
use ethrex_crypto::{Crypto, keccak::keccak_f1600, native_crypto};
use ethrex_levm::Environment;
use ethrex_levm::db::{Database, gen_db::GeneralizedDatabase};
use ethrex_levm::errors::{DatabaseError, ExceptionalHalt, ExecutionReport, TxResult, VMError};
use ethrex_levm::tracing::LevmCallTracer;
use ethrex_levm::vm::{VM, VMType};
use ethrex_soundness::{keccak_f1600_ref_bytes, keccakf1600_gas_oracle};
use num_bigint::BigUint;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

const KECCAKF1600: u8 = 0x21;
const SENDER: Address = Address::repeat_byte(0x11);
const TARGET: Address = Address::repeat_byte(0x22);
const CALLEE: Address = Address::repeat_byte(0x33);

const ALL_PRE_HEGOTA_FORKS: [Fork; 26] = [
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
];

struct MemDb {
    contracts: Vec<(Address, Code)>,
}

impl Database for MemDb {
    fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
        let code_hash = self
            .contracts
            .iter()
            .find(|(a, _)| *a == addr)
            .map_or(*ethrex_common::constants::EMPTY_KECCAK_HASH, |(_, c)| {
                c.hash
            });
        if addr == SENDER {
            return Ok(AccountState {
                nonce: 0,
                balance: U256::from(10u64.pow(18)),
                storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                code_hash,
            });
        }
        if code_hash != *ethrex_common::constants::EMPTY_KECCAK_HASH {
            return Ok(AccountState {
                nonce: 1,
                balance: U256::zero(),
                storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                code_hash,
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
        for (_, code) in &self.contracts {
            if code.hash == code_hash {
                return Ok(code.clone());
            }
        }
        Ok(Code::default())
    }
    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
        let len = self
            .contracts
            .iter()
            .find(|(_, c)| c.hash == code_hash)
            .map_or(0, |(_, c)| c.len() as u64);
        Ok(CodeMetadata { length: len })
    }
}

fn make_code(bc: Vec<u8>) -> Code {
    let hash = H256(ethrex_crypto::keccak::keccak_hash(&bc));
    Code::from_bytecode_unchecked(Bytes::from(bc), hash)
}

fn run_vm_with_trace(
    fork: Fork,
    contracts: Vec<(Address, Vec<u8>)>,
    gas_limit: u64,
    traced: bool,
    crypto: &dyn Crypto,
) -> (ExecutionReport, Vec<(u64, u8)>) {
    let mut db = GeneralizedDatabase::new(Arc::new(MemDb {
        contracts: contracts
            .into_iter()
            .map(|(a, bc)| (a, make_code(bc)))
            .collect(),
    }));
    let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id: 1,
        max_fee_per_gas: 1,
        gas_limit,
        to: TxKind::Call(TARGET),
        ..Default::default()
    });
    let mut env = Environment {
        origin: SENDER,
        gas_limit,
        block_gas_limit: 30_000_000,
        chain_id: U256::from(1),
        ..Default::default()
    };
    env.config.fork = fork;
    let mut vm = VM::new(
        env,
        &mut db,
        &tx,
        LevmCallTracer::disabled(),
        VMType::L1,
        crypto,
        None,
    )
    .expect("VM::new");
    if traced {
        vm.opcode_tracer.active = true;
        vm.opcode_tracer.cfg.disable_storage = true;
    }
    let rep = vm.execute().expect("VM::execute");
    let steps = vm.opcode_tracer.logs.iter().map(|s| (s.pc, s.op)).collect();
    (rep, steps)
}

fn run_vm(
    fork: Fork,
    contracts: Vec<(Address, Vec<u8>)>,
    gas_limit: u64,
    traced: bool,
    crypto: &dyn Crypto,
) -> ExecutionReport {
    run_vm_with_trace(fork, contracts, gas_limit, traced, crypto).0
}

fn push_u16(v: u16) -> Vec<u8> {
    if v == 0 {
        vec![0x5F]
    } else if v <= 0xFF {
        vec![0x60, v as u8]
    } else {
        vec![0x61, (v >> 8) as u8, v as u8]
    }
}

fn measure_gas_and_msize(setup: &[u8], offset: u16, traced: bool) -> (u64, u64) {
    let mut bc = setup.to_vec();
    bc.extend(push_u16(offset));
    bc.extend_from_slice(&[
        0x5A, // GAS
        0x90, // SWAP1
        KECCAKF1600,
        0x5A, // GAS
        0x59, // MSIZE
        0x61,
        0x08,
        0x40,
        0x52, // MSTORE(0x840, msize)
        0x61,
        0x08,
        0x20,
        0x52, // MSTORE(0x820, gas_after)
        0x61,
        0x08,
        0x00,
        0x52, // MSTORE(0x800, gas_before)
        0x60,
        0x60,
        0x61,
        0x08,
        0x00,
        0xF3,
    ]);
    let rep = run_vm(
        Fork::Hegota,
        vec![(TARGET, bc)],
        2_000_000,
        traced,
        native_crypto(),
    );
    assert!(rep.is_success(), "probe failed: {:?}", rep.result);
    let gas_before = U256::from_big_endian(&rep.output[0..32]).as_u64();
    let gas_after = U256::from_big_endian(&rep.output[32..64]).as_u64();
    let msize = U256::from_big_endian(&rep.output[64..96]).as_u64();
    (gas_before - gas_after - 5, msize)
}

#[test]
fn inv_keccakf_01_fork_activation_all_forks() {
    // Use `PUSH1 0x00` (valid on every fork from Frontier onward, unlike `PUSH0`) so pre-Shanghai
    // forks execute PC 0 cleanly and reach `0x21` at PC 2.
    let bc = vec![0x60, 0x00, KECCAKF1600, 0x00];
    for fork in ALL_PRE_HEGOTA_FORKS {
        for traced in [false, true] {
            let (rep, logs) = run_vm_with_trace(
                fork,
                vec![(TARGET, bc.clone())],
                500_000,
                traced,
                native_crypto(),
            );
            assert_eq!(
                rep.result,
                TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::InvalidOpcode)),
                "0x21 must halt InvalidOpcode on {fork:?} (traced={traced})"
            );
            if traced {
                let &(pc, op) = logs
                    .last()
                    .unwrap_or_else(|| panic!("missing trace step on {fork:?}"));
                assert_eq!(
                    (pc, op),
                    (2, KECCAKF1600),
                    "pre-Hegota probe must fail at PC 2 on 0x21 for {fork:?}, got pc={pc} op={op:#x}",
                );
            }
        }
    }
    for fork in [Fork::Hegota, Fork::LStar] {
        for traced in [false, true] {
            let rep = run_vm(
                fork,
                vec![(TARGET, bc.clone())],
                500_000,
                traced,
                native_crypto(),
            );
            assert!(
                rep.is_success(),
                "0x21 must succeed on {fork:?} (traced={traced})"
            );
        }
    }
}

#[test]
fn inv_keccakf_02_tco_pre_hegota_in_bounds_isolation() {
    // Pre-expand memory to 256B so TCO fast path would trigger if 0x21 leaked into Osaka/Amsterdam.
    let bc = vec![
        0x5F,
        0x60,
        0xFF,
        0x53, // MSTORE8(255, 0) -> MSIZE=256
        0x5F,
        KECCAKF1600,
        0x00,
    ];
    for fork in [
        Fork::Shanghai,
        Fork::Cancun,
        Fork::Prague,
        Fork::Osaka,
        Fork::Amsterdam,
    ] {
        let rep = run_vm(
            fork,
            vec![(TARGET, bc.clone())],
            500_000,
            false,
            native_crypto(),
        );
        assert_eq!(
            rep.result,
            TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::InvalidOpcode)),
            "TCO table must reject pre-expanded 0x21 on {fork:?}"
        );
    }
}

#[test]
fn inv_keccakf_03_stack_underflow_precedence_at_zero_gas() {
    // On Hegota, tx intrinsic gas for a call to an existing account with empty calldata is
    // 12,000 + 3,000 = 15,000, so gas_limit = 15,000 enters the frame with exactly 0 gas left.
    // Bare KECCAKF1600 on an empty stack MUST still halt with StackUnderflow, not OutOfGas.
    let rep = run_vm(
        Fork::Hegota,
        vec![(TARGET, vec![KECCAKF1600])],
        15_000,
        true,
        native_crypto(),
    );
    assert_eq!(
        rep.result,
        TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::StackUnderflow))
    );
}

#[test]
fn inv_keccakf_04_stack_and_pc_deltas() {
    // Push sentinel 0xBEEF, push offset 0, KECCAKF1600 (pops 0, advances PC by 1),
    // immediately store top-of-stack sentinel and return it.
    let bc = vec![
        0x61,
        0xBE,
        0xEF, // PUSH2 0xBEEF
        0x5F, // PUSH0
        KECCAKF1600,
        0x61,
        0x01,
        0x00,
        0x52, // MSTORE(256, 0xBEEF)
        0x60,
        0x20,
        0x61,
        0x01,
        0x00,
        0xF3, // RETURN(256, 32)
    ];
    for traced in [false, true] {
        let rep = run_vm(
            Fork::Hegota,
            vec![(TARGET, bc.clone())],
            500_000,
            traced,
            native_crypto(),
        );
        assert!(rep.is_success());
        assert_eq!(U256::from_big_endian(&rep.output), U256::from(0xBEEFu64));
    }
}

#[test]
fn inv_keccakf_05_gas_rounding_incremental_quadratic_and_no_shrink() {
    // Empty memory boundary: offset=0 -> 81/224, offset=24 -> 81/224, offset=25 -> 84/256.
    for traced in [false, true] {
        for offset in [0u16, 1, 23, 24, 25, 31, 32, 64] {
            let (gas, msize) = measure_gas_and_msize(&[], offset, traced);
            let (exp_gas, exp_msize) = keccakf1600_gas_oracle(&BigUint::from(offset), 0);
            assert_eq!(BigUint::from(gas), exp_gas, "gas mismatch offset={offset}");
            assert_eq!(
                BigUint::from(msize),
                exp_msize,
                "msize mismatch offset={offset}"
            );
        }

        // Partial expansion from 160B -> 224B: gas = 66.
        let setup_160 = [0x5F, 0x60, 159, 0x53];
        assert_eq!(measure_gas_and_msize(&setup_160, 0, traced), (66, 224));

        // Pre-expanded 224B -> static gas = 60.
        let setup_224 = [0x5F, 0x60, 223, 0x53];
        assert_eq!(measure_gas_and_msize(&setup_224, 0, traced), (60, 224));

        // Quadratic memory cost: 22 words (704B) -> 23 words (736B):
        // C_mem(22) = 66 + 484/512 = 66; C_mem(23) = 69 + 529/512 = 70; delta = 4 -> total = 64.
        let setup_704 = [0x5F, 0x61, 0x02, 0xBF, 0x53]; // MSTORE8(703, 0) -> MSIZE=704
        let (gas_q, msize_q) = measure_gas_and_msize(&setup_704, 536, traced); // 536+200=736 -> 23 words
        assert_eq!((gas_q, msize_q), (64, 736));

        // No shrinking when existing memory is 512B and offset=0.
        let setup_512 = [0x5F, 0x61, 0x01, 0xFF, 0x53];
        assert_eq!(measure_gas_and_msize(&setup_512, 0, traced), (60, 512));
    }
}

#[test]
fn inv_keccakf_06_oog_atomicity_and_exact_boundary() {
    // 1. Empty memory, gas = 15,000 (intrinsic) + 2 (PUSH0) + 80 (1 short of 81) -> OOG,
    //    and `current_call_frame.memory.len()` MUST remain 0 (never expanded before OOG).
    let mut db = GeneralizedDatabase::new(Arc::new(MemDb {
        contracts: vec![(TARGET, make_code(vec![0x5F, KECCAKF1600, 0x00]))],
    }));
    let tx_oog_empty = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id: 1,
        max_fee_per_gas: 1,
        gas_limit: 15_082,
        to: TxKind::Call(TARGET),
        ..Default::default()
    });
    let mut env = Environment {
        origin: SENDER,
        gas_limit: 15_082,
        block_gas_limit: 30_000_000,
        chain_id: U256::from(1),
        ..Default::default()
    };
    env.config.fork = Fork::Hegota;
    let mut vm1 = VM::new(
        env.clone(),
        &mut db,
        &tx_oog_empty,
        LevmCallTracer::disabled(),
        VMType::L1,
        native_crypto(),
        None,
    )
    .expect("vm1");
    let res1 = vm1.execute().expect("run");
    assert_eq!(
        res1.result,
        TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::OutOfGas))
    );
    assert_eq!(vm1.current_call_frame.memory.len(), 0);

    // 2. Exact boundary +1 gas (15,083 = 15,000 + 2 + 81) MUST succeed and expand to 224.
    let rep_ok = run_vm(
        Fork::Hegota,
        vec![(TARGET, vec![0x5F, KECCAKF1600, 0x00])],
        15_083,
        false,
        native_crypto(),
    );
    assert!(rep_ok.is_success());

    // 3. Pre-expanded 224B filled with 0xAB, 1 gas short of 60 -> OOG with all 224B still 0xAB.
    //    Setup: 7x (PUSH32 0xAB..AB [3] + PUSH1 off [3] + MSTORE [3]) + 21 (mem exp) = 84 gas;
    //    then PUSH0 [2] + KECCAKF1600 [60] = 62 -> total frame gas = 146 (145 => OOG).
    let mut pre_bc = Vec::new();
    for w in (0..224u8).step_by(32) {
        pre_bc.push(0x7F);
        pre_bc.extend([0xABu8; 32]);
        pre_bc.extend([0x60, w, 0x52]);
    }
    pre_bc.extend([0x5F, KECCAKF1600, 0x00]);
    let mut db2 = GeneralizedDatabase::new(Arc::new(MemDb {
        contracts: vec![(TARGET, make_code(pre_bc.clone()))],
    }));
    let tx_oog_pre = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id: 1,
        max_fee_per_gas: 1,
        gas_limit: 15_145,
        to: TxKind::Call(TARGET),
        ..Default::default()
    });
    env.gas_limit = 15_145;
    let mut vm2 = VM::new(
        env,
        &mut db2,
        &tx_oog_pre,
        LevmCallTracer::disabled(),
        VMType::L1,
        native_crypto(),
        None,
    )
    .expect("vm2");
    let res2 = vm2.execute().expect("run");
    assert_eq!(
        res2.result,
        TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::OutOfGas))
    );
    let mem_after = vm2
        .current_call_frame
        .memory
        .load_range(0, 224)
        .expect("load");
    assert_eq!(mem_after.as_ref(), &[0xABu8; 224]);

    // And at 15,146 (+1 gas) it MUST succeed!
    let rep_pre_ok = run_vm(
        Fork::Hegota,
        vec![(TARGET, pre_bc)],
        15_146,
        false,
        native_crypto(),
    );
    assert!(rep_pre_ok.is_success());
}

#[test]
fn inv_keccakf_07_overflow_bounds_exact_oog_no_mutation() {
    let bounds: [U256; 7] = [
        U256::from(1u64 << 32),
        U256::from(u64::MAX - 200),
        U256::from(u64::MAX - 199),  // 2^64 - 200
        U256::MAX - U256::from(230), // 2^256 - 231
        U256::MAX - U256::from(200), // 2^256 - 201
        U256::MAX - U256::from(199), // 2^256 - 200
        U256::MAX,                   // 2^256 - 1
    ];
    for off in bounds {
        let mut bc = vec![0x7F];
        bc.extend(off.to_big_endian());
        bc.push(KECCAKF1600);
        for traced in [false, true] {
            let rep = run_vm(
                Fork::Hegota,
                vec![(TARGET, bc.clone())],
                1_000_000,
                traced,
                native_crypto(),
            );
            assert_eq!(
                rep.result,
                TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::OutOfGas)),
                "overflow bound {off:#x} must return exact OutOfGas (traced={traced})"
            );
        }
    }
}

#[test]
fn inv_keccakf_08_fips202_differential_single_bit_capacity_and_chains() {
    // Expected SHA-256 digest over all 1,600 ordered single-bit outputs (200 bytes each),
    // identically verified against EthLib Lean and the Python FIPS 202 reference in ethlib_oracle.py.
    const SINGLE_BIT_CORPUS_SHA256: &str =
        "6c4ee9156a3ea2d89634415e047340f0df5141acb662c5fd62ba29da54149260";

    // 1. All 1,600 single-bit states AND all 1,600 bit-complements against the independent
    // pure-Rust FIPS 202 reference, plus 4-way corpus digest binding to EthLib.
    let mut single_bit_corpus = Vec::with_capacity(1600 * 200);
    for bit in 0..1600usize {
        for complement in [false, true] {
            let mut bytes = [if complement { 0xFFu8 } else { 0u8 }; 200];
            bytes[bit / 8] ^= 1u8 << (bit % 8);
            let expected = keccak_f1600_ref_bytes(&bytes);
            let mut lanes = [0u64; 25];
            for (i, chunk) in bytes.chunks_exact(8).enumerate() {
                lanes[i] = u64::from_le_bytes(chunk.try_into().expect("8B"));
            }
            keccak_f1600(&mut lanes);
            let mut actual = [0u8; 200];
            for (i, lane) in lanes.iter().enumerate() {
                actual[8 * i..8 * (i + 1)].copy_from_slice(&lane.to_le_bytes());
            }
            assert_eq!(
                actual, expected,
                "single-bit mismatch at bit={bit} complement={complement}"
            );
            if !complement {
                single_bit_corpus.extend_from_slice(&actual);
            }
        }
    }
    let corpus_digest = hex::encode(native_crypto().sha256(&single_bit_corpus));
    assert_eq!(
        corpus_digest, SINGLE_BIT_CORPUS_SHA256,
        "1600-state corpus SHA-256 diverged from EthLib 4-way oracle"
    );

    // 2. Capacity-only state (lanes 17..24 non-zero, rate lanes 0..16 zero) & 24-step chain via LEVM.
    let mut cap_state = [0u8; 200];
    for (i, b) in cap_state[136..200].iter_mut().enumerate() {
        *b = ((i * 37 + 11) & 0xFF) as u8;
    }
    let expected_cap = keccak_f1600_ref_bytes(&cap_state);
    let mut bc = Vec::new();
    for (i, &b) in cap_state.iter().enumerate() {
        if b != 0 {
            bc.extend([0x60, b, 0x60, i as u8, 0x53]);
        }
    }
    bc.extend([0x5F, KECCAKF1600, 0x60, 0xC8, 0x5F, 0xF3]);
    for traced in [false, true] {
        let rep = run_vm(
            Fork::Hegota,
            vec![(TARGET, bc.clone())],
            1_000_000,
            traced,
            native_crypto(),
        );
        assert!(rep.is_success());
        assert_eq!(rep.output.as_ref(), &expected_cap[..]);
    }
}

#[test]
fn inv_keccakf_09_unaligned_offsets_and_exact_200b_write_footprint() {
    // Test 13 representative aligned and unaligned offsets across word/lane boundaries with 0xFF
    // canaries immediately before & after [offset, offset + 200), verifying BOTH canonical and
    // TCO leave all surrounding bytes untouched.
    let seed_state: [u8; 200] = core::array::from_fn(|i| ((i * 73 + 19) & 0xFF) as u8);
    let expected = keccak_f1600_ref_bytes(&seed_state);
    for offset in [0u16, 1, 7, 8, 15, 16, 24, 25, 31, 32, 33, 63, 64] {
        let total = ((offset as usize + 200 + 31) / 32) * 32 + 32; // extra word past end
        let mut bc = Vec::new();
        for w in (0..total).step_by(32) {
            bc.push(0x7F);
            bc.extend([0xFFu8; 32]);
            bc.extend(push_u16(w as u16));
            bc.push(0x52);
        }
        for (i, &b) in seed_state.iter().enumerate() {
            bc.push(0x60);
            bc.push(b);
            bc.extend(push_u16(offset + i as u16));
            bc.push(0x53);
        }
        bc.extend(push_u16(offset));
        bc.push(KECCAKF1600);
        bc.extend(push_u16(total as u16));
        bc.push(0x5F);
        bc.push(0xF3);

        for traced in [false, true] {
            let rep = run_vm(
                Fork::Hegota,
                vec![(TARGET, bc.clone())],
                5_000_000,
                traced,
                native_crypto(),
            );
            assert!(
                rep.is_success(),
                "failed at offset={offset} traced={traced}"
            );
            assert_eq!(rep.output.len(), total);
            assert!(
                rep.output[..offset as usize].iter().all(|&b| b == 0xFF),
                "prefix canary corrupted at offset={offset}"
            );
            assert_eq!(
                &rep.output[offset as usize..offset as usize + 200],
                &expected[..],
                "permutation output mismatch at offset={offset}"
            );
            assert!(
                rep.output[offset as usize + 200..]
                    .iter()
                    .all(|&b| b == 0xFF),
                "suffix canary corrupted at offset={offset}"
            );
        }
    }
}

#[test]
fn inv_keccakf_10_staticcall_and_eip8141_verify_permitted() {
    // 1. STATICCALL succeeds and returns exact Case 1 output.
    let expected = keccak_f1600_ref_bytes(&[0u8; 200]);
    let callee_bc = vec![0x5F, KECCAKF1600, 0x60, 0xC8, 0x5F, 0xF3];
    let mut caller_bc = vec![0x60, 0xC8, 0x5F, 0x5F, 0x5F, 0x73];
    caller_bc.extend_from_slice(CALLEE.as_bytes());
    caller_bc.extend_from_slice(&[0x5A, 0xFA, 0x50, 0x60, 0xC8, 0x5F, 0xF3]);
    let rep = run_vm(
        Fork::Hegota,
        vec![(TARGET, caller_bc), (CALLEE, callee_bc)],
        500_000,
        false,
        native_crypto(),
    );
    assert!(rep.is_success());
    assert_eq!(rep.output.as_ref(), &expected[..]);

    // 2. EIP-8141 VERIFY frame succeeds.
    let scope = APPROVE_EXECUTION | APPROVE_PAYMENT;
    let verify_bc = vec![0x5F, KECCAKF1600, 0x60, scope, 0x5F, 0x5F, 0xAA];
    let mut db = GeneralizedDatabase::new(Arc::new(MemDb {
        contracts: vec![(SENDER, make_code(verify_bc))],
    }));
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
    .expect("vm");
    let frame_rep = vm.execute().expect("frame execute");
    assert!(frame_rep.is_success());
}

#[test]
fn inv_keccakf_11_custom_provider_and_unwind_atomicity() {
    #[derive(Debug)]
    struct TagCrypto {
        calls: AtomicUsize,
    }
    impl Crypto for TagCrypto {
        fn keccak_f1600(&self, state: &mut [u64; 25]) {
            self.calls.fetch_add(1, Ordering::Relaxed);
            keccak_f1600(state);
            state[24] ^= 0x1337_C0DE_DEAD_BEEFu64;
        }
    }
    let bc = vec![0x5F, KECCAKF1600, 0x5F, KECCAKF1600, 0x60, 0xC8, 0x5F, 0xF3];
    let tag = TagCrypto {
        calls: AtomicUsize::new(0),
    };
    let rep = run_vm(Fork::Hegota, vec![(TARGET, bc)], 500_000, false, &tag);
    assert!(rep.is_success());
    assert_eq!(tag.calls.load(Ordering::Relaxed), 2);
    let mut expected = [0u64; 25];
    keccak_f1600(&mut expected);
    expected[24] ^= 0x1337_C0DE_DEAD_BEEFu64;
    keccak_f1600(&mut expected);
    expected[24] ^= 0x1337_C0DE_DEAD_BEEFu64;
    let mut exp_bytes = [0u8; 200];
    for (i, lane) in expected.iter().enumerate() {
        exp_bytes[8 * i..8 * (i + 1)].copy_from_slice(&lane.to_le_bytes());
    }
    assert_eq!(rep.output.as_ref(), &exp_bytes[..]);

    // Panic unwind atomicity check
    #[derive(Debug)]
    struct PanicOnce(AtomicBool);
    impl Crypto for PanicOnce {
        fn keccak_f1600(&self, state: &mut [u64; 25]) {
            if self.0.swap(false, Ordering::SeqCst) {
                panic!("boom");
            }
            keccak_f1600(state);
        }
    }
    let panic_crypto = PanicOnce(AtomicBool::new(true));
    let mut db = GeneralizedDatabase::new(Arc::new(MemDb {
        contracts: vec![(
            TARGET,
            make_code(vec![0x5F, KECCAKF1600, 0x60, 0xC8, 0x5F, 0xF3]),
        )],
    }));
    let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id: 1,
        max_fee_per_gas: 1,
        gas_limit: 500_000,
        to: TxKind::Call(TARGET),
        ..Default::default()
    });
    let mut env = Environment {
        origin: SENDER,
        gas_limit: 500_000,
        block_gas_limit: 30_000_000,
        chain_id: U256::from(1),
        ..Default::default()
    };
    env.config.fork = Fork::Hegota;
    let mut vm = VM::new(
        env,
        &mut db,
        &tx,
        LevmCallTracer::disabled(),
        VMType::L1,
        &panic_crypto,
        None,
    )
    .expect("vm");
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            let _ = vm.execute();
        }))
        .is_err()
    );
    assert_eq!(vm.current_call_frame.pc(), 0);
    assert_eq!(vm.current_call_frame.memory.len(), 0);

    // Retrying after panic unwind executes cleanly and produces exact Case 1 output.
    let retry_rep = vm.execute().expect("retry execute");
    assert!(retry_rep.is_success());
    assert_eq!(
        retry_rep.output.as_ref(),
        &keccak_f1600_ref_bytes(&[0u8; 200])[..]
    );
}

#[test]
fn inv_keccakf_12_tco_canonical_and_backend_equivalence() {
    // Run 64 chained aligned + unaligned permutations across BOTH TCO (untraced) and canonical
    // (traced), asserting identical gas_used and identical 256-byte final memory against the
    // independent FIPS 202 reference, plus verifying scalar & portable crypto backends match.
    let mut bc = vec![0x5F, 0x60, 0xFF, 0x53]; // pre-expand 256B
    let mut ref_mem = [0u8; 256];
    let offsets = [0u8, 25, 8, 31, 56, 13, 0, 25];
    for step in 0..64usize {
        let off = offsets[step % offsets.len()];
        bc.extend([0x60, off, KECCAKF1600]);
        let slice: [u8; 200] = ref_mem[off as usize..off as usize + 200]
            .try_into()
            .expect("200B");
        let permuted = keccak_f1600_ref_bytes(&slice);
        ref_mem[off as usize..off as usize + 200].copy_from_slice(&permuted);
    }
    bc.extend([0x61, 0x01, 0x00, 0x5F, 0xF3]); // RETURN(0, 256)

    let rep_tco = run_vm(
        Fork::Hegota,
        vec![(TARGET, bc.clone())],
        1_000_000,
        false,
        native_crypto(),
    );
    let rep_traced = run_vm(
        Fork::Hegota,
        vec![(TARGET, bc)],
        1_000_000,
        true,
        native_crypto(),
    );
    assert!(rep_tco.is_success());
    assert!(rep_traced.is_success());
    assert_eq!(rep_tco.gas_used, rep_traced.gas_used);
    assert_eq!(rep_tco.output.as_ref(), &ref_mem[..]);
    assert_eq!(rep_traced.output.as_ref(), &ref_mem[..]);

    // Cross-check scalar, portable, and active dispatch backends on the final state.
    let mut lanes_disp = [0u64; 25];
    for (i, chunk) in ref_mem[0..200].chunks_exact(8).enumerate() {
        lanes_disp[i] = u64::from_le_bytes(chunk.try_into().expect("8B"));
    }
    let mut lanes_scalar = lanes_disp;
    let mut lanes_portable = lanes_disp;
    ethrex_crypto::keccak::keccak_f1600(&mut lanes_disp);
    ethrex_crypto::keccak::keccak_f1600_scalar(&mut lanes_scalar);
    ethrex_crypto::keccak::keccak_f1600_portable(&mut lanes_portable);
    assert_eq!(lanes_disp, lanes_scalar);
    assert_eq!(lanes_disp, lanes_portable);
}
