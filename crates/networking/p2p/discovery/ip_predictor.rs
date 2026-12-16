//! External address prediction from correlated PONG observations.
//!
//! Every accepted PONG (discv4 or discv5) reports the address the responder saw our
//! PING come from. The predictor turns those observations into an external address
//! only when they are numerous, independent and consistent:
//!
//! - an observation counts only if its UDP source, the reported address and our own
//!   advertised address share one canonical family, and source and reported address
//!   are both public;
//! - each source network ([`NetworkPrefix`]: IPv4 `/24`, IPv6 `/48`) holds at most
//!   one observation, across both protocols and all candidate addresses, so many
//!   identities or many protocols on one network still weigh as one;
//! - a candidate wins only with at least [`IP_VOTE_THRESHOLD`] agreeing prefixes and
//!   a strict majority of all observations in the round.
//!
//! Private observations never produce a winner. A node on a flat private network
//! keeps the address it detected locally at startup; private observations could only
//! ever confirm it, never authorize a different private address.

use rustc_hash::FxHashMap;
use std::{
    net::IpAddr,
    time::{Duration, Instant},
};

use super::address::{NetworkPrefix, is_public_ip, same_family};

/// Time window for collecting IP votes from PONG observations.
pub const IP_VOTE_WINDOW: Duration = Duration::from_secs(300);
/// Minimum number of agreeing source prefixes required to change the external IP.
pub const IP_VOTE_THRESHOLD: usize = 10;
/// Most source prefixes tracked in one round; further prefixes wait for the next.
pub const MAX_IP_VOTERS: usize = 1024;

/// Tracks PONG-observed external IPs and returns a winning IP once a quorum of
/// independent source networks agrees, shared across discv4 and discv5.
#[derive(Debug, Default)]
pub struct IpPredictor {
    /// The candidate each source prefix currently observes.
    votes: FxHashMap<NetworkPrefix, IpAddr>,
    /// Number of prefixes observing each candidate, kept in step with `votes`.
    counts: FxHashMap<IpAddr, usize>,
    /// When the current round started; `None` before its first observation.
    period_start: Option<Instant>,
    /// Whether the first round, which may finish as soon as a quorum forms, is over.
    initial_round_completed: bool,
}

impl IpPredictor {
    /// Records an observation, timestamped now. See [`Self::record_at`].
    pub fn record(&mut self, source: IpAddr, reported: IpAddr, local: IpAddr) -> Option<IpAddr> {
        self.record_at(source, reported, local, Instant::now())
    }

    /// Records that a correlated PONG from `source` reported our address as
    /// `reported`, while we advertise `local`, at `now`.
    ///
    /// An expired round is finalized before the observation is added. Returns
    /// `Some(ip)` when a round ends with a winner to apply.
    pub fn record_at(
        &mut self,
        source: IpAddr,
        reported: IpAddr,
        local: IpAddr,
        now: Instant,
    ) -> Option<IpAddr> {
        let source = source.to_canonical();
        let reported = reported.to_canonical();
        if !same_family(source, reported)
            || !same_family(reported, local)
            || !is_public_ip(source)
            || !is_public_ip(reported)
        {
            return None;
        }
        let prefix = NetworkPrefix::of(source);

        let expired_winner = self.check_timeout_at(now);
        if self.period_start.is_none() {
            self.period_start = Some(now);
        }
        self.contribute(prefix, reported);

        if expired_winner.is_some() {
            return expired_winner;
        }
        if !self.initial_round_completed && self.winner().is_some() {
            return self.finalize(now);
        }
        None
    }

    /// Finalizes the current round, timestamped now. See [`Self::check_timeout_at`].
    pub fn check_timeout(&mut self) -> Option<IpAddr> {
        self.check_timeout_at(Instant::now())
    }

    /// Finalizes the current round if it is at least [`IP_VOTE_WINDOW`] old at `now`.
    /// Returns `Some(ip)` if the round ended with a winner to apply.
    pub fn check_timeout_at(&mut self, now: Instant) -> Option<IpAddr> {
        match self.period_start {
            Some(start) if now.saturating_duration_since(start) >= IP_VOTE_WINDOW => {
                self.finalize(now)
            }
            _ => None,
        }
    }

    /// Number of source prefixes with an observation in the current round.
    pub fn voter_count(&self) -> usize {
        self.votes.len()
    }

    /// Number of source prefixes currently observing `ip`.
    pub fn votes_for(&self, ip: IpAddr) -> usize {
        self.counts.get(&ip.to_canonical()).copied().unwrap_or(0)
    }

    /// Whether the first round is over.
    pub fn initial_round_completed(&self) -> bool {
        self.initial_round_completed
    }

