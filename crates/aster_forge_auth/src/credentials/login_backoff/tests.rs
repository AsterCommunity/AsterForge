use aster_forge_validation::identity::login::LoginIdentifier;

use aster_forge_utils::reverse_dns::ReverseDns;

use super::*;
use aster_forge_utils::setting::{Bounds, SettingError};

use crate::credentials::{BackoffSecondsBounds, BackoffThresholdBounds};

/// `value` as a request's resolved client address (no trusted proxies: the peer is the client).
fn client(value: &str) -> aster_forge_utils::net::ClientAddress {
    aster_forge_utils::net::TrustedProxies::default().client_address(value.parse().unwrap(), [])
}

fn ip(value: &str) -> IpAddr {
    value.parse().unwrap()
}

/// The largest window or delay.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a backoff lasts at most 30 days: it fits u32"
)]
const MAX: u32 = <BackoffSecondsBounds as Bounds>::MAX as u32;
/// The largest threshold.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the threshold is at most 16: it fits u32"
)]
const MAX_THRESHOLD: u32 = <BackoffThresholdBounds as Bounds>::MAX as u32;

/// Why a policy of these raw values is refused: a value outside its type's range, or the
/// policy's own cross-field check.
#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    /// The threshold is outside its range.
    Threshold,
    /// A window or delay is outside its range.
    Seconds,
    Policy,
}

/// The attempt bucket of these tests: 5 at once, then one every 2 seconds, local while Redis is
/// down.
pub(super) fn attempt_bucket() -> AttemptBucket {
    AttemptBucket {
        limit: aster_forge_cache::GcraLimitConfig::new(
            std::num::NonZeroU64::new(2).unwrap(),
            std::num::NonZeroU32::new(5).unwrap(),
        )
        .unwrap(),
        fallback: aster_forge_cache::GcraFallback::Local,
    }
}

/// The products' schedule (the `DEFAULT_LOGIN_BACKOFF_*` constants) with [`attempt_bucket`]: the
/// one policy helper of the backoff's unit tests.
pub(super) fn default_policy() -> LoginBackoffPolicy {
    LoginBackoffPolicy::new(
        super::DEFAULT_LOGIN_BACKOFF_THRESHOLD,
        super::DEFAULT_LOGIN_BACKOFF_WINDOW,
        super::DEFAULT_LOGIN_BACKOFF_INITIAL_DELAY,
        super::DEFAULT_LOGIN_BACKOFF_MAX_DELAY,
        attempt_bucket(),
    )
    .unwrap()
}

/// A policy of raw values, as a product's configuration loader builds one.
fn policy(
    threshold: u32,
    window: u32,
    initial: u32,
    cap: u32,
) -> std::result::Result<LoginBackoffPolicy, Refusal> {
    // Which setting refused, told by its type rather than by its name.
    let setting = |error: SettingError| {
        if error.is_for::<BackoffThreshold>() {
            Refusal::Threshold
        } else {
            assert!(error.is_for::<BackoffSeconds>(), "{error}");
            Refusal::Seconds
        }
    };
    let seconds = |value: u32| BackoffSeconds::try_from(u64::from(value)).map_err(setting);
    LoginBackoffPolicy::new(
        BackoffThreshold::try_from(u64::from(threshold)).map_err(setting)?,
        seconds(window)?,
        seconds(initial)?,
        seconds(cap)?,
        attempt_bucket(),
    )
    .map_err(|error| {
        assert!(matches!(error, AuthError::InvalidPolicy));
        Refusal::Policy
    })
}

#[test]
fn the_products_schedule_is_two_to_sixty_seconds_from_the_third_failure() {
    let policy = default_policy();
    assert_eq!(
        (policy.threshold().get::<u32>(), policy.window().as_secs()),
        (3, 15 * 60),
        "3 failures within 15 minutes"
    );
    let delays: Vec<_> = (0..=10)
        .map(|failures| policy.delay_for(failures))
        .collect();
    assert_eq!(
        delays,
        [
            None,
            None,
            None,
            Some(2),
            Some(4),
            Some(8),
            Some(16),
            Some(32),
            Some(60),
            Some(60),
            Some(60),
        ]
    );
    // The cap boundary: one below, at and above the saturating count.
    assert_eq!(policy.saturating_count(), 8);
    assert_eq!(policy.delay_for(7), Some(32));
    assert_eq!(policy.delay_for(8), Some(60));
    assert_eq!(policy.delay_for(9), Some(60));
    assert_eq!(policy.delay_for(u32::MAX), Some(60));
}

