//! Engine API interference monitor.
//!
//! Scrapes the node's Prometheus endpoint before and after a run and reports what the
//! consensus client's calls looked like while the load ran: how many `newPayload` and
//! `forkchoiceUpdated` calls the node served and how long they took, the node's memory,
//! and the RPC errors it counted. Any degradation of block import under RPC load shows
//! up here.
//!
//! Durations come from the node's `rpc_request_duration_seconds` histogram, labelled
//! `namespace="engine"`. Its buckets are coarse (5, 10, 25, 50, 100 ms, ...), so the
//! mean is exact but percentiles are interpolated within a bucket, the same way
//! Prometheus' `histogram_quantile` does.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

const DURATION_METRIC: &str = "rpc_request_duration_seconds";
const REQUESTS_METRIC: &str = "rpc_requests_total";
const RSS_METRIC: &str = "process_resident_memory_bytes";
const HEAD_METRICS: &[&str] = &["head_height", "block_number"];
pub const NEW_PAYLOAD_PREFIX: &str = "engine_newPayload";
pub const FORKCHOICE_PREFIX: &str = "engine_forkchoiceUpdated";

/// A cumulative histogram: `(upper bound, cumulative count)` sorted by bound.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Cumulative {
    pub buckets: Vec<(f64, f64)>,
    pub sum: f64,
    pub count: f64,
}

impl Cumulative {
    fn add_bucket(&mut self, le: f64, count: f64) {
        match self.buckets.iter_mut().find(|(bound, _)| *bound == le) {
            Some(bucket) => bucket.1 += count,
            None => {
                self.buckets.push((le, count));
                self.buckets.sort_by(|a, b| a.0.total_cmp(&b.0));
            }
        }
    }

    /// `self - before`, for counters that only grow. A node restart between scrapes
    /// resets them; then the later snapshot alone is the best available delta.
    fn minus(&self, before: &Cumulative) -> Cumulative {
        if self.count < before.count {
            return self.clone();
        }
        let buckets = self
            .buckets
            .iter()
            .map(|(le, count)| {
                let earlier = before
                    .buckets
                    .iter()
                    .find(|(bound, _)| bound == le)
                    .map_or(0.0, |b| b.1);
                (*le, (count - earlier).max(0.0))
            })
            .collect();
        Cumulative {
            buckets,
            sum: (self.sum - before.sum).max(0.0),
            count: self.count - before.count,
        }
    }

    /// Interpolated quantile in seconds; `None` without observations. A quantile that
    /// falls in the `+Inf` bucket reports the highest finite bound.
    pub fn quantile(&self, q: f64) -> Option<f64> {
        if self.count <= 0.0 {
            return None;
        }
        let rank = q.clamp(0.0, 1.0) * self.count;
        let mut lower_bound = 0.0;
        let mut lower_count = 0.0;
        for (le, cumulative) in &self.buckets {
            if *cumulative >= rank {
                if le.is_infinite() {
                    return Some(lower_bound);
                }
                let in_bucket = cumulative - lower_count;
                if in_bucket <= 0.0 {
                    return Some(*le);
                }
                return Some(lower_bound + (le - lower_bound) * (rank - lower_count) / in_bucket);
            }
            if le.is_finite() {
                lower_bound = *le;
            }
            lower_count = *cumulative;
        }
        Some(lower_bound)
    }
}

/// The parts of one scrape the monitor uses.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    pub new_payload: Cumulative,
    pub forkchoice: Cumulative,
    pub rss_bytes: Option<f64>,
    pub head: Option<f64>,
    /// `rpc_requests_total{outcome="error"}` per method.
    pub errors: BTreeMap<String, f64>,
}

