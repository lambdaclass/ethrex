//! Release-mode benchmark harness for `KECCAKF1600` (`0x21`):
//! 1. Raw `ethrex-crypto` permutation kernels (active dispatch, scalar asm, portable) vs `keccak_hash(135B)`.
//! 2. Worst-case LEVM DoS microbenchmarks (`KECCAKF1600` aligned/unaligned vs `KECCAK256(0,135)` vs `MCOPY`).
//! 3. End-to-end PQ verifier suite from a JSON fixture manifest (correctness gate, execution gas,
//!    Hegotá 64-gas/byte calldata floor, opcode counts, wall-clock latency, and gas-sensitivity sweep).

use bytes::Bytes;
use ethrex_common::types::{
    AccountState, ChainConfig, Code, CodeMetadata, EIP1559Transaction, Fork, Transaction, TxKind,
};
use ethrex_common::{Address, H256, U256};
use ethrex_crypto::native_crypto;
use ethrex_levm::db::{Database, gen_db::GeneralizedDatabase};
use ethrex_levm::errors::DatabaseError;
use ethrex_levm::tracing::LevmCallTracer;
use ethrex_levm::vm::{VM, VMType};
use ethrex_levm::{EVMConfig, Environment};
use serde_json::{Value, json};
use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

const SENDER: Address = Address::repeat_byte(0x11);
const TARGET: Address = Address::repeat_byte(0x22);

struct BenchDb {
    accounts: Vec<(Address, Code)>,
}

impl Database for BenchDb {
    fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
        let code_hash = self
            .accounts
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
        for (_, code) in &self.accounts {
            if code.hash == code_hash {
                return Ok(code.clone());
            }
        }
        Ok(Code::default())
    }
    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
        let length = self
            .accounts
            .iter()
            .find(|(_, c)| c.hash == code_hash)
            .map_or(0, |(_, c)| c.len() as u64);
        Ok(CodeMetadata { length })
    }
}

