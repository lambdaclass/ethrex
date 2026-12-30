//! `bench`: open-loop load against a node, as a per-target rate sweep or a weighted mix.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use hdrhistogram::Histogram;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::cli::{parse_duration, parse_rate, unix_now};
use crate::client::{RpcClient, parse_quantity};
use crate::engine_metrics::{EngineDelta, Snapshot};
use crate::harvest;
use crate::jsonrpc::{self, Verdict};
use crate::prng::Prng;
use crate::report;
use crate::schedule::{Arrival, Schedule};
use crate::stats::{LatencySummary, Recorder, VariantReport, new_histogram};
use crate::transport::{Caller, Endpoint, TransportKind};
use crate::workload::{self, Class, MixWeights, Pool, TARGETS, Target, Workload};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Step each target through the rates of its class.
    Sweep,
    /// One weighted mix of all targets at each `--rate`.
    Mix,
    /// Step each cold target (the workload's `cold/` pool) through `--rates-cold`,
    /// sending every request at most once, so each reads a block nothing else in the run
    /// has read.
    ColdSweep,
}

#[derive(Debug, Clone, clap::Args)]
pub struct BenchArgs {
    /// Workload directory written by `harvest`.
    #[arg(long)]
    pub workload: PathBuf,
    /// Node JSON-RPC URL. Also used for health checks and re-pinning, whatever the
    /// transport.
    #[arg(long, default_value = "http://127.0.0.1:8545")]
    pub url: String,
    #[arg(long, value_enum, default_value_t = TransportKind::Http1)]
    pub transport: TransportKind,
    /// Unix socket path for `--transport ipc`.
    #[arg(long)]
    pub ipc: Option<PathBuf>,
    /// Connections to open. With HTTP/1.1 and IPC each carries one request at a time.
    #[arg(long, default_value_t = 64)]
    pub connections: usize,
    /// Concurrent streams per HTTP/2 connection.
    #[arg(long, default_value_t = 16)]
    pub h2_streams: usize,
    #[arg(long, value_enum, default_value_t = Mode::Sweep)]
    pub mode: Mode,
    /// Only these targets (comma-separated names). In a sweep, `target:variant` sweeps
    /// one variant of a target on its own.
    #[arg(long, value_delimiter = ',')]
    pub targets: Vec<String>,
    /// Only targets of these classes.
    #[arg(long, value_enum, value_delimiter = ',')]
    pub classes: Vec<ClassArg>,
    /// Sweep rates (requests/s) for cheap reads: polling and latest-state point reads.
    #[arg(long, value_parser = parse_rate, value_delimiter = ',', default_value = "100,1000,5000,10000")]
    pub rates_cheap: Vec<f64>,
    /// Sweep rates for block, receipt and call reads.
    #[arg(long, value_parser = parse_rate, value_delimiter = ',', default_value = "50,500,2000")]
    pub rates_medium: Vec<f64>,
    /// Sweep rates for simulation, bundles and tracing.
    #[arg(long, value_parser = parse_rate, value_delimiter = ',', default_value = "5,20,100")]
    pub rates_heavy: Vec<f64>,
    /// Sweep rates for batch requests (batches/s).
    #[arg(long, value_parser = parse_rate, value_delimiter = ',', default_value = "20,100,500")]
    pub rates_batch: Vec<f64>,
    /// Cold-sweep rates. Every request of a cold sweep is new, so a target needs as many
    /// cold requests as all its steps send together.
    #[arg(long, value_parser = parse_rate, value_delimiter = ',', default_value = "20,100")]
    pub rates_cold: Vec<f64>,
    /// Mix rates (requests/s); each is one step.
    #[arg(long = "rate", value_parser = parse_rate, value_delimiter = ',', default_value = "200,500")]
    pub mix_rates: Vec<f64>,
    /// Mix weights: a JSON object of `"target"` or `"target:variant"` to weight.
    /// Defaults to the builder/relay production mix.
    #[arg(long)]
    pub weights: Option<PathBuf>,
    /// Length of each step.
    #[arg(long, value_parser = parse_duration, default_value = "15s")]
    pub duration: Duration,
    #[arg(long, value_enum, default_value_t = Arrival::Constant)]
    pub arrival: Arrival,
    /// Per-request timeout.
    #[arg(long, value_parser = parse_duration, default_value = "30s")]
    pub timeout: Duration,
    /// After a step's schedule ends, how long queued requests may still be sent.
    #[arg(long, value_parser = parse_duration, default_value = "10s")]
    pub drain_timeout: Duration,
    /// Pause between steps.
    #[arg(long, value_parser = parse_duration, default_value = "3s")]
    pub cooldown: Duration,
    #[arg(long, default_value_t = 42)]
    pub seed: u64,
    /// Compare results of fixed historical reads with their harvest-time fingerprints.
    #[arg(long)]
    pub verify_parity: bool,
    /// Prometheus endpoint of the node, for the Engine API interference monitor.
    #[arg(long)]
    pub metrics_url: Option<String>,
    /// Quiet window measured before the first step, as an Engine API control.
    #[arg(long, value_parser = parse_duration, default_value = "0s")]
    pub idle_window: Duration,
    /// Use the stored head-relative requests instead of re-pinning them near the head.
    #[arg(long)]
    pub no_refresh: bool,
    /// A step starts only when the latest block is at most this old and the node is not
    /// syncing.
    #[arg(long, value_parser = parse_duration, default_value = "60s")]
    pub max_head_age: Duration,
    /// How long to wait for the node to become healthy before skipping a step.
    #[arg(long, value_parser = parse_duration, default_value = "120s")]
    pub health_wait: Duration,
    /// Skip the rest of a target's rates once a step fails more than this fraction.
    #[arg(long, default_value_t = 0.5)]
    pub max_error_rate: f64,
    /// Where to write the JSON report.
    #[arg(long)]
    pub report: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ClassArg {
    Cheap,
    Medium,
    Heavy,
    Batch,
}

impl From<ClassArg> for Class {
    fn from(value: ClassArg) -> Self {
        match value {
            ClassArg::Cheap => Class::Cheap,
            ClassArg::Medium => Class::Medium,
            ClassArg::Heavy => Class::Heavy,
            ClassArg::Batch => Class::Batch,
        }
    }
}

/// How load is sent; shared by every step.
pub struct LoadConfig {
    pub endpoint: Arc<Endpoint>,
    pub connections: usize,
    pub h2_streams: usize,
    pub timeout: Duration,
    pub drain_timeout: Duration,
    pub arrival: Arrival,
    pub verify_parity: bool,
}

impl LoadConfig {
    pub fn workers(&self) -> usize {
        match self.endpoint.kind {
            TransportKind::Http2 => self.connections * self.h2_streams,
            _ => self.connections,
        }
    }
}

/// Chooses the request for each scheduled slot.
#[derive(Debug, Clone)]
pub enum Picker {
    /// One target, its variants in equal shares.
    Single(usize),
    /// `(pool, variant)` slots with cumulative probabilities.
    Mix(Vec<(usize, usize, f64)>),
    /// The entries of one pool in order from `start`, each sent once; the step ends when
    /// they run out.
    Sequence { pool: usize, start: usize },
}

impl Picker {
    pub fn mix(weights: &MixWeights) -> Self {
        let mut cumulative = 0.0;
        let slots = weights
            .slots
            .iter()
            .map(|(pool, variant, p)| {
                cumulative += p;
                (*pool, *variant, cumulative)
            })
            .collect();
        Picker::Mix(slots)
    }

