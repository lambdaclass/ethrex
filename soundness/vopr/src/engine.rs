#![forbid(unsafe_code)]

//! Coupled 4-Domain TigerBeetle-Style VOPR Engine, Continuous Invariant Checker,
//! Planted-Bug Mutation Gate, and Fixed-Point Shrinking Failure Minimizer.
//!
//! All four fault domains run in lockstep from a single 64-bit `seed`:
//! 1. **Multi-Node L1 Consensus & Deep-Reorg Chaos** (`N = 3..=5` real `ethrex`
//!    `Blockchain`/`Store` nodes over [`FaultInjectingStorage`] configured with
//!    `set_commit_threshold_for_test(4)` so `depth > 4` reorgs genuinely trigger
//!    production `stash_accepted_block` + `reorg_apply_deep` + `Overlay::from_journal` +
//!    `DEEP_REORG_MARKER_KEY`; plus missed slots and 5 exact-error-checked invalid-block
//!    mutation classes).
//! 2. **Byzantine-Peer Sync & Convergence Chaos** (hard partitions, virtual-tick
//!    delayed/reordered peer envelopes, peer-to-peer sync via `SimulatedNetwork` with
//!    ZERO oracle block injection into nodes, and Byzantine `StalePivot`,
//!    `TruncatedHeaderChain`, and real `ethrex_trie::verify_range` `MalformedProof` attacks).
//! 3. **L2 Sequencer ↔ Simulated Chaos L1** (real `spawned-concurrency = "0.9.2"`
//!    `ChaosL1Actor`, `L1WatcherActor`, `L1CommitterActor` with virtual-time progress
//!    deadlines, unfiltered Porcupine linearizability, and complete deposit-stream checks).
//! 4. **Continuous Invariant Checker** (checked on every tick and before/after reboot
//!    catch-up against an isolated serial reference + pure-Rust `IndependentSlotModel`,
//!    `FlatStateCache::for_each_entry`, leaf-by-leaf MPT reconstruction, independent
//!    per-node `DurableCheckpoint`, and production `ethrex_storage::integrity::check_view`
//!    including active bit-flip corruption verification).

use std::collections::BTreeMap;
use std::sync::Arc;

use ethrex_blockchain::Blockchain;
use ethrex_blockchain::error::{ChainError, InvalidBlockError};
use ethrex_blockchain::flat_state_cache::FlatStateCacheBudget;
use ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg;
use ethrex_common::types::{Block, BlockHeader, Fork, compute_receipts_root_and_logs_bloom};
use ethrex_common::{Address, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_guest_program::common::ExecutionError;
use ethrex_guest_program::l1::validate_blocks_statelessly;
use ethrex_rlp::encode::RLPEncode;
use ethrex_soundness_parallel_equiv::{STORAGE_RW_ADDR, independently_reconstruct_state_root};
use ethrex_storage::Store;
use ethrex_storage::api::StorageBackend;
use ethrex_storage::api::tables::HEADERS;
use ethrex_storage::integrity::{IntegrityOptions, Location, ProblemKind, check_view};
use ethrex_trie::verify_range;

use crate::corpus::{
    ChainDagBuilder, InvalidMutation, ReferenceOracle, read_watched_accounts, read_watched_storage,
};
use crate::fault_storage::{FaultInjectingStorage, PowerCutMode, ReadBitflipRule};
use crate::l2_sim::{CommitterFaultConfig, L2ChaosCluster, L2SimReport, L2Violation};
use crate::network::{ByzantinePayload, NetMessage, SimulatedNetwork};
use crate::rng::{SwarmConfig, VoprRng};

/// Small commit threshold installed via `Store::set_commit_threshold_for_test` so trie
/// layers actually commit to disk every 4 blocks and `depth > 4` reorgs exercise real
/// production `reorg_apply_deep` + `Overlay::from_journal` + `DEEP_REORG_MARKER_KEY`!
pub const VOPR_COMMIT_THRESHOLD: usize = 4;

/// The 5 realistic planted bugs used by the automated mutation gate.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum PlantedBug {
    /// Publishes the reorged canonical head cleanly while leaving a stale losing-branch
    /// storage slot resident in `FlatStateCache`.
    SkippedReorgRollback,
    /// `PayloadAdmissionAdapter` misclassifies `InvalidBlockError::ReceiptsRootMismatch`
    /// as `PayloadVerdict::Valid`.
    AcceptInvalidReceiptsRoot,
    /// Loses a verified already-fsynced durable canonical header during a power cut.
    DropDurableWriteOnPowerCut,
    /// Honest peer pivot validator omits height/ancestry validation and switches the
    /// node's real canonical head onto a Byzantine peer's stale orphaned pivot.
    AcceptByzantineStalePivot,
    /// L2 committer double-commits an already-committed batch upon an ACTUAL L1 reorg.
    L2DoubleCommitOnL1Reorg,
}

impl PlantedBug {
    pub const ALL: [Self; 5] = [
        Self::SkippedReorgRollback,
        Self::AcceptInvalidReceiptsRoot,
        Self::DropDurableWriteOnPowerCut,
        Self::AcceptByzantineStalePivot,
        Self::L2DoubleCommitOnL1Reorg,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::SkippedReorgRollback => "skipped-reorg-rollback",
            Self::AcceptInvalidReceiptsRoot => "accept-invalid-receipts-root",
            Self::DropDurableWriteOnPowerCut => "drop-durable-write-on-power-cut",
            Self::AcceptByzantineStalePivot => "accept-byzantine-stale-pivot",
            Self::L2DoubleCommitOnL1Reorg => "l2-double-commit-on-l1-reorg",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s {
            "skipped-reorg-rollback" => Some(Self::SkippedReorgRollback),
            "accept-invalid-receipts-root" => Some(Self::AcceptInvalidReceiptsRoot),
            "drop-durable-write-on-power-cut" => Some(Self::DropDurableWriteOnPowerCut),
            "accept-byzantine-stale-pivot" => Some(Self::AcceptByzantineStalePivot),
            "l2-double-commit-on-l1-reorg" => Some(Self::L2DoubleCommitOnL1Reorg),
            _ => None,
        }
    }
}

/// Byzantine peer attack flavor selected on a VOPR tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ByzantineAttackKind {
    StalePivot,
    TruncatedHeaderChain,
    MalformedProof,
}

/// Deterministic replayable event in a VOPR action tape (enables fixed-point shrinking!).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum VoprAction {
    ExtendCanonical {
        count: usize,
        slot_skip_seconds: u64,
    },
    Reorg {
        depth: usize,
        extra_blocks: usize,
    },
    DeliverInvalidBlock {
        mutation: InvalidMutation,
    },
    ByzantineAttack {
        peer_id: usize,
        kind: ByzantineAttackKind,
        target_node: usize,
    },
    PartitionNode {
        node_id: usize,
    },
    HealPartitions,
    FlushStorage {
        node_id: usize,
    },
    PowerCutReboot {
        node_id: usize,
        drop_all_unsynced: bool,
        keep_prefix_pct: u8,
    },
    /// Builds TWO competing payloads off the live canonical tip on `builder_node`, verifies
    /// competing-payload isolation + mempool admission rejection & future-nonce retention +
    /// `build_payload ≡ import` parity, imports the winner across the cluster, generates a real
    /// `ExecutionWitness`, and validates it through production `ethrex_guest_program::validate_blocks_statelessly`!
    BuildCompetingPayloadsAndProve {
        builder_node: usize,
    },
    L2ChaosStep,
}

impl VoprAction {
    /// Returns `true` when this action injects an adversarial fault, partition, reorg,
    /// crash/reboot, or L2 chaos transition (as opposed to normal chain extension,
    /// storage flushing, partition healing, or normal payload building).
    pub fn is_fault_injection(&self) -> bool {
        matches!(
            self,
            Self::Reorg { .. }
                | Self::DeliverInvalidBlock { .. }
                | Self::ByzantineAttack { .. }
                | Self::PartitionNode { .. }
                | Self::PowerCutReboot { .. }
                | Self::L2ChaosStep
        )
    }
}

/// 4-stage FoundationDB/Antithesis-style `sometimes!()` reachability counters for a named
/// fault/proving domain: separates *attempted* from *entered*, *completed*, and
/// *independently verified* so silent skips cannot masquerade as coverage.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CoverageStage {
    pub attempted: u64,
    pub entered: u64,
    pub completed: u64,
    pub independently_verified: u64,
}

impl CoverageStage {
    pub fn merge(&mut self, other: &Self) {
        self.attempted += other.attempted;
        self.entered += other.entered;
        self.completed += other.completed;
        self.independently_verified += other.independently_verified;
    }
}

/// Named `sometimes!()` coverage registry tracking 4-stage reachability across every VOPR domain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SometimesCoverageRegistry {
    pub entries: BTreeMap<&'static str, CoverageStage>,
}

impl SometimesCoverageRegistry {
    /// Required sweep-level `sometimes!()` invariants that MUST reach `independently_verified > 0`
    /// across any multi-seed CI sweep (`count >= 10`).
    pub const REQUIRED_SWEEP_LABELS: [&'static str; 12] = [
        "shallow_reorg",
        "deep_reorg",
        "stashed_branch_deep_reorg",
        "invalid_block_rejection",
        "byzantine_stale_pivot",
        "byzantine_truncated_chain",
        "byzantine_malformed_proof",
        "peer_sync_and_partition_heal",
        "power_cut_drop_all",
        "power_cut_partial_wal",
        "competing_build_payload_and_witness",
        "post_reorg_witness_proving",
    ];

    pub fn record_attempted(&mut self, label: &'static str) {
        self.entries.entry(label).or_default().attempted += 1;
    }

    pub fn record_entered(&mut self, label: &'static str) {
        self.entries.entry(label).or_default().entered += 1;
    }

    pub fn record_completed(&mut self, label: &'static str) {
        self.entries.entry(label).or_default().completed += 1;
    }

    pub fn record_verified(&mut self, label: &'static str) {
        self.entries
            .entry(label)
            .or_default()
            .independently_verified += 1;
    }

    pub fn merge(&mut self, other: &Self) {
        for (&label, stage) in &other.entries {
            self.entries.entry(label).or_default().merge(stage);
        }
    }

    /// Asserts every required sweep-level `sometimes!()` domain achieved
    /// `attempted > 0 && entered > 0 && completed > 0 && independently_verified > 0`.
    pub fn assert_sweep_sometimes_reached(&self) -> Result<(), String> {
        let mut unreached = Vec::new();
        for label in Self::REQUIRED_SWEEP_LABELS {
            let st = self.entries.get(label).copied().unwrap_or_default();
            if st.attempted == 0
                || st.entered == 0
                || st.completed == 0
                || st.independently_verified == 0
            {
                unreached.push(format!(
                    "{label}(att={},ent={},cmp={},ver={})",
                    st.attempted, st.entered, st.completed, st.independently_verified
                ));
            }
        }
        if !unreached.is_empty() {
            return Err(format!(
                "sometimes!() reachability gate FAILED — unreached domains: {}",
                unreached.join(", ")
            ));
        }
        Ok(())
    }
}

/// Structured failure fingerprint preserved by the fixed-point shrinking minimizer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViolationSignature {
    pub kind_tag: &'static str,
    pub reason: &'static str,
    pub node_id: Option<usize>,
    pub mutation: Option<InvalidMutation>,
}

/// Structured invariant violation codes surfaced by the Continuous Invariant Checker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvariantViolation {
    OracleStateMismatch {
        tick: u64,
        node_id: usize,
        reason: &'static str,
        detail: String,
    },
    FlatStateCacheMismatch {
        tick: u64,
        node_id: usize,
        detail: String,
    },
    HonestNodeDivergence {
        tick: u64,
        node_a: usize,
        node_b: usize,
        detail: String,
    },
    InvalidBlockAccepted {
        tick: u64,
        node_id: usize,
        mutation: InvalidMutation,
        block_hash: H256,
    },
    UnexpectedValidationError {
        tick: u64,
        node_id: usize,
        mutation: InvalidMutation,
        error: String,
    },
    ByzantinePayloadAccepted {
        tick: u64,
        node_id: usize,
        detail: String,
    },
    DurableCheckpointLost {
        tick: u64,
        node_id: usize,
        expected_durable_height: u64,
        recovered_height: u64,
        detail: String,
    },
    RebootRecoveryFailed {
        tick: u64,
        node_id: usize,
        detail: String,
    },
    PostRebootIntegrityFailure {
        tick: u64,
        node_id: usize,
        problems: u64,
        detail: String,
    },
    BitflipNotDetected {
        tick: u64,
        node_id: usize,
        detail: String,
    },
    WitnessProvingFailure {
        tick: u64,
        node_id: usize,
        detail: String,
    },
    L2Violation {
        tick: u64,
        violation: L2Violation,
    },
    HarnessError(String),
}

impl InvariantViolation {
    pub fn kind_tag(&self) -> &'static str {
        match self {
            Self::OracleStateMismatch { .. } => "OracleStateMismatch",
            Self::FlatStateCacheMismatch { .. } => "FlatStateCacheMismatch",
            Self::HonestNodeDivergence { .. } => "HonestNodeDivergence",
            Self::InvalidBlockAccepted { .. } => "InvalidBlockAccepted",
            Self::UnexpectedValidationError { .. } => "UnexpectedValidationError",
            Self::ByzantinePayloadAccepted { .. } => "ByzantinePayloadAccepted",
            Self::DurableCheckpointLost { .. } => "DurableCheckpointLost",
            Self::RebootRecoveryFailed { .. } => "RebootRecoveryFailed",
            Self::PostRebootIntegrityFailure { .. } => "PostRebootIntegrityFailure",
            Self::BitflipNotDetected { .. } => "BitflipNotDetected",
            Self::WitnessProvingFailure { .. } => "WitnessProvingFailure",
            Self::L2Violation { violation, .. } => match violation {
                L2Violation::DoubleCommit { .. } => "L2DoubleCommit",
                L2Violation::SkippedDeposit { .. } => "L2SkippedDeposit",
                L2Violation::DuplicateDeposit { .. } => "L2DuplicateDeposit",
                L2Violation::DepositBatchStreamMismatch { .. } => "L2DepositBatchStreamMismatch",
                L2Violation::StateRootChainBroken { .. } => "L2StateRootChainBroken",
                L2Violation::UnsettledWork { .. } => "L2UnsettledWork",
                L2Violation::NonContiguousBatches { .. } => "L2NonContiguousBatches",
                L2Violation::LinearizabilityViolation { .. } => "L2LinearizabilityViolation",
                L2Violation::L1FinalityReorgDetected { .. } => "L2L1FinalityReorgDetected",
                L2Violation::ActorWatchdogStall { .. } => "L2ActorWatchdogStall",
                L2Violation::ActorError(_) => "L2ActorError",
            },
            Self::HarnessError(_) => "HarnessError",
        }
    }

    pub fn signature(&self) -> ViolationSignature {
        match self {
            Self::OracleStateMismatch {
                node_id, reason, ..
            } => ViolationSignature {
                kind_tag: self.kind_tag(),
                reason,
                node_id: Some(*node_id),
                mutation: None,
            },
            Self::FlatStateCacheMismatch { node_id, .. }
            | Self::ByzantinePayloadAccepted { node_id, .. }
            | Self::DurableCheckpointLost { node_id, .. }
            | Self::RebootRecoveryFailed { node_id, .. }
            | Self::PostRebootIntegrityFailure { node_id, .. }
            | Self::BitflipNotDetected { node_id, .. }
            | Self::WitnessProvingFailure { node_id, .. } => ViolationSignature {
                kind_tag: self.kind_tag(),
                reason: "",
                node_id: Some(*node_id),
                mutation: None,
            },
            Self::InvalidBlockAccepted {
                node_id, mutation, ..
            }
            | Self::UnexpectedValidationError {
                node_id, mutation, ..
            } => ViolationSignature {
                kind_tag: self.kind_tag(),
                reason: "",
                node_id: Some(*node_id),
                mutation: Some(*mutation),
            },
            Self::HonestNodeDivergence { node_a, .. } => ViolationSignature {
                kind_tag: self.kind_tag(),
                reason: "",
                node_id: Some(*node_a),
                mutation: None,
            },
            Self::L2Violation { .. } => ViolationSignature {
                kind_tag: self.kind_tag(),
                reason: "",
                node_id: None,
                mutation: None,
            },
            Self::HarnessError(msg) => {
                let reason = if msg.contains("FCU") {
                    "fcu"
                } else if msg.contains("competing") {
                    "competing_build"
                } else if msg.contains("add_block_pipeline") {
                    "import"
                } else {
                    "other"
                };
                ViolationSignature {
                    kind_tag: self.kind_tag(),
                    reason,
                    node_id: None,
                    mutation: None,
                }
            }
        }
    }
}

