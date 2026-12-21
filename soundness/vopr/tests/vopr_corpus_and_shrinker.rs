#![forbid(unsafe_code)]
#![recursion_limit = "256"]

//! `P1.G2` Integration Tests: Auto-Shrinking Delta-Minimizer, Regression Corpus
//! Replay (`soundness/corpus/vopr/`), and Parallel Deterministic Seed-Sweep Runner.

use std::collections::BTreeSet;
use std::path::PathBuf;

use ethrex_common::H256;
use ethrex_soundness_vopr::{
    ByzantineAttackKind, FixtureReplayOutcome, InvalidMutation, PlantedBug, SwarmConfig,
    VoprAction, VoprRegressionFixture, VoprSweepConfig, delta_minimize_action_tape,
    delta_minimize_failure, execute_action_tape, replay_corpus_dir, run_vopr_sweep,
};
use tempfile::TempDir;

fn corpus_vopr_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("corpus")
        .join("vopr")
}

/// Replays EVERY JSON regression fixture checked into `soundness/corpus/vopr/`, verifies
/// exact fixture inventory (2 clean golden-digest fixtures + 4 distinct planted-bug
/// reproducers), double-replays BOTH clean fixtures, verifies `power_cut_partial_wal`
/// reachability on the partial-WAL fixture, and verifies fail-closed schema/unplanted guards.
#[tokio::test]
async fn vopr_corpus_replays_all_json_fixtures_in_soundness_corpus_vopr() {
    let dir = corpus_vopr_dir();
    let reports = replay_corpus_dir(&dir)
        .await
        .unwrap_or_else(|e| panic!("corpus replay failed for {}: {e}", dir.display()));

    assert!(
        reports.len() >= 6,
        "expected >= 6 checked-in regression fixtures in {}, found {}",
        dir.display(),
        reports.len()
    );

    let mut clean_fixtures = Vec::new();
    let mut planted_bugs_seen = BTreeSet::new();
    let mut partial_wal_fixture_verified = false;

    for rep in &reports {
        match &rep.outcome {
            FixtureReplayOutcome::CleanPassed {
                run_digest,
                final_height,
                coverage,
                ..
            } => {
                assert!(
                    rep.fixture.expected_run_digest.is_some(),
                    "clean fixture {} must record a golden expected_run_digest",
                    rep.path.display()
                );
                assert!(
                    rep.fixture.expected_final_height.is_some(),
                    "clean fixture {} must record a golden expected_final_height",
                    rep.path.display()
                );
                assert_eq!(rep.fixture.expected_run_digest, Some(*run_digest));
                assert_eq!(rep.fixture.expected_final_height, Some(*final_height));

                if rep
                    .path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.contains("competing_payloads"))
                {
                    let partial_wal_verified = coverage
                        .entries
                        .get("power_cut_partial_wal")
                        .map(|s| s.independently_verified)
                        .unwrap_or(0);
                    assert!(
                        partial_wal_verified >= 1,
                        "partial-WAL clean fixture {} must genuinely reach power_cut_partial_wal (verified={partial_wal_verified})",
                        rep.path.display()
                    );
                    partial_wal_fixture_verified = true;
                }
                clean_fixtures.push((rep.fixture.clone(), *run_digest, *final_height));
            }
            FixtureReplayOutcome::PlantedViolationReproduced { planted_bug, .. } => {
                assert_eq!(rep.fixture.planted_bug, Some(*planted_bug));
                assert!(
                    rep.fixture.minimized_action_count < rep.fixture.original_action_count,
                    "shrunk failure fixture {} must be strictly smaller than original ({} vs {})",
                    rep.path.display(),
                    rep.fixture.minimized_action_count,
                    rep.fixture.original_action_count
                );
                planted_bugs_seen.insert(*planted_bug);
            }
        }
    }

    assert!(
        clean_fixtures.len() >= 2,
        "expected >= 2 clean convergence fixtures in corpus, got {}",
        clean_fixtures.len()
    );
    assert!(
        partial_wal_fixture_verified,
        "expected competing_payloads clean fixture to verify power_cut_partial_wal"
    );
    for required_bug in [
        PlantedBug::SkippedReorgRollback,
        PlantedBug::AcceptInvalidReceiptsRoot,
        PlantedBug::AcceptByzantineStalePivot,
        PlantedBug::DropDurableWriteOnPowerCut,
    ] {
        assert!(
            planted_bugs_seen.contains(&required_bug),
            "missing required minimized planted-bug fixture for {required_bug:?} in {}",
            dir.display()
        );
    }

    // Double-replay determinism check on ALL checked-in clean fixtures.
    for (fixture, first_digest, first_height) in &clean_fixtures {
        let rerun = fixture
            .replay()
            .await
            .unwrap_or_else(|e| panic!("clean fixture determinism rerun failed: {e}"));
        match rerun {
            FixtureReplayOutcome::CleanPassed {
                run_digest,
                final_height,
                ..
            } => {
                assert_eq!(run_digest, *first_digest);
                assert_eq!(final_height, *first_height);
            }
            other => panic!("expected CleanPassed on rerun, got {other:?}"),
        }
    }

    // Fail-closed negative probes: golden-digest drift, schema errors, unknown fields,
    // bounds/overflow hazards, and unplanted failure fixtures.
    let sample_clean = clean_fixtures[0].0.clone();

    // 1. Drifted golden digest must fail replay!
    let mut drifted_digest = sample_clean.clone();
    drifted_digest.expected_run_digest = Some(H256::repeat_byte(0x99));
    assert!(
        drifted_digest.replay().await.is_err(),
        "drifted expected_run_digest must fail clean fixture replay"
    );

    // 2. Unsupported schema_version rejected.
    let mut bad_version = sample_clean.clone();
    bad_version.schema_version = 999;
    let raw_bad_ver = serde_json::to_string(&bad_version).expect("serialize bad version");
    assert!(VoprRegressionFixture::from_json_str(&raw_bad_ver).is_err());

    // 3. Unknown JSON field rejected (`#[serde(deny_unknown_fields)]`).
    let mut val = serde_json::to_value(&sample_clean).expect("to_value");
    if let Some(obj) = val.as_object_mut() {
        obj.insert("unexpected_extra_field".to_string(), serde_json::json!(42));
    }
    let raw_unknown = serde_json::to_string(&val).expect("serialize unknown field");
    assert!(
        VoprRegressionFixture::from_json_str(&raw_unknown).is_err(),
        "unknown JSON fields must be rejected fail-closed"
    );

    // 4. Empty actions rejected.
    let mut empty_actions = sample_clean.clone();
    empty_actions.actions.clear();
    empty_actions.minimized_action_count = 0;
    empty_actions.minimized_fault_count = 0;
    let raw_empty = serde_json::to_string(&empty_actions).expect("serialize empty actions");
    assert!(VoprRegressionFixture::from_json_str(&raw_empty).is_err());

    // 5. Mismatched action count rejected.
    let mut mismatched_count = sample_clean.clone();
    mismatched_count.minimized_action_count += 1;
    let raw_mismatch = serde_json::to_string(&mismatched_count).expect("serialize count mismatch");
    assert!(VoprRegressionFixture::from_json_str(&raw_mismatch).is_err());

    // 6. Seed mismatch and overflow/out-of-bounds action parameters rejected.
    let mut bad_seed = sample_clean.clone();
    bad_seed.config.seed = bad_seed.seed.wrapping_add(1);
    assert!(bad_seed.validate().is_err());

    let mut overflow_skip = sample_clean.clone();
    overflow_skip.actions[0] = VoprAction::ExtendCanonical {
        count: 1,
        slot_skip_seconds: u64::MAX,
    };
    assert!(overflow_skip.validate().is_err());

    let mut invalid_node_id = sample_clean.clone();
    invalid_node_id.actions[0] = VoprAction::FlushStorage {
        node_id: invalid_node_id.config.honest_nodes,
    };
    assert!(invalid_node_id.validate().is_err());

    // 7. Planted bug without expected_violation rejected.
    let mut planted_without_sig = sample_clean.clone();
    planted_without_sig.planted_bug = Some(PlantedBug::SkippedReorgRollback);
    planted_without_sig.expected_violation = None;
    planted_without_sig.expected_run_digest = None;
    planted_without_sig.expected_final_height = None;
    let raw_planted_no_sig =
        serde_json::to_string(&planted_without_sig).expect("serialize missing expected_violation");
    assert!(VoprRegressionFixture::from_json_str(&raw_planted_no_sig).is_err());

    // 8. Unplanted failure artifact (`planted_bug: None, expected_violation: Some`) MUST fail
    //    replay (never treated as a passing regression until fixed and promoted to clean!).
    let mut unplanted_failure = sample_clean;
    unplanted_failure.planted_bug = None;
    unplanted_failure.expected_run_digest = None;
    unplanted_failure.expected_final_height = None;
    unplanted_failure.expected_violation =
        Some(ethrex_soundness_vopr::SerializedViolationSignature {
            kind_tag: "OracleStateMismatch".to_string(),
            reason: "storage".to_string(),
            node_id: Some(0),
            mutation: None,
        });
    assert!(
        unplanted_failure.replay().await.is_err(),
        "unplanted failure fixture MUST fail replay until fixed and promoted to clean"
    );
}

