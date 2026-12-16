use ethrex_p2p::discovery::IpPredictor;
use ethrex_p2p::discovery::ip_predictor::{IP_VOTE_THRESHOLD, IP_VOTE_WINDOW};
use std::{
    net::{IpAddr, Ipv4Addr},
    time::Instant,
};

/// The address the node advertises in these tests: a locally detected private one.
const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
/// A public address peers report for the node.
const PUBLIC: IpAddr = IpAddr::V4(Ipv4Addr::new(81, 2, 69, 160));

/// A public PONG source in its own /24 for every `i`.
fn source(i: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(8, 8, i, 1))
}

#[tokio::test]
async fn test_ip_voting_returns_winning_ip_after_ten_prefixes() {
    let mut predictor = IpPredictor::default();
    let now = Instant::now();
    let threshold = u8::try_from(IP_VOTE_THRESHOLD).unwrap();

    for i in 0..threshold - 1 {
        assert_eq!(predictor.record_at(source(i), PUBLIC, LOCAL, now), None);
    }
    // The tenth agreeing prefix completes the initial round.
    assert_eq!(
        predictor.record_at(source(threshold - 1), PUBLIC, LOCAL, now),
        Some(PUBLIC)
    );
    assert_eq!(predictor.voter_count(), 0, "a finished round is cleared");
}

#[tokio::test]
async fn test_ip_voting_same_prefix_votes_once() {
    let mut predictor = IpPredictor::default();
    let now = Instant::now();

    // Many identities behind one /24, over both protocols, are one observation.
    for host in 1..=20u8 {
        let same_network = IpAddr::V4(Ipv4Addr::new(8, 8, 8, host));
        predictor.record_at(same_network, PUBLIC, LOCAL, now);
    }

    assert_eq!(predictor.votes_for(PUBLIC), 1);
    assert_eq!(predictor.voter_count(), 1);
}

#[tokio::test]
async fn test_ip_voting_ignores_non_public_observations() {
    let mut predictor = IpPredictor::default();
    let now = Instant::now();

    // Never a public address: loopback, link-local, unspecified, private,
    // documentation.
    for candidate in [
        "127.0.0.1",
        "169.254.1.1",
        "0.0.0.0",
        "192.168.1.100",
        "203.0.113.50",
    ] {
        let ip: IpAddr = candidate.parse().unwrap();
        predictor.record_at(source(1), ip, LOCAL, now);
        assert_eq!(
            predictor.voter_count(),
            0,
            "{candidate} must not be recorded"
        );
    }

    // Nor can a private source vote for a public candidate.
    let private_source: IpAddr = "192.168.1.7".parse().unwrap();
    predictor.record_at(private_source, PUBLIC, LOCAL, now);
    assert_eq!(predictor.voter_count(), 0);

    predictor.record_at(source(1), PUBLIC, LOCAL, now);
    assert_eq!(predictor.votes_for(PUBLIC), 1);
}

#[tokio::test]
async fn test_ip_voting_private_observations_never_change_the_address() {
    // Flat private network (e.g. a three-node kurtosis enclave on one /24): peers
    // only ever observe our private IP. No round may produce a winner, so the
    // locally detected address stays in place.
    let mut predictor = IpPredictor::default();
    let now = Instant::now();
    let private_ip: IpAddr = "172.16.0.5".parse().unwrap();

    for host in 1..=3u8 {
        let peer = IpAddr::V4(Ipv4Addr::new(172, 16, 0, host));
        assert_eq!(predictor.record_at(peer, private_ip, LOCAL, now), None);
    }
    assert_eq!(predictor.check_timeout_at(now + IP_VOTE_WINDOW), None);
}

#[tokio::test]
async fn test_ip_voting_public_quorum_upgrades_a_private_start() {
    // A NAT'd node starts with its private address; once ten independent public
    // networks agree on its public address, that address wins.
    let mut predictor = IpPredictor::default();
    let now = Instant::now();
    let threshold = u8::try_from(IP_VOTE_THRESHOLD).unwrap();
    let mut winner = None;
    for i in 0..threshold {
        winner = winner.or(predictor.record_at(source(i), PUBLIC, LOCAL, now));
    }
    assert_eq!(winner, Some(PUBLIC));
}

#[tokio::test]
async fn test_ip_voting_split_votes_no_winner() {
    let mut predictor = IpPredictor::default();
    let start = Instant::now();
    let other: IpAddr = "81.2.69.161".parse().unwrap();

    // Close the initial round, which may otherwise end the moment one side leads.
    predictor.record_at(source(200), PUBLIC, LOCAL, start);
    assert_eq!(predictor.check_timeout_at(start + IP_VOTE_WINDOW), None);
    assert!(predictor.initial_round_completed());

    let round = start + IP_VOTE_WINDOW;
    for i in 0..10u8 {
        assert_eq!(predictor.record_at(source(i), PUBLIC, LOCAL, round), None);
        assert_eq!(
            predictor.record_at(source(100 + i), other, LOCAL, round),
            None
        );
    }
    // Ten against ten: a tie never wins, and the round is cleared.
    assert_eq!(predictor.check_timeout_at(round + IP_VOTE_WINDOW), None);
    assert_eq!(predictor.voter_count(), 0);
}

#[tokio::test]
async fn test_ip_vote_cleanup() {
    let mut predictor = IpPredictor::default();
    let now = Instant::now();

    predictor.record_at(source(1), PUBLIC, LOCAL, now);
    assert_eq!(predictor.voter_count(), 1);

    // The round has not timed out yet, so its observations are retained.
    assert_eq!(predictor.check_timeout_at(now), None);
    assert_eq!(predictor.voter_count(), 1);
    assert!(!predictor.initial_round_completed());
}

#[tokio::test]
async fn test_discv4_pong_observation_feeds_predictor() {
    // The same predictor serves both protocols: observations from discv4 and discv5
    // PONGs share the per-prefix accounting.
    let mut predictor = IpPredictor::default();
    let now = Instant::now();
    let threshold = u8::try_from(IP_VOTE_THRESHOLD).unwrap();

    for i in 0..threshold - 1 {
        predictor.record_at(source(i), PUBLIC, LOCAL, now);
        // A second protocol from the same network repeats the observation.
        predictor.record_at(source(i), PUBLIC, LOCAL, now);
    }
    assert_eq!(predictor.votes_for(PUBLIC), usize::from(threshold - 1));
    assert_eq!(
        predictor.record_at(source(threshold - 1), PUBLIC, LOCAL, now),
        Some(PUBLIC)
    );
}
