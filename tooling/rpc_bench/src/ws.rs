//! `ws-bench`: WebSocket subscription fan-out and head-of-line blocking.
//!
//! `N` clients each subscribe to `newHeads` and `newPendingTransactions` (hashes and/or
//! full transactions). Every notification is timestamped on arrival, then:
//!
//! - **newHeads fan-out**: for each block, the spread between the first and the last
//!   subscriber to receive it, the delay of the first arrival after the block's own
//!   timestamp, and blocks some subscriber never received;
//! - **pending transactions**: delivery rate, the share of transactions each subscriber
//!   received, and how far each delivery lagged the first one;
//! - **head-of-line interference**: the first `--hol-connections` clients also send slow
//!   calls (receipts, simulations, calls) on the same connection while subscribed.
//!   Their notifications are compared with those of the other ("clean") clients: a
//!   server that handles calls and notifications in one loop holds notifications back
//!   while a call runs, or drops them when a buffer fills.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use hdrhistogram::Histogram;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

use crate::bench::Monitor;
use crate::cli::{parse_count, parse_duration, parse_rate, unix_now, unix_now_ms};
use crate::client::{RpcClient, parse_hex_u64};
use crate::engine_metrics::EngineDelta;
use crate::jsonrpc::{self, Verdict};
use crate::prng::{Prng, fnv1a64};
use crate::report;
use crate::schedule::{Arrival, Schedule};
use crate::stats::{LatencySummary, new_histogram};
use crate::workload::Workload;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingMode {
    None,
    Hashes,
    Full,
    Both,
}

#[derive(Debug, Clone, clap::Args)]
pub struct WsArgs {
    /// Node WebSocket URL.
    #[arg(long, default_value = "ws://127.0.0.1:8546")]
    pub url: String,
    /// Subscriber counts; one run per count (e.g. `1,50,200`).
    #[arg(long, value_parser = parse_count, value_delimiter = ',', default_value = "50")]
    pub subscribers: Vec<usize>,
    /// Length of each run. Mainnet makes a block every 12 s; 60 s sees about five.
    #[arg(long, value_parser = parse_duration, default_value = "60s")]
    pub duration: Duration,
    /// Which pending-transaction feeds each subscriber takes.
    #[arg(long, value_enum, default_value_t = PendingMode::Both)]
    pub pending: PendingMode,
    /// Clients that also send slow calls on their subscribed connection. Needs
    /// `--hol-workload`.
    #[arg(long, default_value_t = 0)]
    pub hol_connections: usize,
    /// Slow calls per second on each of those connections.
    #[arg(long, value_parser = parse_rate, default_value = "20")]
    pub hol_rate: f64,
    /// Workload directory providing the slow calls.
    #[arg(long)]
    pub hol_workload: Option<PathBuf>,
    /// Targets the slow calls are drawn from.
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "eth_getBlockReceipts,eth_simulateV1,eth_call"
    )]
    pub hol_targets: Vec<String>,
    /// Pending transactions first seen in this opening window are left out of the
    /// delivery analysis.
    #[arg(long, value_parser = parse_duration, default_value = "3s")]
    pub warmup: Duration,
    /// Notifications first seen in this closing window are left out, since they may
    /// still be in flight to other subscribers.
    #[arg(long, value_parser = parse_duration, default_value = "3s")]
    pub tail: Duration,
    /// Prometheus endpoint of the node, for the Engine API interference monitor.
    #[arg(long)]
    pub metrics_url: Option<String>,
    #[arg(long, default_value_t = 42)]
    pub seed: u64,
    /// Where to write the JSON report.
    #[arg(long)]
    pub report: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Feed {
    Heads,
    PendingHashes,
    PendingFull,
}

enum Event {
    Head {
        sub: usize,
        number: u64,
        timestamp: u64,
        at_us: u64,
        wall_ms: u64,
    },
    Pending {
        sub: usize,
        full: bool,
        key: u64,
        at_us: u64,
    },
    Call {
        latency_us: u64,
        verdict: Verdict,
        sample: Option<String>,
    },
    Error(String),
}

#[derive(Deserialize)]
struct Incoming<'a> {
    #[serde(borrow, default)]
    params: Option<NotificationParams<'a>>,
    #[serde(default)]
    id: Option<u64>,
}

