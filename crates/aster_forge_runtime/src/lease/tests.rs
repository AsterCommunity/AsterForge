//! Unit tests for the lease configuration and the lease supervisor; the supervisor tests
//! run against an in-memory store in `supervisor.rs`.

use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::time::Instant;

use super::{RuntimeLeaseConfig, runtime_lease_expires_at};
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::time::LATEST_STORABLE;

mod logging;
mod supervisor;

/// The wall-clock time every test store starts at.
fn start() -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000, 0).expect("a valid time")
}

/// The runtime id of test node `digit` (`runtime-` and 32 copies of the hex digit).
fn node(digit: char) -> RuntimeId {
    RuntimeId::parse(&format!("runtime-{}", digit.to_string().repeat(32)))
        .expect("a valid runtime id")
}

#[test]
fn expires_at_is_held_at_the_latest_storable_time_on_absurd_ttl() {
    let now = start();

    // Beyond chrono::Duration's range: from_std fails.
    assert_eq!(
        runtime_lease_expires_at(now, Duration::from_secs(u64::MAX)),
        LATEST_STORABLE
    );
    // Inside chrono::Duration's range but beyond DateTime's representable range:
    // held, not a panic inside chrono's Add impl.
    assert_eq!(
        runtime_lease_expires_at(now, Duration::from_secs(10_u64.pow(15))),
        LATEST_STORABLE
    );
    // Representable but past the latest storable time: held at it.
    assert_eq!(
        runtime_lease_expires_at(LATEST_STORABLE, Duration::from_micros(1)),
        LATEST_STORABLE
    );
    // One microsecond before it still adds exactly, to the boundary itself.
    assert_eq!(
        runtime_lease_expires_at(
            LATEST_STORABLE - chrono::Duration::microseconds(1),
            Duration::from_micros(1)
        ),
        LATEST_STORABLE
    );

    // Normal TTLs add exactly; a sub-microsecond remainder rounds up, so a positive TTL
    // never expires at the reading itself.
    assert_eq!(
        runtime_lease_expires_at(now, Duration::from_mins(1)),
        now + chrono::Duration::seconds(60)
    );
    assert_eq!(runtime_lease_expires_at(now, Duration::ZERO), now);
    for ttl in [Duration::from_nanos(1), Duration::from_micros(1)] {
        assert_eq!(
            runtime_lease_expires_at(now, ttl),
            now + chrono::Duration::microseconds(1),
            "{ttl:?}"
        );
    }
    assert_eq!(
        runtime_lease_expires_at(now, Duration::from_nanos(1_001)),
        now + chrono::Duration::microseconds(2)
    );
}

#[test]
fn safety_margin_defaults_to_a_fifth_of_the_ttl_and_stays_behind_the_renewal_tick() {
    let base = RuntimeLeaseConfig::new(
        aster_forge_utils::reverse_dns::ReverseDns::new("test.background"),
        node('a'),
    )
    .ttl(Duration::from_secs(30))
    .renew_interval(Duration::from_secs(10));
    assert_eq!(base.effective_safety_margin(), Duration::from_secs(6));
    assert_eq!(
        base.clone()
            .safety_margin(Duration::from_secs(3))
            .effective_safety_margin(),
        Duration::from_secs(3)
    );
    // A margin reaching the renewal tick (30s - 10s) would expire a healthy
    // leader before it renews; it is reduced to half the gap.
    for margin in [Duration::from_secs(20), Duration::from_secs(25)] {
        assert_eq!(
            base.clone().safety_margin(margin).effective_safety_margin(),
            Duration::from_secs(10)
        );
    }
    // Just below the gap would leave a renewal almost no time to complete
    // before the deadline it must beat: anything above half the gap is
    // capped there, half the gap and below is kept.
    let tick = Duration::from_nanos(1);
    for margin in [
        Duration::from_secs(20).saturating_sub(tick),
        Duration::from_secs(15),
        Duration::from_secs(10) + tick,
        Duration::from_secs(10),
    ] {
        assert_eq!(
            base.clone().safety_margin(margin).effective_safety_margin(),
            Duration::from_secs(10),
            "{margin:?}"
        );
    }
    assert_eq!(
        base.clone()
            .safety_margin(Duration::from_secs(10).saturating_sub(tick))
            .effective_safety_margin(),
        Duration::from_secs(10).saturating_sub(tick)
    );
    // Zero TTL falls back to the 30s default before the margin is derived.
    assert_eq!(
        RuntimeLeaseConfig::new(
            aster_forge_utils::reverse_dns::ReverseDns::new("test.background"),
            node('a')
        )
        .ttl(Duration::ZERO)
        .effective_safety_margin(),
        Duration::from_secs(6)
    );
}

#[test]
fn local_deadline_saturates_instead_of_panicking_on_absurd_ttl() {
    let config = RuntimeLeaseConfig::new(
        aster_forge_utils::reverse_dns::ReverseDns::new("test.background"),
        node('a'),
    )
    .ttl(Duration::from_secs(u64::MAX));
    assert_eq!(config.local_deadline(Instant::now()), None);
}

#[test]
fn explicit_renew_interval_near_the_ttl_is_replaced_by_half_the_ttl() {
    let base = RuntimeLeaseConfig::new(
        aster_forge_utils::reverse_dns::ReverseDns::new("test.background"),
        node('a'),
    )
    .ttl(Duration::from_secs(30));
    let tick = Duration::from_nanos(1);
    let three_quarters = Duration::from_millis(22_500);
    assert_eq!(
        base.clone()
            .renew_interval(Duration::from_secs(10))
            .effective_renew_interval(),
        Duration::from_secs(10),
        "the default shape is untouched"
    );
    assert_eq!(
        base.clone()
            .renew_interval(three_quarters)
            .effective_renew_interval(),
        three_quarters
    );
    for interval in [
        three_quarters + tick,
        Duration::from_micros(29_999_800),
        Duration::from_secs(30),
        Duration::from_mins(1),
    ] {
        let config = base.clone().renew_interval(interval);
        assert_eq!(
            config.effective_renew_interval(),
            Duration::from_secs(15),
            "{interval:?}"
        );
        // At least 3.75s between an on-schedule renewal and its deadline.
        assert!(
            config
                .effective_ttl()
                .saturating_sub(config.effective_safety_margin())
                >= config.effective_renew_interval() + Duration::from_millis(3750)
        );
    }
}
