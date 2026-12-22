use std::error::Error as _;

use aster_forge_utils::reverse_dns::ReverseDns;

use super::{RedisEventBus, RedisEventBusError, dispatch_payload, redis_channel};
use aster_forge_logging::{FailureEdge, FailureRun};
use aster_forge_utils::url::CredentialedUrl;

const EVENTS: ReverseDns = ReverseDns::new("com.astercosm.test.events");

/// With a Redis TLS backend a `rediss://` bus opens (it connects lazily); without one it fails
/// at construction with the shared error naming the features. `redis-rustls` (a default feature)
/// always compiles one; in a workspace build another crate may too, so the test probes
/// `aster_forge_redis`'s client builder (#386).
#[test]
fn a_tls_endpoint_opens_only_with_a_redis_tls_backend() {
    let endpoint = "rediss://cache.example:6380";
    let compiled =
        aster_forge_redis::client(&CredentialedUrl::Url(endpoint.into()), "events.endpoint")
            .is_ok();
    if cfg!(feature = "redis-rustls") {
        assert!(compiled, "redis-rustls compiles a Redis TLS backend");
    }
    let result = RedisEventBus::open(&CredentialedUrl::from(endpoint), "events.endpoint", EVENTS);
    let outside = redis::Client::open(redis::ConnectionAddr::TcpTls {
        host: "cache.example".into(),
        port: 6380,
        insecure: false,
        tls_params: None,
    })
    .expect("redis-rs accepts an explicit TLS address");
    let from_client = RedisEventBus::from_client(outside, EVENTS);
    if compiled {
        result.expect("a Redis TLS backend is compiled in");
        from_client.expect("a Redis TLS backend is compiled in for from_client too");
        return;
    }
    for error in [result, from_client] {
        let Err(error) = error else {
            panic!("a TLS client without a Redis TLS backend must be refused");
        };
        let RedisEventBusError::Open(aster_forge_redis::RedisClientError::Tls(missing)) = &error
        else {
            panic!("{error:?}");
        };
        assert_eq!(missing.krate, "aster_forge_redis");
    }
}

/// The channel is the topic's segments joined by `:` and the endpoint's database: the same topic
/// on databases 0 and 2 are two channels, and the URL alone chooses (a URL without a path is
/// database 0).
#[test]
fn the_channel_is_scoped_by_the_endpoint_database() {
    assert_eq!(
        redis_channel(&ReverseDns::new("com.astercosm.drive.config_reload"), 2),
        "com:astercosm:drive:config_reload:db2"
    );
    for (url, channel) in [
        ("redis://127.0.0.1", "com:astercosm:test:events:db0"),
        ("redis://127.0.0.1/0", "com:astercosm:test:events:db0"),
        ("redis://127.0.0.1:6379/2", "com:astercosm:test:events:db2"),
        (
            "redis://127.0.0.1:6379/15",
            "com:astercosm:test:events:db15",
        ),
    ] {
        let bus = RedisEventBus::open(&CredentialedUrl::from(url), "events.endpoint", EVENTS)
            .expect("bus");
        assert_eq!(bus.channel(), channel, "{url}");
        assert_eq!(bus.topic(), &EVENTS);
    }
}

/// The other URL forms carry the database too: `valkey://` in the path, a Unix socket in `?db=`.
#[test]
fn the_channel_reads_the_database_of_every_url_form() {
    let mut forms = vec![
        ("valkey://127.0.0.1/4", "com:astercosm:test:events:db4"),
        ("valkey://127.0.0.1", "com:astercosm:test:events:db0"),
    ];
    if cfg!(unix) {
        forms.extend([
            (
                "unix:///run/redis.sock?db=3",
                "com:astercosm:test:events:db3",
            ),
            (
                "redis+unix:///run/redis.sock?db=5",
                "com:astercosm:test:events:db5",
            ),
            ("unix:///run/redis.sock", "com:astercosm:test:events:db0"),
        ]);
    }
    for (url, channel) in forms {
        let bus = RedisEventBus::open(&CredentialedUrl::from(url), "events.endpoint", EVENTS)
            .expect("bus");
        assert_eq!(bus.channel(), channel, "{url}");
    }
}

/// A negative database, which Redis refuses on every connection, is refused at construction.
#[test]
fn a_negative_database_is_refused_at_construction() {
    let mut urls = vec!["redis://127.0.0.1/-1"];
    if cfg!(unix) {
        urls.push("unix:///run/redis.sock?db=-2");
    }
    for url in urls {
        let Err(error) =
            RedisEventBus::open(&CredentialedUrl::from(url), "events.endpoint", EVENTS)
        else {
            panic!("{url} must be refused");
        };
        assert!(
            matches!(error, RedisEventBusError::NegativeDatabase),
            "{url}: {error:?}"
        );
        assert_eq!(
            error.to_string(),
            "the Redis event endpoint selects a negative database"
        );
    }
}