/// Proves the 5-phase delta-minimization shrinker catches real planted bugs, strictly
/// shrinks BOTH action count AND action parameters to a non-empty 1-minimal reproducer,
/// serializes cleanly to JSON, reloads from disk, and replays to the exact `ViolationSignature`.
#[tokio::test]
async fn vopr_delta_minimizer_catches_shrinks_and_serializes_planted_failures() {
    let tmp = TempDir::new().expect("tempdir");

    // 1. Seeded 24-step planted bug (`SkippedReorgRollback`): shrink, assert exact minimal
    //    tape & parameters, prove 1-minimality directly, and round-trip through JSON on disk.
    let seed_reorg = 0xbaad_f00d_4242u64;
    let min_reorg = delta_minimize_failure(seed_reorg, 24, Some(PlantedBug::SkippedReorgRollback))
        .await
        .unwrap_or_else(|e| panic!("delta_minimize_failure(SkippedReorgRollback) failed: {e}"));

    assert_eq!(min_reorg.original_action_count, 24);
    assert_eq!(min_reorg.original_fault_count, 18);
    assert_eq!(min_reorg.minimized_fault_count, 1);
    assert_eq!(
        min_reorg.minimized_actions,
        vec![
            VoprAction::ExtendCanonical {
                count: 1,
                slot_skip_seconds: 0,
            },
            VoprAction::Reorg {
                depth: 1,
                extra_blocks: 1,
            },
        ]
    );
    assert_eq!(min_reorg.violation.kind_tag(), "FlatStateCacheMismatch");

    // Directly prove non-empty 1-minimality: dropping ANY single action must cease reproducing.
    let target_sig = min_reorg.violation.signature();
    for drop_idx in 0..min_reorg.minimized_actions.len() {
        let mut trimmed = min_reorg.minimized_actions.clone();
        trimmed.remove(drop_idx);
        let res = execute_action_tape(
            min_reorg.seed,
            &min_reorg.config,
            &trimmed,
            Some(PlantedBug::SkippedReorgRollback),
        )
        .await;
        let still_matches = matches!(res, Err(v) if v.signature() == target_sig);
        assert!(
            !still_matches,
            "minimized tape was NOT 1-minimal: dropping action[{drop_idx}] ({:?}) still reproduced {target_sig:?}",
            min_reorg.minimized_actions[drop_idx]
        );
    }

    // Serialize -> reload -> replay round-trip.
    let fixture = VoprRegressionFixture::from_minimized(
        "Planted SkippedReorgRollback shrinker proof",
        &min_reorg,
        Some(PlantedBug::SkippedReorgRollback),
    );
    let path = tmp.path().join(fixture.default_filename());
    fixture
        .write_atomic(&path)
        .unwrap_or_else(|e| panic!("write_atomic failed: {e}"));
    let reloaded = VoprRegressionFixture::load_from_file(&path)
        .unwrap_or_else(|e| panic!("load_from_file failed: {e}"));
    assert_eq!(reloaded, fixture);
    let replay_outcome = reloaded
        .replay()
        .await
        .unwrap_or_else(|e| panic!("reloaded fixture replay failed: {e}"));
    match replay_outcome {
        FixtureReplayOutcome::PlantedViolationReproduced {
            planted_bug,
            signature,
            ..
        } => {
            assert_eq!(planted_bug, PlantedBug::SkippedReorgRollback);
            assert!(signature.matches(&target_sig));
        }
        other => panic!("expected PlantedViolationReproduced, got {other:?}"),
    }

    // 2. Non-vacuous Phase 4 parameter-simplification proof on an inflated multi-fault
    //    `SkippedReorgRollback` tape: BOTH surviving actions MUST have their parameters
    //    strictly simplified (`count: 4, slot_skip_seconds: 24 -> count: 1, slot_skip_seconds: 0`
    //    AND `depth: 3, extra_blocks: 3 -> depth: 1, extra_blocks: 1`), which would FAIL if
    //    Phase 4 were removed!
    let synth_seed = 0x51a7_c0de_2026u64;
    let synth_cfg = SwarmConfig::from_seed(synth_seed);
    let inflated_tape = vec![
        VoprAction::ExtendCanonical {
            count: 4,
            slot_skip_seconds: 24,
        },
        VoprAction::PartitionNode { node_id: 1 },
        VoprAction::ByzantineAttack {
            peer_id: 0,
            kind: ByzantineAttackKind::TruncatedHeaderChain,
            target_node: 0,
        },
        VoprAction::HealPartitions,
        VoprAction::FlushStorage { node_id: 0 },
        VoprAction::DeliverInvalidBlock {
            mutation: InvalidMutation::CorruptReceiptsRoot,
        },
        VoprAction::Reorg {
            depth: 3,
            extra_blocks: 3,
        },
    ];
    let min_synth = delta_minimize_action_tape(
        synth_seed,
        &synth_cfg,
        &inflated_tape,
        inflated_tape.len(),
        Some(PlantedBug::SkippedReorgRollback),
    )
    .await
    .unwrap_or_else(|e| panic!("delta_minimize_action_tape(SkippedReorgRollback) failed: {e}"));

    assert_eq!(min_synth.violation.kind_tag(), "FlatStateCacheMismatch");
    assert_eq!(min_synth.original_fault_count, 4);
    assert_eq!(min_synth.minimized_fault_count, 1);
    assert_eq!(
        min_synth.minimized_actions,
        vec![
            VoprAction::ExtendCanonical {
                count: 1,
                slot_skip_seconds: 0,
            },
            VoprAction::Reorg {
                depth: 1,
                extra_blocks: 1,
            },
        ],
        "Phase 4 MUST simplify BOTH ExtendCanonical(4, 24) -> (1, 0) AND Reorg(3, 3) -> (1, 1)"
    );
}

