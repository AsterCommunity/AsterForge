//! The periodic check of the stored configuration: lost notifications, what counts as a change,
//! failures, and what it costs. Time is paused, so a minute is exact.

use super::tests::{ScriptedConfigNotifier, SubscribeStep, TEST_NAMESPACE, TestReloadObserver};
use super::{
    CONFIG_CHECK_INTERVAL, ConfigChangeEvent, ConfigNotificationSource, ConfigReloadMessage,
    ConfigReloadWorkerConfig, run_config_reload_supervisor_with_observers,
};
use crate::{
    AsyncConfigStore, ConfigCoreError, ConfigSource, ConfigValueType, ConfigVisibility, Result,
    SystemConfigEntry,
};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tokio::time::{Duration, sleep};
use tokio_util::sync::CancellationToken;

fn entry(key: &str, value: &str) -> SystemConfigEntry {
    SystemConfigEntry {
        id: 1,
        key: key.to_string(),
        value: value.to_string(),
        value_type: ConfigValueType::String,
        requires_restart: false,
        is_sensitive: false,
        source: ConfigSource::System,
        visibility: ConfigVisibility::Private,
        category: "general".to_string(),
        description: "test config".to_string(),
        namespace: String::new(),
        updated_at: chrono::DateTime::UNIX_EPOCH,
        updated_by: None,
    }
}

fn unavailable() -> ConfigCoreError {
    ConfigCoreError::store(std::io::Error::other("the database is down"))
}

/// The stored table, and what the supervisor did with it.
#[derive(Default)]
pub(super) struct Table {
    rows: Mutex<Vec<SystemConfigEntry>>,
    reads: Mutex<usize>,
    failing_reads: Mutex<bool>,
    /// Committed by another instance while the next reconcile runs, after its own load.
    late_commit: Mutex<Option<SystemConfigEntry>>,
}

impl Table {
    fn commit(&self, entry: SystemConfigEntry) {
        let mut rows = self.rows.lock().unwrap();
        rows.retain(|row| row.key != entry.key);
        rows.push(entry);
    }

    pub(super) fn reads(&self) -> usize {
        *self.reads.lock().unwrap()
    }
}

#[async_trait::async_trait]
impl AsyncConfigStore for Table {
    async fn load_all(&self) -> Result<Vec<SystemConfigEntry>> {
        *self.reads.lock().unwrap() += 1;
        if *self.failing_reads.lock().unwrap() {
            return Err(unavailable());
        }
        Ok(self.rows.lock().unwrap().clone())
    }
}

#[derive(Default)]
struct Calls {
    reconciles: usize,
    reloads: Vec<ConfigReloadMessage>,
    failing_reloads: bool,
}

impl Calls {
    fn reloaded_keys(&self) -> Vec<Vec<String>> {
        self.reloads
            .iter()
            .map(|message| message.keys.clone())
            .collect()
    }
}

/// A running supervisor over `table`.
struct Subscriber {
    table: Arc<Table>,
    calls: Arc<Mutex<Calls>>,
    observer: Arc<TestReloadObserver>,
    notifications: broadcast::Sender<ConfigChangeEvent>,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<Result<()>>,
}

impl Subscriber {
    /// `connected` is whether the transport ever connects.
    async fn start(table: Table, connected: bool) -> Self {
        let table = Arc::new(table);
        let calls = Arc::new(Mutex::new(Calls::default()));
        let observer = Arc::new(TestReloadObserver::default());
        let (notifications, _) = broadcast::channel(16);
        let notifier = Arc::new(ScriptedConfigNotifier::new(
            connected.then(|| SubscribeStep::Channel(notifications.clone())),
        ));
        let shutdown = CancellationToken::new();
        let task = tokio::spawn({
            let (table, calls, observer, shutdown) = (
                table.clone(),
                calls.clone(),
                observer.clone(),
                shutdown.clone(),
            );
            async move {
                run_config_reload_supervisor_with_observers(
                    notifier,
                    ConfigReloadWorkerConfig::new(TEST_NAMESPACE, "local"),
                    shutdown,
                    table.as_ref(),
                    || {
                        calls.lock().unwrap().reconciles += 1;
                        let late_commit = table.late_commit.lock().unwrap().take();
                        if let Some(entry) = late_commit {
                            table.commit(entry);
                        }
                        async { Ok(()) }
                    },
                    |message| {
                        let mut calls = calls.lock().unwrap();
                        calls.reloads.push(message);
                        let failing = calls.failing_reloads;
                        async move { if failing { Err(unavailable()) } else { Ok(()) } }
                    },
                    Some(observer.as_ref()),
                    None,
                )
                .await
            }
        });
        sleep(Duration::from_millis(1)).await;
        Self {
            table,
            calls,
            observer,
            notifications,
            shutdown,
            task,
        }
    }

