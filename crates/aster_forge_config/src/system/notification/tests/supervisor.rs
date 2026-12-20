//! The reload supervisor: subscribe failures, reconnects, backoff and shutdown.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::*;

#[tokio::test]
async fn reload_supervisor_recovers_from_initial_subscribe_failures_and_reconciles() {
    let (sender, _) = broadcast::channel(8);
    let notifier = Arc::new(ScriptedConfigNotifier::new([
        SubscribeStep::Fail,
        SubscribeStep::Channel(sender.clone()),
    ]));
    let shutdown = CancellationToken::new();
    let reconciles = Arc::new(AtomicUsize::new(0));
    let observer = Arc::new(PanickingFirstObserver {
        calls: AtomicUsize::new(0),
        observations: Mutex::new(Vec::new()),
    });
    let worker_notifier = notifier.clone();
    let worker_shutdown = shutdown.clone();
    let worker_reconciles = reconciles.clone();
    let worker_observer = observer.clone();

    let worker = tokio::spawn(async move {
        let mut reconcile = move || {
            let worker_reconciles = worker_reconciles.clone();
            async move {
                worker_reconciles.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        };
        let mut reload = |_| async { Ok(()) };
        with_policy(
            &runtime(worker_notifier, TEST_NAMESPACE, "node-a"),
            quiet_check(),
            &mut reconcile,
            &mut reload,
            zero_reconnect_policy(),
        )
        .connection_observer(worker_observer.as_ref())
        .run(worker_shutdown)
        .await
    });

    timeout(Duration::from_secs(1), async {
        while reconciles.load(Ordering::SeqCst) != 1 || notifier.subscribe_attempts() != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let observations = observer.snapshot();
    let states = observations
        .iter()
        .map(|observation| observation.state)
        .collect::<Vec<_>>();
    assert_eq!(
        states,
        vec![
            EventConnectionState::Disconnected,
            EventConnectionState::Reconnecting,
            EventConnectionState::Recovered,
        ]
    );
    assert_eq!(
        observations
            .iter()
            .map(|observation| observation.reconnect_attempt)
            .collect::<Vec<_>>(),
        vec![1, 1, 1]
    );
    assert!(
        observations
            .iter()
            .all(|observation| observation.backoff.is_zero())
    );

    shutdown.cancel();
    worker.await.unwrap().unwrap();
    drop(sender);
}

#[tokio::test]
async fn reload_supervisor_subscribes_before_reconcile_to_close_startup_race() {
    let notifier = Arc::new(InMemoryConfigNotifier::default());
    let shutdown = CancellationToken::new();
    let worker_shutdown = shutdown.clone();
    let worker_notifier = notifier.clone();
    let reloads = Arc::new(AtomicUsize::new(0));
    let worker_reloads = reloads.clone();

    let worker = tokio::spawn(async move {
        let reconcile_notifier = worker_notifier.clone();
        let mut reconcile = move || {
            let reconcile_notifier = reconcile_notifier.clone();
            async move {
                reconcile_notifier
                    .publish_reload(ConfigReloadMessage::new(
                        TEST_NAMESPACE,
                        rid("node-b"),
                        ["during_reconcile"],
                    ))
                    .await
            }
        };
        let mut reload = move |_| {
            let worker_reloads = worker_reloads.clone();
            async move {
                worker_reloads.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        };
        with_policy(
            &runtime(worker_notifier, TEST_NAMESPACE, "node-a"),
            quiet_check(),
            &mut reconcile,
            &mut reload,
            zero_reconnect_policy(),
        )
        .run(worker_shutdown)
        .await
    });

    timeout(Duration::from_secs(1), async {
        while reloads.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    shutdown.cancel();
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn lagged_subscription_reconnects_and_reconciles_without_reload_observation() {
    let (first_sender, _) = broadcast::channel(1);
    let (second_sender, _) = broadcast::channel(1);
    let notifier = Arc::new(ScriptedConfigNotifier::new([
        SubscribeStep::Channel(first_sender.clone()),
        SubscribeStep::Channel(second_sender.clone()),
    ]));
    let shutdown = CancellationToken::new();
    let worker_shutdown = shutdown.clone();
    let worker_notifier = notifier.clone();
    let reconciles = Arc::new(AtomicUsize::new(0));
    let worker_reconciles = reconciles.clone();
    let reload_observer = Arc::new(TestReloadObserver::default());
    let worker_reload_observer = reload_observer.clone();

    let worker = tokio::spawn(async move {
        let lag_sender = first_sender.clone();
        let mut reconcile = move || {
            let lag_sender = lag_sender.clone();
            let worker_reconciles = worker_reconciles.clone();
            async move {
                let attempt = worker_reconciles.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    for key in ["first", "second"] {
                        lag_sender
                            .send(ConfigReloadMessage::new(
                                TEST_NAMESPACE,
                                rid("node-b"),
                                [key],
                            ))
                            .expect("lag test subscription should still exist");
                    }
                }
                Ok(())
            }
        };
        let mut reload = |_| async { Ok(()) };
        with_policy(
            &runtime(worker_notifier, TEST_NAMESPACE, "node-a"),
            quiet_check(),
            &mut reconcile,
            &mut reload,
            zero_reconnect_policy(),
        )
        .reload_observer(worker_reload_observer.as_ref())
        .run(worker_shutdown)
        .await
    });

    timeout(Duration::from_secs(1), async {
        while reconciles.load(Ordering::SeqCst) != 2 || notifier.subscribe_attempts() != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    assert_eq!(
        reload_observer.snapshot(),
        [] as [crate::system::notification::supervisor::ConfigReloadObservation; 0]
    );
    shutdown.cancel();
    worker.await.unwrap().unwrap();
    drop(second_sender);
}

#[tokio::test]
async fn stable_subscription_resets_reconnect_attempt_sequence() {
    let (first_sender, _) = broadcast::channel(8);
    let (second_sender, _) = broadcast::channel(8);
    let notifier = Arc::new(ScriptedConfigNotifier::new([
        SubscribeStep::Fail,
        SubscribeStep::Channel(first_sender.clone()),
        SubscribeStep::Channel(second_sender.clone()),
    ]));
    let shutdown = CancellationToken::new();
    let worker_shutdown = shutdown.clone();
    let worker_notifier = notifier.clone();
    let reconciles = Arc::new(AtomicUsize::new(0));
    let worker_reconciles = reconciles.clone();
    let observer = Arc::new(PanickingFirstObserver {
        calls: AtomicUsize::new(0),
        observations: Mutex::new(Vec::new()),
    });
    let worker_observer = observer.clone();
    let policy = ConfigReloadReconnectPolicy {
        initial_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
        stable_reset_after: Duration::ZERO,
        jitter_min_percent: 50,
        jitter_max_percent: 100,
    };

    let worker = tokio::spawn(async move {
        let mut reconcile = move || {
            let worker_reconciles = worker_reconciles.clone();
            async move {
                worker_reconciles.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        };
        let mut reload = |_| async { Ok(()) };
        with_policy(
            &runtime(worker_notifier, TEST_NAMESPACE, "node-a"),
            quiet_check(),
            &mut reconcile,
            &mut reload,
            policy,
        )
        .connection_observer(worker_observer.as_ref())
        .run(worker_shutdown)
        .await
    });

    timeout(Duration::from_secs(1), async {
        while reconciles.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(first_sender);
    timeout(Duration::from_secs(1), async {
        while reconciles.load(Ordering::SeqCst) != 2 || notifier.subscribe_attempts() != 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let recovered_attempts = observer
        .snapshot()
        .into_iter()
        .filter(|observation| observation.state == EventConnectionState::Recovered)
        .map(|observation| observation.reconnect_attempt)
        .collect::<Vec<_>>();
    assert_eq!(recovered_attempts, vec![1, 1]);

    shutdown.cancel();
    worker.await.unwrap().unwrap();
    drop(second_sender);
}

#[tokio::test]
async fn reload_supervisor_reconnects_after_subscription_closes_and_reconciles_again() {
    let (first_sender, _) = broadcast::channel(8);
    let (second_sender, _) = broadcast::channel(8);
    let notifier = Arc::new(ScriptedConfigNotifier::new([
        SubscribeStep::Channel(first_sender.clone()),
        SubscribeStep::Channel(second_sender.clone()),
    ]));
    let shutdown = CancellationToken::new();
    let reconciles = Arc::new(AtomicUsize::new(0));
    let observer = Arc::new(PanickingFirstObserver {
        calls: AtomicUsize::new(0),
        observations: Mutex::new(Vec::new()),
    });
    let worker_notifier = notifier.clone();
    let worker_shutdown = shutdown.clone();
    let worker_reconciles = reconciles.clone();
    let worker_observer = observer.clone();

    let worker = tokio::spawn(async move {
        let mut reconcile = move || {
            let worker_reconciles = worker_reconciles.clone();
            async move {
                worker_reconciles.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        };
        let mut reload = |_| async { Ok(()) };
        with_policy(
            &runtime(worker_notifier, TEST_NAMESPACE, "node-a"),
            quiet_check(),
            &mut reconcile,
            &mut reload,
            zero_reconnect_policy(),
        )
        .connection_observer(worker_observer.as_ref())
        .run(worker_shutdown)
        .await
    });

    timeout(Duration::from_secs(1), async {
        while reconciles.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(first_sender);

    timeout(Duration::from_secs(1), async {
        while reconciles.load(Ordering::SeqCst) != 2 || notifier.subscribe_attempts() != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let states = observer
        .snapshot()
        .into_iter()
        .map(|observation| observation.state)
        .collect::<Vec<_>>();
    assert_eq!(
        states,
        vec![
            EventConnectionState::Connected,
            EventConnectionState::Disconnected,
            EventConnectionState::Reconnecting,
            EventConnectionState::Recovered,
        ]
    );

    shutdown.cancel();
    worker.await.unwrap().unwrap();
    drop(second_sender);
}

#[tokio::test]
async fn reload_supervisor_keeps_subscription_after_reconcile_error() {
    let (sender, _) = broadcast::channel(8);
    let notifier = Arc::new(ScriptedConfigNotifier::new([SubscribeStep::Channel(
        sender.clone(),
    )]));
    let shutdown = CancellationToken::new();
    let reconcile_attempts = Arc::new(AtomicUsize::new(0));
    let reloads = Arc::new(AtomicUsize::new(0));
    let worker_notifier = notifier.clone();
    let worker_shutdown = shutdown.clone();
    let worker_reconcile_attempts = reconcile_attempts.clone();
    let worker_reloads = reloads.clone();

    let worker = tokio::spawn(async move {
        let mut reconcile = move || {
            let worker_reconcile_attempts = worker_reconcile_attempts.clone();
            async move {
                worker_reconcile_attempts.fetch_add(1, Ordering::SeqCst);
                Err(ConfigCoreError::store(std::io::Error::other(
                    "temporary reconcile failure",
                )))
            }
        };
        let mut reload = move |_| {
            let worker_reloads = worker_reloads.clone();
            async move {
                worker_reloads.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        };
        with_policy(
            &runtime(worker_notifier, TEST_NAMESPACE, "node-a"),
            quiet_check(),
            &mut reconcile,
            &mut reload,
            zero_reconnect_policy(),
        )
        .run(worker_shutdown)
        .await
    });

    timeout(Duration::from_secs(1), async {
        while reconcile_attempts.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    sender
        .send(ConfigReloadMessage::new(
            TEST_NAMESPACE,
            rid("node-b"),
            ["feature"],
        ))
        .unwrap();

    timeout(Duration::from_secs(1), async {
        while reloads.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(notifier.subscribe_attempts(), 1);

    shutdown.cancel();
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn reload_supervisor_shutdown_interrupts_reconnect_backoff() {
    let notifier = Arc::new(ScriptedConfigNotifier::new([SubscribeStep::Fail]));
    let shutdown = CancellationToken::new();
    let observer = Arc::new(PanickingFirstObserver {
        calls: AtomicUsize::new(0),
        observations: Mutex::new(Vec::new()),
    });
    let worker_shutdown = shutdown.clone();
    let worker_observer = observer.clone();
    let policy = ConfigReloadReconnectPolicy {
        initial_delay: Duration::from_mins(1),
        max_delay: Duration::from_mins(1),
        stable_reset_after: Duration::from_secs(30),
        jitter_min_percent: 50,
        jitter_max_percent: 100,
    };

    let worker = tokio::spawn(async move {
        let mut reconcile = || async { Ok(()) };
        let mut reload = |_| async { Ok(()) };
        with_policy(
            &runtime(notifier, TEST_NAMESPACE, "node-a"),
            quiet_check(),
            &mut reconcile,
            &mut reload,
            policy,
        )
        .connection_observer(worker_observer.as_ref())
        .run(worker_shutdown)
        .await
    });

    timeout(Duration::from_secs(1), async {
        while !observer
            .snapshot()
            .iter()
            .any(|observation| observation.state == EventConnectionState::Reconnecting)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    shutdown.cancel();
    timeout(Duration::from_millis(100), worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn reload_supervisor_shutdown_interrupts_pending_subscribe() {
    let notifier = Arc::new(ScriptedConfigNotifier::new([SubscribeStep::Pending]));
    let shutdown = CancellationToken::new();
    let worker_shutdown = shutdown.clone();
    let worker_notifier = notifier.clone();

    let worker = tokio::spawn(async move {
        let mut reconcile = || async { Ok(()) };
        let mut reload = |_| async { Ok(()) };
        with_policy(
            &runtime(worker_notifier, TEST_NAMESPACE, "node-a"),
            quiet_check(),
            &mut reconcile,
            &mut reload,
            zero_reconnect_policy(),
        )
        .run(worker_shutdown)
        .await
    });

    timeout(Duration::from_secs(1), async {
        while notifier.subscribe_attempts() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    shutdown.cancel();
    timeout(Duration::from_millis(100), worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[test]
fn reconnect_delay_grows_with_equal_jitter_and_caps() {
    let policy = ConfigReloadReconnectPolicy {
        initial_delay: Duration::from_millis(100),
        max_delay: Duration::from_millis(250),
        stable_reset_after: Duration::from_secs(30),
        jitter_min_percent: 50,
        jitter_max_percent: 100,
    };
    let expected_bounds = [(1, 50, 100), (2, 100, 200), (3, 125, 250), (64, 125, 250)];

    for (attempt, min_ms, max_ms) in expected_bounds {
        for _ in 0..64 {
            let delay_ms = aster_forge_utils::numbers::duration_to_u64_millis_saturating(
                policy.reconnect_delay(attempt),
            );
            assert!(
                (min_ms..=max_ms).contains(&delay_ms),
                "attempt {attempt} produced {delay_ms}ms outside [{min_ms}, {max_ms}]"
            );
        }
    }
}

/// One disconnect logs one WARN and one INFO in all: the event supervisor's, in its
/// `event_subscription` span; the config supervisor's own transitions are DEBUG (#294).
#[tokio::test]
async fn one_disconnect_gives_one_warn() {
    use aster_forge_logging::Level;
    use aster_forge_logging::test_support::CapturedLogs;

    let (first_sender, _) = broadcast::channel(8);
    let (second_sender, _) = broadcast::channel(8);
    let notifier = Arc::new(ScriptedConfigNotifier::new([
        SubscribeStep::Channel(first_sender.clone()),
        SubscribeStep::Fail,
        SubscribeStep::Channel(second_sender.clone()),
    ]));
    let shutdown = CancellationToken::new();
    let reconciles = Arc::new(AtomicUsize::new(0));
    let worker_notifier = notifier.clone();
    let worker_shutdown = shutdown.clone();
    let worker_reconciles = reconciles.clone();
    let logs = CapturedLogs::new();

    let capture = logs.clone();
    let worker = tokio::spawn(async move {
        capture
            .capture_future(async move {
                let mut reconcile = move || {
                    let worker_reconciles = worker_reconciles.clone();
                    async move {
                        worker_reconciles.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }
                };
                let mut reload = |_| async { Ok(()) };
                with_policy(
                    &runtime(worker_notifier, TEST_NAMESPACE, "node-a"),
                    quiet_check(),
                    &mut reconcile,
                    &mut reload,
                    zero_reconnect_policy(),
                )
                .run(worker_shutdown)
                .await
            })
            .await
    });

    timeout(Duration::from_secs(1), async {
        while reconciles.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(first_sender);
    timeout(Duration::from_secs(1), async {
        while reconciles.load(Ordering::SeqCst) != 2 || notifier.subscribe_attempts() != 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    shutdown.cancel();
    worker.await.unwrap().unwrap();

    let events = logs.events();
    let text = logs.text();
    let at = |level| events.iter().filter(|event| event.level == level).count();
    assert_eq!(at(Level::Warn), 1, "{text}");
    assert_eq!(at(Level::Info), 1, "{text}");
    assert_eq!(at(Level::Error), 0, "{text}");
    for event in events
        .iter()
        .filter(|event| matches!(event.level, Level::Warn | Level::Info))
    {
        assert_eq!(event.spans[0].name, "event_subscription", "{text}");
        assert_eq!(
            event.spans[0].fields,
            [("subscription", "config_reload".to_owned())],
            "{text}"
        );
    }
    drop(second_sender);
}

/// A reconcile that keeps failing warns once; the reconcile that succeeds logs the recovery.
#[tokio::test]
async fn repeated_reconcile_failures_warn_once_and_recover_at_info() {
    use aster_forge_logging::Level;
    use aster_forge_logging::test_support::CapturedLogs;

    let (sender, _) = broadcast::channel(8);
    let notifier = Arc::new(ScriptedConfigNotifier::new([SubscribeStep::Channel(
        sender.clone(),
    )]));
    let shutdown = CancellationToken::new();
    let reconciles = Arc::new(AtomicUsize::new(0));
    let worker_shutdown = shutdown.clone();
    let worker_reconciles = reconciles.clone();
    let logs = CapturedLogs::new();

    let capture = logs.clone();
    let worker = tokio::spawn(async move {
        capture
            .capture_future(async move {
                let mut reconcile = move || {
                    let worker_reconciles = worker_reconciles.clone();
                    async move {
                        // Three failures, then success: the product's error text is escaped.
                        if worker_reconciles.fetch_add(1, Ordering::SeqCst) < 3 {
                            Err(ConfigCoreError::store(std::io::Error::other(
                                "store down\nERROR forged",
                            )))
                        } else {
                            Ok(())
                        }
                    }
                };
                let mut reload = |_| async { Ok(()) };
                with_policy(
                    &runtime(notifier, TEST_NAMESPACE, "node-a"),
                    quiet_check(),
                    &mut reconcile,
                    &mut reload,
                    zero_reconnect_policy(),
                )
                .run(worker_shutdown)
                .await
            })
            .await
    });

    timeout(Duration::from_secs(1), async {
        while reconciles.load(Ordering::SeqCst) != 4 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // Let the last reconcile's result be handled.
    tokio::task::yield_now().await;
    shutdown.cancel();
    worker.await.unwrap().unwrap();

    let events = logs.events();
    let text = logs.text();
    let failures: Vec<_> = events
        .iter()
        .filter(|event| event.field("operation").is_some())
        .map(|event| (event.level, event.field("operation").unwrap_or_default()))
        .collect();
    assert_eq!(
        failures,
        [
            (Level::Warn, "reconcile"),
            (Level::Debug, "reload_retry"),
            (Level::Debug, "reload_retry"),
        ],
        "{text}"
    );
    assert!(
        events.iter().any(|event| event.level == Level::Info
            && event.message == "runtime config reload recovered"),
        "{text}"
    );
    assert!(text.contains(r"store down\nERROR forged"), "{text}");
    assert_eq!(text.lines().count(), events.len(), "{text}");
    drop(sender);
}

#[tokio::test]
async fn a_panicking_reload_callback_does_not_take_the_subscription_down() {
    use aster_forge_logging::test_support::CapturedLogs;

    let logs = CapturedLogs::new();
    let capture = logs.clone();
    let (sender, _) = broadcast::channel(8);
    let notifier = Arc::new(ScriptedConfigNotifier::new([SubscribeStep::Channel(
        sender.clone(),
    )]));
    let shutdown = CancellationToken::new();
    let reloads = Arc::new(AtomicUsize::new(0));
    let worker_reloads = reloads.clone();
    let worker_notifier = notifier.clone();
    let worker_shutdown = shutdown.clone();

    let worker = tokio::spawn({
        let capture = capture.clone();
        async move {
            capture
                .capture_future(async move {
                    let mut reload = move |message| {
                        let worker_reloads = worker_reloads.clone();
                        let _ = message;
                        async move {
                            let first = worker_reloads.fetch_add(1, Ordering::SeqCst);
                            assert!(first != 0, "the first reload callback panics on its input");
                            Ok(())
                        }
                    };
                    let mut reconcile = || async { Ok(()) };
                    with_policy(
                        &runtime(worker_notifier, TEST_NAMESPACE, "node-a"),
                        quiet_check(),
                        &mut reconcile,
                        &mut reload,
                        zero_reconnect_policy(),
                    )
                    .run(worker_shutdown)
                    .await
                    .expect("the supervisor run should end cleanly");
                })
                .await;
        }
    });

    timeout(Duration::from_secs(1), async {
        while notifier.subscribe_attempts() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the worker should subscribe before the first reload");
    sender
        .send(ConfigReloadMessage::new(
            TEST_NAMESPACE,
            rid("node-b"),
            ["feature"],
        ))
        .expect("the subscription should still exist for the first reload");
    // The first reload panics; the subscription survives, so the second reload still reaches
    // the same callback.
    timeout(Duration::from_secs(1), async {
        while reloads.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the first reload must reach the callback; reloads={:?}, logs={}",
            reloads.load(Ordering::SeqCst),
            logs.text()
        )
    });
    // The panicked reload is retried through reconcile; the callback itself reruns on the
    // NEXT notification. The subscription survived the panic, so the second reload
    // reaches the same callback.
    sender
        .send(ConfigReloadMessage::new(
            TEST_NAMESPACE,
            rid("node-b"),
            ["feature"],
        ))
        .expect("the subscription should still exist after the first reload panicked");
    timeout(Duration::from_secs(1), async {
        while reloads.load(Ordering::SeqCst) != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the second reload must still reach the callback after the first panicked; \
             reloads={:?}, logs={}",
            reloads.load(Ordering::SeqCst),
            logs.text()
        )
    });
    shutdown.cancel();
    timeout(Duration::from_secs(1), worker)
        .await
        .expect("worker should finish after shutdown")
        .expect("worker should succeed");

    let text = logs.text();
    assert!(
        text.contains("callback_panicked"),
        "the panic is reported through its classified reason: {text}"
    );
}

#[tokio::test]
async fn a_repeating_panicking_callback_warns_once_per_failure_run() {
    use aster_forge_logging::Level;
    use aster_forge_logging::test_support::CapturedLogs;

    let logs = CapturedLogs::new();
    let capture = logs.clone();
    let (sender, _) = broadcast::channel(8);
    let notifier = Arc::new(ScriptedConfigNotifier::new([SubscribeStep::Channel(
        sender.clone(),
    )]));
    let shutdown = CancellationToken::new();
    let reloads = Arc::new(AtomicUsize::new(0));
    let worker_notifier = notifier.clone();
    let worker_shutdown = shutdown.clone();

    let worker = tokio::spawn({
        let capture = capture.clone();
        let worker_reloads = reloads.clone();
        async move {
            capture
                .capture_future(async move {
                    let mut reload = move |message| {
                        let worker_reloads = worker_reloads.clone();
                        let _ = message;
                        async move {
                            let nth = worker_reloads.fetch_add(1, Ordering::SeqCst);
                            panic!("reload {nth} panics");
                        }
                    };
                    let mut reconcile = || async { Ok(()) };
                    with_policy(
                        &runtime(worker_notifier, TEST_NAMESPACE, "node-a"),
                        quiet_check(),
                        &mut reconcile,
                        &mut reload,
                        zero_reconnect_policy(),
                    )
                    .run(worker_shutdown)
                    .await
                    .expect("the supervisor run should end cleanly");
                })
                .await;
        }
    });

    timeout(Duration::from_secs(1), async {
        while notifier.subscribe_attempts() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the worker should subscribe before the reloads");

    // One message at a time, each panic observed before the next send: the loop is alive
    // between panics, and the WARN is edge-triggered per failure run (first WARN, then DEBUG).
    for delivered in 1..=3 {
        sender
            .send(ConfigReloadMessage::new(
                TEST_NAMESPACE,
                rid("node-b"),
                ["feature"],
            ))
            .unwrap_or_else(|_error| {
                panic!(
                    "reload {delivered} should reach the live subscription; reloads={:?}, \
                     logs={}",
                    reloads.load(Ordering::SeqCst),
                    logs.text()
                )
            });
        timeout(Duration::from_secs(1), async {
            while reloads.load(Ordering::SeqCst) != delivered {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "reload {delivered} should be isolated and counted; reloads={:?}, logs={}",
                reloads.load(Ordering::SeqCst),
                logs.text()
            )
        });
    }
    shutdown.cancel();
    timeout(Duration::from_secs(1), worker)
        .await
        .expect("worker should finish after shutdown")
        .expect("worker should succeed");

    let events = logs.events();
    let panics = events
        .iter()
        .filter(|event| event.field("reason") == Some("callback_panicked"))
        .map(|event| (event.level, event.field("stage").unwrap_or_default()))
        .collect::<Vec<_>>();
    let text = logs.text();
    assert_eq!(
        panics,
        [
            (Level::Warn, "reload"),
            (Level::Debug, "reload"),
            (Level::Debug, "reload"),
        ],
        "{text}"
    );
}

#[tokio::test]
async fn a_panicking_connection_observer_does_not_hide_the_next_reload() {
    use aster_forge_logging::test_support::CapturedLogs;

    /// A connection observer whose first call panics: the isolation must keep the
    /// subscription alive so later observations and reloads still reach it.
    struct PanickingFirstObserver {
        calls: AtomicUsize,
        observations: Mutex<Vec<aster_forge_events::EventConnectionObservation>>,
    }
    impl aster_forge_events::EventConnectionObserver for PanickingFirstObserver {
        fn observe_event_connection(
            &self,
            observation: aster_forge_events::EventConnectionObservation,
        ) {
            let nth = self.calls.fetch_add(1, Ordering::SeqCst);
            self.observations.lock().unwrap().push(observation);
            assert!(nth != 0, "the first connection observation panics");
        }
    }

    let logs = CapturedLogs::new();
    let capture = logs.clone();
    let capture = logs.clone();
    let (sender, _) = broadcast::channel(8);
    let notifier = Arc::new(ScriptedConfigNotifier::new([SubscribeStep::Channel(
        sender.clone(),
    )]));
    let shutdown = CancellationToken::new();
    let reloads = Arc::new(AtomicUsize::new(0));
    let worker_notifier = notifier.clone();
    let worker_shutdown = shutdown.clone();
    let observer = Arc::new(PanickingFirstObserver {
        calls: AtomicUsize::new(0),
        observations: Mutex::new(Vec::new()),
    });

    let observer_for_worker = Arc::clone(&observer);
    let worker = tokio::spawn({
        let capture = capture.clone();
        let worker_reloads = reloads.clone();
        async move {
            capture
                .capture_future(async move {
                    let mut reload = |_| {
                        worker_reloads.fetch_add(1, Ordering::SeqCst);
                        async { Ok(()) }
                    };
                    let mut reconcile = || async { Ok(()) };
                    with_policy(
                        &runtime(worker_notifier, TEST_NAMESPACE, "node-a"),
                        quiet_check(),
                        &mut reconcile,
                        &mut reload,
                        zero_reconnect_policy(),
                    )
                    .connection_observer(observer_for_worker.as_ref())
                    .run(worker_shutdown)
                    .await
                    .expect("the supervisor run should end cleanly");
                })
                .await;
        }
    });

    // The connection observer panics on its first observation...
    timeout(Duration::from_secs(1), async {
        while observer.snapshot().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the connection observation should reach the observer; logs={}",
            logs.text()
        )
    });

    // ...and the reload delivered afterwards must still reach the callback.
    timeout(Duration::from_secs(1), async {
        while notifier.subscribe_attempts() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the worker should subscribe before the first reload");
    sender
        .send(ConfigReloadMessage::new(
            TEST_NAMESPACE,
            rid("node-b"),
            ["feature"],
        ))
        .expect("the subscription should still exist after the observer panicked");
    timeout(Duration::from_secs(1), async {
        while reloads.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the reload must still reach the callback after the observer panicked; \
             reloads={:?}, logs={}",
            reloads.load(Ordering::SeqCst),
            logs.text()
        )
    });
    shutdown.cancel();
    timeout(Duration::from_secs(1), worker)
        .await
        .expect("worker should finish after shutdown")
        .expect("worker should succeed");
    let text = logs.text();
    assert!(text.contains("callback_panicked"), "{text}");
}
