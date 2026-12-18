#![forbid(unsafe_code)]
#![recursion_limit = "256"]

//! `ethrex-vopr` CLI runner for seeded deterministic multi-node simulation,
//! high-throughput parallel multi-seed sweeps, determinism verification,
//! multi-pass delta-minimization failure shrinking, regression corpus replay,
//! and the 5/5 planted-bug mutation gate.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use ethrex_soundness_vopr::{
    FixtureReplayOutcome, PlantedBug, VoprRegressionFixture, VoprSweepConfig, minimize_failure,
    replay_corpus_dir, run_vopr_seed, run_vopr_sweep, verify_all_planted_bugs,
};

fn parse_u64_arg(raw: &str) -> Result<u64, String> {
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        let cleaned: String = hex.chars().filter(|&c| c != '_').collect();
        u64::from_str_radix(&cleaned, 16).map_err(|e| format!("invalid hex u64 '{raw}': {e}"))
    } else {
        let cleaned: String = raw.chars().filter(|&c| c != '_').collect();
        cleaned
            .parse::<u64>()
            .map_err(|e| format!("invalid decimal u64 '{raw}': {e}"))
    }
}

fn print_usage() {
    eprintln!(
        "Usage:
  ethrex-vopr --seed <0x...|u64> [--steps <N>] [--planted <name>] [--minimize] [--corpus-dir <DIR>]
  ethrex-vopr --sweep <start_seed> --count <N> [--steps <M>] [--threads <T>] [--corpus-dir <DIR>]
  ethrex-vopr --seeds <N> [--start-seed <u64>] [--steps <M>] [--threads <T>] [--corpus-dir <DIR>] [--planted <name>]
  ethrex-vopr --replay-corpus <DIR>
  ethrex-vopr --verify-determinism --seed <0x...|u64> [--steps <N>]
  ethrex-vopr --verify-planted"
    );
}

