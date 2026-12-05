//! A run of generated cases through `run::evaluate` without the crasher pipeline, for the tests
//! that run the fuzzer in `cargo test` (`tests/difffuzz_levm.rs`): case `id` is the `fuzz-diff`
//! binary's case `id` for `--target all --fork all` and the same seed, so an open case found here
//! is replayed and minimized with the binary.
//!
//! Judging is `evaluate`'s, the spec confirming an exclusion nothing else vouches for: a
//! disagreement an exclusion covers but nothing confirms is open, as in the binary's runs.
//! Each case runs on a worker thread of its own and is bounded in time: a case still running
//! after `Plan::per_case` ends the sweep with it open, so neither a deadline checked between
//! cases nor a stuck executor can keep a run going.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::case::CaseFork;
use crate::generate::{Target, generate_for};
use crate::oracle::{Error, Oracle};
use crate::run::{Verdict, evaluate};

pub type Shared = Arc<dyn Oracle + Send + Sync>;

/// One case that stayed open.
#[derive(Clone, Debug)]
pub struct Open {
    pub id: u64,
    pub target: Target,
    pub index: u64,
    pub fork: CaseFork,
    pub signature: String,
    /// What each failed executor said, as `<executor>: <message>`.
    pub failures: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Summary {
    pub cases: u64,
    pub open: Vec<Open>,
    /// Cases whose generator reached what the guest's EVM does not run, by feature.
    pub blocked: BTreeMap<String, u64>,
    /// Cases an executor did not run, by executor and reason.
    pub unsupported: BTreeMap<(&'static str, String), u64>,
    /// Cases each executor ran and was judged on (agreed, excluded or disagreed).
    pub judged: BTreeMap<&'static str, u64>,
    /// Exclusions that stood, by exclusion and executor.
    pub excluded: BTreeMap<String, u64>,
    /// The case that outran `Plan::per_case`, if one did; the sweep stopped there.
    pub timed_out: Option<u64>,
}

impl Summary {
    pub fn passed(&self) -> bool {
        self.open.is_empty() && self.blocked.is_empty() && self.timed_out.is_none()
    }
}

/// What to run.
pub struct Plan {
    pub seed: u64,
    /// Cases `0..limit`.
    pub limit: u64,
    /// No case starts after it.
    pub deadline: Option<Instant>,
    pub threads: usize,
    /// The most one case may take, every executor and the spec included.
    pub per_case: Duration,
}

/// The target, index and fork of case `id` in a `--target all --fork all` run.
pub fn case_of(id: u64) -> (Target, u64, CaseFork) {
    let targets = Target::ALL.len() as u64;
    let target = Target::ALL[(id % targets) as usize];
    let index = id / targets;
    let fork = [CaseFork::Amsterdam, CaseFork::Bpo2][(index % 2) as usize];
    (target, index, fork)
}

#[derive(Default)]
struct State {
    summary: Summary,
    running: BTreeMap<u64, Instant>,
    workers_done: usize,
}

fn lock(state: &Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn record(summary: &mut Summary, id: u64, evaluation: &crate::run::Evaluation) {
    summary.cases += 1;
    if let Err(Error::Blocked(feature)) = &evaluation.ours {
        *summary.blocked.entry(feature.clone()).or_default() += 1;
        return;
    }
    let mut failures = Vec::new();
    if let Err(error) = &evaluation.ours {
        failures.push(format!("ours: {error:?}"));
    }
    for (name, verdict) in &evaluation.verdicts {
        match verdict {
            Verdict::Unsupported(reason) => {
                *summary
                    .unsupported
                    .entry((name, reason.clone()))
                    .or_default() += 1;
            }
            Verdict::Excluded(names) => {
                *summary.judged.entry(name).or_default() += 1;
                for exclusion in names {
                    *summary
                        .excluded
                        .entry(format!("{exclusion} ({name})"))
                        .or_default() += 1;
                }
            }
            Verdict::Agrees | Verdict::Disagrees(_) => {
                *summary.judged.entry(name).or_default() += 1;
            }
            Verdict::Failed(message) => failures.push(format!("{name}: {message}")),
        }
    }
    if evaluation.is_open() {
        let (target, index, fork) = case_of(id);
        summary.open.push(Open {
            id,
            target,
            index,
            fork,
            signature: evaluation.signature(),
            failures,
        });
    }
}

/// Runs the plan's cases on the guest's EVM and `oracles`, `confirm` (the spec) adjudicating.
pub fn sweep(plan: &Plan, ours: Shared, oracles: Vec<Shared>, confirm: Option<Shared>) -> Summary {
    let threads = plan.threads.max(1);
    let next = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let state = Arc::new(Mutex::new(State::default()));
    let (done, finished) = mpsc::channel::<()>();
    for _ in 0..threads {
        let (next, stop, state, done) = (next.clone(), stop.clone(), state.clone(), done.clone());
        let (ours, oracles, confirm) = (ours.clone(), oracles.clone(), confirm.clone());
        let (seed, limit) = (plan.seed, plan.limit);
        // Detached: a case that never ends is reported, not waited for.
        std::thread::spawn(move || {
            let oracles: Vec<&dyn Oracle> = oracles
                .iter()
                .map(|oracle| oracle.as_ref() as &dyn Oracle)
                .collect();
            let confirm = confirm.as_ref().map(|spec| spec.as_ref() as &dyn Oracle);
            while !stop.load(Ordering::Relaxed) {
                let id = next.fetch_add(1, Ordering::Relaxed);
                if id >= limit {
                    break;
                }
                lock(&state).running.insert(id, Instant::now());
                let (target, index, fork) = case_of(id);
                let case = generate_for(target, fork, seed, index);
                let evaluation = evaluate(&case, ours.as_ref(), &oracles, confirm);
                let mut state = lock(&state);
                state.running.remove(&id);
                record(&mut state.summary, id, &evaluation);
            }
            lock(&state).workers_done += 1;
            let _ = done.send(());
        });
    }
    drop(done);
    loop {
        let _ = finished.recv_timeout(Duration::from_millis(250));
        let mut state = lock(&state);
        if plan
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            stop.store(true, Ordering::Relaxed);
        }
        let stuck = state
            .running
            .iter()
            .find(|(_, started)| started.elapsed() > plan.per_case)
            .map(|(id, _)| *id);
        if let Some(id) = stuck {
            stop.store(true, Ordering::Relaxed);
            state.summary.timed_out = Some(id);
            break;
        }
        if state.workers_done == threads {
            break;
        }
    }
    let mut summary = lock(&state).summary.clone();
    summary.open.sort_by_key(|open| open.id);
    summary
}
