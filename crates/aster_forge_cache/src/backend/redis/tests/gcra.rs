#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]
use super::*;

#[tokio::test]
async fn gcra_decides_in_redis_with_the_server_clock_while_it_answers() {
    let (cache, redis, recorder) = cache_with_recorder();
    let limit = gcra_limit(Duration::from_secs(1), 2);
    // The caller's clock is ignored on the Redis path: it is far off on purpose.
    let clock = manual_clock(0);
    for remaining in [1, 0] {
        let outcome = cache
            .gcra_acquire(
                &crate::rate::limiter::tests::gcra_ready(
                    crate::RedisEvictionPolicy::RequireNoEviction,
                ),
                "bucket",
                limit,
                &clock,
                crate::GcraFallback::Refuse,
            )
            .await
            .unwrap();
        assert_eq!(
            outcome.decision(),
            crate::GcraDecision::Allowed { remaining }
        );
        assert_eq!(outcome.source(), crate::GcraSource::Backend);
    }
    assert_eq!(
        cache
            .gcra_acquire(
                &crate::rate::limiter::tests::gcra_ready(
                    crate::RedisEvictionPolicy::RequireNoEviction
                ),
                "bucket",
                limit,
                &clock,
                crate::GcraFallback::Refuse
            )
            .await
            .unwrap()
            .decision(),
        crate::GcraDecision::Limited {
            retry_after: Duration::from_secs(1)
        }
    );
    assert_eq!(redis.gcra_call_count(), 3);
    assert_eq!(events(&recorder), []);
}

/// Redis unreachable, `Local`: the local bucket decides with the caller's clock, every
/// outcome says so, and every fallback warns (never with the key) and is counted.
#[tokio::test]
async fn gcra_local_fallback_decides_locally_reports_and_counts_while_redis_is_unreachable() {
    let (cache, redis, recorder) = cache_with_recorder();
    redis.set_fail_operations(Faults::Injected);
    let limit = gcra_limit(Duration::from_secs(1), 2);
    let clock = manual_clock(GCRA_T0);
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let outcomes = logs
        .capture_future(async {
            let mut outcomes = Vec::new();
            for offset in [0, 0, 0, 999_999, 1_000_000] {
                clock.set(crate::rate::gcra::tests::at_micros(GCRA_T0 + offset));
                outcomes.push(
                    cache
                        .gcra_acquire(
                            &crate::rate::limiter::tests::gcra_ready(
                                crate::RedisEvictionPolicy::RequireNoEviction,
                            ),
                            "acct:7f3a9c",
                            limit,
                            &clock,
                            crate::GcraFallback::Local,
                        )
                        .await
                        .unwrap(),
                );
            }
            outcomes
        })
        .await;
    assert_eq!(
        outcomes
            .iter()
            .map(crate::GcraOutcome::decision)
            .collect::<Vec<_>>(),
        [
            crate::GcraDecision::Allowed { remaining: 1 },
            crate::GcraDecision::Allowed { remaining: 0 },
            crate::GcraDecision::Limited {
                retry_after: Duration::from_secs(1)
            },
            crate::GcraDecision::Limited {
                retry_after: Duration::from_micros(1)
            },
            crate::GcraDecision::Allowed { remaining: 0 },
        ]
    );
    assert!(
        outcomes
            .iter()
            .all(|outcome| outcome.source() == crate::GcraSource::LocalFallback)
    );
    assert!(
        redis_unavailable_for(&cache).is_some(),
        "the circuit opened"
    );
    assert_eq!(redis.gcra_call_count(), 1, "the open circuit skips Redis");
    // Each use of the fallback is a DEBUG decision; only the circuit's opening warns (P3).
    let text = logs.text();
    assert_eq!(
        text.lines()
            .filter(|line| line.starts_with("DEBUG") && line.contains("local bucket"))
            .count(),
        5,
        "{text}"
    );
    assert_eq!(
        text.lines().filter(|line| line.starts_with("WARN")).count(),
        1,
        "{text}"
    );
    assert!(!text.contains("7f3a9c"), "keys are never logged: {text}");
    let seen = events(&recorder);
    assert_eq!(
        seen.iter()
            .filter(|event| **event == crate::GcraEvent::RedisUnavailable)
            .count(),
        5
    );
    assert_eq!(
        seen.iter()
            .filter(|event| **event == crate::GcraEvent::FallbackUsed)
            .count(),
        5
    );
}

