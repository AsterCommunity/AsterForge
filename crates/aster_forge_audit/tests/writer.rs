//! `SQLite` and `PostgreSQL` exercise the same public persistence and runtime contracts. The table
//! comes from the audit migrations; the writer is built over an `AuditLogStore`.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use aster_forge_api::PageLimit;
use aster_forge_audit::*;
use aster_forge_db::schema::{ForgeStore, SchemaPreflight};
use aster_forge_db::{DbHandles, ExecuteSql as _};
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use aster_forge_runtime::*;
use chrono::{DateTime, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};
use sea_orm_migration::{MigrationTrait, MigratorTrait};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// An audit event for the writer: the writer mints its idempotency key at admission.
fn request(id: i64) -> AuditLogDraft {
    AuditLogDraft {
        user_id: 42,
        action: "test_action".into(),
        entity_type: "test_entity".into(),
        entity_id: Some(id),
        entity_name: None,
        details: None,
        ip_address: None,
        user_agent: None,
    }
}
/// `seconds` after `1_800_000_000`: a time a test's store clock reads.
fn time(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000 + seconds, 0).expect("a valid time")
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}
async fn count(db: &DatabaseConnection) -> u64 {
    let rows = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            "SELECT COUNT(*) FROM aster_forge_audit_logs",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index::<i64>(0)
        .unwrap();
    u64::try_from(rows).unwrap()
}
/// A product without migrations of its own.
struct NoProduct;
impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}
/// Creates the table the way a product does: the audit migration set, through
/// `run_product_migrations`.
async fn schema(db: &DatabaseConnection) {
    run_product_migrations::<NoProduct>(
        db,
        ForgeMigrations::new().extend(aster_forge_audit::migrations()),
        &MigrationLockOptions::new("aster-forge-audit-writer-test"),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .unwrap();
}
/// The store over `db`, from the schema preflight a runtime-only consumer uses.
async fn store(db: &DatabaseConnection) -> AuditLogStore {
    store_over(&DbHandles::single(db.clone())).await
}
/// The store over `handles`' writer, connected with `handles` (the writer opens its own
/// connection from them).
async fn store_over(handles: &DbHandles) -> AuditLogStore {
    let ready = SchemaPreflight::new(
        handles.writer(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .require::<AuditLogStore>()
    .run()
    .await
    .unwrap();
    AuditLogStore::connect(&ready, handles.clone()).unwrap()
}
async fn sqlite() -> DatabaseConnection {
    let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
    schema(&db).await;
    db
}
/// A writer whose every write fails: its table is dropped after the store was connected.
async fn writer_without_table(
    capacity: usize,
    batch: usize,
    delay: Duration,
) -> (DatabaseConnection, AuditWriter) {
    let db = sqlite().await;
    let writer = writer(&db, capacity, batch, delay).await;
    db.execute_sql("DROP TABLE aster_forge_audit_logs")
        .await
        .unwrap();
    (db, writer)
}
async fn writer(
    db: &DatabaseConnection,
    capacity: usize,
    batch: usize,
    delay: Duration,
) -> AuditWriter {
    AuditWriter::with_config(
        store(db).await,
        AuditLogBufferConfig::new(capacity, batch, delay),
        OverflowPolicy::DirectWrite,
        None,
    )
}
async fn wait_for_count(db: &DatabaseConnection, expected: u64) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while count(db).await != expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

async fn persistence_contract(db: &DatabaseConnection) {
    let writer = writer(db, 3, 2, Duration::from_millis(30)).await;
    assert_eq!(count(db).await, 0);
    assert!(matches!(
        writer.record(request(0)).await,
        Err(AuditRecordError::NotRunning)
    ));
    writer.start().await.unwrap();
    writer.record(request(1)).await.unwrap();
    writer.record(request(2)).await.unwrap();
    wait_for_count(db, 2).await;
    writer.record(request(3)).await.unwrap();
    wait_for_count(db, 3).await;
    writer.record(request(4)).await.unwrap();
    writer.flush(deadline()).await.unwrap();
    assert_eq!(count(db).await, 4);
    let (one, two) = tokio::join!(writer.stop(deadline()), writer.stop(deadline()));
    assert_eq!((one.snapshot.persisted, two.snapshot.persisted), (4, 4));
    assert_eq!(writer.unconfirmed(), []);
    assert_eq!(writer.start().await, Err(BufferedWriterState::Stopped));
}

#[tokio::test]
async fn sqlite_persistence_and_lifecycle_contract() {
    let db = sqlite().await;
    persistence_contract(&db).await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn full_queue_direct_write_does_not_flush_or_acknowledge_queued_records() {
    let db = sqlite().await;
    let writer = writer(&db, 1, 100, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    writer.record(request(1)).await.unwrap();
    assert_eq!(
        writer.record(request(2)).await.unwrap(),
        RecordAdmission::DirectPersisted
    );
    assert_eq!(count(&db).await, 1);
    assert_eq!(writer.unconfirmed().len(), 1);
    assert_eq!(writer.unconfirmed()[0].request().entity_id, Some(1));
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 2);
    assert_eq!(count(&db).await, 2);
    db.close().await.unwrap();
}

/// `testing::accepted_record` builds a dated record with the request's chosen key, truncates
/// time to the stored microsecond form and refuses a time no backend stores.
#[cfg(feature = "test-support")]
#[test]
fn accepted_record_fits_time_to_storable_form() {
    let request = request(7).with_key(
        aster_forge_utils::idempotency_key::IdempotencyKey::parse("replay:7").expect("key"),
    );
    let precise = time(0) + chrono::Duration::nanoseconds(123_456_789);
    let record = aster_forge_audit::testing::accepted_record(request.clone(), precise)
        .expect("a storable time");
    assert_eq!(
        record.request(),
        &request,
        "the chosen key and fields are kept"
    );
    assert_eq!(
        record.created_at().timestamp_subsec_nanos(),
        123_456_000,
        "sub-microsecond digits are truncated, never rounded"
    );
    assert!(
        aster_forge_audit::testing::accepted_record(
            request,
            chrono::DateTime::from_timestamp(-40_000_000_000, 0).expect("year 703"),
        )
        .is_err(),
        "a time before year 1000 is not storable"
    );
}

/// Every accepted record is an event of its own: recording the same draft twice gives two
/// entries with distinct writer-minted keys; replaying the accepted records with their keys
/// stores each entry once.
#[tokio::test]
async fn recording_the_same_event_twice_is_two_entries() {
    let db = sqlite().await;
    let writer = writer(&db, 8, 4, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    let event = request(1);
    writer.record(event.clone()).await.unwrap();
    writer.record(event.clone()).await.unwrap();
    let accepted = writer.unconfirmed();
    assert_eq!(accepted.len(), 2);
    assert_ne!(
        accepted[0].request().idempotency_key,
        accepted[1].request().idempotency_key,
        "each accepted event gets its own key"
    );
    for record in &accepted {
        let key = record.request().idempotency_key.as_str();
        assert_eq!(key.len(), 36, "writer-minted keys are UUID text: {key}");
        assert!(
            aster_forge_utils::idempotency_key::IdempotencyKey::parse(key).is_ok(),
            "the minted key is a valid key"
        );
    }
    writer.flush(deadline()).await.unwrap();
    assert_eq!(count(&db).await, 2);
    assert_eq!(writer.unconfirmed(), []);

    // The same accepted records replayed through the store keep their keys and store nothing new.
    let store = store(&db).await;
    store.create_many(accepted.clone()).await.unwrap();
    assert_eq!(count(&db).await, 2);
    assert_eq!(writer.snapshot().key_conflicts, 0);
    assert_eq!(writer.stop(deadline()).await.snapshot.queued, 0);
    db.close().await.unwrap();
}

/// A record is dated with the store's clock when the writer accepts it, and keeps that time: a
/// flush after the clock moved on stores it, as does a replay of the unconfirmed records
/// (`AuditLogStore::create_many`) through a store whose clock reads later still.
#[tokio::test]
async fn records_keep_the_time_they_were_accepted() {
    let db = sqlite().await;
    let clock = aster_forge_utils::time::ManualClock::new(time(0));
    let clocked = |db: &DatabaseConnection| {
        let db = db.clone();
        let clock = clock.clone();
        async move {
            let ready =
                SchemaPreflight::new(&db, aster_forge_db::clock::Clock::new(Arc::new(clock)))
                    .require::<AuditLogStore>()
                    .run()
                    .await
                    .unwrap();
            AuditLogStore::connect(&ready, aster_forge_db::DbHandles::single(db.clone())).unwrap()
        }
    };
    let writer = AuditWriter::with_config(
        clocked(&db).await,
        AuditLogBufferConfig::new(8, 8, Duration::from_secs(30)),
        OverflowPolicy::DirectWrite,
        None,
    );
    writer.start().await.unwrap();
    clock.set(time(10));
    writer.record(request(1)).await.unwrap();
    let accepted = writer.unconfirmed();
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].created_at(), time(10), "dated when accepted");
    assert_eq!(accepted[0].request().entity_id, Some(1));
    clock.set(time(20));
    writer.flush(deadline()).await.unwrap();
    writer.stop(deadline()).await;
    let stored = clocked(&db)
        .await
        .find_with_filters_cursor(AuditLogQuery {
            filter: AuditLogFilter::default(),
            order: AuditLogOrder::default(),
            limit: PageLimit::new(10, u64::MAX),
            cursor: None,
        })
        .await
        .unwrap()
        .items;
    assert_eq!(stored.len(), 1);
    assert_eq!(
        stored[0].created_at,
        time(10),
        "flushed later, dated when accepted"
    );

    // The same record replayed long after (as a product replays `unconfirmed` once the database
    // is back), on a store whose clock reads later still.
    db.execute_sql("DELETE FROM aster_forge_audit_logs")
        .await
        .unwrap();
    clock.set(time(40));
    clocked(&db).await.create_many(accepted).await.unwrap();
    let stored = clocked(&db)
        .await
        .find_with_filters_cursor(AuditLogQuery {
            filter: AuditLogFilter::default(),
            order: AuditLogOrder::default(),
            limit: PageLimit::new(10, u64::MAX),
            cursor: None,
        })
        .await
        .unwrap()
        .items;
    assert_eq!(stored.len(), 1);
    assert_eq!(
        stored[0].created_at,
        time(10),
        "replayed, dated when accepted"
    );
    db.close().await.unwrap();
}

/// A configured batch wider than one statement can bind (6,000 records, past `SQLite`'s 32,766
/// values) is capped at what one can.
#[tokio::test]
async fn a_chunk_above_the_bind_parameter_limit_is_stored() {
    let db = sqlite().await;
    let writer = writer(&db, 6_000, 6_000, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    for id in 0..6_000 {
        writer.record(request(id)).await.unwrap();
    }
    writer.flush(deadline()).await.unwrap();
    assert_eq!(count(&db).await, 6_000);
    assert_eq!(writer.unconfirmed(), []);
    writer.stop(deadline()).await;
    db.close().await.unwrap();
}

async fn invalid_batch_contract(db: &DatabaseConnection) {
    let writer = writer(db, 4, 2, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    let valid = request(1);
    let mut invalid = request(2);
    invalid.action = "x".repeat(65);
    writer.record(valid).await.unwrap();
    let Err(AuditRecordError::Invalid { field, problem }) = writer.record(invalid).await else {
        panic!("an invalid record must be rejected before admission");
    };
    assert_eq!(
        (field, problem),
        (
            AuditLogField::Action,
            AuditLogFieldProblem::TooLong { max_characters: 64 }
        )
    );
    writer.flush(deadline()).await.unwrap();
    assert_eq!(count(db).await, 1);
    assert_eq!(writer.unconfirmed(), []);
    assert!(
        writer
            .stop(deadline())
            .await
            .snapshot
            .batch_failure
            .is_none()
    );
}

#[tokio::test]
async fn validation_failure_is_rejected_and_valid_records_persist() {
    let db = sqlite().await;
    invalid_batch_contract(&db).await;
    db.close().await.unwrap();
}

/// A running runtime with `components` and a service that ends when the sender is used or
/// dropped: components run only through `AsterRuntime` (#608).
fn runtime(
    components: impl FnOnce(&mut RuntimeComponentRegistry) + Send + 'static,
) -> (
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<Result<(), AsterRuntimeError>>,
) {
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let run = AsterRuntime::builder()
        .component(RuntimeServiceComponent::new(
            "service",
            RuntimeComponentKind::Core,
            async move {
                let _ = stopped.await;
            },
            tokio_util::sync::CancellationToken::new(),
            || async {},
        ))
        .component(components)
        .run();
    (stop, tokio::spawn(run))
}

/// Records each named event, in order.
#[derive(Clone, Default)]
struct Events(Arc<std::sync::Mutex<Vec<&'static str>>>);

impl Events {
    fn push(&self, event: &'static str) {
        self.0.lock().unwrap().push(event);
    }
    fn get(&self) -> Vec<&'static str> {
        self.0.lock().unwrap().clone()
    }
}

/// The lifecycle entries of the tests: entity 10 at start, 11 at shutdown.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    clippy::unnecessary_wraps,
    reason = "the signature is `AuditComponent`'s `LifecycleRecord<()>`"
)]
fn lifecycle((): &(), event: ServerLifecycle) -> Option<AuditLogDraft> {
    Some(request(match event {
        ServerLifecycle::Start => 10,
        ServerLifecycle::Shutdown => 11,
    }))
}

/// Whether the writer's drain at shutdown can still reach its table.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Drain {
    Succeeds,
    Fails,
}

async fn runtime_contract(db: DatabaseConnection, drain: Drain) {
    let fault_db = db.clone();
    let writer = Arc::new(writer(&db, 4, 100, Duration::from_secs(30)).await);
    let events = Events::default();
    let (component_writer, close_writer, close_events) =
        (writer.clone(), writer.clone(), events.clone());
    let (stop, run) = runtime(move |registry| {
        registry.register_bundle(
            AuditComponent::new(component_writer, &[], (), lifecycle)
                .drain_timeout(Duration::from_secs(2)),
        );
        registry
            .component("database")
            .depends_on(AUDIT_COMPONENT)
            .shutdown("database_close", None, move || {
                let (db, writer, events) = (db.clone(), close_writer.clone(), close_events.clone());
                async move {
                    assert_eq!(writer.snapshot().writer.state, BufferedWriterState::Stopped);
                    if drain == Drain::Succeeds {
                        assert_eq!(count(&db).await, 2);
                    }
                    events.push("database_close");
                    Ok(db.close().await?)
                }
            });
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while writer.snapshot().writer.persisted == 0 && writer.snapshot().writer.queued == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the start entry was recorded");
    assert_eq!(writer.snapshot().writer.state, BufferedWriterState::Running);
    if drain == Drain::Fails {
        fault_db
            .execute_sql("DROP TABLE aster_forge_audit_logs")
            .await
            .unwrap();
    }
    stop.send(()).unwrap();
    let result = run.await.unwrap();
    match drain {
        Drain::Fails => {
            let Err(AsterRuntimeError::Shutdown { phase, .. }) = result else {
                panic!("the drain fails: {result:?}");
            };
            assert_eq!(phase, AUDIT_WRITER_DRAIN_PHASE);
        }
        Drain::Succeeds => result.unwrap(),
    }
    // The database closed after the writer drained, either way.
    assert_eq!(events.get(), ["database_close"]);
    let unconfirmed = match drain {
        Drain::Fails => 2,
        Drain::Succeeds => 0,
    };
    assert_eq!(writer.unconfirmed().len(), unconfirmed);
}

#[tokio::test]
async fn runtime_starts_writer_before_hooks_and_joins_before_database_close() {
    runtime_contract(sqlite().await, Drain::Succeeds).await;
}
#[tokio::test]
async fn runtime_reports_drain_failure_and_retains_records_before_database_close() {
    runtime_contract(sqlite().await, Drain::Fails).await;
}

// A product whose start entry panics while it is built: nothing is recorded.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "the signature is `AuditComponent`'s `LifecycleRecord<bool>`"
)]
fn panicking_start(panics: &bool, event: ServerLifecycle) -> Option<AuditLogDraft> {
    assert!(
        !(*panics && event == ServerLifecycle::Start),
        "product startup audit entry panicked"
    );
    (event == ServerLifecycle::Start).then(|| request(1))
}

async fn panic_cleanup_contract(db: DatabaseConnection, phase: &'static str) {
    let startup_panics = phase == "startup";
    let writer = Arc::new(AuditWriter::new(store(&db).await));
    let close_writer = writer.clone();
    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let close_flag = closed.clone();
    let recorded = u64::from(!startup_panics);
    let result = AsterRuntime::builder()
        .component(RuntimeServiceComponent::new(
            "http",
            RuntimeComponentKind::Core,
            async move {
                assert_ne!(phase, "service", "service panicked");
            },
            tokio_util::sync::CancellationToken::new(),
            || async {},
        ))
        .component(
            AuditComponent::new(writer.clone(), &[], startup_panics, panicking_start)
                .drain_timeout(Duration::from_secs(1)),
        )
        .before_shutdown(move || async move {
            assert_ne!(
                phase, "before_shutdown",
                "product pre-shutdown hook panicked"
            );
        })
        .component(move |registry: &mut RuntimeComponentRegistry| {
            registry
                .component("database")
                .depends_on(AUDIT_COMPONENT)
                .shutdown("database_close", None, move || {
                    let (db, writer, flag) = (db.clone(), close_writer.clone(), close_flag.clone());
                    async move {
                        assert_eq!(writer.snapshot().writer.state, BufferedWriterState::Stopped);
                        assert_eq!(count(&db).await, recorded);
                        db.close().await?;
                        flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(())
                    }
                });
        })
        .run()
        .await;
    let report = match result {
        Err(AsterRuntimeError::Startup {
            shutdown_report, ..
        }) if startup_panics => shutdown_report,
        Err(AsterRuntimeError::BeforeShutdown { shutdown_report })
            if phase == "before_shutdown" =>
        {
            shutdown_report
        }
        Err(AsterRuntimeError::Service {
            shutdown_report,
            before_shutdown_panicked,
        }) if phase == "service" => {
            assert!(!before_shutdown_panicked);
            shutdown_report
        }
        result => panic!("unexpected runtime result: {result:?}"),
    };
    assert!(!report.has_failures());
    assert!(closed.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(writer.snapshot().writer.persisted, recorded);
    assert_eq!(writer.unconfirmed(), []);
}

async fn cancellation_panic_cleanup_contract(db: DatabaseConnection) {
    let writer = Arc::new(AuditWriter::new(store(&db).await));
    let close_writer = writer.clone();
    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let close_flag = closed.clone();
    let result = AsterRuntime::builder()
        .component(RuntimeServiceComponent::new(
            "http",
            RuntimeComponentKind::Core,
            async {},
            tokio_util::sync::CancellationToken::new(),
            || async {},
        ))
        .component(|registry: &mut RuntimeComponentRegistry| {
            registry.component("producer").shutdown(
                "producer_stop",
                Some(Duration::from_millis(1)),
                || async {
                    let _guard = PanickingCancellationGuard;
                    std::future::pending().await
                },
            );
        })
        .component(
            AuditComponent::new(writer.clone(), &["producer"], (), lifecycle)
                .drain_timeout(Duration::from_secs(2)),
        )
        .component(move |registry: &mut RuntimeComponentRegistry| {
            registry
                .component("database")
                .depends_on(AUDIT_COMPONENT)
                .shutdown("database_close", None, move || {
                    let (db, writer, flag) = (db.clone(), close_writer.clone(), close_flag.clone());
                    async move {
                        assert_eq!(writer.snapshot().writer.state, BufferedWriterState::Stopped);
                        assert_eq!(count(&db).await, 2);
                        db.close().await?;
                        flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(())
                    }
                });
        })
        .run()
        .await;
    let Err(AsterRuntimeError::Shutdown { report, .. }) = result else {
        panic!("producer cancellation panic must reach the caller after all cleanup")
    };
    assert_eq!(report.phases[0].name, "producer_stop");
    assert!(
        matches!(&report.phases[0].status, ShutdownPhaseStatus::Failed(error) if error.is::<PhasePanicked>())
    );
    assert!(
        report.phases[1..]
            .iter()
            .all(|phase| phase.status.is_success())
    );
    assert_eq!(report.phases.last().unwrap().name, "database_close");
    assert!(closed.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(writer.snapshot().writer.persisted, 2);
    assert_eq!(writer.unconfirmed(), []);
}

struct PanickingCancellationGuard;

impl Drop for PanickingCancellationGuard {
    fn drop(&mut self) {
        panic!("product cancellation cleanup panicked");
    }
}

/// Whether the client message `message` holds `word` as a whole word, so `COMMIT` is not found
/// inside `READ COMMITTED` (the `SET TRANSACTION` of #799) nor `INSERT` inside another word.
#[cfg(feature = "database-container-tests")]
fn contains_word(message: &[u8], word: &str) -> bool {
    let word = word.as_bytes();
    message.windows(word.len()).enumerate().any(|(at, window)| {
        let before = at.checked_sub(1).and_then(|before| message.get(before));
        let after = message.get(at + word.len());
        window == word
            && ![before, after]
                .into_iter()
                .flatten()
                .any(u8::is_ascii_alphanumeric)
    })
}

#[path = "writer/checkpoint.rs"]
mod checkpoint;
#[cfg(feature = "test-support")]
#[path = "writer/faults.rs"]
mod faults;
#[path = "writer/holding.rs"]
mod holding;
#[path = "writer/lifecycle.rs"]
mod lifecycle;
#[cfg(feature = "database-container-tests")]
#[path = "writer/lost_connection.rs"]
mod lost_connection;
#[cfg(feature = "database-container-tests")]
#[path = "writer/own_connection.rs"]
mod own_connection;
#[cfg(feature = "database-container-tests")]
#[path = "writer/postgres.rs"]
mod postgres;
#[path = "writer/recovery.rs"]
mod recovery;
