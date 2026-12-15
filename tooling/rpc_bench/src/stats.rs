//! Per-variant counters and latency histograms.
//!
//! Two latencies are kept for each answered request, at microsecond precision:
//! - *service*: from the moment the request is written to completion of the response;
//! - *corrected*: from the request's intended send time to completion, which also counts
//!   time spent waiting behind earlier requests (see [`crate::schedule`]).
//!
//! Both histograms hold only requests answered with a usable result, so fast error
//! paths cannot make latency look better; errors are counted apart. Timeouts and
//! requests never sent before the drain deadline are added to the corrected histogram
//! at the time they had waited, so its upper percentiles are then lower bounds.

use hdrhistogram::Histogram;
use serde::{Deserialize, Serialize};

use crate::jsonrpc::Verdict;

/// Highest latency a histogram tracks, in microseconds (one hour); larger values are
/// clamped.
const MAX_TRACKED_US: u64 = 3_600_000_000;
const MAX_SAMPLES: usize = 5;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counters {
    /// Requests scheduled during the run.
    pub scheduled: u64,
    /// Requests written to the server.
    pub sent: u64,
    /// HTTP responses with status 200.
    pub http_ok: u64,
    /// HTTP responses with any other status.
    pub http_err: u64,
    /// `result` present and not null, no `error` (all elements, for a batch).
    pub jsonrpc_ok: u64,
    /// `result: null` without an error.
    pub jsonrpc_null: u64,
    /// HTTP 200 with a top-level `error` member.
    pub jsonrpc_err: u64,
    /// HTTP 200 whose body is not a JSON-RPC response.
    pub malformed: u64,
    /// No complete response within the request timeout.
    pub timeout_err: u64,
    /// Connection or protocol failures.
    pub transport_err: u64,
    /// Scheduled but not sent before the drain deadline.
    pub unfinished: u64,
    /// Results that differ from the harvest-time fingerprint (with parity checks on).
    pub parity_mismatch: u64,
}

impl Counters {
    pub fn add(&mut self, other: &Counters) {
        self.scheduled += other.scheduled;
        self.sent += other.sent;
        self.http_ok += other.http_ok;
        self.http_err += other.http_err;
        self.jsonrpc_ok += other.jsonrpc_ok;
        self.jsonrpc_null += other.jsonrpc_null;
        self.jsonrpc_err += other.jsonrpc_err;
        self.malformed += other.malformed;
        self.timeout_err += other.timeout_err;
        self.transport_err += other.transport_err;
        self.unfinished += other.unfinished;
        self.parity_mismatch += other.parity_mismatch;
    }

    /// Requests that did not end in a usable result.
    pub fn failed(&self) -> u64 {
        self.http_err
            + self.jsonrpc_null
            + self.jsonrpc_err
            + self.malformed
            + self.timeout_err
            + self.transport_err
            + self.unfinished
    }

    /// Failed requests as a fraction of scheduled ones.
    pub fn error_rate(&self) -> f64 {
        if self.scheduled == 0 {
            0.0
        } else {
            self.failed() as f64 / self.scheduled as f64
        }
    }

    /// Requests that got any response or definite failure (everything but unfinished).
    pub fn completed(&self) -> u64 {
        self.http_ok + self.http_err + self.timeout_err + self.transport_err
    }
}

/// Percentiles of one histogram, in microseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct LatencySummary {
    pub count: u64,
    pub mean: f64,
    pub p50: u64,
    pub p90: u64,
    pub p95: u64,
    pub p99: u64,
    pub p999: u64,
    pub max: u64,
}

impl LatencySummary {
    pub fn of(histogram: &Histogram<u64>) -> Self {
        if histogram.is_empty() {
            return Self::default();
        }
        Self {
            count: histogram.len(),
            mean: histogram.mean(),
            p50: histogram.value_at_quantile(0.50),
            p90: histogram.value_at_quantile(0.90),
            p95: histogram.value_at_quantile(0.95),
            p99: histogram.value_at_quantile(0.99),
            p999: histogram.value_at_quantile(0.999),
            max: histogram.max(),
        }
    }
}

pub fn new_histogram() -> Histogram<u64> {
    Histogram::new_with_bounds(1, MAX_TRACKED_US, 3).expect("constant histogram bounds are valid")
}

/// Everything recorded for one variant during one run.
#[derive(Debug, Clone)]
pub struct Recorder {
    pub service: Histogram<u64>,
    pub corrected: Histogram<u64>,
    pub counters: Counters,
    pub bytes: u64,
    pub error_samples: Vec<String>,
    pub parity_samples: Vec<String>,
}

