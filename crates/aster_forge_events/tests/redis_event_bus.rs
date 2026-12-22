//! Redis event bus contract tests: publish/subscribe delivery over reserved-password
//! connections, reconnect policy state transitions, and container-backed integration.
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use aster_forge_events::{
    EventConnectionObservation, EventConnectionState, EventReconnectPolicy, RedisEventBus,
};
use aster_forge_test::redis::{AuthenticatedRedisTestContainer, RedisTestContainer};
use aster_forge_test::suite::TestContainerSuite;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::url::CredentialedUrl;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("asterforge-events"))
}

/// A topic of its own per test: `<prefix>.t<uuid>` (a segment starts with a letter).
fn unique_topic(prefix: &str) -> ReverseDns {
    ReverseDns::parse(&format!("{prefix}.t{}", uuid::Uuid::new_v4().simple()))
        .expect("a reverse-DNS topic")
}

/// `url` (`redis://host:port/0`) on logical database `database`.
fn on_database(url: &str, database: u32) -> String {
    let (server, _) = url.rsplit_once('/').expect("a database path");
    format!("{server}/{database}")
}

fn redis_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn test_policy() -> EventReconnectPolicy {
    EventReconnectPolicy {
        initial_delay: Duration::from_millis(25),
        max_delay: Duration::from_millis(100),
        stable_reset_after: Duration::from_millis(250),
        jitter_min_percent: 100,
        jitter_max_percent: 100,
    }
}

async fn wait_for_state(
    observations: &Arc<Mutex<Vec<EventConnectionObservation>>>,
    expected: EventConnectionState,
) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let found = observations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|observation| observation.state == expected);
            if found {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("event subscriber did not reach state {expected:?}"));
}

async fn wait_for_ready(observations: &Arc<Mutex<Vec<EventConnectionObservation>>>) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let ready = observations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|observation| {
                    matches!(
                        observation.state,
                        EventConnectionState::Connected | EventConnectionState::Recovered
                    )
                });
            if ready {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("event subscriber did not become ready");
}

#[tokio::test]
async fn raw_reserved_password_publishes_and_subscribes() {
    let password = "events#[]{}^+=*@:/?%Special";
    let redis = AuthenticatedRedisTestContainer::start(password).await;
    let topic = unique_topic("com.asterforge.events.auth");
    let bus = RedisEventBus::open(
        &CredentialedUrl::Credentials {
            base_url: redis.base_url().to_owned(),
            username: None,
            password: Some(password.to_owned()),
        },
        "events.endpoint",
        topic,
    )
    .expect("credentialed Redis event bus should build");
    let mut subscription = bus.subscribe().await.expect("subscribe with raw password");

    bus.publish("credentialed-event")
        .await
        .expect("publish with raw password");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), subscription.receive())
            .await
            .expect("credentialed event should arrive")
            .expect("credentialed payload should decode"),
        "credentialed-event"
    );

    let wrong_password = "wrong#event-secret";
    let wrong_bus = RedisEventBus::open(
        &CredentialedUrl::Credentials {
            base_url: redis.base_url().to_owned(),
            username: None,
            password: Some(wrong_password.to_owned()),
        },
        "events.endpoint",
        ReverseDns::new("com.asterforge.events.wrong-password"),
    )
    .expect("wrong credentials still form a syntactically valid Redis client");
    let error = wrong_bus
        .publish("rejected")
        .await
        .expect_err("wrong Redis password should reject publishing");
    let message = error.to_string();
    assert!(!message.contains(wrong_password));
    assert!(!message.contains("wrong%23event-secret"));
}

