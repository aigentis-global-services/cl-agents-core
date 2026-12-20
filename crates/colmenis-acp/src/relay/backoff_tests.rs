//! Reconnect backoff policy: pure decisions, no sockets and no sleeping.
use super::backoff::*;
use std::time::Duration;

fn policy(max_secs: u64) -> ReconnectPolicy {
    ReconnectPolicy {
        base: Duration::from_secs(1),
        max_delay: Duration::from_secs(max_secs),
    }
}

#[test]
fn ceiling_doubles_from_the_base_and_stops_at_the_cap() {
    let p = policy(60);
    let ceilings: Vec<u64> = (1..=10).map(|n| p.ceiling(n).as_secs()).collect();
    assert_eq!(ceilings, [1, 2, 4, 8, 16, 32, 60, 60, 60, 60]);
    // Zero failures behaves like the first failure; huge counts never overflow.
    assert_eq!(p.ceiling(0), Duration::from_secs(1));
    assert_eq!(p.ceiling(u32::MAX), Duration::from_secs(60));
}

#[test]
fn full_jitter_spreads_the_delay_over_the_whole_ceiling() {
    let p = policy(60);
    // Ceiling for the 7th failure is the 60 s cap.
    assert_eq!(p.delay(7, 1.0), Duration::from_secs(60));
    assert_eq!(p.delay(7, 0.5), Duration::from_secs(30));
    assert_eq!(p.delay(3, 0.25), Duration::from_secs(1));
    // Never zero, so a failing relay can never be hammered in a tight loop.
    assert_eq!(p.delay(7, 0.0), MIN_RECONNECT_DELAY);
    // Out-of-range and non-finite samples are clamped, never panic.
    assert_eq!(p.delay(7, 9.0), Duration::from_secs(60));
    assert_eq!(p.delay(7, -1.0), MIN_RECONNECT_DELAY);
    assert_eq!(p.delay(7, f64::NAN), Duration::from_secs(30));
}

#[test]
fn no_delay_ever_exceeds_the_cap() {
    let p = policy(60);
    for failures in 0..200 {
        for sample in [0.0, 0.3, 0.999, 1.0] {
            assert!(p.delay(failures, sample) <= Duration::from_secs(60));
        }
    }
}

#[test]
fn max_delay_comes_from_the_environment_value_with_a_sane_fallback() {
    let cases: &[(Option<&str>, u64)] = &[
        (None, 60),
        (Some(""), 60),
        (Some("not-a-number"), 60),
        (Some("0"), 1),
        (Some("15"), 15),
        (Some(" 120 "), 120),
    ];
    for (raw, expected) in cases {
        let p = ReconnectPolicy::from_max_delay_var(*raw);
        assert_eq!(p.base, RECONNECT_BASE_DELAY, "{raw:?}");
        assert_eq!(p.max_delay, Duration::from_secs(*expected), "{raw:?}");
    }
}

#[test]
fn a_cap_below_the_base_still_caps_every_delay() {
    let p = ReconnectPolicy {
        base: Duration::from_secs(10),
        max_delay: Duration::from_secs(2),
    };
    assert_eq!(p.ceiling(1), Duration::from_secs(2));
    assert_eq!(p.delay(1, 1.0), Duration::from_secs(2));
}

#[test]
fn warnings_start_at_ten_consecutive_failures_then_repeat_every_ten() {
    let warned: Vec<u32> = (1..=35).filter(|n| warn_on_attempt(*n)).collect();
    assert_eq!(warned, [10, 20, 30]);
}
