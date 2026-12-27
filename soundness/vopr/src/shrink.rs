#![forbid(unsafe_code)]

//! Multi-Pass Delta-Minimization Shrinker & Deterministic JSON Regression Corpus
//! for `ethrex-soundness-vopr` (`P1.G2`).
//!
//! When a deterministic VOPR seed fails, [`delta_minimize_failure`] automatically
//! delta-minimizes the failing action tape across 5 deterministic phases while
//! preserving the exact structured [`ViolationSignature`]:
//! 1. **Best-effort prefix binary search** (`1..=N`) to trim irrelevant trailing steps.
//! 2. **Zeller `ddmin` chunk elimination** (subset & complement passes; quadratic worst-case
//!    complexity, fast in practice on long tapes) to discard large non-essential blocks.
//! 3. **Fixed-point non-empty 1-minimal single-action deletion** so removing any single
//!    remaining action from the non-empty tape no longer reproduces the target signature.
//! 4. **Heuristic action parameter simplification** (shrinking `ExtendCanonical.count`,
//!    `slot_skip_seconds`, `Reorg.depth`, `Reorg.extra_blocks`, and `PowerCutReboot`
//!    parameters toward minimal values).
//! 5. **Final non-empty 1-minimal cleanup** in case parameter simplification exposed newly
//!    redundant actions.
//!
//! Minimized failures serialize cleanly to versioned JSON fixtures
//! ([`VoprRegressionFixture`]) stored under `soundness/corpus/vopr/` and replayed
//! automatically in CI. Clean fixtures record and enforce their golden `expected_run_digest`
//! and `expected_final_height`; planted-bug fixtures assert exact `expected_violation`
//! reproduction; unplanted failure artifacts (`planted_bug: None`, `expected_violation: Some`)
//! fail replay until the underlying bug is fixed and the fixture is converted into a clean
//! regression test.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ethrex_common::H256;
use ethrex_common::utils::keccak;
use serde::{Deserialize, Serialize};

use crate::corpus::InvalidMutation;
use crate::engine::{
    InvariantViolation, MinimizedFailure, PlantedBug, SometimesCoverageRegistry,
    ViolationSignature, VoprAction, VoprReport, execute_action_tape, generate_action_tape,
};
use crate::rng::SwarmConfig;

/// Current version of the on-disk JSON VOPR regression fixture schema.
pub const VOPR_FIXTURE_SCHEMA_VERSION: u32 = 1;

/// Safety bounds enforced by [`VoprRegressionFixture::validate`] so crafted or corrupt
/// fixtures fail closed before execution (zero overflow or silent modulo redirection).
const MAX_FIXTURE_ACTIONS: usize = 10_000;
const MAX_FIXTURE_ORIGINAL_ACTIONS: usize = 100_000;
const MAX_EXTEND_COUNT: usize = 256;
const MAX_SLOT_SKIP_SECONDS: u64 = 86_400;
const MAX_REORG_PARAM: usize = 64;

static TEMP_FILE_NONCE: AtomicU64 = AtomicU64::new(0);

/// Serializable, owned representation of [`ViolationSignature`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SerializedViolationSignature {
    pub kind_tag: String,
    pub reason: String,
    pub node_id: Option<usize>,
    pub mutation: Option<InvalidMutation>,
}

impl From<ViolationSignature> for SerializedViolationSignature {
    fn from(sig: ViolationSignature) -> Self {
        Self {
            kind_tag: sig.kind_tag.to_string(),
            reason: sig.reason.to_string(),
            node_id: sig.node_id,
            mutation: sig.mutation,
        }
    }
}

impl SerializedViolationSignature {
    /// Returns `true` iff `sig` matches every structured field of this signature.
    pub fn matches(&self, sig: &ViolationSignature) -> bool {
        self.kind_tag == sig.kind_tag
            && self.reason == sig.reason
            && self.node_id == sig.node_id
            && self.mutation == sig.mutation
    }
}

/// Counts fault-injection actions inside a tape.
pub fn count_fault_injections(actions: &[VoprAction]) -> usize {
    actions.iter().filter(|a| a.is_fault_injection()).count()
}

