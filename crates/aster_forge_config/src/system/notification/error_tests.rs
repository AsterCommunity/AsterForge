//! The notification error chain: typed sources, nothing secret in any link.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::{ConfigChangeNotifier, InMemoryConfigNotifier};
#[cfg(feature = "redis-pubsub")]
use aster_forge_utils::url::CredentialedUrl;

/// With a Redis TLS backend a `rediss://` config sync endpoint is accepted; without one it
/// fails at construction naming the features to enable. `redis-rustls` (a default feature)
/// always compiles one; in a workspace build another crate may too, so the test probes
/// `aster_forge_redis`'s client builder (#386).
#[cfg(feature = "redis-pubsub")]
#[test]
fn a_tls_redis_endpoint_is_accepted_only_with_a_redis_tls_backend() {
    let endpoint = "rediss://cache.example:6380";
    let compiled = aster_forge_redis::client(
        &CredentialedUrl::Url(endpoint.into()),
        "config_sync.endpoint",
    )
    .is_ok();
    if cfg!(feature = "redis-rustls") {
        assert!(compiled, "redis-rustls compiles a Redis TLS backend");
    }
    let result = crate::system::RedisConfigChangeNotifier::open(
        &CredentialedUrl::from(endpoint),
        "config_sync.endpoint",
        aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.test.config_reload"),
    );
    if compiled {
        result.expect("a Redis TLS backend is compiled in");
        return;
    }
    let Err(error) = result else {
        panic!("rediss:// without a TLS backend must be refused");
    };
    assert!(
        matches!(
            &error,
            crate::ConfigCoreError::Notification(crate::ConfigNotificationError::Redis(
                aster_forge_events::RedisEventBusError::Open(
                    aster_forge_redis::RedisClientError::Tls(_)
                )
            ))
        ),
        "{error:?}"
    );
    let message = error_chain(&error);
    for needle in [
        "requires TLS",
        "`rediss://`",
        "`rustls-aws-lc-rs`",
        "`native-tls`",
        "aster_forge_redis",
    ] {
        assert!(message.contains(needle), "{message}");
    }
}

/// A rejected Redis URL never reaches the error text: only the missing-TLS hint is appended
/// from the source chain, and redis-rs quotes configuration values in its details.
#[cfg(feature = "redis-pubsub")]
#[test]
fn a_rejected_redis_url_stays_out_of_the_error() {
    let Err(error) = crate::system::RedisConfigChangeNotifier::open(
        &CredentialedUrl::from("redis://cache.example/?protocol=leaked-value"),
        "config_sync.endpoint",
        aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.test.config_reload"),
    ) else {
        panic!("an invalid protocol must be refused");
    };
    let text = format!("{} {error:?}", error_chain(&error));
    assert!(!text.contains("leaked-value"), "{text}");
}

/// The whole source chain as one line, the way a chain-rendering logger prints it.
#[cfg(feature = "redis-pubsub")]
fn error_chain(error: &crate::ConfigCoreError) -> String {
    let mut text = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(next) = source {
        text.push_str(": ");
        text.push_str(&next.to_string());
        source = next.source();
    }
    text
}

/// A Redis failure reaches `ConfigCoreError` as a typed source: the event-bus error, then the
/// driver error, which says Redis is unavailable and shows neither the URL nor the password.
#[cfg(feature = "redis-pubsub")]
#[tokio::test]
async fn an_unreachable_redis_keeps_typed_sources_without_the_password() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let notifier = crate::system::RedisConfigChangeNotifier::open(
        &CredentialedUrl::Credentials {
            base_url: format!("redis://127.0.0.1:{port}/0"),
            username: None,
            password: Some("hunter2".to_owned()),
        },
        "config_sync.endpoint",
        aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.test.config_reload"),
    )
    .unwrap();
    let Err(error) = notifier.subscribe().await else {
        panic!("nothing listens on port {port}");
    };
    assert_eq!(error.to_string(), "config notification failed");
    let source = std::error::Error::source(&error)
        .and_then(|source| source.downcast_ref::<crate::ConfigNotificationError>())
        .expect("the notification error is the source");
    let crate::ConfigNotificationError::Redis(aster_forge_events::RedisEventBusError::Subscribe(
        driver,
    )) = source
    else {
        panic!("{source:?}");
    };
    assert!(driver.is_unavailable(), "{driver:?}");
    assert!(
        source.is_unavailable(),
        "the typed source says Redis is unavailable"
    );
    let chain = format!("{} {error:?}", error_chain(&error));
    assert!(!chain.contains("hunter2"), "{chain}");
    assert!(chain.contains("redis driver error (kind Io)"), "{chain}");
}

