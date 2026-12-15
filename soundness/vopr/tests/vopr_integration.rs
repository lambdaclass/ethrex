#![forbid(unsafe_code)]
#![recursion_limit = "256"]

//! End-to-end integration tests and `--cfg spawned_sim` deterministic actor tests
//! for `ethrex-soundness-vopr`.

use ethrex_soundness_vopr::{
    CommitterFaultConfig, FaultInjectingStorage, L2ChaosCluster, L2Violation, PlantedBug,
    SwarmConfig, VoprAction, execute_action_tape, minimize_failure, run_l2_chaos_sim,
    run_vopr_seed, verify_all_planted_bugs, verify_direct_watchdog_detects_long_turn,
    verify_higher_side_branch_does_not_switch_head,
    verify_linearizability_model_rejects_illegal_histories,
};
use ethrex_storage::api::StorageBackend;

/// Proves a single 64-bit seed (including repeated power-cut reboots!) produces 100%
/// bit-for-bit identical canonical tips, surviving batch counts, stats, and digest.
#[tokio::test]
async fn vopr_single_seed_and_repeated_reboots_are_bit_for_bit_deterministic() {
    let seed = 0x51a7_cafe_beef_0001;
    let run1 = run_vopr_seed(seed, 24, None)
        .await
        .unwrap_or_else(|e| panic!("run 1 failed: {e}"));
    let run2 = run_vopr_seed(seed, 24, None)
        .await
        .unwrap_or_else(|e| panic!("run 2 failed: {e}"));

    assert_eq!(run1.run_digest, run2.run_digest);
    assert_eq!(run1, run2);
    assert!(run1.stats.valid_blocks_built >= 4);
    assert!(run1.stats.mpt_reconstructions_verified >= 3);
    assert!(run1.stats.flat_cache_checks_passed >= 3);

    // Explicit regression check for Codex-identified signer-derivation collision seed 0x2440
    // and weight-overflow seed 68!
    for reg_seed in [0x2440u64, 68u64] {
        let a = run_vopr_seed(reg_seed, 20, None)
            .await
            .unwrap_or_else(|e| panic!("regression seed {reg_seed:#x} failed: {e}"));
        let b = run_vopr_seed(reg_seed, 20, None)
            .await
            .unwrap_or_else(|e| panic!("regression seed {reg_seed:#x} rerun failed: {e}"));
        assert_eq!(a.run_digest, b.run_digest);
    }
}

/// Runs a multi-seed swarm sweep exercising deep reorgs (up to 16), production deep-reorg
/// overlay path (`VOPR_COMMIT_THRESHOLD = 4`), power-cut reboots, volatile drops, peer-to-peer
/// sync, Byzantine peer attacks (incl. real `verify_range` proofs), invalid blocks, and L2 chaos.
#[tokio::test]
async fn vopr_multi_seed_coupled_chaos_sweep_converges() {
    let mut total_blocks = 0u64;
    let mut total_reorgs = 0u64;
    let mut total_crashes = 0u64;
    let mut total_invalid_rejected = 0u64;
    let mut total_byzantine_rejected = 0u64;
    let mut total_peer_syncs = 0u64;
    let mut total_competing = 0u64;
    let mut total_witnesses = 0u64;
    let mut total_l2_batches = 0usize;

    for seed in 1u64..=8u64 {
        let report = run_vopr_seed(seed.wrapping_mul(0x9e37_79b9), 24, None)
            .await
            .unwrap_or_else(|e| panic!("seed {seed} failed: {e}"));
        assert_eq!(
            report.stats.invalid_node_checks,
            report.stats.invalid_node_rejections
        );
        assert_eq!(
            report.stats.byzantine_attacks_delivered,
            report.stats.byzantine_attacks_rejected
        );
        total_blocks += report.stats.valid_blocks_built;
        total_reorgs += report.stats.shallow_reorgs + report.stats.deep_reorgs;
        total_crashes += report.stats.power_cut_reboots;
        total_invalid_rejected += report.stats.invalid_node_rejections;
        total_byzantine_rejected += report.stats.byzantine_attacks_rejected;
        total_peer_syncs += report.stats.peer_sync_batches_delivered;
        total_competing += report.stats.competing_payloads_built;
        total_witnesses += report.stats.stateless_witnesses_verified;
        total_l2_batches += report.stats.l2_report.canonical_batches_committed;
    }

    assert!(
        total_blocks >= 30,
        "expected >=30 valid blocks, got {total_blocks}"
    );
    assert!(total_reorgs >= 4, "expected >=4 reorgs, got {total_reorgs}");
    assert!(
        total_crashes >= 2,
        "expected >=2 power-cut reboots, got {total_crashes}"
    );
    assert!(
        total_invalid_rejected >= 6,
        "expected >=6 rejected invalid blocks, got {total_invalid_rejected}"
    );
    assert!(
        total_byzantine_rejected >= 2,
        "expected >=2 rejected Byzantine attacks, got {total_byzantine_rejected}"
    );
    assert!(
        total_peer_syncs >= 2,
        "expected >=2 P2P sync batches, got {total_peer_syncs}"
    );
    assert!(
        total_competing >= 2,
        "expected >=2 competing build_payload pairs, got {total_competing}"
    );
    assert!(
        total_witnesses >= 4,
        "expected >=4 stateless witnesses verified, got {total_witnesses}"
    );
    assert!(
        total_l2_batches >= 4,
        "expected >=4 committed L2 batches, got {total_l2_batches}"
    );
}