/// Review regression (round 6): when the local bucket gives no decision (a clock out of
/// range), the outage is counted but the fallback is not.
#[tokio::test]
async fn gcra_local_fallback_without_a_decision_is_not_counted_as_used() {
    let (cache, redis, recorder) = cache_with_recorder();
    redis.set_fail_operations(Faults::Injected);
    let limit = gcra_limit(Duration::from_secs(1), 2);
    let clock = manual_clock(crate::rate::gcra::MAX_GCRA_NOW_MICROS + 1);
    assert_eq!(
        cache
            .gcra_acquire(
                &crate::rate::limiter::tests::gcra_ready(
                    crate::RedisEvictionPolicy::RequireNoEviction
                ),
                "bucket",
                limit,
                &clock,
                crate::GcraFallback::Local
            )
            .await,
        Err(crate::GcraError::ClockOutOfRange)
    );
    assert_eq!(events(&recorder), [crate::GcraEvent::RedisUnavailable]);
    clock.set(crate::rate::gcra::tests::at_micros(GCRA_T0));
    assert!(
        cache
            .gcra_acquire(
                &crate::rate::limiter::tests::gcra_ready(
                    crate::RedisEvictionPolicy::RequireNoEviction
                ),
                "bucket",
                limit,
                &clock,
                crate::GcraFallback::Local
            )
            .await
            .unwrap()
            .is_allowed()
    );
    assert_eq!(
        events(&recorder),
        [
            crate::GcraEvent::RedisUnavailable,
            crate::GcraEvent::FallbackUsed
        ]
    );
}

/// Redis unreachable, `Refuse`: `Unavailable`, nothing stored locally, a DEBUG decision and a
/// count each time (the circuit's opening is the one warning); once Redis is back the bucket was never spent.
#[tokio::test]
async fn gcra_refuse_is_unavailable_while_redis_is_unreachable() {
    let (cache, redis, recorder) = cache_with_recorder();
    redis.set_fail_operations(Faults::Injected);
    let limit = gcra_limit(Duration::from_secs(1), 2);
    let clock = manual_clock(GCRA_T0);
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    logs.capture_future(async {
        for _ in 0..2 {
            assert_eq!(
                cache
                    .gcra_acquire(
                        &crate::rate::limiter::tests::gcra_ready(
                            crate::RedisEvictionPolicy::RequireNoEviction
                        ),
                        "bucket",
                        limit,
                        &clock,
                        crate::GcraFallback::Refuse
                    )
                    .await,
                Err(crate::GcraError::Unavailable)
            );
        }
    })
    .await;
    let text = logs.text();
    assert_eq!(
        text.lines()
            .filter(|line| line.starts_with("DEBUG") && line.contains("refusing"))
            .count(),
        2,
        "{text}"
    );
    assert_eq!(
        text.lines().filter(|line| line.starts_with("WARN")).count(),
        1,
        "{text}"
    );
    assert_eq!(events(&recorder), [crate::GcraEvent::RedisUnavailable; 2]);
    // Nothing was put in the local bucket: still in the outage, at the same time, `Local` on
    // the same key finds it full.
    let local = cache
        .gcra_acquire(
            &crate::rate::limiter::tests::gcra_ready(crate::RedisEvictionPolicy::RequireNoEviction),
            "bucket",
            limit,
            &clock,
            crate::GcraFallback::Local,
        )
        .await
        .unwrap();
    assert_eq!(local.source(), crate::GcraSource::LocalFallback);
    assert_eq!(
        local.decision(),
        crate::GcraDecision::Allowed { remaining: 1 }
    );
    // Once Redis is back, Redis decides; it never saw the refused attempts either.
    redis.set_fail_operations(Faults::Cleared);
    close_fallback_circuit(&cache);
    assert_eq!(
        cache
            .gcra_acquire(
                &crate::rate::limiter::tests::gcra_ready(
                    crate::RedisEvictionPolicy::RequireNoEviction
                ),
                "bucket",
                limit,
                &clock,
                crate::GcraFallback::Refuse
            )
            .await
            .unwrap()
            .decision(),
        crate::GcraDecision::Allowed { remaining: 1 }
    );
}

