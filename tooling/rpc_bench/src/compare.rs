//! `compare`: side-by-side table of two reports (base vs candidate).

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;

use crate::bench::{BenchReport, StepReport};
use crate::engine_metrics::EngineDelta;
use crate::report::{self, ms};
use crate::stats::{LatencySummary, VariantReport};
use crate::ws::{WsReport, WsRun};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum LatencyKind {
    /// From the intended send time (coordinated-omission corrected).
    Corrected,
    /// From the moment the request was written.
    Service,
}

#[derive(Debug, Clone, clap::Args)]
pub struct CompareArgs {
    /// Report of the baseline build.
    #[arg(long)]
    pub base: PathBuf,
    /// Report of the candidate build.
    #[arg(long)]
    pub candidate: PathBuf,
    #[arg(long, value_enum, default_value_t = LatencyKind::Corrected)]
    pub latency: LatencyKind,
    /// Also compare each variant, not only each step's total.
    #[arg(long)]
    pub variants: bool,
    /// Write the Markdown table here as well as to stdout.
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Write the comparison as JSON.
    #[arg(long)]
    pub json: Option<PathBuf>,
}

/// Relative change from `base` to `candidate`, in percent.
pub fn delta_pct(base: f64, candidate: f64) -> Option<f64> {
    (base != 0.0 && base.is_finite() && candidate.is_finite())
        .then(|| (candidate - base) / base * 100.0)
}

fn fmt_delta(delta: Option<f64>) -> String {
    delta.map_or_else(|| "n/a".to_string(), |d| format!("{d:+.1}%"))
}

