//! `fuzz-diff --target <storage|calls|precompiles|arithmetic|evm|all> --iterations N --seed S
//! [--fork amsterdam|bpo2|all] [--threads N] [--crashers DIR] [--minimize-budget N]` runs N
//! generated cases (shared round-robin among the targets of `all`) on the guest's EVM and the
//! three oracles, and `fuzz-diff --replay <crasher.json> [--spec]` runs one crasher's case
//! again. Both take `--geth-evm <path>` (else `$FUZZ_DIFF_GETH_EVM`, else `evm` on `PATH`),
//! geth's `evm` at `GETH_VERSION`, and `--spec-python <path>` (else `$FUZZ_DIFF_SPEC_PYTHON`,
//! else `python3` on `PATH`), the Python that runs the spec's t8n.
//!
//! The run fails when a case disagrees with an oracle and no exclusion covers it, when an
//! executor fails, or when a case reaches what the guest's EVM does not run. The first crashers
//! of each kind are minimized, replayed through the spec, and written to `--crashers` (default
//! `target/fuzz-diff/crashers` in the workspace); those kept as regression tests go to
//! `tests/crashers/`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use fuzz_diff::case::{Case, CaseFork};
use fuzz_diff::crasher::{self, Crasher};
use fuzz_diff::exclusions::EXCLUSIONS;
use fuzz_diff::generate::{Target, generate_for};
use fuzz_diff::minimize::minimize;
use fuzz_diff::oracle::geth::Geth;
use fuzz_diff::oracle::levm::Levm;
use fuzz_diff::oracle::ours::Ours;
use fuzz_diff::oracle::revm::Revm;
use fuzz_diff::oracle::spec::Spec;
use fuzz_diff::oracle::{Error, Oracle};
use fuzz_diff::outcome::Status;
use fuzz_diff::run::{Evaluation, Verdict, evaluate};
use fuzz_diff::{GETH_VERSION, repo_root};

/// Crashers of one kind that are minimized and written; the rest are counted.
const KEPT_PER_SIGNATURE: usize = 3;

/// Where geth's `evm` is when `--geth-evm` does not say.
const GETH_EVM_VAR: &str = "FUZZ_DIFF_GETH_EVM";

/// Which Python runs the spec's t8n when `--spec-python` does not say.
const SPEC_PYTHON_VAR: &str = "FUZZ_DIFF_SPEC_PYTHON";

struct Options {
    targets: Vec<Target>,
    iterations: u64,
    seed: u64,
    threads: usize,
    crashers: PathBuf,
    minimize_budget: usize,
    replay: Option<PathBuf>,
    spec: bool,
    /// The forks the cases run under, in turn.
    forks: Vec<CaseFork>,
    /// geth's `evm`.
    geth_evm: PathBuf,
    /// The Python that runs the spec's t8n.
    spec_python: PathBuf,
}

fn usage() -> ExitCode {
    eprintln!(
        "usage: fuzz-diff --target <storage|calls|precompiles|arithmetic|evm|all> --iterations N \
         --seed S [--fork amsterdam|bpo2|all] [--threads N] [--crashers DIR] \
         [--minimize-budget N] [--geth-evm PATH] [--spec-python PATH]\n       \
         fuzz-diff --replay <crasher.json> [--spec] [--geth-evm PATH] [--spec-python PATH]\n\
         geth's evm defaults to ${GETH_EVM_VAR}, else evm on PATH; the spec's Python to \
         ${SPEC_PYTHON_VAR}, else python3 on PATH"
    );
    ExitCode::from(2)
}

