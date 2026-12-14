use std::time::Duration;

use ethrex_common::serde_utils::parse_duration;

#[test]
fn parse_duration_simple_integers() {
    assert_eq!(
        parse_duration("24h".to_string()),
        Some(Duration::from_secs(60 * 60 * 24))
    );
    assert_eq!(
        parse_duration("20m".to_string()),
        Some(Duration::from_secs(60 * 20))
    );
    assert_eq!(
        parse_duration("13s".to_string()),
        Some(Duration::from_secs(13))
    );
    assert_eq!(
        parse_duration("500ms".to_string()),
        Some(Duration::from_millis(500))
    );
    assert_eq!(
        parse_duration("900µs".to_string()),
        Some(Duration::from_micros(900))
    );
    assert_eq!(
        parse_duration("900us".to_string()),
        Some(Duration::from_micros(900))
    );
    assert_eq!(
        parse_duration("40ns".to_string()),
        Some(Duration::from_nanos(40))
    );
}

#[test]
fn parse_duration_mixed_integers() {
    assert_eq!(
        parse_duration("24h30m".to_string()),
        Some(Duration::from_secs(60 * 60 * 24 + 30 * 60))
    );
    assert_eq!(
        parse_duration("20m15s".to_string()),
        Some(Duration::from_secs(60 * 20 + 15))
    );
    assert_eq!(
        parse_duration("13s4ms".to_string()),
        Some(Duration::from_secs(13) + Duration::from_millis(4))
    );
    assert_eq!(
        parse_duration("500ms60µs".to_string()),
        Some(Duration::from_millis(500) + Duration::from_micros(60))
    );
    assert_eq!(
        parse_duration("900us21ns".to_string()),
        Some(Duration::from_micros(900) + Duration::from_nanos(21))
    );
}

#[test]
fn parse_duration_simple_with_decimals() {
    assert_eq!(
        parse_duration("1.5h".to_string()),
        Some(Duration::from_secs(60 * 90))
    );
    assert_eq!(
        parse_duration("0.5m".to_string()),
        Some(Duration::from_secs(30))
    );
    assert_eq!(
        parse_duration("4.5s".to_string()),
        Some(Duration::from_secs_f32(4.5))
    );
    assert_eq!(
        parse_duration("0.8ms".to_string()),
        Some(Duration::from_micros(800))
    );
    assert_eq!(
        parse_duration("0.95us".to_string()),
        Some(Duration::from_nanos(950))
    );
    // Rounded Up
    assert_eq!(
        parse_duration("0.75ns".to_string()),
        Some(Duration::from_nanos(1))
    );
}

#[test]
fn parse_duration_mixed_decimals() {
    assert_eq!(
        parse_duration("1.5h0.5m10s".to_string()),
        Some(Duration::from_secs(60 * 90 + 30 + 10))
    );
    assert_eq!(
        parse_duration("0.5m15s".to_string()),
        Some(Duration::from_secs(30 + 15))
    );
}

/// A debug_trace* tracer config carries its `timeout` as one of these strings, so an RPC
/// client chooses it. A value too large for a `Duration`, or a sum of components that
/// overflows one, is rejected instead of panicking the request handler. Found by the
/// `rpc_request` fuzz target.
#[test]
fn parse_duration_rejects_durations_that_do_not_fit() {
    assert_eq!(parse_duration(format!("{}s", "5".repeat(100))), None);
    assert_eq!(parse_duration(format!("{}h", u64::MAX)), None);
    assert_eq!(parse_duration(format!("{}m", f64::MAX)), None);
    // Each component fits on its own; only their sum overflows.
    let near_max = format!("{}s", u64::MAX / 2 + 1);
    assert!(parse_duration(near_max.clone()).is_some());
    assert_eq!(parse_duration(format!("{near_max}{near_max}")), None);
    // The subsecond units count whole micro- or nanoseconds in a `u64`; a magnitude past
    // that is rejected, not saturated to a wrong finite duration.
    assert_eq!(parse_duration(format!("{}ms", "9".repeat(20))), None);
    assert_eq!(parse_duration(format!("{}us", "9".repeat(20))), None);
    assert_eq!(parse_duration(format!("{}µs", "9".repeat(20))), None);
    assert_eq!(parse_duration(format!("{}ns", "9".repeat(20))), None);
    // A whole count converts exactly: `u64::MAX` nanoseconds is the largest, and the
    // first count past it (2^64) is rejected rather than saturated.
    assert_eq!(
        parse_duration(format!("{}ns", u64::MAX)),
        Some(Duration::from_nanos(u64::MAX))
    );
    assert_eq!(parse_duration("18446744073709551616ns".to_string()), None);
    assert_eq!(
        parse_duration(format!("{}us", u64::MAX / 1000)),
        Some(Duration::from_nanos(u64::MAX / 1000 * 1000))
    );
    assert_eq!(parse_duration(format!("{}us", u64::MAX / 1000 + 1)), None);
    assert_eq!(
        parse_duration(format!("{}ms", u64::MAX / 1000)),
        Some(Duration::from_micros(u64::MAX / 1000 * 1000))
    );
    assert_eq!(parse_duration(format!("{}ms", u64::MAX / 1000 + 1)), None);
    // A count with decimals converts exactly too, at the same boundary.
    assert_eq!(
        parse_duration(format!("{}.0ns", u64::MAX)),
        Some(Duration::from_nanos(u64::MAX))
    );
    assert_eq!(
        parse_duration("18446744073709551.615us".to_string()),
        Some(Duration::from_nanos(u64::MAX))
    );
    assert_eq!(parse_duration("18446744073709551.616us".to_string()), None);
    assert_eq!(parse_duration("0.0004ms".to_string()), Some(Duration::ZERO));
    assert_eq!(
        parse_duration("0.0005ms".to_string()),
        Some(Duration::from_micros(1))
    );
    assert_eq!(
        parse_duration(".5ns".to_string()),
        Some(Duration::from_nanos(1))
    );
    assert_eq!(
        parse_duration("1.5ms".to_string()),
        Some(Duration::from_micros(1500))
    );
    assert_eq!(
        parse_duration("2us".to_string()),
        Some(Duration::from_nanos(2000))
    );
    assert_eq!(
        parse_duration("7ns".to_string()),
        Some(Duration::from_nanos(7))
    );
}
