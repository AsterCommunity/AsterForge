use super::{RedisClientError, RedisDriverError, TLS_COMPILED, tls_scheme};
use aster_forge_utils::url::CredentialedUrl;

/// [`super::client`] for the test endpoint key.
fn client(endpoint: &CredentialedUrl) -> Result<redis::Client, RedisClientError> {
    super::client(endpoint, "redis.endpoint")
}

fn url(value: &str) -> CredentialedUrl {
    CredentialedUrl::Url(value.to_owned())
}

#[test]
fn tls_is_compiled_exactly_with_a_backend_feature() {
    assert_eq!(
        TLS_COMPILED,
        cfg!(any(feature = "rustls-aws-lc-rs", feature = "native-tls"))
    );
}

#[test]
fn plaintext_endpoints_build_with_or_without_a_tls_backend() {
    for value in [
        "redis://127.0.0.1:6379/0",
        "redis://cache.example:6380",
        "valkey://127.0.0.1",
    ] {
        client(&url(value)).expect(value);
    }
    let credentials = CredentialedUrl::Credentials {
        base_url: "redis://cache.example:6379/0".into(),
        username: Some("app".into()),
        password: Some("p@ss:word/".into()),
    };
    client(&credentials).expect("credentials");
    let password_only = CredentialedUrl::Credentials {
        base_url: "redis://cache.example:6379/0".into(),
        username: None,
        password: Some("secret".into()),
    };
    client(&password_only).expect("password only");
}

#[cfg(not(any(feature = "rustls-aws-lc-rs", feature = "native-tls")))]
#[test]
fn a_tls_endpoint_without_a_backend_is_the_shared_error_naming_the_features() {
    use std::error::Error as _;
    for (value, what) in [
        (
            "rediss://cache.example:6380",
            "a `rediss://` Redis endpoint",
        ),
        (
            "REDISS://cache.example:6380",
            "a `rediss://` Redis endpoint",
        ),
        ("valkeys://cache.example", "a `valkeys://` Redis endpoint"),
    ] {
        let error = client(&url(value)).expect_err(value);
        assert!(
            matches!(
                &error,
                RedisClientError::Tls(missing)
                    if missing.krate == "aster_forge_redis" && missing.what == what
            ),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "the Redis endpoint requires TLS, which this build lacks"
        );
        let source = error.source().expect("the shared error").to_string();
        for needle in ["`rustls-aws-lc-rs`", "`native-tls`", "aster_forge_redis"] {
            assert!(source.contains(needle), "{source}");
        }
    }
    let credentials = CredentialedUrl::Credentials {
        base_url: "rediss://cache.example:6380".into(),
        username: Some("app".into()),
        password: Some("secret".into()),
    };
    let error = client(&credentials).expect_err("credentials over TLS");
    assert!(matches!(error, RedisClientError::Tls(_)), "{error:?}");
    assert!(!format!("{error} {error:?}").contains("secret"));

    // A client built outside this crate gets the same fail-fast check. Build the TLS address
    // explicitly: redis-rs refuses its own URL parser for TLS schemes without its TLS feature.
    let outside = redis::Client::open(redis::ConnectionAddr::TcpTls {
        host: "cache.example".into(),
        port: 6380,
        insecure: false,
        tls_params: None,
    })
    .expect("redis-rs accepts an explicit TLS address");
    let error = super::validate_client_tls(&outside).expect_err("TLS address without backend");
    assert!(matches!(error, RedisClientError::Tls(_)), "{error:?}");
    let plaintext = redis::Client::open("redis://cache.example:6379").expect("plaintext URL");
    super::validate_client_tls(&plaintext).expect("plaintext client");
}

#[cfg(any(feature = "rustls-aws-lc-rs", feature = "native-tls"))]
#[test]
fn a_tls_endpoint_builds_with_a_backend() {
    let tls = client(&url("rediss://cache.example:6380")).expect("rediss");
    client(&url("valkeys://cache.example")).expect("valkeys");
    super::validate_client_tls(&tls).expect("TLS backend is compiled");
}

/// Raw credentials reach redis-rs exactly, reserved characters and `%XX` sequences included.
#[test]
fn raw_credentials_reach_the_client_unchanged() {
    for raw in ["raw%2F#\u{5bc6}\u{7801}", "p@ss:word/?[]", "%", "100%25"] {
        let endpoint = CredentialedUrl::Credentials {
            base_url: "redis://cache.example:6379/0".into(),
            username: Some(raw.into()),
            password: Some(raw.into()),
        };
        let client = client(&endpoint).expect(raw);
        let settings = client.get_connection_info().redis_settings();
        assert_eq!(settings.username(), Some(raw));
        assert_eq!(settings.password(), Some(raw));
    }
}

