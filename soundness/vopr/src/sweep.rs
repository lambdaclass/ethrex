#![forbid(unsafe_code)]

//! High-Throughput Parallel Deterministic Multi-Seed VOPR Sweep Runner (`P1.G2`).
//!
//! Executes `seed_count` consecutive seeds (`start_seed.wrapping_add(offset)` for
//! `offset in 0..seed_count`) across `threads` OS worker threads, each driving its own
//! single-threaded Tokio runtime (`current_thread`), so every seed's execution is isolated
//! and 100% deterministic regardless of worker count or scheduling order. Per-seed outcomes
//! are indexed by slot offset and merged in strict offset order to produce bit-identical
//! `aggregate_digest`, `VoprStats`, and `SometimesCoverageRegistry` across `--threads 1`
//! and `--threads T`.
//!
//! When a seed fails and `corpus_dir` is configured, the runner automatically invokes
//! [`delta_minimize_failure`], verifies exact signature preservation across original ->
//! minimized -> reloaded replay, and writes a deterministic, self-contained JSON regression
//! fixture ([`VoprRegressionFixture`]) atomically to `corpus_dir` (and embeds the compact
//! JSON in [`VoprSweepFailure::fixture_json`] so CI logs preserve reproducers even when the
//! runner filesystem is ephemeral).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use ethrex_common::H256;
use ethrex_common::utils::keccak;

use crate::engine::{
    InvariantViolation, PlantedBug, VoprReport, VoprStats, execute_action_tape,
    generate_action_tape, run_vopr_seed,
};
use crate::shrink::{VoprRegressionFixture, count_fault_injections, delta_minimize_failure};

/// Configuration for [`run_vopr_sweep`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoprSweepConfig {
    pub start_seed: u64,
    pub seed_count: u64,
    pub steps: usize,
    pub threads: usize,
    pub planted_bug: Option<PlantedBug>,
    pub corpus_dir: Option<PathBuf>,
    pub require_sometimes_coverage: bool,
    /// When `true`, workers stop claiming new seeds after the first failure (best-effort
    /// early exit; leave `false` for fully thread-count-independent failure reports).
    pub stop_on_first_failure: bool,
}

impl Default for VoprSweepConfig {
    fn default() -> Self {
        Self {
            start_seed: 1,
            seed_count: 16,
            steps: 24,
            threads: 4,
            planted_bug: None,
            corpus_dir: None,
            require_sometimes_coverage: true,
            stop_on_first_failure: false,
        }
    }
}

/// Minimized failure artifact recorded when a seed fails (or panics) during a sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoprSweepFailure {
    pub seed: u64,
    pub violation_tag: String,
    pub violation_detail: String,
    pub original_action_count: usize,
    pub minimized_action_count: usize,
    pub original_fault_count: usize,
    pub minimized_fault_count: usize,
    pub fixture_path: Option<PathBuf>,
    /// Compact JSON of the dumped fixture so CI stderr logs retain the full reproducer.
    pub fixture_json: Option<String>,
    pub shrink_error: Option<String>,
}

/// Deterministic aggregate result of a multi-seed VOPR sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoprSweepSummary {
    pub start_seed: u64,
    pub seed_count: u64,
    pub steps: usize,
    pub threads: usize,
    pub seeds_completed: u64,
    pub passed_seeds: u64,
    pub failed_seeds: u64,
    pub aggregate_digest: H256,
    pub per_seed_digests: Vec<(u64, H256)>,
    pub stats: VoprStats,
    pub failures: Vec<VoprSweepFailure>,
    pub elapsed_ms: u64,
}

impl VoprSweepSummary {
    /// Returns `Ok(())` iff zero seeds failed and (when requested & `seed_count >= 10` on
    /// clean runs) all 12 `sometimes!()` coverage domains + L2 reorg/batch gates passed.
    pub fn check_gate(&self, config: &VoprSweepConfig) -> Result<(), String> {
        if !self.failures.is_empty() {
            let first = &self.failures[0];
            return Err(format!(
                "VOPR sweep encountered {} failing seed(s); first failure seed={:#x} ({}): {}",
                self.failures.len(),
                first.seed,
                first.violation_tag,
                first.violation_detail
            ));
        }
        if config.require_sometimes_coverage
            && config.planted_bug.is_none()
            && self.seed_count >= 10
        {
            self.stats.coverage.assert_sweep_sometimes_reached()?;
            if self.stats.l2_report.l1_reorgs == 0
                || self.stats.l2_report.canonical_batches_committed == 0
            {
                return Err(format!(
                    "L2 sweep coverage unreached (l1_reorgs={}, batches={})",
                    self.stats.l2_report.l1_reorgs,
                    self.stats.l2_report.canonical_batches_committed
                ));
            }
        }
        Ok(())
    }
}

enum SeedSlotOutcome {
    Passed(Box<VoprReport>),
    Failed(Box<VoprSweepFailure>),
}

