//! JSON report files and their Markdown rendering.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::bench::{BenchReport, StepReport};
use crate::engine_metrics::EngineDelta;
use crate::stats::VariantReport;
use crate::ws::{WsReport, WsRun};

pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    fs::write(path, serde_json::to_vec_pretty(value)?)
        .with_context(|| format!("writing {}", path.display()))
}

/// Microseconds as milliseconds with two decimals.
pub fn ms(us: u64) -> String {
    format!("{:.2}", us as f64 / 1000.0)
}

pub fn opt_ms(value: Option<f64>) -> String {
    value.map_or_else(|| "-".to_string(), |v| format!("{v:.1}"))
}

fn rate(value: f64) -> String {
    if value >= 100.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    }
}

/// One status line printed while a step finishes.
pub fn step_line(step: &StepReport) -> String {
    match (&step.skipped, &step.total) {
        (Some(reason), _) => format!(
            "{} @ {} rps: skipped ({reason})",
            step.target,
            rate(step.target_rps)
        ),
        (None, Some(total)) => format!(
            "{} @ {} rps: {} rps achieved, ok {}/{}, p50 {} ms, p99 {} ms, p99.9 {} ms, sched lag p99 {} ms",
            step.target,
            rate(step.target_rps),
            rate(total.achieved_rps),
            total.counters.jsonrpc_ok,
            total.counters.scheduled,
            ms(total.corrected_us.p50),
            ms(total.corrected_us.p99),
            ms(total.corrected_us.p999),
            ms(step.scheduler_lag_us.p99),
        ),
        (None, None) => format!("{} @ {} rps: no data", step.target, rate(step.target_rps)),
    }
}

fn latency_row(label: &str, target_rps: f64, row: &VariantReport) -> String {
    let c = &row.counters;
    let bound = if row.corrected_is_lower_bound {
        "≥"
    } else {
        ""
    };
    format!(
        "| {label} | {} | {} | {} | {} | {} | {} | {} | {bound}{} | {bound}{} | {bound}{} | {bound}{} | {} | {} | {:.1} |",
        rate(target_rps),
        rate(row.achieved_rps),
        c.jsonrpc_ok,
        c.jsonrpc_err,
        c.jsonrpc_null + c.malformed + c.http_err,
        c.timeout_err + c.transport_err,
        c.unfinished,
        ms(row.corrected_us.p50),
        ms(row.corrected_us.p99),
        ms(row.corrected_us.p999),
        ms(row.corrected_us.max),
        ms(row.service_us.p50),
        ms(row.service_us.p99),
        row.bytes_per_sec / 1e6,
    )
}

const LATENCY_HEADER: &str = "| Target | Rate | RPS | OK | RPC err | Other err | Timeout/conn | Unsent | p50 ms | p99 ms | p99.9 ms | max ms | svc p50 | svc p99 | MB/s |\n|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|";

fn engine_row(label: &str, engine: &EngineDelta) -> String {
    let errors: u64 = engine.rpc_errors.values().sum();
    format!(
        "| {label} | {:.0} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
        engine.window_s,
        engine.new_payload.count,
        opt_ms(engine.new_payload.avg_ms),
        opt_ms(engine.new_payload.p99_ms),
        engine.forkchoice_updated.count,
        opt_ms(engine.forkchoice_updated.avg_ms),
        opt_ms(engine.forkchoice_updated.p99_ms),
        engine
            .head_advanced
            .map_or_else(|| "-".to_string(), |h| h.to_string()),
        engine
            .rss_after_bytes
            .map_or_else(|| "-".to_string(), |b| format!("{:.1}", b as f64 / 1e9)),
        errors,
    )
}

const ENGINE_HEADER: &str = "| Window | Seconds | newPayload | avg ms | p99 ms* | FCU | avg ms | p99 ms* | Blocks | RSS GB | RPC errors |\n|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|";