/// A command error is not an outage: `CommandFailed` under both policies, no local bucket,
/// no open circuit, nothing counted as unavailability.
#[tokio::test]
async fn gcra_command_error_is_no_decision_whatever_the_fallback() {
    let (cache, redis, recorder) = cache_with_recorder();
    redis.set_fail_command_errors(Faults::Injected);
    let limit = gcra_limit(Duration::from_secs(1), 1);
    let clock = manual_clock(GCRA_T0);
    for fallback in [crate::GcraFallback::Local, crate::GcraFallback::Refuse] {
        assert_eq!(
            cache
                .gcra_acquire(
                    &crate::rate::limiter::tests::gcra_ready(
                        crate::RedisEvictionPolicy::RequireNoEviction
                    ),
                    "bucket",
                    limit,
                    &clock,
                    fallback
                )
                .await,
            Err(crate::GcraError::CommandFailed),
            "{fallback:?}"
        );
    }
    assert!(redis_unavailable_for(&cache).is_none());
    assert_eq!(events(&recorder), []);
    // The local bucket was not touched: an outage now starts it fresh.
    redis.set_fail_command_errors(Faults::Cleared);
    redis.set_fail_operations(Faults::Injected);
    assert_eq!(
        cache
            .gcra_acquire(
                &crate::rate::limiter::tests::gcra_ready(
                    crate::RedisEvictionPolicy::RequireNoEviction
                ),
                "bucket",
                limit,
                &clock,
                crate::GcraFallback::Local
            )
            .await
            .unwrap()
            .decision(),
        crate::GcraDecision::Allowed { remaining: 0 }
    );
}

/// Review regression (rounds 2 and 4): outage, recovery, outage. The local bucket spent in
/// the first outage is continued in the second, even after Redis answered for that very
/// name and the byte API read, wrote and deleted the same name in between.
#[tokio::test]
async fn gcra_local_bucket_survives_recovery_and_byte_calls_between_outages() {
    let (cache, redis, _) = cache_with_recorder();
    let limit = gcra_limit(Duration::from_mins(1), 1);
    let clock = manual_clock(GCRA_T0);
    redis.set_fail_operations(Faults::Injected);
    let first = cache
        .gcra_acquire(
            &crate::rate::limiter::tests::gcra_ready(crate::RedisEvictionPolicy::RequireNoEviction),
            "bucket",
            limit,
            &clock,
            crate::GcraFallback::Local,
        )
        .await
        .unwrap();
    assert!(first.is_allowed());
    assert_eq!(first.source(), crate::GcraSource::LocalFallback);
    // Recovery: Redis answers, for the bucket and for byte calls on the same name.
    redis.set_fail_operations(Faults::Cleared);
    close_fallback_circuit(&cache);
    let shared = cache
        .gcra_acquire(
            &crate::rate::limiter::tests::gcra_ready(crate::RedisEvictionPolicy::RequireNoEviction),
            "bucket",
            limit,
            &clock,
            crate::GcraFallback::Local,
        )
        .await
        .unwrap();
    assert_eq!(shared.source(), crate::GcraSource::Backend);
    assert_eq!(cache.get_bytes("bucket").await, None);
    cache.set_bytes("bucket", b"x".to_vec(), Some(60)).await;
    cache.delete("bucket").await;
    cache
        .invalidate_group(&crate::CacheGroup::new("bucket"))
        .await;
    // Second outage: the local bucket is still spent.
    redis.set_fail_operations(Faults::Injected);
    let second = cache
        .gcra_acquire(
            &crate::rate::limiter::tests::gcra_ready(crate::RedisEvictionPolicy::RequireNoEviction),
            "bucket",
            limit,
            &clock,
            crate::GcraFallback::Local,
        )
        .await
        .unwrap();
    assert_eq!(second.source(), crate::GcraSource::LocalFallback);
    assert_eq!(
        second.decision(),
        crate::GcraDecision::Limited {
            retry_after: Duration::from_mins(1)
        }
    );
}

