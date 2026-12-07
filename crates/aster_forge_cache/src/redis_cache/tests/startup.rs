use super::*;

/// An `INFO memory` reply with the given `maxmemory` and `maxmemory_policy` lines (`None`
/// leaves the line out), between the neighbouring fields a real reply has.
fn info_memory(maxmemory: Option<&str>, policy: Option<&str>) -> String {
    let maxmemory = maxmemory
        .map(|value| ["maxmemory:", value, "\r\nmaxmemory_human:0B\r\n"].concat())
        .unwrap_or_default();
    let policy = policy
        .map(|value| ["maxmemory_policy:", value, "\r\n"].concat())
        .unwrap_or_default();
    [
        "# Memory\r\nused_memory:1043280\r\nused_memory_human:1018.83K\r\n",
        &maxmemory,
        &policy,
        "allocator_frag_ratio:1.00\r\n",
    ]
    .concat()
}

/// `RequireNoEviction` accepts only a Redis that keeps keys until they expire, and refuses an
/// evicting or unreadable one with the setting it found.
#[test]
fn require_no_eviction_accepts_only_a_redis_that_does_not_evict() {
    use crate::RedisEvictionPolicy::RequireNoEviction;
    for (maxmemory, policy) in [
        ("0", "noeviction"),
        ("67108864", "noeviction"),
        ("0", "allkeys-lru"),
        ("0", "volatile-ttl"),
    ] {
        assert!(
            super::check_redis_eviction(
                &info_memory(Some(maxmemory), Some(policy)),
                RequireNoEviction
            )
            .is_ok(),
            "{maxmemory} {policy}"
        );
    }
    for policy in [
        "allkeys-lru",
        "volatile-lru",
        "allkeys-lfu",
        "volatile-lfu",
        "allkeys-random",
        "volatile-random",
        "volatile-ttl",
    ] {
        assert!(matches!(
            super::check_redis_eviction(
                &info_memory(Some("1"), Some(policy)),
                RequireNoEviction
            ),
            Err(crate::GcraStartupError::RedisEvictionUnsafe {
                maxmemory: 1,
                policy: ref found,
            }) if found == policy
        ));
    }
    let message = super::check_redis_eviction(
        &info_memory(Some("67108864"), Some("allkeys-lru")),
        RequireNoEviction,
    )
    .unwrap_err()
    .to_string();
    for needle in [
        "maxmemory 67108864",
        "maxmemory-policy allkeys-lru",
        "noeviction",
        "redis_eviction = \"accept_eviction_risk\"",
    ] {
        assert!(message.contains(needle), "{needle}: {message}");
    }
    for (info, missing) in [
        (info_memory(None, Some("noeviction")), "maxmemory"),
        (info_memory(Some(""), Some("noeviction")), "maxmemory"),
        (info_memory(Some("-1"), Some("noeviction")), "maxmemory"),
        (info_memory(Some("64mb"), Some("noeviction")), "maxmemory"),
        (info_memory(Some("0"), None), "maxmemory_policy"),
        (info_memory(Some("0"), Some("")), "maxmemory_policy"),
        (String::new(), "maxmemory"),
    ] {
        let refused = super::check_redis_eviction(&info, RequireNoEviction);
        assert!(
            matches!(
                refused,
                Err(crate::GcraStartupError::RedisEvictionUnknown { field }) if field == missing
            ),
            "{info:?}"
        );
        assert!(
            refused
                .unwrap_err()
                .to_string()
                .contains("redis_eviction = \"accept_eviction_risk\""),
        );
    }
}

