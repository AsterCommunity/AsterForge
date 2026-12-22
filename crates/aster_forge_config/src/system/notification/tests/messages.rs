//! Notifiers, reload messages and the config sync configuration and runtime.

use super::*;
use aster_forge_utils::url::CredentialedUrl;

#[tokio::test]
async fn in_memory_notifier_publish_without_subscribers_is_ok() {
    let notifier = InMemoryConfigNotifier::default();

    // broadcast::Sender::send fails only when no receivers exist. Single-process
    // deployments may run no subscription worker, and a change that already
    // succeeded must not report failure just because nobody is listening.
    notifier
        .publish_reload(ConfigReloadMessage::new(
            TEST_NAMESPACE,
            rid("runtime-a"),
            ["feature_enabled"],
        ))
        .await
        .expect("publishing without subscribers must succeed");
}

#[tokio::test]
async fn in_memory_notifier_broadcasts_reload_messages() {
    let notifier = InMemoryConfigNotifier::default();
    let mut subscription = notifier.subscribe().await.unwrap();

    notifier
        .publish_reload(ConfigReloadMessage::new(
            TEST_NAMESPACE,
            rid("runtime-a"),
            ["b", "a", "a"],
        ))
        .await
        .unwrap();

    let message = subscription.recv().await.unwrap();
    assert_eq!(message.namespace, TEST_NAMESPACE);
    assert_eq!(message.origin_runtime_id, rid("runtime-a"));
    assert_eq!(message.keys, vec!["a".to_string(), "b".to_string()]);
}

#[test]
fn reload_message_round_trips_json() {
    let message = ConfigReloadMessage::new(TEST_NAMESPACE, rid("runtime-a"), ["feature_enabled"]);

    let encoded = message.encode().unwrap();
    let decoded = ConfigReloadMessage::decode(&encoded).unwrap();

    assert_eq!(decoded, message);
}

/// Decode bounds the payload before parsing: exactly at the bound parses, one byte over is
/// refused as its own typed error without quoting the payload, and a trailing space that JSON
/// would otherwise accept cannot slip past the bound.
#[test]
fn reload_message_decode_bounds_the_payload_before_parsing() {
    const CANARY: &str = "SECRET-reload-payload-canary";
    let base = ConfigReloadMessage::new(TEST_NAMESPACE, rid("runtime-a"), ["k"]);
    let encoded = base.encode().unwrap();
    let padding = MAX_RELOAD_MESSAGE_BYTES
        .saturating_sub(encoded.len())
        .saturating_add(1);
    let key = "a".repeat(padding);
    let at_limit = ConfigReloadMessage::new(TEST_NAMESPACE, rid("runtime-a"), [&key])
        .encode()
        .unwrap();
    assert_eq!(at_limit.len(), MAX_RELOAD_MESSAGE_BYTES);
    assert_eq!(ConfigReloadMessage::decode(&at_limit).unwrap().keys, [key]);

    let over = format!("{at_limit} ");
    assert_eq!(over.len(), MAX_RELOAD_MESSAGE_BYTES.saturating_add(1));
    let error = ConfigReloadMessage::decode(&over).unwrap_err();
    assert!(
        matches!(
            error,
            ConfigCoreError::ReloadMessageTooLarge { max_bytes }
                if max_bytes == MAX_RELOAD_MESSAGE_BYTES
        ),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        format!("config reload message is longer than {MAX_RELOAD_MESSAGE_BYTES} bytes")
    );
    let hostile = format!(
        "{{\"keys\":\"{CANARY}\"{}}}",
        " ".repeat(MAX_RELOAD_MESSAGE_BYTES)
    );
    let error = ConfigReloadMessage::decode(&hostile).unwrap_err();
    let chain = std::iter::successors(Some(&error as &dyn std::error::Error), |error| {
        error.source()
    })
    .map(|link| format!("{link:?} {link}"))
    .collect::<Vec<_>>()
    .join("\n");
    assert!(!chain.contains(CANARY), "{chain}");
}

