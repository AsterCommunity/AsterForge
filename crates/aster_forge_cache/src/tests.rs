#![cfg_attr(
    feature = "redis",
    expect(
        clippy::let_underscore_must_use,
        reason = "test code: a panic fails the test"
    )
)]
#[cfg(feature = "memory")]
use super::CacheBackendFailurePolicy;
use super::{CacheConfig, CacheError};
use aster_forge_utils::url::CredentialedUrl;

#[test]
fn counters_parse_only_canonical_non_negative_decimals_up_to_i64_max() {
    use super::{MAX_COUNTER_VALUE, parse_counter};
    assert_eq!(MAX_COUNTER_VALUE, u64::try_from(i64::MAX).unwrap());
    for (bytes, expected) in [
        (b"0".as_slice(), Some(0)),
        (b"1", Some(1)),
        (b"42", Some(42)),
        (b"9223372036854775807", Some(MAX_COUNTER_VALUE)),
        (b"9223372036854775808", None),
        (b"18446744073709551615", None),
        (b"99999999999999999999999", None),
        (b"", None),
        (b"00", None),
        (b"007", None),
        (b"-1", None),
        (b"+1", None),
        (b" 1", None),
        (b"1 ", None),
        (b"1.0", None),
        (b"1e3", None),
        (b"\xd9\xa3", None),
    ] {
        assert_eq!(parse_counter(bytes), expected, "{bytes:?}");
    }
    for value in [0_u64, 1, 9, 10, 99, 100, 12_345, MAX_COUNTER_VALUE - 1] {
        assert_eq!(parse_counter(value.to_string().as_bytes()), Some(value));
    }
}

#[test]
fn cache_config_default_uses_memory_backend() {
    let config = CacheConfig::default();

    assert_eq!(config.backend, "memory");
    assert_eq!(config.endpoint, CredentialedUrl::default());
    assert_eq!(config.default_ttl, 3600);
}

#[test]
fn cache_config_deserializes_missing_fields_with_defaults() {
    let config: CacheConfig =
        serde_json::from_str("{}").expect("empty cache config should use field defaults");

    assert_eq!(config, CacheConfig::default());
}

#[test]
fn cache_config_deserializes_endpoint_field() {
    let config: CacheConfig = serde_json::from_str(
        r#"{"backend":"redis","endpoint":"redis://127.0.0.1/","default_ttl":30}"#,
    )
    .expect("cache config should accept the endpoint field");

    assert_eq!(config.backend, "redis");
    assert_eq!(config.endpoint, CredentialedUrl::from("redis://127.0.0.1/"));
    assert_eq!(config.default_ttl, 30);
}

#[test]
fn cache_config_accepts_legacy_redis_url_alias() {
    let config: CacheConfig = serde_json::from_str(
        r#"{"backend":"redis","redis_url":"redis://127.0.0.1/","default_ttl":30}"#,
    )
    .expect("cache config should accept legacy redis_url config files");

    assert_eq!(config.backend, "redis");
    assert_eq!(config.endpoint, CredentialedUrl::from("redis://127.0.0.1/"));
    assert_eq!(config.default_ttl, 30);
}

/// A misspelled key is refused instead of silently ignored (the same strictness as the
/// logging configuration), and the error names the key it refused.
#[test]
fn cache_config_rejects_unknown_fields() {
    let error = serde_json::from_str::<CacheConfig>(
        r#"{"backend":"redis","endpoint":"redis://127.0.0.1/","default_tll":60}"#,
    )
    .expect_err("a misspelled key should be refused");
    let rendered = error.to_string();
    assert!(
        rendered.contains("default_tll"),
        "the error should name the refused key: {rendered}"
    );
}

#[test]
fn cache_backend_normalization_trims_and_folds_ascii_case() {
    for (backend, expected) in [
        (" memory ", "memory"),
        (" ReDiS ", "redis"),
        (" CUSTOM-BACKEND ", "custom-backend"),
        (" \n\t", ""),
    ] {
        let config = CacheConfig {
            backend: backend.to_string(),
            ..CacheConfig::default()
        };
        assert_eq!(config.normalized_backend(), expected);
    }
}