/// Explicitly exercises a deep 12-block reorg past `VOPR_COMMIT_THRESHOLD = 4` (proving
/// production `stash_accepted_block` + `reorg_apply_deep` + `Overlay::from_journal`
/// actually executes!), followed by power-cut reboot + P2P peer sync + catch-up!
#[tokio::test]
async fn vopr_explicit_deep_reorg_and_power_cut_recovery() {
    let seed = 0xdee9_1212_0001;
    let config = SwarmConfig {
        seed,
        honest_nodes: 3,
        byzantine_peers: 1,
        max_reorg_depth: 16,
        payload_cadence: 1,
        reorg_prob_pct: 30,
        invalid_block_prob_pct: 20,
        missed_slot_prob_pct: 10,
        partition_prob_pct: 10,
        reorder_delay_prob_pct: 20,
        crash_prob_pct: 20,
        volatile_drop_all_prob_pct: 50,
        byzantine_attack_prob_pct: 30,
        l2_l1_reorg_prob_pct: 25,
        l2_gas_spike_prob_pct: 20,
        l2_stale_rpc_prob_pct: 25,
        l2_tx_drop_prob_pct: 20,
    };

    let tape = vec![
        VoprAction::ExtendCanonical {
            count: 14,
            slot_skip_seconds: 0,
        },
        VoprAction::FlushStorage { node_id: 1 },
        VoprAction::PartitionNode { node_id: 2 },
        VoprAction::Reorg {
            depth: 12,
            extra_blocks: 2,
        },
        VoprAction::PowerCutReboot {
            node_id: 1,
            drop_all_unsynced: true,
            keep_prefix_pct: 0,
        },
        VoprAction::HealPartitions,
        VoprAction::ExtendCanonical {
            count: 2,
            slot_skip_seconds: 24,
        },
    ];

    let report = execute_action_tape(seed, &config, &tape, None)
        .await
        .unwrap_or_else(|e| panic!("deep reorg + reboot failed: {e}"));
    assert_eq!(report.stats.deep_reorgs, 1);
    assert_eq!(
        report.stats.stashed_branch_reorgs, 1,
        "depth-12 reorg with commit_threshold=4 MUST enter production stash + reorg_apply_deep!"
    );
    assert_eq!(
        report.stats.journal_overlay_reorgs, 1,
        "depth-12 reorg above committed edge MUST enter journal-overlay deep reorg path!"
    );
    assert_eq!(report.stats.post_reorg_witnesses_verified, 1);
    assert_eq!(report.stats.max_reorg_depth_observed, 12);
    assert_eq!(report.stats.power_cut_reboots, 1);
    assert!(report.stats.peer_sync_batches_delivered >= 2);
    assert!(report.stats.integrity_checks_passed >= 1);
    assert!(report.stats.bitflip_probes_caught >= 1);
    assert_eq!(report.final_canonical_height, 18);
}