/// Deterministic, self-contained JSON regression fixture for `soundness/corpus/vopr/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoprRegressionFixture {
    pub schema_version: u32,
    pub description: String,
    pub seed: u64,
    pub original_steps: usize,
    pub original_action_count: usize,
    pub original_fault_count: usize,
    pub minimized_action_count: usize,
    pub minimized_fault_count: usize,
    pub planted_bug: Option<PlantedBug>,
    pub expected_violation: Option<SerializedViolationSignature>,
    pub expected_run_digest: Option<H256>,
    pub expected_final_height: Option<u64>,
    pub config: SwarmConfig,
    pub actions: Vec<VoprAction>,
}

/// Result of replaying a single [`VoprRegressionFixture`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FixtureReplayOutcome {
    /// Clean fixture passed and matched its recorded golden digest/height (when present).
    CleanPassed {
        run_digest: H256,
        final_height: u64,
        steps_executed: usize,
        coverage: SometimesCoverageRegistry,
    },
    /// Planted-bug reproducer fixture reproduced its exact expected structured signature.
    PlantedViolationReproduced {
        planted_bug: PlantedBug,
        signature: SerializedViolationSignature,
        detail: String,
    },
}

/// Summary for one fixture replayed from a corpus directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorpusFixtureReport {
    pub path: PathBuf,
    pub fixture: VoprRegressionFixture,
    pub outcome: FixtureReplayOutcome,
}

impl VoprRegressionFixture {
    /// Builds a clean (expected-passing) regression fixture from an explicit tape and
    /// optional golden `(run_digest, final_height)` baseline.
    pub fn new_clean(
        description: impl Into<String>,
        seed: u64,
        config: SwarmConfig,
        actions: Vec<VoprAction>,
        expected_run_digest: Option<H256>,
        expected_final_height: Option<u64>,
    ) -> Self {
        let action_count = actions.len();
        let fault_count = count_fault_injections(&actions);
        Self {
            schema_version: VOPR_FIXTURE_SCHEMA_VERSION,
            description: description.into(),
            seed,
            original_steps: action_count,
            original_action_count: action_count,
            original_fault_count: fault_count,
            minimized_action_count: action_count,
            minimized_fault_count: fault_count,
            planted_bug: None,
            expected_violation: None,
            expected_run_digest,
            expected_final_height,
            config,
            actions,
        }
    }

    /// Builds a failure regression fixture from a [`MinimizedFailure`].
    pub fn from_minimized(
        description: impl Into<String>,
        minimized: &MinimizedFailure,
        planted_bug: Option<PlantedBug>,
    ) -> Self {
        Self {
            schema_version: VOPR_FIXTURE_SCHEMA_VERSION,
            description: description.into(),
            seed: minimized.seed,
            original_steps: minimized.original_steps,
            original_action_count: minimized.original_action_count,
            original_fault_count: minimized.original_fault_count,
            minimized_action_count: minimized.minimized_actions.len(),
            minimized_fault_count: minimized.minimized_fault_count,
            planted_bug,
            expected_violation: Some(SerializedViolationSignature::from(
                minimized.violation.signature(),
            )),
            expected_run_digest: None,
            expected_final_height: None,
            config: minimized.config.clone(),
            actions: minimized.minimized_actions.clone(),
        }
    }