/// Proves the parallel multi-seed sweep runner produces 100% bit-identical
/// `aggregate_digest`, `per_seed_digests`, `VoprStats` (including all L2 fields), and
/// `SometimesCoverageRegistry` across `--threads 1` and `--threads 3`.
#[test]
fn vopr_parallel_seed_sweep_is_thread_count_independent_and_deterministic() {
    let cfg_t1 = VoprSweepConfig {
        start_seed: 0x1000_0001,
        seed_count: 6,
        steps: 14,
        threads: 1,
        planted_bug: None,
        corpus_dir: None,
        require_sometimes_coverage: false,
        stop_on_first_failure: false,
    };
    let mut cfg_t3 = cfg_t1.clone();
    cfg_t3.threads = 3;

    let s1 = run_vopr_sweep(&cfg_t1).unwrap_or_else(|e| panic!("threads=1 sweep failed: {e}"));
    let s3 = run_vopr_sweep(&cfg_t3).unwrap_or_else(|e| panic!("threads=3 sweep failed: {e}"));

    assert_eq!(s1.passed_seeds, 6);
    assert_eq!(s1.failed_seeds, 0);
    assert_eq!(s3.passed_seeds, 6);
    assert_eq!(s3.failed_seeds, 0);
    assert_eq!(s1.aggregate_digest, s3.aggregate_digest);
    assert_eq!(s1.per_seed_digests, s3.per_seed_digests);
    assert_eq!(s1.stats, s3.stats);
    assert!(!s1.stats.l2_report.observer_heights.is_empty());
    assert_ne!(s1.stats.l2_report.state_digest, H256::zero());
}

