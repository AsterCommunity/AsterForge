//! Redis-backed configuration synchronization contract tests: reload delivery over
//! reserved-password connections, failed subscription recovery, and reconciliation after
//! Redis reconnects, against a real Redis container.
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Duration;

use aster_forge_config::{
    ConfigCoreError,
    system::{
        AsyncConfigStore, ConfigCheck, ConfigSyncBackend, ConfigSyncConfig,
        MAX_RELOAD_MESSAGE_BYTES, SyncRuntimeConfig, SystemConfigEntry, build_config_sync_runtime,
    },
};
use aster_forge_events::{EventConnectionObservation, EventConnectionState};
use aster_forge_test::redis::{AuthenticatedRedisTestContainer, RedisTestContainer};
use aster_forge_test::suite::TestContainerSuite;
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::url::CredentialedUrl;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// A namespace of its own per test run, so each test's reload channel is its own:
/// `<prefix>.t<uuid>` (a segment starts with a letter).
fn unique_namespace(prefix: &str) -> ReverseDns {
    ReverseDns::parse(&format!("{prefix}.t{}", uuid::Uuid::new_v4().simple()))
        .expect("a reverse-DNS namespace")
}

struct NoRows;

#[async_trait::async_trait]
impl AsyncConfigStore for NoRows {
    async fn load_all(&self) -> aster_forge_config::Result<Vec<SystemConfigEntry>> {
        Ok(Vec::new())
    }
}

/// A periodic check that never finds a change: these tests are about the transport.
fn no_rows() -> ConfigCheck<'static> {
    static CACHE: LazyLock<std::sync::Arc<SyncRuntimeConfig<()>>> =
        LazyLock::new(|| SyncRuntimeConfig::load_at_startup(Vec::new()).into_config());
    ConfigCheck {
        store: &NoRows,
        cache: &**CACHE,
    }
}

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("asterforge-config"))
}

/// Serializes the tests on the suite's shared Redis container: the recovery test stops and
/// restarts it, which would break the others' subscriptions mid-test.
fn redis_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_failed_reload_recovers_on_a_healthy_redis_subscription() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Keep this test isolated from the recovery test that stops its Redis server.
    let redis = AuthenticatedRedisTestContainer::start("config-retry-test").await;
    let config = ConfigSyncConfig {
        backend: ConfigSyncBackend::Redis,
        endpoint: CredentialedUrl::Credentials {
            base_url: redis.base_url().into(),
            username: None,
            password: Some("config-retry-test".to_string()),
        },
    };
    let namespace = unique_namespace("com.asterforge.config.retry");
    let publisher = build_config_sync_runtime(&config, namespace.clone(), RuntimeId::generate())
        .expect("publisher runtime should build");
    let subscriber = build_config_sync_runtime(&config, namespace, RuntimeId::generate())
        .expect("subscriber runtime should build");
    let authoritative = Arc::new(AtomicUsize::new(1));
    let snapshot = Arc::new(AtomicUsize::new(0));
    let reloads = Arc::new(AtomicUsize::new(0));
    let observations = Arc::new(Mutex::new(Vec::new()));
    let worker_observations = observations.clone();
    let connection_observer = move |observation| {
        worker_observations.lock().unwrap().push(observation);
    };
    let (reconciled_tx, mut reconciled_rx) = mpsc::unbounded_channel();
    let reconcile_authoritative = authoritative.clone();
    let reconcile_snapshot = snapshot.clone();
    let worker_reloads = reloads.clone();
    let shutdown = CancellationToken::new();
    let worker_shutdown = shutdown.clone();
    let worker = tokio::spawn(async move {
        subscriber
            .reload_subscription(
                no_rows(),
                move || {
                    let authoritative = reconcile_authoritative.clone();
                    let snapshot = reconcile_snapshot.clone();
                    let reconciled_tx = reconciled_tx.clone();
                    async move {
                        let value = authoritative.load(Ordering::SeqCst);
                        snapshot.store(value, Ordering::SeqCst);
                        reconciled_tx.send(value).expect("test receiver stays open");
                        Ok(())
                    }
                },
                move |_| {
                    worker_reloads.fetch_add(1, Ordering::SeqCst);
                    async {
                        Err(ConfigCoreError::store(std::io::Error::other(
                            "temporary database read failure",
                        )))
                    }
                },
            )
            .connection_observer(&connection_observer)
            .run(worker_shutdown)
            .await
    });
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), reconciled_rx.recv())
            .await
            .unwrap()
            .unwrap(),
        1
    );
    authoritative.store(2, Ordering::SeqCst);
    publisher
        .publish_reload(["changed"])
        .await
        .expect("publish exactly one reload hint");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), reconciled_rx.recv())
            .await
            .unwrap()
            .unwrap(),
        2
    );
    assert_eq!(snapshot.load(Ordering::SeqCst), 2);
    assert_eq!(reloads.load(Ordering::SeqCst), 1);
    assert_eq!(
        observations.lock().unwrap().len(),
        1,
        "the subscription stayed connected"
    );
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(1), worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