#[cfg(feature = "memory")]
#[tokio::test]
async fn create_cache_uses_normalized_memory_backend() {
    let cache = super::create_cache(
        &CacheConfig {
            backend: " MeMoRy ".to_string(),
            ..CacheConfig::default()
        },
        CacheBackendFailurePolicy::ReturnError,
        crate::CacheMetrics::disabled(),
    )
    .await
    .expect("a memory cache builds");

    assert_eq!(cache.backend_name(), "memory");
}

/// A recorder for the construction events, and a take of what it saw.
#[cfg(feature = "memory")]
fn counting_metrics() -> (
    impl Fn() -> crate::CacheMetrics,
    impl Fn() -> Vec<crate::CacheEvent>,
) {
    use crate::rate::gcra::tests::CountingRecorder;
    let recorder = std::sync::Arc::new(CountingRecorder::default());
    let metrics = {
        let recorder = recorder.clone();
        move || crate::CacheMetrics::new(recorder.clone())
    };
    let taken = move || std::mem::take(&mut *recorder.others.lock().unwrap());
    (metrics, taken)
}

#[cfg(feature = "redis")]
/// Whether `aster_forge_redis` was built with a TLS backend: `redis-rustls` (a default feature)
/// compiles one, and in a workspace build another crate may compile one too, so the tests probe
/// the client builder instead of this crate's features.
pub(crate) fn redis_tls_compiled() -> bool {
    match aster_forge_redis::client(
        &CredentialedUrl::Url("rediss://127.0.0.1:1".into()),
        "cache.endpoint",
    ) {
        Ok(_) => true,
        Err(aster_forge_redis::RedisClientError::Tls(_)) => false,
        Err(other) => panic!("{other:?}"),
    }
}

/// A `rediss://` URL of a plaintext server that answers every connection the way Redis answers a
/// TLS `ClientHello`: a protocol error line. rustls rejects that answer, so the connection fails
/// as a TLS rejection, not as an outage (#388).
#[cfg(feature = "redis")]
fn plaintext_redis_url() -> String {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut hello = [0; 512];
            let _ = stream.read(&mut hello);
            let _ = stream.write_all(b"-ERR Protocol error: invalid multibulk length\r\n");
        }
    });
    format!("rediss://localhost:{port}/")
}

/// A configuration that must be refused, and the error kind it must be refused with.
#[cfg(feature = "memory")]
struct RefusedConfig {
    case: &'static str,
    config: CacheConfig,
    expected: fn(&CacheError) -> bool,
}

#[cfg(feature = "memory")]
const fn refused(
    case: &'static str,
    config: CacheConfig,
    expected: fn(&CacheError) -> bool,
) -> RefusedConfig {
    RefusedConfig {
        case,
        config,
        expected,
    }
}