/// A full fallback map refuses new buckets with a distinct decision, counted with the
/// fallback as its source.
#[tokio::test]
async fn gcra_full_fallback_map_refuses_and_counts() {
    let (cache, redis, recorder) = cache_with_recorder();
    let cache = RedisCacheInner {
        local: super::MemoryCache::local_fallback(60, cache.metrics.clone())
            .with_gcra_capacity(std::num::NonZeroUsize::MIN),
        ..cache
    };
    redis.set_fail_operations(Faults::Injected);
    let limit = gcra_limit(Duration::from_mins(1), 1);
    let clock = manual_clock(GCRA_T0);
    assert!(
        cache
            .gcra_acquire(
                &crate::rate::limiter::tests::gcra_ready(
                    crate::RedisEvictionPolicy::RequireNoEviction
                ),
                "a",
                limit,
                &clock,
                crate::GcraFallback::Local
            )
            .await
            .unwrap()
            .is_allowed()
    );
    assert_eq!(
        cache
            .gcra_acquire(
                &crate::rate::limiter::tests::gcra_ready(
                    crate::RedisEvictionPolicy::RequireNoEviction
                ),
                "b",
                limit,
                &clock,
                crate::GcraFallback::Local
            )
            .await
            .unwrap()
            .decision(),
        crate::GcraDecision::Refused {
            reason: crate::GcraRefusal::CapacityExhausted
        }
    );
    assert!(
        events(&recorder).contains(&crate::GcraEvent::CapacityExhausted {
            source: crate::GcraSource::LocalFallback
        })
    );
}

#[tokio::test]
async fn gcra_over_long_keys_are_refused_before_redis() {
    let (cache, redis, _) = cache_with_recorder();
    let limit = gcra_limit(Duration::from_secs(1), 1);
    let clock = manual_clock(GCRA_T0);
    assert!(
        cache
            .gcra_acquire(
                &crate::rate::limiter::tests::gcra_ready(
                    crate::RedisEvictionPolicy::RequireNoEviction
                ),
                &"k".repeat(512),
                limit,
                &clock,
                crate::GcraFallback::Refuse
            )
            .await
            .is_ok()
    );
    assert_eq!(
        cache
            .gcra_acquire(
                &crate::rate::limiter::tests::gcra_ready(
                    crate::RedisEvictionPolicy::RequireNoEviction
                ),
                &"k".repeat(513),
                limit,
                &clock,
                crate::GcraFallback::Refuse
            )
            .await,
        Err(crate::GcraError::InvalidKey { len: 513, max: 512 })
    );
    assert_eq!(redis.gcra_call_count(), 1);
}

#[test]
fn gcra_bucket_keys_cannot_collide_with_byte_keys() {
    let key = super::gcra_redis_key("bucket");
    assert!(key.starts_with(super::GCRA_KEY_PREFIX));
    assert!(std::str::from_utf8(&key).is_err(), "no &str can equal it");
}