impl std::fmt::Display for InvariantViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OracleStateMismatch {
                tick,
                node_id,
                reason,
                detail,
            } => write!(
                f,
                "[tick {tick}] node {node_id} oracle mismatch ({reason}): {detail}"
            ),
            Self::FlatStateCacheMismatch {
                tick,
                node_id,
                detail,
            } => write!(
                f,
                "[tick {tick}] node {node_id} FlatStateCache mismatch: {detail}"
            ),
            Self::HonestNodeDivergence {
                tick,
                node_a,
                node_b,
                detail,
            } => write!(
                f,
                "[tick {tick}] honest nodes {node_a} vs {node_b} diverged: {detail}"
            ),
            Self::InvalidBlockAccepted {
                tick,
                node_id,
                mutation,
                block_hash,
            } => write!(
                f,
                "[tick {tick}] node {node_id} ACCEPTED invalid block ({mutation:?}, {block_hash:#x})"
            ),
            Self::UnexpectedValidationError {
                tick,
                node_id,
                mutation,
                error,
            } => write!(
                f,
                "[tick {tick}] node {node_id} unexpected error for invalid mutation {mutation:?}: {error}"
            ),
            Self::ByzantinePayloadAccepted {
                tick,
                node_id,
                detail,
            } => write!(
                f,
                "[tick {tick}] node {node_id} ACCEPTED Byzantine payload: {detail}"
            ),
            Self::DurableCheckpointLost {
                tick,
                node_id,
                expected_durable_height,
                recovered_height,
                detail,
            } => write!(
                f,
                "[tick {tick}] node {node_id} lost durable checkpoint (expected >= {expected_durable_height}, recovered {recovered_height}): {detail}"
            ),
            Self::RebootRecoveryFailed {
                tick,
                node_id,
                detail,
            } => write!(
                f,
                "[tick {tick}] node {node_id} reboot recovery failed: {detail}"
            ),
            Self::PostRebootIntegrityFailure {
                tick,
                node_id,
                problems,
                detail,
            } => write!(
                f,
                "[tick {tick}] node {node_id} post-reboot integrity reported {problems} problems: {detail}"
            ),
            Self::BitflipNotDetected {
                tick,
                node_id,
                detail,
            } => write!(
                f,
                "[tick {tick}] node {node_id} failed to detect injected read bit-flip: {detail}"
            ),
            Self::WitnessProvingFailure {
                tick,
                node_id,
                detail,
            } => write!(
                f,
                "[tick {tick}] node {node_id} stateless witness proving failed: {detail}"
            ),
            Self::L2Violation { tick, violation } => {
                write!(f, "[tick {tick}] L2 invariant violated: {violation}")
            }
            Self::HarnessError(msg) => write!(f, "VOPR harness error: {msg}"),
        }
    }
}

/// Cumulative statistics produced by a completed VOPR run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VoprStats {
    pub steps_executed: usize,
    pub valid_blocks_built: u64,
    pub shallow_reorgs: u64,
    pub deep_reorgs: u64,
    /// Reorgs where at least one branch block was stashed via `stash_accepted_block`
    /// because its parent state was not directly extendable.
    pub stashed_branch_reorgs: u64,
    /// Reorgs where `store.highest_state_history_block_number()` exceeded `fork_anchor_height`
    /// BEFORE fork-choice update, genuinely triggering journal-overlay deep reorg replay!
    pub journal_overlay_reorgs: u64,
    pub max_reorg_depth_observed: usize,
    pub missed_slots: u64,
    /// Consistent per-node units: every `(node, invalid_block)` check and exact-error rejection.
    pub invalid_node_checks: u64,
    pub invalid_node_rejections: u64,
    pub byzantine_attacks_delivered: u64,
    pub byzantine_attacks_rejected: u64,
    pub peer_sync_batches_delivered: u64,
    pub power_cut_reboots: u64,
    pub volatile_batches_dropped: u64,
    pub durable_batches_kept_total: u64,
    pub integrity_checks_passed: u64,
    pub bitflip_probes_caught: u64,
    pub flat_cache_checks_passed: u64,
    pub flat_cache_unpopulated: u64,
    pub mpt_reconstructions_verified: u64,
    pub competing_payloads_built: u64,
    pub stateless_witnesses_verified: u64,
    pub post_reorg_witnesses_verified: u64,
    pub partitions_triggered: u64,
    pub partitions_healed: u64,
    pub l2_report: L2SimReport,
    pub coverage: SometimesCoverageRegistry,
}

impl VoprStats {
    /// Deterministically accumulates `other` into `self`.
    pub fn merge(&mut self, other: &Self) {
        self.steps_executed += other.steps_executed;
        self.valid_blocks_built += other.valid_blocks_built;
        self.shallow_reorgs += other.shallow_reorgs;
        self.deep_reorgs += other.deep_reorgs;
        self.stashed_branch_reorgs += other.stashed_branch_reorgs;
        self.journal_overlay_reorgs += other.journal_overlay_reorgs;
        self.max_reorg_depth_observed = self
            .max_reorg_depth_observed
            .max(other.max_reorg_depth_observed);
        self.missed_slots += other.missed_slots;
        self.invalid_node_checks += other.invalid_node_checks;
        self.invalid_node_rejections += other.invalid_node_rejections;
        self.byzantine_attacks_delivered += other.byzantine_attacks_delivered;
        self.byzantine_attacks_rejected += other.byzantine_attacks_rejected;
        self.peer_sync_batches_delivered += other.peer_sync_batches_delivered;
        self.power_cut_reboots += other.power_cut_reboots;
        self.volatile_batches_dropped += other.volatile_batches_dropped;
        self.durable_batches_kept_total += other.durable_batches_kept_total;
        self.integrity_checks_passed += other.integrity_checks_passed;
        self.bitflip_probes_caught += other.bitflip_probes_caught;
        self.flat_cache_checks_passed += other.flat_cache_checks_passed;
        self.flat_cache_unpopulated += other.flat_cache_unpopulated;
        self.mpt_reconstructions_verified += other.mpt_reconstructions_verified;
        self.competing_payloads_built += other.competing_payloads_built;
        self.stateless_witnesses_verified += other.stateless_witnesses_verified;
        self.post_reorg_witnesses_verified += other.post_reorg_witnesses_verified;
        self.partitions_triggered += other.partitions_triggered;
        self.partitions_healed += other.partitions_healed;
        self.coverage.merge(&other.coverage);
        self.l2_report.steps_run += other.l2_report.steps_run;
        self.l2_report.confirmed_deposits_consumed += other.l2_report.confirmed_deposits_consumed;
        self.l2_report.canonical_batches_committed += other.l2_report.canonical_batches_committed;
        self.l2_report.l1_reorgs += other.l2_report.l1_reorgs;
        self.l2_report.l1_gas_spikes += other.l2_report.l1_gas_spikes;
        self.l2_report.l1_dropped_txs += other.l2_report.l1_dropped_txs;
        self.l2_report.l1_stale_rpc_reads += other.l2_report.l1_stale_rpc_reads;
        self.l2_report.watchdog_checks_passed += other.l2_report.watchdog_checks_passed;
        self.l2_report.linearizability_ops_checked += other.l2_report.linearizability_ops_checked;
        self.l2_report.overlapping_ledger_pairs += other.l2_report.overlapping_ledger_pairs;
        self.l2_report.overlapping_write_pairs += other.l2_report.overlapping_write_pairs;
        self.l2_report
            .observer_heights
            .extend_from_slice(&other.l2_report.observer_heights);
        let mut digest_buf = [0u8; 64];
        digest_buf[..32].copy_from_slice(self.l2_report.state_digest.as_bytes());
        digest_buf[32..].copy_from_slice(other.l2_report.state_digest.as_bytes());
        self.l2_report.state_digest = ethrex_common::utils::keccak(digest_buf);
    }
}

/// Successful VOPR execution report with canonical determinism digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoprReport {
    pub seed: u64,
    pub config: SwarmConfig,
    pub final_canonical_height: u64,
    pub final_canonical_hash: H256,
    pub final_state_root: H256,
    pub run_digest: H256,
    pub stats: VoprStats,
}

/// Output of the deterministic multi-pass delta-minimization failure shrinker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinimizedFailure {
    pub seed: u64,
    pub config: SwarmConfig,
    pub original_steps: usize,
    pub original_action_count: usize,
    pub original_fault_count: usize,
    pub minimized_fault_count: usize,
    pub shrink_evaluations: usize,
    pub minimized_actions: Vec<VoprAction>,
    pub violation: InvariantViolation,
}

/// Independent per-node durable checkpoint recorded ONLY when `backend.flush()` completes!
#[derive(Debug, Clone)]
struct DurableCheckpoint {
    height: u64,
    canonical_hashes: BTreeMap<u64, H256>,
}

/// Admission verdict returned by `PayloadAdmissionAdapter` (modeling `classify_execution`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum PayloadVerdict {
    Valid,
    InvalidExpected,
    UnexpectedError(String),
}

/// One real honest `ethrex` node inside the VOPR cluster.
struct HonestNode {
    id: usize,
    backend: Arc<FaultInjectingStorage>,
    store: Store,
    chain: Blockchain,
    genesis_hash: H256,
    durable: DurableCheckpoint,
    /// Exact persisted canonical chain after each logical volatile WAL frame (1-to-1 with
    /// `backend.volatile_batches`), enabling exact independent verification of partial-WAL
    /// `KeepVolatilePrefix(k)` crash recovery!
    volatile_checkpoints: Vec<DurableCheckpoint>,
}

impl HonestNode {
    async fn boot_fresh(
        id: usize,
        genesis: &ethrex_common::types::Genesis,
    ) -> Result<Self, InvariantViolation> {
        let backend =
            Arc::new(FaultInjectingStorage::open().map_err(|e| {
                InvariantViolation::HarnessError(format!("open backend {id}: {e}"))
            })?);
        let mut store = Store::from_backend_for_test(
            Arc::clone(&backend) as Arc<dyn StorageBackend>,
            format!("vopr_node_{id}.db"),
        )
        .map_err(|e| InvariantViolation::HarnessError(format!("from_backend {id}: {e}")))?;
        store
            .set_commit_threshold_for_test(VOPR_COMMIT_THRESHOLD)
            .map_err(|e| {
                InvariantViolation::HarnessError(format!("set_commit_threshold {id}: {e}"))
            })?;
        store
            .add_initial_state(genesis.clone())
            .await
            .map_err(|e| InvariantViolation::HarnessError(format!("init genesis {id}: {e}")))?;
        store
            .wait_for_persistence_idle()
            .await
            .map_err(|e| InvariantViolation::HarnessError(format!("wait genesis {id}: {e}")))?;
        ensure_flatkeyvalue_ready(&store, 0, id).await?;
        backend
            .flush()
            .map_err(|e| InvariantViolation::HarnessError(format!("flush genesis {id}: {e}")))?;

        let genesis_hash = store
            .get_block_header(0)
            .map_err(|e| InvariantViolation::HarnessError(format!("read genesis {id}: {e}")))?
            .ok_or_else(|| InvariantViolation::HarnessError(format!("genesis missing on {id}")))?
            .hash();

        let mut canonical_hashes = BTreeMap::new();
        canonical_hashes.insert(0, genesis_hash);

        let chain = Blockchain::default_with_store(store.clone()).with_flat_state_cache(
            FlatStateCacheBudget {
                slot_bytes: 4 << 20,
                account_bytes: 4 << 20,
            },
        );
        Ok(Self {
            id,
            backend,
            store,
            chain,
            genesis_hash,
            durable: DurableCheckpoint {
                height: 0,
                canonical_hashes,
            },
            volatile_checkpoints: Vec::new(),
        })
    }

    /// Snapshots this node's exact persisted canonical chain directly from the underlying
    /// backend KV tables (`CHAIN_DATA`, `CANONICAL_BLOCK_HASHES`), bypassing `Store` caches!
    fn snapshot_persisted_checkpoint(
        &self,
        tick: u64,
    ) -> Result<DurableCheckpoint, InvariantViolation> {
        let snap = self.backend.read_persisted_canonical_chain().map_err(|e| {
            InvariantViolation::HarnessError(format!(
                "[tick {tick}] node {} read_persisted_canonical_chain: {e}",
                self.id
            ))
        })?;
        let height = snap.latest_block_number.unwrap_or(0);
        Ok(DurableCheckpoint {
            height,
            canonical_hashes: snap.canonical_hashes,
        })
    }

    /// Drains async persistence, coalesces any newly written volatile batches since the last
    /// recorded checkpoint into ONE deterministic OS-scheduler-independent WAL frame, and
    /// records its exact persisted canonical chain snapshot 1-to-1 in `self.volatile_checkpoints`!
    async fn finalize_wal_frame(&mut self, tick: u64) -> Result<(), InvariantViolation> {
        self.store.wait_for_persistence_idle().await.map_err(|e| {
            InvariantViolation::HarnessError(format!(
                "[tick {tick}] node {} wait_for_persistence_idle: {e}",
                self.id
            ))
        })?;
        let base_len = self.volatile_checkpoints.len();
        if self.backend.coalesce_volatile_since(base_len) {
            let ckpt = self.snapshot_persisted_checkpoint(tick)?;
            self.volatile_checkpoints.push(ckpt);
        }
        Ok(())
    }

    /// Durably flushes the node's storage backend (`fsync`) and snapshots its exact
    /// durable canonical chain into the independent [`DurableCheckpoint`].
    async fn flush_durable(&mut self, tick: u64) -> Result<(), InvariantViolation> {
        self.finalize_wal_frame(tick).await?;
        self.backend.flush().map_err(|e| {
            InvariantViolation::HarnessError(format!("[tick {tick}] node {} flush: {e}", self.id))
        })?;
        self.durable = self.snapshot_persisted_checkpoint(tick)?;
        self.volatile_checkpoints.clear();
        Ok(())
    }

    /// Exports this honest node's canonical chain `1..=latest` directly from its own
    /// real `Store` so lagging/partitioned/rebooted peers can sync strictly via P2P
    /// (NEVER touching `ReferenceOracle`!).
    async fn export_canonical_lineage(
        &self,
        tick: u64,
    ) -> Result<(H256, Vec<Block>), InvariantViolation> {
        let latest = self.store.get_latest_block_number().map_err(|e| {
            InvariantViolation::HarnessError(format!("[tick {tick}] peer {} latest: {e}", self.id))
        })?;
        let tip_hash = self
            .store
            .get_canonical_block_hash_sync(latest)
            .map_err(|e| {
                InvariantViolation::HarnessError(format!(
                    "[tick {tick}] peer {} tip hash: {e}",
                    self.id
                ))
            })?
            .unwrap_or(self.genesis_hash);
        let mut blocks = Vec::with_capacity(latest as usize);
        for h in 1..=latest {
            let mut blk = self
                .store
                .get_block_by_number(h)
                .await
                .map_err(|e| {
                    InvariantViolation::HarnessError(format!(
                        "[tick {tick}] peer {} get_block_by_number({h}): {e}",
                        self.id
                    ))
                })?
                .ok_or_else(|| {
                    InvariantViolation::HarnessError(format!(
                        "[tick {tick}] peer {} missing canonical block {h}",
                        self.id
                    ))
                })?;
            ethrex_common::types::normalize_legacy_withdrawals(&blk.header, &mut blk.body);
            blocks.push(blk);
        }
        Ok((tip_hash, blocks))
    }