    /// Validates structural and semantic bounds of a deserialized fixture (fail-closed).
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != VOPR_FIXTURE_SCHEMA_VERSION {
            return Err(format!(
                "unsupported VOPR fixture schema_version {} (expected {VOPR_FIXTURE_SCHEMA_VERSION})",
                self.schema_version
            ));
        }
        if self.actions.is_empty() {
            return Err("VOPR fixture has empty actions list".to_string());
        }
        if self.actions.len() > MAX_FIXTURE_ACTIONS {
            return Err(format!(
                "VOPR fixture actions.len() ({}) exceeds limit ({MAX_FIXTURE_ACTIONS})",
                self.actions.len()
            ));
        }
        if self.original_action_count > MAX_FIXTURE_ORIGINAL_ACTIONS {
            return Err(format!(
                "VOPR fixture original_action_count ({}) exceeds limit ({MAX_FIXTURE_ORIGINAL_ACTIONS})",
                self.original_action_count
            ));
        }
        if self.config.seed != self.seed {
            return Err(format!(
                "VOPR fixture config.seed ({:#x}) != seed ({:#x})",
                self.config.seed, self.seed
            ));
        }
        if !(2..=16).contains(&self.config.honest_nodes) {
            return Err(format!(
                "VOPR fixture config.honest_nodes={} must be in 2..=16",
                self.config.honest_nodes
            ));
        }
        if !(1..=8).contains(&self.config.byzantine_peers) {
            return Err(format!(
                "VOPR fixture config.byzantine_peers={} must be in 1..=8",
                self.config.byzantine_peers
            ));
        }
        if !(1..=MAX_REORG_PARAM).contains(&self.config.max_reorg_depth) {
            return Err(format!(
                "VOPR fixture config.max_reorg_depth={} must be in 1..={MAX_REORG_PARAM}",
                self.config.max_reorg_depth
            ));
        }
        if !(1..=16).contains(&self.config.payload_cadence) {
            return Err(format!(
                "VOPR fixture config.payload_cadence={} must be in 1..=16",
                self.config.payload_cadence
            ));
        }
        for (name, pct) in [
            ("reorg_prob_pct", self.config.reorg_prob_pct),
            ("invalid_block_prob_pct", self.config.invalid_block_prob_pct),
            ("missed_slot_prob_pct", self.config.missed_slot_prob_pct),
            ("partition_prob_pct", self.config.partition_prob_pct),
            ("reorder_delay_prob_pct", self.config.reorder_delay_prob_pct),
            ("crash_prob_pct", self.config.crash_prob_pct),
            (
                "volatile_drop_all_prob_pct",
                self.config.volatile_drop_all_prob_pct,
            ),
            (
                "byzantine_attack_prob_pct",
                self.config.byzantine_attack_prob_pct,
            ),
            ("l2_l1_reorg_prob_pct", self.config.l2_l1_reorg_prob_pct),
            ("l2_gas_spike_prob_pct", self.config.l2_gas_spike_prob_pct),
            ("l2_stale_rpc_prob_pct", self.config.l2_stale_rpc_prob_pct),
            ("l2_tx_drop_prob_pct", self.config.l2_tx_drop_prob_pct),
        ] {
            if pct > 100 {
                return Err(format!("VOPR fixture config.{name}={pct} exceeds 100"));
            }
        }
        if self.minimized_action_count != self.actions.len() {
            return Err(format!(
                "VOPR fixture minimized_action_count ({}) != actions.len() ({})",
                self.minimized_action_count,
                self.actions.len()
            ));
        }
        let actual_faults = count_fault_injections(&self.actions);
        if self.minimized_fault_count != actual_faults {
            return Err(format!(
                "VOPR fixture minimized_fault_count ({}) != actual fault count ({actual_faults})",
                self.minimized_fault_count
            ));
        }
        if self.original_action_count < self.minimized_action_count {
            return Err(format!(
                "VOPR fixture original_action_count ({}) < minimized_action_count ({})",
                self.original_action_count, self.minimized_action_count
            ));
        }
        if self.original_fault_count > self.original_action_count {
            return Err(format!(
                "VOPR fixture original_fault_count ({}) > original_action_count ({})",
                self.original_fault_count, self.original_action_count
            ));
        }
        if self.original_fault_count < self.minimized_fault_count {
            return Err(format!(
                "VOPR fixture original_fault_count ({}) < minimized_fault_count ({})",
                self.original_fault_count, self.minimized_fault_count
            ));
        }
        if self.planted_bug.is_some() && self.expected_violation.is_none() {
            return Err(
                "VOPR fixture sets planted_bug without an expected_violation signature".to_string(),
            );
        }
        if self.expected_violation.is_some()
            && (self.expected_run_digest.is_some() || self.expected_final_height.is_some())
        {
            return Err(
                "VOPR failure fixture must not also specify expected_run_digest/expected_final_height"
                    .to_string(),
            );
        }
        for (idx, act) in self.actions.iter().enumerate() {
            match *act {
                VoprAction::ExtendCanonical {
                    count,
                    slot_skip_seconds,
                } => {
                    if !(1..=MAX_EXTEND_COUNT).contains(&count) {
                        return Err(format!(
                            "action[{idx}] ExtendCanonical.count={count} must be in 1..={MAX_EXTEND_COUNT}"
                        ));
                    }
                    if slot_skip_seconds > MAX_SLOT_SKIP_SECONDS {
                        return Err(format!(
                            "action[{idx}] ExtendCanonical.slot_skip_seconds={slot_skip_seconds} exceeds {MAX_SLOT_SKIP_SECONDS}"
                        ));
                    }
                }
                VoprAction::Reorg {
                    depth,
                    extra_blocks,
                } => {
                    if !(1..=MAX_REORG_PARAM).contains(&depth) {
                        return Err(format!(
                            "action[{idx}] Reorg.depth={depth} must be in 1..={MAX_REORG_PARAM}"
                        ));
                    }
                    if extra_blocks > MAX_REORG_PARAM {
                        return Err(format!(
                            "action[{idx}] Reorg.extra_blocks={extra_blocks} exceeds {MAX_REORG_PARAM}"
                        ));
                    }
                }
                VoprAction::ByzantineAttack {
                    peer_id,
                    target_node,
                    ..
                } => {
                    if peer_id >= self.config.byzantine_peers {
                        return Err(format!(
                            "action[{idx}] ByzantineAttack.peer_id={peer_id} >= byzantine_peers ({})",
                            self.config.byzantine_peers
                        ));
                    }
                    if target_node >= self.config.honest_nodes {
                        return Err(format!(
                            "action[{idx}] ByzantineAttack.target_node={target_node} >= honest_nodes ({})",
                            self.config.honest_nodes
                        ));
                    }
                }
                VoprAction::PartitionNode { node_id }
                | VoprAction::FlushStorage { node_id }
                | VoprAction::BuildCompetingPayloadsAndProve {
                    builder_node: node_id,
                } => {
                    if node_id >= self.config.honest_nodes {
                        return Err(format!(
                            "action[{idx}] node_id={node_id} >= honest_nodes ({})",
                            self.config.honest_nodes
                        ));
                    }
                }
                VoprAction::PowerCutReboot {
                    node_id,
                    keep_prefix_pct,
                    ..
                } => {
                    if node_id >= self.config.honest_nodes {
                        return Err(format!(
                            "action[{idx}] PowerCutReboot.node_id={node_id} >= honest_nodes ({})",
                            self.config.honest_nodes
                        ));
                    }
                    if keep_prefix_pct > 100 {
                        return Err(format!(
                            "action[{idx}] PowerCutReboot.keep_prefix_pct={keep_prefix_pct} exceeds 100"
                        ));
                    }
                }
                VoprAction::DeliverInvalidBlock { .. }
                | VoprAction::HealPartitions
                | VoprAction::L2ChaosStep => {}
            }
        }
        Ok(())
    }

    /// Serializes the fixture into deterministic pretty-printed JSON with trailing newline.
    pub fn to_pretty_json(&self) -> Result<String, String> {
        self.validate()?;
        let mut raw = serde_json::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize VOPR fixture: {e}"))?;
        raw.push('\n');
        Ok(raw)
    }

    /// Serializes the fixture into a single-line compact JSON string for CI logs.
    pub fn to_compact_json(&self) -> Result<String, String> {
        self.validate()?;
        serde_json::to_string(self)
            .map_err(|e| format!("failed to serialize compact VOPR fixture: {e}"))
    }

    /// Deserializes and validates a JSON fixture string.
    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let fixture: Self = serde_json::from_str(raw)
            .map_err(|e| format!("failed to parse VOPR fixture JSON: {e}"))?;
        fixture.validate()?;
        Ok(fixture)
    }

    /// Loads and validates a fixture from `path`.
    pub fn load_from_file(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed to read fixture {}: {e}", path.display()))?;
        Self::from_json_str(&raw).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Atomically writes the serialized fixture to `path` (creates parent dirs as needed).
    pub fn write_atomic(&self, path: &Path) -> Result<(), String> {
        let content = self.to_pretty_json()?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create corpus dir {}: {e}", parent.display()))?;
        }
        let pid = std::process::id();
        let nonce = TEMP_FILE_NONCE.fetch_add(1, Ordering::Relaxed);
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("fixture.json");
        let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{pid}.{nonce}"));
        fs::write(&tmp_path, content.as_bytes())
            .map_err(|e| format!("failed to write temp fixture {}: {e}", tmp_path.display()))?;
        if let Err(e) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "failed to atomically rename {} -> {}: {e}",
                tmp_path.display(),
                path.display()
            ));
        }
        Ok(())
    }

    /// Deterministic 8-hex-character fingerprint of `(seed, planted_bug, expected_violation,
    /// actions)` so distinct failures sharing `(seed, kind_tag)` never overwrite one another.
    pub fn content_fingerprint_hex8(&self) -> String {
        let payload = serde_json::to_vec(&(
            self.seed,
            self.planted_bug,
            &self.expected_violation,
            &self.actions,
        ))
        .unwrap_or_default();
        let digest = keccak(&payload);
        let b = digest.as_bytes();
        format!("{:02x}{:02x}{:02x}{:02x}", b[0], b[1], b[2], b[3])
    }

    /// Deterministic default filename for a dumped failing-seed fixture inside a corpus dir.
    pub fn default_filename(&self) -> String {
        let tag = self
            .expected_violation
            .as_ref()
            .map(|sig| sanitize_filename_token(&sig.kind_tag))
            .unwrap_or_else(|| "clean".to_string());
        let fp = self.content_fingerprint_hex8();
        if let Some(bug) = self.planted_bug {
            format!(
                "vopr_seed_{:016x}_{}_{}_{}.json",
                self.seed,
                sanitize_filename_token(bug.name()),
                tag,
                fp
            )
        } else {
            format!("vopr_seed_{:016x}_{}_{}.json", self.seed, tag, fp)
        }
    }

    /// Replays this fixture deterministically and verifies its expected outcome:
    /// - Clean fixtures (`planted_bug: None`, `expected_violation: None`) MUST succeed AND
    ///   match `expected_run_digest` / `expected_final_height` when recorded.
    /// - Planted-bug reproducer fixtures (`planted_bug: Some(bug)`, `expected_violation: Some`)
    ///   MUST fail with the exact structured `expected_violation`.
    /// - Unplanted failure artifacts (`planted_bug: None`, `expected_violation: Some`) ALWAYS
    ///   fail replay until the underlying bug is fixed and the fixture is promoted to clean!
    pub async fn replay(&self) -> Result<FixtureReplayOutcome, String> {
        self.validate()?;
        let result: Result<VoprReport, InvariantViolation> =
            execute_action_tape(self.seed, &self.config, &self.actions, self.planted_bug).await;
        match (self.planted_bug, &self.expected_violation, result) {
            (None, None, Ok(report)) => {
                if let Some(expected_digest) = self.expected_run_digest
                    && report.run_digest != expected_digest
                {
                    return Err(format!(
                        "clean fixture (seed={:#x}) run_digest drifted: observed={:#x} != expected={expected_digest:#x}",
                        self.seed, report.run_digest
                    ));
                }
                if let Some(expected_height) = self.expected_final_height
                    && report.final_canonical_height != expected_height
                {
                    return Err(format!(
                        "clean fixture (seed={:#x}) final_height drifted: observed={} != expected={expected_height}",
                        self.seed, report.final_canonical_height
                    ));
                }
                Ok(FixtureReplayOutcome::CleanPassed {
                    run_digest: report.run_digest,
                    final_height: report.final_canonical_height,
                    steps_executed: report.stats.steps_executed,
                    coverage: report.stats.coverage,
                })
            }
            (None, None, Err(violation)) => Err(format!(
                "clean fixture (seed={:#x}) failed unexpectedly: {violation}",
                self.seed
            )),
            (None, Some(expected), Err(violation)) => Err(format!(
                "UNFIXED unplanted VOPR failure fixture (seed={:#x}) still reproduces {:?} ({violation}); fix the underlying bug and promote this fixture to clean (expected_violation: null, expected_run_digest: ...)",
                self.seed, expected
            )),
            (None, Some(expected), Ok(report)) => Err(format!(
                "unplanted VOPR failure fixture (seed={:#x}, previously {:?}) now passes (height={}, digest={:#x}); promote it to a clean regression fixture with expected_violation: null and recorded expected_run_digest/expected_final_height",
                self.seed, expected, report.final_canonical_height, report.run_digest
            )),
            (Some(bug), Some(expected), Ok(report)) => Err(format!(
                "planted-bug fixture ({}, seed={:#x}) unexpectedly passed (height={}, digest={:#x}) instead of reproducing {:?}",
                bug.name(),
                self.seed,
                report.final_canonical_height,
                report.run_digest,
                expected
            )),
            (Some(bug), Some(expected), Err(violation)) => {
                let observed = violation.signature();
                if expected.matches(&observed) {
                    Ok(FixtureReplayOutcome::PlantedViolationReproduced {
                        planted_bug: bug,
                        signature: SerializedViolationSignature::from(observed),
                        detail: violation.to_string(),
                    })
                } else {
                    Err(format!(
                        "planted-bug fixture ({}, seed={:#x}) reproduced wrong violation signature: observed={observed:?}, expected={expected:?} ({violation})",
                        bug.name(),
                        self.seed
                    ))
                }
            }
            (Some(_), None, _) => Err(
                "invalid fixture: planted_bug set without expected_violation (should be caught by validate)"
                    .to_string(),
            ),
        }
    }
}

