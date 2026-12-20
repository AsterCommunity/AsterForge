#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;
use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{
    EventConnectionObservation, EventConnectionObserver, EventConnectionState,
    EventReconnectPolicy, EventSubscriptionSource, EventSubscriptionUpdate,
    supervise_event_subscription,
};

#[test]
fn reconnect_delay_doubles_and_caps_with_fixed_jitter() {
    let policy = EventReconnectPolicy {
        initial_delay: Duration::from_millis(100),
        max_delay: Duration::from_millis(250),
        stable_reset_after: Duration::from_secs(1),
        jitter_min_percent: 100,
        jitter_max_percent: 100,
    };

    assert_eq!(policy.reconnect_delay(1), Duration::from_millis(100));
    assert_eq!(policy.reconnect_delay(2), Duration::from_millis(200));
    assert_eq!(policy.reconnect_delay(3), Duration::from_millis(250));
}

/// A transport error whose text tries to forge a record.
#[derive(Debug, thiserror::Error)]
#[error("broker said\nERROR forged")]
struct TransportError;

/// One subscribe attempt: a failure, or the receives of the subscription it opens, in order.
type Attempt = Result<Vec<Result<u32, ()>>, ()>;

/// What each subscribe attempt and each receive on the subscription it opened returns, in
/// order; a subscription whose script is empty waits forever.
#[derive(Default)]
struct ScriptedSource {
    subscribes: Mutex<VecDeque<Attempt>>,
}

#[async_trait]
impl EventSubscriptionSource for ScriptedSource {
    type Item = u32;
    type Subscription = VecDeque<Result<u32, ()>>;
    type Error = TransportError;

    async fn subscribe(&self) -> Result<Self::Subscription, Self::Error> {
        let next = self.subscribes.lock().expect("script").pop_front();
        match next {
            Some(Ok(receives)) => Ok(receives.into()),
            Some(Err(())) => Err(TransportError),
            None => std::future::pending().await,
        }
    }

    async fn receive(
        &self,
        subscription: &mut Self::Subscription,
    ) -> Result<Self::Item, Self::Error> {
        match subscription.pop_front() {
            Some(Ok(item)) => Ok(item),
            Some(Err(())) => Err(TransportError),
            None => std::future::pending().await,
        }
    }
}

const POLICY: EventReconnectPolicy = EventReconnectPolicy {
    initial_delay: Duration::from_millis(10),
    max_delay: Duration::from_millis(40),
    stable_reset_after: Duration::from_mins(1),
    jitter_min_percent: 100,
    jitter_max_percent: 100,
};

/// Runs the supervisor over `script` until it has sent `updates` updates, and returns their
/// connection states.
async fn run(
    logs: &CapturedLogs,
    script: Vec<Attempt>,
    updates: usize,
) -> Vec<Option<EventConnectionState>> {
    let source = Arc::new(ScriptedSource {
        subscribes: Mutex::new(script.into()),
    });
    let shutdown = CancellationToken::new();
    let (sender, mut receiver) = mpsc::channel(1);
    let supervisor = logs.capture_future(supervise_event_subscription(
        "test_subscription",
        source,
        POLICY,
        shutdown.clone(),
        sender,
    ));
    let collect = async {
        let mut states = Vec::new();
        while states.len() < updates {
            let Some(update) = receiver.recv().await else {
                break;
            };
            states.push(match update {
                EventSubscriptionUpdate::Connection(observation) => Some(observation.state),
                EventSubscriptionUpdate::Item(_) => None,
            });
        }
        shutdown.cancel();
        states
    };
    let ((), states) = tokio::join!(supervisor, collect);
    states
}

