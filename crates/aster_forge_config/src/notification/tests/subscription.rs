//! Publishing and the reload subscription with its namespace and origin filters.

use super::*;

#[tokio::test]
async fn disabled_config_sync_publish_is_noop() {
    let runtime = ConfigSyncRuntime::disabled_with_runtime_id(TEST_NAMESPACE, "runtime-a");

    runtime
        .publish_reload(["feature"], ConfigNotificationSource::Api)
        .await
        .unwrap();
}

#[tokio::test]
async fn disabled_config_sync_waits_for_shutdown_without_invoking_callbacks() {
    let runtime = ConfigSyncRuntime::disabled_with_runtime_id(TEST_NAMESPACE, "runtime-a");
    let shutdown = CancellationToken::new();
    let worker_shutdown = shutdown.clone();
    let reconciles = Arc::new(AtomicUsize::new(0));
    let reloads = Arc::new(AtomicUsize::new(0));
    let worker_reconciles = reconciles.clone();
    let worker_reloads = reloads.clone();

    let worker = tokio::spawn(async move {
        runtime
            .run_reload_subscription_with_reconcile(
                worker_shutdown,
                move || {
                    let worker_reconciles = worker_reconciles.clone();
                    async move {
                        worker_reconciles.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }
                },
                move |_| {
                    let worker_reloads = worker_reloads.clone();
                    async move {
                        worker_reloads.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }
                },
            )
            .await
    });

    tokio::task::yield_now().await;
    assert!(!worker.is_finished());
    assert_eq!(reconciles.load(Ordering::SeqCst), 0);
    assert_eq!(reloads.load(Ordering::SeqCst), 0);

    shutdown.cancel();
    timeout(Duration::from_millis(100), worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[test]
fn config_sync_topic_maps_to_redis_channel_shape() {
    assert_eq!(
        redis_channel_from_topic(
            &ConfigSyncConfig::default()
                .topic_for(&TEST_NAMESPACE)
                .unwrap()
        ),
        "com:astercosm:test:config_reload"
    );
    assert_eq!(
        redis_channel_from_topic(&ReverseDns::new("custom.config.reload")),
        "custom:config:reload"
    );
}

#[cfg(not(feature = "redis-pubsub"))]
#[test]
fn redis_config_sync_backend_requires_feature() {
    let result = build_config_sync_runtime(
        &ConfigSyncConfig {
            backend: CONFIG_SYNC_BACKEND_REDIS.to_string(),
            endpoint: "redis://127.0.0.1:6379/0".into(),
            ..ConfigSyncConfig::default()
        },
        TEST_NAMESPACE,
    );
    let Err(error) = result else {
        panic!("redis config sync without redis-pubsub feature should fail");
    };

    assert!(
        error
            .to_string()
            .contains("requires the redis-pubsub feature")
    );
}

#[tokio::test]
async fn config_sync_runtime_publishes_namespaced_reload_messages() {
    let notifier = Arc::new(InMemoryConfigNotifier::default());
    let mut subscription = notifier.subscribe().await.unwrap();
    let runtime = ConfigSyncRuntime::with_notifier_for_test(
        TEST_NAMESPACE,
        "runtime-a",
        notifier as SharedConfigChangeNotifier,
    );

    runtime
        .publish_reload(["b", "a", "a"], ConfigNotificationSource::Api)
        .await
        .unwrap();

    let message = subscription.recv().await.unwrap().reload_message().clone();
    assert_eq!(message.namespace, TEST_NAMESPACE);
    assert_eq!(message.origin_runtime_id, "runtime-a");
    assert_eq!(message.keys, vec!["a".to_string(), "b".to_string()]);
    assert_eq!(message.source, ConfigNotificationSource::Api);
}

#[tokio::test]
async fn config_sync_runtime_runs_reload_subscription_with_runtime_filter() {
    let notifier = Arc::new(InMemoryConfigNotifier::default());
    let runtime = ConfigSyncRuntime::with_notifier_for_test(
        TEST_NAMESPACE,
        "runtime-a",
        notifier.clone() as SharedConfigChangeNotifier,
    );
    let shutdown = CancellationToken::new();
    let observed = Arc::new(AtomicUsize::new(0));
    let observed_reload = observed.clone();
    let worker_shutdown = shutdown.clone();

    let worker = tokio::spawn(async move {
        runtime
            .run_reload_subscription(worker_shutdown, move |_| {
                let observed_reload = observed_reload.clone();
                async move {
                    observed_reload.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            })
            .await
            .unwrap();
    });
    wait_for_subscriber(&notifier).await;

    notifier
        .publish_reload(ConfigReloadMessage::new(
            OTHER_NAMESPACE,
            "runtime-b",
            ["ignored"],
            ConfigNotificationSource::Api,
        ))
        .await
        .unwrap();
    notifier
        .publish_reload(ConfigReloadMessage::new(
            TEST_NAMESPACE,
            "runtime-a",
            ["ignored"],
            ConfigNotificationSource::Api,
        ))
        .await
        .unwrap();
    notifier
        .publish_reload(ConfigReloadMessage::new(
            TEST_NAMESPACE,
            "runtime-b",
            ["accepted"],
            ConfigNotificationSource::Api,
        ))
        .await
        .unwrap();

    timeout(Duration::from_secs(1), async {
        while observed.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    shutdown.cancel();
    worker.await.unwrap();
}

#[tokio::test]
async fn reload_handler_filters_namespace_and_origin() {
    let config = ConfigReloadWorkerConfig::new(TEST_NAMESPACE, "runtime-a");
    let reloads = Arc::new(AtomicUsize::new(0));

    let decision = handle_config_reload_notification(
        &config,
        ConfigReloadMessage::new(
            OTHER_NAMESPACE,
            "runtime-b",
            ["feature"],
            ConfigNotificationSource::Api,
        ),
        |_| async {
            reloads.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    )
    .await
    .unwrap();
    assert_eq!(decision, ConfigReloadDecision::IgnoredNamespace);

    let decision = handle_config_reload_notification(
        &config,
        ConfigReloadMessage::new(
            TEST_NAMESPACE,
            "runtime-a",
            ["feature"],
            ConfigNotificationSource::Api,
        ),
        |_| async {
            reloads.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    )
    .await
    .unwrap();
    assert_eq!(decision, ConfigReloadDecision::IgnoredOrigin);

    let decision = handle_config_reload_notification(
        &config,
        ConfigReloadMessage::new(
            TEST_NAMESPACE,
            "runtime-b",
            ["feature"],
            ConfigNotificationSource::Api,
        ),
        |_| async {
            reloads.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    )
    .await
    .unwrap();
    assert_eq!(decision, ConfigReloadDecision::Reloaded);
    assert_eq!(reloads.load(Ordering::SeqCst), 1);
}
