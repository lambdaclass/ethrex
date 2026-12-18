#![forbid(unsafe_code)]
#![recursion_limit = "256"]

//! TigerBeetle-Style Deterministic VOPR (`ethrex-soundness-vopr`) for `ethrex`.
//!
//! Unifies four coupled chaos fault domains under a single deterministic 64-bit seed:
//! - [`fault_storage`]: Volatile page-cache fault-injecting `StorageBackend` + power-cut reboots.
//! - [`corpus`]: Real-EVM `Blockchain`/`Store` block DAG builder, isolated serial reference,
//!   pure-Rust `IndependentSlotModel`, and real `ethrex_trie::verify_range` proof builder.
//! - [`network`]: Deterministic P2P network with hard partitions, peer-to-peer sync batches,
//!   delays/reordering, and Byzantine peers.
//! - [`l2_sim`]: Real `spawned 0.9.2` (`--cfg spawned_sim`) L2 Sequencer ↔ Chaos L1 actor sim.
//! - [`engine`]: Coupled VOPR runner, continuous invariant checker, 5-mutant planted-bug gate,
//!   and failure signature model.
//! - [`shrink`]: Multi-pass delta-minimization failure shrinker (`ddmin` + 1-minimal +
//!   parameter simplification) and versioned JSON regression fixture serialization/replay.
//! - [`sweep`]: High-throughput parallel deterministic multi-seed sweep runner with automatic
//!   failure shrinking and corpus artifact dumping.

pub mod corpus;
pub mod engine;
pub mod fault_storage;
pub mod l2_sim;
pub mod network;
pub mod rng;
pub mod shrink;
pub mod sweep;

pub use corpus::{
    AccountRangeProof, ChainDagBuilder, IndependentSlotModel, InvalidMutation, OracleBlockRecord,
    ReferenceOracle,
};
pub use engine::{
    ByzantineAttackKind, CoverageStage, InvariantViolation, MinimizedFailure, PlantedBug,
    SometimesCoverageRegistry, VOPR_COMMIT_THRESHOLD, ViolationSignature, VoprAction, VoprReport,
    VoprStats, execute_action_tape, generate_action_tape, minimize_failure, run_vopr_seed,
    verify_all_planted_bugs, verify_higher_side_branch_does_not_switch_head,
};
pub use fault_storage::{
    FaultInjectingStorage, PersistedCanonicalSnapshot, PowerCutMode, PowerCutReport,
    ReadBitflipRule,
};
pub use l2_sim::{
    CommitterFaultConfig, HistoryRecorder, L2ChaosCluster, L2SimReport, L2Violation,
    run_l2_chaos_sim, verify_direct_watchdog_detects_long_turn,
    verify_linearizability_model_rejects_illegal_histories,
};
pub use network::{ByzantinePayload, NetEnvelope, NetMessage, SimulatedNetwork};
pub use rng::{SwarmConfig, VoprRng};
pub use shrink::{
    CorpusFixtureReport, FixtureReplayOutcome, SerializedViolationSignature,
    VOPR_FIXTURE_SCHEMA_VERSION, VoprRegressionFixture, count_fault_injections,
    delta_minimize_action_tape, delta_minimize_failure, replay_corpus_dir,
};
pub use sweep::{VoprSweepConfig, VoprSweepFailure, VoprSweepSummary, run_vopr_sweep};