/// Property loop over every valid threshold and doubling count, with caps on and between the
/// powers of two: nothing below the threshold, the initial delay at it, each further failure
/// doubling until the cap, never above the cap, and the cap reached exactly at the saturating
/// count.
#[test]
fn delay_schedule_properties_hold_for_every_policy_shape() {
    for threshold in 1..=MAX_THRESHOLD {
        for initial in [1_u32, 2, 3, 7, 60, 3_600] {
            for doublings in 0..=MAX_LOGIN_BACKOFF_DOUBLINGS {
                let on_power = u64::from(initial) << doublings;
                for max in [on_power, on_power.saturating_sub(1).max(u64::from(initial))] {
                    let Ok(max) = u32::try_from(max) else {
                        continue;
                    };
                    if max > MAX {
                        continue;
                    }
                    let policy = policy(threshold, 900, initial, max).unwrap();
                    let (initial, max) = (u64::from(initial), u64::from(max));
                    let context = format!("{threshold} {initial} {max}");
                    assert_eq!(policy.delay_for(threshold - 1), None, "{context}");
                    assert_eq!(policy.delay_for(threshold), Some(initial), "{context}");
                    let saturating = policy.saturating_count();
                    assert!(saturating >= threshold, "{context}");
                    assert!(
                        saturating <= threshold + MAX_LOGIN_BACKOFF_DOUBLINGS,
                        "{context}"
                    );
                    let mut previous = initial;
                    for failures in threshold + 1..=saturating + 3 {
                        let delay = policy.delay_for(failures).unwrap();
                        assert_eq!(delay, (previous * 2).min(max), "{context} {failures}");
                        assert!(delay <= max, "{context}");
                        assert_eq!(delay == max, failures >= saturating, "{context}");
                        previous = delay;
                    }
                    assert_eq!(policy.delay_for(u32::MAX), Some(max), "{context}");
                }
            }
        }
    }
}

#[test]
fn delay_never_wraps_for_large_initial_delays() {
    let large = policy(1, MAX, MAX / 2 + 1, MAX).unwrap();
    let max = u64::from(MAX);
    assert_eq!(large.delay_for(1), Some(max / 2 + 1));
    assert_eq!(large.delay_for(2), Some(max));
    assert_eq!(large.delay_for(200), Some(max));
    assert_eq!(large.delay_for(u32::MAX), Some(max));
    assert_eq!(large.saturating_count(), 2);
    let flat = policy(1, 60, 5, 5).unwrap();
    assert_eq!(flat.saturating_count(), 1);
}

#[test]
fn policy_validation_rejects_and_accepts_every_edge() {
    use Refusal::{Seconds, Threshold};
    let max = MAX;
    for (threshold, window, initial, cap, refusal) in [
        (0, 900, 2, 60, Threshold),
        (MAX_THRESHOLD + 1, 900, 2, 60, Threshold),
        (u32::MAX, 900, 2, 60, Threshold),
        (3, 0, 2, 60, Seconds),
        (3, max + 1, 2, 60, Seconds),
        (3, u32::MAX, 2, 60, Seconds),
        (3, 900, 0, 60, Seconds),
        (3, 900, 0, 0, Seconds),
        (3, 900, 2, max + 1, Seconds),
        (3, 900, 2, u32::MAX, Seconds),
        (3, 900, 10, 9, Refusal::Policy),
        (
            3,
            900,
            1,
            (1 << MAX_LOGIN_BACKOFF_DOUBLINGS) + 1,
            Refusal::Policy,
        ),
        (1, max, 1, max, Refusal::Policy),
    ] {
        assert_eq!(
            policy(threshold, window, initial, cap),
            Err(refusal),
            "{threshold} {window} {initial} {cap}"
        );
    }
    for (threshold, window, initial, cap) in [
        (1, 1, 1, 1),
        (MAX_THRESHOLD, 900, 2, 60),
        (3, max, 2, 60),
        (3, 900, max, max),
        (3, 1, max, max),
        (3, 900, 1, 1 << MAX_LOGIN_BACKOFF_DOUBLINGS),
        (3, 900, 60, 60),
    ] {
        let policy = policy(threshold, window, initial, cap)
            .unwrap_or_else(|_| panic!("{threshold} {window} {initial} {cap}"));
        assert_eq!(
            (
                policy.threshold().get::<u32>(),
                policy.window().get::<u32>(),
                policy.initial_delay().get::<u32>(),
                policy.max_delay().get::<u32>()
            ),
            (threshold, window, initial, cap)
        );
    }
    assert_eq!(policy(3, 900, 2, 60), Ok(default_policy()));
}