fn make_code(bc: Vec<u8>) -> Code {
    let hash = H256(ethrex_crypto::keccak::keccak_hash(&bc));
    Code::from_bytecode_unchecked(Bytes::from(bc), hash)
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn bench_raw_kernels() -> Value {
    const BATCH_ITERS: usize = 50_000;
    const SAMPLES: usize = 31;

    let mut samples_active = Vec::with_capacity(SAMPLES);
    let mut samples_scalar = Vec::with_capacity(SAMPLES);
    let mut samples_portable = Vec::with_capacity(SAMPLES);
    let mut samples_keccak256_135 = Vec::with_capacity(SAMPLES);

    let mut st = [0u64; 25];
    let msg135 = [0x5Au8; 135];
    // Warmup
    for _ in 0..5_000 {
        ethrex_crypto::keccak::keccak_f1600(&mut st);
        ethrex_crypto::keccak::keccak_f1600_scalar(&mut st);
        ethrex_crypto::keccak::keccak_f1600_portable(&mut st);
        black_box(ethrex_crypto::keccak::keccak_hash(black_box(&msg135)));
    }

    for _ in 0..SAMPLES {
        let mut s = st;
        let t0 = Instant::now();
        for _ in 0..BATCH_ITERS {
            ethrex_crypto::keccak::keccak_f1600(black_box(&mut s));
        }
        black_box(s);
        samples_active.push(t0.elapsed().as_nanos() as f64 / BATCH_ITERS as f64);

        let mut s = st;
        let t0 = Instant::now();
        for _ in 0..BATCH_ITERS {
            ethrex_crypto::keccak::keccak_f1600_scalar(black_box(&mut s));
        }
        black_box(s);
        samples_scalar.push(t0.elapsed().as_nanos() as f64 / BATCH_ITERS as f64);

        let mut s = st;
        let t0 = Instant::now();
        for _ in 0..BATCH_ITERS {
            ethrex_crypto::keccak::keccak_f1600_portable(black_box(&mut s));
        }
        black_box(s);
        samples_portable.push(t0.elapsed().as_nanos() as f64 / BATCH_ITERS as f64);

        let t0 = Instant::now();
        let mut acc = [0u8; 32];
        for _ in 0..BATCH_ITERS {
            acc = ethrex_crypto::keccak::keccak_hash(black_box(&msg135));
        }
        black_box(acc);
        samples_keccak256_135.push(t0.elapsed().as_nanos() as f64 / BATCH_ITERS as f64);
    }

    for v in [
        &mut samples_active,
        &mut samples_scalar,
        &mut samples_portable,
        &mut samples_keccak256_135,
    ] {
        v.sort_by(|a, b| a.total_cmp(b));
    }

    json!({
        "active_backend": ethrex_crypto::keccak::keccak_f1600_backend_name(),
        "keccak_f1600_active_ns": { "median": percentile(&samples_active, 0.5), "p95": percentile(&samples_active, 0.95) },
        "keccak_f1600_scalar_ns": { "median": percentile(&samples_scalar, 0.5), "p95": percentile(&samples_scalar, 0.95) },
        "keccak_f1600_portable_ns": { "median": percentile(&samples_portable, 0.5), "p95": percentile(&samples_portable, 0.95) },
        "keccak256_135b_ns": { "median": percentile(&samples_keccak256_135, 0.5), "p95": percentile(&samples_keccak256_135, 0.95) },
    })
}

/// Builds a loop bytecode: pre-expands memory to 512 bytes, then executes `iters` iterations
/// of an unrolled 64-op body (`total_ops = iters * 64`).
fn build_loop_bytecode(body_op: &[u8], unroll: usize, iters: u16) -> Vec<u8> {
    let mut bc = vec![
        0x5F,
        0x61,
        0x01,
        0xFF,
        0x53, // MSTORE8(511, 0) -> MSIZE = 512
        0x61,
        (iters >> 8) as u8,
        iters as u8, // PUSH2 iters (loop counter)
    ];
    let loop_pc = bc.len() as u16;
    bc.push(0x5B); // JUMPDEST
    for _ in 0..unroll {
        bc.extend_from_slice(body_op);
    }
    bc.extend_from_slice(&[
        0x60,
        0x01,
        0x90,
        0x03, // counter = counter - 1
        0x80, // DUP1
        0x61,
        (loop_pc >> 8) as u8,
        loop_pc as u8, // PUSH2 loop_pc
        0x57,          // JUMPI
        0x50,          // POP
        0x00,          // STOP
    ]);
    bc
}

fn bench_dos_workloads() -> Value {
    const UNROLL: usize = 64;
    const ITERS: u16 = 400; // 25,600 ops per tx (~1.6M gas per tx)
    const TOTAL_OPS: usize = UNROLL * (ITERS as usize);
    const SAMPLES: usize = 31;

    let workloads: Vec<(&str, Vec<u8>, u64)> = vec![
        ("keccakf1600_aligned_0", vec![0x5F, 0x21], 60),
        ("keccakf1600_unaligned_25", vec![0x60, 0x19, 0x21], 60),
        ("keccakf1600_unaligned_1", vec![0x60, 0x01, 0x21], 60),
        ("keccakf1600_unaligned_7", vec![0x60, 0x07, 0x21], 60),
        ("keccakf1600_unaligned_31", vec![0x60, 0x1F, 0x21], 60),
        ("keccakf1600_unaligned_63", vec![0x60, 0x3F, 0x21], 60),
        ("keccak256_135b", vec![0x60, 0x87, 0x5F, 0x20, 0x50], 60),
        ("mcopy_200b_self", vec![0x60, 0xC8, 0x5F, 0x5F, 0x5E], 24),
        (
            "mcopy_200b_disjoint",
            vec![0x60, 0xC8, 0x61, 0x01, 0x00, 0x5F, 0x5E],
            24,
        ),
    ];

    let mut results = serde_json::Map::new();
    let mut keccak256_ns_median = 0.0f64;

    for (name, body, prim_gas) in &workloads {
        let bc = build_loop_bytecode(body, UNROLL, ITERS);
        let db_arc = Arc::new(BenchDb {
            accounts: vec![(TARGET, make_code(bc))],
        });
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            max_fee_per_gas: 1,
            gas_limit: 20_000_000,
            to: TxKind::Call(TARGET),
            ..Default::default()
        });
        let env = Environment {
            origin: SENDER,
            gas_limit: 20_000_000,
            block_gas_limit: 30_000_000,
            config: EVMConfig::new(Fork::Hegota, EVMConfig::canonical_values(Fork::Hegota)),
            chain_id: U256::from(1),
            ..Default::default()
        };

        // Warmup + capture exact tx gas_used
        let mut tx_gas_used = 0u64;
        for _ in 0..3 {
            let mut db = GeneralizedDatabase::new(db_arc.clone());
            let mut vm = VM::new(
                env.clone(),
                &mut db,
                &tx,
                LevmCallTracer::disabled(),
                VMType::L1,
                native_crypto(),
                None,
            )
            .expect("vm");
            let rep = vm.execute().expect("exec");
            assert!(rep.is_success(), "workload {name} failed: {:?}", rep.result);
            tx_gas_used = rep.gas_used;
        }
        let exec_gas = tx_gas_used.saturating_sub(15_000);

        let mut ns_per_op = Vec::with_capacity(SAMPLES);
        let mut mgas_per_s = Vec::with_capacity(SAMPLES);
        for _ in 0..SAMPLES {
            let mut db = GeneralizedDatabase::new(db_arc.clone());
            let mut vm = VM::new(
                env.clone(),
                &mut db,
                &tx,
                LevmCallTracer::disabled(),
                VMType::L1,
                native_crypto(),
                None,
            )
            .expect("vm");
            let t0 = Instant::now();
            let rep = vm.execute().expect("exec");
            let dt_ns = t0.elapsed().as_nanos() as f64;
            black_box(rep.gas_used);
            ns_per_op.push(dt_ns / TOTAL_OPS as f64);
            mgas_per_s.push((exec_gas as f64 * 1_000.0) / dt_ns);
        }
        ns_per_op.sort_by(|a, b| a.total_cmp(b));
        mgas_per_s.sort_by(|a, b| a.total_cmp(b));
        let med_ns = percentile(&ns_per_op, 0.5);
        let med_mgas = percentile(&mgas_per_s, 0.5);
        let prim_mgas = (*prim_gas as f64 * 1_000.0) / med_ns;
        if *name == "keccak256_135b" {
            keccak256_ns_median = med_ns;
        }
        results.insert(
            (*name).to_string(),
            json!({
                "primitive_gas": prim_gas,
                "exec_gas": exec_gas,
                "ops": TOTAL_OPS,
                "ns_per_op_median": med_ns,
                "ns_per_op_p95": percentile(&ns_per_op, 0.95),
                "loop_mgas_per_s_median": med_mgas,
                "primitive_mgas_per_s_median": prim_mgas,
            }),
        );
    }

    if keccak256_ns_median > 0.0 {
        for key in [
            "keccakf1600_aligned_0",
            "keccakf1600_unaligned_25",
            "keccakf1600_unaligned_1",
            "keccakf1600_unaligned_7",
            "keccakf1600_unaligned_31",
            "keccakf1600_unaligned_63",
        ] {
            if let Some(obj) = results.get_mut(key).and_then(Value::as_object_mut) {
                let ns = obj["ns_per_op_median"].as_f64().unwrap_or(0.0);
                // Whole-loop relative gas equivalent vs the 60-gas KECCAK256(0, 135) control loop
                // (includes each workload's operand pushes / stack cleanup inside the 64x unrolled body).
                let loop_g_equiv = (60.0 * ns / keccak256_ns_median).ceil() as u64;
                obj.insert("loop_g_equiv_vs_keccak256_135b".into(), json!(loop_g_equiv));
            }
        }
    }

    Value::Object(results)
}