/// Every configuration error kind this build can produce, as a configuration.
#[cfg(feature = "memory")]
fn refused_configs() -> Vec<RefusedConfig> {
    let config = |backend: &str, endpoint: CredentialedUrl| CacheConfig {
        backend: backend.to_owned(),
        endpoint,
        default_ttl: 60,
    };
    let mut cases = vec![refused(
        "unknown backend",
        config("memcached", CredentialedUrl::default()),
        |error| {
            matches!(
                error,
                CacheError::InvalidConfiguration {
                    problem: super::CacheConfigProblem::UnknownBackend,
                    ..
                }
            )
        },
    )];
    #[cfg(not(feature = "redis"))]
    cases.push(refused(
        "backend not compiled",
        config("redis", CredentialedUrl::from("redis://127.0.0.1:1")),
        |error| {
            matches!(
                error,
                CacheError::InvalidConfiguration {
                    problem: super::CacheConfigProblem::BackendNotCompiled { feature: "redis" },
                    ..
                }
            )
        },
    ));
    #[cfg(feature = "redis")]
    {
        use aster_forge_redis::RedisClientError;
        cases.push(refused(
            "invalid URL",
            config("redis", CredentialedUrl::from("not a redis url")),
            |error| {
                matches!(
                    error,
                    CacheError::RedisClient(RedisClientError::InvalidUrl(_))
                )
            },
        ));
        cases.push(refused(
            "invalid endpoint",
            config(
                "redis",
                CredentialedUrl::Credentials {
                    base_url: "redis://user@127.0.0.1:1/0".into(),
                    username: None,
                    password: Some("secret".to_owned()),
                },
            ),
            |error| {
                matches!(
                    error,
                    CacheError::RedisClient(RedisClientError::InvalidEndpoint(_))
                )
            },
        ));
        if redis_tls_compiled() {
            cases.push(refused(
                "plaintext server behind rediss://",
                config("redis", CredentialedUrl::from(plaintext_redis_url())),
                |error| {
                    matches!(
                        error,
                        CacheError::RedisClient(RedisClientError::Connect(driver))
                            if !driver.is_unavailable()
                    )
                },
            ));
        } else {
            cases.push(refused(
                "TLS not compiled",
                config("redis", CredentialedUrl::from("rediss://127.0.0.1:1")),
                |error| matches!(error, CacheError::RedisClient(RedisClientError::Tls(_))),
            ));
        }
    }
    cases
}

/// A configuration error fails the same way on every start, so `FallbackToMemory` returns it
/// like `ReturnError` and builds nothing (#388): one case per configuration error kind this
/// build can produce.
#[cfg(feature = "memory")]
#[tokio::test]
async fn fallback_to_memory_returns_every_configuration_error() {
    let cases = refused_configs();
    let (metrics, taken) = counting_metrics();
    for RefusedConfig {
        case,
        config,
        expected,
    } in cases
    {
        for policy in [
            CacheBackendFailurePolicy::FallbackToMemory,
            CacheBackendFailurePolicy::ReturnError,
        ] {
            let Err(error) = super::create_cache(&config, policy, metrics()).await else {
                panic!("{case} under {policy:?} must be returned");
            };
            assert!(expected(&error), "{case} under {policy:?}: {error:?}");
            assert!(!error.is_unavailable(), "{case}: {error:?}");
        }
        assert_eq!(taken(), [], "{case}: nothing fell back");
    }
}

/// An unreachable Redis is the one case `FallbackToMemory` covers: it builds the Redis cache
/// on its local fallback (shared scope, health degraded), counted once; `ReturnError` returns the
/// connection error and counts nothing.
#[cfg(feature = "redis")]
#[tokio::test]
async fn fallback_to_memory_covers_an_unreachable_redis_only() {
    let unreachable = CacheConfig {
        backend: "redis".to_owned(),
        endpoint: CredentialedUrl::from("redis://127.0.0.1:1"),
        default_ttl: 60,
    };
    let (metrics, taken) = counting_metrics();

    let cache = super::create_cache(
        &unreachable,
        CacheBackendFailurePolicy::FallbackToMemory,
        metrics(),
    )
    .await
    .expect("an unreachable Redis falls back");
    assert_eq!(cache.backend_name(), "redis");
    assert_eq!(cache.scope(), crate::CacheScope::Shared);
    assert_eq!(taken(), [crate::CacheEvent::StartedOnLocalFallback]);
    // The fallback serves meanwhile.
    cache.set_bytes("k", b"v".to_vec(), None).await;
    assert_eq!(cache.get_bytes("k").await.as_deref(), Some(&b"v"[..]));
    assert!(matches!(
        cache.health_check().await,
        Err(CacheError::RedisFallbackMode { .. })
    ));

    let Err(error) = super::create_cache(
        &unreachable,
        CacheBackendFailurePolicy::ReturnError,
        metrics(),
    )
    .await
    else {
        panic!("nothing listens on port 1");
    };
    let CacheError::RedisClient(aster_forge_redis::RedisClientError::Connect(driver)) = &error
    else {
        panic!("{error:?}");
    };
    assert!(driver.is_unavailable(), "{error:?}");
    assert!(error.is_unavailable());
    assert_eq!(taken(), []);

    let memory = CacheConfig::default();
    let _ = super::create_cache(
        &memory,
        CacheBackendFailurePolicy::FallbackToMemory,
        metrics(),
    )
    .await
    .expect("a memory cache builds");
    assert_eq!(taken(), [], "a configured memory cache is no fallback");
}