    /// Imports or stashes a valid block onto this node:
    /// - Checks `is_block_validated` + `has_state_root` + header presence (never confusing
    ///   shared state roots with validated blocks!).
    /// - If the parent state is currently extendable (`can_extend_state_root`), executes
    ///   immediately via production `add_block_pipeline` (preserving `VOPR_COMMIT_THRESHOLD`).
    /// - If the parent block exists on disk/store but its state was evicted past
    ///   `VOPR_COMMIT_THRESHOLD`, stashes via production `store.stash_accepted_block(block)`
    ///   so `apply_fork_choice_with_deep_reorg` runs real `reorg_apply_deep`!
    async fn import_or_stash_valid_block(
        &self,
        block: &Block,
        tick: u64,
    ) -> Result<bool, InvariantViolation> {
        let block_hash = block.hash();
        // If this exact block is already part of our canonical chain (even if its
        // historical state root was committed/evicted past `VOPR_COMMIT_THRESHOLD`),
        // NEVER re-stash it as an unvalidated ACCEPTED block!
        if self
            .store
            .get_canonical_block_hash_sync(block.header.number)
            .map_err(|e| {
                InvariantViolation::HarnessError(format!(
                    "[tick {tick}] node {} get_canonical_block_hash_sync({}): {e}",
                    self.id, block.header.number
                ))
            })?
            == Some(block_hash)
        {
            return Ok(false);
        }

        let header_present = self
            .store
            .get_block_header_by_hash(block_hash)
            .map_err(|e| {
                InvariantViolation::HarnessError(format!(
                    "[tick {tick}] node {} get_block_header_by_hash: {e}",
                    self.id
                ))
            })?
            .is_some();
        let state_present = self
            .store
            .has_state_root(block.header.state_root)
            .map_err(|e| {
                InvariantViolation::HarnessError(format!(
                    "[tick {tick}] node {} has_state_root: {e}",
                    self.id
                ))
            })?;
        let validated = self
            .store
            .is_block_validated(block.header.number, block_hash, block.header.state_root)
            .map_err(|e| {
                InvariantViolation::HarnessError(format!(
                    "[tick {tick}] node {} is_block_validated: {e}",
                    self.id
                ))
            })?;
        if header_present && state_present && validated {
            return Ok(false);
        }

        let parent_can_extend = match self
            .store
            .get_block_header_by_hash(block.header.parent_hash)
            .map_err(|e| {
                InvariantViolation::HarnessError(format!(
                    "[tick {tick}] node {} parent header lookup: {e}",
                    self.id
                ))
            })? {
            Some(parent_hdr) => {
                self.store
                    .can_extend_state_root(parent_hdr.state_root)
                    .map_err(|e| {
                        InvariantViolation::HarnessError(format!(
                            "[tick {tick}] node {} can_extend_state_root: {e}",
                            self.id
                        ))
                    })?
                    && self
                        .store
                        .is_block_validated(
                            parent_hdr.number,
                            block.header.parent_hash,
                            parent_hdr.state_root,
                        )
                        .map_err(|e| {
                            InvariantViolation::HarnessError(format!(
                                "[tick {tick}] node {} parent is_block_validated: {e}",
                                self.id
                            ))
                        })?
            }
            None => false,
        };

        if parent_can_extend {
            self.chain
                .add_block_pipeline(block.clone(), None)
                .map_err(|e| {
                    InvariantViolation::HarnessError(format!(
                        "[tick {tick}] node {} add_block_pipeline({}): {e}",
                        self.id, block.header.number
                    ))
                })?;
            self.store.wait_for_persistence_idle().await.map_err(|e| {
                InvariantViolation::HarnessError(format!(
                    "[tick {tick}] node {} wait_for_persistence_idle: {e}",
                    self.id
                ))
            })?;
            Ok(false)
        } else {
            // Parent state is below the disk commit threshold -> stash ACCEPTED so
            // `apply_fork_choice_with_deep_reorg` exercises real production `reorg_apply_deep`!
            self.store
                .stash_accepted_block(block.clone())
                .await
                .map_err(|e| {
                    InvariantViolation::HarnessError(format!(
                        "[tick {tick}] node {} stash_accepted_block({}): {e}",
                        self.id, block.header.number
                    ))
                })?;
            Ok(true)
        }
    }

    /// Production-style payload admission adapter (`classify_execution` model) checking
    /// exact expected `InvalidBlockError` variants.
    fn admit_invalid_payload(
        &self,
        block: Block,
        mutation: InvalidMutation,
        buggy_swallow_receipts_root: bool,
    ) -> PayloadVerdict {
        match self.chain.add_block_pipeline(block, None) {
            Ok(()) => PayloadVerdict::Valid,
            Err(ChainError::InvalidBlock(InvalidBlockError::ReceiptsRootMismatch))
                if buggy_swallow_receipts_root =>
            {
                // Realistic planted bug: Engine API match arm accidentally treats
                // `ReceiptsRootMismatch` as valid instead of rejecting!
                PayloadVerdict::Valid
            }
            Err(err) if mutation.matches_expected_error(&err) => PayloadVerdict::InvalidExpected,
            Err(other) => PayloadVerdict::UnexpectedError(other.to_string()),
        }
    }

    /// Real peer pivot validation: verifies a peer's announced pivot `(block, claimed_height)`
    /// against local canonical height & parent ancestry.
    ///
    /// When `buggy_accept_stale == true` (`PlantedBug::AcceptByzantineStalePivot`), omits the
    /// height/canonicality check, genuinely imports/stashes and applies
    /// `apply_fork_choice_with_deep_reorg` to the stale pivot on this node's real `Store`,
    /// propagates errors, and returns `Ok(true)` ONLY if the node's real canonical head
    /// actually switched to `stale_block` (NEVER returning a synthetic unconditional `true`!).
    async fn handle_byzantine_stale_pivot(
        &self,
        stale_block: &Block,
        claimed_tip_height: u64,
        buggy_accept_stale: bool,
        tick: u64,
    ) -> Result<bool, InvariantViolation> {
        let local_tip = self.store.get_latest_block_number().unwrap_or(0);
        let pre_head_hash = self
            .store
            .get_canonical_block_hash_sync(local_tip)
            .ok()
            .flatten();
        let stale_hash = stale_block.hash();

        if buggy_accept_stale {
            if stale_hash == self.genesis_hash {
                return Ok(false);
            }
            // Buggy peer-sync handler: omits height/canonicality checks, imports or stashes
            // the peer's competing stale block, and genuinely switches fork-choice onto it!
            let _ = self.import_or_stash_valid_block(stale_block, tick).await?;
            apply_fork_choice_with_deep_reorg(
                &self.chain,
                stale_hash,
                self.genesis_hash,
                self.genesis_hash,
            )
            .await
            .map_err(|e| {
                InvariantViolation::HarnessError(format!(
                    "[tick {tick}] node {} buggy stale-pivot FCU({stale_hash:#x}): {e}",
                    self.id
                ))
            })?;
            self.store.wait_for_persistence_idle().await.map_err(|e| {
                InvariantViolation::HarnessError(format!(
                    "[tick {tick}] node {} buggy stale-pivot wait_for_persistence_idle: {e}",
                    self.id
                ))
            })?;
            // Independently observe whether the node's real Store canonical head ACTUALLY
            // transitioned away from `(local_tip, pre_head_hash)` onto the stale pivot!
            let switched_latest = self.store.get_latest_block_number().ok();
            let switched_hash = self
                .store
                .get_canonical_block_hash_sync(stale_block.header.number)
                .ok()
                .flatten();
            let head_changed = switched_latest != Some(local_tip) || switched_hash != pre_head_hash;
            return Ok(head_changed
                && switched_latest == Some(stale_block.header.number)
                && switched_hash == Some(stale_hash));
        }

        // Honest peer-sync pivot checks:
        // 1. Announced header number must match claimed tip height.
        if stale_block.header.number != claimed_tip_height {
            return Ok(false);
        }
        // 2. Never rewind canonical head on an unsolicited peer pivot below/at local tip.
        if stale_block.header.number <= local_tip {
            return Ok(false);
        }
        // 3. Parent block must exist locally with exact height `number - 1`.
        let parent_ok = self
            .store
            .get_block_header_by_hash(stale_block.header.parent_hash)
            .ok()
            .flatten()
            .is_some_and(|p| p.number + 1 == stale_block.header.number);
        if !parent_ok {
            return Ok(false);
        }
        // 4. Even if a partitioned/delayed recipient receives a valid higher side-branch block
        //    from a peer, `add_block_pipeline` may validate/store it as a side branch, but an
        //    honest node NEVER switches canonical head without CL `forkchoiceUpdated`!
        let _ = self.chain.add_block_pipeline(stale_block.clone(), None);
        self.store.wait_for_persistence_idle().await.map_err(|e| {
            InvariantViolation::HarnessError(format!(
                "[tick {tick}] node {} honest stale-pivot wait_for_persistence_idle: {e}",
                self.id
            ))
        })?;
        let post_latest = self.store.get_latest_block_number().unwrap_or(0);
        let post_head_hash = self
            .store
            .get_canonical_block_hash_sync(post_latest)
            .ok()
            .flatten();
        // Return `true` (Byzantine pivot accepted) ONLY if canonical head actually moved!
        Ok(post_latest != local_tip || post_head_hash != pre_head_hash)
    }

