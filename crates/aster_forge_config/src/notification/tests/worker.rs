//! Notifications through the reload subscription, and its observer.

use super::*;

#[tokio::test]
async fn reload_worker_reloads_matching_remote_messages_until_cancelled() {
    let notifier = Arc::new(InMemoryConfigNotifier::default());
    let shutdown = CancellationToken::new();
    let reloads = Arc::new(AtomicUsize::new(0));
    let observed = reloads.clone();
    let worker_shutdown = shutdown.clone();
    let worker_notifier = notifier.clone();

    let worker = tokio::spawn(async move {
        runtime(worker_notifier, TEST_NAMESPACE, "node-a")
            .reload_subscription(
                quiet_check(),
                || async { Ok(()) },
                move |_| {
                    let observed = observed.clone();
                    async move {
                        observed.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }
                },
            )
            .run(worker_shutdown)
            .await
    });

    wait_for_subscriber(&notifier).await;

    notifier
        .publish_reload(ConfigReloadMessage::new(
            TEST_NAMESPACE,
            "node-a",
            ["local"],
            ConfigNotificationSource::Api,
        ))
        .await
        .unwrap();
    notifier
        .publish_reload(ConfigReloadMessage::new(
            OTHER_NAMESPACE,
            "node-b",
            ["foreign"],
            ConfigNotificationSource::Api,
        ))
        .await
        .unwrap();
    notifier
        .publish_reload(ConfigReloadMessage::new(
            TEST_NAMESPACE,
            "node-b",
            ["remote"],
            ConfigNotificationSource::Api,
        ))
        .await
        .unwrap();

    timeout(Duration::from_secs(1), async {
        while reloads.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    shutdown.cancel();
    worker.await.unwrap().unwrap();
    assert_eq!(reloads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn reload_worker_keeps_listening_after_reload_error() {
    let notifier = Arc::new(InMemoryConfigNotifier::default());
    let shutdown = CancellationToken::new();
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let worker_shutdown = shutdown.clone();
    let worker_notifier = notifier.clone();

    let worker = tokio::spawn(async move {
        runtime(worker_notifier, TEST_NAMESPACE, "node-a")
            .reload_subscription(
                quiet_check(),
                || async { Ok(()) },
                move |_| {
                    let observed = observed.clone();
                    async move {
                        let attempt = observed.fetch_add(1, Ordering::SeqCst);
                        if attempt == 0 {
                            Err(ConfigCoreError::store(std::io::Error::other(
                                "temporary reload failure",
                            )))
                        } else {
                            Ok(())
                        }
                    }
                },
            )
            .run(worker_shutdown)
            .await
    });

    wait_for_subscriber(&notifier).await;

    notifier
        .publish_reload(ConfigReloadMessage::new(
            TEST_NAMESPACE,
            "node-b",
            ["first"],
            ConfigNotificationSource::Api,
        ))
        .await
        .unwrap();
    notifier
        .publish_reload(ConfigReloadMessage::new(
            TEST_NAMESPACE,
            "node-c",
            ["second"],
            ConfigNotificationSource::Api,
        ))
        .await
        .unwrap();

    timeout(Duration::from_secs(1), async {
        while attempts.load(Ordering::SeqCst) != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    shutdown.cancel();
    worker.await.unwrap().unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn reload_worker_observes_decisions_and_reload_errors() {
    let notifier = Arc::new(InMemoryConfigNotifier::default());
    let shutdown = CancellationToken::new();
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed_attempts = attempts.clone();
    let observer = Arc::new(TestReloadObserver::default());
    let worker_observer = observer.clone();
    let worker_shutdown = shutdown.clone();
    let worker_notifier = notifier.clone();

    let worker = tokio::spawn(async move {
        runtime(worker_notifier, TEST_NAMESPACE, "node-a")
            .reload_subscription(
                quiet_check(),
                || async { Ok(()) },
                move |_| {
                    let observed_attempts = observed_attempts.clone();
                    async move {
                        let attempt = observed_attempts.fetch_add(1, Ordering::SeqCst);
                        if attempt == 0 {
                            Err(ConfigCoreError::store(std::io::Error::other(
                                "temporary reload failure",
                            )))
                        } else {
                            Ok(())
                        }
                    }
                },
            )
            .reload_observer(worker_observer.as_ref())
            .run(worker_shutdown)
            .await
    });

    wait_for_subscriber(&notifier).await;

    notifier
        .publish_reload(ConfigReloadMessage::new(
            OTHER_NAMESPACE,
            "node-b",
            ["foreign"],
            ConfigNotificationSource::Api,
        ))
        .await
        .unwrap();
    notifier
        .publish_reload(ConfigReloadMessage::new(
            TEST_NAMESPACE,
            "node-a",
            ["local"],
            ConfigNotificationSource::Api,
        ))
        .await
        .unwrap();
    notifier
        .publish_reload(ConfigReloadMessage::new(
            TEST_NAMESPACE,
            "node-b",
            ["first"],
            ConfigNotificationSource::Api,
        ))
        .await
        .unwrap();
    notifier
        .publish_reload(ConfigReloadMessage::new(
            TEST_NAMESPACE,
            "node-c",
            ["second", "third"],
            ConfigNotificationSource::Api,
        ))
        .await
        .unwrap();

    timeout(Duration::from_secs(1), async {
        while observer.snapshot().len() != 4 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    shutdown.cancel();
    worker.await.unwrap().unwrap();

    let observations = observer.snapshot();
    assert_eq!(observations.len(), 4);
    assert_eq!(
        observations[0].decision,
        ConfigReloadDecision::IgnoredNamespace
    );
    assert_eq!(observations[0].status, "ok");
    assert_eq!(observations[0].changed_keys, 1);
    assert_eq!(
        observations[1].decision,
        ConfigReloadDecision::IgnoredOrigin
    );
    assert_eq!(observations[1].status, "ok");
    assert_eq!(observations[2].decision, ConfigReloadDecision::Reloaded);
    assert_eq!(observations[2].status, "error");
    assert_eq!(observations[3].decision, ConfigReloadDecision::Reloaded);
    assert_eq!(observations[3].status, "ok");
    assert_eq!(observations[3].changed_keys, 2);
    assert!(observations.iter().all(|observation| {
        observation.source == "pubsub" && observation.duration_seconds >= 0.0
    }));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}