/// Deterministic Block Production & Stateless Proving Parity regression test:
/// exercises competing `build_payload` candidates + mempool admission rejection & future-nonce
/// retention + reorg + crash reboot + `ExecutionWitness` generation & guest-program
/// `validate_blocks_statelessly`!
#[tokio::test]
async fn vopr_competing_build_payload_and_stateless_witness_parity() {
    let seed = 0x2026_b10c_9900;
    let config = SwarmConfig::from_seed(seed);
    let tape = vec![
        VoprAction::ExtendCanonical {
            count: 2,
            slot_skip_seconds: 0,
        },
        VoprAction::BuildCompetingPayloadsAndProve { builder_node: 0 },
        VoprAction::FlushStorage { node_id: 0 },
        VoprAction::BuildCompetingPayloadsAndProve { builder_node: 1 },
        VoprAction::Reorg {
            depth: 2,
            extra_blocks: 1,
        },
        VoprAction::PowerCutReboot {
            node_id: 0,
            drop_all_unsynced: false,
            keep_prefix_pct: 50,
        },
        VoprAction::BuildCompetingPayloadsAndProve { builder_node: 0 },
    ];
    let r1 = execute_action_tape(seed, &config, &tape, None)
        .await
        .unwrap_or_else(|e| panic!("competing build + witness parity failed: {e}"));
    let r2 = execute_action_tape(seed, &config, &tape, None)
        .await
        .unwrap_or_else(|e| panic!("competing build + witness parity rerun failed: {e}"));
    assert_eq!(r1.run_digest, r2.run_digest);
    assert_eq!(r1.stats.competing_payloads_built, 3);
    assert_eq!(r1.stats.post_reorg_witnesses_verified, 1);
    assert_eq!(r1.stats.stateless_witnesses_verified, 4);
    assert_eq!(r1.stats.power_cut_reboots, 1);
}

/// Regression test for Codex-identified seed-44 5-step counterexample:
/// a Byzantine `StalePivot` arriving BEFORE any reorg MUST still construct a genuine orphan
/// pivot and MUST fail loudly when `AcceptByzantineStalePivot` is planted!
#[tokio::test]
async fn vopr_stale_pivot_before_reorg_seed44_is_caught() {
    let err = run_vopr_seed(44, 5, Some(PlantedBug::AcceptByzantineStalePivot))
        .await
        .expect_err("seed 44 with AcceptByzantineStalePivot MUST be caught even before any reorg!");
    assert_eq!(err.kind_tag(), "ByzantinePayloadAccepted");
}

/// Regression test for Codex-identified seed-2993 partitioned stale-pivot counterexample:
/// a clean partitioned node lagging behind the global oracle MUST NOT trigger a false
/// `ByzantinePayloadAccepted` violation (recipient-relative stale pivot + canonical-head
/// switch check), while `AcceptByzantineStalePivot` on the exact same seed MUST be caught!
#[tokio::test]
async fn vopr_partitioned_stale_pivot_seed2993_clean_and_mutant() {
    let clean = run_vopr_seed(2993, 16, None)
        .await
        .unwrap_or_else(|e| panic!("seed 2993 clean run must pass without false positive: {e}"));
    assert!(
        clean.stats.byzantine_attacks_rejected >= 1,
        "seed 2993 must exercise Byzantine stale-pivot rejection"
    );

    let err = run_vopr_seed(2993, 16, Some(PlantedBug::AcceptByzantineStalePivot))
        .await
        .expect_err("seed 2993 with AcceptByzantineStalePivot MUST be caught!");
    assert_eq!(err.kind_tag(), "ByzantinePayloadAccepted");
}