pub fn bench_markdown(report: &BenchReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "## RPC benchmark ({:?}, {:?}, {} workers, {:.0}s steps, {:?} arrivals)\n",
        report.mode, report.transport, report.workers, report.step_duration_s, report.arrival
    );
    let _ = writeln!(
        out,
        "Latency is measured from each request's intended send time (coordinated-omission corrected); `svc` columns are service time from the write. Only usable results enter the latency columns; `≥` marks steps with timeouts or unsent requests, whose upper percentiles are lower bounds.\n"
    );
    let _ = writeln!(out, "{LATENCY_HEADER}");
    for step in &report.steps {
        if let Some(reason) = &step.skipped {
            let _ = writeln!(
                out,
                "| {} | {} | skipped: {reason} |||||||||||||",
                step.target,
                rate(step.target_rps)
            );
            continue;
        }
        let Some(total) = &step.total else { continue };
        let _ = writeln!(
            out,
            "{}",
            latency_row(&format!("**{}**", step.target), step.target_rps, total)
        );
        for target in &step.targets {
            let _ = writeln!(
                out,
                "{}",
                latency_row(&target.name, step.target_rps, target)
            );
        }
        if step.variants.len() > 1 {
            for variant in &step.variants {
                let _ = writeln!(
                    out,
                    "{}",
                    latency_row(&format!("  {}", variant.name), step.target_rps, variant)
                );
            }
        }
    }

    let errors: Vec<String> = report
        .steps
        .iter()
        .flat_map(|step| {
            step.variants
                .iter()
                .filter(|v| !v.error_samples.is_empty())
                .map(move |v| {
                    format!(
                        "- {} @ {}: {}",
                        v.name,
                        rate(step.target_rps),
                        v.error_samples.join("; ")
                    )
                })
        })
        .collect();
    if !errors.is_empty() {
        let _ = writeln!(out, "\nError samples:\n{}", errors.join("\n"));
    }
    let parity: Vec<String> = report
        .steps
        .iter()
        .flat_map(|step| step.variants.iter())
        .filter(|v| v.counters.parity_mismatch > 0)
        .map(|v| {
            format!(
                "- {}: {} mismatches, e.g. {}",
                v.name,
                v.counters.parity_mismatch,
                v.parity_samples.join("; ")
            )
        })
        .collect();
    if !parity.is_empty() {
        let _ = writeln!(out, "\nParity mismatches:\n{}", parity.join("\n"));
    }

    if !report.notes.is_empty() {
        let _ = writeln!(out, "\nNotes:\n- {}", report.notes.join("\n- "));
    }
    if !report.cold_pools.is_empty() {
        let pools: Vec<String> = report
            .cold_pools
            .iter()
            .map(|p| {
                format!(
                    "- {}: {} of {} cold requests sent",
                    p.target, p.used, p.entries
                )
            })
            .collect();
        let _ = writeln!(out, "\nCold pools:\n{}", pools.join("\n"));
    }

    let mut engine_rows = Vec::new();
    if let Some(idle) = &report.idle_engine {
        engine_rows.push(engine_row("idle control", idle));
    }
    for step in &report.steps {
        if let Some(engine) = &step.engine {
            engine_rows.push(engine_row(
                &format!("{} @ {}", step.target, rate(step.target_rps)),
                engine,
            ));
        }
    }
    if let Some(total) = &report.engine_total {
        engine_rows.push(engine_row("**whole run**", total));
    }
    if !engine_rows.is_empty() {
        let _ = writeln!(
            out,
            "\n### Engine API during the benchmark\n\n{ENGINE_HEADER}"
        );
        for row in engine_rows {
            let _ = writeln!(out, "{row}");
        }
        let _ = writeln!(
            out,
            "\n\\* interpolated within the node's histogram buckets (5, 10, 25, 50, 100 ms ...)."
        );
    }
    out
}

pub fn ws_run_line(run: &WsRun) -> String {
    let mut line = format!(
        "ws {} subscribers ({} connected): {} heads, spread p50 {} ms p99 {} ms, missing {}",
        run.subscribers,
        run.connected,
        run.heads.blocks,
        ms(run.heads.spread_us.p50),
        ms(run.heads.spread_us.p99),
        run.heads.missing_clean
    );
    if let Some(hol) = &run.hol {
        let _ = write!(
            line,
            "; slow calls ok {}/{}, head stall p99 {} ms",
            hol.calls_ok,
            hol.calls_sent,
            ms(hol.head_stall_us.p99)
        );
    }
    line
}

