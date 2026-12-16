#![forbid(unsafe_code)]
#![recursion_limit = "256"]

//! `ethrex-vopr` CLI runner for seeded deterministic multi-node simulation,
//! multi-seed sweeps, determinism verification, failure shrinking, and the
//! 5/5 planted-bug mutation gate.

use std::process::ExitCode;
use std::time::Instant;

use ethrex_soundness_vopr::{
    PlantedBug, VoprStats, minimize_failure, run_vopr_seed, verify_all_planted_bugs,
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
  ethrex-vopr --seed <0x...|u64> [--steps <N>] [--planted <name>] [--minimize]
  ethrex-vopr --sweep <start_seed> --count <N> [--steps <M>]
  ethrex-vopr --verify-determinism --seed <0x...|u64> [--steps <N>]
  ethrex-vopr --verify-planted"
    );
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print_usage();
        return ExitCode::SUCCESS;
    }

    let mut seed: Option<u64> = None;
    let mut sweep_start: Option<u64> = None;
    let mut sweep_count: u64 = 10;
    let mut steps: usize = 24;
    let mut planted: Option<PlantedBug> = None;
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
            "--sweep" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("ERROR: --sweep requires a start seed");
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
            "--count" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("ERROR: --count requires a value");
                    return ExitCode::FAILURE;
                };
                match parse_u64_arg(val) {
                    Ok(v) => sweep_count = v,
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

    if do_verify_planted {
        let start = Instant::now();
        match verify_all_planted_bugs().await {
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
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("FAIL: planted-bug gate failed: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    if do_verify_determinism {
        let s = seed.unwrap_or(0xdead_beef_cafe_1337);
        let r1 = match run_vopr_seed(s, steps, None).await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("FAIL: seed {s:#x} run 1 failed: {e}");
                return ExitCode::FAILURE;
            }
        };
        let r2 = match run_vopr_seed(s, steps, None).await {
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

    if let Some(start_seed) = sweep_start {
        let started = Instant::now();
        let mut agg = VoprStats::default();
        for offset in 0..sweep_count {
            let s = start_seed.wrapping_add(offset);
            match run_vopr_seed(s, steps, planted).await {
                Ok(r) => {
                    agg.steps_executed += r.stats.steps_executed;
                    agg.valid_blocks_built += r.stats.valid_blocks_built;
                    agg.shallow_reorgs += r.stats.shallow_reorgs;
                    agg.deep_reorgs += r.stats.deep_reorgs;
                    agg.stashed_branch_reorgs += r.stats.stashed_branch_reorgs;
                    agg.journal_overlay_reorgs += r.stats.journal_overlay_reorgs;
                    agg.max_reorg_depth_observed = agg
                        .max_reorg_depth_observed
                        .max(r.stats.max_reorg_depth_observed);
                    agg.missed_slots += r.stats.missed_slots;
                    agg.invalid_node_checks += r.stats.invalid_node_checks;
                    agg.invalid_node_rejections += r.stats.invalid_node_rejections;
                    agg.byzantine_attacks_delivered += r.stats.byzantine_attacks_delivered;
                    agg.byzantine_attacks_rejected += r.stats.byzantine_attacks_rejected;
                    agg.peer_sync_batches_delivered += r.stats.peer_sync_batches_delivered;
                    agg.power_cut_reboots += r.stats.power_cut_reboots;
                    agg.volatile_batches_dropped += r.stats.volatile_batches_dropped;
                    agg.durable_batches_kept_total += r.stats.durable_batches_kept_total;
                    agg.integrity_checks_passed += r.stats.integrity_checks_passed;
                    agg.bitflip_probes_caught += r.stats.bitflip_probes_caught;
                    agg.flat_cache_checks_passed += r.stats.flat_cache_checks_passed;
                    agg.flat_cache_unpopulated += r.stats.flat_cache_unpopulated;
                    agg.mpt_reconstructions_verified += r.stats.mpt_reconstructions_verified;
                    agg.competing_payloads_built += r.stats.competing_payloads_built;
                    agg.stateless_witnesses_verified += r.stats.stateless_witnesses_verified;
                    agg.post_reorg_witnesses_verified += r.stats.post_reorg_witnesses_verified;
                    agg.partitions_triggered += r.stats.partitions_triggered;
                    agg.partitions_healed += r.stats.partitions_healed;
                    agg.coverage.merge(&r.stats.coverage);
                    agg.l2_report.steps_run += r.stats.l2_report.steps_run;
                    agg.l2_report.confirmed_deposits_consumed +=
                        r.stats.l2_report.confirmed_deposits_consumed;
                    agg.l2_report.canonical_batches_committed +=
                        r.stats.l2_report.canonical_batches_committed;
                    agg.l2_report.l1_reorgs += r.stats.l2_report.l1_reorgs;
                    agg.l2_report.l1_gas_spikes += r.stats.l2_report.l1_gas_spikes;
                    agg.l2_report.l1_dropped_txs += r.stats.l2_report.l1_dropped_txs;
                    agg.l2_report.l1_stale_rpc_reads += r.stats.l2_report.l1_stale_rpc_reads;
                    agg.l2_report.watchdog_checks_passed +=
                        r.stats.l2_report.watchdog_checks_passed;
                    agg.l2_report.linearizability_ops_checked +=
                        r.stats.l2_report.linearizability_ops_checked;
                }
                Err(e) => {
                    eprintln!("FAIL: seed={s:#x} failed: {e}");
                    return ExitCode::FAILURE;
                }
            }
        }
        println!(
            "PASS: VOPR sweep {sweep_count} seeds (start={start_seed:#x}, steps/seed={steps}) in {:.2}s",
            started.elapsed().as_secs_f64()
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
        if sweep_count >= 10 && planted.is_none() {
            if let Err(e) = agg.coverage.assert_sweep_sometimes_reached() {
                eprintln!("FAIL: {e}");
                return ExitCode::FAILURE;
            }
            if agg.l2_report.l1_reorgs == 0 || agg.l2_report.canonical_batches_committed == 0 {
                eprintln!(
                    "FAIL: L2 sweep coverage unreached (l1_reorgs={}, batches={})",
                    agg.l2_report.l1_reorgs, agg.l2_report.canonical_batches_committed
                );
                return ExitCode::FAILURE;
            }
            println!("  sometimes!() reachability gate: ALL 12 REQUIRED DOMAINS VERIFIED");
        }
        return ExitCode::SUCCESS;
    }

    let s = seed.unwrap_or(0x51a7_cafe);
    if do_minimize {
        match minimize_failure(s, steps, planted).await {
            Ok(min) => {
                println!(
                    "MINIMIZED seed={:#x}: {} -> {} actions ({}): {:?}",
                    min.seed,
                    min.original_action_count,
                    min.minimized_actions.len(),
                    min.violation,
                    min.minimized_actions
                );
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("ERROR minimizing seed {s:#x}: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    match run_vopr_seed(s, steps, planted).await {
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