fn parse_addr(s: &str) -> Address {
    let bytes = hex::decode(s.trim_start_matches("0x")).expect("hex addr");
    Address::from_slice(&bytes)
}

fn parse_bytes(s: &str) -> Vec<u8> {
    hex::decode(s.trim_start_matches("0x")).expect("hex bytes")
}

fn calldata_gas_4_16(data: &[u8]) -> u64 {
    data.iter().map(|&b| if b == 0 { 4 } else { 16 }).sum()
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(native_crypto().sha256(data))
}

fn bench_pq_fixtures(path: &str) -> (String, Value) {
    let raw = std::fs::read_to_string(path).expect("read fixtures json");
    let manifest_sha256 = sha256_hex(raw.as_bytes());
    let manifest: Value = serde_json::from_str(&raw).expect("parse fixtures json");
    let cases = manifest["cases"].as_array().expect("cases array");

    let mut out_cases = Vec::new();
    const SAMPLES: usize = 31;

    for case in cases {
        let name = case["name"].as_str().expect("name");
        let target = parse_addr(case["target"].as_str().expect("target"));
        let calldata = parse_bytes(case["calldata"].as_str().expect("calldata"));
        let bad_calldata = parse_bytes(
            case["bad_calldata"]
                .as_str()
                .unwrap_or_else(|| panic!("bad_calldata is mandatory for {name}")),
        );
        let expected_ret = parse_bytes(case["expected_return"].as_str().expect("expected_return"));
        let expected_bad_ret = vec![0u8; 32];
        assert_ne!(
            expected_bad_ret, expected_ret,
            "expected_return for {name} must not equal ABI false"
        );

        let mut accounts = Vec::new();
        let mut account_code_hashes = serde_json::Map::new();
        let mut target_runtime_bytes = 0usize;
        for acc in case["accounts"].as_array().expect("accounts") {
            let addr_str = acc["address"].as_str().expect("addr");
            let addr = parse_addr(addr_str);
            let code_bytes = parse_bytes(acc["runtime"].as_str().expect("runtime"));
            if addr == target {
                target_runtime_bytes = code_bytes.len();
            }
            account_code_hashes.insert(addr_str.to_string(), json!(sha256_hex(&code_bytes)));
            accounts.push((addr, make_code(code_bytes)));
        }
        let db_arc = Arc::new(BenchDb { accounts });

        let make_tx = |data: Vec<u8>| {
            Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                max_fee_per_gas: 1,
                gas_limit: 16_000_000,
                to: TxKind::Call(target),
                data: Bytes::from(data),
                ..Default::default()
            })
        };
        let env = Environment {
            origin: SENDER,
            gas_limit: 16_000_000,
            block_gas_limit: 30_000_000,
            config: EVMConfig::new(Fork::Hegota, EVMConfig::canonical_values(Fork::Hegota)),
            chain_id: U256::from(1),
            ..Default::default()
        };

        // 1. Correctness gate: valid KAT must succeed with exact expected return.
        let tx = make_tx(calldata.clone());
        let mut db = GeneralizedDatabase::new(db_arc.clone());
        let mut vm = VM::new(
            env.clone(),
            &mut db,
            &tx,
            LevmCallTracer::disabled(),
            VMType::L1,
            native_crypto(),
            None,
        )
        .expect("vm");
        let rep = vm.execute().expect("exec valid");
        assert!(
            rep.is_success(),
            "CORRECTNESS GATE FAILED for {name}: {:?}",
            rep.result
        );
        assert_eq!(
            rep.output.as_ref(),
            expected_ret.as_slice(),
            "CORRECTNESS GATE RETURN MISMATCH for {name}: got {}",
            hex::encode(&rep.output)
        );

        // 2. Mandatory negative gate: tampered signature/message MUST either return exact
        //    expected_bad_return (default 32-byte `false`) or explicitly REVERT, never accept
        //    or halt unexpectedly (e.g. OOG / InvalidOpcode).
        {
            let bad_tx = make_tx(bad_calldata);
            let mut db_bad = GeneralizedDatabase::new(db_arc.clone());
            let mut vm_bad = VM::new(
                env.clone(),
                &mut db_bad,
                &bad_tx,
                LevmCallTracer::disabled(),
                VMType::L1,
                native_crypto(),
                None,
            )
            .expect("vm bad");
            let rep_bad = vm_bad.execute().expect("exec bad");
            let clean_false =
                rep_bad.is_success() && rep_bad.output.as_ref() == expected_bad_ret.as_slice();
            let clean_revert = matches!(
                rep_bad.result,
                ethrex_levm::errors::TxResult::Revert(ethrex_levm::errors::VMError::RevertOpcode)
            );
            assert!(
                clean_false || clean_revert,
                "NEGATIVE GATE FAILED for {name}: expected false or RevertOpcode, got {:?} output={}",
                rep_bad.result,
                hex::encode(&rep_bad.output)
            );
        }

        // 3. Separate traced execution to capture exact opcode histogram & pre-floor frame gas,
        //    plus a non-floor-clamped untraced execution (`gas_limit` with identical calldata
        //    and explicit post-tx remaining-gas comparison) to guarantee TCO vs traced parity
        //    even when the transaction is calldata-floor-bound.
        let mut db_tr = GeneralizedDatabase::new(db_arc.clone());
        let mut vm_tr = VM::new(
            env.clone(),
            &mut db_tr,
            &tx,
            LevmCallTracer::disabled(),
            VMType::L1,
            native_crypto(),
            None,
        )
        .expect("vm traced");
        vm_tr.opcode_tracer.active = true;
        vm_tr.opcode_tracer.cfg.disable_storage = true;
        vm_tr.opcode_tracer.cfg.disable_stack = true;
        let rep_tr = vm_tr.execute().expect("exec traced");
        assert!(rep_tr.is_success());
        assert_eq!(
            rep_tr.output, rep.output,
            "traced vs untraced output mismatch for {name}"
        );
        assert_eq!(
            rep_tr.gas_used, rep.gas_used,
            "traced vs untraced gas_used mismatch for {name}"
        );
        assert_eq!(
            vm_tr.current_call_frame.gas_remaining, vm.current_call_frame.gas_remaining,
            "traced vs untraced pre-floor frame gas mismatch for {name}"
        );

        let mut keccakf1600_ops = 0u64;
        let mut keccak256_ops = 0u64;
        let mut staticcall_ops = 0u64;
        let mut extcodehash_ops = 0u64;
        let mut frame_exec_gas = 0u64;
        if let (Some(first), Some(last)) = (
            vm_tr.opcode_tracer.logs.first(),
            vm_tr.opcode_tracer.logs.last(),
        ) {
            frame_exec_gas = first
                .gas
                .saturating_sub(last.gas.saturating_sub(last.gas_cost));
        }
        for log in &vm_tr.opcode_tracer.logs {
            match log.op {
                0x21 => keccakf1600_ops += 1,
                0x20 => keccak256_ops += 1,
                0xFA => staticcall_ops += 1,
                0x3F => extcodehash_ops += 1,
                _ => {}
            }
        }

        // 4. Exact intrinsic & Hegotá EIP-7976 calldata floor decomposition
        //    (12_000 sender base + 3_000 cold recipient access = 15_000;
        //     regular calldata = 4/zero + 16/nonzero;
        //     EIP-7976 unweighted floor = 16/token * 4 tokens/byte = 64 gas/byte).
        let cd_bytes = calldata.len() as u64;
        let cd_gas = calldata_gas_4_16(&calldata);
        let intrinsic_regular = 15_000 + cd_gas;
        let hegota_floor_gas = 15_000 + 64 * cd_bytes;
        assert_eq!(
            rep.gas_used,
            (intrinsic_regular + frame_exec_gas).max(hegota_floor_gas),
            "gas accounting mismatch for {name}: rep={} intrinsic={} exec={} floor={}",
            rep.gas_used,
            intrinsic_regular,
            frame_exec_gas,
            hegota_floor_gas
        );
        let floor_bound = hegota_floor_gas > intrinsic_regular + frame_exec_gas;

        // 5. Timed release runs (warmup + 31 samples, tracing disabled, native singleton).
        for _ in 0..5 {
            let mut db_w = GeneralizedDatabase::new(db_arc.clone());
            let mut vm_w = VM::new(
                env.clone(),
                &mut db_w,
                &tx,
                LevmCallTracer::disabled(),
                VMType::L1,
                native_crypto(),
                None,
            )
            .expect("vm w");
            black_box(vm_w.execute().expect("w").gas_used);
        }
        let mut wall_us = Vec::with_capacity(SAMPLES);
        for _ in 0..SAMPLES {
            let mut db_r = GeneralizedDatabase::new(db_arc.clone());
            let mut vm_r = VM::new(
                env.clone(),
                &mut db_r,
                &tx,
                LevmCallTracer::disabled(),
                VMType::L1,
                native_crypto(),
                None,
            )
            .expect("vm r");
            let t0 = Instant::now();
            let r = vm_r.execute().expect("r");
            let us = t0.elapsed().as_nanos() as f64 / 1_000.0;
            black_box(r.gas_used);
            wall_us.push(us);
        }
        wall_us.sort_by(|a, b| a.total_cmp(b));
        let med_us = percentile(&wall_us, 0.5);
        let p95_us = percentile(&wall_us, 0.95);
        let exec_mgas_s = (frame_exec_gas as f64) / med_us;

        // 6. Gas sensitivity sweep over KECCAKF1600 static price p in [30..480].
        let mut sweep = serde_json::Map::new();
        for p in [30u64, 45, 60, 75, 90, 120, 180, 240, 360, 480] {
            let adj_exec = (frame_exec_gas as i64) + (keccakf1600_ops as i64) * ((p as i64) - 60);
            let adj_tx = (intrinsic_regular as i64 + adj_exec).max(hegota_floor_gas as i64);
            sweep.insert(
                p.to_string(),
                json!({ "exec_gas": adj_exec, "tx_gas_used": adj_tx }),
            );
        }

        out_cases.push(json!({
            "name": name,
            "runtime_bytes": target_runtime_bytes,
            "calldata_bytes": cd_bytes,
            "calldata_sha256": sha256_hex(&calldata),
            "account_code_sha256": account_code_hashes,
            "calldata_gas_4_16": cd_gas,
            "intrinsic_regular": intrinsic_regular,
            "execution_gas": frame_exec_gas,
            "hegota_floor_gas": hegota_floor_gas,
            "tx_gas_used": rep.gas_used,
            "floor_bound": floor_bound,
            "keccakf1600_ops": keccakf1600_ops,
            "keccak256_ops": keccak256_ops,
            "staticcall_ops": staticcall_ops,
            "extcodehash_ops": extcodehash_ops,
            "wall_us_median": med_us,
            "wall_us_p95": p95_us,
            "exec_mgas_per_s": exec_mgas_s,
            "gas_sensitivity": sweep,
        }));
    }

    (manifest_sha256, Value::Array(out_cases))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let fixtures_path = args.get(1).map(String::as_str);

    let kernels = bench_raw_kernels();
    let dos = bench_dos_workloads();
    let (manifest_sha256, pq) = match fixtures_path.map(bench_pq_fixtures) {
        Some((sha, cases)) => (Some(sha), Some(cases)),
        None => (None, None),
    };

    let report = json!({
        "tco_enabled": cfg!(feature = "nightly-tco"),
        "manifest_sha256": manifest_sha256,
        "raw_kernels": kernels,
        "dos_microbenchmarks": dos,
        "pq_verifiers": pq,
    });
    println!("{}", serde_json::to_string_pretty(&report).expect("json"));
}