/// Regression test for Codex-identified seed-2269 counterexample AND direct higher-side-branch
/// validation path:
/// 1. Seed `2269` (10 steps): clean run passes; `AcceptByzantineStalePivot` mutant MUST exclude
///    node 1's existing canonical head, perform a genuine pre->post canonical head transition,
///    and fail with `ByzantinePayloadAccepted`.
/// 2. Higher-side-branch direct probe: honest node at height 2 receiving a valid unsolicited
///    height-3 child validates it via `add_block_pipeline` WITHOUT moving canonical head (returns
///    `Ok(false)`), while the mutant genuinely switches head `2 -> 3` (returns `Ok(true)`).
#[tokio::test]
async fn vopr_stale_pivot_seed2269_and_higher_side_branch_non_switch() {
    verify_higher_side_branch_does_not_switch_head()
        .await
        .unwrap_or_else(|e| panic!("higher-side-branch non-switch verification failed: {e}"));

    let clean = run_vopr_seed(2269, 10, None)
        .await
        .unwrap_or_else(|e| panic!("seed 2269 clean run must pass: {e}"));
    assert!(
        clean.stats.byzantine_attacks_rejected >= 1,
        "seed 2269 must exercise Byzantine stale-pivot rejection"
    );

    let err = run_vopr_seed(2269, 10, Some(PlantedBug::AcceptByzantineStalePivot))
        .await
        .expect_err("seed 2269 with AcceptByzantineStalePivot MUST switch head and be caught!");
    assert_eq!(err.kind_tag(), "ByzantinePayloadAccepted");
}

/// Regression test for Codex-identified seed-9471 disconnected-ancestry counterexample:
/// after node 2 is partitioned across a fork/reorg and healed with only the winning canonical
/// lineage, stale-pivot selection MUST skip displaced tips whose parent chain is missing from
/// node 2's local store and synthesize a recipient-connected competing child instead (zero
/// `UnlinkedHead` / `HarnessError` on mutant; exact `ByzantinePayloadAccepted`!).
#[tokio::test]
async fn vopr_stale_pivot_disconnected_ancestry_seed9471() {
    let clean = run_vopr_seed(9471, 12, None)
        .await
        .unwrap_or_else(|e| panic!("seed 9471 clean run must pass: {e}"));
    assert!(
        clean.stats.byzantine_attacks_rejected >= 1,
        "seed 9471 must exercise Byzantine stale-pivot rejection"
    );

    let err = run_vopr_seed(9471, 12, Some(PlantedBug::AcceptByzantineStalePivot))
        .await
        .expect_err(
            "seed 9471 with AcceptByzantineStalePivot MUST be caught as ByzantinePayloadAccepted!",
        );
    assert_eq!(err.kind_tag(), "ByzantinePayloadAccepted");
}

/// Verifies `FaultInjectingStorage::arm_next_write_error` preserves write-batch atomicity
/// on transient I/O errors and succeeds cleanly upon retry.
#[test]
fn vopr_fault_storage_transient_write_error_is_atomic_and_retryable() {
    let backend = FaultInjectingStorage::open().unwrap_or_else(|e| panic!("open: {e}"));
    let mut tx = backend
        .begin_write()
        .unwrap_or_else(|e| panic!("begin_write: {e}"));
    tx.put("TEST_TABLE", b"k1", b"v1")
        .unwrap_or_else(|e| panic!("put k1: {e}"));
    tx.put("TEST_TABLE", b"k2", b"v2")
        .unwrap_or_else(|e| panic!("put k2: {e}"));

    backend.arm_next_write_error();
    assert!(tx.commit().is_err(), "armed write error must fail commit");

    // Failed commit must publish ZERO partial writes!
    let view = backend
        .begin_read()
        .unwrap_or_else(|e| panic!("begin_read: {e}"));
    assert_eq!(view.get("TEST_TABLE", b"k1").unwrap_or_default(), None);
    assert_eq!(view.get("TEST_TABLE", b"k2").unwrap_or_default(), None);

    // Retrying the same batch must retain its pending operations and commit atomically!
    tx.commit()
        .unwrap_or_else(|e| panic!("retry commit must succeed: {e}"));
    let view2 = backend
        .begin_read()
        .unwrap_or_else(|e| panic!("begin_read 2: {e}"));
    assert_eq!(
        view2.get("TEST_TABLE", b"k1").unwrap_or_default(),
        Some(b"v1".to_vec())
    );
    assert_eq!(
        view2.get("TEST_TABLE", b"k2").unwrap_or_default(),
        Some(b"v2".to_vec())
    );
    let (writes, _, errs, _) = backend.counters();
    assert_eq!((writes, errs), (1, 1));
}

