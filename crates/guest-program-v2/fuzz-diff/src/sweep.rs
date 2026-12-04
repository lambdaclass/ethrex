//! A run of generated cases through `run::evaluate` without the crasher pipeline, for the tests
//! that run the fuzzer in `cargo test` (`tests/difffuzz_levm.rs`): case `id` is the `fuzz-diff`
//! binary's case `id` for `--target all --fork all` and the same seed, so an open case found here
//! is replayed and minimized with the binary.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::case::{Case, CaseFork};
use crate::exclusions;
use crate::generate::{Target, generate_for};
use crate::oracle::{Error, Oracle};
use crate::outcome::Difference;
use crate::run::{Evaluation, Verdict, evaluate};

/// One case that stayed open.
#[derive(Clone, Debug)]
pub struct Open {
    pub id: u64,
    pub target: Target,
    pub index: u64,
    pub fork: CaseFork,
    pub signature: String,
}

#[derive(Debug, Default)]
pub struct Summary {
    pub cases: u64,
    pub open: Vec<Open>,
    /// Cases whose generator reached what the guest's EVM does not run, by feature.
    pub blocked: BTreeMap<String, u64>,
    /// Cases an executor did not run, by executor and reason.
    pub unsupported: BTreeMap<(&'static str, String), u64>,
    /// Cases each executor ran and was judged on (agreed, excluded or disagreed).
    pub judged: BTreeMap<&'static str, u64>,
    /// Disagreements an exclusion covers but nothing on the case could vouch for, by exclusion
    /// and executor: with no adjudicator they are counted, not failed (`unconfirmed`). The
    /// binary's campaigns, which run the spec, confirm or refute them.
    pub unconfirmed: BTreeMap<String, u64>,
}

impl Summary {
    pub fn passed(&self) -> bool {
        self.open.is_empty() && self.blocked.is_empty()
    }
}

/// The exclusions that cover `name`'s disagreement on `case` when no other executor could vouch
/// for them: with no adjudicator, `run::evaluate` leaves the disagreement standing where two
/// executors share a known deviation the third cannot report (a halt kind both LEVM and revm
/// name their own way, which geth does not report). `None` when an exclusion does not cover it.
fn unconfirmed(
    case: &Case,
    evaluation: &Evaluation,
    name: &str,
    differences: &[Difference],
) -> Option<Vec<&'static str>> {
    let ours = evaluation.ours.as_ref().ok()?;
    let (_, theirs) = evaluation
        .oracles
        .iter()
        .find(|(other, _)| *other == name)?;
    let theirs = theirs.as_ref().ok()?;
    let found = exclusions::find(name, case, ours, theirs, differences)?;
    Some(found.iter().map(|exclusion| exclusion.name).collect())
}

/// The target, index and fork of case `id` in a `--target all --fork all` run.
pub fn case_of(id: u64) -> (Target, u64, CaseFork) {
    let targets = Target::ALL.len() as u64;
    let target = Target::ALL[(id % targets) as usize];
    let index = id / targets;
    let fork = [CaseFork::Amsterdam, CaseFork::Bpo2][(index % 2) as usize];
    (target, index, fork)
}

/// Runs cases `0..limit` of `seed` (stopping early at `deadline`) on the guest's EVM and
/// `oracles` over `threads` threads, with no adjudicator.
pub fn sweep(
    seed: u64,
    limit: u64,
    deadline: Option<Instant>,
    threads: usize,
    ours: &dyn Oracle,
    oracles: &[&dyn Oracle],
) -> Summary {
    let next = AtomicU64::new(0);
    let summary = Mutex::new(Summary::default());
    std::thread::scope(|scope| {
        for _ in 0..threads.max(1) {
            scope.spawn(|| {
                loop {
                    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        break;
                    }
                    let id = next.fetch_add(1, Ordering::Relaxed);
                    if id >= limit {
                        break;
                    }
                    let (target, index, fork) = case_of(id);
                    let case = generate_for(target, fork, seed, index);
                    let evaluation = evaluate(&case, ours, oracles, None);
                    let mut summary = summary.lock().unwrap_or_else(|poison| poison.into_inner());
                    summary.cases += 1;
                    if let Err(Error::Blocked(feature)) = &evaluation.ours {
                        *summary.blocked.entry(feature.clone()).or_default() += 1;
                        continue;
                    }
                    let mut open = matches!(
                        evaluation.ours,
                        Err(Error::Failed(_)) | Err(Error::Unsupported(_))
                    );
                    for (name, verdict) in &evaluation.verdicts {
                        match verdict {
                            Verdict::Unsupported(reason) => {
                                *summary
                                    .unsupported
                                    .entry((name, reason.clone()))
                                    .or_default() += 1;
                            }
                            Verdict::Agrees | Verdict::Excluded(_) => {
                                *summary.judged.entry(name).or_default() += 1;
                            }
                            Verdict::Disagrees(differences) => {
                                *summary.judged.entry(name).or_default() += 1;
                                match unconfirmed(&case, &evaluation, name, differences) {
                                    Some(names) => {
                                        for exclusion in names {
                                            *summary
                                                .unconfirmed
                                                .entry(format!("{exclusion} ({name})"))
                                                .or_default() += 1;
                                        }
                                    }
                                    None => open = true,
                                }
                            }
                            Verdict::Failed(_) => open = true,
                        }
                    }
                    if open {
                        summary.open.push(Open {
                            id,
                            target,
                            index,
                            fork,
                            signature: evaluation.signature(),
                        });
                    }
                }
            });
        }
    });
    let mut summary = summary
        .into_inner()
        .unwrap_or_else(|poison| poison.into_inner());
    summary.open.sort_by_key(|open| open.id);
    summary
}