    /// Reboots this node from a post-power-cut storage backend, unconditionally verifies
    /// the independent [`DurableCheckpoint`] and production `ethrex_storage::integrity::check_view`
    /// (including an active bit-flip corruption probe via `check_view` itself!), regenerates
    /// uncommitted canonical tail layers with per-block deterministic persistence draining,
    /// and returns cleanly BEFORE any peer catch-up.
    async fn power_cut_and_reboot(
        &mut self,
        tick: u64,
        genesis: &ethrex_common::types::Genesis,
        mode: &PowerCutMode,
        stats: &mut VoprStats,
    ) -> Result<(usize, usize), InvariantViolation> {
        self.finalize_wal_frame(tick).await?;
        let pre_crash_live_height = self.store.get_latest_block_number().unwrap_or(0);
        let pre_crash_vcount = self.volatile_checkpoints.len();
        if pre_crash_vcount != self.backend.volatile_batch_count() {
            return Err(InvariantViolation::HarnessError(format!(
                "[tick {tick}] node {} volatile checkpoint count {pre_crash_vcount} != WAL batch count {}",
                self.id,
                self.backend.volatile_batch_count()
            )));
        }

        // Independently derive expected surviving/dropped WAL frame counts & expected
        // recovery checkpoint BEFORE invoking `simulate_power_cut` (never trusting
        // `cut_report` to choose our oracle checkpoint!).
        let (expected_vol_kept, expected_vol_dropped) = match mode {
            PowerCutMode::DropAllUnsynced | PowerCutMode::PlantedDropDurableHeader { .. } => {
                (0usize, pre_crash_vcount)
            }
            PowerCutMode::KeepVolatilePrefix(k) => {
                let kept = (*k).min(pre_crash_vcount);
                (kept, pre_crash_vcount - kept)
            }
        };
        let expected_checkpoint = if expected_vol_kept == 0 {
            self.durable.clone()
        } else {
            self.volatile_checkpoints[expected_vol_kept - 1].clone()
        };

        let expected_durable_batches = self.backend.durable_batch_count();
        let (post_crash_backend, cut_report) =
            self.backend.simulate_power_cut(mode).map_err(|e| {
                InvariantViolation::RebootRecoveryFailed {
                    tick,
                    node_id: self.id,
                    detail: format!("simulate_power_cut: {e}"),
                }
            })?;
        if cut_report.durable_batches_kept != expected_durable_batches
            || cut_report.volatile_batches_kept != expected_vol_kept
            || cut_report.volatile_batches_dropped != expected_vol_dropped
        {
            return Err(InvariantViolation::DurableCheckpointLost {
                tick,
                node_id: self.id,
                expected_durable_height: expected_checkpoint.height,
                recovered_height: 0,
                detail: format!(
                    "simulate_power_cut report mismatch: durable_kept={}/expected {expected_durable_batches}, volatile_kept={}/expected {expected_vol_kept}, volatile_dropped={}/expected {expected_vol_dropped}",
                    cut_report.durable_batches_kept,
                    cut_report.volatile_batches_kept,
                    cut_report.volatile_batches_dropped
                ),
            });
        }
        if matches!(mode, PowerCutMode::PlantedDropDurableHeader { .. })
            && !cut_report.targeted_durable_removed
        {
            return Err(InvariantViolation::HarnessError(format!(
                "[tick {tick}] node {} PlantedDropDurableHeader failed to remove targeted header",
                self.id
            )));
        }
        stats.volatile_batches_dropped += cut_report.volatile_batches_dropped as u64;
        stats.durable_batches_kept_total += cut_report.durable_batches_kept as u64;

        let new_backend = Arc::new(post_crash_backend);

        let mut new_store = Store::from_backend_for_test(
            Arc::clone(&new_backend) as Arc<dyn StorageBackend>,
            format!("vopr_node_{}_reboot_{tick}.db", self.id),
        )
        .map_err(|e| InvariantViolation::RebootRecoveryFailed {
            tick,
            node_id: self.id,
            detail: format!("Store::from_backend_for_test after reboot: {e}"),
        })?;
        new_store
            .set_commit_threshold_for_test(VOPR_COMMIT_THRESHOLD)
            .map_err(|e| InvariantViolation::RebootRecoveryFailed {
                tick,
                node_id: self.id,
                detail: format!("set_commit_threshold_for_test after reboot: {e}"),
            })?;

        new_store
            .add_initial_state(genesis.clone())
            .await
            .map_err(|e| InvariantViolation::RebootRecoveryFailed {
                tick,
                node_id: self.id,
                detail: format!("add_initial_state / anchor_to_durable_head: {e}"),
            })?;

        let recovered_latest = new_store.get_latest_block_number().map_err(|e| {
            InvariantViolation::RebootRecoveryFailed {
                tick,
                node_id: self.id,
                detail: format!("get_latest_block_number after reboot: {e}"),
            }
        })?;

        // 1. UNCONDITIONAL production `ethrex_storage::integrity::check_view` on clean recovered backend!
        let integrity_opts = IntegrityOptions {
            trie: false,
            flat: false,
            chain: true,
            progress_interval: None,
            workers: 1,
            ..IntegrityOptions::default()
        };
        {
            let read_view = new_backend.begin_snapshot_read().map_err(|e| {
                InvariantViolation::RebootRecoveryFailed {
                    tick,
                    node_id: self.id,
                    detail: format!("begin_snapshot_read for check_view: {e}"),
                }
            })?;
            let report = check_view(read_view.as_ref(), &integrity_opts).map_err(|e| {
                InvariantViolation::RebootRecoveryFailed {
                    tick,
                    node_id: self.id,
                    detail: format!("integrity::check_view error: {e}"),
                }
            })?;
            if report.total_problems > 0 {
                let first = report
                    .problems
                    .first()
                    .map_or_else(|| "unknown problem".to_string(), |p| format!("{p:?}"));
                return Err(InvariantViolation::PostRebootIntegrityFailure {
                    tick,
                    node_id: self.id,
                    problems: report.total_problems,
                    detail: first,
                });
            }
            stats.integrity_checks_passed += 1;
        }

        // 2. UNCONDITIONAL independent checkpoint verification for BOTH `DropAllUnsynced`
        //    AND partial-WAL `KeepVolatilePrefix(k)` recovery (ZERO mutant-specific logic!):
        //    - `expected_checkpoint` is derived independently from `self.durable` (when k == 0)
        //      or `self.volatile_checkpoints[k - 1]` (exact persisted state after the k-th WAL
        //      frame), so a broken recovery that silently rewinds below the durable checkpoint
        //      or below the surviving WAL prefix is ALWAYS caught!
        //    - Every durable header fsynced in `self.durable` MUST also survive in `HEADERS`.
        if recovered_latest != expected_checkpoint.height {
            return Err(InvariantViolation::DurableCheckpointLost {
                tick,
                node_id: self.id,
                expected_durable_height: expected_checkpoint.height,
                recovered_height: recovered_latest,
                detail: format!(
                    "recovered height {recovered_latest} != expected checkpoint height {} (volatile_kept={})",
                    expected_checkpoint.height, cut_report.volatile_batches_kept
                ),
            });
        }
        if recovered_latest > pre_crash_live_height {
            return Err(InvariantViolation::DurableCheckpointLost {
                tick,
                node_id: self.id,
                expected_durable_height: expected_checkpoint.height,
                recovered_height: recovered_latest,
                detail: format!(
                    "recovered height {recovered_latest} exceeded pre-crash live height {pre_crash_live_height}"
                ),
            });
        }
        let persisted_post_crash = new_backend.read_persisted_canonical_chain().map_err(|e| {
            InvariantViolation::DurableCheckpointLost {
                tick,
                node_id: self.id,
                expected_durable_height: expected_checkpoint.height,
                recovered_height: recovered_latest,
                detail: format!("read_persisted_canonical_chain after reboot: {e}"),
            }
        })?;
        if !persisted_post_crash.missing_or_corrupt_headers.is_empty() {
            return Err(InvariantViolation::DurableCheckpointLost {
                tick,
                node_id: self.id,
                expected_durable_height: expected_checkpoint.height,
                recovered_height: recovered_latest,
                detail: format!(
                    "persisted post-reboot canonical headers corrupt/missing: {:?}",
                    persisted_post_crash.missing_or_corrupt_headers[0]
                ),
            });
        }
        if persisted_post_crash.canonical_hashes != expected_checkpoint.canonical_hashes {
            return Err(InvariantViolation::DurableCheckpointLost {
                tick,
                node_id: self.id,
                expected_durable_height: expected_checkpoint.height,
                recovered_height: recovered_latest,
                detail: format!(
                    "complete persisted canonical map mismatch after reboot: persisted_entries={} vs expected_entries={}",
                    persisted_post_crash.canonical_hashes.len(),
                    expected_checkpoint.canonical_hashes.len()
                ),
            });
        }
        for (&exp_h, &exp_hash) in &expected_checkpoint.canonical_hashes {
            let rec_hash = new_store
                .get_canonical_block_hash_sync(exp_h)
                .map_err(|e| InvariantViolation::DurableCheckpointLost {
                    tick,
                    node_id: self.id,
                    expected_durable_height: expected_checkpoint.height,
                    recovered_height: recovered_latest,
                    detail: format!("read recovered canonical hash {exp_h}: {e}"),
                })?;
            if rec_hash != Some(exp_hash) {
                return Err(InvariantViolation::DurableCheckpointLost {
                    tick,
                    node_id: self.id,
                    expected_durable_height: expected_checkpoint.height,
                    recovered_height: recovered_latest,
                    detail: format!(
                        "recovered canonical hash mismatch at height {exp_h}: store={rec_hash:?}, expected={exp_hash:#x}"
                    ),
                });
            }
        }
        for (&dur_h, &dur_hash) in &self.durable.canonical_hashes {
            let hdr_ok = new_store
                .get_block_header_by_hash(dur_hash)
                .map_err(|e| InvariantViolation::DurableCheckpointLost {
                    tick,
                    node_id: self.id,
                    expected_durable_height: self.durable.height,
                    recovered_height: recovered_latest,
                    detail: format!("read durable header {dur_h}: {e}"),
                })?
                .is_some_and(|h| h.hash() == dur_hash);
            if !hdr_ok {
                return Err(InvariantViolation::DurableCheckpointLost {
                    tick,
                    node_id: self.id,
                    expected_durable_height: self.durable.height,
                    recovered_height: recovered_latest,
                    detail: format!(
                        "durable header missing or hash mismatch at height {dur_h} ({dur_hash:#x})"
                    ),
                });
            }
        }

        // 3. Controlled read bit-flip probe through REAL production `integrity::check_view`!
        //    Target the latest canonical tip header (`recovered_latest`) directly, verifying
        //    both `CorruptHeader` detection AND that `check_head` does NOT silently rewind
        //    `durable_head` past a corrupted tip (regression guard for VOPR-Finding-1).
        let probe_height = recovered_latest;
        if let Some(canon_hash) = new_store
            .get_canonical_block_hash_sync(probe_height)
            .map_err(|e| InvariantViolation::RebootRecoveryFailed {
                tick,
                node_id: self.id,
                detail: format!("get_canonical_block_hash_sync({probe_height}): {e}"),
            })?
        {
            let key = canon_hash.encode_to_vec();
            let orig_exists = new_backend
                .begin_read()
                .map_err(|e| InvariantViolation::RebootRecoveryFailed {
                    tick,
                    node_id: self.id,
                    detail: format!("bitflip pre-check read: {e}"),
                })?
                .get(HEADERS, &key)
                .map_err(|e| InvariantViolation::RebootRecoveryFailed {
                    tick,
                    node_id: self.id,
                    detail: format!("bitflip pre-check get: {e}"),
                })?
                .is_some();
            if !orig_exists {
                return Err(InvariantViolation::BitflipNotDetected {
                    tick,
                    node_id: self.id,
                    detail: format!(
                        "canonical header {canon_hash:#x} absent before bit-flip probe"
                    ),
                });
            }

            let (_, _, _, flips_before) = new_backend.counters();
            new_backend.set_read_bitflip(Some(ReadBitflipRule {
                table: HEADERS,
                key,
                byte_offset: 7,
                bit_mask: 0x01,
            }));
            let corrupted_view = new_backend.begin_snapshot_read().map_err(|e| {
                InvariantViolation::RebootRecoveryFailed {
                    tick,
                    node_id: self.id,
                    detail: format!("bitflip corrupted snapshot read: {e}"),
                }
            })?;
            let corrupted_report = check_view(corrupted_view.as_ref(), &integrity_opts);
            new_backend.set_read_bitflip(None);
            let (_, _, _, flips_after) = new_backend.counters();

            let detected_by_prod_checker = match corrupted_report {
                Err(_) => false,
                Ok(ref r) => {
                    r.total_problems == 1
                        && r.head.durable_head == Some(probe_height)
                        && r.problems.iter().any(|p| {
                            p.kind == ProblemKind::CorruptHeader
                                && p.location
                                    == Location::Block {
                                        number: probe_height,
                                    }
                                && p.expected == Some(canon_hash)
                        })
                }
            };
            if flips_after <= flips_before || !detected_by_prod_checker {
                return Err(InvariantViolation::BitflipNotDetected {
                    tick,
                    node_id: self.id,
                    detail: format!(
                        "production check_view did not detect armed tip header bit-flip at height {probe_height} (flips {flips_before}->{flips_after}, report={corrupted_report:?})"
                    ),
                });
            }

            // Confirm clean state once bit-flip is disarmed.
            let clean_view = new_backend.begin_snapshot_read().map_err(|e| {
                InvariantViolation::RebootRecoveryFailed {
                    tick,
                    node_id: self.id,
                    detail: format!("post-bitflip clean snapshot read: {e}"),
                }
            })?;
            let clean_report = check_view(clean_view.as_ref(), &integrity_opts).map_err(|e| {
                InvariantViolation::RebootRecoveryFailed {
                    tick,
                    node_id: self.id,
                    detail: format!("post-bitflip clean check_view: {e}"),
                }
            })?;
            if clean_report.total_problems > 0 {
                return Err(InvariantViolation::PostRebootIntegrityFailure {
                    tick,
                    node_id: self.id,
                    problems: clean_report.total_problems,
                    detail: "unexpected problems after disarming bit-flip probe".to_string(),
                });
            }
            stats.bitflip_probes_caught += 1;
        }

        // 4. Recover any interrupted deep reorg marker, finish any interrupted flat-KV
        //    generation deterministically, & regenerate canonical tail!
        ensure_flatkeyvalue_ready(&new_store, tick, self.id).await?;
        new_store.recover_interrupted_deep_reorg().map_err(|e| {
            InvariantViolation::RebootRecoveryFailed {
                tick,
                node_id: self.id,
                detail: format!("recover_interrupted_deep_reorg: {e}"),
            }
        })?;

        let new_chain = Blockchain::default_with_store(new_store.clone()).with_flat_state_cache(
            FlatStateCacheBudget {
                slot_bytes: 4 << 20,
                account_bytes: 4 << 20,
            },
        );

        let mut base = recovered_latest;
        while base > 0 {
            let hdr = new_store
                .get_block_header(base)
                .map_err(|e| InvariantViolation::RebootRecoveryFailed {
                    tick,
                    node_id: self.id,
                    detail: format!("read header {base} during regen: {e}"),
                })?
                .ok_or_else(|| InvariantViolation::RebootRecoveryFailed {
                    tick,
                    node_id: self.id,
                    detail: format!("missing canonical header {base} during regen"),
                })?;
            if new_store.has_state_root(hdr.state_root).map_err(|e| {
                InvariantViolation::RebootRecoveryFailed {
                    tick,
                    node_id: self.id,
                    detail: format!("has_state_root({base}): {e}"),
                }
            })? {
                break;
            }
            base -= 1;
        }
        // Drain persistence AFTER EACH regenerated block so WAL write-batch boundaries are
        // 100% deterministic across repeated reboots (zero OS-thread batching nondeterminism!).
        for height in (base + 1)..=recovered_latest {
            let mut blk = new_store
                .get_block_by_number(height)
                .await
                .map_err(|e| InvariantViolation::RebootRecoveryFailed {
                    tick,
                    node_id: self.id,
                    detail: format!("get_block_by_number({height}) during regen: {e}"),
                })?
                .ok_or_else(|| InvariantViolation::RebootRecoveryFailed {
                    tick,
                    node_id: self.id,
                    detail: format!("missing canonical block {height} during regen"),
                })?;
            ethrex_common::types::normalize_legacy_withdrawals(&blk.header, &mut blk.body);
            new_chain
                .add_block_pipeline_bounded(blk, None, VOPR_COMMIT_THRESHOLD)
                .map_err(|e| InvariantViolation::RebootRecoveryFailed {
                    tick,
                    node_id: self.id,
                    detail: format!("regenerate block {height}: {e}"),
                })?;
            new_store.wait_for_persistence_idle().await.map_err(|e| {
                InvariantViolation::RebootRecoveryFailed {
                    tick,
                    node_id: self.id,
                    detail: format!("wait_for_persistence_idle regen {height}: {e}"),
                }
            })?;
        }

        // Flush the newly mounted recovered image cleanly so `self.durable` reflects the exact
        // post-reboot durable state and `volatile_checkpoints` starts cleanly synchronized!
        new_backend
            .flush()
            .map_err(|e| InvariantViolation::RebootRecoveryFailed {
                tick,
                node_id: self.id,
                detail: format!("flush mounted recovered backend: {e}"),
            })?;
        let mut mounted_hashes = BTreeMap::new();
        for h in 0..=recovered_latest {
            if let Some(hash) = new_store.get_canonical_block_hash_sync(h).ok().flatten() {
                mounted_hashes.insert(h, hash);
            }
        }
        self.durable = DurableCheckpoint {
            height: recovered_latest,
            canonical_hashes: mounted_hashes,
        };
        self.volatile_checkpoints.clear();
        self.backend = new_backend;
        self.store = new_store;
        self.chain = new_chain;
        stats.power_cut_reboots += 1;
        Ok((
            cut_report.durable_batches_kept,
            cut_report.volatile_batches_kept,
        ))
    }

    /// Generates a real production `ExecutionWitness` for `block` on this node and validates it
    /// statelessly through production `ethrex_guest_program::l1::validate_blocks_statelessly`,
    /// PLUS runs a negative sensitivity probe (mutating `state_root` MUST fail!).
    async fn verify_stateless_witness_for_block(
        &self,
        block: &Block,
        tick: u64,
    ) -> Result<(), InvariantViolation> {
        let witness = self
            .chain
            .generate_witness_for_blocks(std::slice::from_ref(block))
            .await
            .map_err(|e| InvariantViolation::WitnessProvingFailure {
                tick,
                node_id: self.id,
                detail: format!(
                    "generate_witness_for_blocks(block {}, {:#x}): {e}",
                    block.header.number,
                    block.hash()
                ),
            })?;
        validate_blocks_statelessly(
            std::slice::from_ref(block),
            witness.clone(),
            Arc::new(NativeCrypto),
        )
        .map_err(|e| InvariantViolation::WitnessProvingFailure {
            tick,
            node_id: self.id,
            detail: format!(
                "validate_blocks_statelessly rejected valid block {} ({:#x}): {e}",
                block.header.number,
                block.hash()
            ),
        })?;

        // Negative sensitivity probe: clear the cloned header hash cache and flip 1 bit in
        // `state_root`; stateless validation MUST fail with exact `InvalidFinalStateTrie`!
        let mut corrupted_block = block.clone();
        corrupted_block.header.hash = Default::default();
        corrupted_block.header.state_root.0[0] ^= 0x01;
        match validate_blocks_statelessly(&[corrupted_block], witness, Arc::new(NativeCrypto)) {
            Err(ExecutionError::InvalidFinalStateTrie) => {}
            Ok(()) => {
                return Err(InvariantViolation::WitnessProvingFailure {
                    tick,
                    node_id: self.id,
                    detail: format!(
                        "validate_blocks_statelessly VACUOUSLY ACCEPTED corrupted state_root for block {}",
                        block.header.number
                    ),
                });
            }
            Err(other) => {
                return Err(InvariantViolation::WitnessProvingFailure {
                    tick,
                    node_id: self.id,
                    detail: format!(
                        "validate_blocks_statelessly returned unexpected error for corrupted state_root (expected InvalidFinalStateTrie): {other}"
                    ),
                });
            }
        }
        Ok(())
    }
}