/// Every `CacheError` variant is classified: availability failures only where Redis is
/// unreachable or waiting can help.
#[test]
fn cache_errors_classify_unavailability_by_kind() {
    assert!(
        !CacheError::InvalidConfiguration {
            field: "backend",
            problem: super::CacheConfigProblem::UnknownBackend,
        }
        .is_unavailable()
    );
    assert!(CacheError::RedisFallbackMode { remaining_ms: 25 }.is_unavailable());
    assert!(CacheError::RedisHealthCheckTimeout { timeout_ms: 250 }.is_unavailable());
    // Redis answered: GCRA's failed checks are no outage.
    assert!(
        !CacheError::GcraChecksFailed(crate::GcraStartupError::RedisVersionUnknown {
            required: "5.0"
        })
        .is_unavailable()
    );
    #[cfg(feature = "redis")]
    {
        use aster_forge_redis::{RedisClientError, RedisDriverError};
        let io = || -> RedisDriverError {
            redis::RedisError::from(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))
                .into()
        };
        let auth = || -> RedisDriverError {
            redis::RedisError::from((redis::ErrorKind::AuthenticationFailed, "auth")).into()
        };
        assert!(CacheError::RedisClient(RedisClientError::Connect(io())).is_unavailable());
        assert!(!CacheError::RedisClient(RedisClientError::Connect(auth())).is_unavailable());
        assert!(CacheError::RedisHealthCheck(io()).is_unavailable());
        assert!(!CacheError::RedisHealthCheck(auth()).is_unavailable());
        let Err(invalid_url) = aster_forge_redis::client(
            &CredentialedUrl::Url("not a redis url".to_owned()),
            "cache.endpoint",
        ) else {
            panic!("not a URL");
        };
        assert!(!CacheError::RedisClient(invalid_url).is_unavailable());
    }
}

#[cfg(feature = "memory")]
#[tokio::test]
async fn explicit_error_policy_rejects_unknown_backend() {
    let Err(error) = super::create_cache(
        &CacheConfig {
            backend: "unknown".to_string(),
            ..CacheConfig::default()
        },
        CacheBackendFailurePolicy::ReturnError,
        crate::CacheMetrics::disabled(),
    )
    .await
    else {
        panic!("unknown backend should be returned to explicit callers");
    };

    assert!(
        matches!(
            error,
            CacheError::InvalidConfiguration {
                field: "backend",
                problem: super::CacheConfigProblem::UnknownBackend,
            }
        ),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "invalid cache configuration: backend names an unknown backend"
    );
}

/// `redis` in a build without the feature names the feature, not an unknown backend.
#[cfg(all(feature = "memory", not(feature = "redis")))]
#[tokio::test]
async fn a_redis_backend_without_the_feature_names_the_feature() {
    let Err(error) = super::create_cache(
        &CacheConfig {
            backend: " Redis ".to_string(),
            ..CacheConfig::default()
        },
        CacheBackendFailurePolicy::ReturnError,
        crate::CacheMetrics::disabled(),
    )
    .await
    else {
        panic!("redis without the feature must be refused");
    };
    assert!(
        matches!(
            error,
            CacheError::InvalidConfiguration {
                field: "backend",
                problem: super::CacheConfigProblem::BackendNotCompiled { feature: "redis" },
            }
        ),
        "{error:?}"
    );
}

