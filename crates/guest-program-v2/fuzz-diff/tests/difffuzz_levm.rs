//! The differential fuzzer in `cargo test`, with ethrex's LEVM (the node's, through its block
//! execution entry points: `oracle::levm`) beside the guest's EVM and revm, geth's `evm t8n` too
//! when `FUZZ_DIFF_GETH_EVM` names it, and the execution spec's t8n adjudicating as in the
//! binary's runs: an exclusion no other executor vouches for stands only if the spec confirms
//! it. The spec is required (`FUZZ_DIFF_SPEC_PYTHON`, README: Setup). Any case left open fails
//! the test, with the id to replay and minimize with the binary (`fuzz-diff --target all --fork
//! all --seed S --iterations <id + 1>`), what each failed executor said, and for the first few
//! where LEVM's gas differs, the first instruction its trace and the spec's charge differently.
//!
//! `difffuzz_levm_quick` runs a fixed seed and case count; the PR checks run it
//! (`.github/workflows/pr-main_l1.yaml`, `difffuzz-levm`). `difffuzz_levm_long` is ignored and
//! runs until a deadline, configured through `DIFFFUZZ_SECS` (default 600), `DIFFFUZZ_SEED`
//! (default 1) and `DIFFFUZZ_THREADS` (default: the available parallelism):
//!
//! ```text
//! DIFFFUZZ_SECS=3600 DIFFFUZZ_SEED=7 cargo test --release -p fuzz-diff --test difffuzz_levm \
//!     difffuzz_levm_long -- --ignored --nocapture
//! ```
//!
//! Every case is bounded in time (`PER_CASE`), the spec's t8n included (`SPEC_TIMEOUT`): a case
//! that outruns it fails the run, which stops there.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fuzz_diff::GETH_VERSION;
use fuzz_diff::diagnose::first_gas_divergence;
use fuzz_diff::generate::generate_for;
use fuzz_diff::oracle::geth::Geth;
use fuzz_diff::oracle::levm::{self, Levm, SYSTEM_ITEMS_OVER_CAP, UNREACHABLE_HEADER};
use fuzz_diff::oracle::ours::Ours;
use fuzz_diff::oracle::revm::Revm;
use fuzz_diff::oracle::spec::Spec;
use fuzz_diff::sweep::{Plan, Shared, Summary, case_of, sweep};

/// The quick run's seed and case count: every target under both forks, a few minutes on a CI
/// runner.
const QUICK_SEED: u64 = 1;
const QUICK_CASES: u64 = 30_000;

/// The share of cases LEVM must run itself: it may decline only the header shapes no chain has
/// (`UNREACHABLE_HEADER`, `SYSTEM_ITEMS_OVER_CAP`). Below this the fuzzer tests LEVM less than
/// it means to, and the test says so.
const LEVM_MIN_SHARE: f64 = 0.95;

/// The spec's t8n on one case, and one case in all: the in-process executors take
/// milliseconds, the spec seconds, and its traced runs grow with the gas a case spends.
const SPEC_TIMEOUT: Duration = Duration::from_secs(300);
const PER_CASE: Duration = Duration::from_secs(600);

/// How many open cases get a trace diagnosis.
const DIAGNOSED: usize = 3;

fn env_or<T: std::str::FromStr>(name: &str, default: T) -> T {
    let Some(value) = std::env::var_os(name) else {
        return default;
    };
    value
        .to_str()
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("{name}={} is not a valid value", value.to_string_lossy()))
}

fn threads() -> usize {
    env_or(
        "DIFFFUZZ_THREADS",
        std::thread::available_parallelism().map_or(4, usize::from),
    )
}

/// geth's `evm` when `FUZZ_DIFF_GETH_EVM` names one; a wrong release fails the test.
fn geth() -> Option<Geth> {
    let binary = std::env::var_os("FUZZ_DIFF_GETH_EVM")?;
    Some(
        Geth::locate(PathBuf::from(binary), GETH_VERSION)
            .unwrap_or_else(|error| panic!("FUZZ_DIFF_GETH_EVM: {error}")),
    )
}

/// The spec, which these runs require: without it an exclusion nothing else vouches for could
/// not be confirmed.
fn spec(trace: bool) -> Spec {
    let runner = std::env::var_os("FUZZ_DIFF_SPEC_PYTHON").unwrap_or_else(|| {
        panic!(
            "FUZZ_DIFF_SPEC_PYTHON must name the execution spec's Python (README: Setup): the \
             spec confirms the exclusions no other executor vouches for"
        )
    });
    Spec {
        runner: PathBuf::from(runner),
        trace,
        bal: true,
        timeout: SPEC_TIMEOUT,
    }
}