fn parse() -> Result<Options, String> {
    let mut options = Options {
        targets: Vec::new(),
        iterations: 0,
        seed: 0,
        threads: std::thread::available_parallelism().map_or(4, usize::from),
        crashers: repo_root().join("target/fuzz-diff/crashers"),
        minimize_budget: 1_500,
        replay: None,
        spec: false,
        forks: Vec::new(),
        geth_evm: PathBuf::new(),
        spec_python: PathBuf::new(),
    };
    let mut fork = "amsterdam".to_string();
    let (mut geth_evm, mut spec_python) = (None, None);
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--target" => {
                let name = value()?;
                options.targets = if name == "all" {
                    Target::ALL.to_vec()
                } else {
                    vec![Target::parse(&name).ok_or_else(|| format!("unknown target {name}"))?]
                };
            }
            "--iterations" => {
                options.iterations = value()?.parse().map_err(|_| "bad --iterations")?
            }
            "--seed" => options.seed = value()?.parse().map_err(|_| "bad --seed")?,
            "--fork" => fork = value()?,
            "--threads" => options.threads = value()?.parse().map_err(|_| "bad --threads")?,
            "--crashers" => options.crashers = PathBuf::from(value()?),
            "--minimize-budget" => {
                options.minimize_budget = value()?.parse().map_err(|_| "bad --minimize-budget")?
            }
            "--replay" => options.replay = Some(PathBuf::from(value()?)),
            "--spec" => options.spec = true,
            "--geth-evm" => geth_evm = Some(PathBuf::from(value()?)),
            "--spec-python" => spec_python = Some(PathBuf::from(value()?)),
            other => return Err(format!("unknown flag {other}")),
        }
    }
    options.forks = match fork.as_str() {
        "all" => vec![CaseFork::Amsterdam, CaseFork::Bpo2],
        name => vec![CaseFork::parse(name).ok_or_else(|| format!("unknown fork {name}"))?],
    };
    if options.replay.is_none() && (options.targets.is_empty() || options.iterations == 0) {
        return Err("--target and --iterations are required".into());
    }
    options.geth_evm = tool(geth_evm, GETH_EVM_VAR, "evm");
    options.spec_python = tool(spec_python, SPEC_PYTHON_VAR, "python3");
    Ok(options)
}

/// A tool's path: its flag's, else its environment variable's, else `fallback` on `PATH`.
fn tool(flag: Option<PathBuf>, variable: &str, fallback: &str) -> PathBuf {
    flag.or_else(|| std::env::var_os(variable).map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(fallback))
}

fn spec(options: &Options, trace: bool) -> Spec {
    Spec {
        runner: options.spec_python.clone(),
        trace,
        bal: true,
        timeout: fuzz_diff::oracle::spec::TIMEOUT,
    }
}

fn print_evaluation(evaluation: &Evaluation) {
    match &evaluation.ours {
        Ok(outcome) => println!(
            "  ours: {} gas {} output {}",
            outcome.status,
            outcome.gas_used,
            outcome
                .output
                .as_deref()
                .map(fuzz_diff::case::hex)
                .unwrap_or_default()
        ),
        Err(error) => println!("  ours: {error:?}"),
    }
    for (name, verdict) in &evaluation.verdicts {
        match verdict {
            Verdict::Disagrees(differences) => {
                for difference in differences {
                    println!(
                        "  {name}: {} ours {} theirs {}",
                        difference.field, difference.left, difference.right
                    );
                }
            }
            other => println!("  {name}: {other:?}"),
        }
    }
}

