//! Open-loop arrival schedules: when each request is *meant* to be sent.
//!
//! The intended send time of every request is fixed before the run, independent of how
//! fast the server answers. Latency measured from the intended time is free of
//! coordinated omission: a server stall delays every request scheduled during it, and
//! the histogram shows that delay instead of hiding it behind a paused client.

use std::time::Duration;

use crate::prng::Prng;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Arrival {
    /// Evenly spaced requests: `1 / rate` apart.
    Constant,
    /// Poisson process: exponential gaps with mean `1 / rate`.
    Poisson,
}

/// Offsets from the start of a run, in increasing order, until `duration`.
#[derive(Debug, Clone)]
pub struct Schedule {
    rate: f64,
    duration: f64,
    arrival: Arrival,
    rng: Prng,
    issued: u64,
    next: f64,
}

impl Schedule {
    pub fn new(rate: f64, duration: Duration, arrival: Arrival, seed: u64) -> Self {
        let mut schedule = Self {
            rate,
            duration: duration.as_secs_f64(),
            arrival,
            rng: Prng::derive(seed, "arrivals"),
            issued: 0,
            next: 0.0,
        };
        if arrival == Arrival::Poisson {
            schedule.next = schedule.gap();
        }
        schedule
    }

    /// The number of requests a constant schedule issues; the expected number for a
    /// Poisson one.
    pub fn expected_len(&self) -> u64 {
        (self.rate * self.duration).ceil().max(0.0) as u64
    }

    fn gap(&mut self) -> f64 {
        // 1 - U is in (0, 1], so the logarithm is finite.
        -(1.0 - self.rng.next_f64()).ln() / self.rate
    }
}

impl Iterator for Schedule {
    type Item = Duration;

    fn next(&mut self) -> Option<Duration> {
        if !(self.rate.is_finite() && self.rate > 0.0) {
            return None;
        }
        let offset = match self.arrival {
            Arrival::Constant => self.issued as f64 / self.rate,
            Arrival::Poisson => self.next,
        };
        if offset >= self.duration {
            return None;
        }
        self.issued += 1;
        if self.arrival == Arrival::Poisson {
            self.next += self.gap();
        }
        Some(Duration::from_secs_f64(offset))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_rate_is_evenly_spaced() {
        let offsets: Vec<Duration> =
            Schedule::new(100.0, Duration::from_secs(2), Arrival::Constant, 1).collect();
        assert_eq!(offsets.len(), 200);
        assert_eq!(offsets[0], Duration::ZERO);
        for pair in offsets.windows(2) {
            let gap = (pair[1] - pair[0]).as_secs_f64();
            assert!((gap - 0.01).abs() < 1e-9, "gap {gap}");
        }
        assert!(offsets.last().unwrap().as_secs_f64() < 2.0);
    }

    #[test]
    fn poisson_matches_the_rate_on_average_and_replays_by_seed() {
        let a: Vec<Duration> =
            Schedule::new(1000.0, Duration::from_secs(20), Arrival::Poisson, 9).collect();
        let b: Vec<Duration> =
            Schedule::new(1000.0, Duration::from_secs(20), Arrival::Poisson, 9).collect();
        assert_eq!(a, b);
        let count = a.len() as f64;
        // 20000 expected; a Poisson count has standard deviation ~141.
        assert!((count - 20_000.0).abs() < 1_000.0, "count {count}");
        assert!(a.windows(2).all(|pair| pair[1] >= pair[0]));
        let mean_gap = a.last().unwrap().as_secs_f64() / count;
        assert!((mean_gap - 0.001).abs() < 0.0001, "mean gap {mean_gap}");
        let other: Vec<Duration> =
            Schedule::new(1000.0, Duration::from_secs(20), Arrival::Poisson, 10).collect();
        assert_ne!(a, other);
    }

    #[test]
    fn zero_or_invalid_rate_issues_nothing() {
        assert_eq!(
            Schedule::new(0.0, Duration::from_secs(5), Arrival::Constant, 1).count(),
            0
        );
        assert_eq!(
            Schedule::new(f64::NAN, Duration::from_secs(5), Arrival::Poisson, 1).count(),
            0
        );
    }
}