#[test]
fn transport_payload_decode_surfaces_malformed_messages() {
    let message = ConfigReloadMessage::new(TEST_NAMESPACE, rid("runtime-a"), ["feature_enabled"]);
    let encoded = message.encode().unwrap();
    assert_eq!(ConfigReloadMessage::decode(&encoded).unwrap(), message);

    assert!(ConfigReloadMessage::decode("{not-json").is_err());
    let invalid_origin = encoded.replace(message.origin_runtime_id.as_str(), "runtime-old");
    assert!(
        ConfigReloadMessage::decode(&invalid_origin).is_err(),
        "the origin is a runtime id"
    );
}

/// Decoding validates the namespace: a payload from a release before typed namespaces
/// (`aster_drive`) fails to decode as a JSON data error, like any malformed payload, and neither
/// the error chain nor its `Debug` repeats the value (the codec error keeps serde's text, the rule
/// included, behind its never-log accessor). A valid reverse-DNS namespace decodes.
#[test]
fn transport_payload_decode_refuses_a_legacy_namespace() {
    let legacy = r#"{"namespace":"aster_drive","origin_runtime_id":"runtime-0123456789abcdef0123456789abcdef","keys":["site_name"],"source":"api"}"#;
    let error = ConfigReloadMessage::decode(legacy).unwrap_err();
    let mut chain = vec![error.to_string(), format!("{error:?}")];
    let mut cause = std::error::Error::source(&error);
    while let Some(link) = cause {
        chain.push(link.to_string());
        cause = link.source();
    }
    for text in &chain {
        assert!(!text.contains("aster_drive"), "{text}");
    }
    let ConfigCoreError::Json(json) = &error else {
        panic!("{error:?}");
    };
    assert_eq!(
        json.direction(),
        aster_forge_utils::json::JsonDirection::Decode
    );
    assert_eq!(json.category(), serde_json::error::Category::Data);
    let current = legacy.replace("aster_drive", "com.astercosm.drive");
    let message = ConfigReloadMessage::decode(&current).unwrap();
    assert_eq!(message.namespace.as_str(), "com.astercosm.drive");
}

#[test]
fn config_sync_config_defaults_to_disabled() {
    let config = ConfigSyncConfig::default();

    assert!(!config.enabled());
    assert_eq!(config.backend, ConfigSyncBackend::Disabled);
    assert_eq!(config.endpoint, CredentialedUrl::default());
}