    fn reconciles(&self) -> usize {
        self.calls.lock().unwrap().reconciles
    }

    fn reloaded_keys(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().reloaded_keys()
    }

    async fn stop(self) {
        self.shutdown.cancel();
        self.task.await.unwrap().unwrap();
    }
}

fn table(rows: &[SystemConfigEntry]) -> Table {
    Table {
        rows: Mutex::new(rows.to_vec()),
        ..Table::default()
    }
}

/// At least one check, which runs no later than the interval after the one before it.
async fn one_interval() {
    sleep(CONFIG_CHECK_INTERVAL + Duration::from_millis(1)).await;
}

#[tokio::test(start_paused = true)]
async fn a_change_without_a_notification_is_applied_within_the_interval() {
    let subscriber = Subscriber::start(
        table(&[entry("cors", "*"), entry("title", "a"), entry("old", "x")]),
        true,
    )
    .await;
    assert_eq!(subscriber.reconciles(), 1);

    // All rows keep the same `updated_at`, and a removed one leaves nothing to date.
    subscriber.table.commit(entry("cors", "https://a.example"));
    subscriber.table.commit(entry("added", "1"));
    subscriber
        .table
        .rows
        .lock()
        .unwrap()
        .retain(|row| row.key != "old");
    one_interval().await;
    assert_eq!(subscriber.reloaded_keys(), [["added", "cors", "old"]]);
    {
        let calls = subscriber.calls.lock().unwrap();
        assert_eq!(calls.reconciles, 1, "only the changed keys are reloaded");
        assert_eq!(calls.reloads[0].namespace, TEST_NAMESPACE);
        assert_eq!(
            calls.reloads[0].source,
            ConfigNotificationSource::Other("periodic_check".to_string())
        );
    }
    let observations = subscriber.observer.snapshot();
    assert_eq!(observations.len(), 1);
    assert_eq!(observations[0].source, "periodic_check");
    assert_eq!(
        (observations[0].status, observations[0].changed_keys),
        ("ok", 3)
    );

    sleep(CONFIG_CHECK_INTERVAL * 5).await;
    assert_eq!(subscriber.reloaded_keys().len(), 1, "applied once");
    subscriber.stop().await;
}

/// Reads are the only cost: one to start, then one per 48 to 60 seconds.
#[tokio::test(start_paused = true)]
async fn an_unchanged_configuration_costs_one_read_per_interval_and_no_callback() {
    let subscriber = Subscriber::start(table(&[entry("cors", "*")]), true).await;
    assert_eq!(subscriber.table.reads(), 1);
    sleep(CONFIG_CHECK_INTERVAL * 60).await;
    let checks = subscriber.table.reads() - 1;
    assert!((60..=75).contains(&checks), "{checks}");
    assert_eq!(subscriber.reconciles(), 1);
    assert!(subscriber.reloaded_keys().is_empty());
    assert!(subscriber.observer.snapshot().is_empty());
    subscriber.stop().await;
}

