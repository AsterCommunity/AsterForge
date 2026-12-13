//! Buckets per source and identifier, and concurrent failures and successes.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// A source in backoff delays neither the same identifier from another source nor another
/// identifier from the same source.
pub async fn sources_and_identifiers_are_isolated(
    cache: Arc<dyn CacheBackend>,
    namespace: &ReverseDns,
) {
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock).await;
    let attacker = key("alice", "203.0.113.9");
    for _ in 0..8 {
        guard.record_failure(&attacker).await;
    }
    assert_eq!(guard.check(&attacker).await, backoff(60));

    for other in [
        key("alice", "198.51.100.7"),
        key("alice", "203.0.113.10"),
        key("bobby", "203.0.113.9"),
        key("alice", "2001:db8::1"),
    ] {
        assert_eq!(guard.check(&other).await, Allowed, "{other:?}");
        assert_eq!(guard.record_failure(&other).await, Allowed);
    }
}

/// Addresses in one IPv6 /64 share a bucket, another /64 does not, and an IPv4-mapped IPv6 address
/// shares the IPv4 address's bucket.
pub async fn ipv6_prefix_and_mapped_ipv4_buckets(
    cache: Arc<dyn CacheBackend>,
    namespace: &ReverseDns,
) {
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock).await;

    guard.record_failure(&key("alice", "2001:db8:1:2::1")).await;
    guard
        .record_failure(&key("alice", "2001:db8:1:2:aaaa::7"))
        .await;
    assert_eq!(
        guard
            .record_failure(&key("alice", "2001:db8:1:2:ffff:ffff:ffff:ffff"))
            .await,
        backoff(2)
    );
    assert_eq!(
        guard.check(&key("alice", "2001:db8:1:2::abcd")).await,
        backoff(2)
    );
    assert_eq!(guard.check(&key("alice", "2001:db8:1:3::1")).await, Allowed);
    assert_eq!(guard.check(&key("alice", "2001:db8:1::1")).await, Allowed);

    guard.record_failure(&key("bobby", "198.51.100.7")).await;
    guard
        .record_failure(&key("bobby", "::ffff:198.51.100.7"))
        .await;
    assert_eq!(
        guard.record_failure(&key("bobby", "198.51.100.7")).await,
        backoff(2)
    );
    assert_eq!(
        guard.check(&key("bobby", "::ffff:198.51.100.7")).await,
        backoff(2)
    );
    assert_eq!(guard.check(&key("bobby", "198.51.100.8")).await, Allowed);
}

/// Case and whitespace variants of one username are one identifier (#157): failures under
/// different spellings count in one bucket, and a success under any spelling clears it.
pub async fn case_variants_share_one_bucket(cache: Arc<dyn CacheBackend>, namespace: &ReverseDns) {
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock).await;
    guard.record_failure(&key("Alice", "198.51.100.7")).await;
    guard.record_failure(&key("ALICE", "198.51.100.7")).await;
    assert_eq!(
        guard.record_failure(&key(" alice ", "198.51.100.7")).await,
        backoff(2)
    );
    for variant in ["alice", " Alice", "Alice ", "ALICE"] {
        assert_eq!(
            guard.check(&key(variant, "198.51.100.7")).await,
            backoff(2),
            "{variant:?} is the same identifier"
        );
    }
    assert_eq!(guard.check(&key("bobby", "198.51.100.7")).await, Allowed);
    guard.record_success(&key("aLiCe", "198.51.100.7")).await;
    assert_eq!(guard.check(&key("Alice", "198.51.100.7")).await, Allowed);
}

/// `failures` concurrent failures (released together) are all counted: each observes a distinct
/// count, so exactly one starts the longest backoff; the deadline left is one of the racers'
/// (the last written), and the next failure escalates from the exact total.
pub async fn concurrent_failures_are_all_counted(
    cache: Arc<dyn CacheBackend>,
    namespace: &ReverseDns,
) {
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock).await;
    let policy = policy();
    for failures in [2_u32, 3, 4, 5, 8, 12, 24] {
        for round in 0..3 {
            let bucket = key(&format!("burst-{failures}-{round}"), "198.51.100.7");
            let barrier = Arc::new(tokio::sync::Barrier::new(
                usize::try_from(failures).unwrap(),
            ));
            let tasks: Vec<_> = (0..failures)
                .map(|_| {
                    let guard = guard.clone();
                    let bucket = bucket.clone();
                    let barrier = Arc::clone(&barrier);
                    tokio::spawn(async move {
                        barrier.wait().await;
                        guard.record_failure(&bucket).await
                    })
                })
                .collect();
            let mut started = Vec::new();
            for task in tasks {
                started.push(task.await.unwrap());
            }
            let mut expected_started: Vec<_> = (1..=failures)
                .map(|count| policy.delay_for(count).map_or(Allowed, backoff))
                .collect();
            let sort_key = |decision: &LoginBackoffDecision| match decision {
                Allowed => 0,
                LoginBackoffDecision::Backoff {
                    retry_after_seconds,
                } => *retry_after_seconds,
            };
            started.sort_by_key(sort_key);
            expected_started.sort_by_key(sort_key);
            assert_eq!(
                started, expected_started,
                "{failures} concurrent, round {round}"
            );
            let left = guard.check(&bucket).await;
            assert!(
                started.contains(&left),
                "{failures} concurrent: {left:?} is one of the racers' backoffs"
            );
            clock.advance(TimeDelta::seconds(60));
            assert_eq!(
                guard.record_failure(&bucket).await,
                policy.delay_for(failures + 1).map_or(Allowed, backoff),
                "{failures} concurrent, then one more"
            );
            clock.advance(TimeDelta::seconds(60));
        }
    }
}

/// A success racing a failure (released together, many rounds) leaves a consistent bucket: at
/// most the racing failure survives, so the bucket is never blocked beyond that failure's own
/// backoff and the next failure counts from at most one.
pub async fn concurrent_success_and_failure_stay_consistent(
    cache: Arc<dyn CacheBackend>,
    namespace: &ReverseDns,
) {
    let clock = clock_at(START);
    let guard = backoff_at(&cache, namespace, &clock).await;
    for round in 0..20 {
        let bucket = key(&format!("race-{round}"), "198.51.100.7");
        guard.record_failure(&bucket).await;
        guard.record_failure(&bucket).await;
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let success = tokio::spawn({
            let (guard, bucket, barrier) = (guard.clone(), bucket.clone(), Arc::clone(&barrier));
            async move {
                barrier.wait().await;
                guard.record_success(&bucket).await;
            }
        });
        let failure = tokio::spawn({
            let (guard, bucket, barrier) = (guard.clone(), bucket.clone(), Arc::clone(&barrier));
            async move {
                barrier.wait().await;
                guard.record_failure(&bucket).await
            }
        });
        success.await.unwrap();
        let raced = failure.await.unwrap();
        assert!(matches!(
            raced,
            Allowed
                | LoginBackoffDecision::Backoff {
                    retry_after_seconds: 2
                }
        ));
        let left = guard.check(&bucket).await;
        assert!(
            matches!(
                left,
                Allowed
                    | LoginBackoffDecision::Backoff {
                        retry_after_seconds: 2
                    }
            ),
            "{round}: {left:?}"
        );
        clock.advance(TimeDelta::seconds(2));
        assert_eq!(guard.check(&bucket).await, Allowed, "{round}");
        assert_eq!(
            guard.record_failure(&bucket).await,
            Allowed,
            "{round}: at most the racing failure survived the reset"
        );
    }
}
