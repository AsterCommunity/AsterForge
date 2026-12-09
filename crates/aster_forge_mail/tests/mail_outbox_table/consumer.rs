//! The outbox's dispatcher as a task consumer (#452, #100): an enqueue wakes it, it sends at most
//! its concurrency at once, a claim it never started is released unsent, and a mail costs one
//! claim and one mark besides its share of the listing.

use std::sync::atomic::{AtomicUsize, Ordering};

use aster_forge_db::DbQueryKind::{Select, Update};
use aster_forge_db::testing::statement_log::LoggedStatement::Succeeded;
use aster_forge_db::testing::statement_log::StatementLog;
use aster_forge_tasks::{
    TaskConsumer as _, TaskConsumerConfig, TaskRuntimeStatus, run_task_consumer,
};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::*;

/// The product side for the runner: sends with the fixed rendering once `gate` lets it, and
/// counts the deliveries in flight.
struct GatedHandler {
    sender: Arc<dyn MailSender>,
    concurrency: usize,
    gate: Arc<Semaphore>,
    in_flight: Arc<AtomicUsize>,
    most_in_flight: Arc<AtomicUsize>,
}

impl GatedHandler {
    fn new(sender: &Arc<dyn MailSender>, concurrency: usize, open: bool) -> Self {
        Self {
            sender: Arc::clone(sender),
            concurrency,
            gate: Arc::new(Semaphore::new(if open {
                Semaphore::MAX_PERMITS
            } else {
                0
            })),
            in_flight: Arc::new(AtomicUsize::new(0)),
            most_in_flight: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl MailOutboxHandler for GatedHandler {
    type Error = TestDispatchError;

    fn sender(&self) -> Arc<dyn MailSender> {
        Arc::clone(&self.sender)
    }

    async fn deliver(&self, delivery: Delivery) -> Result<(), TestDispatchError> {
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_in_flight.fetch_max(now, Ordering::SeqCst);
        let permit = self.gate.acquire().await.expect("the gate stays open");
        permit.forget();
        let sent = send(delivery).await;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        sent
    }

    async fn on_sent(&self, _context: MailOutboxDispatchContext, _attempt: i32, _subject: String) {}

    async fn on_failed(&self, _context: MailOutboxDispatchContext, _attempt: i32, _error: String) {}

    fn concurrency(&self) -> usize {
        self.concurrency
    }

    fn poll_interval(&self) -> std::time::Duration {
        // Long enough that only a wakeup gets a mail out within the test.
        std::time::Duration::from_hours(1)
    }

    fn idle_max_interval(&self) -> std::time::Duration {
        std::time::Duration::from_hours(1)
    }
}

/// Waits (real time, bounded) until `done` holds.
async fn until(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while !done() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

/// A runner of `consumer` until the returned token is cancelled.
fn spawn_runner(
    consumer: MailOutboxConsumer<GatedHandler>,
    status: TaskRuntimeStatus,
) -> (
    CancellationToken,
    tokio::task::JoinHandle<aster_forge_tasks::TaskConsumerReport>,
) {
    let stop = CancellationToken::new();
    let runner = tokio::spawn(run_task_consumer(
        consumer,
        stop.clone(),
        TaskConsumerConfig::default(),
        status,
    ));
    let runner = tokio::spawn(async move { runner.await.expect("runner").expect("report") });
    (stop, runner)
}

/// A mail enqueued after the runner went idle goes out at the wakeup the product sends after its
/// commit, long before the next poll (an hour away).
pub(super) async fn an_enqueue_wakes_the_runner(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store =
        MailOutboxStore::connect_with(&ready_at(&db, &clock).await, instance()).expect("store");
    let sender = memory_sender();
    let wakeup = TaskWakeup::default();
    let consumer = MailOutboxConsumer::new(
        store.clone(),
        threshold_config(),
        GatedHandler::new(&sender, 4, true),
        wakeup.clone(),
    );
    let status = TaskRuntimeStatus::default();
    let (stop, runner) = spawn_runner(consumer, status.clone());
    until("the runner made its startup claim", || status.ready()).await;

    let _queued = enqueue(&store, &db, request("woken@example.com"))
        .await
        .expect("enqueue")
        .created();
    wakeup.notify();
    until("the mail went out", || captured(&sender).len() == 1).await;
    stop.cancel();
    let report = runner.await.expect("runner task");
    assert_eq!(report.stats.succeeded, 1, "{:?}", report.stats);
    assert_eq!(store.count_active().await.expect("count"), 0);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// With three due mails and a concurrency of two, two deliveries run at once and the third
/// waits for a free slot; all three go out.
pub(super) async fn the_runner_sends_at_most_its_concurrency(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store =
        MailOutboxStore::connect_with(&ready_at(&db, &clock).await, instance()).expect("store");
    let mut ids = Vec::new();
    for to in ["a@example.com", "b@example.com", "c@example.com"] {
        ids.push(
            enqueue(&store, &db, request(to))
                .await
                .expect("enqueue")
                .created()
                .id,
        );
    }
    let sender = memory_sender();
    let handler = GatedHandler::new(&sender, 2, false);
    let (gate, in_flight, most_in_flight) = (
        Arc::clone(&handler.gate),
        Arc::clone(&handler.in_flight),
        Arc::clone(&handler.most_in_flight),
    );
    let consumer = MailOutboxConsumer::new(
        store.clone(),
        threshold_config(),
        handler,
        TaskWakeup::default(),
    );
    let status = TaskRuntimeStatus::default();
    let (stop, runner) = spawn_runner(consumer, status.clone());
    until("two deliveries started", || {
        in_flight.load(Ordering::SeqCst) == 2
    })
    .await;
    // The third stays unstarted while both slots are taken.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(in_flight.load(Ordering::SeqCst), 2);
    assert_eq!(status.active(), 2);
    // The runner claimed only what it had slots for: the third row is still pending.
    let mut statuses = Vec::new();
    for id in &ids {
        statuses.push(fresh_entry(&db, *id).await.status);
    }
    statuses.sort_by_key(|status| format!("{status:?}"));
    assert_eq!(
        statuses,
        [
            MailOutboxStatus::Pending,
            MailOutboxStatus::Processing,
            MailOutboxStatus::Processing
        ]
    );
    gate.add_permits(3);
    until("all three went out", || captured(&sender).len() == 3).await;
    stop.cancel();
    let report = runner.await.expect("runner task");
    assert_eq!(report.stats.succeeded, 3, "{:?}", report.stats);
    assert_eq!(
        most_in_flight.load(Ordering::SeqCst),
        2,
        "never more than two at once"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A claim the runner never started is released unsent: due again at once, its attempt count
/// unchanged, its deadline cleared.
pub(super) async fn an_unstarted_claim_is_released(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store =
        MailOutboxStore::connect_with(&ready_at(&db, &clock).await, instance()).expect("store");
    let row = enqueue(&store, &db, request("unstarted@example.com"))
        .await
        .expect("enqueue")
        .created();
    let sender = memory_sender();
    let consumer = MailOutboxConsumer::new(
        store.clone(),
        threshold_config(),
        GatedHandler::new(&sender, 4, true),
        TaskWakeup::default(),
    );
    let claimed = consumer.claim(4).await.expect("claim");
    assert_eq!(claimed.len(), 1);
    assert_eq!(
        fresh_entry(&db, row.id).await.status,
        MailOutboxStatus::Processing
    );
    let released_at = instant() + Duration::seconds(5);
    clock.set(released_at);
    for claim in claimed {
        consumer.release_unstarted(claim).await.expect("release");
    }
    let released = fresh_entry(&db, row.id).await;
    assert_eq!(
        (
            released.status,
            released.attempt_count,
            released.next_attempt_at,
            released.claim_stale_at,
        ),
        (MailOutboxStatus::Retry, 0, released_at, None)
    );
    assert!(captured(&sender).is_empty(), "nothing sent");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A mail costs two statements (#452): its single-statement claim and its mark, besides one
/// listing for the batch. Transaction control is not in the log, and none is used.
pub(super) async fn a_mail_costs_a_claim_and_a_mark(backend: Backend) {
    let (database, db) = backend.open().await;
    let log = Arc::new(StatementLog::default());
    let handles = aster_forge_db::Database::connect(&aster_forge_db::DatabaseConfig {
        url: database.url().into(),
        pool_size: 1,
        retry_count: 0,
    })
    .metrics(log.clone())
    .open()
    .await
    .expect("recorded connection");
    let clock = ManualClock::new(instant());
    let store =
        MailOutboxStore::connect_with(&ready_at(handles.writer(), &clock).await, instance())
            .expect("store");
    for to in ["a@example.com", "b@example.com"] {
        let _queued = enqueue(&store, &db, request(to))
            .await
            .expect("enqueue")
            .created();
    }
    let sender = memory_sender();
    let consumer = MailOutboxConsumer::new(
        store,
        threshold_config(),
        GatedHandler::new(&sender, 4, true),
        TaskWakeup::default(),
    );
    log.clear();
    let claimed = consumer.claim(4).await.expect("claim");
    assert_eq!(claimed.len(), 2);
    assert_eq!(
        log.take(),
        [Succeeded(Select), Succeeded(Update), Succeeded(Update)],
        "one listing, then one claim statement per mail"
    );
    for claim in claimed {
        let outcome = consumer
            .execute(claim, CancellationToken::new())
            .await
            .expect("execute");
        assert_eq!(outcome.succeeded, 1);
        assert_eq!(log.take(), [Succeeded(Update)], "one mark per mail");
    }
    assert_eq!(captured(&sender).len(), 2);
    handles.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}