/// One disconnect, two failed reconnects and a recovery: one WARN, the repeats at DEBUG, one
/// INFO, all inside the `event_subscription` span, the error escaped.
#[tokio::test(start_paused = true)]
async fn one_disconnect_gives_one_warn_and_one_recovery() {
    let logs = CapturedLogs::new();
    let states = run(
        &logs,
        vec![Ok(vec![Ok(1), Err(())]), Err(()), Err(()), Ok(vec![Ok(2)])],
        // Connected, item, (disconnected, reconnecting) x3, recovered, item.
        10,
    )
    .await;
    assert_eq!(
        states,
        [
            Some(EventConnectionState::Connected),
            None,
            Some(EventConnectionState::Disconnected),
            Some(EventConnectionState::Reconnecting),
            Some(EventConnectionState::Disconnected),
            Some(EventConnectionState::Reconnecting),
            Some(EventConnectionState::Disconnected),
            Some(EventConnectionState::Reconnecting),
            Some(EventConnectionState::Recovered),
            None,
        ]
    );
    let events = logs.events();
    let text = logs.text();
    let at = |level| events.iter().filter(|event| event.level == level).count();
    assert_eq!(at(Level::Warn), 1, "{text}");
    assert_eq!(at(Level::Info), 1, "{text}");
    assert_eq!(at(Level::Debug), 2, "{text}");
    let warning = events
        .iter()
        .find(|event| event.level == Level::Warn)
        .expect("the warning");
    assert_eq!(warning.field("operation"), Some("receive"));
    assert_eq!(warning.field("reconnect_attempt"), Some("1"));
    assert_eq!(warning.field("backoff_ms"), Some("10"));
    let recovery = events
        .iter()
        .find(|event| event.level == Level::Info)
        .expect("the recovery");
    assert_eq!(recovery.message, "event subscription recovered");
    assert_eq!(recovery.field("reconnect_attempt"), Some("3"));
    for event in &events {
        assert_eq!(event.spans.len(), 1, "{text}");
        assert_eq!(event.spans[0].name, "event_subscription");
        assert_eq!(
            event.spans[0].fields,
            [("subscription", "test_subscription".to_owned())]
        );
    }
    assert!(text.contains(r"broker said\nERROR forged"), "{text}");
    assert_eq!(text.lines().count(), events.len(), "{text}");
}

/// A first subscription that never succeeds warns once, and nothing recovers.
#[tokio::test(start_paused = true)]
async fn a_failing_first_subscribe_warns_once() {
    let logs = CapturedLogs::new();
    run(&logs, vec![Err(()), Err(()), Err(())], 6).await;
    let levels: Vec<_> = logs.events().iter().map(|event| event.level).collect();
    assert_eq!(
        levels,
        [Level::Warn, Level::Debug, Level::Debug],
        "{}",
        logs.text()
    );
    assert_eq!(
        logs.events()[0].field("operation"),
        Some("subscribe"),
        "{}",
        logs.text()
    );
}

#[test]
fn a_panicking_connection_observer_does_not_propagate() {
    // The observer runs inside the subscription task: its panic must stay isolated (#903).
    fn observation() -> EventConnectionObservation {
        EventConnectionObservation {
            state: EventConnectionState::Connected,
            reconnect_attempt: 1,
            backoff: Duration::ZERO,
        }
    }
    let observer = |_: EventConnectionObservation| panic!("the observer's own bug");
    observer.observe_event_connection(observation());
}

#[test]
fn an_observer_panicking_on_its_first_call_is_isolated_per_call() {
    // Isolation is per invocation: a panicking first call says nothing about the second.
    fn observation() -> EventConnectionObservation {
        EventConnectionObservation {
            state: EventConnectionState::Connected,
            reconnect_attempt: 1,
            backoff: Duration::ZERO,
        }
    }
    let calls = std::sync::atomic::AtomicU32::new(0);
    let observer = |_: EventConnectionObservation| {
        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if calls.load(std::sync::atomic::Ordering::SeqCst) == 1 {
            panic!("the first observation panics");
        }
    };
    observer.observe_event_connection(observation());
    observer.observe_event_connection(observation());
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "both invocations ran"
    );
}