fn sanitize_filename_token(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "unknown".to_string()
    } else {
        out
    }
}

/// Discovers and replays every `*.json` fixture inside `dir` in deterministic filename order.
/// Fails closed if `dir` does not exist or contains zero `*.json` fixtures.
pub async fn replay_corpus_dir(dir: &Path) -> Result<Vec<CorpusFixtureReport>, String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read corpus directory {}: {e}", dir.display()))?;
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("failed to read entry in {}: {e}", dir.display()))?;
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("json") {
            paths.push(path);
        }
    }
    paths.sort();
    if paths.is_empty() {
        return Err(format!(
            "corpus directory {} contains zero .json regression fixtures",
            dir.display()
        ));
    }

    let mut reports = Vec::with_capacity(paths.len());
    for path in paths {
        let fixture = VoprRegressionFixture::load_from_file(&path)?;
        let outcome = fixture
            .replay()
            .await
            .map_err(|e| format!("fixture {} failed replay: {e}", path.display()))?;
        reports.push(CorpusFixtureReport {
            path,
            fixture,
            outcome,
        });
    }
    Ok(reports)
}

/// Multi-pass deterministic delta-minimization failure shrinker for a `(seed, steps)` run.
pub async fn delta_minimize_failure(
    seed: u64,
    steps: usize,
    planted_bug: Option<PlantedBug>,
) -> Result<MinimizedFailure, String> {
    let (config, actions) = generate_action_tape(seed, steps);
    delta_minimize_action_tape(seed, &config, &actions, steps, planted_bug).await
}