async fn wait_for_connection_state(
    observations: &Arc<Mutex<Vec<EventConnectionObservation>>>,
    expected: EventConnectionState,
) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if observations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|observation| observation.state == expected)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("config subscriber did not reach state {expected:?}"));
}

async fn wait_for_connection_ready(observations: &Arc<Mutex<Vec<EventConnectionObservation>>>) {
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
    .expect("config subscriber did not become ready");
}

fn clear_observations(observations: &Arc<Mutex<Vec<EventConnectionObservation>>>) {
    observations
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_reserved_password_delivers_config_reload() {
    let password = "config#[]{}^+=*@:/?%Special";
    let redis = AuthenticatedRedisTestContainer::start(password).await;
    let config = ConfigSyncConfig {
        backend: ConfigSyncBackend::Redis,
        endpoint: CredentialedUrl::Credentials {
            base_url: redis.base_url().into(),
            username: None,
            password: Some(password.to_string()),
        },
    };
    let namespace = unique_namespace("com.asterforge.config.auth");
    let publisher = build_config_sync_runtime(&config, namespace.clone(), RuntimeId::generate())
        .expect("credentialed publisher should build");
    let subscriber = build_config_sync_runtime(&config, namespace, RuntimeId::generate())
        .expect("credentialed subscriber should build");
    let (reload_tx, mut reload_rx) = mpsc::unbounded_channel();
    let observations = Arc::new(Mutex::new(Vec::new()));
    let worker_observations = observations.clone();
    let connection_observer = move |observation| {
        worker_observations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(observation);
    };
    let shutdown = CancellationToken::new();
    let worker_shutdown = shutdown.clone();
    let worker = tokio::spawn(async move {
        subscriber
            .reload_subscription(
                no_rows(),
                || async { Ok(()) },
                move |message| {
                    let reload_tx = reload_tx.clone();
                    async move {
                        reload_tx.send(message).expect("reload receiver stays open");
                        Ok(())
                    }
                },
            )
            .connection_observer(&connection_observer)
            .run(worker_shutdown)
            .await
    });

    wait_for_connection_ready(&observations).await;
    publisher
        .publish_reload(["credentialed"])
        .await
        .expect("publish credentialed reload");
    let message = tokio::time::timeout(Duration::from_secs(5), reload_rx.recv())
        .await
        .expect("credentialed reload should arrive")
        .expect("reload channel should stay open");
    assert_eq!(message.keys, vec!["credentialed"]);

    shutdown.cancel();
    worker
        .await
        .expect("credentialed subscriber task should not panic")
        .expect("credentialed subscriber should stop cleanly");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_runtime_reconciles_and_delivers_after_redis_recovery() {
    let _guard = redis_lock().lock().await;
    let redis = RedisTestContainer::start(test_suite()).await;
    let namespace = unique_namespace("com.asterforge.config.recovery");
    let config = ConfigSyncConfig {
        backend: ConfigSyncBackend::Redis,
        endpoint: redis.url().into(),
    };
    let publisher = build_config_sync_runtime(&config, namespace.clone(), RuntimeId::generate())
        .expect("publisher runtime should build");
    let subscriber = build_config_sync_runtime(&config, namespace, RuntimeId::generate())
        .expect("subscriber runtime should build");

    let reconciles = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let worker_reconciles = reconciles.clone();
    let observations = Arc::new(Mutex::new(Vec::new()));
    let worker_observations = observations.clone();
    let connection_observer = move |observation| {
        worker_observations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(observation);
    };
    let (reload_tx, mut reload_rx) = mpsc::unbounded_channel();
    let shutdown = CancellationToken::new();
    let worker_shutdown = shutdown.clone();
    let worker = tokio::spawn(async move {
        subscriber
            .reload_subscription(
                no_rows(),
                move || {
                    let worker_reconciles = worker_reconciles.clone();
                    async move {
                        worker_reconciles.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Ok(())
                    }
                },
                move |message| {
                    let reload_tx = reload_tx.clone();
                    async move {
                        reload_tx.send(message).expect("reload receiver stays open");
                        Ok(())
                    }
                },
            )
            .connection_observer(&connection_observer)
            .run(worker_shutdown)
            .await
    });

    wait_for_connection_ready(&observations).await;
    clear_observations(&observations);
    publisher
        .publish_reload(["before_outage"])
        .await
        .expect("publish before outage");
    let before = tokio::time::timeout(Duration::from_secs(5), reload_rx.recv())
        .await
        .expect("receive before outage")
        .expect("reload channel should remain open");
    assert_eq!(before.keys, vec!["before_outage"]);

    redis.stop().await;
    wait_for_connection_state(&observations, EventConnectionState::Disconnected).await;
    wait_for_connection_state(&observations, EventConnectionState::Reconnecting).await;
    redis.restart().await;
    wait_for_connection_state(&observations, EventConnectionState::Recovered).await;
    assert!(
        reconciles.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "initial connection and recovery should both reconcile"
    );

    publisher
        .publish_reload(["after_outage"])
        .await
        .expect("publish after outage");
    let after = tokio::time::timeout(Duration::from_secs(5), reload_rx.recv())
        .await
        .expect("receive after outage")
        .expect("reload channel should remain open");
    assert_eq!(after.keys, vec!["after_outage"]);

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(1), worker)
        .await
        .expect("config worker should stop promptly")
        .expect("config worker should not panic")
        .expect("config worker should finish successfully");
}

/// A reload hint in the format of a release before typed namespaces (`"namespace":"aster_drive"`)
/// on the reload channel is skipped, never delivered. Malformed and oversized messages share
/// one failure run per subscription; the next valid hint recovers it and still arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_legacy_namespace_message_is_skipped_and_the_subscription_survives() {
    let _guard = redis_lock().lock().await;
    let redis = RedisTestContainer::start(test_suite()).await;
    let namespace = unique_namespace("com.asterforge.config.legacy");
    let config = ConfigSyncConfig {
        backend: ConfigSyncBackend::Redis,
        endpoint: redis.url().into(),
    };
    let publisher = build_config_sync_runtime(&config, namespace.clone(), RuntimeId::generate())
        .expect("publisher runtime should build");
    let subscriber = build_config_sync_runtime(&config, namespace.clone(), RuntimeId::generate())
        .expect("subscriber runtime should build");
    let (reload_tx, mut reload_rx) = mpsc::unbounded_channel();
    let observations = Arc::new(Mutex::new(Vec::new()));
    let worker_observations = observations.clone();
    let connection_observer = move |observation| {
        worker_observations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(observation);
    };
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let worker_logs = logs.clone();
    let shutdown = CancellationToken::new();
    let worker_shutdown = shutdown.clone();
    let worker = tokio::spawn(async move {
        worker_logs
            .capture_future(
                subscriber
                    .reload_subscription(
                        no_rows(),
                        || async { Ok(()) },
                        move |message| {
                            let reload_tx = reload_tx.clone();
                            async move {
                                reload_tx.send(message).expect("reload receiver stays open");
                                Ok(())
                            }
                        },
                    )
                    .connection_observer(&connection_observer)
                    .run(worker_shutdown),
            )
            .await
    });
    wait_for_connection_ready(&observations).await;

    // A hint in the old format on the new channel. A real old instance publishes on its own old
    // channel, which new instances do not subscribe to; this pins that the old format is skipped
    // should it arrive.
    let old_instance = aster_forge_events::RedisEventBus::open(
        &CredentialedUrl::from(redis.url()),
        "config_sync.endpoint",
        namespace.join("config_reload").expect("the reload topic"),
    )
    .expect("raw publisher");
    old_instance
        .publish(
            r#"{"namespace":"aster_drive","origin_runtime_id":"runtime-old","keys":["legacy"],"source":"api"}"#,
        )
        .await
        .expect("publish the legacy hint");
    old_instance
        .publish("not-json-canary")
        .await
        .expect("malformed");
    old_instance
        .publish("x".repeat(MAX_RELOAD_MESSAGE_BYTES.saturating_add(1)))
        .await
        .expect("oversized");
    for key in ["current", "healthy", "after_second_failure"] {
        if key == "after_second_failure" {
            old_instance
                .publish("not-json-canary")
                .await
                .expect("new incident");
        }
        publisher
            .publish_reload([key])
            .await
            .expect("publish a current hint");
        let message = tokio::time::timeout(Duration::from_secs(5), reload_rx.recv())
            .await
            .expect("the current hint arrives")
            .expect("reload channel stays open");
        assert_eq!(
            message.keys,
            vec![key],
            "only valid hints are delivered, in order"
        );
    }
    assert!(reload_rx.try_recv().is_err(), "nothing else was delivered");
    shutdown.cancel();
    worker
        .await
        .expect("subscriber task should not panic")
        .expect("subscriber should stop cleanly");
    assert_decode_incidents(&logs);
}