#[cfg(feature = "redis")]
#[tokio::test]
async fn explicit_error_policy_returns_redis_construction_error() {
    let Err(error) = super::create_cache(
        &CacheConfig {
            backend: "redis".to_string(),
            endpoint: "not a redis url".into(),
            default_ttl: 60,
        },
        CacheBackendFailurePolicy::ReturnError,
        crate::CacheMetrics::disabled(),
    )
    .await
    else {
        panic!("invalid Redis endpoint should be returned to explicit callers");
    };

    assert!(
        matches!(
            error,
            CacheError::RedisClient(aster_forge_redis::RedisClientError::InvalidUrl(_))
        ),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "redis cache endpoint could not be opened"
    );
    let source = std::error::Error::source(&error)
        .and_then(|source| source.downcast_ref::<aster_forge_redis::RedisClientError>())
        .expect("the client error is the source");
    assert!(matches!(
        source,
        aster_forge_redis::RedisClientError::InvalidUrl(_)
    ));
}

/// `endpoint_host` is the host alone: no credentials, port, path or query.
#[cfg(feature = "redis")]
#[test]
fn redis_endpoint_host_is_the_host_alone() {
    for (url, host) in [
        (
            "redis://user:secret@example.com:6379/0",
            Some("example.com"),
        ),
        (
            "rediss://cache.internal:6380/1?timeout=1",
            Some("cache.internal"),
        ),
        ("redis://:pass@[::1]:6379", Some("[::1]")),
        ("redis://cache.internal", Some("cache.internal")),
        ("not-a-url", None),
        ("redis:///0", None),
        ("redis+unix:///run/redis.sock", None),
        // An unencoded `/` in the username ends the authority: the parser's "host" is part of
        // the username, so no host is logged at all.
        ("redis://us/er:secret@cache.internal:6379/0", None),
        ("redis://user:se#cret@cache.internal", None),
    ] {
        assert_eq!(
            super::redis_endpoint_host(&CredentialedUrl::from(url)).as_deref(),
            host,
            "{url}"
        );
    }
    let credentials = CredentialedUrl::Credentials {
        base_url: "redis://cache.example/0".into(),
        username: Some("user".to_owned()),
        password: Some("secret".to_owned()),
    };
    assert_eq!(
        super::redis_endpoint_host(&credentials).as_deref(),
        Some("cache.example")
    );
}

#[test]
fn cache_config_deserializes_structured_credentials_and_redacts_debug() {
    let raw_username = "cache-user@example.com";
    let raw_password = "cache#[]{}^+=*@:/?%secret";
    let config: CacheConfig = serde_json::from_str(&format!(
        r#"{{"backend":"redis","endpoint":{{"base_url":"redis://cache.example/0","username":"{raw_username}","password":"{raw_password}"}}}}"#,
    ))
    .unwrap();

    assert_eq!(
        config.endpoint,
        CredentialedUrl::Credentials {
            base_url: "redis://cache.example/0".into(),
            username: Some(raw_username.to_string()),
            password: Some(raw_password.to_string())
        }
    );
    let debug = format!("{config:?}");
    assert!(!debug.contains(raw_username));
    assert!(!debug.contains(raw_password));
    assert!(debug.contains("CredentialedUrl::Credentials(<redacted>)"));

    let serialized = serde_json::to_string(&config).unwrap();
    assert!(serialized.contains("redis://cache.example/0"));
    assert!(!serialized.contains(raw_username));
    assert!(!serialized.contains(raw_password));
    assert!(!serialized.contains("cache%23%5B%5D"));
}

#[test]
fn cache_error_display_messages_are_stable() {
    assert_eq!(
        CacheError::InvalidConfiguration {
            field: "backend",
            problem: super::CacheConfigProblem::BackendNotCompiled { feature: "redis" },
        }
        .to_string(),
        "invalid cache configuration: backend names a backend this build lacks (enable the \
         `redis` feature)"
    );
    assert_eq!(
        CacheError::RedisFallbackMode { remaining_ms: 25 }.to_string(),
        "redis cache is in fallback mode for another 25ms"
    );
    assert_eq!(
        CacheError::RedisHealthCheckTimeout { timeout_ms: 250 }.to_string(),
        "redis cache health check timed out after 250ms"
    );
}