impl Snapshot {
    pub fn parse(text: &str) -> Self {
        let mut snapshot = Snapshot::default();
        let mut head_by_name: BTreeMap<String, f64> = BTreeMap::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some(sample) = parse_sample(line) else {
                continue;
            };
            let label = |key: &str| {
                sample
                    .labels
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v.as_str())
            };
            if let Some(kind) = sample.name.strip_prefix(DURATION_METRIC) {
                if label("namespace") != Some("engine") {
                    continue;
                }
                let method = label("method").unwrap_or("");
                let histogram = if method.starts_with(NEW_PAYLOAD_PREFIX) {
                    &mut snapshot.new_payload
                } else if method.starts_with(FORKCHOICE_PREFIX) {
                    &mut snapshot.forkchoice
                } else {
                    continue;
                };
                match kind {
                    "_bucket" => {
                        if let Some(le) = label("le").and_then(parse_float) {
                            histogram.add_bucket(le, sample.value);
                        }
                    }
                    "_sum" => histogram.sum += sample.value,
                    "_count" => histogram.count += sample.value,
                    _ => {}
                }
            } else if sample.name == REQUESTS_METRIC {
                if label("outcome") == Some("error") {
                    let method = label("method").unwrap_or("unknown").to_string();
                    *snapshot.errors.entry(method).or_insert(0.0) += sample.value;
                }
            } else if sample.name == RSS_METRIC {
                snapshot.rss_bytes = Some(sample.value);
            } else if HEAD_METRICS.contains(&sample.name.as_str()) {
                head_by_name.insert(sample.name.clone(), sample.value);
            }
        }
        snapshot.head = HEAD_METRICS
            .iter()
            .find_map(|name| head_by_name.get(*name).copied());
        snapshot
    }
}

struct Sample {
    name: String,
    labels: Vec<(String, String)>,
    value: f64,
}

fn parse_float(text: &str) -> Option<f64> {
    match text {
        "+Inf" | "Inf" => Some(f64::INFINITY),
        "-Inf" => Some(f64::NEG_INFINITY),
        other => other.parse().ok(),
    }
}

/// Parses `name{k="v",...} value [timestamp]`; `None` for anything else.
fn parse_sample(line: &str) -> Option<Sample> {
    let name_end = line.find(|c: char| c == '{' || c.is_whitespace())?;
    let name = line[..name_end].to_string();
    let mut rest = &line[name_end..];
    let mut labels = Vec::new();
    if rest.starts_with('{') {
        let mut chars = rest.char_indices().skip(1).peekable();
        let mut key = String::new();
        let mut closed_at = None;
        while let Some((i, c)) = chars.next() {
            match c {
                '}' => {
                    closed_at = Some(i);
                    break;
                }
                ',' | ' ' => continue,
                '=' => {
                    // Expect a quoted value.
                    let (_, quote) = chars.next()?;
                    if quote != '"' {
                        return None;
                    }
                    let mut value = String::new();
                    loop {
                        let (_, c) = chars.next()?;
                        match c {
                            '\\' => match chars.next()?.1 {
                                'n' => value.push('\n'),
                                other => value.push(other),
                            },
                            '"' => break,
                            other => value.push(other),
                        }
                    }
                    labels.push((std::mem::take(&mut key), value));
                }
                other => key.push(other),
            }
        }
        rest = &rest[closed_at? + 1..];
    }
    let value = parse_float(rest.split_whitespace().next()?)?;
    Some(Sample {
        name,
        labels,
        value,
    })
}

/// One Engine API method family over a window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EngineCalls {
    pub count: u64,
    pub avg_ms: Option<f64>,
    /// Bucket-interpolated.
    pub p50_ms: Option<f64>,
    /// Bucket-interpolated.
    pub p99_ms: Option<f64>,
}

impl EngineCalls {
    fn of(histogram: &Cumulative) -> Self {
        let to_ms = |seconds: f64| seconds * 1000.0;
        Self {
            count: histogram.count.max(0.0).round() as u64,
            avg_ms: (histogram.count > 0.0).then(|| to_ms(histogram.sum / histogram.count)),
            p50_ms: histogram.quantile(0.50).map(to_ms),
            p99_ms: histogram.quantile(0.99).map(to_ms),
        }
    }
}