#[test]
fn sources_bucket_ipv6_by_slash_64_and_keep_ipv4_whole() {
    for (source, bucket) in [
        ("198.51.100.7", "198.51.100.7"),
        ("0.0.0.0", "0.0.0.0"),
        ("255.255.255.255", "255.255.255.255"),
        ("::ffff:198.51.100.7", "198.51.100.7"),
        ("2001:db8:1:2::1", "2001:db8:1:2::"),
        ("2001:db8:1:2:ffff:ffff:ffff:ffff", "2001:db8:1:2::"),
        ("2001:db8:1:2::", "2001:db8:1:2::"),
        ("::1", "::"),
        (
            "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            "ffff:ffff:ffff:ffff::",
        ),
        // Only the mapped form is IPv4; the deprecated compatible form stays IPv6.
        ("::198.51.100.7", "::"),
    ] {
        assert_eq!(login_backoff_source(ip(source)), ip(bucket), "{source}");
    }
    assert_ne!(
        login_backoff_source(ip("2001:db8:1:2::1")),
        login_backoff_source(ip("2001:db8:1:3::1"))
    );
    assert_ne!(
        login_backoff_source(ip("198.51.100.7")),
        login_backoff_source(ip("198.51.100.8"))
    );
}

fn id(identifier: &str) -> LoginIdentifier {
    LoginIdentifier::parse(
        identifier,
        &aster_forge_validation::identity::username::UsernamePolicy::ASCII_4_TO_16,
    )
    .unwrap()
}

/// The key is the canonical identifier hashed as given (#157): spellings that parse to one
/// identifier share a bucket, distinct identifiers never do, and source grouping is
/// unchanged.
#[test]
fn keys_are_the_canonical_identifier_and_bucket_sources() {
    let source = client("198.51.100.7");
    for (left, right) in [
        ("Alice", "alice"),
        (" alice", "alice"),
        ("ALICE ", "alice"),
        ("Alice@Example.COM", "alice@example.com"),
        ("\u{C9}@x.com", "E\u{301}@x.com"),
        ("a@B\u{DC}CHER.de", "a@xn--bcher-kva.de"),
    ] {
        assert_eq!(
            LoginBackoffKey::new(&id(left), source),
            LoginBackoffKey::new(&id(right), source),
            "{left:?} and {right:?} are one identifier"
        );
    }
    for (left, right) in [
        ("alice", "bobby"),
        ("alice", "alice@example.com"),
        ("\u{E9}@x.com", "\u{C9}@x.com"),
        ("alice+tag@x.com", "alice@x.com"),
    ] {
        assert_ne!(
            LoginBackoffKey::new(&id(left), source),
            LoginBackoffKey::new(&id(right), source),
            "{left:?} and {right:?} are distinct identifiers"
        );
    }
    // Exactly SHA-256 over the canonical key, a newline and the source: nothing is trimmed
    // or folded inside the key itself.
    assert_eq!(
        LoginBackoffKey::new(&id(" Alice "), source).digest,
        aster_forge_crypto::sha256_hex(b"alice\n198.51.100.7")
    );
    assert_eq!(
        LoginBackoffKey::new(&id("\u{C9}@x.com"), source).digest,
        aster_forge_crypto::sha256_hex("\u{C9}@x.com\n198.51.100.7".as_bytes())
    );
    assert_eq!(
        LoginBackoffKey::new(&id("alice"), client("::ffff:198.51.100.7")),
        LoginBackoffKey::new(&id("alice"), source)
    );
    assert_eq!(
        LoginBackoffKey::new(&id("alice"), client("2001:db8::1")),
        LoginBackoffKey::new(&id("alice"), client("2001:db8::2"))
    );
    assert_ne!(
        LoginBackoffKey::new(&id("alice"), client("2001:db8::1")),
        LoginBackoffKey::new(&id("alice"), client("2001:db8:0:1::1"))
    );
    assert_ne!(
        LoginBackoffKey::new(&id("alice"), source),
        LoginBackoffKey::new(&id("alice"), client("198.51.100.8"))
    );
}

