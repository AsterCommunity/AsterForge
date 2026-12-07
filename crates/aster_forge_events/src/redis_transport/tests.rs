use std::error::Error as _;

use super::{RedisEventBus, RedisEventBusError};

/// With a Redis TLS backend a `rediss://` bus opens (it connects lazily); without one it fails
/// at construction with the shared error naming the features. `redis-rustls` (a default feature)
/// always compiles one; in a workspace build another crate may too, so the test probes
/// `aster_forge_redis`'s client builder (#386).
#[test]
fn a_tls_endpoint_opens_only_with_a_redis_tls_backend() {
    let endpoint = "rediss://cache.example:6380";
    let compiled =
        aster_forge_redis::client(&aster_forge_redis::RedisEndpoint::Url(endpoint.into())).is_ok();
    if cfg!(feature = "redis-rustls") {
        assert!(compiled, "redis-rustls compiles a Redis TLS backend");
    }
    let result = RedisEventBus::from_url(endpoint, "aster.events");
    if compiled {
        result.expect("a Redis TLS backend is compiled in");
        return;
    }
    let Err(error) = result else {
        panic!("rediss:// without a TLS backend must be refused");
    };
    let RedisEventBusError::Open(aster_forge_redis::RedisClientError::Tls(missing)) = &error else {
        panic!("{error:?}");
    };
    assert_eq!(missing.krate, "aster_forge_redis");
}

#[test]
fn rejects_empty_topics() {
    assert!(matches!(
        RedisEventBus::from_url("redis://127.0.0.1", "  "),
        Err(RedisEventBusError::EmptyTopic)
    ));
}

#[test]
fn credentialed_bus_accepts_reserved_password_characters() {
    let bus = RedisEventBus::from_credentials(
        "redis://cache.example:6379/2?protocol=resp3",
        None,
        Some("#[]{}^+=*@:/?%\u{5bc6}\u{7801}"),
        "aster.events",
    )
    .unwrap();

    assert_eq!(bus.topic(), "aster.events");
}

#[test]
fn credentialed_bus_rejects_conflicting_userinfo_without_secret_leak() {
    let raw_password = "raw#event-secret";
    let result = RedisEventBus::from_credentials(
        "redis://existing@cache.example:6379/0",
        Some("replacement"),
        Some(raw_password),
        "aster.events",
    );
    let Err(error) = result else {
        panic!("conflicting Redis credentials should be rejected");
    };

    assert!(matches!(
        error,
        RedisEventBusError::Open(aster_forge_redis::RedisClientError::InvalidEndpoint(_))
    ));
    assert_eq!(
        error.to_string(),
        "the Redis event endpoint could not be opened"
    );
    let client = error
        .source()
        .and_then(|source| source.downcast_ref::<aster_forge_redis::RedisClientError>())
        .expect("the client error is the source");
    let rule = client.source().expect("the refused rule").to_string();
    assert!(rule.contains("must not include userinfo"), "{rule}");
    let text = format!("{error} {error:?} {rule}");
    assert!(!text.contains(raw_password), "{text}");
}

/// A closed port: publishing and subscribing fail with the driver error as a typed source that
/// says Redis is unavailable, and no text in the chain shows the password.
#[tokio::test]
async fn an_unreachable_redis_is_a_typed_unavailable_driver_error() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    drop(listener);
    let bus = RedisEventBus::from_credentials(
        &format!("redis://127.0.0.1:{port}/0"),
        None,
        Some("hunter2"),
        "aster.events",
    )
    .expect("a valid endpoint");

    let publish = bus.publish("payload").await.expect_err("nothing listens");
    let Err(subscribe) = bus.subscribe().await else {
        panic!("nothing listens on port {port}");
    };
    assert!(
        matches!(publish, RedisEventBusError::Publish(_)),
        "{publish:?}"
    );
    assert!(
        matches!(subscribe, RedisEventBusError::Subscribe(_)),
        "{subscribe:?}"
    );
    for error in [publish, subscribe] {
        let driver = error
            .source()
            .and_then(|source| source.downcast_ref::<aster_forge_redis::RedisDriverError>())
            .expect("the driver error is the source");
        assert!(driver.is_unavailable(), "{driver:?}");
        let text = format!("{error} {error:?} {driver}");
        assert!(!text.contains("hunter2"), "{text}");
    }
}