#[test]
fn gcra_replies_decode_only_well_formed_values() {
    use super::gcra_decision_from_reply as decode;
    assert_eq!(
        decode(Some((1, 0))),
        Ok(crate::GcraDecision::Allowed { remaining: 0 })
    );
    assert_eq!(
        decode(Some((0, 1))),
        Ok(crate::GcraDecision::Limited {
            retry_after: Duration::from_micros(1)
        })
    );
    assert_eq!(decode(Some((2, 0))), Err(crate::GcraError::ClockOutOfRange));
    for invalid in [
        None,
        Some((1, -1)),
        Some((1, i64::from(u32::MAX) + 1)),
        Some((0, 0)),
        Some((0, -5)),
        Some((3, 1)),
        Some((-1, 1)),
    ] {
        assert_eq!(
            decode(invalid),
            Err(crate::GcraError::CorruptState),
            "{invalid:?}"
        );
    }
}

/// The production arithmetic text run in a real Redis, with its time source swapped for a
/// fixed `now`, matches `gcra::step` exactly across boundaries: the Lua and the Rust
/// implementation are one algorithm. (The server-clock source itself is exercised by the
/// container tests.)
#[tokio::test]
async fn the_lua_arithmetic_matches_gcra_step_exactly() {
    const GCRA_TIME_FROM_ARGV: &str = "\nlocal now = tonumber(ARGV[3])\n";
    static SUITE: std::sync::OnceLock<aster_forge_test::suite::TestContainerSuite> =
        std::sync::OnceLock::new();
    let suite =
        SUITE.get_or_init(|| aster_forge_test::suite::TestContainerSuite::new("asterforge-cache"));
    let container = aster_forge_test::redis::RedisTestContainer::start(suite).await;
    let client = redis::Client::open(container.url()).unwrap();
    let mut conn = client.get_multiplexed_async_connection().await.unwrap();
    let script = redis::Script::new(&format!("{GCRA_TIME_FROM_ARGV}{}", super::GCRA_BODY));
    // The same body, plus what it wrote, read in the same execution. A local `redis` shadows
    // the global one so the body's `PEXPIREAT` is recorded rather than applied: the fixed
    // `now` here is not Redis's real time, and an absolute deadline in the past would delete
    // the key before it could be compared.
    let observed = redis::Script::new(&format!(
        "local server = redis\n\
             local expire_at = -1\n\
             local redis = setmetatable({{call = function(command, ...)\n\
                 if command == 'PEXPIREAT' then expire_at = tonumber(select(2, ...)) return 1 end\n\
                 return server.call(command, ...)\n\
             end}}, {{__index = server}})\n\
             {GCRA_TIME_FROM_ARGV}local reply = (function(){}end)()\n\
             local after = server.call('GET', KEYS[1]) or ''\n\
             if not reply then return {{-1, 0, after, expire_at}} end\n\
             return {{reply[1], reply[2], after, expire_at}}",
        super::GCRA_BODY
    ));
    let run = format!("lua-diff:{}", std::process::id());

    let periods = [1_u64, 7, 1_000, 1_000_000, 86_400_000_000];
    let bursts = [1_u32, 2, 5, 47];
    let nows = [
        0_u64,
        1,
        GCRA_T0,
        crate::rate::gcra::MAX_GCRA_NOW_MICROS - 1,
        crate::rate::gcra::MAX_GCRA_NOW_MICROS,
    ];
    let mut cases = 0;
    for period in periods {
        for burst in bursts {
            let limit = gcra_limit(Duration::from_micros(period), burst);
            let span = period * u64::from(burst);
            for now in nows {
                let mut stored = vec![None, Some(0), Some(now)];
                for offset in [1, period - 1, period, period + 1, span - 1, span, span + 1] {
                    stored.push(now.checked_sub(offset));
                    stored.push(now.checked_add(offset));
                }
                stored.push(Some(crate::rate::gcra::MAX_GCRA_TAT_MICROS));
                for stored in stored {
                    check_lua_case(
                        &observed,
                        &mut conn,
                        &format!("{run}:{cases}"),
                        limit,
                        now,
                        stored,
                    )
                    .await;
                    cases += 1;
                }
            }
        }
    }
    // Review regression (round 5): the widest span at the top of the range, twice on one
    // bucket. The second attempt is limited, not "corrupt".
    let widest = crate::GcraLimit::new(crate::MAX_GCRA_SPAN, std::num::NonZeroU32::MIN).unwrap();
    let top = crate::rate::gcra::MAX_GCRA_NOW_MICROS;
    let first = crate::rate::gcra::step(None, top, widest).unwrap().new_tat;
    for stored in [None, first] {
        check_lua_case(
            &observed,
            &mut conn,
            &format!("{run}:top-{stored:?}"),
            widest,
            top,
            stored,
        )
        .await;
    }
    // A clock out of range.
    let key = format!("{run}:late");
    let reply: Option<(i64, i64)> = script
        .key(&key)
        .arg(1_000)
        .arg(1)
        .arg(crate::rate::gcra::MAX_GCRA_NOW_MICROS + 1)
        .invoke_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(reply, Some((2, 0)));
    let before_epoch: Option<(i64, i64)> = script
        .key(&key)
        .arg(1_000)
        .arg(1)
        .arg(-1)
        .invoke_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(before_epoch, Some((2, 0)));
    // 5 periods × 4 bursts × 5 times × 18 stored values.
    assert_eq!(cases, 1_800);
}

