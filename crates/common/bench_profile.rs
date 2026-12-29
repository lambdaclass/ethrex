//! Process-wide diagnostic counters for one isolated, serial stream of imports.
//! Worker durations overlap. Never used for scheduling or validation.
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Timer(AtomicU64);

impl Timer {
    pub const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    #[must_use]
    pub fn start(&self) -> Guard<'_> {
        Guard(self, Instant::now())
    }

    pub fn add(&self, elapsed: Duration) {
        self.0.fetch_add(elapsed.as_nanos() as u64, Relaxed);
    }

    pub fn take_ms(&self) -> f64 {
        self.0.swap(0, Relaxed) as f64 / 1e6
    }
}

pub struct Guard<'a>(&'a Timer, Instant);

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        self.0.add(self.1.elapsed());
    }
}

pub static READ: Timer = Timer::new();
pub static PRECOMPILE: Timer = Timer::new();
pub static VM: Timer = Timer::new();
pub static TRIE: Timer = Timer::new();
pub static DRAIN: Timer = Timer::new();
pub static STORE: Timer = Timer::new();
