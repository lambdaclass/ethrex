//! The differential fuzzer in `cargo test`, with ethrex's LEVM (the node's, through its block
//! execution entry points: `oracle::levm`) beside the guest's EVM and revm, and geth's `evm t8n`
//! too when `FUZZ_DIFF_GETH_EVM` names it. Any case left open fails the test, with the id to
//! replay and minimize with the binary (`fuzz-diff --target all --fork all --seed S
//! --iterations <id + 1>`).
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

use std::path::PathBuf;
use std::time::{Duration, Instant};

use fuzz_diff::GETH_VERSION;
use fuzz_diff::oracle::Oracle;
use fuzz_diff::oracle::geth::Geth;
use fuzz_diff::oracle::levm::{Levm, SYSTEM_ITEMS_OVER_CAP, UNREACHABLE_HEADER};
use fuzz_diff::oracle::ours::Ours;
use fuzz_diff::oracle::revm::Revm;
use fuzz_diff::sweep::{Summary, sweep};

/// The quick run's seed and case count: every target under both forks, a few minutes of CPU at
/// most on a CI runner.
const QUICK_SEED: u64 = 1;
const QUICK_CASES: u64 = 50_000;

/// The share of cases LEVM must run itself: it may decline only the header shapes no chain has
/// (`UNREACHABLE_HEADER`, `SYSTEM_ITEMS_OVER_CAP`). Below this the fuzzer tests LEVM less than
/// it means to, and the test says so.
const LEVM_MIN_SHARE: f64 = 0.95;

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

fn run(name: &str, seed: u64, limit: u64, deadline: Option<Instant>) -> Summary {
    let geth = geth();
    let mut oracles: Vec<&dyn Oracle> = vec![&Levm, &Revm];
    if let Some(geth) = &geth {
        oracles.push(geth);
    }
    let started = Instant::now();
    let summary = sweep(seed, limit, deadline, threads(), &Ours, &oracles);
    let names: Vec<&str> = oracles.iter().map(|oracle| oracle.name()).collect();
    eprintln!(
        "{name}: seed {seed} | {} cases in {:.1} s | executors ours,{} | open {} | blocked {}",
        summary.cases,
        started.elapsed().as_secs_f64(),
        names.join(","),
        summary.open.len(),
        summary.blocked.values().sum::<u64>(),
    );
    for ((executor, reason), count) in &summary.unsupported {
        eprintln!("  not run by {executor}: {count} cases ({reason})");
    }
    for (exclusion, count) in &summary.unconfirmed {
        eprintln!("  excluded, no executor to vouch: {exclusion}: {count} cases");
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
    }
    for (feature, count) in &summary.blocked {
        eprintln!("  BLOCKED on {feature}: {count} cases; a generator bug");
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
        "{name}: {} open cases, {} blocked; replay with `fuzz-diff --target all --fork all \
         --seed {seed} --iterations <id + 1>`",
        summary.open.len(),
        summary.blocked.values().sum::<u64>()
    );
}

#[test]
fn difffuzz_levm_quick() {
    let summary = run("difffuzz_levm_quick", QUICK_SEED, QUICK_CASES, None);
    assert_eq!(summary.cases, QUICK_CASES);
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
