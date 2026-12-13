//! The backoff schedule: thresholds, deadlines, windows and resets.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// A bucket without failures is allowed, and checking it neither writes state nor reads more
/// than the deadline: `[reads, increments, writes, deletes, deleted keys]`.
pub async fn no_failures_are_allowed_and_checks_are_one_read(
    cache: Arc<dyn CacheBackend>,
    namespace: &ReverseDns,
) {
    let (cache, counts) = counting(cache);
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock).await;
    let alice = key("alice", "198.51.100.7");
    for _ in 0..3 {
        assert_eq!(guard.check(&alice).await, Allowed);
    }
    assert_eq!(counts.snapshot(), [3, 0, 0, 0, 0]);

    // A failure below the threshold: one increment, the two neighbouring epochs read, no write.
    assert_eq!(guard.record_failure(&alice).await, Allowed);
    assert_eq!(counts.snapshot(), [2, 1, 0, 0, 0]);
    guard.record_failure(&alice).await;
    counts.snapshot();
    // The failure that starts a backoff also writes the deadline.
    assert_eq!(guard.record_failure(&alice).await, backoff(2));
    assert_eq!(counts.snapshot(), [2, 1, 1, 0, 0]);
    // Still one read to check, now blocked.
    assert_eq!(guard.check(&alice).await, backoff(2));
    assert_eq!(counts.snapshot(), [1, 0, 0, 0, 0]);
    // A success clears the three counters and the deadline in one batch.
    guard.record_success(&alice).await;
    assert_eq!(counts.snapshot(), [0, 0, 0, 1, 4]);
    assert_eq!(guard.check(&alice).await, Allowed);
}

/// Two failures are allowed, the third starts 2 s, every further failure (each made once the
/// previous backoff ended) doubles it exactly, and the cap holds from the eighth on.
pub async fn threshold_schedule_and_cap(cache: Arc<dyn CacheBackend>, namespace: &ReverseDns) {
    let clock = clock_at(START);
    let backoff_guard = backoff_at(&cache, namespace, &clock).await;
    let alice = key("alice", "198.51.100.7");

    assert_eq!(backoff_guard.check(&alice).await, Allowed);
    assert_eq!(backoff_guard.record_failure(&alice).await, Allowed);
    assert_eq!(backoff_guard.check(&alice).await, Allowed);
    assert_eq!(backoff_guard.record_failure(&alice).await, Allowed);
    assert_eq!(backoff_guard.check(&alice).await, Allowed);

    for expected in [2, 4, 8, 16, 32, 60, 60, 60, 60] {
        assert_eq!(
            backoff_guard.record_failure(&alice).await,
            backoff(expected)
        );
        assert_eq!(backoff_guard.check(&alice).await, backoff(expected));
        clock.advance(TimeDelta::seconds(i64::try_from(expected).unwrap() - 1));
        assert_eq!(
            backoff_guard.check(&alice).await,
            backoff(1),
            "one second before a {expected}s backoff ends"
        );
        clock.advance(TimeDelta::seconds(1));
        assert_eq!(
            backoff_guard.check(&alice).await,
            Allowed,
            "a {expected}s backoff ends exactly on time"
        );
    }
}

/// Deadline boundaries: one second before the deadline `retry_after` is 1, exactly at it and one
/// second after the attempt is allowed; `retry_after` is never 0 while blocked.
pub async fn deadline_boundaries_are_exact(cache: Arc<dyn CacheBackend>, namespace: &ReverseDns) {
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock).await;
    let alice = key("alice", "198.51.100.7");
    for _ in 0..7 {
        guard.record_failure(&alice).await;
        if let LoginBackoffDecision::Backoff {
            retry_after_seconds,
        } = guard.check(&alice).await
        {
            clock.advance(TimeDelta::seconds(
                i64::try_from(retry_after_seconds).unwrap(),
            ));
        }
    }
    // Seventh failure: 32 s. Walk every second of it.
    let deadline = seconds_of(&clock);
    assert_eq!(
        guard.check(&alice).await,
        Allowed,
        "the previous deadline has passed"
    );
    assert_eq!(
        guard.record_failure(&alice).await,
        backoff(60),
        "eighth failure: the cap"
    );
    let deadline = deadline + 60;
    for second in 0..60 {
        let now = seconds_of(&clock);
        let decision = guard.check(&alice).await;
        assert_eq!(
            decision,
            backoff(u64::try_from(deadline - now).unwrap()),
            "{second}"
        );
        clock.advance(TimeDelta::seconds(1));
    }
    assert_eq!(seconds_of(&clock), deadline);
    assert_eq!(
        guard.check(&alice).await,
        Allowed,
        "exactly at the deadline"
    );
    clock.advance(TimeDelta::seconds(1));
    assert_eq!(
        guard.check(&alice).await,
        Allowed,
        "one second after the deadline"
    );
    assert_eq!(
        guard.record_failure(&alice).await,
        backoff(60),
        "ninth failure: still the cap"
    );
}