#[derive(Deserialize)]
struct NotificationParams<'a> {
    #[serde(borrow)]
    subscription: Cow<'a, str>,
    #[serde(borrow)]
    result: &'a RawValue,
}

#[derive(Deserialize)]
struct HeadFields<'a> {
    #[serde(borrow)]
    number: Cow<'a, str>,
    #[serde(borrow)]
    timestamp: Cow<'a, str>,
}

#[derive(Deserialize)]
struct TxFields<'a> {
    #[serde(borrow)]
    hash: Cow<'a, str>,
}

fn tx_key(hash: &str) -> u64 {
    fnv1a64(hash.to_ascii_lowercase().as_bytes())
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Connects and subscribes; returns the socket and the feed of each subscription id.
async fn subscribe(url: &str, pending: PendingMode) -> Result<(Socket, HashMap<String, Feed>)> {
    let (mut socket, _) = tokio_tungstenite::connect_async(url)
        .await
        .with_context(|| format!("connecting to {url}"))?;
    let mut wanted: Vec<(u64, Feed, Value)> = vec![(1, Feed::Heads, json!(["newHeads"]))];
    if matches!(pending, PendingMode::Hashes | PendingMode::Both) {
        wanted.push((2, Feed::PendingHashes, json!(["newPendingTransactions"])));
    }
    if matches!(pending, PendingMode::Full | PendingMode::Both) {
        wanted.push((
            3,
            Feed::PendingFull,
            json!(["newPendingTransactions", true]),
        ));
    }
    for (id, _, params) in &wanted {
        let request =
            json!({"jsonrpc": "2.0", "id": id, "method": "eth_subscribe", "params": params});
        socket.send(Message::text(request.to_string())).await?;
    }
    let mut feeds = HashMap::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while feeds.len() < wanted.len() {
        let message = tokio::time::timeout_at(deadline, socket.next())
            .await
            .context("no answer to eth_subscribe within 10s")?
            .context("connection closed while subscribing")??;
        let Message::Text(text) = message else {
            continue;
        };
        let value: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
        let Some(id) = value.get("id").and_then(Value::as_u64) else {
            // An early notification; subscriptions are not all confirmed yet.
            continue;
        };
        let Some((_, feed, _)) = wanted.iter().find(|(wanted_id, _, _)| *wanted_id == id) else {
            continue;
        };
        match value.get("result").and_then(Value::as_str) {
            Some(subscription) => {
                feeds.insert(subscription.to_string(), *feed);
            }
            None => bail!(
                "eth_subscribe {:?} failed: {}",
                feed,
                jsonrpc::error_summary(text.as_bytes())
            ),
        }
    }
    Ok((socket, feeds))
}

/// Slow calls for the head-of-line test.
fn slow_calls(args: &WsArgs) -> Result<Vec<Value>> {
    let Some(dir) = &args.hol_workload else {
        bail!("--hol-connections needs --hol-workload");
    };
    let workload = Workload::load(dir)?;
    let mut calls = Vec::new();
    for name in &args.hol_targets {
        let target = workload
            .target(name)
            .with_context(|| format!("the workload has no target {name:?}"))?;
        calls.extend(
            target
                .requests
                .iter()
                .filter(|r| r.batch_len().is_none())
                .map(|r| r.body.clone()),
        );
    }
    ensure!(!calls.is_empty(), "no slow calls found in the workload");
    Ok(calls)
}

fn micros_since(start: Instant, at: Instant) -> u64 {
    u64::try_from(at.saturating_duration_since(start).as_micros()).unwrap_or(u64::MAX)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HeadsReport {
    pub blocks: usize,
    /// First to last arrival across clean subscribers, per block (µs).
    pub spread_us: LatencySummary,
    /// First arrival minus the block timestamp (ms). Includes the block's propagation to
    /// the node and its import, not only notification.
    pub first_arrival_after_timestamp_ms: Option<Spread>,
    /// Block notifications clean subscribers never received.
    pub missing_clean: u64,
    /// Block notifications slow-call subscribers never received.
    pub missing_hol: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Spread {
    pub min: i64,
    pub p50: i64,
    pub max: i64,
}

impl Spread {
    fn of(mut values: Vec<i64>) -> Option<Self> {
        if values.is_empty() {
            return None;
        }
        values.sort_unstable();
        Some(Self {
            min: values[0],
            p50: values[values.len() / 2],
            max: values[values.len() - 1],
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PendingReport {
    /// Distinct transactions first seen inside the analysis window.
    pub unique: usize,
    pub per_second: f64,
    /// Share of those transactions each clean subscriber received.
    pub delivered_clean: Option<Ratio>,
    pub delivered_hol: Option<Ratio>,
    pub missing_clean: u64,
    pub missing_hol: u64,
    /// Arrival minus the first arrival of the same transaction (µs).
    pub lag_clean_us: LatencySummary,
    pub lag_hol_us: LatencySummary,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Ratio {
    pub min: f64,
    pub p50: f64,
    pub max: f64,
}

impl Ratio {
    fn of(mut values: Vec<f64>) -> Option<Self> {
        if values.is_empty() {
            return None;
        }
        values.sort_by(f64::total_cmp);
        Some(Self {
            min: values[0],
            p50: values[values.len() / 2],
            max: values[values.len() - 1],
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HolReport {
    pub connections: usize,
    pub rate_per_connection: f64,
    pub calls_sent: u64,
    pub calls_ok: u64,
    pub calls_failed: u64,
    pub calls_unanswered: u64,
    pub call_latency_us: LatencySummary,
    /// newHeads arrival on a slow-call connection minus the median clean arrival (µs).
    pub head_stall_us: LatencySummary,
    pub error_samples: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsRun {
    pub subscribers: usize,
    pub connected: usize,
    pub duration_s: f64,
    pub pending_mode: PendingMode,
    pub started_at_unix: u64,
    pub heads: HeadsReport,
    pub pending_hashes: Option<PendingReport>,
    pub pending_full: Option<PendingReport>,
    pub hol: Option<HolReport>,
    pub engine: Option<EngineDelta>,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsReport {
    pub kind: String,
    pub tool_version: String,
    pub url: String,
    pub started_at_unix: u64,
    pub finished_at_unix: u64,
    pub runs: Vec<WsRun>,
}

/// A block's timestamp and its arrivals as (subscriber, µs since start, wall ms).
type HeadArrivals = (u64, Vec<(usize, u64, u64)>);

/// Everything collected during one run.
#[derive(Default)]
struct Collected {
    /// Per block number.
    heads: BTreeMap<u64, HeadArrivals>,
    /// transaction key -> arrivals as (subscriber, µs since start); index 0 = hashes.
    pending: [HashMap<u64, Vec<(usize, u64)>>; 2],
    call_latency: Option<Histogram<u64>>,
    calls_ok: u64,
    calls_failed: u64,
    call_samples: Vec<String>,
    errors: Vec<String>,
}

impl Collected {
    fn absorb(&mut self, event: Event) {
        match event {
            Event::Head {
                sub,
                number,
                timestamp,
                at_us,
                wall_ms,
            } => {
                self.heads
                    .entry(number)
                    .or_insert_with(|| (timestamp, Vec::new()))
                    .1
                    .push((sub, at_us, wall_ms));
            }
            Event::Pending {
                sub,
                full,
                key,
                at_us,
            } => self.pending[usize::from(full)]
                .entry(key)
                .or_default()
                .push((sub, at_us)),
            Event::Call {
                latency_us,
                verdict,
                sample,
            } => {
                if verdict == Verdict::Ok {
                    self.calls_ok += 1;
                    self.call_latency
                        .get_or_insert_with(new_histogram)
                        .saturating_record(latency_us.max(1));
                } else {
                    self.calls_failed += 1;
                    if let Some(sample) = sample
                        && self.call_samples.len() < 5
                        && !self.call_samples.contains(&sample)
                    {
                        self.call_samples.push(sample);
                    }
                }
            }
            Event::Error(message) => {
                if self.errors.len() < 20 {
                    self.errors.push(message);
                }
            }
        }
    }
}

/// Window and population of one analysis.
struct Frame {
    subscribers: usize,
    hol: usize,
    from_us: u64,
    until_us: u64,
}

impl Frame {
    fn is_hol(&self, sub: usize) -> bool {
        sub < self.hol
    }

    fn clean(&self) -> usize {
        self.subscribers - self.hol.min(self.subscribers)
    }
}

fn analyze_heads(collected: &Collected, frame: &Frame) -> (HeadsReport, Histogram<u64>) {
    let mut spread = new_histogram();
    let mut stall = new_histogram();
    let mut first_lag_ms = Vec::new();
    let mut report = HeadsReport::default();
    for (timestamp, arrivals) in collected.heads.values() {
        let Some(first) = arrivals.iter().min_by_key(|a| a.1) else {
            continue;
        };
        if first.1 > frame.until_us {
            continue;
        }
        report.blocks += 1;
        first_lag_ms.push(first.2 as i64 - (*timestamp as i64) * 1000);
        let mut clean: Vec<u64> = arrivals
            .iter()
            .filter(|a| !frame.is_hol(a.0))
            .map(|a| a.1)
            .collect();
        clean.sort_unstable();
        let hol: Vec<u64> = arrivals
            .iter()
            .filter(|a| frame.is_hol(a.0))
            .map(|a| a.1)
            .collect();
        report.missing_clean += (frame.clean() as u64).saturating_sub(clean.len() as u64);
        report.missing_hol += (frame.hol as u64).saturating_sub(hol.len() as u64);
        if let (Some(lo), Some(hi)) = (clean.first(), clean.last()) {
            spread.saturating_record(hi - lo);
            let median = clean[clean.len() / 2];
            for at in hol {
                stall.saturating_record(at.saturating_sub(median));
            }
        }
    }
    report.spread_us = LatencySummary::of(&spread);
    report.first_arrival_after_timestamp_ms = Spread::of(first_lag_ms);
    (report, stall)
}

fn analyze_pending(arrivals: &HashMap<u64, Vec<(usize, u64)>>, frame: &Frame) -> PendingReport {
    let mut per_sub = vec![0u64; frame.subscribers];
    let mut lag_clean = new_histogram();
    let mut lag_hol = new_histogram();
    let mut unique = 0usize;
    for deliveries in arrivals.values() {
        let Some(first) = deliveries.iter().map(|d| d.1).min() else {
            continue;
        };
        if first < frame.from_us || first > frame.until_us {
            continue;
        }
        unique += 1;
        for (sub, at) in deliveries {
            if let Some(count) = per_sub.get_mut(*sub) {
                *count += 1;
            }
            let lag = at - first;
            if frame.is_hol(*sub) {
                lag_hol.saturating_record(lag);
            } else {
                lag_clean.saturating_record(lag);
            }
        }
    }
    let ratio = |hol: bool| {
        Ratio::of(
            per_sub
                .iter()
                .enumerate()
                .filter(|(sub, _)| frame.is_hol(*sub) == hol)
                .map(|(_, count)| {
                    if unique == 0 {
                        0.0
                    } else {
                        (*count as f64 / unique as f64).min(1.0)
                    }
                })
                .collect(),
        )
    };
    let missing = |hol: bool| {
        per_sub
            .iter()
            .enumerate()
            .filter(|(sub, _)| frame.is_hol(*sub) == hol)
            .map(|(_, count)| (unique as u64).saturating_sub(*count))
            .sum()
    };
    let window_s = (frame.until_us.saturating_sub(frame.from_us)) as f64 / 1e6;
    PendingReport {
        unique,
        per_second: if window_s > 0.0 {
            unique as f64 / window_s
        } else {
            0.0
        },
        delivered_clean: ratio(false),
        delivered_hol: ratio(true),
        missing_clean: missing(false),
        missing_hol: missing(true),
        lag_clean_us: LatencySummary::of(&lag_clean),
        lag_hol_us: LatencySummary::of(&lag_hol),
    }
}

#[allow(clippy::too_many_arguments)]
async fn reader(
    sub: usize,
    mut stream: futures_util::stream::SplitStream<Socket>,
    feeds: HashMap<String, Feed>,
    start: Instant,
    end: Instant,
    in_flight: Option<Arc<Mutex<HashMap<u64, Instant>>>>,
    events: mpsc::UnboundedSender<Event>,
) {
    loop {
        let message = match tokio::time::timeout_at(end, stream.next()).await {
            Err(_) | Ok(None) => break,
            Ok(Some(Err(e))) => {
                let _ = events.send(Event::Error(format!("subscriber {sub}: {e}")));
                break;
            }
            Ok(Some(Ok(message))) => message,
        };
        let at = Instant::now();
        let Message::Text(text) = message else {
            continue;
        };
        let Ok(incoming) = serde_json::from_str::<Incoming>(text.as_str()) else {
            let _ = events.send(Event::Error(format!(
                "subscriber {sub}: unparseable message {}",
                jsonrpc::truncate(text.as_str(), 80)
            )));
            continue;
        };
        if let Some(params) = incoming.params {
            let at_us = micros_since(start, at);
            let event = match feeds.get(params.subscription.as_ref()) {
                Some(Feed::Heads) => serde_json::from_str::<HeadFields>(params.result.get())
                    .ok()
                    .and_then(|head| {
                        Some(Event::Head {
                            sub,
                            number: parse_hex_u64(&head.number).ok()?,
                            timestamp: parse_hex_u64(&head.timestamp).ok()?,
                            at_us,
                            wall_ms: unix_now_ms(),
                        })
                    }),
                Some(Feed::PendingHashes) => serde_json::from_str::<Cow<str>>(params.result.get())
                    .ok()
                    .map(|hash| Event::Pending {
                        sub,
                        full: false,
                        key: tx_key(&hash),
                        at_us,
                    }),
                Some(Feed::PendingFull) => serde_json::from_str::<TxFields>(params.result.get())
                    .ok()
                    .map(|tx| Event::Pending {
                        sub,
                        full: true,
                        key: tx_key(&tx.hash),
                        at_us,
                    }),
                None => None,
            };
            if let Some(event) = event {
                let _ = events.send(event);
            }
        } else if let (Some(id), Some(in_flight)) = (incoming.id, &in_flight) {
            let sent = in_flight
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&id);
            if let Some(sent) = sent {
                let verdict = jsonrpc::classify(text.as_bytes(), None);
                let sample =
                    (verdict != Verdict::Ok).then(|| jsonrpc::error_summary(text.as_bytes()));
                let _ = events.send(Event::Call {
                    latency_us: micros_since(sent, at),
                    verdict,
                    sample,
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn slow_caller(
    sub: usize,
    mut sink: futures_util::stream::SplitSink<Socket, Message>,
    calls: Arc<Vec<Value>>,
    rate: f64,
    start: Instant,
    duration: Duration,
    seed: u64,
    in_flight: Arc<Mutex<HashMap<u64, Instant>>>,
) -> u64 {
    let mut rng = Prng::derive(seed ^ sub as u64, "slow-calls");
    let mut sent = 0u64;
    for (i, offset) in
        Schedule::new(rate, duration, Arrival::Constant, seed ^ sub as u64).enumerate()
    {
        tokio::time::sleep_until(start + offset).await;
        let Some(call) = rng.pick(&calls) else { break };
        let id = 1_000_000 + i as u64;
        let mut call = call.clone();
        call["id"] = json!(id);
        in_flight
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, Instant::now());
        if sink.send(Message::text(call.to_string())).await.is_err() {
            break;
        }
        sent += 1;
    }
    sent
}

async fn run_once(
    args: &WsArgs,
    subscribers: usize,
    calls: Option<Arc<Vec<Value>>>,
    monitor: &Monitor,
) -> Result<WsRun> {
    let hol = if calls.is_some() {
        args.hol_connections.min(subscribers)
    } else {
        0
    };
    eprintln!("ws-bench: connecting {subscribers} subscribers ({hol} with slow calls)");
    let connecting: Vec<_> = (0..subscribers)
        .map(|_| {
            let url = args.url.clone();
            let pending = args.pending;
            tokio::spawn(async move { subscribe(&url, pending).await })
        })
        .collect();
    let mut sockets = Vec::with_capacity(subscribers);
    let mut errors = Vec::new();
    for handle in connecting {
        match handle.await? {
            Ok(socket) => sockets.push(socket),
            Err(e) => errors.push(format!("{e:#}")),
        }
    }
    if sockets.is_empty() {
        bail!(
            "no subscriber could connect: {}",
            errors.first().cloned().unwrap_or_default()
        );
    }
    let connected = sockets.len();
    let hol = hol.min(connected);

    let before = monitor.snapshot().await;
    let started_at_unix = unix_now();
    let start = Instant::now();
    let end = start + args.duration;
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let mut readers = Vec::new();
    let mut callers = Vec::new();
    let mut pending_calls = Vec::new();
    for (sub, (socket, feeds)) in sockets.into_iter().enumerate() {
        let (sink, stream) = socket.split();
        let in_flight = if sub < hol {
            let in_flight = Arc::new(Mutex::new(HashMap::new()));
            if let Some(calls) = &calls {
                callers.push(tokio::spawn(slow_caller(
                    sub,
                    sink,
                    calls.clone(),
                    args.hol_rate,
                    start,
                    args.duration,
                    args.seed,
                    in_flight.clone(),
                )));
            }
            pending_calls.push(in_flight.clone());
            Some(in_flight)
        } else {
            // Keep the write half open for the whole run.
            tokio::spawn(async move {
                tokio::time::sleep_until(end).await;
                drop(sink);
            });
            None
        };
        readers.push(tokio::spawn(reader(
            sub,
            stream,
            feeds,
            start,
            end,
            in_flight,
            events_tx.clone(),
        )));
    }
    drop(events_tx);
    let mut collected = Collected::default();
    while let Some(event) = events_rx.recv().await {
        collected.absorb(event);
    }
    for reader in readers {
        reader.await?;
    }
    let mut calls_sent = 0;
    for caller in callers {
        calls_sent += caller.await?;
    }
    let calls_unanswered: u64 = pending_calls
        .iter()
        .map(|p| p.lock().unwrap_or_else(|e| e.into_inner()).len() as u64)
        .sum();
    let engine = Monitor::delta(&before, &monitor.snapshot().await);

    let duration_us = micros_since(start, end);
    let frame = Frame {
        subscribers: connected,
        hol,
        from_us: u64::try_from(args.warmup.as_micros()).unwrap_or(u64::MAX),
        until_us: duration_us.saturating_sub(u64::try_from(args.tail.as_micros()).unwrap_or(0)),
    };
    let (heads, stall) = analyze_heads(
        &collected,
        &Frame {
            from_us: 0,
            ..frame
        },
    );
    let pending_hashes = matches!(args.pending, PendingMode::Hashes | PendingMode::Both)
        .then(|| analyze_pending(&collected.pending[0], &frame));
    let pending_full = matches!(args.pending, PendingMode::Full | PendingMode::Both)
        .then(|| analyze_pending(&collected.pending[1], &frame));
    let hol_report = (hol > 0).then(|| HolReport {
        connections: hol,
        rate_per_connection: args.hol_rate,
        calls_sent,
        calls_ok: collected.calls_ok,
        calls_failed: collected.calls_failed,
        calls_unanswered,
        call_latency_us: collected
            .call_latency
            .as_ref()
            .map(LatencySummary::of)
            .unwrap_or_default(),
        head_stall_us: LatencySummary::of(&stall),
        error_samples: collected.call_samples.clone(),
    });
    errors.extend(collected.errors);
    Ok(WsRun {
        subscribers,
        connected,
        duration_s: args.duration.as_secs_f64(),
        pending_mode: args.pending,
        started_at_unix,
        heads,
        pending_hashes,
        pending_full,
        hol: hol_report,
        engine,
        errors,
    })
}

pub async fn run(args: WsArgs) -> Result<()> {
    ensure!(
        args.url.starts_with("ws://"),
        "--url must be a ws:// URL, got {}",
        args.url
    );
    let calls = if args.hol_connections > 0 {
        Some(Arc::new(slow_calls(&args)?))
    } else {
        None
    };
    // The control client only scrapes metrics here.
    let control = RpcClient::new(
        args.metrics_url
            .as_deref()
            .unwrap_or("http://127.0.0.1:8545"),
        Duration::from_secs(30),
    )?;
    let monitor = Monitor::new(control, args.metrics_url.clone());
    let started_at_unix = unix_now();
    let mut runs = Vec::new();
    for &subscribers in &args.subscribers {
        let run = run_once(&args, subscribers, calls.clone(), &monitor).await?;
        eprintln!("{}", report::ws_run_line(&run));
        runs.push(run);
    }
    let report = WsReport {
        kind: "ws".to_string(),
        tool_version: env!("CARGO_PKG_VERSION").to_string(),
        url: args.url.clone(),
        started_at_unix,
        finished_at_unix: unix_now(),
        runs,
    };
    report::write_json(&args.report, &report)?;
    println!("{}", report::ws_markdown(&report));
    eprintln!("report written to {}", args.report.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(subscribers: usize, hol: usize) -> Frame {
        Frame {
            subscribers,
            hol,
            from_us: 1_000,
            until_us: 100_000,
        }
    }

    #[test]
    fn head_spread_missing_and_stall() {
        let mut collected = Collected::default();
        // Block 10 reaches clean subscribers 1..=3 within 300 us; the slow-call
        // subscriber 0 gets it 50 ms after the clean median. Block 11 never reaches
        // subscriber 3.
        for (sub, at) in [(1, 10_000), (2, 10_100), (3, 10_300), (0, 60_100)] {
            collected.absorb(Event::Head {
                sub,
                number: 10,
                timestamp: 1_000,
                at_us: at,
                wall_ms: 1_000_250,
            });
        }
        for (sub, at) in [(1, 50_000), (2, 50_010), (0, 50_020)] {
            collected.absorb(Event::Head {
                sub,
                number: 11,
                timestamp: 1_012,
                at_us: at,
                wall_ms: 1_012_400,
            });
        }
        // Block 12 arrives after the analysis window and is ignored.
        collected.absorb(Event::Head {
            sub: 1,
            number: 12,
            timestamp: 1_024,
            at_us: 200_000,
            wall_ms: 1_024_100,
        });
        let frame = frame(4, 1);
        let (heads, stall) = analyze_heads(
            &collected,
            &Frame {
                from_us: 0,
                ..frame
            },
        );
        assert_eq!(heads.blocks, 2);
        assert_eq!(heads.missing_clean, 1);
        assert_eq!(heads.missing_hol, 0);
        assert!(heads.spread_us.max >= 299 && heads.spread_us.max <= 301);
        assert_eq!(
            heads.first_arrival_after_timestamp_ms,
            Some(Spread {
                min: 250,
                p50: 400,
                max: 400
            })
        );
        let stall = LatencySummary::of(&stall);
        assert_eq!(stall.count, 2);
        assert!(
            stall.max >= 49_950 && stall.max <= 50_050,
            "stall {}",
            stall.max
        );
    }

    #[test]
    fn pending_delivery_and_lag() {
        let mut arrivals: HashMap<u64, Vec<(usize, u64)>> = HashMap::new();
        // Two transactions in the window, one before it.
        arrivals.insert(1, vec![(0, 5_000), (1, 2_000), (2, 2_100)]);
        arrivals.insert(2, vec![(1, 3_000)]);
        arrivals.insert(3, vec![(1, 500), (2, 600)]);
        let report = analyze_pending(&arrivals, &frame(3, 1));
        assert_eq!(report.unique, 2);
        // Clean subscribers 1 and 2 got 2/2 and 1/2; slow-call subscriber 0 got 1/2.
        assert_eq!(
            report.delivered_clean,
            Some(Ratio {
                min: 0.5,
                p50: 1.0,
                max: 1.0
            })
        );
        assert_eq!(report.missing_clean, 1);
        assert_eq!(report.missing_hol, 1);
        assert_eq!(report.lag_hol_us.count, 1);
        assert!(report.lag_hol_us.max >= 2_990 && report.lag_hol_us.max <= 3_010);
        assert!(report.lag_clean_us.max >= 99 && report.lag_clean_us.max <= 101);
    }

    #[test]
    fn notifications_parse_without_copying_results() {
        let text = r#"{"jsonrpc":"2.0","method":"eth_subscription","params":{"subscription":"0xabc","result":{"number":"0x10","timestamp":"0x5","hash":"0x01"}}}"#;
        let incoming: Incoming = serde_json::from_str(text).unwrap();
        let params = incoming.params.unwrap();
        assert_eq!(params.subscription, "0xabc");
        let head: HeadFields = serde_json::from_str(params.result.get()).unwrap();
        assert_eq!(parse_hex_u64(&head.number).unwrap(), 16);
        let reply: Incoming =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":1000007,"result":[]}"#).unwrap();
        assert_eq!(reply.id, Some(1_000_007));
        assert!(reply.params.is_none());
        assert_eq!(tx_key("0xAB"), tx_key("0xab"));
    }
}