/// Proves the automated planted-bug gate passes the clean control AND catches 5/5
/// realistic planted bugs with their exact expected independent invariant codes!
#[tokio::test]
async fn vopr_planted_bug_mutation_gate_kills_all_five_bugs() {
    let killed = verify_all_planted_bugs()
        .await
        .unwrap_or_else(|e| panic!("planted-bug gate failed: {e}"));
    assert_eq!(killed.len(), PlantedBug::ALL.len());
}

/// Proves the fixed-point shrinking failure minimizer shrinks a failing 24-step run down to
/// a strictly smaller 1-minimal action tape preserving the exact structured failure signature!
#[tokio::test]
async fn vopr_failure_minimizer_shrinks_failing_tape() {
    let seed = 0xbaad_f00d_4242;
    let min = minimize_failure(seed, 24, Some(PlantedBug::SkippedReorgRollback))
        .await
        .unwrap_or_else(|e| panic!("minimize_failure failed: {e}"));

    assert!(
        min.minimized_actions.len() < min.original_action_count,
        "expected minimizer to shrink {} actions, got {}",
        min.original_action_count,
        min.minimized_actions.len()
    );
    assert!(
        min.minimized_actions.len() <= 5,
        "expected minimized reorg failure <= 5 steps, got {} ({:?})",
        min.minimized_actions.len(),
        min.minimized_actions
    );

    let config = SwarmConfig::from_seed(seed);
    let replay = execute_action_tape(
        seed,
        &config,
        &min.minimized_actions,
        Some(PlantedBug::SkippedReorgRollback),
    )
    .await;
    let err = replay.expect_err("minimized tape must reproduce the planted failure");
    assert_eq!(err.signature(), min.violation.signature());
}

/// Proves `L2LedgerModel` + `spawned_test::linearizability::check` rejects deliberately
/// illegal histories (duplicate commits, skipped batches, silent double-commits).
#[test]
fn vopr_l2_linearizability_model_rejects_illegal_histories() {
    verify_linearizability_model_rejects_illegal_histories()
        .unwrap_or_else(|e| panic!("illegal history check failed: {e}"));
}

/// Real `spawned 0.9.2` deterministic PCT priority-bounded schedule exploration test:
/// explores 48 PCT (`d=3`) schedules under `RUSTFLAGS="--cfg spawned_sim --cfg tokio_unstable"`,
/// runs `Watchdog::check_now()` (detectors D1–D4) + unfiltered Porcupine linearizability, AND
/// enforces `spawned_concurrency::sometimes` reachability across all 6 L2 fault & concurrency domains!
#[spawned_concurrency::sim_test(
    explore = "pct:d=3",
    iterations = 48,
    sometimes = [
        "l2_l1_reorg_recovered",
        "l2_stale_rpc_tolerated",
        "l2_gas_spike_deferred",
        "l2_tx_drop_retried",
        "l2_deposit_batch_committed",
        "l2_concurrent_ledger_overlap"
    ]
)]
async fn spawned_sim_l2_pct_chaos_linearizable_and_live(seed: u64) {
    let report = run_l2_chaos_sim(
        seed.wrapping_add(0x0902_51a7_cafe),
        24,
        CommitterFaultConfig::default(),
    )
    .await
    .unwrap_or_else(|e| panic!("L2 PCT chaos actor sim (seed {seed:#x}) failed: {e}"));
    assert!(report.canonical_batches_committed >= 2);
    assert!(report.watchdog_checks_passed >= 24);
    assert!(report.linearizability_ops_checked >= 6);
    assert!(
        report.overlapping_ledger_pairs > 0,
        "PCT concurrent actor sim MUST record genuine overlapping ledger intervals!"
    );
}