/// Executes a parallel deterministic multi-seed VOPR sweep.
///
/// Safe to call from plain synchronous code OR from inside a Tokio runtime (spawns
/// scoped OS worker threads, each running an independent `current_thread` Tokio runtime).
pub fn run_vopr_sweep(config: &VoprSweepConfig) -> Result<VoprSweepSummary, String> {
    if config.seed_count == 0 {
        return Err("VOPR sweep seed_count must be >= 1".to_string());
    }
    if config.steps == 0 {
        return Err("VOPR sweep steps must be >= 1".to_string());
    }
    let total_usize = usize::try_from(config.seed_count)
        .map_err(|_| format!("seed_count {} exceeds addressable usize", config.seed_count))?;
    let worker_count = config.threads.max(1).min(total_usize);

    let started = Instant::now();
    let next_idx = AtomicU64::new(0);
    let stop_flag = AtomicBool::new(false);
    let slots: Vec<Mutex<Option<SeedSlotOutcome>>> =
        (0..total_usize).map(|_| Mutex::new(None)).collect();
    let worker_err: Mutex<Option<String>> = Mutex::new(None);

    std::thread::scope(|scope| {
        for worker_id in 0..worker_count {
            let next_idx = &next_idx;
            let stop_flag = &stop_flag;
            let slots = &slots;
            let worker_err = &worker_err;
            scope.spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        if let Ok(mut guard) = worker_err.lock()
                            && guard.is_none()
                        {
                            *guard = Some(format!(
                                "worker {worker_id} failed to construct current_thread runtime: {e}"
                            ));
                        }
                        stop_flag.store(true, Ordering::Relaxed);
                        return;
                    }
                };

                loop {
                    if stop_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    let offset = next_idx.fetch_add(1, Ordering::Relaxed);
                    if offset >= config.seed_count {
                        break;
                    }
                    let seed = config.start_seed.wrapping_add(offset);
                    let outcome = match catch_unwind(AssertUnwindSafe(|| {
                        rt.block_on(execute_single_sweep_seed(seed, config))
                    })) {
                        Ok(outcome) => outcome,
                        Err(payload) => {
                            let panic_msg = panic_payload_to_string(&*payload);
                            let (_, actions) = generate_action_tape(seed, config.steps);
                            let orig_faults = count_fault_injections(&actions);
                            SeedSlotOutcome::Failed(Box::new(VoprSweepFailure {
                                seed,
                                violation_tag: "WorkerPanic".to_string(),
                                violation_detail: format!(
                                    "worker panicked on seed {seed:#x}: {panic_msg}"
                                ),
                                original_action_count: actions.len(),
                                minimized_action_count: actions.len(),
                                original_fault_count: orig_faults,
                                minimized_fault_count: orig_faults,
                                fixture_path: None,
                                fixture_json: None,
                                shrink_error: Some(format!("worker panic: {panic_msg}")),
                            }))
                        }
                    };
                    let failed = matches!(outcome, SeedSlotOutcome::Failed(_));
                    if let Ok(mut slot) = slots[offset as usize].lock() {
                        *slot = Some(outcome);
                    }
                    if failed && config.stop_on_first_failure {
                        stop_flag.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            });
        }
    });

    if let Ok(mut guard) = worker_err.lock()
        && let Some(err) = guard.take()
    {
        return Err(err);
    }

    let mut agg_stats = VoprStats::default();
    let mut per_seed_digests = Vec::new();
    let mut failures = Vec::new();
    let mut passed_seeds = 0u64;
    let mut failed_seeds = 0u64;
    let mut digest_preimage = Vec::with_capacity(total_usize * 40);

    for (offset, slot_lock) in slots.into_iter().enumerate() {
        let Some(outcome) = slot_lock
            .into_inner()
            .map_err(|_| format!("worker slot lock poisoned at offset {offset}"))?
        else {
            continue;
        };
        match outcome {
            SeedSlotOutcome::Passed(report) => {
                passed_seeds += 1;
                agg_stats.merge(&report.stats);
                per_seed_digests.push((report.seed, report.run_digest));
                digest_preimage.extend_from_slice(&report.seed.to_be_bytes());
                digest_preimage.extend_from_slice(report.run_digest.as_bytes());
            }
            SeedSlotOutcome::Failed(failure) => {
                failed_seeds += 1;
                digest_preimage.extend_from_slice(&failure.seed.to_be_bytes());
                digest_preimage.extend_from_slice(failure.violation_tag.as_bytes());
                failures.push(*failure);
            }
        }
    }

    let aggregate_digest = keccak(&digest_preimage);
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    Ok(VoprSweepSummary {
        start_seed: config.start_seed,
        seed_count: config.seed_count,
        steps: config.steps,
        threads: worker_count,
        seeds_completed: passed_seeds + failed_seeds,
        passed_seeds,
        failed_seeds,
        aggregate_digest,
        per_seed_digests,
        stats: agg_stats,
        failures,
        elapsed_ms,
    })
}