/// Exact identifiers (#379) are bucketed under a kind tag, their namespace and their value as
/// given: no two spellings, namespaces or kinds share a bucket, and sources group as for login
/// identifiers.
#[test]
fn exact_keys_are_the_namespace_and_the_value_as_given() {
    use crate::credentials::ExactIdentifier;

    const WEBDAV: ReverseDns = ReverseDns::new("com.example.drive.webdav");
    const SFTP: ReverseDns = ReverseDns::new("com.example.drive.sftp");
    let exact = |namespace: ReverseDns, value: &str| {
        LoginBackoffKey::new(
            &ExactIdentifier::new(namespace, value).unwrap(),
            client("198.51.100.7"),
        )
    };
    assert_eq!(
        exact(WEBDAV, "My.Dav").digest,
        aster_forge_crypto::sha256_hex(b"exact\ncom.example.drive.webdav\nMy.Dav\n198.51.100.7")
    );
    assert_eq!(exact(WEBDAV, "My.Dav"), exact(WEBDAV, "My.Dav"));
    for (left, right) in [
        ("My.Dav", "my.dav"),
        ("dav", " dav"),
        ("dav", "dav "),
        ("\u{C9}@x.com", "E\u{301}@x.com"),
    ] {
        assert_ne!(
            exact(WEBDAV, left),
            exact(WEBDAV, right),
            "{left:?} {right:?}"
        );
    }
    for value in ["dav", "My.Dav", "alice@example.com"] {
        assert_ne!(exact(WEBDAV, value), exact(SFTP, value), "{value:?}");
    }
    // A login identifier whose canonical key is the same text is another bucket.
    for value in ["alice", "alice@example.com", "exact"] {
        assert_ne!(
            exact(WEBDAV, value),
            LoginBackoffKey::new(&id(value), client("198.51.100.7")),
            "{value:?}"
        );
    }
    let at = |source: &str| {
        LoginBackoffKey::new(
            &ExactIdentifier::new(WEBDAV, "My.Dav").unwrap(),
            client(source),
        )
    };
    assert_eq!(at("::ffff:198.51.100.7"), at("198.51.100.7"));
    assert_eq!(at("2001:db8::1"), at("2001:db8::2"));
    assert_ne!(at("2001:db8::1"), at("2001:db8:0:1::1"));
    assert_ne!(at("198.51.100.7"), at("198.51.100.8"));
    let debug = format!("{:?}", at("198.51.100.7"));
    assert!(!debug.contains("Dav") && !debug.contains("198.51") && !debug.contains("example"));
}

/// Spellings that do not parse never become a key: the caller has no identifier to pass.
#[test]
fn unparsable_identifiers_cannot_reach_a_key() {
    let policy = aster_forge_validation::identity::username::UsernamePolicy::ASCII_4_TO_16;
    for raw in [
        "al",
        "al ice",
        "\u{FF41}lice@x.com",
        "alice\u{200B}",
        "a@b",
        "",
    ] {
        assert!(LoginIdentifier::parse(raw, &policy).is_err(), "{raw:?}");
    }
}

