//! Single-fixture state-test execution for differential fuzzing (goevmlab).
//!
//! [`execute_case`] runs one `(fork, post-index)` case of a state test through
//! LEVM's transaction entry points (`VM::new` + `execute`, as block execution
//! calls them for each transaction), and returns the per-opcode trace, the
//! execution outcome and the post-state root. It is a state test, not a block:
//! BLOCKHASH answers the state-test convention instead of real ancestors, and
//! there are no system calls, withdrawals or block-level gas and blob
//! accounting. The fork's blob schedule comes from its chain config, as block
//! execution derives it. Two front ends use it:
//!
//! - the `ef_tests-statev2 statetest` subcommand ([`run`] below), which takes
//!   one fixture with `--json`/`--json-outcome` and prints EIP-3155 steps plus a
//!   `stateRoot` line to **stderr**;
//! - `ethrex-evm statetest` (`tooling/ethrex-evm`), the geth `evm statetest`
//!   compatible command that goevmlab drives.
//!
//! Exit status of the subcommand here:
//! - `0`: all cases produced the expected post-state root
//! - `1`: at least one case had a post-state root mismatch (tolerated by goevmlab)
//! - other: actual crash (panic, parse error, etc.)

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Args;
use ethrex_common::{
    H256, U256,
    tracing::{Eip3155Step, OpcodeStep},
    types::{Fork, Transaction},
};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    errors::{ExecutionReport, VMError},
    opcode_tracer::{LevmOpcodeTracer, OpcodeTracerConfig},
    tracing::LevmCallTracer,
    vm::{VM, VMType},
};
use ethrex_storage::Store;
use ethrex_vm::backends;

use crate::modules::{
    error::RunnerError,
    parser::parse_file,
    result_check::post_state_root,
    runner::{
        DecodedFrameTx, frame_tx_from_txbytes, get_tx_from_test_case, get_vm_env_for_test,
        tx_from_fields,
    },
    types::{Test, TestCase},
    utils::load_initial_state,
};

/// What running one `(fork, post-index)` case produced.
#[derive(Debug)]
pub struct CaseExecution {
    /// Per-opcode steps, in execution order. Empty when tracing was off or the
    /// transaction was rejected before running.
    pub steps: Vec<OpcodeStep>,
    /// `Ok` when the transaction was included (whether it succeeded, reverted
    /// or halted); `Err` with the reason when it was rejected as invalid. A
    /// rejected transaction leaves the pre-state untouched, as in geth.
    pub outcome: Result<ExecutionReport, String>,
    /// State root after the transaction.
    pub state_root: H256,
}