/// Multi-pass deterministic delta-minimization shrinker over an explicit `(config, actions)` tape.
pub async fn delta_minimize_action_tape(
    seed: u64,
    config: &SwarmConfig,
    actions: &[VoprAction],
    original_steps: usize,
    planted_bug: Option<PlantedBug>,
) -> Result<MinimizedFailure, String> {
    if actions.is_empty() {
        return Err("cannot minimize an empty action tape".to_string());
    }

    let mut evaluations = 1usize;
    let initial_err = match execute_action_tape(seed, config, actions, planted_bug).await {
        Ok(_) => return Err("seed did not fail; nothing to minimize".to_string()),
        Err(e) => e,
    };
    let target_sig = initial_err.signature();
    let original_len = actions.len();
    let original_faults = count_fault_injections(actions);

    let mut best_violation = initial_err;

    // Phase 1: Best-effort binary search over prefix length `1..=actions.len()`.
    let mut lo = 1usize;
    let mut hi = actions.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        evaluations += 1;
        match execute_action_tape(seed, config, &actions[..mid], planted_bug).await {
            Err(v) if v.signature() == target_sig => {
                best_violation = v;
                hi = mid;
            }
            _ => {
                lo = mid + 1;
            }
        }
    }
    let mut current = actions[..hi].to_vec();

    // Phase 2: Zeller `ddmin` chunk removal (subset + complement passes).
    if current.len() >= 4 {
        let mut granularity = 2usize;
        while current.len() >= 2 && granularity <= current.len() {
            let chunk_size = current.len().div_ceil(granularity);
            let mut shrunk = false;

            // 2a. Try keeping a single chunk (subset reduction).
            if granularity > 1 {
                let mut start = 0usize;
                while start < current.len() {
                    let end = (start + chunk_size).min(current.len());
                    if end - start < current.len() {
                        let subset = &current[start..end];
                        evaluations += 1;
                        if let Err(v) = execute_action_tape(seed, config, subset, planted_bug).await
                            && v.signature() == target_sig
                        {
                            current = subset.to_vec();
                            best_violation = v;
                            granularity = 2;
                            shrunk = true;
                            break;
                        }
                    }
                    start = end;
                }
            }
            if shrunk {
                continue;
            }

            // 2b. Try deleting one chunk at a time (complement reduction).
            let mut start = 0usize;
            while start < current.len() {
                let end = (start + chunk_size).min(current.len());
                if start > 0 || end < current.len() {
                    let mut complement = Vec::with_capacity(current.len() - (end - start));
                    complement.extend_from_slice(&current[..start]);
                    complement.extend_from_slice(&current[end..]);
                    evaluations += 1;
                    if let Err(v) =
                        execute_action_tape(seed, config, &complement, planted_bug).await
                        && v.signature() == target_sig
                    {
                        current = complement;
                        best_violation = v;
                        granularity = granularity.saturating_sub(1).max(2);
                        shrunk = true;
                        break;
                    }
                }
                start = end;
            }

            if !shrunk {
                if granularity >= current.len() {
                    break;
                }
                granularity = (granularity * 2).min(current.len());
            }
        }
    }

    // Phase 3: Fixed-point non-empty 1-minimal single-action deletion.
    run_one_minimal_deletion_pass(
        seed,
        config,
        planted_bug,
        &target_sig,
        &mut current,
        &mut best_violation,
        &mut evaluations,
    )
    .await;

    // Phase 4: Heuristic action parameter simplification (reorg depth/extra, block counts,
    // slot skip seconds, power-cut mode).
    loop {
        let mut simplified_any = false;
        for idx in 0..current.len() {
            let candidates = simplified_action_candidates(&current[idx]);
            for simplified in candidates {
                let mut candidate_tape = current.clone();
                candidate_tape[idx] = simplified;
                evaluations += 1;
                if let Err(v) =
                    execute_action_tape(seed, config, &candidate_tape, planted_bug).await
                    && v.signature() == target_sig
                {
                    current = candidate_tape;
                    best_violation = v;
                    simplified_any = true;
                    break;
                }
            }
        }
        if !simplified_any {
            break;
        }
    }

    // Phase 5: Final non-empty 1-minimal cleanup in case parameter simplification made actions redundant.
    run_one_minimal_deletion_pass(
        seed,
        config,
        planted_bug,
        &target_sig,
        &mut current,
        &mut best_violation,
        &mut evaluations,
    )
    .await;

    let minimized_faults = count_fault_injections(&current);
    Ok(MinimizedFailure {
        seed,
        config: config.clone(),
        original_steps,
        original_action_count: original_len,
        original_fault_count: original_faults,
        minimized_fault_count: minimized_faults,
        shrink_evaluations: evaluations,
        minimized_actions: current,
        violation: best_violation,
    })
}

