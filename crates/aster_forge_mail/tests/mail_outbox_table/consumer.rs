//! The outbox's dispatcher as a task consumer (#452, #100): an enqueue wakes it, it sends at most
//! its concurrency at once, a claim it never started is released unsent, and a mail costs one
//! claim and one mark besides its share of the listing.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use std::sync::atomic::{AtomicUsize, Ordering};

use aster_forge_db::DbQueryKind::{Select, Update};
use aster_forge_db::testing::statement_log::LoggedStatement::Succeeded;
use aster_forge_db::testing::statement_log::StatementLog;
use aster_forge_runtime::RuntimeComponentRegistry;
use aster_forge_tasks::{TaskConsumer as _, TaskConsumerConfig, TaskRuntimeStatus};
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
    /// A handler whose sends wait for one of the gate's `permits` each.
    fn new(sender: &Arc<dyn MailSender>, concurrency: usize, permits: usize) -> Self {
        Self {
            sender: Arc::clone(sender),
            concurrency,
            gate: Arc::new(Semaphore::new(permits)),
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

/// A runtime that runs `consumer` as its component (#605) until [`Runner::shutdown`], and the
/// runner's status. The service's end stops claiming; the shutdown lets running deliveries
/// finish, joins the runner and drains.
fn spawn_runner(consumer: &MailOutboxConsumer<GatedHandler>) -> (Runner, TaskRuntimeStatus) {
    let component = consumer.component(TaskConsumerConfig::default(), &[]);
    let status = component.status();
    (Runner::run(component), status)
}

/// A running runtime with a service that ends when [`Self::shutdown`] is called.
struct Runner {
    stop: tokio::sync::oneshot::Sender<()>,
    run: tokio::task::JoinHandle<Result<(), aster_forge_runtime::AsterRuntimeError>>,
}

/// Builds the runtime future and its service-stop sender without spawning it, so a test can
/// poll it inside a pause-point `Scenario` task (shutdown phases run inline in this future).
fn prepare_runtime(
    components: impl aster_forge_runtime::RuntimeComponentBundle + Send + 'static,
) -> (
    tokio::sync::oneshot::Sender<()>,
    impl std::future::Future<Output = Result<(), aster_forge_runtime::AsterRuntimeError>>
    + Send
    + 'static,
) {
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let run = aster_forge_runtime::AsterRuntime::builder()
        .component(aster_forge_runtime::RuntimeServiceComponent::new(
            "service",
            aster_forge_runtime::RuntimeComponentKind::Core,
            async move {
                let _ = stopped.await;
            },
            CancellationToken::new(),
            || async {},
        ))
        .component(components)
        .run();
    (stop, run)
}

impl Runner {
    fn run(components: impl aster_forge_runtime::RuntimeComponentBundle + Send + 'static) -> Self {
        let (stop, run) = prepare_runtime(components);
        Self {
            stop,
            run: tokio::spawn(run),
        }
    }

    async fn shutdown(self) -> Result<(), aster_forge_runtime::AsterRuntimeError> {
        let _ = self.stop.send(());
        self.run.await.expect("runtime task")
    }
}

/// A mail enqueued after the runner went idle goes out at the wakeup the create's own commit
/// sends, long before the next poll (an hour away).
pub(super) async fn an_enqueue_wakes_the_runner(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let sender = memory_sender();
    let consumer = MailOutboxConsumer::new(
        store.clone(),
        threshold_config(),
        GatedHandler::new(&sender, 4, Semaphore::MAX_PERMITS),
    );
    // What the product keeps for the transaction's `MailOutboxWake` (#605).
    let wakeup = consumer.wakeup().clone();
    let (runner, status) = spawn_runner(&consumer);
    until("the runner made its startup claim", || status.ready()).await;

    let _ = transaction::with_transaction_effects(
        &db,
        MailOutboxWake::new(wakeup),
        async |txn, wake| {
            store
                .create_in(txn, request("woken@example.com"), wake)
                .await
        },
    )
    .await
    .expect("enqueue");
    until("the mail went out", || captured(&sender).len() == 1).await;
    runner.shutdown().await.expect("clean shutdown");
    assert_eq!(store.count_active().await.expect("count"), 0);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// What the combined test's audit lifecycle entries see: the sender, and the events.
struct Witness {
    sender: MemoryMailSender,
    events: Arc<std::sync::Mutex<Vec<String>>>,
}

/// The audit component's lifecycle entries in the combined test: the shutdown entry records how
/// many mails were sent when it was built.
#[expect(
    clippy::unnecessary_wraps,
    reason = "the signature is `aster_forge_audit::LifecycleRecord<Witness>`"
)]
fn witness_entry(
    witness: &Witness,
    event: aster_forge_audit::ServerLifecycle,
) -> Option<aster_forge_audit::AuditLogCreate> {
    if event == aster_forge_audit::ServerLifecycle::Shutdown {
        witness.events.lock().unwrap().push(format!(
            "audit shutdown record after {} mails",
            witness.sender.messages().len()
        ));
    }
    Some(aster_forge_audit::AuditLogCreate {
        idempotency_key: fresh_key(),
        user_id: 0,
        action: "server_lifecycle".into(),
        entity_type: "system".into(),
        entity_id: None,
        entity_name: None,
        details: None,
        ip_address: None,
        user_agent: None,
    })
}

/// The mail store and an audit writer over one database migrated for both.
async fn mail_and_audit(
    db: &DatabaseConnection,
) -> (
    MailOutboxStore,
    aster_forge_db::DbHandles,
    Arc<aster_forge_audit::AuditWriter>,
) {
    let ready = aster_forge_db_migration::run_product_migrations::<common::NoProduct>(
        db,
        aster_forge_db_migration::ForgeMigrations::new()
            .extend(aster_forge_mail::migrations())
            .extend(aster_forge_audit::migrations()),
        &common::lock(),
        aster_forge_db::clock::Clock::new(Arc::new(ManualClock::new(instant()))),
    )
    .await
    .expect("migrate");
    let store = MailOutboxStore::connect(&ready, instance()).expect("store");
    let db_handles = aster_forge_db::DbHandles::single(db.clone());
    let audit = Arc::new(aster_forge_audit::AuditWriter::new(
        aster_forge_audit::AuditLogStore::connect(&ready, db_handles.clone()).expect("audit"),
    ));
    (store, db_handles, audit)
}

/// A background-task group whose worker enqueues one last mail as it stops, through the mail
/// domain's commit-boundary wake as a product does, and then stays until `hold` is notified:
/// the mail component's shutdown cannot begin before that, so a runner that ignored the
/// service's stop would have the time to claim the last mail.
fn last_mail_producer(
    store: &MailOutboxStore,
    db: &DatabaseConnection,
    wakeup: &aster_forge_tasks::TaskWakeup,
    hold: &Arc<tokio::sync::Notify>,
    events: &Arc<std::sync::Mutex<Vec<String>>>,
) -> aster_forge_tasks::BackgroundTaskComponent {
    let (store, db, events) = (store.clone(), db.clone(), Arc::clone(events));
    let (wakeup, hold) = (wakeup.clone(), Arc::clone(hold));
    aster_forge_tasks::BackgroundTaskComponent::new(aster_forge_tasks::BACKGROUND_TASKS_COMPONENT)
        .spawn(move |stop| {
            let mut tasks = aster_forge_tasks::BackgroundTasks::with_shutdown_token(stop.clone());
            tasks.push(async move {
                stop.cancelled().await;
                let _ = transaction::with_transaction_effects(
                    &db,
                    MailOutboxWake::new(wakeup),
                    async |txn, wake| {
                        store
                            .create_in(txn, request("last@example.com"), wake)
                            .await
                    },
                )
                .await
                .expect("enqueue");
                events.lock().unwrap().push("producer stopped".to_owned());
                hold.notified().await;
            });
            tasks
        })
}

/// A component the database component waits for, which records the writer's state when the
/// close is about to run.
fn close_witness(
    registry: &mut RuntimeComponentRegistry,
    audit: &Arc<aster_forge_audit::AuditWriter>,
    events: &Arc<std::sync::Mutex<Vec<String>>>,
) {
    let (audit, events) = (Arc::clone(audit), Arc::clone(events));
    registry
        .component("close_witness")
        .depends_on(aster_forge_audit::AUDIT_COMPONENT)
        .shutdown("close_witness", None, move || {
            let writer_state = audit.snapshot().writer.state;
            events.lock().unwrap().push(format!(
                "before the database close the writer is {writer_state:?}"
            ));
            async { Ok(()) }
        });
    registry
        .component(aster_forge_runtime::DATABASE_COMPONENT)
        .depends_on("close_witness");
}

/// The shutdown order across the real components (#605, #606, #608): the background task group
/// stops (a worker enqueues one last mail as it stops), then the mail component stops claiming,
/// lets its running delivery finish and drains the last mail, then the audit component records
/// the shutdown and drains its writer, and only then does the database component close.
#[expect(
    clippy::too_many_lines,
    reason = "one deterministic shutdown-ordering scenario: the setup, pause-point boundaries \
              and final order assertions share the gated handler and must be read together"
)]
pub(super) async fn the_component_stops_claiming_then_drains_before_its_followers(
    backend: Backend,
) {
    let (database, db) = backend.open().await;
    let (store, db_handles, audit) = mail_and_audit(&db).await;
    let sender = memory_sender();
    // Room for a second delivery: a runner that kept claiming after the stop, or a drain that
    // ran before the runner was joined, would start the last mail beside the held one.
    let handler = GatedHandler::new(&sender, 2, 0);
    let (gate, in_flight, most_in_flight) = (
        Arc::clone(&handler.gate),
        Arc::clone(&handler.in_flight),
        Arc::clone(&handler.most_in_flight),
    );
    let consumer = MailOutboxConsumer::new(store.clone(), threshold_config(), handler);
    let events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

    let mail = consumer.component(
        TaskConsumerConfig::default(),
        &[aster_forge_tasks::BACKGROUND_TASKS_COMPONENT],
    );
    let status = mail.status();
    let hold = Arc::new(tokio::sync::Notify::new());
    let producer = last_mail_producer(&store, &db, consumer.wakeup(), &hold, &events);
    let audit_component = aster_forge_audit::AuditComponent::new(
        Arc::clone(&audit),
        &[aster_forge_mail::MAIL_OUTBOX_COMPONENT],
        Witness {
            sender: sender.memory.clone(),
            events: Arc::clone(&events),
        },
        witness_entry,
    );
    let database_component = aster_forge_runtime::DatabaseRuntimeComponent::new(
        db_handles,
        &[
            aster_forge_tasks::BACKGROUND_TASKS_COMPONENT,
            aster_forge_mail::MAIL_OUTBOX_COMPONENT,
            aster_forge_audit::AUDIT_COMPONENT,
        ],
    );
    let (close_events, close_audit) = (Arc::clone(&events), Arc::clone(&audit));
    // The database first, and the audit component before the producers that record: the shutdown
    // order comes from the dependencies alone.
    let (stop, runtime_future) = prepare_runtime(move |registry: &mut RuntimeComponentRegistry| {
        registry
            .register_bundle(database_component)
            .register_bundle(audit_component)
            .register_bundle(mail)
            .register_bundle(producer);
        close_witness(registry, &close_audit, &close_events);
        let descriptor = registry
            .descriptor(aster_forge_mail::MAIL_OUTBOX_COMPONENT)
            .expect("the mail component");
        assert_eq!(
            descriptor.kind,
            aster_forge_runtime::RuntimeComponentKind::Mail
        );
        assert_eq!(
            descriptor.dependencies,
            [aster_forge_tasks::BACKGROUND_TASKS_COMPONENT]
        );
    });
    let scenario = aster_forge_db::testing::interleave::Scenario::new();
    let before_drain = scenario
        .arm("mail_outbox_drain.before")
        .expect("arm the drain boundary");
    let before_background_shutdown = scenario
        .arm("background_tasks.shutdown.before")
        .expect("arm the background-tasks shutdown boundary");
    let runtime_task = scenario.spawn("runtime", runtime_future);

    // One mail in flight, held by the gate when shutdown begins.
    until("the runner is ready", || status.ready()).await;
    let _ = transaction::with_transaction_effects(
        &db,
        MailOutboxWake::new(consumer.wakeup().clone()),
        async |txn, wake| {
            store
                .create_in(txn, request("first@example.com"), wake)
                .await
        },
    )
    .await
    .expect("enqueue");
    until("the first delivery started", || {
        in_flight.load(Ordering::SeqCst) == 1
    })
    .await;

    stop.send(()).expect("stop the service");
    until("the producer stopped", || {
        events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event == "producer stopped")
    })
    .await;
    until("the runner stopped claiming", || !status.ready()).await;
    // Once draining is observed the runner cannot claim again, and the held delivery keeps the
    // component from finishing; nothing was sent and no later component ran yet.
    assert_eq!(most_in_flight.load(Ordering::SeqCst), 1);
    assert_eq!(captured(&sender).len(), 0, "nothing sent");
    assert_eq!(*events.lock().unwrap(), ["producer stopped"]);
    hold.notify_one();
    // Two background-task shutdown phases pause before joining: the producer's group first,
    // then the mail consumer's runner. Drain must not run before the runner phase has joined.
    let producer_shutdown = before_background_shutdown
        .reached()
        .await
        .expect("the producer background-tasks shutdown phase pauses");
    producer_shutdown.release();
    let runner_shutdown = tokio::select! {
        biased;
        runner = before_background_shutdown.reached() => {
            runner.expect("the mail consumer background-tasks shutdown phase pauses")
        }
        drain = before_drain.reached() => {
            let _ = drain;
            panic!("the mail drain phase ran before the consumer runner shutdown phase");
        }
    };
    // The first delivery is still gated while the runner shutdown phase is paused: if drain had
    // run before the runner join, it would already have started the last mail beside it.
    assert_eq!(captured(&sender).len(), 0, "nothing sent yet");
    assert_eq!(
        most_in_flight.load(Ordering::SeqCst),
        1,
        "the first delivery is still held"
    );
    gate.add_permits(2);
    runner_shutdown.release();
    let paused = before_drain
        .reached()
        .await
        .expect("the drain phase starts after the consumer runner joined");
    // Deterministic boundary: the runner phase finished and the drain has not started yet. A
    // runner that claimed the last mail after its stop, or a drain that overlapped the held
    // delivery, would already have sent it or reached two deliveries in flight.
    assert_eq!(
        captured(&sender).len(),
        1,
        "only the first mail was sent before the drain"
    );
    assert_eq!(
        most_in_flight.load(Ordering::SeqCst),
        1,
        "the last mail must wait for the held delivery's join, not run beside it"
    );
    assert_eq!(*events.lock().unwrap(), ["producer stopped"]);
    assert_eq!(
        store.count_active().await.expect("count"),
        1,
        "the last mail is still pending at the drain boundary"
    );
    paused.release();
    runtime_task
        .join()
        .await
        .expect("runtime task")
        .expect("clean shutdown");

    assert_eq!(
        *events.lock().unwrap(),
        [
            "producer stopped",
            "audit shutdown record after 2 mails",
            "before the database close the writer is Stopped",
        ]
    );
    assert!(!status.is_running());
    // Start, shutdown: both stored before the database closed.
    assert_eq!(audit.snapshot().writer.persisted, 2);
    database.cleanup().await;
}