fn panic_payload_to_string(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

async fn execute_single_sweep_seed(seed: u64, config: &VoprSweepConfig) -> SeedSlotOutcome {
    match run_vopr_seed(seed, config.steps, config.planted_bug).await {
        Ok(report) => SeedSlotOutcome::Passed(Box::new(report)),
        Err(violation) => SeedSlotOutcome::Failed(Box::new(
            shrink_and_record_failure(seed, violation, config).await,
        )),
    }
}

async fn shrink_and_record_failure(
    seed: u64,
    violation: InvariantViolation,
    config: &VoprSweepConfig,
) -> VoprSweepFailure {
    let original_sig = violation.signature();
    let violation_tag = violation.kind_tag().to_string();
    let violation_detail = violation.to_string();

    if let Some(corpus_dir) = &config.corpus_dir {
        match delta_minimize_failure(seed, config.steps, config.planted_bug).await {
            Ok(minimized) => {
                // Verify the minimized failure preserved the EXACT original signature (never
                // silently substitute a different failure diagnosis on rerun!).
                let min_sig = minimized.violation.signature();
                if min_sig != original_sig {
                    return VoprSweepFailure {
                        seed,
                        violation_tag,
                        violation_detail,
                        original_action_count: minimized.original_action_count,
                        minimized_action_count: minimized.minimized_actions.len(),
                        original_fault_count: minimized.original_fault_count,
                        minimized_fault_count: minimized.minimized_fault_count,
                        fixture_path: None,
                        fixture_json: None,
                        shrink_error: Some(format!(
                            "shrinker reproduced different signature: original={original_sig:?}, minimized={min_sig:?}"
                        )),
                    };
                }

                // Independently verify final tape replay reproduces `original_sig` before dumping.
                match execute_action_tape(
                    minimized.seed,
                    &minimized.config,
                    &minimized.minimized_actions,
                    config.planted_bug,
                )
                .await
                {
                    Err(v) if v.signature() == original_sig => {}
                    other => {
                        return VoprSweepFailure {
                            seed,
                            violation_tag,
                            violation_detail,
                            original_action_count: minimized.original_action_count,
                            minimized_action_count: minimized.minimized_actions.len(),
                            original_fault_count: minimized.original_fault_count,
                            minimized_fault_count: minimized.minimized_fault_count,
                            fixture_path: None,
                            fixture_json: None,
                            shrink_error: Some(format!(
                                "final verification replay of minimized tape did not match original signature {original_sig:?}: {}",
                                match other {
                                    Ok(_) => "passed unexpectedly".to_string(),
                                    Err(v) => format!("observed={:?} ({v})", v.signature()),
                                }
                            )),
                        };
                    }
                }

                let description = format!(
                    "Auto-minimized VOPR failure from seed {seed:#x} ({} -> {} actions, {} -> {} faults): {}",
                    minimized.original_action_count,
                    minimized.minimized_actions.len(),
                    minimized.original_fault_count,
                    minimized.minimized_fault_count,
                    minimized.violation
                );
                let fixture = VoprRegressionFixture::from_minimized(
                    description,
                    &minimized,
                    config.planted_bug,
                );
                let compact_json = fixture.to_compact_json().ok();
                let path = corpus_dir.join(fixture.default_filename());
                match fixture.write_atomic(&path) {
                    Ok(()) => VoprSweepFailure {
                        seed,
                        violation_tag: minimized.violation.kind_tag().to_string(),
                        violation_detail: minimized.violation.to_string(),
                        original_action_count: minimized.original_action_count,
                        minimized_action_count: minimized.minimized_actions.len(),
                        original_fault_count: minimized.original_fault_count,
                        minimized_fault_count: minimized.minimized_fault_count,
                        fixture_path: Some(path),
                        fixture_json: compact_json,
                        shrink_error: None,
                    },
                    Err(err) => VoprSweepFailure {
                        seed,
                        violation_tag: minimized.violation.kind_tag().to_string(),
                        violation_detail: minimized.violation.to_string(),
                        original_action_count: minimized.original_action_count,
                        minimized_action_count: minimized.minimized_actions.len(),
                        original_fault_count: minimized.original_fault_count,
                        minimized_fault_count: minimized.minimized_fault_count,
                        fixture_path: None,
                        fixture_json: compact_json,
                        shrink_error: Some(err),
                    },
                }
            }
            Err(err) => {
                let (_, actions) = generate_action_tape(seed, config.steps);
                let orig_faults = count_fault_injections(&actions);
                VoprSweepFailure {
                    seed,
                    violation_tag,
                    violation_detail,
                    original_action_count: actions.len(),
                    minimized_action_count: actions.len(),
                    original_fault_count: orig_faults,
                    minimized_fault_count: orig_faults,
                    fixture_path: None,
                    fixture_json: None,
                    shrink_error: Some(err),
                }
            }
        }
    } else {
        let (_, actions) = generate_action_tape(seed, config.steps);
        let orig_faults = count_fault_injections(&actions);
        VoprSweepFailure {
            seed,
            violation_tag,
            violation_detail,
            original_action_count: actions.len(),
            minimized_action_count: actions.len(),
            original_fault_count: orig_faults,
            minimized_fault_count: orig_faults,
            fixture_path: None,
            fixture_json: None,
            shrink_error: None,
        }
    }
}