/// The closed in-memory channel is the typed `ChannelClosed` source, not a driver error.
#[tokio::test]
async fn a_closed_in_memory_channel_is_the_typed_source() {
    let notifier = InMemoryConfigNotifier::new(1);
    let mut subscription = notifier.subscribe().await.unwrap();
    drop(notifier);
    let error = subscription.recv().await.expect_err("every sender is gone");
    assert_eq!(error.to_string(), "config notification failed");
    let source = std::error::Error::source(&error)
        .and_then(|source| source.downcast_ref::<crate::ConfigNotificationError>())
        .expect("the notification error is the source");
    assert!(matches!(
        source,
        crate::ConfigNotificationError::ChannelClosed
    ));
    assert!(!source.is_unavailable());
    assert!(
        !crate::ConfigNotificationError::ChannelLagged { skipped: 3 }.is_unavailable(),
        "a lagged in-memory channel is not an unavailable Redis"
    );
}

/// Config-sync settings are refused with the setting's name and the rule, never its value. A
/// backend other than exactly `"disabled"` or `"redis"` is refused when the configuration is
/// read, naming the two; the removed spellings `""` and `"none"` are refused too (#613).
#[test]
fn config_sync_settings_are_refused_by_name_and_rule() {
    use crate::{
        ConfigCoreError, ValidatableConfig,
        system::{ConfigSyncBackend, ConfigSyncConfig},
    };

    for backend in ["secret-broker", "none", "", "Redis", " redis"] {
        let error =
            serde_json::from_str::<ConfigSyncConfig>(&format!(r#"{{"backend":"{backend}"}}"#))
                .expect_err(backend)
                .to_string();
        assert!(
            error.contains(r#"config_sync.backend must be "disabled" or "redis""#),
            "{backend:?}: {error}"
        );
        assert!(!error.contains("secret"), "{error}");
    }
    for (text, backend) in [
        ("disabled", ConfigSyncBackend::Disabled),
        ("redis", ConfigSyncBackend::Redis),
    ] {
        let config: ConfigSyncConfig =
            serde_json::from_str(&format!(r#"{{"backend":"{text}"}}"#)).expect(text);
        assert_eq!(config.backend, backend);
        assert_eq!(backend.as_str(), text);
    }
    let default: ConfigSyncConfig = serde_json::from_str("{}").expect("all defaults");
    assert_eq!(default.backend, ConfigSyncBackend::Disabled);
    assert!(!default.enabled());

    let redis = ConfigSyncConfig {
        backend: ConfigSyncBackend::Redis,
        ..ConfigSyncConfig::default()
    };
    assert!(redis.enabled());
    let error = redis.validate().unwrap_err();
    assert!(matches!(error, ConfigCoreError::InvalidSetting { .. }));
    #[cfg(feature = "redis-pubsub")]
    assert_eq!(
        error.to_string(),
        "config_sync.endpoint is required when the backend is redis"
    );
    #[cfg(not(feature = "redis-pubsub"))]
    assert_eq!(
        error.to_string(),
        "config_sync.backend requires the redis-pubsub feature"
    );
}

/// A malformed reload message never shows the broker payload's values: the JSON error is
/// redacted down to its category and position.
#[test]
fn a_malformed_reload_message_never_shows_its_values() {
    use std::error::Error as _;

    use crate::{ConfigCoreError, system::ConfigReloadMessage};

    const CANARY: &str = "SECRET-payload-canary";
    let error = ConfigReloadMessage::decode(&format!(r#"{{"keys": "{CANARY}"}}"#))
        .expect_err("keys is a list");
    let ConfigCoreError::Json(source) = &error else {
        panic!("expected a JSON error, got {error:?}");
    };
    let mut texts = vec![error.to_string(), format!("{error:?}")];
    let mut cause = error.source();
    while let Some(link) = cause {
        texts.push(link.to_string());
        texts.push(format!("{link:?}"));
        cause = link.source();
    }
    for text in &texts {
        assert!(!text.contains(CANARY), "{text}");
    }
    assert!(
        texts[2].starts_with("JSON decoding failed ("),
        "{}",
        texts[2]
    );
    assert!(source.serde_error().to_string().contains(CANARY));
}