/// Drives `Store::generate_flatkeyvalue()` to completion deterministically after
/// fresh boot or power-cut recovery so background FKV generation can never race
/// with journal-backed deep reorgs (`fork_choice.rs:807`).
async fn ensure_flatkeyvalue_ready(
    store: &Store,
    tick: u64,
    node_id: usize,
) -> Result<(), InvariantViolation> {
    if store.flatkeyvalue_fully_generated().map_err(|e| {
        InvariantViolation::RebootRecoveryFailed {
            tick,
            node_id,
            detail: format!("flatkeyvalue_fully_generated: {e}"),
        }
    })? {
        return Ok(());
    }
    store
        .generate_flatkeyvalue()
        .map_err(|e| InvariantViolation::RebootRecoveryFailed {
            tick,
            node_id,
            detail: format!("generate_flatkeyvalue: {e}"),
        })?;
    for _ in 0..2_000 {
        if store.flatkeyvalue_fully_generated().map_err(|e| {
            InvariantViolation::RebootRecoveryFailed {
                tick,
                node_id,
                detail: format!("flatkeyvalue_fully_generated poll: {e}"),
            }
        })? {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    Err(InvariantViolation::RebootRecoveryFailed {
        tick,
        node_id,
        detail: "flatkeyvalue generation did not complete within recovery budget".to_string(),
    })
}

/// Generates a deterministic action tape of length `steps` from `(seed, config)` using
/// normalized probability weights so NO fault domain can ever be starved on any seed!
pub fn generate_action_tape(seed: u64, steps: usize) -> (SwarmConfig, Vec<VoprAction>) {
    let config = SwarmConfig::from_seed(seed);
    let mut rng = VoprRng::from_seed(seed ^ 0x7a9e_0001_f00d_cafe);
    let mut actions = Vec::with_capacity(steps);

    // Normalized non-zero weights guaranteeing every fault domain stays reachable for ALL seeds!
    let w_reorg = u64::from(config.reorg_prob_pct).max(10);
    let w_invalid = u64::from(config.invalid_block_prob_pct).max(10);
    let w_byz = u64::from(config.byzantine_attack_prob_pct).max(10);
    let w_crash = u64::from(config.crash_prob_pct).max(10);
    let w_part = u64::from(config.partition_prob_pct).max(8);
    let w_flush = 12u64;
    let w_compete = 14u64;
    let w_extend = 30u64;
    let total_w = w_reorg + w_invalid + w_byz + w_crash + w_part + w_flush + w_compete + w_extend;

    for step_idx in 0..steps {
        if step_idx < 3 {
            actions.push(VoprAction::ExtendCanonical {
                count: config.payload_cadence.min(2),
                slot_skip_seconds: 0,
            });
            continue;
        }
        if step_idx % 4 == 3 {
            actions.push(VoprAction::L2ChaosStep);
            continue;
        }

        let mut roll = rng.gen_range_u64(total_w);
        let action = if roll < w_reorg {
            let depth = rng.gen_inclusive_usize(1, config.max_reorg_depth);
            let extra = rng.gen_inclusive_usize(1, 2);
            VoprAction::Reorg {
                depth,
                extra_blocks: extra,
            }
        } else {
            roll -= w_reorg;
            if roll < w_invalid {
                let idx = rng.gen_range_u64(InvalidMutation::ALL.len() as u64) as usize;
                VoprAction::DeliverInvalidBlock {
                    mutation: InvalidMutation::ALL[idx],
                }
            } else {
                roll -= w_invalid;
                if roll < w_byz {
                    let kind = match rng.gen_range_u64(3) {
                        0 => ByzantineAttackKind::StalePivot,
                        1 => ByzantineAttackKind::TruncatedHeaderChain,
                        _ => ByzantineAttackKind::MalformedProof,
                    };
                    let peer_id = rng.gen_range_u64(config.byzantine_peers as u64) as usize;
                    let target_node = rng.gen_range_u64(config.honest_nodes as u64) as usize;
                    VoprAction::ByzantineAttack {
                        peer_id,
                        kind,
                        target_node,
                    }
                } else {
                    roll -= w_byz;
                    if roll < w_crash {
                        let node_id = rng.gen_range_u64(config.honest_nodes as u64) as usize;
                        let drop_all_unsynced = rng.chance_pct(config.volatile_drop_all_prob_pct);
                        let keep_prefix_pct = rng.gen_inclusive(10, 90) as u8;
                        VoprAction::PowerCutReboot {
                            node_id,
                            drop_all_unsynced,
                            keep_prefix_pct,
                        }
                    } else {
                        roll -= w_crash;
                        if roll < w_part {
                            if rng.chance_pct(50) {
                                let node_id =
                                    rng.gen_range_u64(config.honest_nodes as u64) as usize;
                                VoprAction::PartitionNode { node_id }
                            } else {
                                VoprAction::HealPartitions
                            }
                        } else {
                            roll -= w_part;
                            if roll < w_flush {
                                let node_id =
                                    rng.gen_range_u64(config.honest_nodes as u64) as usize;
                                VoprAction::FlushStorage { node_id }
                            } else {
                                roll -= w_flush;
                                if roll < w_compete {
                                    let builder_node =
                                        rng.gen_range_u64(config.honest_nodes as u64) as usize;
                                    VoprAction::BuildCompetingPayloadsAndProve { builder_node }
                                } else {
                                    let slot_skip_seconds =
                                        if rng.chance_pct(config.missed_slot_prob_pct) {
                                            12 * rng.gen_inclusive(1, 3)
                                        } else {
                                            0
                                        };
                                    VoprAction::ExtendCanonical {
                                        count: config.payload_cadence,
                                        slot_skip_seconds,
                                    }
                                }
                            }
                        }
                    }
                }
            }
        };
        actions.push(action);
    }

    (config, actions)
}

/// Runs a full single-seed deterministic VOPR simulation with optional `planted_bug`.
pub async fn run_vopr_seed(
    seed: u64,
    steps: usize,
    planted_bug: Option<PlantedBug>,
) -> Result<VoprReport, InvariantViolation> {
    let (config, actions) = generate_action_tape(seed, steps);
    execute_action_tape(seed, &config, &actions, planted_bug).await
}

/// Enqueues a P2P sync response from the highest connected honest peer to `target_node`
/// strictly through `SimulatedNetwork` (ZERO reads from `ReferenceOracle`!).
async fn enqueue_peer_sync_from_healthy_peer(
    tick: u64,
    target_node: usize,
    nodes: &[HonestNode],
    network: &mut SimulatedNetwork,
    net_rng: &mut VoprRng,
) -> Result<(), InvariantViolation> {
    // Select the highest-height connected peer distinct from `target_node`.
    let mut best_peer: Option<(usize, u64)> = None;
    for node in nodes {
        if node.id == target_node || network.is_partitioned(node.id) {
            continue;
        }
        let h = node.store.get_latest_block_number().unwrap_or(0);
        if best_peer.is_none_or(|(_, bh)| h > bh) {
            best_peer = Some((node.id, h));
        }
    }
    let Some((peer_id, _)) = best_peer else {
        return Ok(());
    };
    let (target_tip, blocks) = nodes[peer_id].export_canonical_lineage(tick).await?;
    network.send(
        tick,
        target_node,
        NetMessage::SyncBlockBatch {
            from_node: peer_id,
            blocks,
            target_tip,
        },
        0,
        net_rng,
    );
    Ok(())
}

/// Executes an explicit deterministic `VoprAction` tape (used both by normal runs and
/// by the fixed-point shrinking failure minimizer!).
pub async fn execute_action_tape(
    seed: u64,
    config: &SwarmConfig,
    actions: &[VoprAction],
    planted_bug: Option<PlantedBug>,
) -> Result<VoprReport, InvariantViolation> {
    let mut master_rng = VoprRng::from_seed(seed ^ 0x1337_5eed_4242_0001);
    let mut dag_rng = master_rng.derive(1);
    let mut net_rng = master_rng.derive(2);
    let mut l2_rng = master_rng.derive(3);

    let (mut dag, mut oracle) = ChainDagBuilder::new(seed)
        .await
        .map_err(InvariantViolation::HarnessError)?;

    let mut nodes = Vec::with_capacity(config.honest_nodes);
    for id in 0..config.honest_nodes {
        nodes.push(HonestNode::boot_fresh(id, &dag.genesis).await?);
    }
    let mut network = SimulatedNetwork::new(config.honest_nodes);

    let l2_faults = CommitterFaultConfig {
        planted_double_commit_on_reorg: planted_bug == Some(PlantedBug::L2DoubleCommitOnL1Reorg),
        planted_stall_actor: false,
    };
    let mut l2_cluster = L2ChaosCluster::start(seed, l2_faults).await.map_err(|v| {
        InvariantViolation::L2Violation {
            tick: 0,
            violation: v,
        }
    })?;

    let mut stats = VoprStats::default();
    let mut digest_transcript: Vec<u8> = Vec::with_capacity(8192);
    digest_transcript.extend_from_slice(&seed.to_be_bytes());
    digest_transcript.extend_from_slice(&(config.honest_nodes as u64).to_be_bytes());

    for (idx, action) in actions.iter().enumerate() {
        let tick = (idx as u64) + 1;
        stats.steps_executed += 1;

        match action {
            VoprAction::ExtendCanonical {
                count,
                slot_skip_seconds,
            } => {
                if *slot_skip_seconds > 0 {
                    stats.missed_slots += 1;
                }
                for sub in 0..*count {
                    let parent = oracle.canonical_tip_hash();
                    let skip = if sub == 0 { *slot_skip_seconds } else { 0 };
                    let block = dag
                        .build_child_block(parent, skip, &mut dag_rng, &mut oracle)
                        .await
                        .map_err(InvariantViolation::HarnessError)?;
                    let blk_hash = block.hash();
                    oracle.set_canonical_tip(blk_hash);
                    stats.valid_blocks_built += 1;

                    for node in &mut nodes {
                        if network.is_partitioned(node.id) {
                            continue;
                        }
                        node.import_or_stash_valid_block(&block, tick).await?;
                        apply_fork_choice_with_deep_reorg(
                            &node.chain,
                            blk_hash,
                            node.genesis_hash,
                            node.genesis_hash,
                        )
                        .await
                        .map_err(|e| {
                            InvariantViolation::HarnessError(format!(
                                "[tick {tick}] node {} FCU({blk_hash:#x}): {e}",
                                node.id
                            ))
                        })?;
                        node.finalize_wal_frame(tick).await?;

                        let target = (node.id + 1) % config.honest_nodes;
                        network.send(
                            tick,
                            target,
                            NetMessage::HonestBlock {
                                from_node: node.id,
                                block: block.clone(),
                            },
                            config.reorder_delay_prob_pct,
                            &mut net_rng,
                        );
                    }
                    digest_transcript.push(0x01);
                    digest_transcript.extend_from_slice(blk_hash.as_bytes());
                }
            }

            VoprAction::Reorg {
                depth,
                extra_blocks,
            } => {
                let tip_height = oracle.canonical_tip_height();
                if tip_height == 0 {
                    continue;
                }
                let actual_depth = (*depth).min(tip_height as usize).max(1);
                let fork_anchor_height = tip_height - actual_depth as u64;
                let Some(&anchor_hash) = oracle.canonical.get(&fork_anchor_height) else {
                    continue;
                };

                // Snapshot pre-reorg losing-branch slot 7 on node 0 before switching forks
                // (used ONLY if `PlantedBug::SkippedReorgRollback` is active!).
                let pre_reorg_slot7_node0 = nodes[0]
                    .store
                    .get_block_header(tip_height)
                    .ok()
                    .flatten()
                    .and_then(|h| {
                        nodes[0]
                            .store
                            .get_storage_at_root(
                                h.state_root,
                                STORAGE_RW_ADDR,
                                H256::from_low_u64_be(7),
                            )
                            .ok()
                            .flatten()
                    })
                    .unwrap_or(U256::from(0xdead_beef_u64));

                let fork_len = actual_depth + (*extra_blocks).max(1);
                let mut cur_parent = anchor_hash;
                let mut fork_blocks = Vec::with_capacity(fork_len);
                for _ in 0..fork_len {
                    let blk = dag
                        .build_child_block(cur_parent, 0, &mut dag_rng, &mut oracle)
                        .await
                        .map_err(InvariantViolation::HarnessError)?;
                    cur_parent = blk.hash();
                    fork_blocks.push(blk);
                    stats.valid_blocks_built += 1;
                }

                let new_tip_hash = cur_parent;
                oracle.set_canonical_tip(new_tip_hash);
                let reorg_label = if actual_depth <= 3 {
                    stats.shallow_reorgs += 1;
                    "shallow_reorg"
                } else {
                    stats.deep_reorgs += 1;
                    "deep_reorg"
                };
                stats.coverage.record_attempted(reorg_label);
                stats.coverage.record_entered(reorg_label);
                stats.max_reorg_depth_observed = stats.max_reorg_depth_observed.max(actual_depth);

                let mut any_node_stashed = false;
                let mut any_node_journal_overlay = false;
                let mut witness_node_idx: Option<usize> = None;
                for node in &mut nodes {
                    if network.is_partitioned(node.id) {
                        continue;
                    }
                    let committed_edge = node
                        .store
                        .highest_state_history_block_number()
                        .ok()
                        .flatten();
                    if committed_edge.is_some_and(|edge| edge > fork_anchor_height) {
                        any_node_journal_overlay = true;
                    }
                    let mut stashed_any = false;
                    for blk in &fork_blocks {
                        if node.import_or_stash_valid_block(blk, tick).await? {
                            stashed_any = true;
                        }
                    }
                    if stashed_any {
                        any_node_stashed = true;
                    }

                    apply_fork_choice_with_deep_reorg(
                        &node.chain,
                        new_tip_hash,
                        node.genesis_hash,
                        node.genesis_hash,
                    )
                    .await
                    .map_err(|e| {
                        InvariantViolation::HarnessError(format!(
                            "[tick {tick}] node {} reorg(depth={actual_depth}) FCU({new_tip_hash:#x}): {e}",
                            node.id
                        ))
                    })?;
                    node.finalize_wal_frame(tick).await?;
                    if witness_node_idx.is_none() {
                        witness_node_idx = Some(node.id);
                    }

                    // Planted bug #1 (`SkippedReorgRollback`): node 0 DID publish the new
                    // canonical head (height & hash match!), but retained the ACTUAL real
                    // pre-reorg losing-branch storage value inside `FlatStateCache`!
                    if planted_bug == Some(PlantedBug::SkippedReorgRollback) && node.id == 0 {
                        let flat = node.chain.flat_state_cache();
                        flat.settle();
                        flat.clear();
                        let _ = flat.init_tip_if_empty(new_tip_hash, Fork::Prague);
                        if let Some(view) = flat.view_at(new_tip_hash, Fork::Prague) {
                            let _ = view.try_fill_storage(
                                STORAGE_RW_ADDR,
                                H256::from_low_u64_be(7),
                                pre_reorg_slot7_node0,
                                &|| false,
                            );
                        }
                    }
                }
                stats.coverage.record_completed(reorg_label);
                if any_node_stashed {
                    stats.stashed_branch_reorgs += 1;
                    stats.coverage.record_attempted("stashed_branch_deep_reorg");
                    stats.coverage.record_entered("stashed_branch_deep_reorg");
                    stats.coverage.record_completed("stashed_branch_deep_reorg");
                }
                if any_node_journal_overlay {
                    stats.journal_overlay_reorgs += 1;
                }
                // Post-reorg stateless proving parity: generate a real ExecutionWitness on a
                // connected post-reorg node and validate it via `validate_blocks_statelessly`!
                if let (Some(w_idx), Some(tip_blk)) = (witness_node_idx, fork_blocks.last()) {
                    stats
                        .coverage
                        .record_attempted("post_reorg_witness_proving");
                    stats.coverage.record_entered("post_reorg_witness_proving");
                    nodes[w_idx]
                        .verify_stateless_witness_for_block(tip_blk, tick)
                        .await?;
                    nodes[w_idx].finalize_wal_frame(tick).await?;
                    stats.post_reorg_witnesses_verified += 1;
                    stats.stateless_witnesses_verified += 1;
                    stats
                        .coverage
                        .record_completed("post_reorg_witness_proving");
                    stats.coverage.record_verified("post_reorg_witness_proving");
                }
                digest_transcript.push(0x02);
                digest_transcript.extend_from_slice(&(actual_depth as u64).to_be_bytes());
                digest_transcript.push(u8::from(any_node_stashed));
                digest_transcript.extend_from_slice(new_tip_hash.as_bytes());
            }

            VoprAction::DeliverInvalidBlock { mutation } => {
                let parent = oracle.canonical_tip_hash();
                let invalid_block = dag
                    .build_invalid_child_block(parent, *mutation, &mut dag_rng, &oracle)
                    .map_err(InvariantViolation::HarnessError)?;
                let bad_hash = invalid_block.hash();

                for node in &mut nodes {
                    if network.is_partitioned(node.id) {
                        continue;
                    }
                    stats.coverage.record_attempted("invalid_block_rejection");
                    stats.coverage.record_entered("invalid_block_rejection");
                    stats.invalid_node_checks += 1;
                    let buggy_swallow =
                        planted_bug == Some(PlantedBug::AcceptInvalidReceiptsRoot) && node.id == 0;
                    let verdict =
                        node.admit_invalid_payload(invalid_block.clone(), *mutation, buggy_swallow);
                    node.finalize_wal_frame(tick).await?;
                    match verdict {
                        PayloadVerdict::Valid => {
                            return Err(InvariantViolation::InvalidBlockAccepted {
                                tick,
                                node_id: node.id,
                                mutation: *mutation,
                                block_hash: bad_hash,
                            });
                        }
                        PayloadVerdict::InvalidExpected => {
                            stats.invalid_node_rejections += 1;
                            stats.coverage.record_completed("invalid_block_rejection");
                            stats.coverage.record_verified("invalid_block_rejection");
                        }
                        PayloadVerdict::UnexpectedError(err) => {
                            return Err(InvariantViolation::UnexpectedValidationError {
                                tick,
                                node_id: node.id,
                                mutation: *mutation,
                                error: err,
                            });
                        }
                    }
                }
                digest_transcript.push(0x03);
                digest_transcript.push(*mutation as u8);
                digest_transcript.extend_from_slice(bad_hash.as_bytes());
            }

            VoprAction::ByzantineAttack {
                peer_id,
                kind,
                target_node,
            } => {
                let target = *target_node % nodes.len();
                let cov_label = match kind {
                    ByzantineAttackKind::StalePivot => "byzantine_stale_pivot",
                    ByzantineAttackKind::TruncatedHeaderChain => "byzantine_truncated_chain",
                    ByzantineAttackKind::MalformedProof => "byzantine_malformed_proof",
                };
                stats.coverage.record_attempted(cov_label);
                let payload = match kind {
                    ByzantineAttackKind::StalePivot => {
                        // Construct a genuine competing pivot relative to the RECIPIENT node's
                        // own local canonical lineage (`number <= target_local_tip`) AND strictly
                        // DIFFERENT from the recipient's current canonical head (and canonical
                        // hash at that height) so FCU onto it is ALWAYS a real branch switch!
                        let target_local_tip =
                            nodes[target].store.get_latest_block_number().unwrap_or(0);
                        let target_head_hash = nodes[target]
                            .store
                            .get_canonical_block_hash_sync(target_local_tip)
                            .ok()
                            .flatten();
                        let stale_hash = if let Some(&h) =
                            oracle.stale_tips.iter().rev().find(|h| {
                                oracle.blocks.get(h).is_some_and(|rec| {
                                    rec.number >= 1
                                        && rec.number <= target_local_tip
                                        && Some(**h) != target_head_hash
                                        && nodes[target]
                                            .store
                                            .get_canonical_block_hash_sync(rec.number)
                                            .ok()
                                            .flatten()
                                            != Some(**h)
                                        && {
                                            // Require recipient-local ancestry connecting this
                                            // candidate's parent all the way back to the
                                            // recipient's canonical chain (never selecting a
                                            // disconnected orphan dropped during a partition!).
                                            let mut cursor = rec.block.header.parent_hash;
                                            let mut connected = false;
                                            for _ in 0..=rec.number {
                                                let Ok(Some(hdr)) = nodes[target]
                                                    .store
                                                    .get_block_header_by_hash(cursor)
                                                else {
                                                    break;
                                                };
                                                if nodes[target]
                                                    .store
                                                    .get_canonical_block_hash_sync(hdr.number)
                                                    .ok()
                                                    .flatten()
                                                    == Some(cursor)
                                                {
                                                    connected = true;
                                                    break;
                                                }
                                                if hdr.number == 0 {
                                                    break;
                                                }
                                                cursor = hdr.parent_hash;
                                            }
                                            connected
                                        }
                                })
                            }) {
                            h
                        } else if target_local_tip >= 1 {
                            let anchor_h = target_local_tip - 1;
                            let anchor_hash = nodes[target]
                                .store
                                .get_canonical_block_hash_sync(anchor_h)
                                .ok()
                                .flatten()
                                .or_else(|| oracle.canonical.get(&anchor_h).copied());
                            let Some(anchor_hash) = anchor_hash else {
                                continue;
                            };
                            if !oracle.blocks.contains_key(&anchor_hash) {
                                continue;
                            }
                            let orphan_blk = dag
                                .build_child_block(anchor_hash, 6, &mut dag_rng, &mut oracle)
                                .await
                                .map_err(InvariantViolation::HarnessError)?;
                            let orphan_hash = orphan_blk.hash();
                            oracle.stale_tips.push(orphan_hash);
                            orphan_hash
                        } else {
                            continue;
                        };
                        let stale_block = oracle.blocks[&stale_hash].block.clone();
                        // Alternate plausible height claims (equal to stale_block.number, reaching
                        // canonical-monotonicity check #2) vs inflated height claims (reaching
                        // header-number consistency check #1)!
                        let claimed_height = if tick % 2 == 0 {
                            stale_block.header.number
                        } else {
                            target_local_tip.max(oracle.canonical_tip_height()) + 5
                        };
                        ByzantinePayload::StalePivot {
                            peer_id: *peer_id,
                            stale_block,
                            claimed_tip_height: claimed_height,
                        }
                    }
                    ByzantineAttackKind::TruncatedHeaderChain => {
                        let parent = oracle.canonical_tip_hash();
                        let mut orphan = dag
                            .build_invalid_child_block(
                                parent,
                                InvalidMutation::CorruptStateRoot,
                                &mut dag_rng,
                                &oracle,
                            )
                            .map_err(InvariantViolation::HarnessError)?;
                        orphan.header.parent_hash = H256::repeat_byte(0xab);
                        orphan.header.number = oracle.canonical_tip_height() + 3;
                        ByzantinePayload::TruncatedHeaderChain {
                            peer_id: *peer_id,
                            orphan_block: orphan,
                        }
                    }
                    ByzantineAttackKind::MalformedProof => {
                        let tip_rec = oracle.canonical_tip_record().ok_or_else(|| {
                            InvariantViolation::HarnessError("missing tip".into())
                        })?;
                        let corrupt_val = dag_rng.chance_pct(50);
                        let (_, corrupted_proof) = dag
                            .build_malformed_account_range_proof(tip_rec.state_root, corrupt_val)
                            .map_err(InvariantViolation::HarnessError)?;
                        ByzantinePayload::MalformedProof {
                            peer_id: *peer_id,
                            corrupted_proof,
                        }
                    }
                };
                network.send(
                    tick,
                    target,
                    NetMessage::Byzantine(payload),
                    0,
                    &mut net_rng,
                );
                digest_transcript.push(0x04);
                digest_transcript.push(*kind as u8);
                digest_transcript.push(target as u8);
            }

            VoprAction::PartitionNode { node_id } => {
                let target = *node_id % nodes.len();
                if network.isolate_node(target) {
                    digest_transcript.push(0x05);
                    digest_transcript.push(target as u8);
                }
            }

            VoprAction::HealPartitions => {
                let previously_partitioned: Vec<usize> = (0..nodes.len())
                    .filter(|&id| network.is_partitioned(id))
                    .collect();
                let oracle_tip_hash = oracle.canonical_tip_hash();
                let any_lagging = previously_partitioned.iter().any(|&id| {
                    let h = nodes[id].store.get_latest_block_number().unwrap_or(0);
                    nodes[id]
                        .store
                        .get_canonical_block_hash_sync(h)
                        .ok()
                        .flatten()
                        != Some(oracle_tip_hash)
                });
                if network.heal_all() {
                    if any_lagging {
                        stats
                            .coverage
                            .record_attempted("peer_sync_and_partition_heal");
                        stats
                            .coverage
                            .record_entered("peer_sync_and_partition_heal");
                    }
                    // Sync lagging nodes STRICTLY through simulated P2P responses served
                    // by healthy honest peers (ZERO oracle injection!).
                    for target_id in previously_partitioned {
                        enqueue_peer_sync_from_healthy_peer(
                            tick,
                            target_id,
                            &nodes,
                            &mut network,
                            &mut net_rng,
                        )
                        .await?;
                    }
                    if any_lagging {
                        stats
                            .coverage
                            .record_completed("peer_sync_and_partition_heal");
                    }
                    digest_transcript.push(0x06);
                }
            }

            VoprAction::FlushStorage { node_id } => {
                let target = *node_id % nodes.len();
                nodes[target].flush_durable(tick).await?;
                digest_transcript.push(0x07);
                digest_transcript.push(target as u8);
                digest_transcript.extend_from_slice(&nodes[target].durable.height.to_be_bytes());
            }

            VoprAction::PowerCutReboot {
                node_id,
                drop_all_unsynced,
                keep_prefix_pct,
            } => {
                let target = *node_id % nodes.len();
                let pre_vcount = nodes[target].backend.volatile_batch_count();
                let mode = if planted_bug == Some(PlantedBug::DropDurableWriteOnPowerCut)
                    && nodes[target].durable.height > 0
                    && let Some(&dur_hash) = nodes[target]
                        .durable
                        .canonical_hashes
                        .get(&nodes[target].durable.height)
                {
                    PowerCutMode::PlantedDropDurableHeader {
                        target_header_key: dur_hash.encode_to_vec(),
                    }
                } else if *drop_all_unsynced {
                    PowerCutMode::DropAllUnsynced
                } else {
                    let keep = (pre_vcount * usize::from(*keep_prefix_pct)) / 100;
                    PowerCutMode::KeepVolatilePrefix(keep)
                };

                // Credit non-vacuous power-cut coverage ONLY when volatile writes were
                // actually lost (and for partial-WAL, when BOTH kept > 0 AND dropped > 0)!
                let cut_label = match mode {
                    PowerCutMode::KeepVolatilePrefix(k) if k > 0 && k < pre_vcount => {
                        Some("power_cut_partial_wal")
                    }
                    PowerCutMode::DropAllUnsynced | PowerCutMode::KeepVolatilePrefix(0)
                        if pre_vcount > 0 =>
                    {
                        Some("power_cut_drop_all")
                    }
                    _ => None,
                };
                if let Some(label) = cut_label {
                    stats.coverage.record_attempted(label);
                    stats.coverage.record_entered(label);
                }

                let (dur_kept, vol_kept) = nodes[target]
                    .power_cut_and_reboot(tick, &dag.genesis, &mode, &mut stats)
                    .await?;
                if let Some(label) = cut_label {
                    stats.coverage.record_completed(label);
                    stats.coverage.record_verified(label);
                }

                // If connected, sync the rebooted node back up STRICTLY from a healthy peer!
                if !network.is_partitioned(target) {
                    enqueue_peer_sync_from_healthy_peer(
                        tick,
                        target,
                        &nodes,
                        &mut network,
                        &mut net_rng,
                    )
                    .await?;
                }
                digest_transcript.push(0x08);
                digest_transcript.push(target as u8);
                digest_transcript.extend_from_slice(&(dur_kept as u64).to_be_bytes());
                digest_transcript.extend_from_slice(&(vol_kept as u64).to_be_bytes());
            }

            VoprAction::BuildCompetingPayloadsAndProve { builder_node } => {
                // Pick the requested builder node if connected, else any connected node.
                let preferred = *builder_node % nodes.len();
                let builder_idx = if !network.is_partitioned(preferred) {
                    Some(preferred)
                } else {
                    (0..nodes.len()).find(|&i| !network.is_partitioned(i))
                };
                let Some(b_idx) = builder_idx else {
                    continue;
                };
                stats
                    .coverage
                    .record_attempted("competing_build_payload_and_witness");
                stats
                    .coverage
                    .record_entered("competing_build_payload_and_witness");

                let parent_hash = oracle.canonical_tip_hash();
                let (winner, _loser) = dag
                    .build_competing_payload_pair(
                        parent_hash,
                        &mut dag_rng,
                        &mut oracle,
                        &nodes[b_idx].chain,
                        &nodes[b_idx].store,
                    )
                    .await
                    .map_err(InvariantViolation::HarnessError)?;
                let winner_hash = winner.hash();
                oracle.set_canonical_tip(winner_hash);
                stats.competing_payloads_built += 1;
                stats.valid_blocks_built += 1;

                for node in &mut nodes {
                    if network.is_partitioned(node.id) {
                        continue;
                    }
                    node.import_or_stash_valid_block(&winner, tick).await?;
                    apply_fork_choice_with_deep_reorg(
                        &node.chain,
                        winner_hash,
                        node.genesis_hash,
                        node.genesis_hash,
                    )
                    .await
                    .map_err(|e| {
                        InvariantViolation::HarnessError(format!(
                            "[tick {tick}] node {} competing-winner FCU({winner_hash:#x}): {e}",
                            node.id
                        ))
                    })?;
                    node.finalize_wal_frame(tick).await?;
                }

                // Stateless proving parity on the newly built winning payload!
                nodes[b_idx]
                    .verify_stateless_witness_for_block(&winner, tick)
                    .await?;
                nodes[b_idx].finalize_wal_frame(tick).await?;
                stats.stateless_witnesses_verified += 1;
                stats
                    .coverage
                    .record_completed("competing_build_payload_and_witness");
                stats
                    .coverage
                    .record_verified("competing_build_payload_and_witness");

                digest_transcript.push(0x0b);
                digest_transcript.push(b_idx as u8);
                digest_transcript.extend_from_slice(winner_hash.as_bytes());
            }

            VoprAction::L2ChaosStep => {
                l2_cluster
                    .step(
                        &mut l2_rng,
                        config.l2_l1_reorg_prob_pct,
                        config.l2_gas_spike_prob_pct,
                        config.l2_stale_rpc_prob_pct,
                        config.l2_tx_drop_prob_pct,
                    )
                    .await
                    .map_err(|v| InvariantViolation::L2Violation { tick, violation: v })?;
                digest_transcript.push(0x09);
            }
        }

        // Process ready P2P network envelopes (honest gossip, peer sync batches, Byzantine attacks).
        let ready = network.drain_ready(tick, &mut net_rng);
        let mut had_sync_batch = false;
        for env in ready {
            if matches!(env.message, NetMessage::SyncBlockBatch { .. }) {
                had_sync_batch = true;
            }
            digest_transcript.push(0x0a);
            digest_transcript.extend_from_slice(&env.seq.to_be_bytes());
            digest_transcript.push(env.target_node as u8);
            process_network_envelope(
                tick,
                env.target_node,
                env.message,
                &mut nodes,
                planted_bug,
                &mut stats,
            )
            .await?;
        }

        // Continuous Invariant Check on EVERY tick across all connected honest nodes!
        let do_deep_mpt = tick % 5 == 0;
        check_cluster_invariants(tick, &nodes, &network, &oracle, do_deep_mpt, &mut stats)?;
        if matches!(action, VoprAction::Reorg { .. }) {
            if stats.shallow_reorgs > 0
                && stats
                    .coverage
                    .entries
                    .get("shallow_reorg")
                    .is_some_and(|s| s.completed > s.independently_verified)
            {
                stats.coverage.record_verified("shallow_reorg");
            }
            if stats.deep_reorgs > 0
                && stats
                    .coverage
                    .entries
                    .get("deep_reorg")
                    .is_some_and(|s| s.completed > s.independently_verified)
            {
                stats.coverage.record_verified("deep_reorg");
            }
            if stats.stashed_branch_reorgs > 0
                && stats
                    .coverage
                    .entries
                    .get("stashed_branch_deep_reorg")
                    .is_some_and(|s| s.completed > s.independently_verified)
            {
                stats.coverage.record_verified("stashed_branch_deep_reorg");
            }
        }
        if had_sync_batch
            && stats
                .coverage
                .entries
                .get("peer_sync_and_partition_heal")
                .is_some_and(|s| s.completed > s.independently_verified)
        {
            stats
                .coverage
                .record_verified("peer_sync_and_partition_heal");
        }
        for node in &nodes {
            let h = node.store.get_latest_block_number().unwrap_or(0);
            let tip = node
                .store
                .get_canonical_block_hash_sync(h)
                .ok()
                .flatten()
                .unwrap_or(H256::zero());
            digest_transcript.extend_from_slice(tip.as_bytes());
        }
    }

    // Final convergence phase: heal all partitions, sync lagging nodes strictly via P2P
    // from healthy peers, drain remaining envelopes, and run full leaf-by-leaf MPT +
    // FlatStateCache + oracle parity check on EVERY honest node!
    let final_tick = (actions.len() as u64) + 1;
    let isolated_at_end: Vec<usize> = (0..nodes.len())
        .filter(|&id| network.is_partitioned(id))
        .collect();
    network.heal_all();
    for target_id in isolated_at_end {
        enqueue_peer_sync_from_healthy_peer(
            final_tick,
            target_id,
            &nodes,
            &mut network,
            &mut net_rng,
        )
        .await?;
    }
    let remaining = network.drain_all();
    for env in remaining {
        process_network_envelope(
            final_tick,
            env.target_node,
            env.message,
            &mut nodes,
            planted_bug,
            &mut stats,
        )
        .await?;
    }
    check_cluster_invariants(final_tick, &nodes, &network, &oracle, true, &mut stats)?;
    if stats.byzantine_attacks_rejected != stats.byzantine_attacks_delivered {
        return Err(InvariantViolation::ByzantinePayloadAccepted {
            tick: final_tick,
            node_id: 0,
            detail: format!(
                "Byzantine rejection count mismatch: rejected {} != delivered {}",
                stats.byzantine_attacks_rejected, stats.byzantine_attacks_delivered
            ),
        });
    }

    let l2_report =
        l2_cluster
            .settle_and_verify()
            .await
            .map_err(|v| InvariantViolation::L2Violation {
                tick: final_tick,
                violation: v,
            })?;
    stats.l2_report = l2_report;
    stats.partitions_triggered = network.total_partitions_triggered;
    stats.partitions_healed = network.total_partitions_healed;

    let final_hash = oracle.canonical_tip_hash();
    let final_rec = oracle
        .canonical_tip_record()
        .ok_or_else(|| InvariantViolation::HarnessError("missing final oracle record".into()))?;
    digest_transcript.extend_from_slice(final_hash.as_bytes());
    digest_transcript.extend_from_slice(final_rec.state_root.as_bytes());
    digest_transcript.extend_from_slice(&stats.valid_blocks_built.to_be_bytes());
    digest_transcript.extend_from_slice(&stats.invalid_node_rejections.to_be_bytes());
    digest_transcript.extend_from_slice(&stats.byzantine_attacks_rejected.to_be_bytes());
    digest_transcript.extend_from_slice(&stats.peer_sync_batches_delivered.to_be_bytes());
    digest_transcript.extend_from_slice(&stats.power_cut_reboots.to_be_bytes());
    digest_transcript.extend_from_slice(&stats.volatile_batches_dropped.to_be_bytes());
    digest_transcript.extend_from_slice(&stats.competing_payloads_built.to_be_bytes());
    digest_transcript.extend_from_slice(&stats.stateless_witnesses_verified.to_be_bytes());
    digest_transcript
        .extend_from_slice(&(stats.l2_report.canonical_batches_committed as u64).to_be_bytes());
    digest_transcript
        .extend_from_slice(&(stats.l2_report.linearizability_ops_checked as u64).to_be_bytes());
    digest_transcript.extend_from_slice(stats.l2_report.state_digest.as_bytes());
    let run_digest = ethrex_common::utils::keccak(&digest_transcript);

    Ok(VoprReport {
        seed,
        config: config.clone(),
        final_canonical_height: final_rec.number,
        final_canonical_hash: final_hash,
        final_state_root: final_rec.state_root,
        run_digest,
        stats,
    })
}

async fn process_network_envelope(
    tick: u64,
    target_node: usize,
    message: NetMessage,
    nodes: &mut [HonestNode],
    planted_bug: Option<PlantedBug>,
    stats: &mut VoprStats,
) -> Result<(), InvariantViolation> {
    let node = &mut nodes[target_node];
    match message {
        NetMessage::HonestBlock { block, .. } => {
            if node
                .store
                .get_block_header_by_hash(block.header.parent_hash)
                .ok()
                .flatten()
                .is_some()
            {
                let _ = node.import_or_stash_valid_block(&block, tick).await?;
                node.finalize_wal_frame(tick).await?;
            }
            Ok(())
        }
        NetMessage::SyncBlockBatch {
            blocks, target_tip, ..
        } => {
            let mut had_stashed = false;
            for blk in &blocks {
                let stashed = node.import_or_stash_valid_block(blk, tick).await?;
                if stashed {
                    had_stashed = true;
                    node.finalize_wal_frame(tick).await?;
                } else if !had_stashed {
                    // Advance FCU incrementally as each forward-extendable block executes,
                    // matching real Engine API / FullSync cadence so layers commit cleanly
                    // under `VOPR_COMMIT_THRESHOLD = 4`!
                    let h = blk.hash();
                    let cur_at_num = node
                        .store
                        .get_canonical_block_hash_sync(blk.header.number)
                        .ok()
                        .flatten();
                    if cur_at_num != Some(h) {
                        apply_fork_choice_with_deep_reorg(
                            &node.chain,
                            h,
                            node.genesis_hash,
                            node.genesis_hash,
                        )
                        .await
                        .map_err(|e| {
                            InvariantViolation::HarnessError(format!(
                                "[tick {tick}] node {} peer-sync step FCU({h:#x}): {e}",
                                node.id
                            ))
                        })?;
                    }
                    node.finalize_wal_frame(tick).await?;
                } else {
                    node.finalize_wal_frame(tick).await?;
                }
            }
            if target_tip != node.genesis_hash {
                let cur_latest = node.store.get_latest_block_number().unwrap_or(0);
                let cur_tip = node
                    .store
                    .get_canonical_block_hash_sync(cur_latest)
                    .ok()
                    .flatten();
                if cur_tip != Some(target_tip) {
                    apply_fork_choice_with_deep_reorg(
                        &node.chain,
                        target_tip,
                        node.genesis_hash,
                        node.genesis_hash,
                    )
                    .await
                    .map_err(|e| {
                        InvariantViolation::HarnessError(format!(
                            "[tick {tick}] node {} peer-sync FCU({target_tip:#x}): {e}",
                            node.id
                        ))
                    })?;
                    node.finalize_wal_frame(tick).await?;
                }
            }
            stats.peer_sync_batches_delivered += 1;
            Ok(())
        }
        NetMessage::Byzantine(payload) => {
            stats.byzantine_attacks_delivered += 1;
            match payload {
                ByzantinePayload::StalePivot {
                    peer_id,
                    stale_block,
                    claimed_tip_height,
                } => {
                    stats.coverage.record_entered("byzantine_stale_pivot");
                    let buggy_accept_stale =
                        planted_bug == Some(PlantedBug::AcceptByzantineStalePivot);
                    let accepted = node
                        .handle_byzantine_stale_pivot(
                            &stale_block,
                            claimed_tip_height,
                            buggy_accept_stale,
                            tick,
                        )
                        .await?;
                    node.finalize_wal_frame(tick).await?;
                    if accepted {
                        return Err(InvariantViolation::ByzantinePayloadAccepted {
                            tick,
                            node_id: node.id,
                            detail: format!(
                                "peer {peer_id} stale pivot block {} ({:#x}, claimed height {claimed_tip_height}) accepted!",
                                stale_block.header.number,
                                stale_block.hash()
                            ),
                        });
                    }
                    stats.byzantine_attacks_rejected += 1;
                    stats.coverage.record_completed("byzantine_stale_pivot");
                    stats.coverage.record_verified("byzantine_stale_pivot");
                    Ok(())
                }
                ByzantinePayload::TruncatedHeaderChain {
                    peer_id,
                    orphan_block,
                } => {
                    stats.coverage.record_entered("byzantine_truncated_chain");
                    match node.chain.add_block_pipeline(orphan_block.clone(), None) {
                        Err(ChainError::ParentNotFound | ChainError::ParentStateNotFound) => {
                            stats.byzantine_attacks_rejected += 1;
                            stats.coverage.record_completed("byzantine_truncated_chain");
                            stats.coverage.record_verified("byzantine_truncated_chain");
                            Ok(())
                        }
                        Ok(()) => Err(InvariantViolation::ByzantinePayloadAccepted {
                            tick,
                            node_id: node.id,
                            detail: format!(
                                "peer {peer_id} truncated header chain block {} accepted without parent",
                                orphan_block.header.number
                            ),
                        }),
                        Err(other) => Err(InvariantViolation::HarnessError(format!(
                            "[tick {tick}] node {} unexpected error on truncated chain: {other}",
                            node.id
                        ))),
                    }
                }
                ByzantinePayload::MalformedProof {
                    peer_id,
                    corrupted_proof,
                } => {
                    stats.coverage.record_entered("byzantine_malformed_proof");
                    // Exercise REAL production `ethrex_trie::verify_range` on the corrupted
                    // Merkle-Patricia snap-sync proof!
                    match verify_range(
                        corrupted_proof.root,
                        &corrupted_proof.left_bound,
                        &corrupted_proof.keys,
                        &corrupted_proof.values,
                        &corrupted_proof.proof_nodes,
                    ) {
                        Err(_) => {
                            stats.byzantine_attacks_rejected += 1;
                            stats.coverage.record_completed("byzantine_malformed_proof");
                            stats.coverage.record_verified("byzantine_malformed_proof");
                            Ok(())
                        }
                        Ok(_) => Err(InvariantViolation::ByzantinePayloadAccepted {
                            tick,
                            node_id: node.id,
                            detail: format!(
                                "peer {peer_id} corrupted snap-sync range proof for root {:#x} accepted by verify_range!",
                                corrupted_proof.root
                            ),
                        }),
                    }
                }
            }
        }
    }
}

/// Checks every resident account & storage slot in `node.chain.flat_state_cache()` against
/// `node.store` at `hdr.state_root`, catching any stale post-reorg cache entry or mismatched tip!
fn verify_flat_state_cache_consistency(
    tick: u64,
    node: &HonestNode,
    hdr: &BlockHeader,
) -> Result<bool, InvariantViolation> {
    let flat = node.chain.flat_state_cache();
    flat.settle();
    let mut cached_accounts: BTreeMap<Address, ethrex_common::types::AccountState> =
        BTreeMap::new();
    let mut cached_slots: BTreeMap<(Address, H256), U256> = BTreeMap::new();
    let tip = flat.for_each_entry(
        |addr, state| {
            cached_accounts.insert(addr, state);
        },
        |addr, key, val| {
            cached_slots.insert((addr, key), val);
        },
    );
    match tip {
        None => return Ok(false),
        Some(cache_tip) if cache_tip != hdr.hash() => {
            return Err(InvariantViolation::FlatStateCacheMismatch {
                tick,
                node_id: node.id,
                detail: format!(
                    "populated FlatStateCache tip {cache_tip:#x} != canonical tip {:#x}",
                    hdr.hash()
                ),
            });
        }
        Some(_) => {}
    }
    for (&addr, &cached_state) in &cached_accounts {
        let stored = node
            .store
            .get_account_state_by_root(hdr.state_root, addr)
            .map_err(|e| InvariantViolation::FlatStateCacheMismatch {
                tick,
                node_id: node.id,
                detail: format!("read account {addr:#x}: {e}"),
            })?
            .unwrap_or_default();
        if cached_state != stored {
            return Err(InvariantViolation::FlatStateCacheMismatch {
                tick,
                node_id: node.id,
                detail: format!(
                    "stale account in FlatStateCache for {addr:#x} at height {}: cached={cached_state:?} vs store={stored:?}",
                    hdr.number
                ),
            });
        }
    }
    for (&(addr, key), &cached_val) in &cached_slots {
        let stored = node
            .store
            .get_storage_at_root(hdr.state_root, addr, key)
            .map_err(|e| InvariantViolation::FlatStateCacheMismatch {
                tick,
                node_id: node.id,
                detail: format!("read slot {addr:#x}[{key:#x}]: {e}"),
            })?
            .unwrap_or_default();
        if cached_val != stored {
            return Err(InvariantViolation::FlatStateCacheMismatch {
                tick,
                node_id: node.id,
                detail: format!(
                    "stale storage slot in FlatStateCache for {addr:#x}[{key:#x}] at height {}: cached={cached_val:#x} vs store={stored:#x}",
                    hdr.number
                ),
            });
        }
    }
    Ok(!cached_slots.is_empty() || !cached_accounts.is_empty())
}

/// Checks every consensus & storage invariant across all connected honest nodes:
/// 1. Reads EVERY connected node's complete persisted canonical lineage directly from the
///    raw backend KV tables (bypassing `Store` in-memory caches!) and checks pairwise
///    node-vs-node agreement FIRST (`HonestNodeDivergence` is genuinely non-redundant!).
/// 2. Compares each connected node's complete persisted canonical map `0..=tip`, header
///    commitments, receipts, `FlatStateCache`, watched accounts, watched storage slots
///    (cross-checked against pure-Rust `IndependentSlotModel`), and periodic leaf-by-leaf
///    MPT reconstruction against the isolated serial reference oracle!
fn check_cluster_invariants(
    tick: u64,
    nodes: &[HonestNode],
    network: &SimulatedNetwork,
    oracle: &ReferenceOracle,
    run_leaf_by_leaf_mpt: bool,
    stats: &mut VoprStats,
) -> Result<(), InvariantViolation> {
    let expected = oracle
        .canonical_tip_record()
        .ok_or_else(|| InvariantViolation::HarnessError("missing oracle tip record".into()))?;

    // Pass 1: Read raw persisted canonical snapshots from every connected node's backend
    // and check pairwise honest-node convergence FIRST (so node divergence fires before
    // oracle comparison and is genuinely reachable!).
    let mut persisted_snaps = Vec::new();
    let mut first_connected: Option<(usize, u64, BTreeMap<u64, H256>)> = None;
    for node in nodes {
        if network.is_partitioned(node.id) {
            continue;
        }
        let persisted = node.backend.read_persisted_canonical_chain().map_err(|e| {
            InvariantViolation::OracleStateMismatch {
                tick,
                node_id: node.id,
                reason: "persisted_read",
                detail: format!("read_persisted_canonical_chain: {e}"),
            }
        })?;
        if !persisted.missing_or_corrupt_headers.is_empty() {
            return Err(InvariantViolation::OracleStateMismatch {
                tick,
                node_id: node.id,
                reason: "persisted_header",
                detail: format!(
                    "persisted canonical header missing/corrupt: {:?}",
                    persisted.missing_or_corrupt_headers[0]
                ),
            });
        }
        let p_latest = persisted.latest_block_number.ok_or_else(|| {
            InvariantViolation::OracleStateMismatch {
                tick,
                node_id: node.id,
                reason: "persisted_latest",
                detail: "CHAIN_DATA LatestBlockNumber missing in raw backend".to_string(),
            }
        })?;
        if let Some((a_id, a_latest, ref a_map)) = first_connected {
            if p_latest != a_latest || persisted.canonical_hashes != *a_map {
                return Err(InvariantViolation::HonestNodeDivergence {
                    tick,
                    node_a: a_id,
                    node_b: node.id,
                    detail: format!(
                        "persisted canonical chain divergence (height {a_latest} vs {p_latest})"
                    ),
                });
            }
        } else {
            first_connected = Some((node.id, p_latest, persisted.canonical_hashes.clone()));
        }
        persisted_snaps.push((node, persisted, p_latest));
    }

    // Pass 2: Full oracle comparison (persisted canonical lineage + store getters +
    // FlatStateCache + receipts + watched accounts/storage + periodic leaf-by-leaf MPT).
    for (node, persisted, p_latest) in persisted_snaps {
        if p_latest != expected.number || persisted.canonical_hashes != oracle.canonical {
            return Err(InvariantViolation::OracleStateMismatch {
                tick,
                node_id: node.id,
                reason: "persisted_canonical",
                detail: format!(
                    "raw persisted canonical chain mismatch: persisted_latest={p_latest} (entries={}) vs oracle_height={} (entries={})",
                    persisted.canonical_hashes.len(),
                    expected.number,
                    oracle.canonical.len()
                ),
            });
        }

        let latest_num = node.store.get_latest_block_number().map_err(|e| {
            InvariantViolation::OracleStateMismatch {
                tick,
                node_id: node.id,
                reason: "height",
                detail: format!("get_latest_block_number: {e}"),
            }
        })?;
        if latest_num != expected.number {
            return Err(InvariantViolation::OracleStateMismatch {
                tick,
                node_id: node.id,
                reason: "height",
                detail: format!(
                    "canonical height mismatch: node={} vs oracle={}",
                    latest_num, expected.number
                ),
            });
        }

        let node_tip_hash = node
            .store
            .get_canonical_block_hash_sync(latest_num)
            .map_err(|e| InvariantViolation::OracleStateMismatch {
                tick,
                node_id: node.id,
                reason: "hash",
                detail: format!("get_canonical_block_hash_sync({latest_num}): {e}"),
            })?
            .ok_or_else(|| InvariantViolation::OracleStateMismatch {
                tick,
                node_id: node.id,
                reason: "hash",
                detail: format!("missing canonical hash at height {latest_num}"),
            })?;
        if node_tip_hash != expected.hash {
            return Err(InvariantViolation::OracleStateMismatch {
                tick,
                node_id: node.id,
                reason: "hash",
                detail: format!(
                    "canonical hash mismatch at height {latest_num}: node={node_tip_hash:#x} vs oracle={:#x}",
                    expected.hash
                ),
            });
        }

        let hdr = node
            .store
            .get_block_header_by_hash(node_tip_hash)
            .map_err(|e| InvariantViolation::OracleStateMismatch {
                tick,
                node_id: node.id,
                reason: "header",
                detail: format!("get_block_header_by_hash: {e}"),
            })?
            .ok_or_else(|| InvariantViolation::OracleStateMismatch {
                tick,
                node_id: node.id,
                reason: "header",
                detail: format!("missing header for canonical tip {node_tip_hash:#x}"),
            })?;

        if hdr.state_root != expected.state_root
            || hdr.receipts_root != expected.receipts_root
            || hdr.logs_bloom != expected.logs_bloom
        {
            return Err(InvariantViolation::OracleStateMismatch {
                tick,
                node_id: node.id,
                reason: "header",
                detail: format!(
                    "header root/bloom mismatch: state_root={:#x} vs {:#x}, receipts_root={:#x} vs {:#x}",
                    hdr.state_root, expected.state_root, hdr.receipts_root, expected.receipts_root
                ),
            });
        }

        // Direct `FlatStateCache` resident-entry & tip consistency check!
        if verify_flat_state_cache_consistency(tick, node, &hdr)? {
            stats.flat_cache_checks_passed += 1;
        } else {
            stats.flat_cache_unpopulated += 1;
        }

        if latest_num > 0 {
            let receipts = node
                .store
                .get_receipts_for_block_sync(&node_tip_hash)
                .map_err(|e| InvariantViolation::OracleStateMismatch {
                    tick,
                    node_id: node.id,
                    reason: "receipts",
                    detail: format!("get_receipts_for_block_sync: {e}"),
                })?;
            let (rec_root, bloom) = compute_receipts_root_and_logs_bloom(&receipts, &NativeCrypto)
                .map_err(|e| InvariantViolation::OracleStateMismatch {
                    tick,
                    node_id: node.id,
                    reason: "receipts",
                    detail: format!("persisted receipts have no root: {e}"),
                })?;
            if rec_root != expected.receipts_root || bloom != expected.logs_bloom {
                return Err(InvariantViolation::OracleStateMismatch {
                    tick,
                    node_id: node.id,
                    reason: "receipts",
                    detail: format!(
                        "persisted receipts/bloom mismatch: {rec_root:#x} vs {:#x}",
                        expected.receipts_root
                    ),
                });
            }
        }

        let node_accounts =
            read_watched_accounts(&node.store, node_tip_hash, &oracle.watched_accounts).map_err(
                |e| InvariantViolation::OracleStateMismatch {
                    tick,
                    node_id: node.id,
                    reason: "accounts",
                    detail: e,
                },
            )?;
        if node_accounts != expected.accounts {
            return Err(InvariantViolation::OracleStateMismatch {
                tick,
                node_id: node.id,
                reason: "accounts",
                detail: "account state diverged from reference oracle".to_string(),
            });
        }

        let node_storage = read_watched_storage(&node.store, hdr.state_root, &oracle.watched_slots)
            .map_err(|e| InvariantViolation::OracleStateMismatch {
                tick,
                node_id: node.id,
                reason: "storage",
                detail: e,
            })?;
        if node_storage != expected.storage {
            return Err(InvariantViolation::OracleStateMismatch {
                tick,
                node_id: node.id,
                reason: "storage",
                detail: "storage slot reads diverged from independent slot model / oracle"
                    .to_string(),
            });
        }

        if run_leaf_by_leaf_mpt {
            let (rebuilt_root, _, _) =
                independently_reconstruct_state_root(&node.store, hdr.state_root);
            if rebuilt_root != expected.state_root {
                return Err(InvariantViolation::OracleStateMismatch {
                    tick,
                    node_id: node.id,
                    reason: "mpt",
                    detail: format!(
                        "leaf-by-leaf MPT root mismatch: rebuilt={rebuilt_root:#x} vs expected={:#x}",
                        expected.state_root
                    ),
                });
            }
            stats.mpt_reconstructions_verified += 1;
        }
    }

    Ok(())
}

/// Deterministic multi-pass delta-minimization failure shrinker.
///
/// Delegates to [`crate::shrink::delta_minimize_failure`], preserving the exact
/// structured [`ViolationSignature`] (`kind_tag`, `reason`, `node_id`, `mutation`)
/// across prefix binary search, `ddmin` chunk elimination, fixed-point 1-minimal
/// single-action deletion, and fault-parameter simplification.
pub async fn minimize_failure(
    seed: u64,
    steps: usize,
    planted_bug: Option<PlantedBug>,
) -> Result<MinimizedFailure, String> {
    crate::shrink::delta_minimize_failure(seed, steps, planted_bug).await
}

/// Runs the full 5-mutant planted-bug gate + clean control and returns `(bug, caught_tag)` pairs.
pub async fn verify_all_planted_bugs() -> Result<BTreeMap<&'static str, &'static str>, String> {
    let control_seed = 0x51a7_c0de_2026;
    let control_config = SwarmConfig {
        seed: control_seed,
        honest_nodes: 3,
        byzantine_peers: 1,
        max_reorg_depth: 6,
        payload_cadence: 1,
        reorg_prob_pct: 30,
        invalid_block_prob_pct: 25,
        missed_slot_prob_pct: 10,
        partition_prob_pct: 15,
        reorder_delay_prob_pct: 20,
        crash_prob_pct: 20,
        volatile_drop_all_prob_pct: 50,
        byzantine_attack_prob_pct: 35,
        l2_l1_reorg_prob_pct: 40,
        l2_gas_spike_prob_pct: 20,
        l2_stale_rpc_prob_pct: 25,
        l2_tx_drop_prob_pct: 20,
    };

    // Rich deterministic action tape exercising all 5 domains (including reorg,
    // durable flush + power cut, invalid receipts root, Byzantine stale pivot, and L2 L1 reorg
    // after at least one batch is committed on canonical L1!).
    let mut control_tape = vec![
        VoprAction::ExtendCanonical {
            count: 2,
            slot_skip_seconds: 0,
        },
        VoprAction::FlushStorage { node_id: 0 },
        VoprAction::ExtendCanonical {
            count: 2,
            slot_skip_seconds: 12,
        },
        VoprAction::FlushStorage { node_id: 0 },
        VoprAction::BuildCompetingPayloadsAndProve { builder_node: 0 },
        VoprAction::Reorg {
            depth: 2,
            extra_blocks: 1,
        },
        VoprAction::DeliverInvalidBlock {
            mutation: InvalidMutation::CorruptReceiptsRoot,
        },
        VoprAction::ByzantineAttack {
            peer_id: 0,
            kind: ByzantineAttackKind::StalePivot,
            target_node: 0,
        },
        VoprAction::PowerCutReboot {
            node_id: 0,
            drop_all_unsynced: true,
            keep_prefix_pct: 0,
        },
    ];
    for _ in 0..24 {
        control_tape.push(VoprAction::L2ChaosStep);
    }

    let control_report = execute_action_tape(control_seed, &control_config, &control_tape, None)
        .await
        .map_err(|e| format!("CLEAN CONTROL FAILED unexpectedly: {e}"))?;
    if control_report.stats.l2_report.l1_reorgs == 0 {
        return Err(
            "clean control tape must trigger >= 1 actual L1 reorg in L2 domain".to_string(),
        );
    }
    if control_report.stats.competing_payloads_built == 0
        || control_report.stats.stateless_witnesses_verified < 2
    {
        return Err(
            "clean control tape must verify competing build_payload + post-reorg stateless witness"
                .to_string(),
        );
    }

    // Every single one of the 5 planted bugs MUST be killed by its exact independent invariant!
    let expected_tags: [(PlantedBug, &[&str]); 5] = [
        (
            PlantedBug::SkippedReorgRollback,
            &["FlatStateCacheMismatch"],
        ),
        (
            PlantedBug::AcceptInvalidReceiptsRoot,
            &["InvalidBlockAccepted"],
        ),
        (
            PlantedBug::DropDurableWriteOnPowerCut,
            &["PostRebootIntegrityFailure", "DurableCheckpointLost"],
        ),
        (
            PlantedBug::AcceptByzantineStalePivot,
            &[
                "ByzantinePayloadAccepted",
                "OracleStateMismatch",
                "HonestNodeDivergence",
            ],
        ),
        (
            PlantedBug::L2DoubleCommitOnL1Reorg,
            &["L2DoubleCommit", "L2LinearizabilityViolation"],
        ),
    ];

    let mut results = BTreeMap::new();
    for (bug, allowed_tags) in expected_tags {
        match execute_action_tape(control_seed, &control_config, &control_tape, Some(bug)).await {
            Ok(_) => {
                return Err(format!(
                    "PLANTED BUG SURVIVED: {} passed without triggering any invariant!",
                    bug.name()
                ));
            }
            Err(violation) => {
                let tag = violation.kind_tag();
                if !allowed_tags.contains(&tag) {
                    return Err(format!(
                        "PLANTED BUG {} failed with unexpected violation tag '{tag}' (expected one of {allowed_tags:?}): {violation}",
                        bug.name()
                    ));
                }
                results.insert(bug.name(), tag);
            }
        }
    }

    Ok(results)
}

/// Directly exercises the higher-side-branch validation path inside
/// [`HonestNode::handle_byzantine_stale_pivot`]: a node at height 2 receives an unsolicited
/// valid height-3 child block with matching `claimed_tip_height == 3`.
///
/// Proves BOTH:
/// 1. Honest handling validates/stores the side branch via `add_block_pipeline` WITHOUT moving
///    canonical head (stays at height 2, returns `Ok(false)` — zero false positive!).
/// 2. Mutant handling (`buggy_accept_stale = true`) switches canonical head from height 2 to
///    height 3 and returns `Ok(true)` (genuine pre→post head transition detected!).
pub async fn verify_higher_side_branch_does_not_switch_head() -> Result<(), InvariantViolation> {
    let seed = 0x2269_51de_b7a0;
    let (mut dag, mut oracle) = ChainDagBuilder::new(seed)
        .await
        .map_err(InvariantViolation::HarnessError)?;
    let mut dag_rng = VoprRng::from_seed(seed ^ 0x4444_5555);

    let mut honest_node = HonestNode::boot_fresh(0, &dag.genesis).await?;
    let mut buggy_node = HonestNode::boot_fresh(1, &dag.genesis).await?;

    // Advance both nodes to canonical height 2.
    let mut tip = oracle.canonical_tip_hash();
    for tick in 1..=2u64 {
        let blk = dag
            .build_child_block(tip, 12, &mut dag_rng, &mut oracle)
            .await
            .map_err(InvariantViolation::HarnessError)?;
        tip = blk.hash();
        oracle.set_canonical_tip(tip);
        for node in [&mut honest_node, &mut buggy_node] {
            let _ = node.import_or_stash_valid_block(&blk, tick).await?;
            apply_fork_choice_with_deep_reorg(
                &node.chain,
                tip,
                node.genesis_hash,
                node.genesis_hash,
            )
            .await
            .map_err(|e| InvariantViolation::HarnessError(format!("setup FCU: {e}")))?;
            node.finalize_wal_frame(tick).await?;
        }
    }

    // Build a valid height-3 child block (NOT yet FCU'd onto either node!).
    let higher_block = dag
        .build_child_block(tip, 12, &mut dag_rng, &mut oracle)
        .await
        .map_err(InvariantViolation::HarnessError)?;
    let higher_hash = higher_block.hash();
    assert_eq!(higher_block.header.number, 3);

    // 1. Honest node: passes checks 1-3, executes `add_block_pipeline` as a side branch,
    //    stores the block, keeps canonical head pinned at height 2, and returns `Ok(false)`.
    let honest_accepted = honest_node
        .handle_byzantine_stale_pivot(&higher_block, 3, false, 3)
        .await?;
    if honest_accepted {
        return Err(InvariantViolation::HarnessError(
            "honest node falsely classified higher side-branch validation as canonical head switch!"
                .into(),
        ));
    }
    let honest_latest = honest_node
        .store
        .get_latest_block_number()
        .map_err(|e| InvariantViolation::HarnessError(format!("honest latest: {e}")))?;
    if honest_latest != 2 {
        return Err(InvariantViolation::HarnessError(format!(
            "honest node canonical head moved from 2 to {honest_latest} without FCU!"
        )));
    }
    let side_stored = honest_node
        .store
        .get_block_header_by_hash(higher_hash)
        .map_err(|e| InvariantViolation::HarnessError(format!("honest side header: {e}")))?
        .is_some();
    if !side_stored {
        return Err(InvariantViolation::HarnessError(
            "honest node failed to reach add_block_pipeline higher-side-branch validation path!"
                .into(),
        ));
    }

    // 2. Buggy node: executes unsolicited FCU onto height 3 -> genuine head transition 2 -> 3!
    let buggy_accepted = buggy_node
        .handle_byzantine_stale_pivot(&higher_block, 3, true, 3)
        .await?;
    if !buggy_accepted {
        return Err(InvariantViolation::HarnessError(
            "buggy node failed to report genuine 2 -> 3 unsolicited canonical head switch!".into(),
        ));
    }
    Ok(())
}