/// For an open case where LEVM's gas differs, the first instruction LEVM's trace and the spec's
/// charge differently.
fn diagnose(id: u64, seed: u64) -> Option<String> {
    let (target, index, fork) = case_of(id);
    let case = generate_for(target, fork, seed, index);
    let levm = match levm::trace(&case) {
        Ok(Some(steps)) => steps,
        Ok(None) => return Some("LEVM rejects the transaction".into()),
        Err(error) => return Some(format!("LEVM's trace: {error}")),
    };
    match spec(false).steps(&case) {
        Ok(steps) => first_gas_divergence(&levm, &steps),
        Err(error) => Some(format!("the spec's trace: {error:?}")),
    }
}

fn run(name: &str, seed: u64, limit: u64, deadline: Option<Instant>) -> Summary {
    let geth = geth();
    let mut oracles: Vec<Shared> = vec![Arc::new(Levm), Arc::new(Revm)];
    if let Some(geth) = geth {
        oracles.push(Arc::new(geth));
    }
    let names: Vec<&str> = oracles.iter().map(|oracle| oracle.name()).collect();
    let names = names.join(",");
    let plan = Plan {
        seed,
        limit,
        deadline,
        threads: threads(),
        per_case: PER_CASE,
    };
    let started = Instant::now();
    let summary = sweep(&plan, Arc::new(Ours), oracles, Some(Arc::new(spec(true))));
    eprintln!(
        "{name}: seed {seed} | {} cases in {:.1} s | executors ours,{names} | spec adjudicating \
         | open {} | blocked {}",
        summary.cases,
        started.elapsed().as_secs_f64(),
        summary.open.len(),
        summary.blocked.values().sum::<u64>(),
    );
    for ((executor, reason), count) in &summary.unsupported {
        eprintln!("  not run by {executor}: {count} cases ({reason})");
    }
    for (exclusion, count) in &summary.excluded {
        eprintln!("  excluded: {exclusion}: {count} cases");
    }
    for open in summary.open.iter().take(20) {
        eprintln!(
            "  OPEN case {} ({} {} {}): {}",
            open.id,
            open.target.name(),
            open.index,
            open.fork.name(),
            open.signature
        );
        for failure in &open.failures {
            eprintln!("    {failure}");
        }
    }
    let gas_fields = [
        "gas_used",
        "block_gas",
        "block_regular_gas",
        "block_state_gas",
    ];
    for open in summary
        .open
        .iter()
        .filter(|open| {
            open.signature.starts_with("levm")
                && gas_fields
                    .iter()
                    .any(|field| open.signature.contains(field))
        })
        .take(DIAGNOSED)
    {
        let diagnosis = diagnose(open.id, seed).unwrap_or_else(|| {
            "the traced canonical traces agree (if gas differed, check untraced fast/TCO dispatch)"
                .into()
        });
        eprintln!("  case {}: {diagnosis}", open.id);
    }
    for (feature, count) in &summary.blocked {
        eprintln!("  BLOCKED on {feature}: {count} cases; a generator bug");
    }
    if let Some(id) = summary.timed_out {
        eprintln!("  TIMED OUT: case {id} ran past {PER_CASE:?}; the run stopped there");
    }
    summary
}

fn check(name: &str, seed: u64, summary: &Summary) {
    for (executor, reason) in summary.unsupported.keys() {
        if *executor == "levm" {
            assert!(
                [UNREACHABLE_HEADER, SYSTEM_ITEMS_OVER_CAP].contains(&reason.as_str()),
                "{name}: LEVM declined cases for a reason the fuzzer does not know: {reason}"
            );
        }
    }
    let judged = summary.judged.get("levm").copied().unwrap_or(0);
    let share = judged as f64 / summary.cases.max(1) as f64;
    assert!(
        share >= LEVM_MIN_SHARE,
        "{name}: LEVM was judged on {judged} of {} cases ({:.1}%), under {:.0}%",
        summary.cases,
        share * 100.0,
        LEVM_MIN_SHARE * 100.0
    );
    assert!(
        summary.passed(),
        "{name}: {} open cases, {} blocked, timed out: {:?}; replay with `fuzz-diff --target all \
         --fork all --seed {seed} --iterations <id + 1>`",
        summary.open.len(),
        summary.blocked.values().sum::<u64>(),
        summary.timed_out
    );
}

#[test]
fn difffuzz_levm_quick() {
    let summary = run("difffuzz_levm_quick", QUICK_SEED, QUICK_CASES, None);
    if summary.timed_out.is_none() {
        assert_eq!(summary.cases, QUICK_CASES);
    }
    check("difffuzz_levm_quick", QUICK_SEED, &summary);
}

#[test]
#[ignore = "long-running differential fuzzer, see the module docs"]
fn difffuzz_levm_long() {
    let secs: u64 = env_or("DIFFFUZZ_SECS", 600);
    let seed: u64 = env_or("DIFFFUZZ_SEED", 1);
    let deadline = Instant::now() + Duration::from_secs(secs);
    let summary = run("difffuzz_levm_long", seed, u64::MAX, Some(deadline));
    check("difffuzz_levm_long", seed, &summary);
}