#[derive(Debug, Clone, Serialize)]
pub struct LatencyRow {
    pub name: String,
    pub target_rps: f64,
    pub p50_us: (u64, u64),
    pub p99_us: (u64, u64),
    pub p999_us: (u64, u64),
    pub achieved_rps: (f64, f64),
    pub error_rate: (f64, f64),
    pub p50_delta_pct: Option<f64>,
    pub p99_delta_pct: Option<f64>,
    pub p999_delta_pct: Option<f64>,
    pub rps_delta_pct: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EngineRow {
    pub name: String,
    pub new_payload_avg_ms: (Option<f64>, Option<f64>),
    pub new_payload_p99_ms: (Option<f64>, Option<f64>),
    pub forkchoice_avg_ms: (Option<f64>, Option<f64>),
    pub forkchoice_p99_ms: (Option<f64>, Option<f64>),
    pub new_payload_avg_delta_pct: Option<f64>,
    pub forkchoice_avg_delta_pct: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Comparison {
    pub kind: String,
    pub latency: String,
    pub rows: Vec<LatencyRow>,
    pub engine: Vec<EngineRow>,
    pub ws: Vec<Value>,
    /// Steps present in only one report.
    pub unmatched: Vec<String>,
}

fn pick(report: &VariantReport, kind: LatencyKind) -> &LatencySummary {
    match kind {
        LatencyKind::Corrected => &report.corrected_us,
        LatencyKind::Service => &report.service_us,
    }
}

fn latency_row(
    name: String,
    rate: f64,
    base: &VariantReport,
    cand: &VariantReport,
    kind: LatencyKind,
) -> LatencyRow {
    let (b, c) = (pick(base, kind), pick(cand, kind));
    LatencyRow {
        name,
        target_rps: rate,
        p50_us: (b.p50, c.p50),
        p99_us: (b.p99, c.p99),
        p999_us: (b.p999, c.p999),
        achieved_rps: (base.achieved_rps, cand.achieved_rps),
        error_rate: (base.error_rate, cand.error_rate),
        p50_delta_pct: delta_pct(b.p50 as f64, c.p50 as f64),
        p99_delta_pct: delta_pct(b.p99 as f64, c.p99 as f64),
        p999_delta_pct: delta_pct(b.p999 as f64, c.p999 as f64),
        rps_delta_pct: delta_pct(base.achieved_rps, cand.achieved_rps),
    }
}

fn engine_row(name: String, base: &EngineDelta, cand: &EngineDelta) -> EngineRow {
    let avg_delta = |b: Option<f64>, c: Option<f64>| match (b, c) {
        (Some(b), Some(c)) => delta_pct(b, c),
        _ => None,
    };
    EngineRow {
        name,
        new_payload_avg_ms: (base.new_payload.avg_ms, cand.new_payload.avg_ms),
        new_payload_p99_ms: (base.new_payload.p99_ms, cand.new_payload.p99_ms),
        forkchoice_avg_ms: (
            base.forkchoice_updated.avg_ms,
            cand.forkchoice_updated.avg_ms,
        ),
        forkchoice_p99_ms: (
            base.forkchoice_updated.p99_ms,
            cand.forkchoice_updated.p99_ms,
        ),
        new_payload_avg_delta_pct: avg_delta(base.new_payload.avg_ms, cand.new_payload.avg_ms),
        forkchoice_avg_delta_pct: avg_delta(
            base.forkchoice_updated.avg_ms,
            cand.forkchoice_updated.avg_ms,
        ),
    }
}

fn step_key(step: &StepReport) -> (String, u64) {
    (
        step.target.clone(),
        (step.target_rps * 1000.0).round() as u64,
    )
}

pub fn compare_bench(
    base: &BenchReport,
    cand: &BenchReport,
    kind: LatencyKind,
    variants: bool,
) -> Comparison {
    let mut comparison = Comparison {
        kind: "bench".to_string(),
        latency: format!("{kind:?}").to_lowercase(),
        ..Comparison::default()
    };
    for b in &base.steps {
        let Some(c) = cand.steps.iter().find(|c| step_key(c) == step_key(b)) else {
            comparison
                .unmatched
                .push(format!("{} @ {} (base only)", b.target, b.target_rps));
            continue;
        };
        if let (Some(bt), Some(ct)) = (&b.total, &c.total) {
            comparison
                .rows
                .push(latency_row(b.target.clone(), b.target_rps, bt, ct, kind));
        }
        let mut sub_rows: Vec<(&VariantReport, &VariantReport)> = Vec::new();
        for bt in &b.targets {
            if let Some(ct) = c.targets.iter().find(|ct| ct.name == bt.name) {
                sub_rows.push((bt, ct));
            }
        }
        if variants && b.variants.len() > 1 {
            for bv in &b.variants {
                if let Some(cv) = c.variants.iter().find(|cv| cv.name == bv.name) {
                    sub_rows.push((bv, cv));
                }
            }
        }
        for (bv, cv) in sub_rows {
            comparison.rows.push(latency_row(
                format!("  {}", bv.name),
                b.target_rps,
                bv,
                cv,
                kind,
            ));
        }
        if let (Some(be), Some(ce)) = (&b.engine, &c.engine) {
            comparison.engine.push(engine_row(
                format!("{} @ {}", b.target, b.target_rps),
                be,
                ce,
            ));
        }
    }
    for c in &cand.steps {
        if !base.steps.iter().any(|b| step_key(b) == step_key(c)) {
            comparison
                .unmatched
                .push(format!("{} @ {} (candidate only)", c.target, c.target_rps));
        }
    }
    if let (Some(b), Some(c)) = (&base.idle_engine, &cand.idle_engine) {
        comparison
            .engine
            .insert(0, engine_row("idle control".to_string(), b, c));
    }
    if let (Some(b), Some(c)) = (&base.engine_total, &cand.engine_total) {
        comparison
            .engine
            .push(engine_row("whole run".to_string(), b, c));
    }
    comparison
}

fn ws_summary(run: &WsRun) -> Value {
    serde_json::json!({
        "heads_spread_p50_us": run.heads.spread_us.p50,
        "heads_spread_p99_us": run.heads.spread_us.p99,
        "heads_missing": run.heads.missing_clean + run.heads.missing_hol,
        "first_arrival_p50_ms": run.heads.first_arrival_after_timestamp_ms.map(|s| s.p50),
        "pending_hashes_delivered_p50": run.pending_hashes.as_ref().and_then(|p| p.delivered_clean).map(|r| r.p50),
        "pending_full_delivered_p50": run.pending_full.as_ref().and_then(|p| p.delivered_clean).map(|r| r.p50),
        "hol_stall_p99_us": run.hol.as_ref().map(|h| h.head_stall_us.p99),
        "hol_call_p99_us": run.hol.as_ref().map(|h| h.call_latency_us.p99),
    })
}

pub fn compare_ws(base: &WsReport, cand: &WsReport) -> Comparison {
    let mut comparison = Comparison {
        kind: "ws".to_string(),
        latency: "n/a".to_string(),
        ..Comparison::default()
    };
    for b in &base.runs {
        match cand.runs.iter().find(|c| c.subscribers == b.subscribers) {
            Some(c) => comparison.ws.push(serde_json::json!({
                "subscribers": b.subscribers,
                "base": ws_summary(b),
                "candidate": ws_summary(c),
            })),
            None => comparison
                .unmatched
                .push(format!("{} subscribers (base only)", b.subscribers)),
        }
    }
    comparison
}

fn opt(value: &Value) -> String {
    match value {
        Value::Null => "-".to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

pub fn markdown(comparison: &Comparison) -> String {
    let mut out = String::new();
    if comparison.kind == "bench" {
        let _ = writeln!(
            out,
            "## Base vs candidate ({} latency, ms)\n\n| Target | Rate | p50 base | p50 cand | Δ | p99 base | p99 cand | Δ | p99.9 base | p99.9 cand | Δ | RPS base | RPS cand | Δ | err% base | err% cand |\n|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
            comparison.latency
        );
        for row in &comparison.rows {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {:.1} | {:.1} | {} | {:.2} | {:.2} |",
                row.name,
                row.target_rps,
                ms(row.p50_us.0),
                ms(row.p50_us.1),
                fmt_delta(row.p50_delta_pct),
                ms(row.p99_us.0),
                ms(row.p99_us.1),
                fmt_delta(row.p99_delta_pct),
                ms(row.p999_us.0),
                ms(row.p999_us.1),
                fmt_delta(row.p999_delta_pct),
                row.achieved_rps.0,
                row.achieved_rps.1,
                fmt_delta(row.rps_delta_pct),
                row.error_rate.0 * 100.0,
                row.error_rate.1 * 100.0,
            );
        }
        if !comparison.engine.is_empty() {
            let _ = writeln!(
                out,
                "\n### Engine API interference (ms)\n\n| Window | newPayload avg base | cand | Δ | newPayload p99* base | cand | FCU avg base | cand | Δ | FCU p99* base | cand |\n|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|"
            );
            for row in &comparison.engine {
                let _ = writeln!(
                    out,
                    "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                    row.name,
                    report::opt_ms(row.new_payload_avg_ms.0),
                    report::opt_ms(row.new_payload_avg_ms.1),
                    fmt_delta(row.new_payload_avg_delta_pct),
                    report::opt_ms(row.new_payload_p99_ms.0),
                    report::opt_ms(row.new_payload_p99_ms.1),
                    report::opt_ms(row.forkchoice_avg_ms.0),
                    report::opt_ms(row.forkchoice_avg_ms.1),
                    fmt_delta(row.forkchoice_avg_delta_pct),
                    report::opt_ms(row.forkchoice_p99_ms.0),
                    report::opt_ms(row.forkchoice_p99_ms.1),
                );
            }
            let _ = writeln!(
                out,
                "\n\\* interpolated within the node's histogram buckets."
            );
        }
    } else {
        let _ = writeln!(
            out,
            "## WebSocket base vs candidate\n\n| Subscribers | Metric | Base | Candidate |\n|---:|---|---:|---:|"
        );
        for run in &comparison.ws {
            if let (Some(base), Some(cand)) =
                (run["base"].as_object(), run["candidate"].as_object())
            {
                for (metric, value) in base {
                    let _ = writeln!(
                        out,
                        "| {} | {metric} | {} | {} |",
                        run["subscribers"],
                        opt(value),
                        opt(cand.get(metric).unwrap_or(&Value::Null))
                    );
                }
            }
        }
    }
    if !comparison.unmatched.is_empty() {
        let _ = writeln!(out, "\nNot compared: {}", comparison.unmatched.join(", "));
    }
    out
}

pub fn run(args: CompareArgs) -> Result<()> {
    let read = |path: &PathBuf| -> Result<Value> {
        serde_json::from_slice(
            &fs::read(path).with_context(|| format!("reading {}", path.display()))?,
        )
        .with_context(|| format!("parsing {}", path.display()))
    };
    let (base, cand) = (read(&args.base)?, read(&args.candidate)?);
    let kind = base["kind"].as_str().unwrap_or("");
    if cand["kind"].as_str().unwrap_or("") != kind {
        bail!("the two reports are of different kinds");
    }
    // A cold sweep and a sweep share target names and rates, so their rows would pair up.
    if kind == "bench" && base["mode"] != cand["mode"] {
        bail!(
            "the two reports ran different modes ({} and {})",
            base["mode"],
            cand["mode"]
        );
    }
    let comparison = match kind {
        "bench" => compare_bench(
            &serde_json::from_value(base)?,
            &serde_json::from_value(cand)?,
            args.latency,
            args.variants,
        ),
        "ws" => compare_ws(
            &serde_json::from_value(base)?,
            &serde_json::from_value(cand)?,
        ),
        other => bail!("unknown report kind {other:?}"),
    };
    let text = markdown(&comparison);
    println!("{text}");
    if let Some(path) = &args.out {
        fs::write(path, &text).with_context(|| format!("writing {}", path.display()))?;
    }
    if let Some(path) = &args.json {
        report::write_json(path, &comparison)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deltas() {
        assert_eq!(delta_pct(100.0, 110.0), Some(10.0));
        assert_eq!(delta_pct(100.0, 50.0), Some(-50.0));
        assert_eq!(delta_pct(0.0, 5.0), None);
        assert_eq!(fmt_delta(Some(-3.04)), "-3.0%");
        assert_eq!(fmt_delta(None), "n/a");
    }
}