pub fn ws_markdown(report: &WsReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "## WebSocket subscriptions ({})\n", report.url);
    let _ = writeln!(
        out,
        "### newHeads fan-out\n\n| Subscribers | Connected | Blocks | Spread p50 ms | Spread p99 ms | Spread max ms | First arrival after block timestamp ms (min / p50 / max) | Missing (clean) | Missing (slow-call) |\n|---:|---:|---:|---:|---:|---:|---|---:|---:|"
    );
    for run in &report.runs {
        let h = &run.heads;
        let after = h.first_arrival_after_timestamp_ms.map_or_else(
            || "-".to_string(),
            |s| format!("{} / {} / {}", s.min, s.p50, s.max),
        );
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {after} | {} | {} |",
            run.subscribers,
            run.connected,
            h.blocks,
            ms(h.spread_us.p50),
            ms(h.spread_us.p99),
            ms(h.spread_us.max),
            h.missing_clean,
            h.missing_hol
        );
    }
    let _ = writeln!(
        out,
        "\n### newPendingTransactions\n\n| Subscribers | Feed | Unique txs | Per second | Delivered clean (min / p50 / max) | Delivered slow-call (min / p50 / max) | Missing clean | Missing slow-call | Lag clean p50 / p99 ms | Lag slow-call p50 / p99 ms |\n|---:|---|---:|---:|---|---|---:|---:|---|---|"
    );
    for run in &report.runs {
        for (feed, pending) in [("hashes", &run.pending_hashes), ("full", &run.pending_full)] {
            let Some(p) = pending else { continue };
            let ratio = |r: Option<crate::ws::Ratio>| {
                r.map_or_else(
                    || "-".to_string(),
                    |r| format!("{:.3} / {:.3} / {:.3}", r.min, r.p50, r.max),
                )
            };
            let _ = writeln!(
                out,
                "| {} | {feed} | {} | {:.1} | {} | {} | {} | {} | {} / {} | {} / {} |",
                run.subscribers,
                p.unique,
                p.per_second,
                ratio(p.delivered_clean),
                ratio(p.delivered_hol),
                p.missing_clean,
                p.missing_hol,
                ms(p.lag_clean_us.p50),
                ms(p.lag_clean_us.p99),
                ms(p.lag_hol_us.p50),
                ms(p.lag_hol_us.p99),
            );
        }
    }
    if report.runs.iter().any(|r| r.hol.is_some()) {
        let _ = writeln!(
            out,
            "\n### Head-of-line interference (slow calls on subscribed connections)\n\n| Subscribers | Slow-call conns | Rate/conn | Sent | OK | Failed | Unanswered | Call p50 ms | Call p99 ms | Head stall p50 ms | Head stall p99 ms | Head stall max ms |\n|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|"
        );
        for run in &report.runs {
            let Some(h) = &run.hol else { continue };
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                run.subscribers,
                h.connections,
                rate(h.rate_per_connection),
                h.calls_sent,
                h.calls_ok,
                h.calls_failed,
                h.calls_unanswered,
                ms(h.call_latency_us.p50),
                ms(h.call_latency_us.p99),
                ms(h.head_stall_us.p50),
                ms(h.head_stall_us.p99),
                ms(h.head_stall_us.max),
            );
        }
    }
    let engine: Vec<String> = report
        .runs
        .iter()
        .filter_map(|r| {
            r.engine
                .as_ref()
                .map(|e| engine_row(&format!("{} subscribers", r.subscribers), e))
        })
        .collect();
    if !engine.is_empty() {
        let _ = writeln!(out, "\n### Engine API during the runs\n\n{ENGINE_HEADER}");
        for row in engine {
            let _ = writeln!(out, "{row}");
        }
    }
    let errors: Vec<String> = report
        .runs
        .iter()
        .flat_map(|r| {
            r.errors
                .iter()
                .map(move |e| format!("- {} subscribers: {e}", r.subscribers))
        })
        .collect();
    if !errors.is_empty() {
        let _ = writeln!(out, "\nErrors:\n{}", errors.join("\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn milliseconds_render_with_two_decimals() {
        assert_eq!(ms(1_234), "1.23");
        assert_eq!(ms(0), "0.00");
        assert_eq!(opt_ms(None), "-");
        assert_eq!(opt_ms(Some(12.345)), "12.3");
        assert_eq!(rate(5.0), "5.0");
        assert_eq!(rate(10_000.0), "10000");
    }
}