/// Real `spawned 0.9.2` bounded-DFS schedule exploration test (`dfs:bound=2,depth=32`):
/// systematically enumerates bounded preemption interleavings of `ChaosL1Actor`,
/// `L1WatcherActor`, `L1CommitterActor`, and independent concurrent L1 clients!
#[spawned_concurrency::sim_test(explore = "dfs:bound=2,depth=32", iterations = 24)]
async fn spawned_sim_l2_bounded_dfs_linearizable(seed: u64) {
    let report = run_l2_chaos_sim(
        seed.wrapping_add(0x0902_df50_0001),
        12,
        CommitterFaultConfig::default(),
    )
    .await
    .unwrap_or_else(|e| panic!("L2 bounded-DFS actor sim (seed {seed:#x}) failed: {e}"));
    assert!(report.watchdog_checks_passed >= 12);
    assert!(report.linearizability_ops_checked >= 4);
    assert!(
        report.overlapping_ledger_pairs > 0,
        "Bounded-DFS actor sim MUST record genuine overlapping ledger intervals!"
    );
}

/// Planted-bug verification directly under `#[spawned_concurrency::sim_test]` (`--cfg spawned_sim`)
/// proving the L2 actor sim kills `L2DoubleCommitOnL1Reorg` with exact `DoubleCommit` violation
/// across 16 deterministic virtual-time scheduler seeds!
#[spawned_concurrency::sim_test(seeds = 16)]
async fn spawned_sim_l2_planted_double_commit_is_caught(seed: u64) {
    let mut rng = ethrex_soundness_vopr::VoprRng::from_seed(seed ^ 0x0902_51a7_cafe);
    let mut cluster = L2ChaosCluster::start(
        seed.wrapping_add(0x0902_51a7_cafe),
        CommitterFaultConfig {
            planted_double_commit_on_reorg: true,
            planted_stall_actor: false,
        },
    )
    .await
    .unwrap_or_else(|e| panic!("start cluster: {e}"));

    // Run 6 clean steps so at least 2 batches commit onto canonical L1, then run chaos steps
    // with high L1 reorg probability and zero tx-drop/stale-RPC masking so the planted
    // reorg double-commit MUST fire and be caught!
    let mut caught: Option<L2Violation> = None;
    for step_idx in 0..24 {
        let res = if step_idx < 6 {
            cluster.step(&mut rng, 0, 0, 0, 0).await
        } else {
            cluster.step(&mut rng, 60, 0, 0, 0).await
        };
        if let Err(v) = res {
            caught = Some(v);
            break;
        }
    }
    match caught {
        Some(L2Violation::DoubleCommit { .. }) => {}
        other => panic!(
            "planted L2 double-commit bug MUST fail with L2Violation::DoubleCommit (seed {seed:#x}), got: {other:?}"
        ),
    }
}

/// Watchdog sensitivity test under `#[spawned_concurrency::sim_test]` (`--cfg spawned_sim`):
/// proves BOTH (1) `spawned 0.9.2`'s out-of-band `Watchdog::check_now()` directly detects
/// `Detector::LongTurn` (`ReportAction::Reported`) on a wedged `L1CommitterActor` turn, AND
/// (2) `with_progress_deadline` catches the same stall as `L2Violation::ActorWatchdogStall`!
#[spawned_concurrency::sim_test(seeds = 8)]
async fn spawned_sim_l2_stalled_actor_is_caught_by_watchdog(seed: u64) {
    verify_direct_watchdog_detects_long_turn(seed.wrapping_add(0xdead_57a0))
        .await
        .unwrap_or_else(|e| panic!("direct Watchdog::check_now() D2 LongTurn probe failed: {e}"));

    let res = run_l2_chaos_sim(
        seed.wrapping_add(0xdead_57a1),
        6,
        CommitterFaultConfig {
            planted_double_commit_on_reorg: false,
            planted_stall_actor: true,
        },
    )
    .await;
    match res {
        Err(L2Violation::ActorWatchdogStall { .. }) => {}
        other => panic!(
            "stalled actor MUST be caught as L2Violation::ActorWatchdogStall (seed {seed:#x}), got: {other:?}"
        ),
    }
}