fn build_current_thread_rt() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to build Tokio runtime: {e}"))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print_usage();
        return ExitCode::SUCCESS;
    }

    let mut seed: Option<u64> = None;
    let mut sweep_start: Option<u64> = None;
    let mut sweep_count: Option<u64> = None;
    let mut steps: usize = 24;
    let mut threads: usize = 1;
    let mut planted: Option<PlantedBug> = None;
    let mut corpus_dir: Option<PathBuf> = None;
    let mut replay_dir: Option<PathBuf> = None;
    let mut do_minimize = false;
    let mut do_verify_planted = false;
    let mut do_verify_determinism = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--seed" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("ERROR: --seed requires a value");
                    return ExitCode::FAILURE;
                };
                match parse_u64_arg(val) {
                    Ok(v) => seed = Some(v),
                    Err(e) => {
                        eprintln!("ERROR: {e}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--sweep" | "--start-seed" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("ERROR: {} requires a start seed", args[i - 1]);
                    return ExitCode::FAILURE;
                };
                match parse_u64_arg(val) {
                    Ok(v) => sweep_start = Some(v),
                    Err(e) => {
                        eprintln!("ERROR: {e}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--count" | "--seeds" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("ERROR: {} requires a value", args[i - 1]);
                    return ExitCode::FAILURE;
                };
                match parse_u64_arg(val) {
                    Ok(v) => sweep_count = Some(v),
                    Err(e) => {
                        eprintln!("ERROR: {e}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--steps" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("ERROR: --steps requires a value");
                    return ExitCode::FAILURE;
                };
                match parse_u64_arg(val) {
                    Ok(v) => steps = v as usize,
                    Err(e) => {
                        eprintln!("ERROR: {e}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--threads" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("ERROR: --threads requires a value");
                    return ExitCode::FAILURE;
                };
                match parse_u64_arg(val) {
                    Ok(v) if v >= 1 => threads = v as usize,
                    Ok(_) => {
                        eprintln!("ERROR: --threads must be >= 1");
                        return ExitCode::FAILURE;
                    }
                    Err(e) => {
                        eprintln!("ERROR: {e}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--corpus-dir" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("ERROR: --corpus-dir requires a directory path");
                    return ExitCode::FAILURE;
                };
                corpus_dir = Some(PathBuf::from(val));
            }
            "--replay-corpus" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("ERROR: --replay-corpus requires a directory path");
                    return ExitCode::FAILURE;
                };
                replay_dir = Some(PathBuf::from(val));
            }
            "--planted" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("ERROR: --planted requires a bug name");
                    return ExitCode::FAILURE;
                };
                match PlantedBug::from_name(val) {
                    Some(b) => planted = Some(b),
                    None => {
                        eprintln!("ERROR: unknown planted bug '{val}'");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--minimize" => do_minimize = true,
            "--verify-planted" => do_verify_planted = true,
            "--verify-determinism" => do_verify_determinism = true,
            other => {
                eprintln!("ERROR: unknown argument '{other}'");
                print_usage();
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }

    // Reject mutually incompatible top-level modes so callers cannot silently skip a requested
    // sweep or check (e.g. combining `--replay-corpus` with `--seeds`).
    let is_sweep = sweep_start.is_some() || sweep_count.is_some();
    let mode_count = usize::from(replay_dir.is_some())
        + usize::from(do_verify_planted)
        + usize::from(do_verify_determinism)
        + usize::from(is_sweep);
    if mode_count > 1 {
        eprintln!(
            "ERROR: mutually exclusive modes specified (--replay-corpus, --verify-planted, --verify-determinism, and --sweep/--seeds cannot be combined)"
        );
        print_usage();
        return ExitCode::FAILURE;
    }
    if replay_dir.is_some() && (seed.is_some() || do_minimize || planted.is_some()) {
        eprintln!(
            "ERROR: --replay-corpus cannot be combined with --seed, --minimize, or --planted"
        );
        print_usage();
        return ExitCode::FAILURE;
    }
    if is_sweep && (seed.is_some() || do_minimize) {
        eprintln!("ERROR: --sweep/--seeds cannot be combined with --seed or --minimize");
        print_usage();
        return ExitCode::FAILURE;
    }

    if let Some(dir) = replay_dir {
        let rt = match build_current_thread_rt() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("ERROR: {e}");
                return ExitCode::FAILURE;
            }
        };
        let started = Instant::now();
        return match rt.block_on(replay_corpus_dir(&dir)) {
            Ok(reports) => {
                println!(
                    "PASS: replayed {} VOPR regression fixture(s) from {} in {:.2}s:",
                    reports.len(),
                    dir.display(),
                    started.elapsed().as_secs_f64()
                );
                for rep in reports {
                    match rep.outcome {
                        FixtureReplayOutcome::CleanPassed {
                            run_digest,
                            final_height,
                            steps_executed,
                            ..
                        } => println!(
                            "  [CLEAN] {} (seed={:#x}, actions={}, height={}, steps={}, digest={:#x})",
                            rep.path.display(),
                            rep.fixture.seed,
                            rep.fixture.minimized_action_count,
                            final_height,
                            steps_executed,
                            run_digest
                        ),
                        FixtureReplayOutcome::PlantedViolationReproduced {
                            planted_bug,
                            signature,
                            ..
                        } => {
                            println!(
                                "  [PLANTED-REPRO] {} (bug={}, seed={:#x}, {} -> {} actions, {} -> {} faults, sig={})",
                                rep.path.display(),
                                planted_bug.name(),
                                rep.fixture.seed,
                                rep.fixture.original_action_count,
                                rep.fixture.minimized_action_count,
                                rep.fixture.original_fault_count,
                                rep.fixture.minimized_fault_count,
                                signature.kind_tag
                            );
                        }
                    }
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("FAIL: corpus replay failed: {e}");
                ExitCode::FAILURE
            }
        };
    }

    if do_verify_planted {
        let rt = match build_current_thread_rt() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("ERROR: {e}");
                return ExitCode::FAILURE;
            }
        };
        let start = Instant::now();
        return match rt.block_on(verify_all_planted_bugs()) {
            Ok(killed) => {
                println!(
                    "PASS: clean control passed & {}/{} planted bugs KILLED in {:.2}s:",
                    killed.len(),
                    PlantedBug::ALL.len(),
                    start.elapsed().as_secs_f64()
                );
                for (bug, tag) in killed {
                    println!("  [KILLED] {bug} -> {tag}");
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("FAIL: planted-bug gate failed: {e}");
                ExitCode::FAILURE
            }
        };
    }

    if do_verify_determinism {
        let rt = match build_current_thread_rt() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("ERROR: {e}");
                return ExitCode::FAILURE;
            }
        };
        let s = seed.unwrap_or(0xdead_beef_cafe_1337);
        let r1 = match rt.block_on(run_vopr_seed(s, steps, None)) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("FAIL: seed {s:#x} run 1 failed: {e}");
                return ExitCode::FAILURE;
            }
        };
        let r2 = match rt.block_on(run_vopr_seed(s, steps, None)) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("FAIL: seed {s:#x} run 2 failed: {e}");
                return ExitCode::FAILURE;
            }
        };
        if r1 != r2 {
            eprintln!(
                "FAIL: determinism mismatch for seed {s:#x}: digest1={:#x} vs digest2={:#x}",
                r1.run_digest, r2.run_digest
            );
            return ExitCode::FAILURE;
        }
        println!(
            "PASS: seed={s:#x} steps={steps} bit-for-bit deterministic! digest={:#x} height={} blocks={} reorgs={}/{} stashed={} overlay={} competing={} witnesses={} crashes={}",
            r1.run_digest,
            r1.final_canonical_height,
            r1.stats.valid_blocks_built,
            r1.stats.shallow_reorgs,
            r1.stats.deep_reorgs,
            r1.stats.stashed_branch_reorgs,
            r1.stats.journal_overlay_reorgs,
            r1.stats.competing_payloads_built,
            r1.stats.stateless_witnesses_verified,
            r1.stats.power_cut_reboots
        );
        return ExitCode::SUCCESS;
    }

    if is_sweep {
        let start_seed = sweep_start.unwrap_or(1);
        let count = sweep_count.unwrap_or(10);
        let sweep_cfg = VoprSweepConfig {
            start_seed,
            seed_count: count,
            steps,
            threads,
            planted_bug: planted,
            corpus_dir,
            require_sometimes_coverage: true,
            stop_on_first_failure: false,
        };
        let summary = match run_vopr_sweep(&sweep_cfg) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("FAIL: VOPR sweep runner error: {e}");
                return ExitCode::FAILURE;
            }
        };
        let end_seed = start_seed.wrapping_add(count.saturating_sub(1));
        let secs = (summary.elapsed_ms as f64) / 1000.0;
        let seeds_per_sec = if secs > 0.0 {
            (summary.seeds_completed as f64) / secs
        } else {
            0.0
        };
        let agg = &summary.stats;

        if !summary.failures.is_empty() {
            eprintln!(
                "FAIL: VOPR sweep range=[{start_seed:#x}..={end_seed:#x}] ({} passed, {} failed, threads={}, steps/seed={steps}) in {:.2}s ({:.2} seeds/s)",
                summary.passed_seeds, summary.failed_seeds, summary.threads, secs, seeds_per_sec
            );
            for f in &summary.failures {
                if let Some(path) = &f.fixture_path {
                    eprintln!(
                        "  [FAILED] seed={:#x} tag={} shrunk={}->{} actions, {}->{} faults -> dumped {}",
                        f.seed,
                        f.violation_tag,
                        f.original_action_count,
                        f.minimized_action_count,
                        f.original_fault_count,
                        f.minimized_fault_count,
                        path.display()
                    );
                } else if let Some(err) = &f.shrink_error {
                    eprintln!(
                        "  [FAILED] seed={:#x} tag={} (shrink/dump err: {err}): {}",
                        f.seed, f.violation_tag, f.violation_detail
                    );
                } else {
                    eprintln!(
                        "  [FAILED] seed={:#x} tag={}: {}",
                        f.seed, f.violation_tag, f.violation_detail
                    );
                }
                if let Some(json) = &f.fixture_json {
                    eprintln!("  [REPRODUCER_JSON] {json}");
                }
            }
            return ExitCode::FAILURE;
        }

        // Validate coverage gates BEFORE printing PASS so logs never emit PASS followed by FAIL.
        let gate_res = summary.check_gate(&sweep_cfg);
        if let Err(e) = gate_res {
            eprintln!(
                "FAIL: VOPR sweep {count} seeds range=[{start_seed:#x}..={end_seed:#x}] (threads={}, steps/seed={steps}) failed coverage gate: {e}",
                summary.threads
            );
            eprintln!("  sometimes!() coverage (attempted/entered/completed/verified):");
            for (&label, st) in &agg.coverage.entries {
                eprintln!(
                    "    - {label}: {}/{}/{}/{}",
                    st.attempted, st.entered, st.completed, st.independently_verified
                );
            }
            return ExitCode::FAILURE;
        }

        println!(
            "PASS: VOPR sweep {count} seeds range=[{start_seed:#x}..={end_seed:#x}] (threads={}, steps/seed={steps}, digest={:#x}) in {:.2}s ({:.2} seeds/s)",
            summary.threads, summary.aggregate_digest, secs, seeds_per_sec
        );
        println!(
            "  steps={} valid_blocks={} shallow_reorgs={} deep_reorgs={} stashed_reorgs={} overlay_reorgs={} max_reorg_depth={} missed_slots={}",
            agg.steps_executed,
            agg.valid_blocks_built,
            agg.shallow_reorgs,
            agg.deep_reorgs,
            agg.stashed_branch_reorgs,
            agg.journal_overlay_reorgs,
            agg.max_reorg_depth_observed,
            agg.missed_slots
        );
        println!(
            "  competing_payloads={} stateless_witnesses={} post_reorg_witnesses={}",
            agg.competing_payloads_built,
            agg.stateless_witnesses_verified,
            agg.post_reorg_witnesses_verified
        );
        println!(
            "  invalid_node_rejected={}/{} byzantine_rejected={}/{} peer_sync_batches={} partitions={}/{}",
            agg.invalid_node_rejections,
            agg.invalid_node_checks,
            agg.byzantine_attacks_rejected,
            agg.byzantine_attacks_delivered,
            agg.peer_sync_batches_delivered,
            agg.partitions_triggered,
            agg.partitions_healed
        );
        println!(
            "  power_cut_reboots={} volatile_batches_dropped={} integrity_checks={} bitflip_probes={} flat_cache_checks={} (unpop={}) mpt_rebuilds={}",
            agg.power_cut_reboots,
            agg.volatile_batches_dropped,
            agg.integrity_checks_passed,
            agg.bitflip_probes_caught,
            agg.flat_cache_checks_passed,
            agg.flat_cache_unpopulated,
            agg.mpt_reconstructions_verified
        );
        println!(
            "  L2: steps={} deposits={} batches={} l1_reorgs={} gas_spikes={} dropped_txs={} stale_rpc={} watchdog_checks={} lin_ops={}",
            agg.l2_report.steps_run,
            agg.l2_report.confirmed_deposits_consumed,
            agg.l2_report.canonical_batches_committed,
            agg.l2_report.l1_reorgs,
            agg.l2_report.l1_gas_spikes,
            agg.l2_report.l1_dropped_txs,
            agg.l2_report.l1_stale_rpc_reads,
            agg.l2_report.watchdog_checks_passed,
            agg.l2_report.linearizability_ops_checked
        );
        println!("  sometimes!() coverage (attempted/entered/completed/verified):");
        for (&label, st) in &agg.coverage.entries {
            println!(
                "    - {label}: {}/{}/{}/{}",
                st.attempted, st.entered, st.completed, st.independently_verified
            );
        }
        if count >= 10 && planted.is_none() {
            println!("  sometimes!() reachability gate: ALL 12 REQUIRED DOMAINS VERIFIED");
        }
        return ExitCode::SUCCESS;
    }

    let rt = match build_current_thread_rt() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("ERROR: {e}");
            return ExitCode::FAILURE;
        }
    };

    let s = seed.unwrap_or(0x51a7_cafe);
    if do_minimize {
        return match rt.block_on(minimize_failure(s, steps, planted)) {
            Ok(min) => {
                let mut dumped = None;
                if let Some(dir) = &corpus_dir {
                    let desc = format!(
                        "CLI minimized VOPR failure seed={:#x} ({} -> {} actions, {} -> {} faults): {}",
                        min.seed,
                        min.original_action_count,
                        min.minimized_actions.len(),
                        min.original_fault_count,
                        min.minimized_fault_count,
                        min.violation
                    );
                    let fixture = VoprRegressionFixture::from_minimized(desc, &min, planted);
                    let path = dir.join(fixture.default_filename());
                    match fixture.write_atomic(&path) {
                        Ok(()) => dumped = Some(path),
                        Err(e) => {
                            eprintln!("ERROR writing minimized fixture: {e}");
                            return ExitCode::FAILURE;
                        }
                    }
                }
                println!(
                    "MINIMIZED seed={:#x}: {} -> {} actions ({} -> {} faults, {} evals) [{}]: {:?}",
                    min.seed,
                    min.original_action_count,
                    min.minimized_actions.len(),
                    min.original_fault_count,
                    min.minimized_fault_count,
                    min.shrink_evaluations,
                    min.violation,
                    min.minimized_actions
                );
                if let Some(path) = dumped {
                    println!("  wrote deterministic fixture: {}", path.display());
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("ERROR minimizing seed {s:#x}: {e}");
                return ExitCode::FAILURE;
            }
        };
    }

    match rt.block_on(run_vopr_seed(s, steps, planted)) {
        Ok(r) => {
            println!(
                "PASS: seed={:#x} digest={:#x} nodes={} max_reorg={} height={} blocks={} reorgs={}/{} stashed={} overlay={} competing={} witnesses={} invalid_rejected={}/{} byzantine_rejected={}/{} crashes={} l2_batches={}",
                r.seed,
                r.run_digest,
                r.config.honest_nodes,
                r.config.max_reorg_depth,
                r.final_canonical_height,
                r.stats.valid_blocks_built,
                r.stats.shallow_reorgs,
                r.stats.deep_reorgs,
                r.stats.stashed_branch_reorgs,
                r.stats.journal_overlay_reorgs,
                r.stats.competing_payloads_built,
                r.stats.stateless_witnesses_verified,
                r.stats.invalid_node_rejections,
                r.stats.invalid_node_checks,
                r.stats.byzantine_attacks_rejected,
                r.stats.byzantine_attacks_delivered,
                r.stats.power_cut_reboots,
                r.stats.l2_report.canonical_batches_committed
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("FAIL: seed={s:#x}: {e}");
            ExitCode::FAILURE
        }
    }
}
