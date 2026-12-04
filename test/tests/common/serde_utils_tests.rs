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
    // Seconds convert exactly too: the largest count fits, and a sum one past it does not
    // (with a component that is not exactly representable as an `f64`).
    assert_eq!(
        parse_duration(format!("{}s", u64::MAX)),
        Some(Duration::from_secs(u64::MAX))
    );
    assert_eq!(
        parse_duration("18446744073709549569s2047s".to_string()),
        None
    );
    assert_eq!(
        parse_duration("18446744073709549569s2046s".to_string()),
        Some(Duration::from_secs(u64::MAX))
    );
    assert_eq!(
        parse_duration(format!("{}.999999999s", u64::MAX)),
        Some(Duration::MAX)
    );
    // Sub-second units are limited by `Duration` alone, and convert exactly at the limit.
    let max_nanos = u128::from(u64::MAX) * 1_000_000_000 + 999_999_999;
    assert_eq!(
        parse_duration(format!("{max_nanos}ns")),
        Some(Duration::MAX)
    );
    assert_eq!(parse_duration(format!("{}ns", max_nanos + 1)), None);
    assert_eq!(
        parse_duration(format!("{}.999us", max_nanos / 1000)),
        Some(Duration::MAX)
    );
    assert_eq!(parse_duration(format!("{}us", max_nanos / 1000 + 1)), None);
    assert_eq!(parse_duration(format!("{}µs", max_nanos / 1000 + 1)), None);
    assert_eq!(
        parse_duration(format!("{}ms", max_nanos / 1_000_000 + 1)),
        None
    );
    assert_eq!(
        parse_duration(format!("{}ns", u64::MAX)),
        Some(Duration::from_nanos(u64::MAX))
    );
    assert_eq!(
        parse_duration("18446744073709551.615us".to_string()),
        Some(Duration::from_nanos(u64::MAX))
    );
    // A long fraction of a large unit still rounds exactly: just over half a nanosecond
    // rounds up, so added to the largest duration it overflows.
    assert_eq!(
        parse_duration("0.0000000000083333333333334m".to_string()),
        Some(Duration::from_nanos(1))
    );
    assert_eq!(
        parse_duration("0.0000000000083333333333333m".to_string()),
        Some(Duration::ZERO)
    );
    assert_eq!(
        parse_duration(format!(
            "{}.999999999s0.0000000000083333333333334m",
            u64::MAX
        )),
        None
    );
    // Rounded half up to whole nanoseconds.
    assert_eq!(parse_duration("0.0004us".to_string()), Some(Duration::ZERO));
    assert_eq!(
        parse_duration("0.0005us".to_string()),
        Some(Duration::from_nanos(1))
    );
    assert_eq!(
        parse_duration(".5ns".to_string()),
        Some(Duration::from_nanos(1))
    );
    assert_eq!(
        parse_duration("1.0000000005s".to_string()),
        Some(Duration::new(1, 1))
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

/// A number without a unit, or an empty string, used to parse as a zero duration, so a trace
/// with such a `timeout` stopped at once. Go's `time.ParseDuration` rejects both: an unsigned
/// number without a unit is accepted only if it is `0`.
#[test]
fn parse_duration_rejects_missing_unit_and_empty_input() {
    for input in ["", "5", "1.5", "1s5", "00", "s"] {
        assert_eq!(parse_duration(input.to_string()), None, "{input:?}");
    }
    assert_eq!(parse_duration("0".to_string()), Some(Duration::ZERO));
    assert_eq!(parse_duration("0s".to_string()), Some(Duration::ZERO));
}