fn replay(options: &Options, oracles: &[&dyn Oracle]) -> ExitCode {
    let Some(path) = &options.replay else {
        return usage();
    };
    let case = match crasher::load(path) {
        Ok(case) => case,
        Err(error) => {
            eprintln!("fuzz-diff: {error}");
            return ExitCode::from(2);
        }
    };
    let adjudicator = spec(options, true);
    let evaluation = evaluate(&case, &Ours, oracles, Some(&adjudicator));
    println!(
        "replay {}: {}",
        path.display(),
        if evaluation.is_open() {
            "OPEN"
        } else {
            "agrees"
        }
    );
    print_evaluation(&evaluation);
    if options.spec {
        let result = spec(options, true).run(&case);
        println!("  spec: {}", crasher::spec_verdict(&evaluation, &result));
    }
    if evaluation.is_open() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[derive(Default)]
struct Tally {
    cases: u64,
    success: u64,
    revert: u64,
    halt: u64,
    rejected: u64,
    agree: u64,
    open: u64,
    blocked: u64,
    /// Per transaction type: executed, rejected.
    types: [[u64; 2]; 5],
    excluded: BTreeMap<String, u64>,
    unsupported: BTreeMap<(&'static str, String), u64>,
    failed: BTreeMap<&'static str, u64>,
}

struct Open {
    id: u64,
    target: Target,
    index: u64,
    case: Case,
    evaluation: Evaluation,
}

fn main() -> ExitCode {
    let options = match parse() {
        Ok(options) => options,
        Err(error) => {
            eprintln!("fuzz-diff: {error}");
            return usage();
        }
    };
    let geth = match Geth::locate(options.geth_evm.clone(), GETH_VERSION) {
        Ok(geth) => geth,
        Err(error) => {
            eprintln!(
                "fuzz-diff: geth oracle: {error}; give geth's evm {GETH_VERSION} with --geth-evm \
                 or {GETH_EVM_VAR}"
            );
            return ExitCode::from(2);
        }
    };
    let oracles: [&dyn Oracle; 3] = [&Levm, &Revm, &geth];
    if options.replay.is_some() {
        return replay(&options, &oracles);
    }

    let targets = options.targets.clone();
    let names: Vec<&str> = targets.iter().map(|target| target.name()).collect();
    let forks: Vec<&str> = options.forks.iter().map(|fork| fork.name()).collect();
    println!(
        "fuzz-diff: targets {} | {} iterations | seed {} | fork {} | {} threads | geth {} | \
         spec python {}",
        names.join(","),
        options.iterations,
        options.seed,
        forks.join(","),
        options.threads,
        geth.binary.display(),
        options.spec_python.display()
    );
    // The spec confirms an exclusion when no oracle that reports the excluded field agrees.
    let adjudicator = spec(&options, true);
    let started = Instant::now();
    let next = AtomicU64::new(0);
    let tallies: Mutex<BTreeMap<Target, Tally>> = Mutex::new(BTreeMap::new());
    let opens: Mutex<Vec<Open>> = Mutex::new(Vec::new());
    let blocked: Mutex<BTreeMap<String, (u64, u64)>> = Mutex::new(BTreeMap::new());
    std::thread::scope(|scope| {
        for _ in 0..options.threads.max(1) {
            scope.spawn(|| {
                loop {
                    let id = next.fetch_add(1, Ordering::Relaxed);
                    if id >= options.iterations {
                        break;
                    }
                    let target = targets[(id % targets.len() as u64) as usize];
                    let index = id / targets.len() as u64;
                    // Each target takes the forks in turn, so every target runs under each.
                    let fork = options.forks[(index % options.forks.len() as u64) as usize];
                    let case = generate_for(target, fork, options.seed, index);
                    let evaluation = evaluate(&case, &Ours, &oracles, Some(&adjudicator));
                    let mut tallies = tallies.lock().unwrap_or_else(|poison| poison.into_inner());
                    let tally = tallies.entry(target).or_default();
                    tally.cases += 1;
                    if let (Ok(outcome), Some(counts)) = (
                        &evaluation.ours,
                        tally.types.get_mut(usize::from(case.tx.tx_type)),
                    ) {
                        counts[usize::from(outcome.status == Status::Rejected)] += 1;
                    }
                    match &evaluation.ours {
                        Ok(outcome) => match outcome.status {
                            Status::Success => tally.success += 1,
                            Status::Revert => tally.revert += 1,
                            Status::Rejected => tally.rejected += 1,
                            Status::Halt(_) | Status::Failed => tally.halt += 1,
                        },
                        Err(Error::Blocked(feature)) => {
                            tally.blocked += 1;
                            let mut blocked =
                                blocked.lock().unwrap_or_else(|poison| poison.into_inner());
                            let entry = blocked.entry(feature.clone()).or_insert((0, id));
                            entry.0 += 1;
                            entry.1 = entry.1.min(id);
                            continue;
                        }
                        Err(_) => {}
                    }
                    for (name, verdict) in &evaluation.verdicts {
                        match verdict {
                            Verdict::Excluded(exclusions) => {
                                for exclusion in exclusions {
                                    *tally
                                        .excluded
                                        .entry(format!("{exclusion} ({name})"))
                                        .or_default() += 1;
                                }
                            }
                            Verdict::Unsupported(reason) => {
                                *tally.unsupported.entry((name, reason.clone())).or_default() += 1
                            }
                            Verdict::Failed(_) => *tally.failed.entry(name).or_default() += 1,
                            _ => {}
                        }
                    }
                    if evaluation.is_open() {
                        tally.open += 1;
                        drop(tallies);
                        opens
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner())
                            .push(Open {
                                id,
                                target,
                                index,
                                case,
                                evaluation,
                            });
                    } else if evaluation
                        .verdicts
                        .iter()
                        .all(|(_, verdict)| matches!(verdict, Verdict::Agrees))
                    {
                        tally.agree += 1;
                    }
                }
            });
        }
    });
    let evaluated = started.elapsed();
    let tallies = tallies
        .into_inner()
        .unwrap_or_else(|poison| poison.into_inner());
    let mut opens = opens
        .into_inner()
        .unwrap_or_else(|poison| poison.into_inner());
    opens.sort_by_key(|open| open.id);
    let blocked = blocked
        .into_inner()
        .unwrap_or_else(|poison| poison.into_inner());

    println!(
        "{:<12} {:>6} {:>7} {:>6} {:>6} {:>8} {:>9} {:>6} {:>7}",
        "target", "cases", "success", "revert", "halt", "rejected", "agree-all", "open", "blocked"
    );
    let mut total = Tally::default();
    for (target, tally) in &tallies {
        println!(
            "{:<12} {:>6} {:>7} {:>6} {:>6} {:>8} {:>9} {:>6} {:>7}",
            target.name(),
            tally.cases,
            tally.success,
            tally.revert,
            tally.halt,
            tally.rejected,
            tally.agree,
            tally.open,
            tally.blocked
        );
        total.cases += tally.cases;
        for (sum, counts) in total.types.iter_mut().zip(&tally.types) {
            sum[0] += counts[0];
            sum[1] += counts[1];
        }
        total.open += tally.open;
        total.blocked += tally.blocked;
        for (name, count) in &tally.excluded {
            *total.excluded.entry(name.clone()).or_default() += count;
        }
        for (name, count) in &tally.unsupported {
            *total.unsupported.entry(name.clone()).or_default() += count;
        }
        for (name, count) in &tally.failed {
            *total.failed.entry(name).or_default() += count;
        }
    }
    let types: Vec<String> = total
        .types
        .iter()
        .enumerate()
        .map(|(tx_type, [executed, rejected])| format!("type {tx_type} {executed}/{rejected}"))
        .collect();
    println!(
        "executed/rejected by transaction type: {}",
        types.join(", ")
    );
    for (name, count) in &total.excluded {
        println!("excluded: {name}: {count} cases");
    }
    for ((name, reason), count) in &total.unsupported {
        println!("not run by {name}: {count} cases ({reason})");
    }
    for (name, count) in &total.failed {
        println!("FAILED oracle {name}: {count} cases");
    }
    for (feature, (count, first)) in &blocked {
        println!("BLOCKED on {feature}: {count} cases (first: case {first}); a generator bug");
    }
    for exclusion in EXCLUSIONS {
        if total
            .excluded
            .keys()
            .any(|name| name.starts_with(exclusion.name))
        {
            println!(
                "  {} ({}): {}",
                exclusion.name, exclusion.oracle, exclusion.evidence
            );
        }
    }

    // The first crashers of each kind: minimized, adjudicated by the spec, written out.
    let mut kinds: BTreeMap<String, Vec<&Open>> = BTreeMap::new();
    for open in &opens {
        kinds
            .entry(open.evaluation.signature())
            .or_default()
            .push(open);
    }
    for (signature, members) in &kinds {
        println!("OPEN {signature}: {} cases", members.len());
        for open in members.iter().take(KEPT_PER_SIGNATURE) {
            // Every oracle runs on each shrunk case: an exclusion stands only beside an oracle
            // that agrees, so a subset could shrink into a shape the exclusions cover. The spec
            // does not: it adjudicates the small case below. Asked of every shrunk case, it
            // would take minutes each, and the cases it confirms would drop out, steering the
            // search toward the cases it cannot run.
            let still = |candidate: &Case| {
                let evaluation = evaluate(candidate, &Ours, &oracles, None);
                evaluation.is_open() && evaluation.signature() == *signature
            };
            let small = minimize(&open.case, &still, options.minimize_budget);
            let evaluation = evaluate(&small, &Ours, &oracles, Some(&adjudicator));
            let traced = signature.contains("status") || signature.contains("output");
            let spec_result = spec(&options, traced).run(&small);
            let id = format!(
                "{}-s{}-i{:06}",
                open.target.name(),
                options.seed,
                open.index
            );
            let record = Crasher {
                id: id.clone(),
                target: open.target.name(),
                seed: options.seed,
                index: open.index,
                signature: signature.clone(),
                case: &small,
                original: &open.case,
                evaluation: &evaluation,
                spec: Some(&spec_result),
            };
            match record.write(&options.crashers) {
                Ok(path) => println!(
                    "  case {} ({} {}): spec says {}; {}",
                    open.id,
                    open.target.name(),
                    open.index,
                    crasher::spec_verdict(&evaluation, &spec_result),
                    path.display()
                ),
                Err(error) => println!("  case {}: cannot write the crasher: {error}", open.id),
            }
            print_evaluation(&evaluation);
        }
    }

    let elapsed = started.elapsed();
    println!(
        "{} cases in {:.1} s ({:.0} cases/s evaluating, {:.1} s in total); open crashers: {}, blocked: {}, oracle failures: {}",
        total.cases,
        evaluated.as_secs_f64(),
        total.cases as f64 / evaluated.as_secs_f64().max(1e-9),
        elapsed.as_secs_f64(),
        total.open,
        total.blocked,
        total.failed.values().sum::<u64>()
    );
    if total.open == 0 && total.blocked == 0 && total.failed.is_empty() {
        println!("fuzz-diff: PASS");
        ExitCode::SUCCESS
    } else {
        println!("fuzz-diff: FAIL");
        ExitCode::FAILURE
    }
}