/// Distinct (topic, database) pairs give distinct channels, including topics that differ only
/// where one ends and the database begins.
#[test]
fn channels_are_injective() {
    let pairs = [
        (ReverseDns::new("com.example.a"), 1),
        (ReverseDns::new("com.example.a"), 11),
        (ReverseDns::new("com.example.a1"), 1),
        (ReverseDns::new("com.example.a.db1"), 0),
        (ReverseDns::new("com.example"), 1),
    ];
    let channels: std::collections::BTreeSet<String> = pairs
        .iter()
        .map(|(topic, database)| redis_channel(topic, *database))
        .collect();
    assert_eq!(channels.len(), pairs.len(), "{channels:?}");
}

#[test]
fn credentialed_bus_accepts_reserved_password_characters() {
    let bus = RedisEventBus::open(
        &CredentialedUrl::Credentials {
            base_url: "redis://cache.example:6379/2?protocol=resp3".to_owned(),
            username: None,
            password: Some("#[]{}^+=*@:/?%\u{5bc6}\u{7801}".to_owned()),
        },
        "events.endpoint",
        EVENTS,
    )
    .unwrap();

    assert_eq!(bus.topic(), &EVENTS);
    assert_eq!(bus.channel(), "com:astercosm:test:events:db2");
}

#[test]
fn credentialed_bus_rejects_conflicting_userinfo_without_secret_leak() {
    let raw_password = "raw#event-secret";
    let result = RedisEventBus::open(
        &CredentialedUrl::Credentials {
            base_url: "redis://existing@cache.example:6379/0".to_owned(),
            username: Some("replacement".to_owned()),
            password: Some(raw_password.to_owned()),
        },
        "events.endpoint",
        EVENTS,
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
    let bus = RedisEventBus::open(
        &CredentialedUrl::Credentials {
            base_url: format!("redis://127.0.0.1:{port}/0"),
            username: None,
            password: Some("hunter2".to_owned()),
        },
        "events.endpoint",
        EVENTS,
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

/// A blank endpoint (the configuration's default) never opens a bus: the error names the
/// configuration key the product passed (#626).
#[test]
fn a_blank_endpoint_is_refused_naming_the_field() {
    for blank in [CredentialedUrl::default(), CredentialedUrl::from(" ")] {
        let Err(error) = RedisEventBus::open(&blank, "events.endpoint", EVENTS) else {
            panic!("a blank endpoint must not open a bus");
        };
        let RedisEventBusError::Open(aster_forge_redis::RedisClientError::InvalidEndpoint(source)) =
            &error
        else {
            panic!("{error:?}");
        };
        assert!(source.to_string().contains("events.endpoint"), "{source}");
    }
}

/// A panicking payload handler future is isolated: the panic does not escape the dispatch,
/// the failure edge records its start once, and the next payload is still handled.
#[tokio::test]
async fn a_panicking_payload_handler_future_is_isolated() {
    let panics = FailureEdge::new();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut handler = {
        let seen = std::sync::Arc::clone(&seen);
        move |payload: String| {
            let seen = std::sync::Arc::clone(&seen);
            async move {
                if payload == "panic" {
                    panic!("handler future panicked");
                }
                seen.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(payload);
            }
        }
    };

    dispatch_payload(&mut handler, "panic".to_owned(), &panics).await;
    assert_eq!(panics.failed(), FailureRun::Continued);
    dispatch_payload(&mut handler, "after".to_owned(), &panics).await;
    assert_eq!(
        *seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec!["after".to_owned()]
    );
}

/// A panic raised while the handler call builds its future (synchronously in the closure body)
/// is inside the same boundary: the subscription keeps delivering.
#[tokio::test]
async fn a_panicking_handler_call_is_isolated() {
    let panics = FailureEdge::new();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut handler = {
        let seen = std::sync::Arc::clone(&seen);
        move |payload: String| {
            if payload == "build" {
                panic!("handler body panicked");
            }
            seen.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(payload);
            std::future::ready(())
        }
    };

    dispatch_payload(&mut handler, "build".to_owned(), &panics).await;
    dispatch_payload(&mut handler, "after".to_owned(), &panics).await;
    assert_eq!(
        *seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec!["after".to_owned()]
    );
}