/// Non-overridable schedule-count, genuine concurrent interval overlap, distinct legal
/// operation-ordering diversity & `sometimes!()` reachability gate under `--cfg spawned_sim`:
/// invokes `spawned_rt::tasks::sim::explore` directly (completely immune to `SPAWNED_SIM_*`
/// environment overrides!) and asserts exact explored run counts, distinct schedule hashes,
/// cross-client Porcupine interval overlap (including write-write overlap), distinct legal
/// concurrent operation orderings for the EXACT same logical workload under Bounded DFS,
/// zero failures, zero replay divergences, and 100% `sometimes!()` label reachability!
#[cfg(spawned_sim)]
#[test]
fn spawned_sim_explicit_pct_and_dfs_schedule_count_gate() {
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use spawned_rt::tasks::sim::explore::{Strategy, explore};

    let pct_overlaps = Arc::new(AtomicUsize::new(0));
    let pct_write_overlaps = Arc::new(AtomicUsize::new(0));
    let pct_overlaps_cb = Arc::clone(&pct_overlaps);
    let pct_write_overlaps_cb = Arc::clone(&pct_write_overlaps);
    let pct = Strategy::parse("pct:d=3").unwrap_or_else(|e| panic!("parse pct: {e}"));
    let pct_report = explore(&pct, 0x0902_51a7, 48, &move |seed| {
        let overlaps = Arc::clone(&pct_overlaps_cb);
        let write_overlaps = Arc::clone(&pct_write_overlaps_cb);
        async move {
            let report = run_l2_chaos_sim(seed, 24, CommitterFaultConfig::default())
                .await
                .unwrap_or_else(|e| panic!("PCT seed {seed:#x} failed: {e}"));
            assert!(report.canonical_batches_committed >= 2);
            assert!(report.linearizability_ops_checked >= 6);
            assert!(
                report.overlapping_ledger_pairs > 0,
                "PCT seed {seed:#x} recorded zero cross-client overlapping ledger pairs"
            );
            overlaps.fetch_add(report.overlapping_ledger_pairs, Ordering::SeqCst);
            write_overlaps.fetch_add(report.overlapping_write_pairs, Ordering::SeqCst);
        }
    });
    assert_eq!(
        pct_report.failures, 0,
        "PCT found failure: {:?}",
        pct_report.found
    );
    assert_eq!(pct_report.runs, 48, "PCT must execute all 48 runs");
    assert!(
        pct_report.schedules >= 2,
        "PCT must explore >= 2 distinct schedules, got {}",
        pct_report.schedules
    );
    assert!(
        pct_overlaps.load(Ordering::SeqCst) > 0,
        "PCT sweep MUST record cross-client overlapping ledger intervals"
    );
    assert!(
        pct_write_overlaps.load(Ordering::SeqCst) > 0,
        "PCT sweep MUST record overlapping write-write intervals (SubmitCommit <-> MineBlock/Reorg)"
    );
    let unreached = pct_report.never(&[
        "l2_l1_reorg_recovered",
        "l2_stale_rpc_tolerated",
        "l2_gas_spike_deferred",
        "l2_tx_drop_retried",
        "l2_deposit_batch_committed",
        "l2_concurrent_ledger_overlap",
    ]);
    assert!(
        unreached.is_empty(),
        "PCT sweep left sometimes!() labels unreached: {unreached:?}"
    );

    let dfs_overlaps = Arc::new(AtomicUsize::new(0));
    let dfs_write_overlaps = Arc::new(AtomicUsize::new(0));
    let dfs_observer_heights: Arc<Mutex<BTreeSet<Vec<u64>>>> =
        Arc::new(Mutex::new(BTreeSet::new()));
    let dfs_overlaps_cb = Arc::clone(&dfs_overlaps);
    let dfs_write_overlaps_cb = Arc::clone(&dfs_write_overlaps);
    let dfs_observer_heights_cb = Arc::clone(&dfs_observer_heights);
    let dfs = Strategy::parse("dfs:bound=2,depth=32").unwrap_or_else(|e| panic!("parse dfs: {e}"));
    let dfs_report = explore(&dfs, 0x0902_df50, 24, &move |seed| {
        let overlaps = Arc::clone(&dfs_overlaps_cb);
        let write_overlaps = Arc::clone(&dfs_write_overlaps_cb);
        let obs_heights = Arc::clone(&dfs_observer_heights_cb);
        async move {
            let report = run_l2_chaos_sim(seed, 10, CommitterFaultConfig::default())
                .await
                .unwrap_or_else(|e| panic!("DFS seed {seed:#x} failed: {e}"));
            assert!(report.linearizability_ops_checked >= 4);
            assert!(
                report.overlapping_ledger_pairs > 0,
                "DFS schedule recorded zero cross-client overlapping ledger pairs"
            );
            assert_eq!(
                report.observer_heights.len(),
                10,
                "expected 10 observer height readings for 10-step DFS run"
            );
            overlaps.fetch_add(report.overlapping_ledger_pairs, Ordering::SeqCst);
            write_overlaps.fetch_add(report.overlapping_write_pairs, Ordering::SeqCst);
            if let Ok(mut guard) = obs_heights.lock() {
                guard.insert(report.observer_heights);
            }
        }
    });
    assert!(
        dfs_report.runs == 24 || dfs_report.exhausted,
        "Bounded DFS must either run full 24-run budget or exhaust bounded space (runs={}, exhausted={})",
        dfs_report.runs,
        dfs_report.exhausted
    );
    assert!(
        dfs_report.schedules >= 2,
        "Bounded DFS must explore >= 2 distinct schedule hashes, got {}",
        dfs_report.schedules
    );
    assert_eq!(
        dfs_report.failures, 0,
        "Bounded DFS found failure: {:?}",
        dfs_report.found
    );
    assert_eq!(
        dfs_report.divergences, 0,
        "Bounded DFS detected non-deterministic schedule divergence!"
    );
    assert!(
        dfs_overlaps.load(Ordering::SeqCst) > 0,
        "Bounded DFS MUST record cross-client overlapping ledger intervals"
    );
    assert!(
        dfs_write_overlaps.load(Ordering::SeqCst) > 0,
        "Bounded DFS MUST record overlapping write-write intervals (SubmitCommit <-> MineBlock/Reorg)"
    );
    let distinct_obs_vectors = dfs_observer_heights.lock().map_or(0, |g| g.len());
    assert!(
        distinct_obs_vectors >= 2,
        "Bounded DFS over a fixed logical seed MUST produce >= 2 distinct observer-height serialization witnesses (same ObserveCanonicalTip returning different canonical heights relative to the same MineBlock/Reorg), got {distinct_obs_vectors}"
    );
}