/// Redis closes the bus's publish connection while it is idle, as its `timeout` setting does: the
/// next event is still delivered, over a second connection. Every other publish shares the first.
#[tokio::test]
async fn publishes_reuse_a_connection_and_survive_its_close() {
    async fn connections(admin: &mut redis::aio::MultiplexedConnection) -> u64 {
        let stats: redis::InfoDict = redis::cmd("INFO")
            .arg("stats")
            .query_async(admin)
            .await
            .expect("INFO stats");
        stats
            .get("total_connections_received")
            .expect("the connection count")
    }
    let password = "events-reuse";
    // A server of its own: no other test opens connections on it.
    let server = AuthenticatedRedisTestContainer::start(password).await;
    let bus = RedisEventBus::open(
        &CredentialedUrl::Credentials {
            base_url: server.base_url().to_owned(),
            username: None,
            password: Some(password.to_owned()),
        },
        "events.endpoint",
        unique_topic("com.asterforge.events.reuse"),
    )
    .expect("bus");
    let client = aster_forge_redis::client(
        &CredentialedUrl::Credentials {
            base_url: server.base_url().to_owned(),
            username: None,
            password: Some(password.to_owned()),
        },
        "events.endpoint",
    )
    .expect("client");
    let mut admin = client
        .get_multiplexed_async_connection()
        .await
        .expect("admin connection");
    let mut subscription = bus.subscribe().await.expect("subscribe");

    let before = connections(&mut admin).await;
    for _ in 0..5 {
        bus.publish("kept").await.expect("publish");
    }
    assert_eq!(connections(&mut admin).await - before, 1, "five publishes");

    // Every normal client but the one asking; the subscription is a Pub/Sub client.
    let _: u64 = redis::cmd("CLIENT")
        .arg(&["KILL", "TYPE", "normal", "SKIPME", "yes"])
        .query_async(&mut admin)
        .await
        .expect("CLIENT KILL");
    bus.publish("after-close").await.expect("publish");
    assert_eq!(connections(&mut admin).await - before, 2);
    for expected in ["kept", "kept", "kept", "kept", "kept", "after-close"] {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), subscription.receive())
                .await
                .expect("the event arrives")
                .expect("the payload decodes"),
            expected
        );
    }
}

fn clear_observations(observations: &Arc<Mutex<Vec<EventConnectionObservation>>>) {
    observations
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redis_event_bus_recovers_and_delivers_after_outage() {
    let _guard = redis_lock().lock().await;
    let redis = RedisTestContainer::start(test_suite()).await;
    let topic = unique_topic("com.asterforge.events");
    let bus = RedisEventBus::open(
        &CredentialedUrl::from(redis.url()),
        "events.endpoint",
        topic,
    )
    .expect("create Redis event bus")
    .with_reconnect_policy(test_policy());
    let observations = Arc::new(Mutex::new(Vec::new()));
    let observer_values = observations.clone();
    let observer = move |observation| {
        observer_values
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(observation);
    };
    let (payload_tx, mut payload_rx) = mpsc::unbounded_channel();
    let shutdown = CancellationToken::new();
    let subscriber_bus = bus.clone();
    let subscriber_shutdown = shutdown.clone();
    let subscriber = tokio::spawn(async move {
        subscriber_bus
            .run_subscription(
                "test_events",
                subscriber_shutdown,
                Some(&observer),
                move |payload| {
                    let payload_tx = payload_tx.clone();
                    async move {
                        payload_tx
                            .send(payload)
                            .expect("payload receiver stays open");
                    }
                },
            )
            .await;
    });

    wait_for_ready(&observations).await;
    clear_observations(&observations);
    bus.publish("before-outage")
        .await
        .expect("publish before outage");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), payload_rx.recv())
            .await
            .expect("receive before outage"),
        Some("before-outage".to_string())
    );

    redis.stop().await;
    wait_for_state(&observations, EventConnectionState::Disconnected).await;
    wait_for_state(&observations, EventConnectionState::Reconnecting).await;
    redis.restart().await;
    wait_for_state(&observations, EventConnectionState::Recovered).await;

    bus.publish("after-outage")
        .await
        .expect("publish after recovery");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), payload_rx.recv())
            .await
            .expect("receive after recovery"),
        Some("after-outage".to_string())
    );

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(1), subscriber)
        .await
        .expect("subscriber shutdown should interrupt promptly")
        .expect("subscriber task should not panic");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_interrupts_reconnect_backoff() {
    let _guard = redis_lock().lock().await;
    let redis = RedisTestContainer::start(test_suite()).await;
    let topic = unique_topic("com.asterforge.events");
    let bus = RedisEventBus::open(
        &CredentialedUrl::from(redis.url()),
        "events.endpoint",
        topic,
    )
    .expect("create Redis event bus")
    .with_reconnect_policy(EventReconnectPolicy {
        initial_delay: Duration::from_secs(30),
        max_delay: Duration::from_secs(30),
        stable_reset_after: Duration::from_secs(30),
        jitter_min_percent: 100,
        jitter_max_percent: 100,
    });
    let observations = Arc::new(Mutex::new(Vec::new()));
    let observer_values = observations.clone();
    let observer = move |observation| {
        observer_values
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(observation);
    };
    let shutdown = CancellationToken::new();
    let subscriber_shutdown = shutdown.clone();
    let subscriber = tokio::spawn(async move {
        bus.run_subscription(
            "test_events",
            subscriber_shutdown,
            Some(&observer),
            |_| async {},
        )
        .await;
    });

    wait_for_ready(&observations).await;
    clear_observations(&observations);
    redis.stop().await;
    wait_for_state(&observations, EventConnectionState::Reconnecting).await;

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(1), subscriber)
        .await
        .expect("shutdown should interrupt a long reconnect delay")
        .expect("subscriber task should not panic");
    redis.restart().await;
}