impl Default for Recorder {
    fn default() -> Self {
        Self {
            service: new_histogram(),
            corrected: new_histogram(),
            counters: Counters::default(),
            bytes: 0,
            error_samples: Vec::new(),
            parity_samples: Vec::new(),
        }
    }
}

fn push_sample(samples: &mut Vec<String>, sample: impl FnOnce() -> String) {
    if samples.len() < MAX_SAMPLES {
        let sample = sample();
        if !samples.contains(&sample) {
            samples.push(sample);
        }
    }
}

impl Recorder {
    /// An HTTP response arrived.
    pub fn reply(
        &mut self,
        status: u16,
        verdict: Verdict,
        service_us: u64,
        corrected_us: u64,
        bytes: usize,
        error_sample: impl FnOnce() -> String,
    ) {
        self.counters.sent += 1;
        self.bytes += bytes as u64;
        if status != 200 {
            self.counters.http_err += 1;
            push_sample(&mut self.error_samples, || {
                format!("HTTP {status}: {}", error_sample())
            });
            return;
        }
        self.counters.http_ok += 1;
        match verdict {
            Verdict::Ok => {
                self.counters.jsonrpc_ok += 1;
                self.service.saturating_record(service_us.max(1));
                self.corrected.saturating_record(corrected_us.max(1));
            }
            Verdict::NullResult => {
                self.counters.jsonrpc_null += 1;
                push_sample(&mut self.error_samples, || "null result".to_string());
            }
            Verdict::RpcError => {
                self.counters.jsonrpc_err += 1;
                push_sample(&mut self.error_samples, error_sample);
            }
            Verdict::Malformed => {
                self.counters.malformed += 1;
                push_sample(&mut self.error_samples, || {
                    format!("malformed: {}", error_sample())
                });
            }
        }
    }

    pub fn timeout(&mut self, corrected_us: u64) {
        self.counters.sent += 1;
        self.counters.timeout_err += 1;
        self.corrected.saturating_record(corrected_us.max(1));
        push_sample(&mut self.error_samples, || "timeout".to_string());
    }

    pub fn transport_error(&mut self, message: impl FnOnce() -> String) {
        self.counters.sent += 1;
        self.counters.transport_err += 1;
        push_sample(&mut self.error_samples, || {
            format!("transport: {}", message())
        });
    }

    pub fn unfinished(&mut self, corrected_us: u64) {
        self.counters.unfinished += 1;
        self.corrected.saturating_record(corrected_us.max(1));
    }

    pub fn parity_mismatch(&mut self, sample: impl FnOnce() -> String) {
        self.counters.parity_mismatch += 1;
        push_sample(&mut self.parity_samples, sample);
    }

    pub fn merge(&mut self, other: &Recorder) {
        // Both histograms share the same bounds, so adding cannot fail.
        let _ = self.service.add(&other.service);
        let _ = self.corrected.add(&other.corrected);
        self.counters.add(&other.counters);
        self.bytes += other.bytes;
        for sample in &other.error_samples {
            push_sample(&mut self.error_samples, || sample.clone());
        }
        for sample in &other.parity_samples {
            push_sample(&mut self.parity_samples, || sample.clone());
        }
    }