/// What the node's metrics show for one window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EngineDelta {
    pub window_s: f64,
    pub new_payload: EngineCalls,
    pub forkchoice_updated: EngineCalls,
    pub head_advanced: Option<u64>,
    pub rss_before_bytes: Option<u64>,
    pub rss_after_bytes: Option<u64>,
    /// New `rpc_requests_total{outcome="error"}` per method.
    pub rpc_errors: BTreeMap<String, u64>,
}

impl EngineDelta {
    pub fn between(before: &Snapshot, after: &Snapshot, window_s: f64) -> Self {
        let rpc_errors = after
            .errors
            .iter()
            .filter_map(|(method, count)| {
                let earlier = before.errors.get(method).copied().unwrap_or(0.0);
                let delta = if *count >= earlier {
                    count - earlier
                } else {
                    *count
                };
                (delta > 0.0).then(|| (method.clone(), delta.round() as u64))
            })
            .collect();
        let head_advanced = match (before.head, after.head) {
            (Some(b), Some(a)) if a >= b => Some((a - b).round() as u64),
            _ => None,
        };
        Self {
            window_s,
            new_payload: EngineCalls::of(&after.new_payload.minus(&before.new_payload)),
            forkchoice_updated: EngineCalls::of(&after.forkchoice.minus(&before.forkchoice)),
            head_advanced,
            rss_before_bytes: before.rss_bytes.map(|v| v as u64),
            rss_after_bytes: after.rss_bytes.map(|v| v as u64),
            rpc_errors,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BEFORE: &str = r#"
# HELP rpc_request_duration_seconds Histogram of RPC request handling duration
# TYPE rpc_request_duration_seconds histogram
rpc_request_duration_seconds_bucket{method="engine_newPayloadV4",namespace="engine",le="0.01"} 10
rpc_request_duration_seconds_bucket{method="engine_newPayloadV4",namespace="engine",le="0.025"} 90
rpc_request_duration_seconds_bucket{method="engine_newPayloadV4",namespace="engine",le="+Inf"} 100
rpc_request_duration_seconds_sum{method="engine_newPayloadV4",namespace="engine"} 2.0
rpc_request_duration_seconds_count{method="engine_newPayloadV4",namespace="engine"} 100
rpc_request_duration_seconds_bucket{method="engine_forkchoiceUpdatedV3",namespace="engine",le="0.01"} 50
rpc_request_duration_seconds_bucket{method="engine_forkchoiceUpdatedV3",namespace="engine",le="+Inf"} 50
rpc_request_duration_seconds_sum{method="engine_forkchoiceUpdatedV3",namespace="engine"} 0.25
rpc_request_duration_seconds_count{method="engine_forkchoiceUpdatedV3",namespace="engine"} 50
rpc_request_duration_seconds_bucket{method="eth_call",namespace="rpc",le="0.01"} 999
rpc_requests_total{error_kind="",method="eth_call",namespace="rpc",outcome="success"} 5
rpc_requests_total{error_kind="Internal",method="eth_call",namespace="rpc",outcome="error"} 2
process_resident_memory_bytes 1000
head_height 500
"#;

    const AFTER: &str = r#"
rpc_request_duration_seconds_bucket{method="engine_newPayloadV4",namespace="engine",le="0.01"} 10
rpc_request_duration_seconds_bucket{method="engine_newPayloadV4",namespace="engine",le="0.025"} 92
rpc_request_duration_seconds_bucket{method="engine_newPayloadV4",namespace="engine",le="+Inf"} 104
rpc_request_duration_seconds_bucket{method="engine_newPayloadV5",namespace="engine",le="0.01"} 0
rpc_request_duration_seconds_bucket{method="engine_newPayloadV5",namespace="engine",le="0.025"} 0
rpc_request_duration_seconds_bucket{method="engine_newPayloadV5",namespace="engine",le="+Inf"} 0
rpc_request_duration_seconds_sum{method="engine_newPayloadV4",namespace="engine"} 2.5
rpc_request_duration_seconds_count{method="engine_newPayloadV4",namespace="engine"} 104
rpc_request_duration_seconds_bucket{method="engine_forkchoiceUpdatedV3",namespace="engine",le="0.01"} 54
rpc_request_duration_seconds_bucket{method="engine_forkchoiceUpdatedV3",namespace="engine",le="+Inf"} 54
rpc_request_duration_seconds_sum{method="engine_forkchoiceUpdatedV3",namespace="engine"} 0.27
rpc_request_duration_seconds_count{method="engine_forkchoiceUpdatedV3",namespace="engine"} 54
rpc_requests_total{error_kind="Internal",method="eth_call",namespace="rpc",outcome="error"} 7
rpc_requests_total{error_kind="Internal",method="eth_simulateV1",namespace="rpc",outcome="error"} 1
process_resident_memory_bytes 2000
head_height 504
"#;

    #[test]
    fn parses_engine_histograms_and_ignores_other_namespaces() {
        let snapshot = Snapshot::parse(BEFORE);
        assert_eq!(snapshot.new_payload.count, 100.0);
        assert_eq!(snapshot.new_payload.buckets.len(), 3);
        assert_eq!(snapshot.forkchoice.count, 50.0);
        assert_eq!(snapshot.errors.get("eth_call"), Some(&2.0));
        assert_eq!(snapshot.rss_bytes, Some(1000.0));
        assert_eq!(snapshot.head, Some(500.0));
    }

    #[test]
    fn delta_over_a_window() {
        let delta = EngineDelta::between(&Snapshot::parse(BEFORE), &Snapshot::parse(AFTER), 48.0);
        assert_eq!(delta.new_payload.count, 4);
        assert!((delta.new_payload.avg_ms.unwrap() - 125.0).abs() < 1e-9);
        // 2 of 4 calls in (10, 25] ms and 2 above 25 ms: the median sits at the top
        // of the 25 ms bucket and p99 lands in +Inf, reported as 25 ms.
        assert!((delta.new_payload.p50_ms.unwrap() - 25.0).abs() < 1e-9);
        assert!((delta.new_payload.p99_ms.unwrap() - 25.0).abs() < 1e-9);
        assert_eq!(delta.forkchoice_updated.count, 4);
        assert!((delta.forkchoice_updated.avg_ms.unwrap() - 5.0).abs() < 1e-9);
        assert_eq!(delta.head_advanced, Some(4));
        assert_eq!(delta.rss_after_bytes, Some(2000));
        assert_eq!(delta.rpc_errors.get("eth_call"), Some(&5));
        assert_eq!(delta.rpc_errors.get("eth_simulateV1"), Some(&1));
    }

    #[test]
    fn quantiles_interpolate_within_buckets() {
        let histogram = Cumulative {
            buckets: vec![(0.01, 50.0), (0.02, 100.0), (f64::INFINITY, 100.0)],
            sum: 1.0,
            count: 100.0,
        };
        assert!((histogram.quantile(0.5).unwrap() - 0.01).abs() < 1e-12);
        assert!((histogram.quantile(0.75).unwrap() - 0.015).abs() < 1e-12);
        assert!((histogram.quantile(0.25).unwrap() - 0.005).abs() < 1e-12);
        assert_eq!(Cumulative::default().quantile(0.5), None);
    }

    #[test]
    fn counter_resets_do_not_produce_negative_deltas() {
        let delta = EngineDelta::between(&Snapshot::parse(AFTER), &Snapshot::parse(BEFORE), 1.0);
        assert_eq!(delta.new_payload.count, 100);
        assert_eq!(delta.head_advanced, None);
    }

    #[test]
    fn label_values_with_escapes_and_garbage_lines() {
        let text =
            "weird{a=\"x\\\"}y\",method=\"engine_newPayloadV4\"} 3\nnot a metric\n{broken\nrss 1";
        let sample = parse_sample(text.lines().next().unwrap()).unwrap();
        assert_eq!(sample.labels[0], ("a".to_string(), "x\"}y".to_string()));
        assert_eq!(sample.value, 3.0);
        let snapshot = Snapshot::parse(text);
        assert_eq!(snapshot, Snapshot::default());
    }
}