/// A memory GCRA limiter for the attempt buckets, which these tests take from only where they say so.
pub(super) async fn limiter() -> aster_forge_cache::GcraLimiter {
    aster_forge_cache::GcraLimiter::new(
        Arc::new(aster_forge_cache::MemoryCache::new(
            60,
            aster_forge_cache::CacheMetrics::disabled(),
        )),
        aster_forge_cache::RedisEvictionPolicy::RequireNoEviction,
        Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await
    .unwrap()
}

/// Values the backoff did not write (another writer sharing the namespace, a truncated value)
/// are ignored: a foreign deadline is no backoff, foreign neighbour counters count nothing, and
/// a counter the cache cannot increment fails open instead of guessing.
#[tokio::test]
async fn foreign_values_are_ignored() {
    let now = 1_800_000_000_u64;
    let clock: Arc<dyn TimeSource> = Arc::new(aster_forge_utils::time::ManualClock::new(
        chrono::DateTime::from_timestamp(i64::try_from(now).unwrap(), 0).unwrap(),
    ));
    let store = Store {
        cache: Arc::new(aster_forge_cache::MemoryCache::new(
            60,
            aster_forge_cache::CacheMetrics::disabled(),
        )),
        limiter: limiter().await,
        namespace: ReverseDns::new("com.example.ns"),
        policy: default_policy(),
        clock: Arc::clone(&clock),
    };
    let guard = LoginBackoff::new(
        Arc::clone(&store.cache),
        store.limiter.clone(),
        ReverseDns::new("com.example.ns"),
        default_policy(),
        clock,
    );
    let epoch = now / default_policy().window_seconds();

    let alice = LoginBackoffKey::new(&id("alice"), client("198.51.100.7"));
    for value in [vec![0xff; 9], vec![0xff; 7], Vec::new(), b"later".to_vec()] {
        store
            .cache
            .set_bytes(&store.deadline_key(&alice), value, None)
            .await;
        assert_eq!(guard.check(&alice).await, LoginBackoffDecision::Allowed);
    }
    for neighbour in [epoch - 1, epoch + 1] {
        store
            .cache
            .set_bytes(
                &store.counter_key(&alice, neighbour),
                b"many".to_vec(),
                None,
            )
            .await;
    }
    assert_eq!(
        guard.record_failure(&alice).await,
        LoginBackoffDecision::Allowed
    );
    assert_eq!(
        guard.record_failure(&alice).await,
        LoginBackoffDecision::Allowed
    );
    assert_eq!(
        guard.record_failure(&alice).await,
        LoginBackoffDecision::Backoff {
            retry_after_seconds: 2
        },
        "only this backoff's own counter counts"
    );

    let bob = LoginBackoffKey::new(&id("bobby"), client("198.51.100.7"));
    store
        .cache
        .set_bytes(&store.counter_key(&bob, epoch), b"many".to_vec(), None)
        .await;
    for _ in 0..5 {
        assert_eq!(
            guard.record_failure(&bob).await,
            LoginBackoffDecision::Allowed
        );
    }
    assert_eq!(guard.check(&bob).await, LoginBackoffDecision::Allowed);
}

#[tokio::test]
async fn key_debug_and_cache_keys_hide_identifier_and_source() {
    let key = LoginBackoffKey::new(&id("alice@example.com"), client("198.51.100.7"));
    let debug = format!("{key:?}");
    assert!(!debug.contains("alice") && !debug.contains("198.51"));
    let store = Store {
        cache: Arc::new(aster_forge_cache::MemoryCache::new(
            60,
            aster_forge_cache::CacheMetrics::disabled(),
        )),
        limiter: limiter().await,
        namespace: ReverseDns::new("com.example.ns"),
        policy: default_policy(),
        clock: Arc::new(aster_forge_utils::time::SystemClock),
    };
    let alice_digest = {
        use crate::credentials::identifier::sealed::Sealed as _;
        aster_forge_crypto::sha256_hex(id("alice@example.com").bucket_material().as_bytes())
    };
    for cache_key in [
        store.counter_key(&key, 1),
        store.deadline_key(&key),
        store.attempts_key(&alice_digest),
    ] {
        assert!(cache_key.starts_with("com.example.ns:"));
        assert!(!cache_key.contains("alice") && !cache_key.contains("198.51"));
    }
    assert_ne!(store.counter_key(&key, 1), store.counter_key(&key, 2));
}
