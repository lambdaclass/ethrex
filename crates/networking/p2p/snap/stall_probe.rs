//! Tells what bulk storage waits for when it stops making progress.
//!
//! A stall shows up as every rate dropping to zero, whether peers, the disk, a lock or a blocked
//! async worker thread is behind it. Each [`Wait`] that could be is timed here, and a thread of its
//! own, which none of them can hold up, logs them once there was no progress for
//! [`STALL_AFTER`], and again when the stall is over.

use super::telemetry::SNAP_TELEMETRY;
use std::fmt::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tracing::info;

const STALL_AFTER: Duration = Duration::from_secs(5);

/// Something bulk storage can wait for.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Wait {
    /// Writing block headers to the database.
    HeaderCommit,
    /// Writing bytecodes to the database.
    CodeCommit,
    /// The lock that orders the writes to one storage shard of the staging area.
    ShardLock,
    /// Writing one sorted run to a storage shard.
    ShardWrite,
    /// Merging sorted runs of a storage shard.
    ShardCompaction,
    /// A full queue in front of a shard writer.
    WriterQueue,
    /// Reading the next contracts to download from the staging area.
    CursorRefill,
    /// The answer of the peer table to a request for a peer.
    PeerSelection,
    /// A timer on the async runtime, late if its worker threads are blocked.
    AsyncRuntime,
}

const NAMES: [&str; 9] = [
    "header_commit",
    "code_commit",
    "shard_lock",
    "shard_write",
    "shard_compaction",
    "writer_queue",
    "cursor_refill",
    "peer_selection",
    "async_runtime",
];

struct Timer {
    running: AtomicU64,
    /// When `running` last rose from zero, in milliseconds since [`epoch`].
    running_since: AtomicU64,
    /// Longest finished wait since the last report.
    longest: AtomicU64,
}

static TIMERS: [Timer; NAMES.len()] = [const {
    Timer {
        running: AtomicU64::new(0),
        running_since: AtomicU64::new(0),
        longest: AtomicU64::new(0),
    }
}; NAMES.len()];

fn now_ms() -> u64 {
    static EPOCH: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
    u64::try_from(EPOCH.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Times a wait until dropped.
pub(crate) struct WaitGuard {
    timer: Option<&'static Timer>,
    started: u64,
}

impl Wait {
    /// Position in [`NAMES`] and [`TIMERS`].
    #[allow(clippy::as_conversions)] // Discriminant of a field-less enum.
    const fn index(self) -> usize {
        self as usize
    }

    pub(crate) fn start(self) -> WaitGuard {
        let started = now_ms();
        let timer = TIMERS.get(self.index());
        if let Some(timer) = timer
            && timer.running.fetch_add(1, Ordering::Relaxed) == 0
        {
            timer.running_since.store(started, Ordering::Relaxed);
        }
        WaitGuard { timer, started }
    }
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        if let Some(timer) = self.timer {
            timer.running.fetch_sub(1, Ordering::Relaxed);
            timer
                .longest
                .fetch_max(now_ms().saturating_sub(self.started), Ordering::Relaxed);
        }
    }
}

/// `name=longest` in milliseconds for every wait since the last report, and `+n/age` for `n` that
/// are still running, without a break for `age` milliseconds.
fn report() -> String {
    let mut out = String::new();
    for (name, timer) in NAMES.iter().zip(&TIMERS) {
        let longest = timer.longest.swap(0, Ordering::Relaxed);
        let _ = write!(out, "{name}={longest}");
        let running = timer.running.load(Ordering::Relaxed);
        if running > 0 {
            let age = now_ms().saturating_sub(timer.running_since.load(Ordering::Relaxed));
            let _ = write!(out, "+{running}/{age}");
        }
        out.push(' ');
    }
    out.pop();
    out
}

/// Watches the progress of one bulk storage round until dropped.
pub(crate) struct StallProbe {
    stop: Arc<AtomicBool>,
    ticker: tokio::task::JoinHandle<()>,
}

impl StallProbe {
    pub(crate) fn start() -> Self {
        let ticker = tokio::spawn(async {
            const TICK: Duration = Duration::from_millis(200);
            loop {
                let wait = Wait::AsyncRuntime.start();
                tokio::time::sleep(TICK).await;
                drop(wait);
            }
        });
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        // Without the thread there are no reports, which is all it is for.
        let _ = std::thread::Builder::new()
            .name("snap-stall-probe".into())
            .spawn(move || watch(&stopped));
        Self { stop, ticker }
    }
}

impl Drop for StallProbe {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.ticker.abort();
    }
}

fn watch(stopped: &AtomicBool) {
    let progress = || SNAP_TELEMETRY.unique_verified_slots.load(Ordering::Relaxed);
    let mut last = progress();
    let mut since = Instant::now();
    let mut reported_window = Instant::now();
    let mut stalled = false;
    while !stopped.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(500));
        let current = progress();
        if current != last {
            if stalled {
                info!(
                    stall_ms = since.elapsed().as_millis(),
                    waits_ms = report(),
                    "Bulk storage makes progress again"
                );
                stalled = false;
                reported_window = Instant::now();
            } else if reported_window.elapsed() >= Duration::from_secs(30) {
                // Keep the longest waits of a stall apart from earlier ones.
                let _ = report();
                reported_window = Instant::now();
            }
            last = current;
            since = Instant::now();
        } else if !stalled && since.elapsed() >= STALL_AFTER {
            stalled = true;
            info!(
                waits_ms = report(),
                "Bulk storage has made no progress for 5 seconds"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_shows_running_and_finished_waits_once() {
        // No other test uses this wait on purpose, but some do in passing.
        let value = |report: &str| {
            report
                .split(' ')
                .find_map(|wait| wait.strip_prefix("shard_compaction="))
                .unwrap()
                .to_owned()
        };
        let wait = Wait::ShardCompaction.start();
        std::thread::sleep(Duration::from_millis(20));
        assert!(value(&report()).contains('+'), "still running");
        drop(wait);
        let finished: u64 = value(&report()).split('+').next().unwrap().parse().unwrap();
        assert!(finished >= 20);
    }
}