fn assert_decode_incidents(logs: &aster_forge_logging::test_support::CapturedLogs) {
    use aster_forge_logging::Level;

    const FAILURE: &str = "failed to parse Redis config reload message";
    const RECOVERY: &str = "Redis config reload messages decode again";
    let events = logs.events();
    let decode: Vec<_> = events
        .iter()
        .filter(|event| event.message == FAILURE || event.message == RECOVERY)
        .map(|event| (event.level, event.message.as_str()))
        .collect();
    assert_eq!(
        decode,
        [
            (Level::Warn, FAILURE),
            (Level::Debug, FAILURE),
            (Level::Debug, FAILURE),
            (Level::Info, RECOVERY),
            (Level::Warn, FAILURE),
            (Level::Info, RECOVERY),
        ]
    );
    assert!(!logs.text().contains("aster_drive"), "{}", logs.text());
    assert!(!logs.text().contains("not-json-canary"));
}

/// The endpoint's database scopes the reload channel: on one Redis server, a hint published by a
/// deployment on database 2 does not reach a subscriber on database 1, and one published on
/// database 1 does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deployments_on_different_databases_do_not_hear_each_other() {
    let _guard = redis_lock().lock().await;
    let redis = RedisTestContainer::start(test_suite()).await;
    let namespace = unique_namespace("com.asterforge.config.isolation");
    let on_database = |database: u32| {
        let (server, _) = redis.url().rsplit_once('/').expect("a database path");
        ConfigSyncConfig {
            backend: ConfigSyncBackend::Redis,
            endpoint: format!("{server}/{database}").into(),
        }
    };
    let subscriber =
        build_config_sync_runtime(&on_database(1), namespace.clone(), RuntimeId::generate())
            .expect("subscriber on database 1");
    let other_deployment =
        build_config_sync_runtime(&on_database(2), namespace.clone(), RuntimeId::generate())
            .expect("publisher on database 2");
    let same_deployment =
        build_config_sync_runtime(&on_database(1), namespace, RuntimeId::generate())
            .expect("publisher on database 1");
    let (reload_tx, mut reload_rx) = mpsc::unbounded_channel();
    let observations = Arc::new(Mutex::new(Vec::new()));
    let worker_observations = observations.clone();
    let connection_observer = move |observation| {
        worker_observations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(observation);
    };
    let shutdown = CancellationToken::new();
    let worker_shutdown = shutdown.clone();
    let worker = tokio::spawn(async move {
        subscriber
            .reload_subscription(
                no_rows(),
                || async { Ok(()) },
                move |message| {
                    let reload_tx = reload_tx.clone();
                    async move {
                        reload_tx.send(message).expect("reload receiver stays open");
                        Ok(())
                    }
                },
            )
            .connection_observer(&connection_observer)
            .run(worker_shutdown)
            .await
    });
    wait_for_connection_ready(&observations).await;

    other_deployment
        .publish_reload(["elsewhere"])
        .await
        .expect("publish on database 2");
    same_deployment
        .publish_reload(["here"])
        .await
        .expect("publish on database 1");
    let message = tokio::time::timeout(Duration::from_secs(5), reload_rx.recv())
        .await
        .expect("the database 1 hint arrives")
        .expect("reload channel stays open");
    assert_eq!(message.keys, vec!["here"]);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), reload_rx.recv())
            .await
            .is_err(),
        "nothing from database 2"
    );

    shutdown.cancel();
    worker
        .await
        .expect("subscriber task should not panic")
        .expect("subscriber should stop cleanly");
}