    /// When the current round started.
    pub fn period_start(&self) -> Option<Instant> {
        self.period_start
    }

    /// Sets `prefix`'s observation to `reported`, replacing its previous one.
    fn contribute(&mut self, prefix: NetworkPrefix, reported: IpAddr) {
        if let Some(previous) = self.votes.get(&prefix).copied() {
            if previous == reported {
                return;
            }
            if let Some(count) = self.counts.get_mut(&previous) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.counts.remove(&previous);
                }
            }
        } else if self.votes.len() >= MAX_IP_VOTERS {
            return;
        }
        self.votes.insert(prefix, reported);
        let count = self.counts.entry(reported).or_insert(0);
        *count = count.saturating_add(1);
    }

    /// The candidate holding at least [`IP_VOTE_THRESHOLD`] prefixes and more than
    /// half of all observations, if any. Ties never win.
    fn winner(&self) -> Option<IpAddr> {
        let total = self.votes.len();
        self.counts.iter().find_map(|(ip, count)| {
            (*count >= IP_VOTE_THRESHOLD && count.saturating_mul(2) > total).then_some(*ip)
        })
    }

    /// Ends the current round: returns its winner, clears both indexes and starts the
    /// next round at `now`.
    fn finalize(&mut self, now: Instant) -> Option<IpAddr> {
        let result = self.winner();
        self.votes.clear();
        self.counts.clear();
        self.period_start = Some(now);
        self.initial_round_completed = true;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));

    fn public(a: u8, b: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(1, a, b, 7))
    }

    /// A source in a distinct /24 per `i`.
    fn source(i: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(8, 8, i, 1))
    }

    #[test]
    fn three_votes_cannot_finalize() {
        let mut predictor = IpPredictor::default();
        let now = Instant::now();
        let candidate = public(1, 1);
        for i in 0..3u8 {
            assert_eq!(
                predictor.record_at(source(i), candidate, LOCAL, now),
                None,
                "IP_VOTE_QUORUM: three agreeing prefixes must not finalize"
            );
        }
        for i in 3..9u8 {
            assert_eq!(
                predictor.record_at(source(i), candidate, LOCAL, now),
                None,
                "IP_VOTE_QUORUM: nine agreeing prefixes must not finalize"
            );
        }
        assert_eq!(
            predictor.record_at(source(9), candidate, LOCAL, now),
            Some(candidate),
            "IP_VOTE_QUORUM: the tenth agreeing prefix must finalize the initial round"
        );
    }

    #[test]
    fn ipv4_prefix_votes_once() {
        let mut predictor = IpPredictor::default();
        let now = Instant::now();
        let candidate = public(1, 1);
        // Ten identities on one /24 are one observation.
        for host in 1..=10u8 {
            let same_network = IpAddr::V4(Ipv4Addr::new(8, 8, 8, host));
            assert_eq!(
                predictor.record_at(same_network, candidate, LOCAL, now),
                None,
                "IP_VOTE_V4_PREFIX: hosts of one /24 must not reach quorum"
            );
        }
        assert_eq!(
            predictor.votes_for(candidate),
            1,
            "IP_VOTE_V4_PREFIX: one /24 must count once"
        );
        // A mapped address is the same network.
        let mapped: IpAddr = "::ffff:8.8.8.77".parse().unwrap();
        assert_eq!(predictor.record_at(mapped, candidate, LOCAL, now), None);
        assert_eq!(
            predictor.votes_for(candidate),
            1,
            "IP_VOTE_V4_PREFIX: a mapped address must count with its /24"
        );
    }

    #[test]
    fn ipv6_prefix_votes_once() {
        let mut predictor = IpPredictor::default();
        let now = Instant::now();
        let local: IpAddr = "fd00::2".parse().unwrap();
        let candidate: IpAddr = "2a01:4f8:aaaa::7".parse().unwrap();
        for host in 1..=10u16 {
            let same_network: IpAddr = format!("2a02:1234:5678:{host:x}::1").parse().unwrap();
            assert_eq!(
                predictor.record_at(same_network, candidate, local, now),
                None,
                "IP_VOTE_V6_PREFIX: hosts of one /48 must not reach quorum"
            );
        }
        assert_eq!(
            predictor.votes_for(candidate),
            1,
            "IP_VOTE_V6_PREFIX: one /48 must count once"
        );
    }

    #[test]
    fn a_tie_or_a_minority_never_wins() {
        let now = Instant::now();
        let a = public(1, 1);
        let b = public(2, 2);

        // 10 against 10.
        let mut predictor = IpPredictor {
            initial_round_completed: true,
            period_start: Some(now),
            ..Default::default()
        };
        for i in 0..10u8 {
            predictor.record_at(source(i), a, LOCAL, now);
            predictor.record_at(source(100 + i), b, LOCAL, now);
        }
        assert_eq!(predictor.check_timeout_at(now + IP_VOTE_WINDOW), None);

        // 10 against 11: the ten are a minority and cannot win; the eleven hold a
        // strict majority of the 21 observations.
        let mut predictor = IpPredictor {
            initial_round_completed: true,
            period_start: Some(now),
            ..Default::default()
        };
        for i in 0..10u8 {
            predictor.record_at(source(i), a, LOCAL, now);
        }
        for i in 0..11u8 {
            predictor.record_at(source(100 + i), b, LOCAL, now);
        }
        assert_eq!(predictor.check_timeout_at(now + IP_VOTE_WINDOW), Some(b));
    }

    #[test]
    fn contradictory_observations_from_one_prefix_count_once() {
        let mut predictor = IpPredictor::default();
        let now = Instant::now();
        let a = public(1, 1);
        let b = public(2, 2);
        predictor.record_at(source(1), a, LOCAL, now);
        predictor.record_at(source(1), b, LOCAL, now);
        assert_eq!(
            predictor.votes_for(a),
            0,
            "the replaced observation is withdrawn"
        );
        assert_eq!(predictor.votes_for(b), 1);
        assert_eq!(predictor.voter_count(), 1);
        predictor.record_at(source(1), b, LOCAL, now);
        assert_eq!(predictor.voter_count(), 1, "repeating is idempotent");
    }

    #[test]
    fn non_public_sources_candidates_and_family_mismatches_are_ignored() {
        let mut predictor = IpPredictor::default();
        let now = Instant::now();
        let candidate = public(1, 1);
        for private_source in ["10.0.0.1", "127.0.0.1", "192.168.0.1", "203.0.113.5"] {
            predictor.record_at(private_source.parse().unwrap(), candidate, LOCAL, now);
        }
        for private_candidate in ["10.0.0.9", "169.254.0.1", "0.0.0.0", "198.51.100.1"] {
            predictor.record_at(source(1), private_candidate.parse().unwrap(), LOCAL, now);
        }
        let v6_source: IpAddr = "2a02:1234::1".parse().unwrap();
        predictor.record_at(v6_source, candidate, LOCAL, now);
        let v6_local: IpAddr = "fd00::1".parse().unwrap();
        predictor.record_at(source(2), candidate, v6_local, now);
        assert_eq!(predictor.voter_count(), 0);
        assert_eq!(predictor.period_start(), None);
    }

    #[test]
    fn an_expired_round_is_finalized_before_a_new_observation() {
        let mut predictor = IpPredictor::default();
        let start = Instant::now();
        predictor.initial_round_completed = true;
        let candidate = public(1, 1);
        for i in 0..10u8 {
            assert_eq!(
                predictor.record_at(source(i), candidate, LOCAL, start),
                None
            );
        }
        // The late observation must not join the expired round.
        let late = start + IP_VOTE_WINDOW;
        let other = public(3, 3);
        assert_eq!(
            predictor.record_at(source(50), other, LOCAL, late),
            Some(candidate)
        );
        assert_eq!(predictor.voter_count(), 1);
        assert_eq!(predictor.votes_for(other), 1);
        assert_eq!(predictor.period_start(), Some(late));
    }

    #[test]
    fn the_voter_map_is_bounded() {
        let mut predictor = IpPredictor::default();
        let now = Instant::now();
        let candidate = public(1, 1);
        predictor.initial_round_completed = true;
        let attempts = u32::try_from(MAX_IP_VOTERS).unwrap().saturating_add(100);
        for i in 0..attempts {
            let [_, _, b, c] = i.to_be_bytes();
            let src = IpAddr::V4(Ipv4Addr::new(9, b, c, 1));
            predictor.record_at(src, candidate, LOCAL, now);
        }
        assert_eq!(predictor.voter_count(), MAX_IP_VOTERS);
    }

    #[test]
    fn timeout_cleanup_clears_the_round() {
        let mut predictor = IpPredictor::default();
        let now = Instant::now();
        predictor.record_at(source(1), public(1, 1), LOCAL, now);
        assert_eq!(predictor.check_timeout_at(now), None);
        assert_eq!(predictor.voter_count(), 1);
        assert_eq!(predictor.check_timeout_at(now + IP_VOTE_WINDOW), None);
        assert_eq!(predictor.voter_count(), 0);
        assert!(predictor.initial_round_completed());
    }
}