    pub fn report(&self, name: &str, elapsed_s: f64) -> VariantReport {
        let per_second = |n: u64| {
            if elapsed_s > 0.0 {
                n as f64 / elapsed_s
            } else {
                0.0
            }
        };
        VariantReport {
            name: name.to_string(),
            counters: self.counters,
            achieved_rps: per_second(self.counters.completed()),
            ok_rps: per_second(self.counters.jsonrpc_ok),
            bytes: self.bytes,
            bytes_per_sec: per_second(self.bytes),
            error_rate: self.counters.error_rate(),
            service_us: LatencySummary::of(&self.service),
            corrected_us: LatencySummary::of(&self.corrected),
            corrected_is_lower_bound: self.counters.timeout_err + self.counters.unfinished > 0,
            error_samples: self.error_samples.clone(),
            parity_samples: self.parity_samples.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VariantReport {
    pub name: String,
    pub counters: Counters,
    /// Responses and definite failures per second of run time.
    pub achieved_rps: f64,
    /// Usable results per second of run time.
    pub ok_rps: f64,
    pub bytes: u64,
    pub bytes_per_sec: f64,
    pub error_rate: f64,
    pub service_us: LatencySummary,
    pub corrected_us: LatencySummary,
    /// True when timeouts or unsent requests were folded into the corrected histogram.
    pub corrected_is_lower_bound: bool,
    pub error_samples: Vec<String>,
    pub parity_samples: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinated_omission_shows_in_corrected_latency_only() {
        // 1000 requests scheduled 1 ms apart against a server that answers in 100 us,
        // except for one 500 ms stall at request 500. A closed-loop client would send
        // nothing during the stall; the open-loop schedule keeps "sending", so every
        // request intended during the stall waits for it.
        let mut recorder = Recorder::default();
        let service_us = 100;
        let stall_start_us = 500_000;
        let stall_end_us = 1_000_000;
        for i in 0..1000u64 {
            let intended_us = i * 1000;
            let service = if intended_us == stall_start_us {
                stall_end_us - stall_start_us
            } else {
                service_us
            };
            let start = if intended_us > stall_start_us && intended_us < stall_end_us {
                stall_end_us
            } else {
                intended_us
            };
            let done = start + service;
            recorder.reply(
                200,
                Verdict::Ok,
                service,
                done - intended_us,
                10,
                String::new,
            );
        }
        let report = recorder.report("x", 1.0);
        assert_eq!(report.counters.jsonrpc_ok, 1000);
        // Service latency barely notices the stall: one slow request in a thousand.
        assert!(
            report.service_us.p99 <= 101,
            "service p99 {}",
            report.service_us.p99
        );
        assert!(report.service_us.max >= 499_000);
        // Corrected latency shows that half the requests waited, up to 500 ms.
        assert!(
            report.corrected_us.p50 <= 101,
            "corrected p50 {}",
            report.corrected_us.p50
        );
        assert!(
            report.corrected_us.p90 >= 350_000,
            "corrected p90 {}",
            report.corrected_us.p90
        );
        assert!(
            report.corrected_us.p99 >= 490_000,
            "corrected p99 {}",
            report.corrected_us.p99
        );
        assert!(!report.corrected_is_lower_bound);
    }

    #[test]
    fn only_usable_results_enter_the_histograms() {
        let mut recorder = Recorder::default();
        recorder.reply(200, Verdict::Ok, 50, 60, 100, String::new);
        recorder.reply(200, Verdict::RpcError, 5, 6, 80, || {
            "-32000 boom".to_string()
        });
        recorder.reply(200, Verdict::NullResult, 5, 6, 40, String::new);
        recorder.reply(200, Verdict::Malformed, 5, 6, 3, || "<html>".to_string());
        recorder.reply(503, Verdict::Malformed, 5, 6, 3, || "busy".to_string());
        recorder.transport_error(|| "connection reset".to_string());
        recorder.timeout(30_000_000);
        recorder.unfinished(31_000_000);
        recorder.counters.scheduled = 8;
        let report = recorder.report("x", 2.0);
        let c = report.counters;
        assert_eq!((c.sent, c.http_ok, c.http_err), (7, 4, 1));
        assert_eq!(
            (c.jsonrpc_ok, c.jsonrpc_err, c.jsonrpc_null, c.malformed),
            (1, 1, 1, 1)
        );
        assert_eq!((c.timeout_err, c.transport_err, c.unfinished), (1, 1, 1));
        assert_eq!(c.failed(), 7);
        assert!((report.error_rate - 7.0 / 8.0).abs() < 1e-12);
        assert_eq!(report.service_us.count, 1);
        // The usable result plus the timeout and the unsent request.
        assert_eq!(report.corrected_us.count, 3);
        assert!(report.corrected_is_lower_bound);
        assert_eq!(report.bytes, 226);
        assert_eq!(report.ok_rps, 0.5);
        assert!(report.error_samples.iter().any(|s| s == "-32000 boom"));
        assert!(report.error_samples.iter().any(|s| s == "HTTP 503: busy"));
        assert_eq!(report.error_samples.len(), MAX_SAMPLES);
    }

    #[test]
    fn merging_adds_counts_and_histograms() {
        let mut a = Recorder::default();
        let mut b = Recorder::default();
        a.reply(200, Verdict::Ok, 10, 10, 1, String::new);
        b.reply(200, Verdict::Ok, 1000, 1000, 1, String::new);
        b.parity_mismatch(|| "0xabc".to_string());
        a.merge(&b);
        let report = a.report("x", 1.0);
        assert_eq!(report.counters.jsonrpc_ok, 2);
        assert_eq!(report.counters.parity_mismatch, 1);
        assert_eq!(report.service_us.count, 2);
        assert!(report.service_us.max >= 999);
        assert_eq!(report.parity_samples, vec!["0xabc".to_string()]);
    }

    #[test]
    fn huge_latencies_are_clamped_not_dropped() {
        let mut recorder = Recorder::default();
        recorder.reply(200, Verdict::Ok, u64::MAX, u64::MAX, 1, String::new);
        assert_eq!(recorder.service.len(), 1);
    }
}
