use super::{RedisClientError, RedisEndpoint, TLS_COMPILED, client, tls_scheme};

fn url(value: &str) -> RedisEndpoint {
    RedisEndpoint::Url(value.to_owned())
}

#[test]
fn tls_is_compiled_exactly_with_a_backend_feature() {
    assert_eq!(
        TLS_COMPILED,
        cfg!(any(
            feature = "rustls-aws-lc-rs",
            feature = "rustls-ring",
            feature = "native-tls"
        ))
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
    let credentials = RedisEndpoint::Credentials {
        base_url: "redis://cache.example:6379/0".into(),
        username: Some("app".into()),
        password: Some("p@ss:word/".into()),
    };
    client(&credentials).expect("credentials");
    let password_only = RedisEndpoint::Credentials {
        base_url: "redis://cache.example:6379/0".into(),
        username: None,
        password: Some("secret".into()),
    };
    client(&password_only).expect("password only");
}

#[cfg(not(any(
    feature = "rustls-aws-lc-rs",
    feature = "rustls-ring",
    feature = "native-tls"
)))]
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
        for needle in [
            "`rustls-aws-lc-rs`",
            "`rustls-ring`",
            "`native-tls`",
            "aster_forge_redis",
        ] {
            assert!(source.contains(needle), "{source}");
        }
    }
    let credentials = RedisEndpoint::Credentials {
        base_url: "rediss://cache.example:6380".into(),
        username: Some("app".into()),
        password: Some("secret".into()),
    };
    let error = client(&credentials).expect_err("credentials over TLS");
    assert!(matches!(error, RedisClientError::Tls(_)), "{error:?}");
    assert!(!format!("{error} {error:?}").contains("secret"));
}

#[cfg(any(
    feature = "rustls-aws-lc-rs",
    feature = "rustls-ring",
    feature = "native-tls"
))]
#[test]
fn a_tls_endpoint_builds_with_a_backend() {
    client(&url("rediss://cache.example:6380")).expect("rediss");
    client(&url("valkeys://cache.example")).expect("valkeys");
}

/// Raw credentials reach redis-rs exactly, reserved characters and `%XX` sequences included.
#[test]
fn raw_credentials_reach_the_client_unchanged() {
    for raw in ["raw%2F#\u{5bc6}\u{7801}", "p@ss:word/?[]", "%", "100%25"] {
        let endpoint = RedisEndpoint::Credentials {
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
    let credentials = RedisEndpoint::Credentials {
        base_url: "redis://user@cache.example:6379".into(),
        username: Some("app".into()),
        password: Some("hunter2".into()),
    };
    let error = client(&credentials).expect_err("userinfo in the base URL");
    assert!(
        matches!(error, RedisClientError::InvalidEndpoint(_)),
        "{error:?}"
    );
    let message = error.to_string();
    assert!(
        !message.contains("hunter2") && !message.contains("cache.example"),
        "{message}"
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