/// Runs one state-test case through LEVM, optionally recording an opcode trace
/// with `tracer`.
///
/// The transaction is built from the fixture's `transaction` fields (signed with
/// `secretKey` when there is one); `txbytes`, when present, only supply the
/// sender check, as in geth. An EIP-8141 frame transaction, which geth has none of, is the
/// exception: only its `txbytes` hold its frames, so it runs from them. Like geth's
/// state-test runner, a transaction that fails validation (a bad signature, a
/// wrong chain id, too little balance, an intrinsic gas above the limit, ...)
/// is not an error: it is reported in [`CaseExecution::outcome`] and the state
/// root is the pre-state root. Only harness failures and LEVM internal errors
/// are returned as `Err`.
pub async fn execute_case(
    test: &Test,
    test_case: &TestCase,
    tracer: Option<OpcodeTracerConfig>,
) -> Result<CaseExecution, RunnerError> {
    let (mut db, initial_block_hash, storage, _genesis) =
        load_initial_state(test, &test_case.fork, true).await?;

    let rejected = |reason: String, storage: Store| CaseExecution {
        steps: Vec::new(),
        outcome: Err(reason),
        state_root: post_state_root(&[], initial_block_hash, storage),
    };

    // geth recovers the sender from `txbytes` when present and rejects the
    // transaction if that fails; the VM itself takes the sender pre-resolved.
    let frame_tx = frame_tx_from_txbytes(test_case);
    if let Err(reason) = check_tx_bytes(test_case, frame_tx.as_ref()) {
        return Ok(rejected(reason, storage));
    }
    // geth builds the message from the `transaction` fields even when `txbytes` are
    // present (they only supply the sender check above), so without a `secretKey` the
    // fields, not the decoded bytes, give the value, data, gas and recipient.
    let tx = if frame_tx.is_some() || test_case.secret_key.is_some() {
        get_tx_from_test_case(test_case, frame_tx).await
    } else {
        tx_from_fields(test_case)
    };
    let tx = match tx {
        Ok(tx) => tx,
        Err(err) => return Ok(rejected(format!("{err:?}"), storage)),
    };
    let env = get_vm_env_for_test(test.env, test_case, &tx)?;

    let mut vm = match VM::new(
        env,
        &mut db,
        &tx,
        LevmCallTracer::disabled(),
        VMType::L1,
        &NativeCrypto,
        None,
    ) {
        Ok(vm) => vm,
        Err(VMError::TxValidation(err)) => return Ok(rejected(err.to_string(), storage)),
        Err(err) => return Err(RunnerError::VMError(err)),
    };
    if let Some(cfg) = tracer {
        vm.opcode_tracer = LevmOpcodeTracer::new(cfg);
    }

    let report = match vm.execute() {
        Ok(report) => report,
        Err(VMError::TxValidation(err)) => return Ok(rejected(err.to_string(), storage)),
        Err(err) => return Err(RunnerError::VMError(err)),
    };
    let steps = std::mem::take(&mut vm.opcode_tracer.logs);

    let account_updates = backends::levm::LEVM::get_state_transitions(&mut vm.db.clone())
        .map_err(|e| RunnerError::FailedToGetAccountsUpdates(e.to_string()))?;
    let state_root = post_state_root(&account_updates, initial_block_hash, storage);

    Ok(CaseExecution {
        steps,
        outcome: Ok(report),
        state_root,
    })
}

/// Rejects a case whose signed `txbytes` do not decode, whose signature does
/// not recover a sender, or whose chain id is not 1, as geth's state-test
/// runner does before executing. A frame transaction, `frame_tx` as
/// [`frame_tx_from_txbytes`] decoded it, names its sender and has no signature to recover it
/// from: the claims of its proof frames are checked by executing it.
fn check_tx_bytes(test_case: &TestCase, frame_tx: Option<&DecodedFrameTx>) -> Result<(), String> {
    if test_case.tx_bytes.is_empty() {
        return Ok(());
    }
    if let Some(frame_tx) = frame_tx {
        let frame_tx = frame_tx
            .as_ref()
            .map_err(|e| format!("invalid txbytes: {e:?}"))?;
        if test_case.fork < Fork::Hegota {
            return Err("transaction type not supported: frame transaction before Hegota".into());
        }
        return check_chain_id(frame_tx.chain_id);
    }
    let tx = Transaction::decode_canonical(&test_case.tx_bytes)
        .map_err(|e| format!("invalid txbytes: {e:?}"))?;
    // geth's signer for the fork accepts only the envelopes the fork has.
    let fork = test_case.fork;
    match &tx {
        Transaction::EIP4844Transaction(_) if fork < Fork::Cancun => {
            return Err("transaction type not supported: blob transaction before Cancun".into());
        }
        Transaction::EIP7702Transaction(_) if fork < Fork::Prague => {
            return Err(
                "transaction type not supported: set-code transaction before Prague".into(),
            );
        }
        Transaction::PrivilegedL2Transaction(_) | Transaction::FeeTokenTransaction(_) => {
            return Err("transaction type not supported: not an L1 transaction".into());
        }
        _ => {}
    }
    tx.sender(&NativeCrypto)
        .map_err(|e| format!("invalid transaction signature: {e:?}"))?;
    tx.chain_id().map_or(Ok(()), check_chain_id)
}