/// Proves the parallel sweep runner catches a planted bug, automatically delta-minimizes
/// the failing seed, dumps a deterministic JSON regression fixture to `--corpus-dir` (plus
/// compact JSON for CI logs), and that the dumped corpus replays cleanly to the exact signature.
#[tokio::test]
async fn vopr_sweep_auto_shrinks_and_dumps_failing_seed_to_corpus_dir() {
    let tmp = TempDir::new().expect("tempdir");
    let cfg = VoprSweepConfig {
        start_seed: 0xbaad_f00d_4242,
        seed_count: 2,
        steps: 24,
        threads: 2,
        planted_bug: Some(PlantedBug::AcceptInvalidReceiptsRoot),
        corpus_dir: Some(tmp.path().to_path_buf()),
        require_sometimes_coverage: false,
        stop_on_first_failure: false,
    };

    let summary = run_vopr_sweep(&cfg).unwrap_or_else(|e| panic!("sweep failed: {e}"));
    assert!(
        summary.failed_seeds >= 1,
        "expected planted bug to fail at least one seed in sweep"
    );
    assert!(
        summary.failures.iter().any(|f| f.seed == 0xbaad_f00d_4242),
        "expected seed 0xbaad_f00d_4242 to be caught by planted bug sweep"
    );
    assert!(
        summary.check_gate(&cfg).is_err(),
        "check_gate MUST fail when any seed failed"
    );

    let dumped_paths: Vec<PathBuf> = summary
        .failures
        .iter()
        .filter_map(|f| {
            assert!(
                f.shrink_error.is_none(),
                "unexpected shrink error on seed {:#x}: {:?}",
                f.seed,
                f.shrink_error
            );
            assert!(
                f.fixture_json.is_some(),
                "dumped sweep failure must include compact fixture_json for CI logs"
            );
            assert!(
                f.minimized_action_count < f.original_action_count,
                "sweep failure on seed {:#x} must be shrunk ({} -> {})",
                f.seed,
                f.original_action_count,
                f.minimized_action_count
            );
            f.fixture_path.clone()
        })
        .collect();
    assert!(
        !dumped_paths.is_empty(),
        "expected at least one auto-dumped JSON fixture in {}",
        tmp.path().display()
    );
    for p in &dumped_paths {
        assert!(
            p.is_file(),
            "dumped fixture does not exist: {}",
            p.display()
        );
    }

    // Replay the entire dumped temp corpus directory and verify every artifact reproduces!
    let replayed = replay_corpus_dir(tmp.path())
        .await
        .unwrap_or_else(|e| panic!("replaying auto-dumped corpus failed: {e}"));
    assert_eq!(replayed.len(), dumped_paths.len());
    for rep in replayed {
        match rep.outcome {
            FixtureReplayOutcome::PlantedViolationReproduced {
                planted_bug,
                signature,
                ..
            } => {
                assert_eq!(planted_bug, PlantedBug::AcceptInvalidReceiptsRoot);
                assert_eq!(signature.kind_tag, "InvalidBlockAccepted");
                assert_eq!(
                    signature.mutation,
                    Some(InvalidMutation::CorruptReceiptsRoot)
                );
            }
            other => panic!("expected PlantedViolationReproduced, got {other:?}"),
        }
    }
}