async fn run_one_minimal_deletion_pass(
    seed: u64,
    config: &SwarmConfig,
    planted_bug: Option<PlantedBug>,
    target_sig: &ViolationSignature,
    current: &mut Vec<VoprAction>,
    best_violation: &mut InvariantViolation,
    evaluations: &mut usize,
) {
    loop {
        let mut removed_any = false;
        let mut idx = 0usize;
        while idx < current.len() && current.len() > 1 {
            let mut candidate = Vec::with_capacity(current.len() - 1);
            candidate.extend_from_slice(&current[..idx]);
            candidate.extend_from_slice(&current[idx + 1..]);
            *evaluations += 1;
            match execute_action_tape(seed, config, &candidate, planted_bug).await {
                Err(v) if v.signature() == *target_sig => {
                    *current = candidate;
                    *best_violation = v;
                    removed_any = true;
                }
                _ => {
                    idx += 1;
                }
            }
        }
        if !removed_any {
            break;
        }
    }
}

/// Generates strictly simpler parameter variants of a single [`VoprAction`],
/// ordered from smallest/simplest to largest so the first reproducing candidate wins.
fn simplified_action_candidates(action: &VoprAction) -> Vec<VoprAction> {
    let mut out = Vec::new();
    match *action {
        VoprAction::ExtendCanonical {
            count,
            slot_skip_seconds,
        } => {
            if slot_skip_seconds > 0 {
                out.push(VoprAction::ExtendCanonical {
                    count,
                    slot_skip_seconds: 0,
                });
            }
            if count > 1 {
                for next_count in shrink_usize_targets(count, 1) {
                    out.push(VoprAction::ExtendCanonical {
                        count: next_count,
                        slot_skip_seconds: 0,
                    });
                    if slot_skip_seconds > 0 {
                        out.push(VoprAction::ExtendCanonical {
                            count: next_count,
                            slot_skip_seconds,
                        });
                    }
                }
            }
        }
        VoprAction::Reorg {
            depth,
            extra_blocks,
        } => {
            if depth > 1 {
                for next_depth in shrink_usize_targets(depth, 1) {
                    out.push(VoprAction::Reorg {
                        depth: next_depth,
                        extra_blocks,
                    });
                }
            }
            // Note: `execute_action_tape` clamps `extra_blocks.max(1)` at runtime,
            // so `1` is the minimal distinct execution parameter for `extra_blocks`.
            if extra_blocks > 1 {
                for next_extra in shrink_usize_targets(extra_blocks, 1) {
                    out.push(VoprAction::Reorg {
                        depth,
                        extra_blocks: next_extra,
                    });
                }
            }
        }
        VoprAction::PowerCutReboot {
            node_id,
            drop_all_unsynced,
            keep_prefix_pct,
        } => {
            if !drop_all_unsynced || keep_prefix_pct > 0 {
                out.push(VoprAction::PowerCutReboot {
                    node_id,
                    drop_all_unsynced: true,
                    keep_prefix_pct: 0,
                });
            }
        }
        VoprAction::DeliverInvalidBlock { .. }
        | VoprAction::ByzantineAttack { .. }
        | VoprAction::PartitionNode { .. }
        | VoprAction::HealPartitions
        | VoprAction::FlushStorage { .. }
        | VoprAction::BuildCompetingPayloadsAndProve { .. }
        | VoprAction::L2ChaosStep => {}
    }
    out
}

fn shrink_usize_targets(current: usize, floor: usize) -> Vec<usize> {
    let mut targets = Vec::new();
    if current <= floor {
        return targets;
    }
    targets.push(floor);
    let mid = floor + (current - floor) / 2;
    if mid > floor && mid < current {
        targets.push(mid);
    }
    let dec = current - 1;
    if dec > floor && dec != mid {
        targets.push(dec);
    }
    targets
}