/// With three due mails and a concurrency of two, two deliveries run at once and the third
/// waits for a free slot; all three go out.
pub(super) async fn the_runner_sends_at_most_its_concurrency(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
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
    let handler = GatedHandler::new(&sender, 2, 0);
    let (gate, in_flight, most_in_flight) = (
        Arc::clone(&handler.gate),
        Arc::clone(&handler.in_flight),
        Arc::clone(&handler.most_in_flight),
    );
    let consumer = MailOutboxConsumer::new(store.clone(), threshold_config(), handler);
    let (runner, status) = spawn_runner(&consumer);
    until("two deliveries started", || {
        in_flight.load(Ordering::SeqCst) == 2
    })
    .await;
    // The third stays unstarted while both slots are taken: the runner claimed only what its
    // free capacity allowed, and the third row is still pending.
    until("the runner reports two active", || status.active() == 2).await;
    assert_eq!(in_flight.load(Ordering::SeqCst), 2);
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
    runner.shutdown().await.expect("clean shutdown");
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
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let row = enqueue(&store, &db, request("unstarted@example.com"))
        .await
        .expect("enqueue")
        .created();
    let sender = memory_sender();
    let consumer = MailOutboxConsumer::new(
        store.clone(),
        threshold_config(),
        GatedHandler::new(&sender, 4, Semaphore::MAX_PERMITS),
    );
    let consumer = consumer.task_consumer();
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

/// A claim the runner never started, released after another dispatcher took the row over, writes
/// nothing: its fence no longer holds (the release is one statement fenced on the row's id and
/// claim version, like the marks), so the takeover keeps its claim.
pub(super) async fn a_release_after_a_takeover_writes_nothing(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let row = enqueue(&store, &db, request("taken@example.com"))
        .await
        .expect("enqueue")
        .created();
    let sender = memory_sender();
    let first = MailOutboxConsumer::new(
        store.clone(),
        threshold_config(),
        GatedHandler::new(&sender, 4, Semaphore::MAX_PERMITS),
    )
    .task_consumer();
    let claimed = first.claim(4).await.expect("claim");
    assert_eq!(claimed.len(), 1);

    let (other, _other_clock) =
        dispatcher(&db, instant() + takeover_window() + Duration::seconds(1)).await;
    let second = MailOutboxConsumer::new(
        other,
        threshold_config(),
        GatedHandler::new(&sender, 4, Semaphore::MAX_PERMITS),
    )
    .task_consumer();
    assert_eq!(second.claim(4).await.expect("takeover").len(), 1);
    let taken = fresh_entry(&db, row.id).await;
    assert_eq!(taken.status, MailOutboxStatus::Processing);

    clock.set(instant() + takeover_window() + Duration::seconds(2));
    for claim in claimed {
        first.release_unstarted(claim).await.expect("release");
    }
    assert_eq!(
        fresh_entry(&db, row.id).await,
        taken,
        "the takeover's claim stays"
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
    let handles = (aster_forge_db::DatabaseConfig {
        url: database.url().into(),
        pool_size: 1,
        retry_count: 0,
    })
    .opener()
    .metrics(log.clone())
    .open()
    .await
    .expect("recorded connection");
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect(&ready_at(handles.writer(), &clock).await, instance())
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
        GatedHandler::new(&sender, 4, Semaphore::MAX_PERMITS),
    );
    let consumer = consumer.task_consumer();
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

/// A claim whose send starts too late is released unsent (#452 review): the runner claims a
/// batch, then starts each delivery, and any time in between counts against the claim's window.
/// The delivery pauses right before the send (`mail_outbox_delivery.before_send`) while the clock
/// moves to one tick past the point where the rest of the window still covers a send and its
/// marks: the row is released, due again with its attempt count unchanged, and nothing is sent,
/// so no takeover at the deadline can race a send.
pub(super) async fn a_send_started_too_late_is_released_unsent(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let row = enqueue(&store, &db, request("late-send@example.com"))
        .await
        .expect("enqueue")
        .created();
    let sender = memory_sender();
    let consumer = MailOutboxConsumer::new(
        store.clone(),
        threshold_config(),
        GatedHandler::new(&sender, 4, Semaphore::MAX_PERMITS),
    );
    let consumer = consumer.task_consumer();
    let mut claimed = consumer.claim(4).await.expect("claim");
    assert_eq!(claimed.len(), 1);
    let claim = claimed.pop().expect("a claim");

    let scenario = aster_forge_db::testing::interleave::Scenario::new();
    let before_send = scenario
        .arm("mail_outbox_delivery.before_send")
        .expect("arm");
    let task = {
        let consumer = consumer.clone();
        scenario.spawn("execute", async move {
            consumer.execute(claim, CancellationToken::new()).await
        })
    };
    let paused = before_send
        .reached()
        .await
        .expect("the delivery is about to send");
    let late = instant() + takeover_window() - send_budget() + TICK;
    clock.set(late);
    paused.release();
    let outcome = task.join().await.expect("execute task").expect("execute");
    before_send.disarm();
    assert_eq!((outcome.succeeded, outcome.retried), (0, 1));
    assert!(captured(&sender).is_empty(), "nothing sent");
    let released = fresh_entry(&db, row.id).await;
    assert_eq!(
        (
            released.status,
            released.attempt_count,
            released.next_attempt_at,
            released.claim_stale_at,
        ),
        (MailOutboxStatus::Retry, 0, late, None),
        "due again at once, the attempt not counted"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A clock whose next reading can be made to break the `TimeSource` contract (a leap second),
/// once, to fail one claim statement in the middle of a batch.
#[derive(Clone)]
struct Breakable {
    clock: ManualClock,
    broken: Arc<std::sync::atomic::AtomicBool>,
}

impl TimeSource for Breakable {
    #[expect(
        clippy::disallowed_methods,
        reason = "the wrapper reads the ManualClock the test sets"
    )]
    fn now(&self) -> DateTime<Utc> {
        if self.broken.swap(false, Ordering::SeqCst) {
            chrono::NaiveDate::from_ymd_opt(2016, 12, 31)
                .and_then(|date| date.and_hms_nano_opt(23, 59, 59, 1_000_000_000))
                .expect("leap second")
                .and_utc()
        } else {
            self.clock.now()
        }
    }
}

/// A claim that fails in the middle of a batch releases the rows the batch already claimed
/// (#452 review): the runner never sees them, so they would otherwise wait out their windows.
/// The third claim's clock reading fails; the first two rows are due again at once, their attempt
/// counts unchanged, and the third was never claimed.
pub(super) async fn a_failed_claim_releases_the_batch_claimed_so_far(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = Breakable {
        clock: ManualClock::new(instant()),
        broken: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let ready = migrate_mail(
        &db,
        aster_forge_db::clock::Clock::new(Arc::new(clock.clone())),
    )
    .await
    .expect("migrate");
    let store = MailOutboxStore::connect(&ready, instance()).expect("store");
    let mut ids = Vec::new();
    for to in ["one@example.com", "two@example.com", "three@example.com"] {
        ids.push(
            enqueue(&store, &db, request(to))
                .await
                .expect("enqueue")
                .created()
                .id,
        );
    }
    let sender = memory_sender();
    let consumer = MailOutboxConsumer::new(
        store,
        threshold_config(),
        GatedHandler::new(&sender, 4, Semaphore::MAX_PERMITS),
    );
    let consumer = consumer.task_consumer();
    let scenario = aster_forge_db::testing::interleave::Scenario::new();
    let committed = scenario.arm("mail_outbox_claim.committed").expect("arm");
    let task = {
        let consumer = consumer.clone();
        scenario.spawn("claim", async move { consumer.claim(4).await })
    };
    committed
        .reached()
        .await
        .expect("the first claim")
        .release();
    let second = committed.reached().await.expect("the second claim");
    clock.broken.store(true, Ordering::SeqCst);
    second.release();
    let error = task
        .join()
        .await
        .expect("claim task")
        .expect_err("the third claim's reading breaks the contract");
    committed.disarm();
    assert!(
        matches!(
            error,
            MailOutboxStoreError::Clock(TimestampProblem::LeapSecond)
        ),
        "{error:?}"
    );
    let mut statuses = Vec::new();
    for id in &ids {
        let entry = fresh_entry(&db, *id).await;
        statuses.push((entry.status, entry.attempt_count, entry.claim_stale_at));
    }
    assert_eq!(
        statuses,
        [
            (MailOutboxStatus::Retry, 0, None),
            (MailOutboxStatus::Retry, 0, None),
            (MailOutboxStatus::Pending, 0, None),
        ],
        "the two claimed rows released, the third never claimed"
    );
    assert!(captured(&sender).is_empty(), "nothing sent");
    db.close().await.expect("close");
    database.cleanup().await;
}

#[cfg(feature = "database-container-tests")]
/// Another dispatcher's single-statement write of a listed row, held open, makes this
/// dispatcher's claim of the same row wait for it; once it commits, the claim matches nothing
/// (`state_version` moved) and nothing is sent twice (#452 review). `holder_sql` is the other
/// dispatcher's statement: its claim, or a mark.
async fn a_claim_waits_for_a_write_of_the_same_row(backend: Backend, holder_sql: &str, what: &str) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let row = enqueue(&store, &db, request("raced@example.com"))
        .await
        .expect("enqueue")
        .created();
    let waiter_db = second_connection(&database).await;
    let session = aster_forge_db::testing::lock_wait::Session::of(&waiter_db)
        .await
        .expect("session")
        .expect("not SQLite");
    let waiter =
        MailOutboxStore::connect(&ready_at(&waiter_db, &clock).await, instance()).expect("store");
    let sender = memory_sender();
    let consumer = MailOutboxConsumer::new(
        waiter,
        threshold_config(),
        GatedHandler::new(&sender, 4, Semaphore::MAX_PERMITS),
    );
    let consumer = consumer.task_consumer();

    let holder_db = second_connection(&database).await;
    let holder = transaction::begin_write(&holder_db).await.expect("begin");
    holder
        .execute_sql(&holder_sql.replace("{id}", &row.id.to_string()))
        .await
        .expect("the other dispatcher's statement");
    let mut claiming = Box::pin(consumer.claim(4));
    aster_forge_db::testing::lock_wait::wait_for_lock_waiter(&db, &[session], &mut claiming, what)
        .await;
    transaction::commit(holder).await.expect("commit");
    let claimed = claiming.await.expect("claim");
    assert!(claimed.is_empty(), "{what}: the claim matched nothing");
    assert!(captured(&sender).is_empty(), "{what}: nothing sent here");
    holder_db.close().await.expect("close");
    waiter_db.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

#[cfg(feature = "database-container-tests")]
/// Two dispatchers claiming one listed row: exactly one claims it.
pub(super) async fn two_dispatchers_claim_a_row_once(backend: Backend) {
    a_claim_waits_for_a_write_of_the_same_row(
        backend,
        &format!(
            "UPDATE {TABLE} SET status = 'processing', state_version = state_version + 1 \
             WHERE id = {{id}} AND state_version = 0"
        ),
        "a claim racing another dispatcher's claim",
    )
    .await;
}

#[cfg(feature = "database-container-tests")]
/// A claim racing a mark of the same row (another dispatcher's retry mark): the claim matches
/// nothing once the mark commits.
pub(super) async fn a_claim_racing_a_mark_claims_nothing(backend: Backend) {
    a_claim_waits_for_a_write_of_the_same_row(
        backend,
        &format!(
            "UPDATE {TABLE} SET status = 'sent', state_version = state_version + 1 \
             WHERE id = {{id}} AND state_version = 0"
        ),
        "a claim racing a mark of the same row",
    )
    .await;
}