    fn pools(&self) -> Vec<usize> {
        let mut pools: Vec<usize> = match self {
            Picker::Single(pool) | Picker::Sequence { pool, .. } => vec![*pool],
            Picker::Mix(slots) => slots.iter().map(|s| s.0).collect(),
        };
        pools.sort_unstable();
        pools.dedup();
        pools
    }

    /// Returns `(pool, entry)`.
    fn pick(&self, pools: &[Pool], rng: &mut Prng) -> Option<(usize, usize)> {
        let (pool_index, variant) = match self {
            Picker::Single(pool_index) => {
                let pool = pools.get(*pool_index)?;
                (*pool_index, rng.index(pool.variants.len()))
            }
            Picker::Mix(slots) => {
                let r = rng.next_f64() * slots.last()?.2;
                let at = slots.partition_point(|s| s.2 <= r).min(slots.len() - 1);
                (slots[at].0, slots[at].1)
            }
            Picker::Sequence { .. } => return self.pick_slot(pools, rng, 0),
        };
        let entries = pools.get(pool_index)?.by_variant.get(variant)?;
        let entry = *rng.pick(entries)?;
        Some((pool_index, entry))
    }

    /// The request for the `slot`-th send of a step. Only a sequence looks at `slot`; it
    /// returns `None` once its entries run out.
    fn pick_slot(&self, pools: &[Pool], rng: &mut Prng, slot: usize) -> Option<(usize, usize)> {
        match self {
            Picker::Sequence { pool, start } => {
                let entry = start.checked_add(slot)?;
                (entry < pools.get(*pool)?.entries.len()).then_some((*pool, entry))
            }
            _ => self.pick(pools, rng),
        }
    }
}

struct Job {
    pool: usize,
    entry: usize,
    intended: Instant,
}

/// Recorders of one run, indexed `[pool][variant]`; `None` for pools the run skips.
type Recorders = Vec<Option<Vec<Mutex<Recorder>>>>;

pub struct RunOutcome {
    pub elapsed_s: f64,
    pub recorders: Vec<Option<Vec<Recorder>>>,
    pub scheduler_lag: Histogram<u64>,
}

fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

fn lock(recorder: &Mutex<Recorder>) -> std::sync::MutexGuard<'_, Recorder> {
    // A worker that panicked mid-record leaves counts that are still usable.
    recorder
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Runs one open-loop step: `rate` requests/s for `duration`, chosen by `picker`.
pub async fn run_open_loop(
    config: &LoadConfig,
    pools: Arc<Vec<Pool>>,
    picker: &Picker,
    rate: f64,
    duration: Duration,
    seed: u64,
) -> Result<RunOutcome> {
    let used = picker.pools();
    ensure!(!used.is_empty(), "nothing to run");
    for &pool in &used {
        ensure!(
            pools.get(pool).is_some_and(|p| !p.is_empty()),
            "target has no requests"
        );
    }
    let recorders: Arc<Recorders> = Arc::new(
        (0..pools.len())
            .map(|i| {
                used.contains(&i).then(|| {
                    (0..pools[i].variants.len())
                        .map(|_| Mutex::new(Recorder::default()))
                        .collect()
                })
            })
            .collect(),
    );

    // Open every connection before the clock starts.
    let workers = config.workers().max(1);
    let mut callers = Vec::with_capacity(workers);
    match config.endpoint.kind {
        TransportKind::Http2 => {
            let mut senders = Vec::new();
            for _ in 0..config.connections.max(1) {
                senders.push(config.endpoint.connect_http2().await?);
            }
            for i in 0..workers {
                callers.push(Caller::shared_http2(
                    config.endpoint.clone(),
                    senders[i % senders.len()].clone(),
                ));
            }
        }
        _ => {
            let mut connecting = Vec::with_capacity(workers);
            for _ in 0..workers {
                let endpoint = config.endpoint.clone();
                connecting.push(tokio::spawn(async move {
                    let mut caller = Caller::new(endpoint);
                    let connected = caller.connect().await;
                    (caller, connected)
                }));
            }
            let mut first_error = None;
            for handle in connecting {
                let (caller, connected) = handle.await?;
                if let Err(e) = connected {
                    first_error.get_or_insert(e);
                }
                callers.push(caller);
            }
            if let Some(e) = first_error {
                return Err(e.context("opening load connections"));
            }
        }
    }

    let (sender, receiver) = mpsc::unbounded_channel::<Job>();
    let receiver = Arc::new(tokio::sync::Mutex::new(receiver));
    let start = Instant::now() + Duration::from_millis(20);
    let drain_deadline = start + duration + config.drain_timeout;
    let mut handles = Vec::with_capacity(workers);
    for mut caller in callers {
        let receiver = receiver.clone();
        let pools = pools.clone();
        let recorders = recorders.clone();
        let timeout = config.timeout;
        let verify_parity = config.verify_parity;
        handles.push(tokio::spawn(async move {
            let mut last_done = start;
            loop {
                let job = receiver.lock().await.recv().await;
                let Some(job) = job else { break };
                let entry = &pools[job.pool].entries[job.entry];
                let Some(recorder) = recorders[job.pool]
                    .as_ref()
                    .and_then(|r| r.get(entry.variant))
                else {
                    continue;
                };
                let sent = Instant::now();
                if sent > drain_deadline {
                    lock(recorder).unfinished(micros(sent - job.intended));
                    continue;
                }
                match tokio::time::timeout(timeout, caller.call(entry.body.clone())).await {
                    Ok(Ok(reply)) => {
                        let done = Instant::now();
                        last_done = last_done.max(done);
                        let verdict = if reply.status == 200 {
                            jsonrpc::classify(&reply.body, entry.batch_len)
                        } else {
                            Verdict::Malformed
                        };
                        let mismatch = match (&entry.fingerprint, verify_parity, verdict) {
                            (Some(expected), true, Verdict::Ok) => {
                                let got = jsonrpc::fingerprint(&reply.body, entry.batch_len);
                                (got.as_deref() != Some(expected.as_str())).then(|| {
                                    format!(
                                        "expected {expected}, got {} for {}",
                                        got.unwrap_or_else(|| "nothing".to_string()),
                                        jsonrpc::truncate(
                                            &String::from_utf8_lossy(&entry.body),
                                            120
                                        )
                                    )
                                })
                            }
                            _ => None,
                        };
                        let mut recorder = lock(recorder);
                        recorder.reply(
                            reply.status,
                            verdict,
                            micros(done - sent),
                            micros(done - job.intended),
                            reply.body.len(),
                            || jsonrpc::error_summary(&reply.body),
                        );
                        if let Some(sample) = mismatch {
                            recorder.parity_mismatch(|| sample);
                        }
                    }
                    Ok(Err(error)) => {
                        last_done = last_done.max(Instant::now());
                        lock(recorder).transport_error(|| format!("{error:#}"));
                    }
                    Err(_) => {
                        // The connection may still deliver this response later.
                        caller.reset();
                        let now = Instant::now();
                        last_done = last_done.max(now);
                        lock(recorder).timeout(micros(now - job.intended));
                    }
                }
            }
            last_done
        }));
    }

    // The scheduler runs on its own thread and sleeps with the operating system's timer
    // (tens of microseconds) rather than the async runtime's millisecond wheel, which
    // would add up to a millisecond to the corrected latency of every request. When it
    // falls behind it sends every overdue job at once; each keeps its intended time.
    let scheduler = {
        let pools = pools.clone();
        let picker = picker.clone();
        let start = start.into_std();
        let arrival = config.arrival;
        tokio::task::spawn_blocking(move || {
            let mut rng = Prng::derive(seed, "picker");
            let mut lag = new_histogram();
            let mut scheduled: Vec<Vec<u64>> =
                pools.iter().map(|p| vec![0; p.variants.len()]).collect();
            for (slot, offset) in Schedule::new(rate, duration, arrival, seed).enumerate() {
                let Some((pool, entry)) = picker.pick_slot(&pools, &mut rng, slot) else {
                    // A sequence ends the step when it has sent every entry once.
                    if matches!(picker, Picker::Sequence { .. }) {
                        break;
                    }
                    bail!("the picker found no request");
                };
                let intended = start + offset;
                let now = std::time::Instant::now();
                if intended > now {
                    std::thread::sleep(intended - now);
                }
                lag.saturating_record(micros(
                    std::time::Instant::now().saturating_duration_since(intended),
                ));
                scheduled[pool][pools[pool].entries[entry].variant] += 1;
                let job = Job {
                    pool,
                    entry,
                    intended: Instant::from_std(intended),
                };
                if sender.send(job).is_err() {
                    break;
                }
            }
            Ok((lag, scheduled))
        })
    };
    let (lag, scheduled) = scheduler.await??;

    let mut last_done = start;
    for handle in handles {
        last_done = last_done.max(handle.await?);
    }
    let elapsed_s = last_done
        .saturating_duration_since(start)
        .as_secs_f64()
        .max(duration.as_secs_f64());

    let recorders = Arc::try_unwrap(recorders)
        .map_err(|_| anyhow::anyhow!("workers still hold the recorders"))?;
    let recorders = recorders
        .into_iter()
        .enumerate()
        .map(|(pool, per_variant)| {
            per_variant.map(|per_variant| {
                per_variant
                    .into_iter()
                    .enumerate()
                    .map(|(variant, recorder)| {
                        let mut recorder = recorder.into_inner().unwrap_or_else(|p| p.into_inner());
                        recorder.counters.scheduled = scheduled[pool][variant];
                        recorder
                    })
                    .collect()
            })
        })
        .collect();
    Ok(RunOutcome {
        elapsed_s,
        recorders,
        scheduler_lag: lag,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkloadSummary {
    pub dir: String,
    pub chain_id: u64,
    pub harvest_head: u64,
    pub created_at_unix: u64,
    pub seed: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepReport {
    /// Target name, or `mix`.
    pub target: String,
    pub class: Option<Class>,
    pub target_rps: f64,
    pub started_at_unix: u64,
    pub head_at_start: Option<u64>,
    pub head_age_s_at_start: Option<f64>,
    /// Lowest and highest pinned block among the head-relative requests used.
    pub pinned_blocks: Option<(u64, u64)>,
    /// Why the step did not run, when it did not.
    pub skipped: Option<String>,
    pub elapsed_s: f64,
    /// Dispatch time minus intended time; high values mean the generator fell behind.
    pub scheduler_lag_us: LatencySummary,
    pub total: Option<VariantReport>,
    /// Per target (mix steps only).
    pub targets: Vec<VariantReport>,
    pub variants: Vec<VariantReport>,
    pub engine: Option<EngineDelta>,
}

impl StepReport {
    fn skipped(target: &str, class: Option<Class>, rate: f64, reason: String) -> Self {
        Self {
            target: target.to_string(),
            class,
            target_rps: rate,
            started_at_unix: unix_now(),
            head_at_start: None,
            head_age_s_at_start: None,
            pinned_blocks: None,
            skipped: Some(reason),
            elapsed_s: 0.0,
            scheduler_lag_us: LatencySummary::default(),
            total: None,
            targets: Vec::new(),
            variants: Vec::new(),
            engine: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchReport {
    pub kind: String,
    pub tool_version: String,
    pub mode: Mode,
    pub transport: TransportKind,
    pub target_url: String,
    pub connections: usize,
    pub workers: usize,
    pub arrival: Arrival,
    pub step_duration_s: f64,
    pub timeout_s: f64,
    pub seed: u64,
    pub verify_parity: bool,
    pub started_at_unix: u64,
    pub finished_at_unix: u64,
    pub workload: WorkloadSummary,
    /// Engine API calls during the quiet control window, if one was measured.
    pub idle_engine: Option<EngineDelta>,
    /// Engine API calls over the whole benchmark.
    pub engine_total: Option<EngineDelta>,
    pub steps: Vec<StepReport>,
    /// Targets dropped from a mix and other deviations from the requested plan.
    #[serde(default)]
    pub notes: Vec<String>,
    /// How much of each cold pool a cold sweep used.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cold_pools: Vec<ColdPoolUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColdPoolUsage {
    pub target: String,
    /// Requests in the pool; no two read the same block.
    pub entries: usize,
    /// Requests sent from it, each once.
    pub used: usize,
}

/// What a cold sweep can and cannot promise, written into its report.
pub const COLD_SWEEP_NOTE: &str = "cold sweep: every request reads a block that no other \
request of the pool reads, and none is sent twice. The results were not cached by the node \
only if it was started after the harvest (which reads every cold request once) and served \
no earlier cold sweep; the operating system's page cache may still hold the data.";

/// The node's state as seen by the health gate.
#[derive(Debug, Clone, Copy)]
pub struct Health {
    pub syncing: bool,
    pub head: u64,
    pub head_age_s: f64,
}

pub async fn health(client: &RpcClient) -> Result<Health> {
    let syncing = !matches!(
        client.expect("eth_syncing", json!([])).await?,
        Value::Bool(false)
    );
    let latest = client
        .expect("eth_getBlockByNumber", json!(["latest", false]))
        .await?;
    let head = parse_quantity(&latest["number"]).context("latest block number")?;
    let timestamp = parse_quantity(&latest["timestamp"]).context("latest block timestamp")?;
    let now_ms = crate::cli::unix_now_ms();
    let head_age_s = (now_ms as f64 / 1000.0 - timestamp as f64).max(0.0);
    Ok(Health {
        syncing,
        head,
        head_age_s,
    })
}

/// Waits until the node is synced and its head is fresh; `Err` with the reason if it
/// does not get there within `wait`.
async fn wait_healthy(
    client: &RpcClient,
    max_head_age: Duration,
    wait: Duration,
) -> Result<Health, String> {
    let deadline = Instant::now() + wait;
    loop {
        let reason = match health(client).await {
            Ok(h) if !h.syncing && h.head_age_s <= max_head_age.as_secs_f64() => return Ok(h),
            Ok(h) if h.syncing => format!("node is syncing (head {})", h.head),
            Ok(h) => format!("head {} is {:.0}s old", h.head, h.head_age_s),
            Err(e) => format!("health check failed: {e:#}"),
        };
        if Instant::now() >= deadline {
            return Err(reason);
        }
        eprintln!("waiting for the node: {reason}");
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// Scrapes the node's metrics; failures only cost the interference numbers.
pub struct Monitor {
    client: RpcClient,
    url: Option<String>,
}

impl Monitor {
    pub fn new(client: RpcClient, url: Option<String>) -> Self {
        Self { client, url }
    }

    pub async fn snapshot(&self) -> Option<(Instant, Snapshot)> {
        let url = self.url.as_ref()?;
        match self.client.get_text(url).await {
            Ok(text) => Some((Instant::now(), Snapshot::parse(&text))),
            Err(e) => {
                eprintln!("metrics scrape failed: {e:#}");
                None
            }
        }
    }

    pub fn delta(
        before: &Option<(Instant, Snapshot)>,
        after: &Option<(Instant, Snapshot)>,
    ) -> Option<EngineDelta> {
        let (t0, s0) = before.as_ref()?;
        let (t1, s1) = after.as_ref()?;
        Some(EngineDelta::between(
            s0,
            s1,
            t1.saturating_duration_since(*t0).as_secs_f64(),
        ))
    }
}

#[allow(clippy::too_many_arguments)]
fn step_report(
    target: &str,
    class: Option<Class>,
    rate: f64,
    started_at_unix: u64,
    health: Option<Health>,
    pools: &[Pool],
    outcome: &RunOutcome,
    engine: Option<EngineDelta>,
) -> StepReport {
    let mut total = Recorder::default();
    let mut targets = Vec::new();
    let mut variants = Vec::new();
    let mut pinned: Option<(u64, u64)> = None;
    for (pool_index, per_variant) in outcome.recorders.iter().enumerate() {
        let Some(per_variant) = per_variant else {
            continue;
        };
        let pool = &pools[pool_index];
        let mut pool_total = Recorder::default();
        for (variant, recorder) in per_variant.iter().enumerate() {
            variants.push(recorder.report(&pool.variant_label(variant), outcome.elapsed_s));
            pool_total.merge(recorder);
        }
        if let Some((lo, hi)) = pool.pinned_range() {
            pinned = Some(match pinned {
                Some((a, b)) => (a.min(lo), b.max(hi)),
                None => (lo, hi),
            });
        }
        targets.push(pool_total.report(&pool.target, outcome.elapsed_s));
        total.merge(&pool_total);
    }
    let is_mix = targets.len() > 1;
    StepReport {
        target: target.to_string(),
        class,
        target_rps: rate,
        started_at_unix,
        head_at_start: health.map(|h| h.head),
        head_age_s_at_start: health.map(|h| h.head_age_s),
        pinned_blocks: pinned,
        skipped: None,
        elapsed_s: outcome.elapsed_s,
        scheduler_lag_us: LatencySummary::of(&outcome.scheduler_lag),
        total: Some(total.report(target, outcome.elapsed_s)),
        targets: if is_mix { targets } else { Vec::new() },
        variants,
        engine,
    }
}

fn rates_for(args: &BenchArgs, class: Class) -> &[f64] {
    match class {
        Class::Cheap => &args.rates_cheap,
        Class::Medium => &args.rates_medium,
        Class::Heavy => &args.rates_heavy,
        Class::Batch => &args.rates_batch,
    }
}

/// Re-pins head-relative targets near the current head, unless disabled.
async fn refresh(
    client: &RpcClient,
    workload: &mut Workload,
    names: &[&str],
    args: &BenchArgs,
) -> Result<()> {
    if args.no_refresh || names.is_empty() {
        return Ok(());
    }
    let head = client.block_number().await?;
    eprintln!("re-pinning {} near head {head}", names.join(", "));
    let targets =
        harvest::head_relative_targets(client, &workload.meta.head_relative, head, names, 16)
            .await?;
    for target in targets {
        workload.replace_target(target);
    }
    Ok(())
}

pub async fn run(args: BenchArgs) -> Result<()> {
    ensure!(args.connections > 0, "--connections must be positive");
    ensure!(args.h2_streams > 0, "--h2-streams must be positive");
    let mut workload = Workload::load(&args.workload)?;
    let client = RpcClient::new(&args.url, Duration::from_secs(60))?;
    let chain_id = parse_quantity(&client.expect("eth_chainId", json!([])).await?)?;
    ensure!(
        chain_id == workload.meta.chain_id,
        "the node is on chain {chain_id} but the workload was harvested on chain {}",
        workload.meta.chain_id
    );
    let config = LoadConfig {
        endpoint: Arc::new(Endpoint::new(args.transport, &args.url, args.ipc.clone())?),
        connections: args.connections,
        h2_streams: args.h2_streams,
        timeout: args.timeout,
        drain_timeout: args.drain_timeout,
        arrival: args.arrival,
        verify_parity: args.verify_parity,
    };
    let monitor = Monitor::new(client.clone(), args.metrics_url.clone());
    let started_at_unix = unix_now();

    let idle_engine = if args.idle_window.is_zero() || args.metrics_url.is_none() {
        None
    } else {
        eprintln!("measuring a {:?} idle control window", args.idle_window);
        let before = monitor.snapshot().await;
        tokio::time::sleep(args.idle_window).await;
        Monitor::delta(&before, &monitor.snapshot().await)
    };
    let total_before = monitor.snapshot().await;

    // Sweep units in catalog order: a whole target, or one of its variants when
    // `--targets` names `target:variant`.
    let mut selected: Vec<(&str, Class, Option<&str>)> = Vec::new();
    for (name, class) in TARGETS.iter().copied() {
        if !(args.classes.is_empty() || args.classes.iter().any(|c| Class::from(*c) == class)) {
            continue;
        }
        if args.targets.is_empty() {
            selected.push((name, class, None));
            continue;
        }
        for wanted in &args.targets {
            let (target, variant) = workload::split_key(wanted);
            if target == name && !selected.contains(&(name, class, variant)) {
                selected.push((name, class, variant));
            }
        }
    }
    for wanted in &args.targets {
        let (target, variant) = workload::split_key(wanted);
        ensure!(
            workload::class_of(target).is_some() && variant.is_none_or(|v| !v.is_empty()),
            "unknown target {wanted:?}"
        );
    }
    let mut cold_pools = Vec::new();

    let mut steps = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    match args.mode {
        Mode::Sweep => {
            for (name, class, variant) in selected {
                if workload.target(name).is_none_or(|t| t.requests.is_empty()) {
                    eprintln!("skipping {name}: no requests in the workload");
                    continue;
                }
                if workload::is_head_relative(name)
                    && let Err(e) = refresh(&client, &mut workload, &[name], &args).await
                {
                    let reason = format!("re-pinning failed: {e:#}");
                    eprintln!("skipping {name}: {reason}");
                    steps.push(StepReport::skipped(name, Some(class), 0.0, reason));
                    continue;
                }
                let Some(target) = workload.target(name) else {
                    continue;
                };
                if target.requests.is_empty() {
                    let reason = "no request survived re-pinning".to_string();
                    eprintln!("skipping {name}: {reason}");
                    steps.push(StepReport::skipped(name, Some(class), 0.0, reason));
                    continue;
                }
                let only_variant;
                let (target, label) = match variant {
                    None => (target, name.to_string()),
                    Some(variant) => {
                        only_variant = target.only_variant(variant);
                        let label = workload::variant_label(name, variant);
                        if only_variant.requests.is_empty() {
                            eprintln!("skipping {label}: no requests of that variant");
                            continue;
                        }
                        (&only_variant, label)
                    }
                };
                let pools = Arc::new(vec![Pool::from_target(target)?]);
                let picker = Picker::Single(0);
                let mut give_up: Option<String> = None;
                for &rate in rates_for(&args, class) {
                    if let Some(reason) = &give_up {
                        steps.push(StepReport::skipped(
                            &label,
                            Some(class),
                            rate,
                            reason.clone(),
                        ));
                        continue;
                    }
                    let step = run_step(
                        &args,
                        &config,
                        &client,
                        &monitor,
                        &label,
                        Some(class),
                        pools.clone(),
                        &picker,
                        rate,
                        steps.len() as u64,
                    )
                    .await?;
                    if let Some(total) = &step.total
                        && total.error_rate > args.max_error_rate
                    {
                        give_up = Some(format!(
                            "previous rate failed {:.0}% of requests",
                            total.error_rate * 100.0
                        ));
                    }
                    if step.skipped.is_some() {
                        give_up = step.skipped.clone();
                    }
                    steps.push(step);
                    tokio::time::sleep(args.cooldown).await;
                }
            }
        }
        Mode::Mix => {
            let weights = match &args.weights {
                Some(path) => MixWeights::parse_file(path)?,
                None => MixWeights::builder_relay(),
            };
            let head_relative: Vec<&str> = weights
                .iter()
                .map(|(key, _)| key.split_once(':').map_or(key.as_str(), |(t, _)| t))
                .filter(|t| workload::is_head_relative(t))
                .collect();
            for &rate in &args.mix_rates {
                if let Err(e) = refresh(&client, &mut workload, &head_relative, &args).await {
                    // Without fresh pins these targets would only measure errors.
                    for name in &head_relative {
                        if let Some(class) = workload::class_of(name) {
                            workload.replace_target(Target {
                                name: name.to_string(),
                                class,
                                requests: Vec::new(),
                                rejected: 0,
                            });
                        }
                    }
                    notes.push(format!("mix @ {rate}: re-pinning failed ({e:#})"));
                }
                let pools: Vec<Pool> = workload
                    .targets
                    .iter()
                    .map(Pool::from_target)
                    .collect::<Result<_>>()?;
                // Targets with no usable request leave the mix; the rest keep their
                // relative weights.
                let usable: Vec<(String, f64)> = weights
                    .iter()
                    .filter(|(key, _)| {
                        let name = key.split_once(':').map_or(key.as_str(), |(t, _)| t);
                        let ok = pools.iter().any(|p| p.target == name && !p.is_empty());
                        if !ok {
                            notes.push(format!(
                                "mix @ {rate}: {key} has no usable request and was left out"
                            ));
                        }
                        ok
                    })
                    .cloned()
                    .collect();
                let picker = Picker::mix(&MixWeights::resolve(&usable, &pools)?);
                let step = run_step(
                    &args,
                    &config,
                    &client,
                    &monitor,
                    "mix",
                    None,
                    Arc::new(pools),
                    &picker,
                    rate,
                    steps.len() as u64,
                )
                .await?;
                steps.push(step);
                tokio::time::sleep(args.cooldown).await;
            }
        }
        Mode::ColdSweep => {
            ensure!(
                selected.iter().all(|(_, _, variant)| variant.is_none()),
                "a cold sweep runs whole targets; drop the :variant from --targets"
            );
            let cold_dir = args.workload.join(workload::COLD_DIR);
            ensure!(
                cold_dir.join("workload.json").exists(),
                "{} has no cold pool; harvest one with --cold-blocks",
                args.workload.display()
            );
            let cold = Workload::load(&cold_dir)?;
            let plan: Vec<(&str, Class, Pool)> = selected
                .iter()
                .filter_map(|(name, class, _)| {
                    let target = cold.target(name).filter(|t| !t.requests.is_empty())?;
                    Some(Pool::from_target(target).map(|pool| (*name, *class, pool)))
                })
                .collect::<Result<_>>()?;
            ensure!(
                !plan.is_empty(),
                "no selected target has a cold pool (cold targets: {})",
                workload::COLD_TARGETS.join(", ")
            );
            // Steps never reuse a request, so the whole plan must fit before any load.
            let needed: u64 = args
                .rates_cold
                .iter()
                .map(|rate| Schedule::new(*rate, args.duration, args.arrival, 0).expected_len())
                .sum();
            let short: Vec<String> = plan
                .iter()
                .filter(|(_, _, pool)| (pool.entries.len() as u64) < needed)
                .map(|(name, _, pool)| format!("{name} has {}", pool.entries.len()))
                .collect();
            ensure!(
                short.is_empty(),
                "a cold sweep at {:?} req/s for {:?} per step sends {needed} requests per target, \
                 but {}; harvest with a larger --cold-blocks, or lower --rates-cold or --duration",
                args.rates_cold,
                args.duration,
                short.join(", ")
            );
            notes.push(COLD_SWEEP_NOTE.to_string());
            for (name, class, pool) in plan {
                let entries = pool.entries.len();
                let pools = Arc::new(vec![pool]);
                let mut used = 0usize;
                let mut give_up: Option<String> = None;
                for &rate in &args.rates_cold {
                    if let Some(reason) = &give_up {
                        steps.push(StepReport::skipped(name, Some(class), rate, reason.clone()));
                        continue;
                    }
                    let picker = Picker::Sequence {
                        pool: 0,
                        start: used,
                    };
                    let step = run_step(
                        &args,
                        &config,
                        &client,
                        &monitor,
                        name,
                        Some(class),
                        pools.clone(),
                        &picker,
                        rate,
                        steps.len() as u64,
                    )
                    .await?;
                    used += step
                        .total
                        .as_ref()
                        .map_or(0, |total| total.counters.scheduled as usize);
                    if let Some(total) = &step.total
                        && total.error_rate > args.max_error_rate
                    {
                        give_up = Some(format!(
                            "previous rate failed {:.0}% of requests",
                            total.error_rate * 100.0
                        ));
                    }
                    if step.skipped.is_some() {
                        give_up = step.skipped.clone();
                    }
                    if used >= entries && give_up.is_none() {
                        notes.push(format!(
                            "cold sweep: {name} used its whole pool of {entries} at {rate} req/s"
                        ));
                        give_up = Some("the cold pool is used up".to_string());
                    }
                    steps.push(step);
                    tokio::time::sleep(args.cooldown).await;
                }
                cold_pools.push(ColdPoolUsage {
                    target: name.to_string(),
                    entries,
                    used,
                });
            }
        }
    }

    let engine_total = Monitor::delta(&total_before, &monitor.snapshot().await);
    let report = BenchReport {
        kind: "bench".to_string(),
        tool_version: env!("CARGO_PKG_VERSION").to_string(),
        mode: args.mode,
        transport: args.transport,
        target_url: config.endpoint.describe(),
        connections: args.connections,
        workers: config.workers(),
        arrival: args.arrival,
        step_duration_s: args.duration.as_secs_f64(),
        timeout_s: args.timeout.as_secs_f64(),
        seed: args.seed,
        verify_parity: args.verify_parity,
        started_at_unix,
        finished_at_unix: unix_now(),
        workload: WorkloadSummary {
            dir: args.workload.display().to_string(),
            chain_id: workload.meta.chain_id,
            harvest_head: workload.meta.head,
            created_at_unix: workload.meta.created_at_unix,
            seed: workload.meta.seed,
        },
        idle_engine,
        engine_total,
        steps,
        notes,
        cold_pools,
    };
    report::write_json(&args.report, &report)?;
    println!("{}", report::bench_markdown(&report));
    eprintln!("report written to {}", args.report.display());
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_step(
    args: &BenchArgs,
    config: &LoadConfig,
    client: &RpcClient,
    monitor: &Monitor,
    target: &str,
    class: Option<Class>,
    pools: Arc<Vec<Pool>>,
    picker: &Picker,
    rate: f64,
    step_index: u64,
) -> Result<StepReport> {
    let health = match wait_healthy(client, args.max_head_age, args.health_wait).await {
        Ok(health) => health,
        Err(reason) => {
            eprintln!("skipping {target} @ {rate} rps: {reason}");
            return Ok(StepReport::skipped(target, class, rate, reason));
        }
    };
    let started_at_unix = unix_now();
    let before = monitor.snapshot().await;
    let seed = args.seed ^ step_index.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let outcome =
        match run_open_loop(config, pools.clone(), picker, rate, args.duration, seed).await {
            Ok(outcome) => outcome,
            // Keep the steps measured so far: the report is still written.
            Err(e) => {
                let reason = format!("run failed: {e:#}");
                eprintln!("skipping {target} @ {rate} rps: {reason}");
                return Ok(StepReport::skipped(target, class, rate, reason));
            }
        };
    let engine = Monitor::delta(&before, &monitor.snapshot().await);
    let step = step_report(
        target,
        class,
        rate,
        started_at_unix,
        Some(health),
        &pools,
        &outcome,
        engine,
    );
    eprintln!("{}", report::step_line(&step));
    Ok(step)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workload::{Request, Target};

    fn pool(name: &str, variants: &[&str]) -> Pool {
        let requests = variants
            .iter()
            .flat_map(|v| {
                (0..3)
                    .map(move |i| Request::new(v, json!({"id": 1, "method": name, "params": [i]})))
            })
            .collect();
        Pool::from_target(&Target {
            name: name.to_string(),
            class: Class::Medium,
            requests,
            rejected: 0,
        })
        .unwrap()
    }

    #[test]
    fn mix_picks_follow_the_weights() {
        let pools = vec![pool("eth_a", &["x", "y"]), pool("eth_b", &["default"])];
        let mix = MixWeights {
            slots: vec![(0, 0, 0.1), (0, 1, 0.2), (1, 0, 0.7)],
        };
        let picker = Picker::mix(&mix);
        let mut rng = Prng::new(5);
        let mut counts = [0u32; 3];
        let n = 100_000;
        for _ in 0..n {
            let (pool_index, entry) = picker.pick(&pools, &mut rng).unwrap();
            let variant = pools[pool_index].entries[entry].variant;
            counts[if pool_index == 1 { 2 } else { variant }] += 1;
        }
        for (count, expected) in counts.iter().zip([0.1, 0.2, 0.7]) {
            let share = f64::from(*count) / f64::from(n);
            assert!(
                (share - expected).abs() < 0.01,
                "share {share} vs {expected}"
            );
        }
    }

    #[test]
    fn a_sequence_sends_each_entry_once_in_order() {
        let pools = vec![pool("eth_a", &["x", "y"])];
        let picker = Picker::Sequence { pool: 0, start: 4 };
        let mut rng = Prng::new(1);
        let picked: Vec<_> = (0..4)
            .map(|slot| picker.pick_slot(&pools, &mut rng, slot))
            .collect();
        assert_eq!(picked, vec![Some((0, 4)), Some((0, 5)), None, None]);
        assert_eq!(picker.pools(), vec![0]);
        // A sequence draws nothing from the generator.
        assert_eq!(rng.next_u64(), Prng::new(1).next_u64());
    }

    #[test]
    fn single_target_splits_variants_evenly_and_replays_by_seed() {
        let pools = vec![pool("eth_a", &["x", "y", "z"])];
        let picker = Picker::Single(0);
        let draw = |seed| {
            let mut rng = Prng::new(seed);
            (0..30_000)
                .map(|_| picker.pick(&pools, &mut rng).unwrap().1)
                .collect::<Vec<_>>()
        };
        let a = draw(1);
        assert_eq!(a, draw(1));
        assert_ne!(a, draw(2));
        for variant in 0..3 {
            let share = a
                .iter()
                .filter(|e| pools[0].entries[**e].variant == variant)
                .count() as f64
                / 30_000.0;
            assert!((share - 1.0 / 3.0).abs() < 0.02, "share {share}");
        }
    }
}
