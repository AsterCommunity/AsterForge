//! The periodic check of the stored configuration: lost notifications, what counts as a change,
//! failures, and what it costs. Time is paused, so every wait is exact.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use super::tests::{
    ScriptedConfigNotifier, SubscribeStep, TEST_NAMESPACE, TestReloadObserver, rid, runtime,
};
use super::{
    CONFIG_CHECK_INTERVAL, ConfigCheck, ConfigReloadMessage, ConfigReloadSource, ConfigReloadStatus,
};
use crate::{
    ConfigCoreError, Result,
    system::{
        AsyncConfigStore, ConfigSource, ConfigValueType, ConfigVisibility, SyncRuntimeConfig,
        SystemConfigEntry,
    },
};
use aster_forge_logging::test_support::CapturedLogs;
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

/// The stored table, this process's cache of it, and what the supervisor did with them.
pub(super) struct Table {
    rows: Mutex<Vec<SystemConfigEntry>>,
    cache: SyncRuntimeConfig<()>,
    reads: Mutex<usize>,
    failing_reads: Mutex<bool>,
    failing_reconciles: Mutex<bool>,
    read_time: Mutex<Duration>,
    /// Committed by another instance right after the next load of a callback.
    late_commit: Mutex<Option<SystemConfigEntry>>,
}

impl Default for Table {
    fn default() -> Self {
        Self {
            rows: Mutex::default(),
            cache: SyncRuntimeConfig::<()>::new(),
            reads: Mutex::default(),
            failing_reads: Mutex::default(),
            failing_reconciles: Mutex::default(),
            read_time: Mutex::default(),
            late_commit: Mutex::default(),
        }
    }
}

impl Table {
    fn commit(&self, entry: SystemConfigEntry) {
        let mut rows = self.rows.lock().unwrap();
        rows.retain(|row| row.key != entry.key);
        rows.push(entry);
    }

    fn delete(&self, key: &str) {
        self.rows.lock().unwrap().retain(|row| row.key != key);
    }

    pub(super) fn reads(&self) -> usize {
        *self.reads.lock().unwrap()
    }

    pub(super) fn check(&self) -> ConfigCheck<'_> {
        ConfigCheck {
            store: self,
            cache: &self.cache,
        }
    }

    /// What a product callback does: it loads every row into the cache.
    fn load_into_cache(&self) {
        let rows = self.rows.lock().unwrap().clone();
        self.cache.replace(rows);
        let late_commit = self.late_commit.lock().unwrap().take();
        if let Some(entry) = late_commit {
            self.commit(entry);
        }
    }
}

#[async_trait::async_trait]
impl AsyncConfigStore for Table {
    async fn load_all(&self) -> Result<Vec<SystemConfigEntry>> {
        *self.reads.lock().unwrap() += 1;
        let read_time = *self.read_time.lock().unwrap();
        sleep(read_time).await;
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
    notifications: broadcast::Sender<ConfigReloadMessage>,
    shutdown: CancellationToken,
    logs: CapturedLogs,
    task: tokio::task::JoinHandle<Result<()>>,
}

/// Whether the scripted transport ever connects.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Transport {
    Connects,
    Down,
}

impl Subscriber {
    /// `transport` is whether the transport ever connects.
    async fn start(table: Table, transport: Transport) -> Self {
        let table = Arc::new(table);
        let calls = Arc::new(Mutex::new(Calls::default()));
        let observer = Arc::new(TestReloadObserver::default());
        let (notifications, _) = broadcast::channel(16);
        let notifier = Arc::new(ScriptedConfigNotifier::new(
            (transport == Transport::Connects)
                .then(|| SubscribeStep::Channel(notifications.clone())),
        ));
        let shutdown = CancellationToken::new();
        let logs = CapturedLogs::new();
        let task = tokio::spawn({
            let (table, calls, observer, shutdown) = (
                table.clone(),
                calls.clone(),
                observer.clone(),
                shutdown.clone(),
            );
            let capture = logs.clone();
            let supervisor = async move {
                runtime(notifier, TEST_NAMESPACE, "local")
                    .reload_subscription(
                        table.check(),
                        || {
                            calls.lock().unwrap().reconciles += 1;
                            let failing = *table.failing_reconciles.lock().unwrap();
                            if !failing {
                                table.load_into_cache();
                            }
                            async move { if failing { Err(unavailable()) } else { Ok(()) } }
                        },
                        |message| {
                            let mut calls = calls.lock().unwrap();
                            calls.reloads.push(message);
                            let failing = calls.failing_reloads;
                            if !failing {
                                table.load_into_cache();
                            }
                            async move { if failing { Err(unavailable()) } else { Ok(()) } }
                        },
                    )
                    .reload_observer(observer.as_ref())
                    .run(shutdown)
                    .await
            };
            async move { capture.capture_future(supervisor).await }
        });
        sleep(Duration::from_millis(1)).await;
        Self {
            table,
            calls,
            observer,
            notifications,
            shutdown,
            logs,
            task,
        }
    }