/// Writing the same value again moves only the bookkeeping columns. A restart-only change is
/// reported once, although no cache applies it before the restart.
#[tokio::test(start_paused = true)]
async fn bookkeeping_is_no_change_and_a_restart_only_change_is_reported_once() {
    let restart_only = |value| SystemConfigEntry {
        requires_restart: true,
        ..entry("port", value)
    };
    let subscriber =
        Subscriber::start(table(&[entry("cors", "*"), restart_only("80")]), true).await;
    subscriber.table.commit(SystemConfigEntry {
        updated_at: chrono::DateTime::UNIX_EPOCH + chrono::TimeDelta::days(1),
        updated_by: Some(7),
        ..entry("cors", "*")
    });
    one_interval().await;
    assert!(subscriber.reloaded_keys().is_empty());
    subscriber.table.commit(restart_only("81"));
    sleep(CONFIG_CHECK_INTERVAL * 5).await;
    assert_eq!(subscriber.reloaded_keys(), [["port"]]);
    subscriber.stop().await;
}

/// The rows are read before the reconcile. Read after it, a change committed in between would
/// count as applied and never be found.
#[tokio::test(start_paused = true)]
async fn a_change_committed_during_the_reconcile_is_found_by_the_next_check() {
    let table = table(&[entry("cors", "*")]);
    *table.late_commit.lock().unwrap() = Some(entry("cors", "https://a.example"));
    let subscriber = Subscriber::start(table, true).await;
    assert_eq!(subscriber.reconciles(), 1);
    one_interval().await;
    assert_eq!(subscriber.reloaded_keys(), [["cors"]]);
    subscriber.stop().await;
}

/// A notified reload for one key does not count as applying another key's lost change.
#[tokio::test(start_paused = true)]
async fn a_notification_for_another_key_does_not_hide_a_lost_change() {
    let subscriber =
        Subscriber::start(table(&[entry("cors", "*"), entry("title", "a")]), true).await;
    subscriber.table.commit(entry("cors", "https://a.example"));
    subscriber.table.commit(entry("title", "b"));
    subscriber
        .notifications
        .send(ConfigChangeEvent::Reload(ConfigReloadMessage::new(
            TEST_NAMESPACE,
            "remote",
            ["title"],
            ConfigNotificationSource::Api,
        )))
        .unwrap();
    one_interval().await;
    assert_eq!(
        subscriber.reloaded_keys(),
        [vec!["title"], vec!["cors", "title"]]
    );
    subscriber.stop().await;
}

/// A failed check, at the read or in the callback, becomes the pending full reconcile every
/// other reload failure becomes, with its backoff.
#[tokio::test(start_paused = true)]
async fn a_failed_check_is_retried_as_a_full_reconcile() {
    for failing_read in [true, false] {
        let subscriber = Subscriber::start(table(&[entry("cors", "*")]), true).await;
        subscriber.table.commit(entry("cors", "https://a.example"));
        *subscriber.table.failing_reads.lock().unwrap() = failing_read;
        subscriber.calls.lock().unwrap().failing_reloads = !failing_read;
        one_interval().await;
        assert_eq!(subscriber.reloaded_keys().len(), usize::from(!failing_read));
        *subscriber.table.failing_reads.lock().unwrap() = false;
        sleep(Duration::from_secs(31)).await;
        assert_eq!(subscriber.reconciles(), 2, "failing read: {failing_read}");
        sleep(CONFIG_CHECK_INTERVAL * 3).await;
        assert_eq!(subscriber.reconciles(), 2);
        assert_eq!(
            subscriber.reloaded_keys().len(),
            usize::from(!failing_read),
            "the reconcile applied the change"
        );
        subscriber.stop().await;
    }
}

/// With the transport down from the start, the first check reconciles and later ones compare.
#[tokio::test(start_paused = true)]
async fn the_check_runs_while_the_transport_is_down() {
    let subscriber = Subscriber::start(table(&[entry("cors", "*")]), false).await;
    assert_eq!((subscriber.reconciles(), subscriber.table.reads()), (0, 0));
    one_interval().await;
    assert_eq!(subscriber.reconciles(), 1);
    subscriber.table.commit(entry("cors", "https://a.example"));
    one_interval().await;
    assert_eq!(subscriber.reconciles(), 1);
    assert_eq!(subscriber.reloaded_keys(), [["cors"]]);
    subscriber.stop().await;
}