#[test]
fn config_sync_config_deserializes_structured_credentials_and_redacts_debug() {
    let raw_username = "sync-user@example.com";
    let raw_password = "sync#[]{}^+=*@:/?%secret";
    let config: ConfigSyncConfig = serde_json::from_str(&format!(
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
    assert!(!serialized.contains("sync%23%5B%5D"));
}

#[test]
fn config_sync_runtime_holds_namespace_runtime_id_and_notifier() {
    let disabled = ConfigSyncRuntime::disabled(TEST_NAMESPACE, rid("runtime-a"));
    assert_eq!(disabled.namespace(), &TEST_NAMESPACE);
    assert_eq!(disabled.runtime_id(), &rid("runtime-a"));
    assert!(!disabled.enabled());
    assert!(disabled.notifier().is_none());

    let notifier: SharedConfigChangeNotifier = Arc::new(InMemoryConfigNotifier::default());
    let enabled = ConfigSyncRuntime::new(TEST_NAMESPACE, rid("runtime-b"), notifier);
    assert_eq!(enabled.namespace(), &TEST_NAMESPACE);
    assert_eq!(enabled.runtime_id(), &rid("runtime-b"));
    assert!(enabled.enabled());
    assert!(enabled.notifier().is_some());
    assert_eq!(
        enabled.worker_config(),
        ConfigReloadWorkerConfig {
            namespace: TEST_NAMESPACE,
            runtime_id: rid("runtime-b"),
        }
    );
}

/// The runtime keeps the process's runtime id it was built with.
#[test]
fn config_sync_runtime_builds_disabled_defaults() {
    let runtime = build_config_sync_runtime(
        &ConfigSyncConfig::default(),
        TEST_NAMESPACE,
        rid("runtime-explicit"),
    )
    .unwrap();

    assert!(!runtime.enabled());
    assert_eq!(runtime.namespace(), &TEST_NAMESPACE);
    assert_eq!(runtime.runtime_id(), &rid("runtime-explicit"));
}

/// `[config_sync].topic` was removed: a configuration that still sets it, whatever the value
/// (the old `aster.config_reload` default and `null` included), is refused when read, with the fix
/// (and the environment variable that may set it) in the message; without it the same
/// configuration reads.
#[test]
fn a_configured_topic_is_refused_with_the_fix() {
    for topic in [
        r#""aster.config_reload""#,
        r#""com.astercosm.drive.config_reload""#,
        r#""""#,
        "null",
    ] {
        let error = serde_json::from_str::<ConfigSyncConfig>(&format!(
            r#"{{"backend":"redis","endpoint":"redis://cache.example/2","topic":{topic}}}"#
        ))
        .unwrap_err()
        .to_string();
        assert!(
            error.contains(
                "remove [config_sync].topic from the configuration file and the environment \
                 (such as ASTER__CONFIG_SYNC__TOPIC): the reload channel is derived from the \
                 product namespace and the Redis database of config_sync.endpoint"
            ),
            "{topic}: {error}"
        );
    }
    let config: ConfigSyncConfig =
        serde_json::from_str(r#"{"backend":"redis","endpoint":"redis://cache.example/2"}"#)
            .expect("no topic");
    assert_eq!(
        config.endpoint,
        CredentialedUrl::from("redis://cache.example/2")
    );
}

/// The reload topic is `<namespace>.config_reload`: a namespace whose topic would pass 128 bytes
/// (115 bytes plus `.config_reload`) is the product-constant error `ReloadTopic`, not a setting
/// error; 114 builds.
#[test]
fn the_reload_topic_derives_from_the_namespace() {
    let namespace = |len: usize| {
        ReverseDns::parse(&format!("{}.{}", "a".repeat(63), "b".repeat(len - 64))).unwrap()
    };
    let redis = ConfigSyncConfig {
        backend: ConfigSyncBackend::Redis,
        endpoint: CredentialedUrl::from("redis://127.0.0.1:6379/0"),
    };
    let Err(error) = build_config_sync_runtime(&redis, namespace(115), rid("a")) else {
        panic!("a 129-byte reload topic must be refused");
    };
    assert!(
        matches!(&error, ConfigCoreError::ReloadTopic(_)),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "the product namespace is too long for its config reload topic"
    );
    if cfg!(feature = "redis-pubsub") {
        build_config_sync_runtime(&redis, namespace(114), rid("a"))
            .expect("a 128-byte reload topic");
    }
}

/// A Redis config sync without an endpoint (the default, whitespace, or a blank base URL) is a
/// configuration error naming the key, both when the configuration is validated and when the
/// runtime is built: it never starts (#626).
#[cfg(feature = "redis-pubsub")]
#[test]
fn a_blank_redis_endpoint_refuses_startup_naming_the_field() {
    use crate::ValidatableConfig;
    for (endpoint, field) in [
        (CredentialedUrl::default(), "config_sync.endpoint"),
        (CredentialedUrl::from(" "), "config_sync.endpoint"),
        (
            CredentialedUrl::Credentials {
                base_url: String::new(),
                username: None,
                password: Some("secret".to_owned()),
            },
            "config_sync.endpoint.base_url",
        ),
    ] {
        let config = ConfigSyncConfig {
            backend: ConfigSyncBackend::Redis,
            endpoint,
        };
        let error = config.validate().expect_err("validate");
        assert!(
            matches!(&error, ConfigCoreError::InvalidSetting { field: refused, .. } if *refused == field),
            "{field}: {error:?}"
        );
        // Building the runtime refuses it too: the endpoint's own check names the key.
        let error = build_config_sync_runtime(&config, TEST_NAMESPACE, rid("a"))
            .err()
            .expect("build refuses it");
        let chain = std::iter::successors(Some(&error as &dyn std::error::Error), |error| {
            error.source()
        })
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ");
        assert!(chain.contains("config_sync.endpoint"), "{chain}");
        assert!(chain.contains("must not be empty"), "{chain}");
        assert!(!chain.contains("secret"), "{chain}");
    }
}