/// State tests run on chain 1.
fn check_chain_id(chain_id: U256) -> Result<(), String> {
    if chain_id != U256::one() {
        return Err(format!("invalid chain id: have {chain_id}, want 1"));
    }
    Ok(())
}

/// The fork's name as state-test fixtures spell it (`Merge` for Paris).
pub fn fork_name(fork: Fork) -> String {
    match fork {
        Fork::Paris => "Merge".to_string(),
        other => format!("{other:?}"),
    }
}

#[derive(Args, Debug)]
#[group(required = true, multiple = false)]
pub struct StatetestOptions {
    /// Emit full EIP-3155 JSONL trace + stateRoot line for the given fixture.
    #[arg(long, value_name = "PATH", group = "mode")]
    pub json: Option<PathBuf>,
    /// Emit only the stateRoot line for the given fixture (no per-opcode trace).
    #[arg(long, value_name = "PATH", group = "mode")]
    pub json_outcome: Option<PathBuf>,
}

impl StatetestOptions {
    /// Returns `(path, emit_trace)`. The clap `ArgGroup` guarantees exactly one is set.
    fn fixture_path(&self) -> (&PathBuf, bool) {
        match (&self.json, &self.json_outcome) {
            (Some(p), None) => (p, true),
            (None, Some(p)) => (p, false),
            _ => unreachable!("clap ArgGroup enforces exactly one of --json / --json-outcome"),
        }
    }
}