#[test]
fn tls_schemes_are_recognized_exactly() {
    let rediss = Some("a `rediss://` Redis endpoint");
    assert_eq!(tls_scheme("rediss://h"), rediss);
    assert_eq!(
        tls_scheme("Valkeys://h"),
        Some("a `valkeys://` Redis endpoint")
    );
    // The URL parser strips leading C0 controls and spaces, so detection must too.
    assert_eq!(tls_scheme(" \n\trediss://h"), rediss);
    for plain in [
        "redis://h",
        "redis+unix:///tmp/r.sock",
        "unix:///tmp/r.sock",
        "redissx://h",
        "no-scheme",
    ] {
        assert_eq!(tls_scheme(plain), None, "{plain}");
    }
}

#[test]
fn errors_and_debug_never_show_the_url_or_credentials() {
    use std::error::Error as _;
    let credentials = CredentialedUrl::Credentials {
        base_url: "redis://user@cache.example:6379".into(),
        username: Some("app".into()),
        password: Some("hunter2".into()),
    };
    let error = client(&credentials).expect_err("userinfo in the base URL");
    assert!(
        matches!(error, RedisClientError::InvalidEndpoint(_)),
        "{error:?}"
    );
    assert_eq!(error.to_string(), "invalid Redis endpoint");
    let source = error
        .source()
        .and_then(|source| source.downcast_ref::<aster_forge_utils::UtilsError>())
        .expect("the utils refusal is the source");
    assert!(
        source.to_string().contains("must not include userinfo"),
        "{source}"
    );
    let text = format!("{error} {error:?} {source}");
    assert!(
        !text.contains("hunter2") && !text.contains("cache.example"),
        "{text}"
    );
    for endpoint in [url("redis://app:hunter2@cache.example"), credentials] {
        let debug = format!("{endpoint:?}");
        assert!(
            !debug.contains("hunter2") && !debug.contains("cache.example"),
            "{debug}"
        );
    }
    let error = client(&url("not a url")).expect_err("garbage");
    assert!(
        matches!(error, RedisClientError::InvalidUrl(_)),
        "{error:?}"
    );
    assert_eq!(error.to_string(), "invalid Redis connection URL");
}

/// redis-rs quotes a rejected URL value in its own text; `InvalidUrl` keeps it behind
/// [`RedisDriverError`], whose text is only the kind.
#[test]
fn a_rejected_url_value_stays_out_of_the_error_chain() {
    use std::error::Error as _;
    let error = client(&url(
        "redis://app:hunter2@cache.example:6379/0?protocol=hunter2",
    ))
    .expect_err("an invalid protocol version");
    let RedisClientError::InvalidUrl(driver) = &error else {
        panic!("{error:?}");
    };
    assert!(driver.redis_error().to_string().contains("hunter2"));
    let source = error
        .source()
        .and_then(|source| source.downcast_ref::<RedisDriverError>())
        .expect("the driver error is the source");
    assert_eq!(source.kind(), redis::ErrorKind::InvalidClientConfig);
    assert!(source.source().is_none(), "the chain ends at the wrapper");
    let text = format!("{error} {error:?} {source}");
    assert!(
        !text.contains("hunter2") && !text.contains("cache.example"),
        "{text}"
    );
}

/// Building the manager connects nothing; a refused first connection fails the first command with
/// an unavailability the caller can check, and neither it nor `Connect` shows the credentials.
#[tokio::test]
async fn a_refused_first_connection_fails_the_first_command_as_unavailable() {
    use std::error::Error as _;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("address").port();
    drop(listener);
    let client = client(&CredentialedUrl::Credentials {
        base_url: format!("redis://127.0.0.1:{port}/0"),
        username: None,
        password: Some("hunter2".into()),
    })
    .expect("client");
    let policy = super::RedisConnectionPolicy {
        response_timeout: std::time::Duration::from_millis(200),
        connection_timeout: std::time::Duration::from_millis(200),
        reconnect_min_delay: std::time::Duration::from_millis(1),
        reconnect_max_delay: std::time::Duration::from_millis(1),
        reconnect_retries: 0,
    };
    // The manager connects on its first command; that command fails as the connection did.
    let mut manager = super::connection_manager(client, policy).expect("a lazy manager");
    let Err(failure) = redis::cmd("PING").query_async::<String>(&mut manager).await else {
        panic!("nothing listens on port {port}");
    };
    let driver = RedisDriverError::from(failure);
    assert!(driver.is_unavailable(), "{driver:?}");
    let error = RedisClientError::Connect(driver);
    assert!(
        error
            .source()
            .and_then(|source| source.downcast_ref::<RedisDriverError>())
            .is_some_and(RedisDriverError::is_unavailable)
    );
    assert!(!format!("{error} {error:?}").contains("hunter2"));
}

/// A blank endpoint (the configuration's default) never builds a client: the error names the
/// configuration key, so startup refuses it with something to fix (#626).
#[test]
fn a_blank_endpoint_is_refused_naming_the_field() {
    for blank in [CredentialedUrl::default(), url("  ")] {
        let error = super::client(&blank, "cache.endpoint").expect_err("blank");
        let RedisClientError::InvalidEndpoint(source) = &error else {
            panic!("{error:?}");
        };
        assert!(source.to_string().contains("cache.endpoint"), "{source}");
        assert!(source.to_string().contains("must not be empty"), "{source}");
    }
}
