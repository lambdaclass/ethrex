//! The adjudicator: the execution spec's own t8n at `tests-zkevm@v21.0.7`
//! (`execution_testing.evm_tools`), run by a Python that has it installed, in state-test mode
//! (`process_transaction` on the pre-state, no system calls). It runs only when the oracles
//! disagree among themselves. With `trace` it also reads the top frame's return data and error
//! from the EIP-3155 summary line. With `bal` it runs the case a second time as a whole block,
//! the way geth's t8n does, because state-test mode builds no block access list, and reports
//! that block's list without what its system calls touch.

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use primitives::Address;

use super::system_contracts::{SYSTEM_ADDRESSES, SYSTEM_CONTRACTS};
use super::t8n::{self, Scratch};
use super::{Error, Oracle};
use crate::case::{
    Account, CHAIN_ID, Case, CaseFork, alloc_json, env_json, hex, parse_address, parse_bytes,
    parse_u64, tx_json,
};
use crate::diagnose::Step;
use crate::json::Json;
use crate::outcome::{HaltKind, Outcome, Status};

/// The spec's traced t8n can take over 20 minutes for a case that spends its 2^24 gas, far
/// past the 120 s geth gets, and a timeout leaves a case only the spec can vouch for open.
/// It runs only to adjudicate, report a crasher or replay one, so the long wait costs a normal
/// run nothing.
pub const TIMEOUT: Duration = Duration::from_secs(7_200);

pub struct Spec {
    /// A Python interpreter whose environment has execution-specs at `tests-zkevm@v21.0.7`
    /// installed, its `execution_testing` package included.
    pub runner: PathBuf,
    pub trace: bool,
    pub bal: bool,
    /// How long one t8n run may take before the case's report is a failure (`TIMEOUT` for the
    /// binary's runs, shorter where a run must stay bounded, as in the `cargo test` runs).
    pub timeout: Duration,
}

impl Spec {
    fn command(&self, case: &Case) -> Command {
        let mut command = Command::new(&self.runner);
        command.args([
            "-c",
            "import sys; from execution_testing.evm_tools import main; sys.exit(main())",
            "t8n",
            "--input.alloc=alloc.json",
            "--input.env=env.json",
            "--input.txs=txs.json",
            "--output.basedir=out",
            "--output.result=result.json",
            "--output.alloc=alloc.json",
            &format!("--state.fork={}", case.fork.t8n_name()),
            &format!("--state.chainid={CHAIN_ID}"),
            "--state.reward=-1",
        ]);
        command
    }

    /// The case's block access list: the case as a block of its one transaction, with the
    /// system contracts its system calls need, less what those calls touch.
    fn block_access_list(&self, case: &Case) -> Result<crate::bal::Bal, Error> {
        let scratch = Scratch::new("spec-block")?;
        let mut pre = case.pre.clone();
        let mut ignore: Vec<Address> = Vec::new();
        for (address, code) in SYSTEM_CONTRACTS {
            let (Some(address), Some(code)) = (parse_address(address), parse_bytes(code)) else {
                continue;
            };
            pre.insert(
                address,
                Account {
                    nonce: 1,
                    code,
                    ..Account::default()
                },
            );
            ignore.push(address);
        }
        ignore.extend(
            SYSTEM_ADDRESSES
                .iter()
                .filter_map(|address| parse_address(address)),
        );
        let mut env = env_json(&case.env);
        env.push(("withdrawals", Json::Array(Vec::new())));
        env.push(("parentBeaconBlockRoot", Json::str(hex(&[0u8; 32]))));
        scratch.write("alloc.json", &alloc_json(&pre).pretty())?;
        scratch.write("env.json", &Json::object(env).pretty())?;
        scratch.write("txs.json", &Json::Array(vec![tx_json(&case.tx)]).pretty())?;
        t8n::run_for(self.command(case), &scratch, self.timeout)?;
        t8n::block_access_list(&scratch.read_json("out/result.json")?, &ignore)
    }
}