pub async fn run(opts: StatetestOptions) -> Result<ExitCode, RunnerError> {
    let (path, emit_trace) = opts.fixture_path();
    let tests = parse_file(path, false)?;

    // `Tests::from` filters out forks not in `DEFAULT_FORKS` (types.rs). A fixture
    // whose `post` map contains only unsupported forks would therefore parse fine
    // but produce zero `test_cases`, and we'd silently exit 0 with no `stateRoot`
    // emitted — a false-green that goevmlab can't detect. Surface it as an error.
    if tests.iter().all(|t| t.test_cases.is_empty()) {
        return Err(RunnerError::Custom(format!(
            "no runnable test cases in {}: none of the post-state forks are in the runnable allow-list",
            path.display(),
        )));
    }

    let mut any_mismatch = false;
    for test in &tests {
        for test_case in &test.test_cases {
            any_mismatch |= run_case(test, test_case, emit_trace).await?;
        }
    }

    Ok(if any_mismatch {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

/// Runs a single `(fork, post-index)` test case. Emits per-opcode JSONL when
/// `emit_trace` is true, then emits the final `stateRoot` line. Returns `true`
/// when the computed root differs from the fixture's expected root.
async fn run_case(
    test: &Test,
    test_case: &TestCase,
    emit_trace: bool,
) -> Result<bool, RunnerError> {
    let tracer = emit_trace.then(|| OpcodeTracerConfig {
        disable_storage: true,
        ..Default::default()
    });
    let execution = execute_case(test, test_case, tracer).await?;

    // Wrap each step in `Eip3155Step` so the serializer emits the strict
    // EIP-3155 wire shape (numeric `op` + separate `opName`, hex `gas`/`gasCost`,
    // `stack: []` when disabled) — what goevmlab's opLog unmarshaler expects,
    // not the geth-RPC structLogger shape.
    for step in &execution.steps {
        let line = serde_json::to_string(&Eip3155Step(step))
            .map_err(|e| RunnerError::Custom(format!("failed to serialize trace step: {e}")))?;
        eprintln!("{line}");
    }

    eprintln!("{}", stateroot_line(&execution.state_root));

    Ok(execution.state_root != test_case.post.hash)
}

/// Formats a state root as the literal line goevmlab's adapter scans for in
/// each client's stderr stream: the substring `"stateRoot":"0x<64 lowercase hex>"`.
///
/// Extracted so the regression test below can pin the exact wire format without
/// reaching into `eprintln!`. Surrounding JSON shape is flexible per the goevmlab
/// spec — only the literal substring matters — but emitting it as a valid one-key
/// JSON object keeps the line parseable too.
fn stateroot_line(root: &H256) -> String {
    format!("{{\"stateRoot\":\"0x{root:x}\"}}")
}

#[cfg(test)]
mod frame_tests {
    use super::*;
    use crate::modules::test_fixtures::{frame_fixture, frame_tx, run_alone, txbytes};
    use ethrex_common::types::FrameTransaction;
    use ethrex_levm::errors::TxResult;

    async fn execute(test: &Test) -> CaseExecution {
        let tracer = Some(OpcodeTracerConfig::default());
        execute_case(test, &test.test_cases[0], tracer)
            .await
            .expect("the harness runs")
    }

    /// A frame transaction is executed from its `txbytes` where the fork has them, under
    /// either name of Hegota, with a `secretKey` beside them as without one.
    #[tokio::test]
    async fn a_frame_transaction_is_executed_from_hegota_on() {
        for fork in ["Hegota", "Bogota"] {
            for secret_key in [None, Some(H256::repeat_byte(0x46))] {
                let mut test = frame_fixture(fork);
                test.test_cases[0].secret_key = secret_key;
                let (expected, root) = run_alone(&frame_fixture(fork)).await;

                let execution = execute(&test).await;
                let report = execution.outcome.expect("it is included");
                assert!(matches!(report.result, TxResult::Success), "{report:?}");
                assert_eq!(report.gas_spent, expected.gas_spent);
                assert_eq!(report.frame_results, expected.frame_results);
                assert_eq!(execution.state_root, root, "{fork}, {secret_key:?}");
                assert!(!execution.steps.is_empty());

                test.test_cases[0].post.hash = root;
                assert!(!run_case(&test, &test.test_cases[0], false).await.unwrap());
            }
        }
    }

    /// A frame transaction is rejected, leaving the pre-state, before the fork that has them,
    /// for another chain, when it does not decode, whether a `secretKey` could sign the
    /// fixture's fields instead or not, and when it is invalid to execute.
    #[tokio::test]
    async fn an_invalid_frame_transaction_is_rejected_with_the_state_untouched() {
        let encoded = |shape: fn(&mut FrameTransaction)| {
            let mut tx = frame_tx();
            shape(&mut tx);
            txbytes(tx)
        };
        let cases = [
            ("Amsterdam", encoded(|_| {}), "before Hegota"),
            (
                "Hegota",
                encoded(|tx| tx.chain_id = U256::from(2)),
                "invalid chain id",
            ),
            ("Hegota", vec![0x06, 0xc0].into(), "invalid txbytes"),
            ("Hegota", encoded(|tx| tx.nonce = 1), "Nonce mismatch"),
        ];
        for (fork, bytes, reason) in cases {
            for secret_key in [None, Some(H256::repeat_byte(0x46))] {
                let mut test = frame_fixture(fork);
                let (_, pre_state, storage, _) =
                    load_initial_state(&test, &test.test_cases[0].fork, true)
                        .await
                        .unwrap();
                let pre_root = post_state_root(&[], pre_state, storage);
                test.test_cases[0].tx_bytes = bytes.clone();
                test.test_cases[0].secret_key = secret_key;

                let execution = execute(&test).await;
                let error = execution.outcome.expect_err("it is rejected");
                assert!(error.contains(reason), "{fork}, {secret_key:?}: {error}");
                assert_eq!(execution.state_root, pre_root, "{reason}");
                assert!(execution.steps.is_empty(), "{reason}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    //! Regression tests for the wire-format contract that goevmlab consumes.
    //!
    //! Two invariants matter end-to-end:
    //!   1. Each opcode trace line is JSON parseable by goevmlab's `opLog`
    //!      unmarshaler (`evms/gen_oplog.go`). That means `op` is a number
    //!      (cast to `vm.OpCode`), `gas`/`gasCost` are decimal-or-hex numbers,
    //!      `stack` is a non-null array. We rely on `Eip3155Step`'s serializer
    //!      to emit this shape — see `crates/common/tracing.rs`.
    //!   2. The final stateRoot line contains the exact literal substring
    //!      `"stateRoot":"0x<64 hex chars>"` so goevmlab can scan for it by
    //!      raw byte search (see [revm.go](https://github.com/holiman/goevmlab/blob/master/evms/revm.go)).

    use super::stateroot_line;
    use ethrex_common::{H256, U256, tracing::Eip3155Step, tracing::OpcodeStep};
    use serde_json::Value;

    /// Builds a minimal `OpcodeStep` for `PUSH1` (opcode 0x60) with one stack entry.
    fn sample_step() -> OpcodeStep {
        OpcodeStep {
            pc: 0,
            op: 0x60,
            gas: 21_000,
            gas_cost: 3,
            mem_size: 0,
            depth: 1,
            return_data: bytes::Bytes::new(),
            refund: 0,
            stack: Some(vec![U256::from(0x42)]),
            memory: None,
            storage: None,
            error: None,
        }
    }

    #[test]
    fn eip3155_step_matches_goevmlab_oplog_shape() {
        let line = serde_json::to_string(&Eip3155Step(&sample_step())).expect("serialize");
        let v: Value = serde_json::from_str(&line).expect("valid JSON");

        // EIP-3155 spec types, mirroring the fields goevmlab's gen_oplog.go
        // expects to unmarshal into uint64/vm.OpCode/uint256.Int/etc.
        assert!(v["pc"].is_number(), "pc must be a JSON number");
        assert!(
            v["op"].is_number(),
            "op must be a NUMERIC opcode byte (goevmlab casts to vm.OpCode); got: {}",
            v["op"]
        );
        assert_eq!(v["op"].as_u64(), Some(0x60));
        assert_eq!(v["opName"].as_str(), Some("PUSH1"));

        let gas = v["gas"].as_str().expect("gas must be a hex string");
        assert!(
            gas.starts_with("0x"),
            "gas must be `\"0x...\"` form per EIP-3155 Hex-Number; got: {gas}"
        );
        let gas_cost = v["gasCost"].as_str().expect("gasCost must be a hex string");
        assert!(gas_cost.starts_with("0x"));

        // EIP-3155 types `refund` as a plain Number, and geth prints one.
        assert_eq!(
            v["refund"].as_u64(),
            Some(0),
            "refund must be a JSON number"
        );

        // EIP-3155: `stack` MUST be `[]`, never null.
        assert!(v["stack"].is_array(), "stack must be an array, never null");
        assert_eq!(v["stack"][0].as_str(), Some("0x42"));
    }

    #[test]
    fn eip3155_step_stack_disabled_renders_as_empty_array() {
        let mut step = sample_step();
        step.stack = None;
        let line = serde_json::to_string(&Eip3155Step(&step)).expect("serialize");
        let v: Value = serde_json::from_str(&line).expect("valid JSON");
        assert_eq!(
            v["stack"],
            Value::Array(vec![]),
            "EIP-3155: stack must be `[]` when disabled, not null",
        );
    }

    #[test]
    fn stateroot_line_pins_literal_goevmlab_scan_pattern() {
        let root = H256::repeat_byte(0xab);
        let line = stateroot_line(&root);

        // The literal substring `"stateRoot":"0x<64 hex>"` is what goevmlab byte-
        // scans for; surrounding JSON shape is flexible. Pin both halves.
        let expected_hex = format!("0x{}", "ab".repeat(32));
        assert_eq!(expected_hex.len(), 66, "64 hex chars + 0x prefix");
        assert!(
            line.contains(&format!("\"stateRoot\":\"{expected_hex}\"")),
            "missing goevmlab scan pattern; line={line}"
        );

        // Sanity: H256's LowerHex zero-pads to 64 chars even for low-value roots.
        let small = H256::from_low_u64_be(1);
        let line_small = stateroot_line(&small);
        assert!(line_small.contains(&format!("\"0x{:0>64}\"", "1")));
    }
}