/// Redis Pub/Sub ignores the database index, so the channel carries it: buses of one topic on
/// databases 1 and 2 of the same server do not hear each other, and two buses on the same
/// database do.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn buses_on_different_databases_do_not_hear_each_other() {
    async fn received(subscription: &mut aster_forge_events::RedisEventSubscription) -> String {
        tokio::time::timeout(Duration::from_secs(5), subscription.receive())
            .await
            .expect("an event arrives")
            .expect("the payload decodes")
    }
    let _guard = redis_lock().lock().await;
    let redis = RedisTestContainer::start(test_suite()).await;
    let topic = unique_topic("com.asterforge.events.isolation");
    let bus = |database: u32| {
        RedisEventBus::open(
            &CredentialedUrl::from(on_database(redis.url(), database)),
            "events.endpoint",
            topic.clone(),
        )
        .expect("create Redis event bus")
    };
    let (first, second, first_again) = (bus(1), bus(2), bus(1));
    assert_ne!(first.channel(), second.channel());
    assert_eq!(first.channel(), first_again.channel());

    let mut on_first = first.subscribe().await.expect("subscribe on database 1");
    let mut on_second = second.subscribe().await.expect("subscribe on database 2");
    second
        .publish("from-database-2")
        .await
        .expect("publish on database 2");
    first_again
        .publish("from-database-1")
        .await
        .expect("publish on database 1");
    // Each subscriber gets exactly its own database's event: the other one would arrive first or
    // second, and the next receive finds nothing.
    assert_eq!(received(&mut on_first).await, "from-database-1");
    assert_eq!(received(&mut on_second).await, "from-database-2");
    for subscription in [&mut on_first, &mut on_second] {
        assert!(
            tokio::time::timeout(Duration::from_millis(300), subscription.receive())
                .await
                .is_err(),
            "no event from the other database"
        );
    }
}

/// A panicking payload handler is isolated like the connection observer (#903): the subscriber
/// task does not die, and payloads published after the panic are still delivered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panicking_payload_handler_does_not_end_the_subscription() {
    let _guard = redis_lock().lock().await;
    let redis = RedisTestContainer::start(test_suite()).await;
    let topic = unique_topic("com.asterforge.events");
    let bus = RedisEventBus::open(
        &CredentialedUrl::from(redis.url()),
        "events.endpoint",
        topic,
    )
    .expect("create Redis event bus")
    .with_reconnect_policy(test_policy());
    let observations = Arc::new(Mutex::new(Vec::new()));
    let observer_values = observations.clone();
    let observer = move |observation| {
        observer_values
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(observation);
    };
    let (payload_tx, mut payload_rx) = mpsc::unbounded_channel();
    let shutdown = CancellationToken::new();
    let subscriber_bus = bus.clone();
    let subscriber_shutdown = shutdown.clone();
    let subscriber = tokio::spawn(async move {
        subscriber_bus
            .run_subscription(
                "test_events",
                subscriber_shutdown,
                Some(&observer),
                move |payload| {
                    let payload_tx = payload_tx.clone();
                    async move {
                        if payload == "panic" {
                            panic!("product payload handler panicked");
                        }
                        payload_tx
                            .send(payload)
                            .expect("payload receiver stays open");
                    }
                },
            )
            .await;
    });

    wait_for_ready(&observations).await;
    for payload in ["first", "panic", "after"] {
        bus.publish(payload).await.expect("publish payload");
    }
    for expected in ["first", "after"] {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), payload_rx.recv())
                .await
                .expect("payload after a handler panic arrives"),
            Some(expected.to_string())
        );
    }

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(1), subscriber)
        .await
        .expect("subscriber shutdown should interrupt promptly")
        .expect("subscriber task should not panic");
}
