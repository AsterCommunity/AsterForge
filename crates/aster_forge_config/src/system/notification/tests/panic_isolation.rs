//! The observer/callback panic-isolation tests: a panicking callback or observer must
//! never take the subscription task down, and the classified WARN must be
//! edge-triggered (first failure WARN, repeats DEBUG).

use aster_forge_events::EventConnectionObservation;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::broadcast;
use tokio::time::{Duration, timeout};
use tokio_util::sync::CancellationToken;

use super::*;

/// A connection observer whose first call panics: for the observer-isolation tests, where the
/// isolation must keep the subscription alive so later observations still arrive.
pub(super) struct PanickingFirstObserver {
    calls: AtomicUsize,
    observations: Mutex<Vec<EventConnectionObservation>>,
}

impl aster_forge_events::EventConnectionObserver for PanickingFirstObserver {
    fn observe_event_connection(&self, observation: EventConnectionObservation) {
        let nth = self.calls.fetch_add(1, Ordering::SeqCst);
        self.observations.lock().unwrap().push(observation);
        assert!(nth != 0, "the first connection observation panics");
    }
}

impl PanickingFirstObserver {
    /// A fresh observer: its first observation panics, later ones record.
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            observations: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn snapshot(&self) -> Vec<EventConnectionObservation> {
        self.observations.lock().unwrap().clone()
    }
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
    let observer = PanickingFirstObserver::new();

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

/// A callback future whose destructor panics while it is pending must not unwind through the
/// supervisor task when a shutdown cancels it.
#[tokio::test]
async fn a_panicking_callback_future_drop_is_isolated() {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    struct PanicsOnDrop {
        polled: Arc<AtomicUsize>,
        started: bool,
    }

    impl Future for PanicsOnDrop {
        type Output = crate::Result<()>;

        fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
            let this = self.get_mut();
            this.started = true;
            this.polled.fetch_add(1, Ordering::SeqCst);
            Poll::Pending
        }
    }

    impl Drop for PanicsOnDrop {
        fn drop(&mut self) {
            assert!(
                !self.started,
                "the pending callback future panics while being dropped"
            );
        }
    }

    let (sender, _) = broadcast::channel(8);
    let notifier = Arc::new(ScriptedConfigNotifier::new([SubscribeStep::Channel(
        sender.clone(),
    )]));
    let shutdown = CancellationToken::new();
    let polled = Arc::new(AtomicUsize::new(0));
    let worker_notifier = notifier.clone();
    let worker_shutdown = shutdown.clone();
    let worker_polled = polled.clone();
    let worker = tokio::spawn(async move {
        let mut reload = move |message| {
            let _ = message;
            let polled = worker_polled.clone();
            PanicsOnDrop {
                polled,
                started: false,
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
    });

    timeout(Duration::from_secs(1), async {
        while notifier.subscribe_attempts() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the worker should subscribe before the reload");
    sender
        .send(ConfigReloadMessage::new(
            TEST_NAMESPACE,
            rid("node-b"),
            ["feature"],
        ))
        .expect("the subscription should exist for the reload");
    timeout(Duration::from_secs(1), async {
        while polled.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the callback future is polled before shutdown");

    shutdown.cancel();
    timeout(Duration::from_secs(1), worker)
        .await
        .expect("worker should finish after shutdown")
        .expect("the callback's drop panic must not take the supervisor task down")
        .expect("the supervisor run should end cleanly");
}