/// `AcceptEvictionRisk` always starts; it warns once with the observed setting when Redis
/// may evict or the setting cannot be read, and stays quiet when Redis does not evict.
#[test]
fn accept_eviction_risk_starts_and_warns_with_the_observed_setting() {
    use crate::RedisEvictionPolicy::AcceptEvictionRisk;
    let warnings = |info: String| {
        let logs = aster_forge_logging::test_support::CapturedLogs::new();
        logs.capture(|| {
            assert!(super::check_redis_eviction(&info, AcceptEvictionRisk).is_ok());
        });
        logs.text()
            .lines()
            .filter(|line| line.contains("WARN"))
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let evicting = warnings(info_memory(Some("67108864"), Some("allkeys-lru")));
    assert_eq!(evicting.len(), 1, "{evicting:?}");
    assert!(evicting[0].contains("allkeys-lru"), "{evicting:?}");
    assert!(evicting[0].contains("67108864"), "{evicting:?}");
    let unreadable = warnings(info_memory(Some("0"), None));
    assert_eq!(unreadable.len(), 1, "{unreadable:?}");
    assert!(unreadable[0].contains("maxmemory_policy"), "{unreadable:?}");
    assert_eq!(
        warnings(info_memory(Some("0"), Some("allkeys-lru"))),
        Vec::<String>::new()
    );
    assert_eq!(
        warnings(info_memory(Some("67108864"), Some("noeviction"))),
        Vec::<String>::new()
    );
}

/// The whole startup check on the backend: version first, then eviction; every failure of
/// an `INFO` is classified (refused vs unavailable vs timed out), and only
/// `AcceptEvictionRisk` tolerates an unreadable `INFO memory`, with one warning.
#[tokio::test]
async fn gcra_startup_checks_classify_every_failure() {
    use crate::GcraStartupError as E;
    use crate::RedisEvictionPolicy::{AcceptEvictionRisk, RequireNoEviction};
    let check = async |scripts: &[(&'static str, FakeInfo)], eviction| {
        let (cache, redis) = cache_with_fake_redis(60);
        for (section, reply) in scripts {
            redis.script_info(section, reply.clone());
        }
        let logs = aster_forge_logging::test_support::CapturedLogs::new();
        let result = logs
            .capture_future(cache.check_gcra_support(eviction))
            .await;
        let warnings = logs
            .text()
            .lines()
            .filter(|line| line.contains("WARN"))
            .count();
        (result, warnings)
    };
    for eviction in [RequireNoEviction, AcceptEvictionRisk] {
        assert!(matches!(check(&[], eviction).await, (Ok(()), 0)));
        let old = [(
            "server",
            FakeInfo::Reply("redis_version:4.0.14\r\n".to_string()),
        )];
        assert!(matches!(
            check(&old, eviction).await.0,
            Err(E::RedisVersionUnsupported {
                ref found,
                required: "5.0"
            }) if found == "4.0.14"
        ));
        let Err(
            refused @ E::RedisCheckRefused {
                command: "INFO server",
                ..
            },
        ) = check(&[("server", FakeInfo::Denied)], eviction).await.0
        else {
            panic!("a refused INFO server refuses to start");
        };
        // Redis's reply stays behind the driver error: the chain names only its kind.
        let driver = std::error::Error::source(&refused)
            .and_then(|source| source.downcast_ref::<super::RedisDriverError>())
            .expect("the driver error is the source");
        assert_eq!(
            driver.kind(),
            redis::ErrorKind::Server(redis::ServerErrorKind::NoPerm)
        );
        assert!(driver.redis_error().to_string().contains("no permissions"));
        let text = format!("{refused} {refused:?} {driver}");
        assert!(!text.contains("no permissions"), "{text}");
        assert!(matches!(
            check(&[("server", FakeInfo::Dropped)], eviction).await.0,
            Err(E::RedisUnavailable {
                command: "INFO server",
                ref error,
            }) if error.is_unavailable()
        ));
        assert!(matches!(
            check(&[("server", FakeInfo::Hangs)], eviction).await.0,
            Err(E::RedisTimedOut {
                command: "INFO server",
                timeout_ms: 250,
            })
        ));
    }
    let evicting = [(
        "memory",
        FakeInfo::Reply(info_memory(Some("1"), Some("allkeys-lru"))),
    )];
    assert!(matches!(
        check(&evicting, RequireNoEviction).await.0,
        Err(E::RedisEvictionUnsafe { .. })
    ));
    assert!(matches!(
        check(&evicting, AcceptEvictionRisk).await,
        (Ok(()), 1)
    ));
    for failure in [FakeInfo::Denied, FakeInfo::Dropped, FakeInfo::Hangs] {
        let scripts = [("memory", failure)];
        assert!(matches!(
            check(&scripts, RequireNoEviction).await.0,
            Err(E::RedisCheckRefused {
                command: "INFO memory",
                ..
            } | E::RedisUnavailable {
                command: "INFO memory",
                ..
            } | E::RedisTimedOut {
                command: "INFO memory",
                ..
            })
        ));
        assert!(matches!(
            check(&scripts, AcceptEvictionRisk).await,
            (Ok(()), 1)
        ));
    }
}

/// Both sides of the Redis 5.0 boundary, read from `INFO server`.
#[test]
fn the_redis_version_is_checked_at_both_sides_of_five() {
    let info =
        |version: &str| format!("# Server\r\nredis_version:{version}\r\nredis_mode:standalone\r\n");
    for supported in ["5.0.0", "5.0.14", "6.2.6", "7.2.4", "10.0.0"] {
        assert!(
            super::check_redis_version(&info(supported)).is_ok(),
            "{supported}"
        );
    }
    for old in ["4.0.14", "4.9.9", "3.2.0"] {
        assert!(
            matches!(
                super::check_redis_version(&info(old)),
                Err(crate::GcraStartupError::RedisVersionUnsupported {
                    ref found,
                    required: "5.0"
                }) if found == old
            ),
            "{old}"
        );
    }
    for unknown in [
        "# Server\r\nredis_mode:standalone\r\n".to_string(),
        info(""),
        info("seven"),
        info("7"),
    ] {
        assert!(matches!(
            super::check_redis_version(&unknown),
            Err(crate::GcraStartupError::RedisVersionUnknown { required: "5.0" })
        ));
    }
    let message = super::check_redis_version(&info("4.0.14"))
        .unwrap_err()
        .to_string();
    assert!(
        message.contains("require Redis 5.0") && message.contains("4.0.14"),
        "{message}"
    );
}

/// `redis-rustls` (a default feature) compiles rustls into `aster_forge_redis`: a `rediss://`
/// cache gets past the client builder and fails only at the connection (nothing listens on port
/// 1). Sets `redis-tls-default` and `redis-tls-none` (#386).
#[cfg(feature = "redis-rustls")]
#[tokio::test]
async fn a_tls_endpoint_is_accepted_with_the_default_redis_tls_backend() {
    let endpoint = "rediss://127.0.0.1:1";
    aster_forge_redis::client(&aster_forge_redis::RedisEndpoint::Url(endpoint.into()))
        .expect("redis-rustls compiles a Redis TLS backend");
    let Err(error) = super::RedisCache::new(endpoint, 60, crate::CacheMetrics::disabled()).await
    else {
        panic!("nothing listens on port 1");
    };
    assert!(
        matches!(
            &error,
            crate::CacheError::RedisClient(aster_forge_redis::RedisClientError::Connect(_))
        ),
        "{error:?}"
    );
}

/// With `default-features = false` and no backend chosen on `aster_forge_redis`, a `rediss://`
/// cache fails at construction, before any connection, with the shared `TlsNotCompiled`.
#[cfg(not(feature = "redis-rustls"))]
#[tokio::test]
async fn a_tls_endpoint_without_a_redis_tls_backend_is_tls_not_compiled() {
    let Err(error) =
        super::RedisCache::new("rediss://127.0.0.1:1", 60, crate::CacheMetrics::disabled()).await
    else {
        panic!("rediss:// without a TLS backend must be refused");
    };
    let crate::CacheError::RedisClient(aster_forge_redis::RedisClientError::Tls(missing)) = &error
    else {
        panic!("{error:?}");
    };
    assert_eq!(missing.krate, "aster_forge_redis");
    assert!(missing.what.contains("rediss://"), "{missing:?}");
}