/// One case of [`the_lua_arithmetic_matches_gcra_step_exactly`]: plant `stored`, run the
/// script at `now`, and compare its reply and the value it left (read inside the same
/// execution) with `gcra::step`.
async fn check_lua_case(
    script: &redis::Script,
    conn: &mut redis::aio::MultiplexedConnection,
    key: &str,
    limit: crate::GcraLimit,
    now: u64,
    stored: Option<u64>,
) {
    if let Some(tat) = stored {
        redis::cmd("SET")
            .arg(key)
            .arg(tat.to_string())
            .query_async::<()>(conn)
            .await
            .unwrap();
    }
    let (kind, value, after, expire_at): (i64, i64, String, i64) = script
        .key(key)
        .arg(limit.period_micros())
        .arg(limit.burst().get())
        .arg(now)
        .invoke_async(conn)
        .await
        .unwrap();
    let reply = (kind != -1).then_some((kind, value));
    let after = (!after.is_empty()).then_some(after);
    let context = format!("{limit:?}, now {now}, stored {stored:?}");
    match crate::rate::gcra::step(stored, now, limit) {
        None => {
            assert_eq!(reply, None, "{context}");
            assert_eq!(after, stored.map(|tat| tat.to_string()), "{context}");
            assert_eq!(expire_at, -1, "{context}: nothing written, no expiry set");
        }
        Some(crate::rate::gcra::GcraStep {
            decision: crate::GcraDecision::Allowed { remaining },
            new_tat: Some(new_tat),
        }) => {
            assert_eq!(reply, Some((1, i64::from(remaining))), "{context}");
            assert_eq!(after, Some(new_tat.to_string()), "{context}");
            // Review regression (remote round 1): an absolute deadline, from the TAT alone.
            assert_eq!(
                expire_at,
                i64::try_from(new_tat.div_ceil(1_000) + 1).unwrap(),
                "{context}"
            );
        }
        Some(crate::rate::gcra::GcraStep {
            decision: crate::GcraDecision::Limited { retry_after },
            new_tat: None,
        }) => {
            assert_eq!(
                reply,
                Some((0, i64::try_from(retry_after.as_micros()).unwrap())),
                "{context}"
            );
            assert_eq!(after, stored.map(|tat| tat.to_string()), "{context}");
            assert_eq!(expire_at, -1, "{context}: nothing written, no expiry set");
        }
        Some(other) => panic!("inconsistent step {other:?}"),
    }
    redis::cmd("DEL")
        .arg(key)
        .query_async::<()>(conn)
        .await
        .unwrap();
}