    /// Another instance's notification for `key`, handled.
    async fn notify(&self, key: &str) {
        self.notifications
            .send(ConfigReloadMessage::new(
                TEST_NAMESPACE,
                rid("remote"),
                [key],
            ))
            .unwrap();
        sleep(Duration::from_millis(1)).await;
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

const NO_RELOADS: [Vec<String>; 0] = [];

/// At least one check, which runs no later than the interval after the one before it.
async fn one_interval() {
    sleep(CONFIG_CHECK_INTERVAL + Duration::from_millis(1)).await;
}

#[tokio::test(start_paused = true)]
async fn a_change_without_a_notification_is_applied_within_the_interval() {
    let subscriber = Subscriber::start(
        table(&[entry("cors", "*"), entry("title", "a"), entry("old", "x")]),
        Transport::Connects,
    )
    .await;
    assert_eq!(subscriber.reconciles(), 1);

    // All rows keep the same `updated_at`, and a removed one leaves nothing to date.
    subscriber.table.commit(entry("cors", "https://a.example"));
    subscriber.table.commit(entry("added", "1"));
    subscriber.table.delete("old");
    one_interval().await;
    assert_eq!(subscriber.reloaded_keys(), [["added", "cors", "old"]]);
    {
        let calls = subscriber.calls.lock().unwrap();
        assert_eq!(calls.reconciles, 1, "only the changed keys are reloaded");
        assert_eq!(calls.reloads[0].namespace, TEST_NAMESPACE);
        assert_eq!(
            calls.reloads[0].origin_runtime_id,
            rid("local"),
            "the check's reload carries this process's own id"
        );
    }
    let observations = subscriber.observer.snapshot();
    assert_eq!(observations.len(), 1);
    assert_eq!(observations[0].source, ConfigReloadSource::PeriodicCheck);
    assert_eq!(observations[0].source.as_label(), "periodic_check");
    assert_eq!(
        (observations[0].status, observations[0].changed_keys),
        (ConfigReloadStatus::Ok, 3)
    );

    sleep(CONFIG_CHECK_INTERVAL * 5).await;
    assert_eq!(subscriber.reloaded_keys().len(), 1, "applied once");
    subscriber.stop().await;
}

/// Reads are the only cost: one per 144 to 180 seconds.
#[tokio::test(start_paused = true)]
async fn an_unchanged_configuration_costs_one_read_per_interval_and_no_callback() {
    let subscriber = Subscriber::start(table(&[entry("cors", "*")]), Transport::Connects).await;
    assert_eq!(subscriber.table.reads(), 0);
    sleep(CONFIG_CHECK_INTERVAL * 60).await;
    let checks = subscriber.table.reads();
    assert!((59..=75).contains(&checks), "{checks}");
    assert_eq!(subscriber.reconciles(), 1);
    assert_eq!(subscriber.reloaded_keys(), NO_RELOADS);
    assert_eq!(subscriber.observer.snapshot().len(), 0);
    subscriber.stop().await;
}

/// Writing the same value again moves only the bookkeeping columns, and no reload applies a
/// restart-only change before the restart.
#[tokio::test(start_paused = true)]
async fn bookkeeping_and_restart_only_changes_are_not_reloaded() {
    let restart_only = |value| SystemConfigEntry {
        requires_restart: true,
        ..entry("port", value)
    };
    let subscriber = Subscriber::start(
        table(&[entry("cors", "*"), restart_only("80")]),
        Transport::Connects,
    )
    .await;
    subscriber.table.commit(SystemConfigEntry {
        updated_at: chrono::DateTime::UNIX_EPOCH + chrono::TimeDelta::days(1),
        updated_by: Some(7),
        ..entry("cors", "*")
    });
    subscriber.table.commit(restart_only("81"));
    sleep(CONFIG_CHECK_INTERVAL * 5).await;
    assert_eq!(subscriber.reloaded_keys(), NO_RELOADS);
    subscriber.stop().await;
}

/// A change that arrived and was then undone leaves the table as it was before both. Only the
/// cache shows that the undo was lost.
#[tokio::test(start_paused = true)]
async fn an_undone_change_is_found_when_only_the_undo_was_lost() {
    let subscriber = Subscriber::start(
        table(&[entry("cors", "https://a.example")]),
        Transport::Connects,
    )
    .await;
    subscriber.table.commit(entry("cors", "*"));
    subscriber.table.commit(entry("added", "1"));
    subscriber.notify("cors").await;
    assert_eq!(subscriber.table.cache.snapshot().get("cors"), Some("*"));

    subscriber.table.commit(entry("cors", "https://a.example"));
    subscriber.table.delete("added");
    one_interval().await;
    assert_eq!(
        subscriber.reloaded_keys(),
        [vec!["cors"], vec!["added", "cors"]]
    );
    assert_eq!(
        subscriber.table.cache.snapshot().get("cors"),
        Some("https://a.example")
    );
    assert_eq!(subscriber.table.cache.snapshot().get("added"), None);
    subscriber.stop().await;
}

/// The same for this process's own write, which the supervisor never sees.
#[tokio::test(start_paused = true)]
async fn another_instances_undo_of_a_local_write_is_found() {
    let subscriber = Subscriber::start(
        table(&[entry("cors", "https://a.example")]),
        Transport::Connects,
    )
    .await;
    subscriber.table.cache.apply(entry("cors", "*"));
    one_interval().await;
    assert_eq!(subscriber.reloaded_keys(), [["cors"]]);
    assert_eq!(
        subscriber.table.cache.snapshot().get("cors"),
        Some("https://a.example")
    );
    subscriber.stop().await;
}

/// A change committed after a callback loaded the rows is not part of what it applied.
#[tokio::test(start_paused = true)]
async fn a_change_committed_during_the_reconcile_is_found_by_the_next_check() {
    let table = table(&[entry("cors", "*")]);
    *table.late_commit.lock().unwrap() = Some(entry("cors", "https://a.example"));
    let subscriber = Subscriber::start(table, Transport::Connects).await;
    assert_eq!(subscriber.reconciles(), 1);
    one_interval().await;
    assert_eq!(subscriber.reloaded_keys(), [["cors"]]);
    subscriber.stop().await;
}

/// A failed read missed nothing, so no callback runs: the check alone is retried, with the
/// supervisor's backoff, and logged as one failure run.
#[tokio::test(start_paused = true)]
async fn a_failed_read_retries_only_the_check() {
    use aster_forge_logging::Level;

    let subscriber = Subscriber::start(table(&[entry("cors", "*")]), Transport::Connects).await;
    subscriber.table.commit(entry("cors", "https://a.example"));
    *subscriber.table.failing_reads.lock().unwrap() = true;
    one_interval().await;
    // The first 7 waits (at most 250 ms, doubling) end within 32 seconds, later ones take 15 to
    // 30 seconds.
    sleep(Duration::from_mins(10)).await;
    let reads = subscriber.table.reads();
    assert!((25..=60).contains(&reads), "{reads}");
    assert_eq!(subscriber.reconciles(), 1, "only the one after connecting");
    assert_eq!(subscriber.reloaded_keys(), NO_RELOADS);

    *subscriber.table.failing_reads.lock().unwrap() = false;
    sleep(Duration::from_secs(31)).await;
    assert_eq!(subscriber.reloaded_keys(), [["cors"]]);
    assert_eq!(subscriber.reconciles(), 1);

    let events = subscriber.logs.events();
    let failures: Vec<_> = events
        .iter()
        .filter(|event| event.field("operation") == Some("periodic_check"))
        .map(|event| event.level)
        .collect();
    assert_eq!(failures[0], Level::Warn);
    assert!(failures[1..].iter().all(|level| *level == Level::Debug));
    let recovered = events
        .iter()
        .filter(|event| event.message == "runtime config reload recovered")
        .count();
    assert_eq!(recovered, 1, "{}", subscriber.logs.text());
    subscriber.stop().await;
}

/// A failed callback may have applied a part, so it becomes the pending full reconcile.
#[tokio::test(start_paused = true)]
async fn a_failed_reload_is_retried_as_a_full_reconcile() {
    let subscriber = Subscriber::start(table(&[entry("cors", "*")]), Transport::Connects).await;
    subscriber.table.commit(entry("cors", "https://a.example"));
    subscriber.calls.lock().unwrap().failing_reloads = true;
    one_interval().await;
    sleep(Duration::from_secs(1)).await;
    assert_eq!(subscriber.reconciles(), 2);
    sleep(CONFIG_CHECK_INTERVAL * 3).await;
    assert_eq!(subscriber.reconciles(), 2);
    assert_eq!(subscriber.reloaded_keys(), [["cors"]]);
    subscriber.stop().await;
}

/// The pending full reconcile loads everything, so a check meanwhile would only add a read.
#[tokio::test(start_paused = true)]
async fn no_check_runs_while_a_reconcile_retry_is_pending() {
    let table = table(&[entry("cors", "*")]);
    *table.failing_reconciles.lock().unwrap() = true;
    let subscriber = Subscriber::start(table, Transport::Connects).await;
    sleep(CONFIG_CHECK_INTERVAL * 5).await;
    assert!(subscriber.reconciles() > 5);
    assert_eq!(subscriber.table.reads(), 0);

    *subscriber.table.failing_reconciles.lock().unwrap() = false;
    sleep(CONFIG_CHECK_INTERVAL * 2).await;
    assert!(subscriber.table.reads() > 0, "checks resume");
    subscriber.stop().await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_cancels_a_running_check() {
    let table = table(&[entry("cors", "*")]);
    *table.read_time.lock().unwrap() = Duration::from_hours(1);
    let subscriber = Subscriber::start(table, Transport::Connects).await;
    one_interval().await;
    assert_eq!(subscriber.table.reads(), 1);
    tokio::time::timeout(Duration::from_secs(1), subscriber.stop())
        .await
        .expect("the read is dropped");
}

/// The startup snapshot is checked too: no connection, so no reconcile.
#[tokio::test(start_paused = true)]
async fn the_check_runs_while_the_transport_is_down() {
    let table = table(&[entry("cors", "*")]);
    table.load_into_cache();
    let subscriber = Subscriber::start(table, Transport::Down).await;
    subscriber.table.commit(entry("cors", "https://a.example"));
    one_interval().await;
    assert_eq!(subscriber.reconciles(), 0);
    assert_eq!(subscriber.reloaded_keys(), [["cors"]]);
    subscriber.stop().await;
}

/// A read slower than the interval does not make the next check due at once: the wait starts
/// when the check ends, and notifications are handled in it.
#[tokio::test(start_paused = true)]
async fn slow_reads_leave_time_for_notifications() {
    let table = table(&[entry("cors", "*")]);
    *table.read_time.lock().unwrap() = CONFIG_CHECK_INTERVAL * 2;
    let subscriber = Subscriber::start(table, Transport::Connects).await;
    one_interval().await;
    assert_eq!(subscriber.table.reads(), 1);
    subscriber.notify("cors").await;
    assert_eq!(subscriber.reloaded_keys(), NO_RELOADS, "still reading");
    // The read ends 504 to 540 seconds after the start, the next one starts 144 seconds later at
    // the earliest.
    sleep(CONFIG_CHECK_INTERVAL * 2 + Duration::from_secs(1)).await;
    assert_eq!(subscriber.reloaded_keys(), [["cors"]]);
    assert_eq!(subscriber.table.reads(), 1);
    subscriber.stop().await;
}