/// Beyond-confirmation (`depth > L1_CONFIRMATION_DEPTH`) L1 reorg test under `--cfg spawned_sim`:
/// proves `L1WatcherActor` detects a finality-breaking deep L1 reorg loudly instead of
/// silently skipping or duplicating confirmed deposits!
#[spawned_concurrency::sim_test(seeds = 8)]
async fn spawned_sim_l2_beyond_confirmation_reorg_is_detected(seed: u64) {
    let mut rng = ethrex_soundness_vopr::VoprRng::from_seed(seed ^ 0xf1a1_7e09);
    let mut cluster = L2ChaosCluster::start(seed, CommitterFaultConfig::default())
        .await
        .unwrap_or_else(|e| panic!("start cluster: {e}"));
    for _ in 0..8 {
        cluster
            .step(&mut rng, 0, 0, 0, 0)
            .await
            .unwrap_or_else(|e| panic!("pre-deep-reorg step: {e}"));
    }
    let res = cluster
        .inject_beyond_confirmation_reorg(5, seed ^ 0xbeef)
        .await;
    match res {
        Err(L2Violation::L1FinalityReorgDetected { .. }) => {}
        other => panic!(
            "beyond-confirmation L1 reorg MUST be caught as L2Violation::L1FinalityReorgDetected, got: {other:?}"
        ),
    }
}
