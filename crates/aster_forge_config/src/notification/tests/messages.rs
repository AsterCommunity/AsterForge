//! Notifiers, reload messages and the config sync configuration and runtime.

use super::*;

#[tokio::test]
async fn in_memory_notifier_publish_without_subscribers_is_ok() {
    let notifier = InMemoryConfigNotifier::default();

    // broadcast::Sender::send fails only when no receivers exist. Single-process
    // deployments may run no subscription worker, and a change that already
    // succeeded must not report failure just because nobody is listening.
    notifier
        .publish_reload(ConfigReloadMessage::new(
            "aster_test",
            "runtime-a",
            ["feature_enabled"],
            ConfigNotificationSource::Api,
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
            "aster_test",
            "runtime-a",
            ["b", "a", "a"],
            ConfigNotificationSource::Api,
        ))
        .await
        .unwrap();

    let event = subscription.recv().await.unwrap();
    let ConfigChangeEvent::Reload(message) = event;
    assert_eq!(message.namespace, "aster_test");
    assert_eq!(message.origin_runtime_id, "runtime-a");
    assert_eq!(message.keys, vec!["a".to_string(), "b".to_string()]);
}

#[test]
fn reload_message_round_trips_json() {
    let message = ConfigReloadMessage::new(
        "aster_test",
        "runtime-a",
        ["feature_enabled"],
        ConfigNotificationSource::Cli,
    );

    let encoded = message.encode().unwrap();
    let decoded = ConfigReloadMessage::decode(&encoded).unwrap();

    assert_eq!(decoded, message);
}

#[test]
fn transport_payload_decode_surfaces_malformed_messages() {
    let message = ConfigReloadMessage::new(
        "aster_test",
        "runtime-a",
        ["feature_enabled"],
        ConfigNotificationSource::Cli,
    );
    let encoded = message.encode().unwrap();
    let event = decode_config_reload_transport_payload(&encoded).unwrap();
    assert_eq!(event.reload_message(), &message);

    assert!(decode_config_reload_transport_payload("{not-json").is_err());
}

#[test]
fn config_sync_config_defaults_to_disabled_generic_topic() {
    let config = ConfigSyncConfig::default();

    assert!(!config.enabled());
    assert_eq!(config.backend, CONFIG_SYNC_BACKEND_DISABLED);
    assert_eq!(config.endpoint, ConfigSyncEndpoint::default());
    assert_eq!(config.topic, "aster.config_reload");
}

#[test]
fn config_sync_config_deserializes_structured_credentials_and_redacts_debug() {
    let raw_username = "sync-user@example.com";
    let raw_password = "sync#[]{}^+=*@:/?%secret";
    let config: ConfigSyncConfig = serde_json::from_str(&format!(
        r#"{{"backend":"redis","endpoint":{{"base_url":"redis://cache.example/0","username":"{raw_username}","password":"{raw_password}"}},"topic":"aster.config_reload"}}"#,
    ))
    .unwrap();

    assert_eq!(
        config.endpoint,
        ConfigSyncEndpoint::credentials(
            "redis://cache.example/0",
            Some(raw_username.to_string()),
            Some(raw_password.to_string()),
        )
    );
    let debug = format!("{config:?}");
    assert!(!debug.contains(raw_username));
    assert!(!debug.contains(raw_password));
    assert!(debug.contains("ConfigSyncEndpoint::Credentials(<redacted>)"));

    let serialized = serde_json::to_string(&config).unwrap();
    assert!(serialized.contains("redis://cache.example/0"));
    assert!(!serialized.contains(raw_username));
    assert!(!serialized.contains(raw_password));
    assert!(!serialized.contains("sync%23%5B%5D"));
}

#[test]
fn config_sync_runtime_holds_namespace_runtime_id_and_notifier() {
    let disabled = ConfigSyncRuntime::disabled_with_runtime_id("aster_test", "runtime-a");
    assert_eq!(disabled.namespace(), "aster_test");
    assert_eq!(disabled.runtime_id(), "runtime-a");
    assert!(!disabled.enabled());
    assert!(disabled.notifier().is_none());

    let notifier: SharedConfigChangeNotifier = Arc::new(InMemoryConfigNotifier::default());
    let enabled = ConfigSyncRuntime::new("aster_test", "runtime-b", notifier);
    assert_eq!(enabled.namespace(), "aster_test");
    assert_eq!(enabled.runtime_id(), "runtime-b");
    assert!(enabled.enabled());
    assert!(enabled.notifier().is_some());
    assert_eq!(
        enabled.worker_config(),
        ConfigReloadWorkerConfig::new("aster_test", "runtime-b")
    );
}

#[test]
fn config_sync_runtime_builds_disabled_defaults() {
    let runtime = build_config_sync_runtime(&ConfigSyncConfig::default(), "aster_test").unwrap();

    assert!(!runtime.enabled());
    assert_eq!(runtime.namespace(), "aster_test");
    assert!(runtime.runtime_id().starts_with("runtime-"));
    assert_eq!(
        default_config_sync_topic("aster_test"),
        "aster_test.config_reload"
    );
}

#[test]
fn config_sync_runtime_can_use_explicit_runtime_id() {
    let runtime = build_config_sync_runtime_with_runtime_id(
        &ConfigSyncConfig::default(),
        "aster_test",
        "runtime-explicit",
    )
    .unwrap();

    assert!(!runtime.enabled());
    assert_eq!(runtime.namespace(), "aster_test");
    assert_eq!(runtime.runtime_id(), "runtime-explicit");
}