/// The health check keeps the driver error as a typed source whose text is only its kind,
/// even when Redis's reply quotes a key.
#[cfg(feature = "redis")]
#[test]
fn a_health_check_error_keeps_a_safe_driver_source() {
    let error = CacheError::RedisHealthCheck(
        redis::make_extension_error(
            "WRONGTYPE".to_owned(),
            Some("key user:alice@example.com".to_owned()),
        )
        .into(),
    );
    assert_eq!(error.to_string(), "redis cache health check failed");
    let source = std::error::Error::source(&error)
        .and_then(|source| source.downcast_ref::<aster_forge_redis::RedisDriverError>())
        .expect("the driver error is the source");
    assert!(!source.is_unavailable());
    let text = format!("{error} {error:?} {source}");
    assert!(!text.contains("alice"), "{text}");
}

/// A blank endpoint is a configuration error naming the key, for both the URL and the
/// base-URL form, and the Redis backend never starts with one: not even under
/// `FallbackToMemory`, which covers an unreachable Redis only (#626).
#[cfg(feature = "redis")]
#[tokio::test]
async fn a_blank_redis_endpoint_refuses_startup_naming_the_field() {
    use aster_forge_config::{ConfigCoreError, ValidatableConfig};
    for (endpoint, field) in [
        (CredentialedUrl::default(), "cache.endpoint"),
        (CredentialedUrl::from("  "), "cache.endpoint"),
        (
            CredentialedUrl::Credentials {
                base_url: " ".to_owned(),
                username: None,
                password: Some("secret".to_owned()),
            },
            "cache.endpoint.base_url",
        ),
    ] {
        let config = CacheConfig {
            backend: "redis".to_owned(),
            endpoint,
            default_ttl: 60,
        };
        let Err(ConfigCoreError::InvalidSetting { field: refused, .. }) = config.validate() else {
            panic!("{field}: a blank endpoint must not validate");
        };
        assert_eq!(refused, field);

        // `create_cache` refuses it too, when a product skips validation.
        let Err(error) = super::create_cache(
            &config,
            CacheBackendFailurePolicy::FallbackToMemory,
            crate::CacheMetrics::disabled(),
        )
        .await
        else {
            panic!("{field}: a blank endpoint must not start a cache");
        };
        assert!(!error.is_unavailable(), "{error:?}");
        let chain = std::iter::successors(Some(&error as &dyn std::error::Error), |error| {
            error.source()
        })
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ");
        assert!(chain.contains("cache.endpoint"), "{chain}");
        assert!(chain.contains("must not be empty"), "{chain}");
    }
}

/// A credential with an unencoded `#` makes the URL parser end the authority inside the
/// username, and redis-rs connects to that "host". The cache must not log that fragment as the
/// host: the startup line carries no part of the userinfo (#626).
#[cfg(feature = "redis")]
#[tokio::test]
async fn the_startup_log_carries_no_fragment_of_a_malformed_userinfo() {
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let config = CacheConfig {
        backend: "redis".to_owned(),
        endpoint: CredentialedUrl::from("redis://alicename#bobpart:hunter2@127.0.0.1:1/0"),
        default_ttl: 60,
    };
    let result = logs
        .capture_future(super::create_cache(
            &config,
            CacheBackendFailurePolicy::FallbackToMemory,
            crate::CacheMetrics::disabled(),
        ))
        .await;
    let text = logs.text();
    assert!(
        text.contains("cache backend selected"),
        "{:?} {text}",
        result.err()
    );
    for fragment in ["alicename", "bobpart", "hunter2"] {
        assert!(!text.contains(fragment), "{fragment} in {text}");
    }
}