/// Checks during a backoff have no side effects: they are not counted and do not extend it, and
/// the next real failure continues the count where it stood.
pub async fn blocked_attempts_neither_count_nor_extend(
    cache: Arc<dyn CacheBackend>,
    namespace: &ReverseDns,
) {
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock).await;
    let alice = key("alice", "198.51.100.7");
    for _ in 0..2 {
        guard.record_failure(&alice).await;
    }
    assert_eq!(guard.record_failure(&alice).await, backoff(2));
    for _ in 0..50 {
        assert_eq!(guard.check(&alice).await, backoff(2));
    }
    clock.advance(TimeDelta::seconds(1));
    for _ in 0..50 {
        assert_eq!(guard.check(&alice).await, backoff(1));
    }
    clock.advance(TimeDelta::seconds(1));
    assert_eq!(guard.check(&alice).await, Allowed);
    assert_eq!(guard.record_failure(&alice).await, backoff(4));
}

/// A failure counts during its own epoch and the next: from the last second of an epoch it
/// still counts `window` seconds later and has expired a second after that; from the first
/// second of an epoch it counts for `2 × window − 1` seconds and has expired at `2 × window`.
pub async fn failures_count_for_one_to_two_windows(
    cache: Arc<dyn CacheBackend>,
    namespace: &ReverseDns,
) {
    let boundary = boundary_after(START);
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock).await;

    for (identifier, failed_at, third_at, expected) in [
        ("late-kept", boundary - 1, boundary + WINDOW - 1, backoff(2)),
        ("late-expired", boundary - 1, boundary + WINDOW, Allowed),
        (
            "early-kept",
            boundary,
            boundary + 2 * WINDOW - 1,
            backoff(2),
        ),
        ("early-expired", boundary, boundary + 2 * WINDOW, Allowed),
    ] {
        let bucket = key(identifier, "198.51.100.7");
        clock.set(at(failed_at));
        assert_eq!(guard.record_failure(&bucket).await, Allowed);
        assert_eq!(guard.record_failure(&bucket).await, Allowed);
        clock.set(at(third_at));
        assert_eq!(
            guard.record_failure(&bucket).await,
            expected,
            "{identifier}"
        );
    }

    // Window expiry resets the count: after two quiet windows a source starts from zero.
    let reset = key("reset", "198.51.100.7");
    clock.set(at(boundary));
    for _ in 0..8 {
        guard.record_failure(&reset).await;
    }
    assert_eq!(guard.check(&reset).await, backoff(60));
    clock.set(at(boundary + 2 * WINDOW));
    assert_eq!(guard.check(&reset).await, Allowed);
    assert_eq!(guard.record_failure(&reset).await, Allowed);
    assert_eq!(guard.record_failure(&reset).await, Allowed);
    assert_eq!(guard.record_failure(&reset).await, backoff(2));
}

/// A backoff that runs past the end of its epoch keeps its exact deadline, and the next failure
/// still counts the previous epoch's failures.
pub async fn a_window_ending_mid_backoff_keeps_the_deadline_and_the_count(
    cache: Arc<dyn CacheBackend>,
    namespace: &ReverseDns,
) {
    let boundary = boundary_after(START);
    let clock = clock_at(boundary - 100);
    let guard = backoff_at(&cache, namespace, &clock).await;
    let alice = key("alice", "198.51.100.7");
    for _ in 0..6 {
        guard.record_failure(&alice).await;
    }
    clock.set(at(boundary - 10));
    assert_eq!(
        guard.record_failure(&alice).await,
        backoff(32),
        "seventh failure"
    );
    clock.set(at(boundary));
    assert_eq!(
        guard.check(&alice).await,
        backoff(22),
        "the new epoch keeps the deadline"
    );
    clock.set(at(boundary + 22));
    assert_eq!(guard.check(&alice).await, Allowed);
    assert_eq!(
        guard.record_failure(&alice).await,
        backoff(60),
        "seven failures from the previous epoch plus this one"
    );
}

/// A success resets that identifier and source only: other sources keep their count and backoff.
pub async fn success_resets_only_its_own_source(
    cache: Arc<dyn CacheBackend>,
    namespace: &ReverseDns,
) {
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock).await;
    let owner = key("alice", "198.51.100.7");
    let attacker = key("alice", "203.0.113.9");

    for _ in 0..2 {
        guard.record_failure(&owner).await;
    }
    assert_eq!(guard.record_failure(&owner).await, backoff(2));
    for _ in 0..2 {
        guard.record_failure(&attacker).await;
    }
    assert_eq!(guard.record_failure(&attacker).await, backoff(2));

    guard.record_success(&owner).await;
    assert_eq!(guard.check(&owner).await, Allowed);
    assert_eq!(guard.record_failure(&owner).await, Allowed);
    assert_eq!(guard.record_failure(&owner).await, Allowed);
    assert_eq!(guard.record_failure(&owner).await, backoff(2));

    assert_eq!(guard.check(&attacker).await, backoff(2));
    clock.advance(TimeDelta::seconds(2));
    assert_eq!(
        guard.record_failure(&attacker).await,
        backoff(4),
        "the owner's success must not hand the other source a fresh budget"
    );

    // A success with nothing recorded, or repeated, is harmless.
    let fresh = key("fresh", "198.51.100.7");
    guard.record_success(&fresh).await;
    guard.record_success(&fresh).await;
    assert_eq!(guard.check(&fresh).await, Allowed);
}