impl Spec {
    /// Every step of the spec's EIP-3155 trace of the case's transaction, for `diagnose`.
    pub fn steps(&self, case: &Case) -> Result<Vec<Step>, Error> {
        let scratch = Scratch::new("spec-steps")?;
        scratch.write("alloc.json", &alloc_json(&case.pre).pretty())?;
        scratch.write("env.json", &Json::object(env_json(&case.env)).pretty())?;
        scratch.write("txs.json", &Json::Array(vec![tx_json(&case.tx)]).pretty())?;
        let mut command = self.command(case);
        command.args(["--state-test", "--trace", "--trace.nostack"]);
        t8n::run_for(command, &scratch, self.timeout)?;
        let text = std::fs::read_dir(scratch.path.join("out"))
            .map_err(|error| Error::Failed(format!("trace dir: {error}")))?
            .filter_map(Result::ok)
            .find(|entry| entry.file_name().to_string_lossy().starts_with("trace-"))
            .and_then(|entry| std::fs::read_to_string(entry.path()).ok())
            .ok_or_else(|| Error::Failed("no trace".into()))?;
        let number = |step: &Json, key: &str| {
            step.get(key).and_then(|value| {
                value
                    .as_u64()
                    .or_else(|| value.as_str().and_then(parse_u64))
            })
        };
        let mut steps = Vec::new();
        for line in text.lines() {
            let step =
                Json::parse(line).map_err(|error| Error::Failed(format!("trace: {error}")))?;
            let Some(pc) = number(&step, "pc") else {
                continue;
            };
            let field = |key: &str| {
                number(&step, key).ok_or_else(|| Error::Failed(format!("trace step without {key}")))
            };
            steps.push(Step {
                pc,
                op: u8::try_from(field("op")?)
                    .map_err(|_| Error::Failed("trace op past a byte".into()))?,
                depth: field("depth")?,
                gas_cost: field("gasCost")?,
            });
        }
        Ok(steps)
    }
}

/// The spec's exception class names (`vm/exceptions.py`) as halt kinds.
fn halt_kind(error: &str) -> Option<HaltKind> {
    let kinds = [
        ("OutOfGasError", HaltKind::OutOfGas),
        ("StackUnderflowError", HaltKind::StackUnderflow),
        ("StackOverflowError", HaltKind::StackOverflow),
        ("InvalidJumpDestError", HaltKind::InvalidJumpDest),
        ("InvalidOpcode", HaltKind::InvalidOpcode),
        ("InvalidParameter", HaltKind::InvalidParameter),
        ("WriteInStaticContext", HaltKind::WriteInStaticContext),
        ("OutOfBoundsRead", HaltKind::OutOfBoundsRead),
        ("InvalidContractPrefix", HaltKind::InvalidContractPrefix),
        ("AddressCollision", HaltKind::AddressCollision),
        ("KZGProofError", HaltKind::KzgProofError),
        // The bare base class, last: every other name is a subclass's.
        ("ExceptionalHalt", HaltKind::ExceptionalHalt),
    ];
    kinds
        .into_iter()
        .find(|(name, _)| error.contains(name))
        .map(|(_, kind)| kind)
}

impl Oracle for Spec {
    fn name(&self) -> &'static str {
        "spec"
    }

    fn run(&self, case: &Case) -> Result<Outcome, Error> {
        let scratch = Scratch::new("spec")?;
        scratch.write("alloc.json", &alloc_json(&case.pre).pretty())?;
        scratch.write("env.json", &Json::object(env_json(&case.env)).pretty())?;
        scratch.write("txs.json", &Json::Array(vec![tx_json(&case.tx)]).pretty())?;
        let mut command = self.command(case);
        command.arg("--state-test");
        if self.trace {
            // Only the summary line is read. Writing the stack at every step is what makes a
            // case with a deep stack (DUPN and SWAPN need 17 items or more) take many minutes.
            command.args(["--trace", "--trace.nostack", "--trace.returndata"]);
        }
        t8n::run_for(command, &scratch, self.timeout)?;
        let mut outcome = t8n::outcome(
            case,
            &scratch.read_json("out/result.json")?,
            &scratch.read_json("out/alloc.json")?,
            &[],
        )?;
        if self.trace && outcome.status != Status::Rejected {
            let summary = std::fs::read_dir(scratch.path.join("out"))
                .map_err(|error| Error::Failed(format!("trace dir: {error}")))?
                .filter_map(Result::ok)
                .find(|entry| entry.file_name().to_string_lossy().starts_with("trace-"))
                .and_then(|entry| std::fs::read_to_string(entry.path()).ok())
                .and_then(|text| text.lines().last().map(str::to_string))
                .and_then(|line| Json::parse(&line).ok())
                .ok_or_else(|| Error::Failed("no trace summary".into()))?;
            outcome.output = summary
                .get("output")
                .and_then(Json::as_str)
                .and_then(parse_bytes);
            if let Some(error) = summary.get("error").and_then(Json::as_str) {
                outcome.status = match halt_kind(error) {
                    Some(kind) => Status::Halt(kind),
                    None if error.contains("Revert") => Status::Revert,
                    None => Status::Halt(HaltKind::Other(error.to_string())),
                };
            }
        }
        if self.bal && outcome.status != Status::Rejected && case.fork == CaseFork::Amsterdam {
            outcome.bal = Some(self.block_access_list(case)?);
        }
        Ok(outcome)
    }
}
