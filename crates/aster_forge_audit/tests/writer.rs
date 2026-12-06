//! `SQLite` and `PostgreSQL` exercise the same public persistence and runtime contracts. The table
//! comes from the audit migrations; the writer is built over an `AuditLogStore`.

use aster_forge_audit::*;
use aster_forge_db::schema::{ForgeStore, SchemaPreflight};
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use aster_forge_runtime::*;
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};
use sea_orm_migration::{MigrationTrait, MigratorTrait};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// A request with a fresh idempotency key: every call is its own entry.
fn request(id: i64) -> AuditLogCreate {
    AuditLogCreate {
        idempotency_key: aster_forge_utils::idempotency_key::IdempotencyKey::parse(
            &uuid::Uuid::new_v4().to_string(),
        )
        .unwrap(),
        user_id: 42,
        action: "test_action".into(),
        entity_type: "test_entity".into(),
        entity_id: Some(id),
        entity_name: None,
        details: None,
        ip_address: None,
        user_agent: None,
        created_at: product_time(),
    }
}
/// The time the product's clock reads when these tests build a request: fixed, so a test pins the
/// `created_at` it writes.
fn product_time() -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000, 0).expect("a valid time")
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
    )
    .await
    .unwrap();
}
/// The store over `db`, from the schema preflight a runtime-only consumer uses.
async fn store(db: &DatabaseConnection) -> AuditLogStore {
    let ready = SchemaPreflight::new(db)
        .require::<AuditLogStore>()
        .run()
        .await
        .unwrap();
    AuditLogStore::connect(&ready).unwrap()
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
    db.execute_unprepared("DROP TABLE aster_forge_audit_logs")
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
    assert_eq!(writer.unconfirmed()[0].entity_id, Some(1));
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 2);
    assert_eq!(count(&db).await, 2);
    db.close().await.unwrap();
}

/// Records written again with their keys (a product replaying unconfirmed records after an
/// unknown commit) store each entry once, whether they meet the stored rows in a later batch or
/// in the same one; a key reused for a different entry fails its batch as a permanent
/// `IdempotencyConflict` and writes nothing of it.
#[tokio::test]
async fn records_written_again_are_stored_once() {
    let db = sqlite().await;
    let writer = writer(&db, 8, 4, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    let records = [request(1), request(2)];
    for record in &records {
        writer.record(record.clone()).await.unwrap();
    }
    writer.flush(deadline()).await.unwrap();
    assert_eq!(count(&db).await, 2);
    // The replay, rebuilt later, plus a new record and a repeat inside the same batch.
    for record in &records {
        let mut replay = record.clone();
        replay.created_at = product_time() + TimeDelta::seconds(5);
        writer.record(replay).await.unwrap();
    }
    let new = request(3);
    writer.record(new.clone()).await.unwrap();
    writer.record(new).await.unwrap();
    writer.flush(deadline()).await.unwrap();
    assert_eq!(count(&db).await, 3, "only the new record was stored");
    assert_eq!(writer.unconfirmed(), []);

    let mut reused = request(4);
    reused.idempotency_key = records[0].idempotency_key.clone();
    writer.record(request(5)).await.unwrap();
    writer.record(reused).await.unwrap();
    let Err(BufferFlushError::Write(failure)) = writer.flush(deadline()).await else {
        panic!("a key reused for another entry must fail its batch");
    };
    assert_eq!(failure.class, WriteFailureClass::Permanent);
    let WriteFailureCause::Persistence(error) = failure.cause else {
        panic!("lost the store error")
    };
    assert!(
        matches!(&*error, AuditLogStoreError::IdempotencyConflict),
        "{error:?}"
    );
    assert_eq!(
        count(&db).await,
        3,
        "nothing of the failed batch was written"
    );
    assert_eq!(writer.stop(deadline()).await.snapshot.queued, 2);
    db.close().await.unwrap();
}

/// A writer chunk wider than one statement can bind (6,000 records, past `SQLite`'s 32,766
/// values) is stored in several statements of one transaction.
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
            AuditLogFieldProblem::TooLong { max_bytes: 64 }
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

async fn runtime_contract(db: DatabaseConnection, fail: bool) {
    let fault_db = db.clone();
    let writer = Arc::new(writer(&db, 4, 100, Duration::from_secs(30)).await);
    let mut registry = RuntimeComponentRegistry::new();
    let start_writer = writer.clone();
    let shutdown_writer = writer.clone();
    audit_component_with_writer(
        (),
        writer.clone(),
        Duration::from_secs(2),
        &[],
        move |()| async move {
            start_writer
                .record(request(10))
                .await
                .map(|_| ())
                .map_err(|e| format!("{e:?}"))
        },
        move |()| async move {
            let mut record = request(11);
            if fail {
                record.action = "test_action".into();
            }
            shutdown_writer
                .record(record)
                .await
                .map(|_| ())
                .map_err(|e| format!("{e:?}"))
        },
    )
    .register(&mut registry);
    let close_writer = writer.clone();
    registry
        .component("database")
        .depends_on(AUDIT_MANAGER_COMPONENT)
        .shutdown("database_close", None, move || {
            let (db, writer) = (db.clone(), close_writer.clone());
            async move {
                assert_eq!(writer.snapshot().state, BufferedWriterState::Stopped);
                if !fail {
                    assert_eq!(count(&db).await, 2);
                }
                db.close().await.map_err(|e| e.to_string())
            }
        });
    registry.validate().unwrap();
    assert!(!registry.startup().await.aborted());
    assert_eq!(writer.snapshot().state, BufferedWriterState::Running);
    if fail {
        fault_db
            .execute_unprepared("DROP TABLE aster_forge_audit_logs")
            .await
            .unwrap();
    }
    let report = registry.shutdown().await;
    assert_eq!(report.has_failures(), fail);
    let phases: Vec<_> = report.phases.iter().map(|p| p.name).collect();
    let flush = phases
        .iter()
        .position(|p| *p == AUDIT_MANAGER_FLUSH_SHUTDOWN_PHASE)
        .unwrap();
    let close = phases.iter().position(|p| *p == "database_close").unwrap();
    assert!(flush < close);
    assert_eq!(writer.unconfirmed().len(), if fail { 2 } else { 0 });
}

#[tokio::test]
async fn runtime_starts_writer_before_hooks_and_joins_before_database_close() {
    runtime_contract(sqlite().await, false).await;
}
#[tokio::test]
async fn runtime_reports_drain_failure_and_retains_records_before_database_close() {
    runtime_contract(sqlite().await, true).await;
}

#[cfg(feature = "database-container-tests")]
#[tokio::test]
async fn postgres_audit_writer_contract() {
    use aster_forge_test::{postgres::PostgresTestContainer, suite::TestContainerSuite};
    let container =
        PostgresTestContainer::start(&TestContainerSuite::new("asterforge-audit-writer")).await;
    for case in [
        "persistence",
        "failure",
        "runtime",
        "runtime_failure",
        "runtime_service_panic",
        "runtime_cancel_panic",
        "constraint",
        "timeout",
        "retry",
    ] {
        let fixture = container
            .create_database(&format!("audit_{}", uuid::Uuid::new_v4().simple()))
            .await;
        let db = fixture.connect().await;
        schema(&db).await;
        match case {
            "persistence" => persistence_contract(&db).await,
            "failure" => invalid_batch_contract(&db).await,
            "runtime" => runtime_contract(db.clone(), false).await,
            "runtime_failure" => runtime_contract(db.clone(), true).await,
            "runtime_service_panic" => panic_cleanup_contract(db.clone(), "service").await,
            "runtime_cancel_panic" => cancellation_panic_cleanup_contract(db.clone()).await,
            "constraint" => postgres_constraint_failure(&db).await,
            "timeout" => postgres_blocked_drain(&db).await,
            _ => postgres_safe_retry(fixture.url(), &db).await,
        }
        if !case.starts_with("runtime") {
            db.close().await.unwrap();
        }
        fixture.cleanup().await;
    }
}

#[cfg(feature = "database-container-tests")]
async fn postgres_constraint_failure(db: &DatabaseConnection) {
    use aster_forge_db::DatabaseErrorKind;
    db.execute_unprepared(
        "CREATE UNIQUE INDEX audit_entity_unique ON aster_forge_audit_logs (entity_id)",
    )
    .await
    .unwrap();
    let writer = writer(db, 4, 2, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    writer.record(request(1)).await.unwrap();
    writer.record(request(1)).await.unwrap();
    let Err(BufferFlushError::Write(failure)) = writer.flush(deadline()).await else {
        panic!("expected constraint failure")
    };
    assert_eq!(failure.class, WriteFailureClass::Permanent);
    let WriteFailureCause::Persistence(error) = failure.cause else {
        panic!("lost database error")
    };
    let AuditLogStoreError::Database(error) = &*error else {
        panic!("expected a database error, got {error:?}")
    };
    assert_eq!(
        error.database_error_kind(),
        Some(DatabaseErrorKind::UniqueConstraint)
    );
    assert_eq!(count(db).await, 0);
    assert_eq!(writer.stop(deadline()).await.snapshot.queued, 2);
}

#[cfg(feature = "database-container-tests")]
async fn postgres_blocked_drain(db: &DatabaseConnection) {
    let lock = aster_forge_db::transaction::begin(db).await.unwrap();
    lock.execute_unprepared("LOCK TABLE aster_forge_audit_logs IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let writer = writer(db, 2, 1, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    writer.record(request(1)).await.unwrap();
    let report = writer
        .stop(Instant::now() + Duration::from_millis(100))
        .await;
    assert!(report.deadline_elapsed);
    assert_eq!(report.snapshot.state, BufferedWriterState::Stopped);
    assert_eq!(report.snapshot.queued, 1);
    assert_eq!(
        report.snapshot.batch_failure.unwrap().class,
        WriteFailureClass::UnknownCommit
    );
    aster_forge_db::transaction::rollback(lock).await.unwrap();
    assert_eq!(
        count(db).await,
        0,
        "cancelled worker must not write after dependency close becomes eligible"
    );
    writer.retry_failed();
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 0);
}

#[cfg(feature = "database-container-tests")]
async fn postgres_safe_retry(url: &str, db: &DatabaseConnection) {
    // A dedicated one-connection writer pool makes the session lock timeout deterministic.
    let mut options = sea_orm::ConnectOptions::new(url);
    options.max_connections(1);
    let writer_db = sea_orm::Database::connect(options).await.unwrap();
    writer_db
        .execute_unprepared("SET lock_timeout = '50ms'")
        .await
        .unwrap();
    let lock = aster_forge_db::transaction::begin(db).await.unwrap();
    lock.execute_unprepared("LOCK TABLE aster_forge_audit_logs IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let writer = writer(&writer_db, 2, 1, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    writer.record(request(1)).await.unwrap();
    let Err(BufferFlushError::Write(failure)) = writer.flush(deadline()).await else {
        panic!("expected lock timeout")
    };
    assert_eq!(failure.class, WriteFailureClass::Retryable);
    let WriteFailureCause::Persistence(error) = failure.cause else {
        panic!("lost database error")
    };
    let AuditLogStoreError::Database(error) = &*error else {
        panic!("expected a database error, got {error:?}")
    };
    assert_eq!(
        error.database_error_kind(),
        Some(aster_forge_db::DatabaseErrorKind::LockTimeout)
    );
    assert_eq!(writer.snapshot().persisted, 0);
    aster_forge_db::transaction::rollback(lock).await.unwrap();
    assert_eq!(count(db).await, 0);
    writer.retry_failed();
    writer.flush(deadline()).await.unwrap();
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 1);
    assert_eq!(count(db).await, 1);
    writer_db.close().await.unwrap();
}

#[tokio::test]
async fn explicit_producer_dependencies_order_the_shutdown_record() {
    let db = sqlite().await;
    let writer = Arc::new(AuditWriter::new(store(&db).await));
    let mut registry = RuntimeComponentRegistry::new();
    audit_component_with_writer(
        (),
        writer.clone(),
        Duration::from_secs(2),
        &["producer"],
        |()| async { Ok(()) },
        |()| async { Ok(()) },
    )
    .register(&mut registry);
    let producer_writer = writer.clone();
    registry
        .component("producer")
        .shutdown("producer_stop", None, move || {
            let writer = producer_writer.clone();
            async move {
                writer
                    .record(request(1))
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            }
        });
    registry.validate().unwrap();
    assert_eq!(
        registry
            .descriptor(AUDIT_LOGS_COMPONENT)
            .unwrap()
            .dependencies,
        ["producer"]
    );
    assert!(!registry.startup().await.aborted());
    assert!(!registry.shutdown().await.has_failures());
    assert_eq!(writer.snapshot().state, BufferedWriterState::Stopped);
    assert_eq!(count(&db).await, 1);
    db.close().await.unwrap();
}

#[tokio::test]
async fn unrepresentable_component_deadline_reports_failure_after_joining() {
    let db = sqlite().await;
    let writer = Arc::new(AuditWriter::new(store(&db).await));
    let mut registry = RuntimeComponentRegistry::new();
    audit_component_with_writer(
        (),
        writer.clone(),
        Duration::MAX,
        &[],
        |()| async { Ok(()) },
        |()| async { Ok(()) },
    )
    .register(&mut registry);
    assert!(!registry.startup().await.aborted());
    let report = registry.shutdown().await;
    assert!(report.has_failures());
    assert_eq!(writer.snapshot().state, BufferedWriterState::Stopped);
    assert!(report.phases.iter().any(|phase| matches!(&phase.status, ShutdownPhaseStatus::Failed(error) if error.contains("timeout exceeds clock range") && error.contains("worker joined"))));
    db.close().await.unwrap();
}

#[tokio::test]
async fn runtime_run_propagates_failed_audit_drain_after_database_close() {
    let db = sqlite().await;
    let writer = Arc::new(AuditWriter::new(store(&db).await));
    let fault_db = db.clone();
    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let close_writer = writer.clone();
    let close_flag = closed.clone();
    let result = AsterRuntime::builder()
        .component(runtime_component_with_shutdown(|shutdown| {
            RuntimeServiceComponent::new(
                "http",
                RuntimeComponentKind::Core,
                async {},
                shutdown,
                || async {},
            )
        }))
        .component(audit_component_with_writer(
            writer.clone(),
            writer.clone(),
            Duration::from_secs(1),
            &[],
            |writer| async move {
                writer
                    .record(request(1))
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            },
            move |_| async move {
                fault_db
                    .execute_unprepared("DROP TABLE aster_forge_audit_logs")
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            },
        ))
        .component(runtime_component(
            move |registry: &mut RuntimeComponentRegistry| {
                registry
                    .component("database")
                    .depends_on(AUDIT_MANAGER_COMPONENT)
                    .shutdown("database_close", None, move || {
                        let (db, writer, closed) =
                            (db.clone(), close_writer.clone(), close_flag.clone());
                        async move {
                            assert_eq!(writer.snapshot().state, BufferedWriterState::Stopped);
                            db.close().await.map_err(|error| error.to_string())?;
                            closed.store(true, std::sync::atomic::Ordering::SeqCst);
                            Ok(())
                        }
                    });
            },
        ))
        .run()
        .await;
    let Err(AsterRuntimeError::Shutdown { report }) = result else {
        panic!("runtime must propagate audit drain failure")
    };
    assert!(closed.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(writer.unconfirmed().len(), 1);
    assert!(
        matches!(&report.phases.iter().find(|phase| phase.name == AUDIT_MANAGER_FLUSH_SHUTDOWN_PHASE).unwrap().status, ShutdownPhaseStatus::Failed(error) if error.contains("remaining=1"))
    );
    assert_eq!(report.phases.last().unwrap().name, "database_close");
}

#[tokio::test]
async fn panicking_lifecycle_phases_flush_accepted_audit_before_database_close() {
    for phase in ["startup", "before_shutdown", "service"] {
        panic_cleanup_contract(sqlite().await, phase).await;
    }
}

async fn panic_cleanup_contract(db: DatabaseConnection, phase: &'static str) {
    let startup_panics = phase == "startup";
    let writer = Arc::new(AuditWriter::new(store(&db).await));
    let (close_writer, start_writer) = (writer.clone(), writer.clone());
    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let close_flag = closed.clone();
    let result = AsterRuntime::builder()
        .component(runtime_component_with_shutdown(|shutdown| {
            RuntimeServiceComponent::new(
                "http",
                RuntimeComponentKind::Core,
                async move {
                    assert_ne!(phase, "service", "service panicked");
                },
                shutdown,
                || async {},
            )
        }))
        .component(audit_component_with_writer(
            (),
            writer.clone(),
            Duration::from_secs(1),
            &[],
            move |()| async move {
                start_writer
                    .record(request(1))
                    .await
                    .map_err(|error| error.to_string())?;
                assert!(!startup_panics, "product startup audit hook panicked");
                Ok(())
            },
            |()| async { Ok(()) },
        ))
        .before_shutdown(move || async move {
            assert_ne!(
                phase, "before_shutdown",
                "product pre-shutdown hook panicked"
            );
        })
        .component(runtime_component(
            move |registry: &mut RuntimeComponentRegistry| {
                registry
                    .component("database")
                    .depends_on(AUDIT_MANAGER_COMPONENT)
                    .shutdown("database_close", None, move || {
                        let (db, writer, flag) =
                            (db.clone(), close_writer.clone(), close_flag.clone());
                        async move {
                            assert_eq!(writer.snapshot().state, BufferedWriterState::Stopped);
                            assert_eq!(count(&db).await, 1);
                            db.close().await.map_err(|error| error.to_string())?;
                            flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            Ok(())
                        }
                    });
            },
        ))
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
    assert_eq!(writer.snapshot().persisted, 1);
    assert_eq!(writer.unconfirmed(), []);
}

struct PanickingCancellationGuard;
impl Drop for PanickingCancellationGuard {
    fn drop(&mut self) {
        panic!("product cancellation cleanup panicked");
    }
}

#[tokio::test]
async fn producer_timeout_destructor_panic_still_drains_audit_and_joins_before_database_close() {
    cancellation_panic_cleanup_contract(sqlite().await).await;
}

async fn cancellation_panic_cleanup_contract(db: DatabaseConnection) {
    let writer = Arc::new(AuditWriter::new(store(&db).await));
    let (start_writer, shutdown_writer, close_writer) =
        (writer.clone(), writer.clone(), writer.clone());
    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let close_flag = closed.clone();
    let result = AsterRuntime::builder()
        .component(runtime_component_with_shutdown(|shutdown| {
            RuntimeServiceComponent::new(
                "http",
                RuntimeComponentKind::Core,
                async {},
                shutdown,
                || async {},
            )
        }))
        .component(runtime_component(
            |registry: &mut RuntimeComponentRegistry| {
                registry.component("producer").shutdown(
                    "producer_stop",
                    Some(Duration::from_millis(1)),
                    || async {
                        let _guard = PanickingCancellationGuard;
                        std::future::pending().await
                    },
                );
            },
        ))
        .component(audit_component_with_writer(
            (),
            writer.clone(),
            Duration::from_secs(2),
            &["producer"],
            move |()| async move {
                start_writer
                    .record(request(1))
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            },
            move |()| async move {
                shutdown_writer
                    .record(request(2))
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            },
        ))
        .component(runtime_component(
            move |registry: &mut RuntimeComponentRegistry| {
                registry
                    .component("database")
                    .depends_on(AUDIT_MANAGER_COMPONENT)
                    .shutdown("database_close", None, move || {
                        let (db, writer, flag) =
                            (db.clone(), close_writer.clone(), close_flag.clone());
                        async move {
                            assert_eq!(writer.snapshot().state, BufferedWriterState::Stopped);
                            assert_eq!(count(&db).await, 2);
                            db.close().await.map_err(|error| error.to_string())?;
                            flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            Ok(())
                        }
                    });
            },
        ))
        .run()
        .await;
    let Err(AsterRuntimeError::Shutdown { report }) = result else {
        panic!("producer cancellation panic must reach the caller after all cleanup")
    };
    assert_eq!(report.phases[0].name, "producer_stop");
    assert_eq!(
        report.phases[0].status,
        ShutdownPhaseStatus::Failed("shutdown phase panicked".into())
    );
    assert!(
        report.phases[1..]
            .iter()
            .all(|phase| phase.status == ShutdownPhaseStatus::Succeeded)
    );
    assert_eq!(report.phases.last().unwrap().name, "database_close");
    assert!(closed.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(writer.snapshot().persisted, 2);
    assert_eq!(writer.unconfirmed(), []);
}

#[tokio::test]
async fn malformed_audit_record_is_rejected_before_queue_or_overflow_admission() {
    let db = sqlite().await;
    let writer = writer(&db, 1, 100, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    for full in [false, true] {
        if full {
            writer.record(request(1)).await.unwrap();
        }
        let mut invalid = request(2);
        invalid.user_agent = Some("a".repeat(513));
        assert!(writer.record(invalid).await.is_err());
        assert!(writer.snapshot().batch_failure.is_none());
        assert!(writer.snapshot().direct_failure.is_none());
    }
    writer.flush(deadline()).await.unwrap();
    writer.record(request(3)).await.unwrap();
    writer.flush(deadline()).await.unwrap();
    assert_eq!(count(&db).await, 2);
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
async fn exact_audit_field_boundaries_admit_valid_and_reject_overflow() {
    let db = sqlite().await;
    let writer = writer(&db, 16, 16, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    for (field, maximum, refused) in [
        (0, 64, AuditLogField::Action),
        (1, 64, AuditLogField::EntityType),
        (2, 255, AuditLogField::EntityName),
        (3, 128, AuditLogField::IpAddress),
        (4, 512, AuditLogField::UserAgent),
    ] {
        for overflow in [false, true] {
            let mut record = request(field);
            let value = "x".repeat(maximum + usize::from(overflow));
            match field {
                0 => record.action = value,
                1 => record.entity_type = value,
                2 => record.entity_name = Some(value),
                3 => record.ip_address = Some(value),
                _ => record.user_agent = Some(value),
            }
            let result = writer.record(record).await;
            assert_eq!(
                result.is_ok(),
                !overflow,
                "field={field}, overflow={overflow}"
            );
            if overflow {
                let Err(AuditRecordError::Invalid { field, problem }) = result else {
                    panic!("expected an invalid record, got {result:?}");
                };
                assert_eq!(
                    (field, problem),
                    (
                        refused,
                        AuditLogFieldProblem::TooLong { max_bytes: maximum }
                    )
                );
            }
        }
    }
    writer.flush(deadline()).await.unwrap();
    assert_eq!(count(&db).await, 5);
    assert_eq!(writer.unconfirmed(), []);
    writer.stop(deadline()).await;
}

#[cfg(unix)]
#[tokio::test]
async fn recovery_file_preserves_unconfirmed_records_without_replay() {
    use aster_forge_test::temp::TestTempDir;

    let (db, writer) = writer_without_table(4, 1, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    writer.record(request(991)).await.unwrap();
    let report = writer.stop(deadline()).await;
    assert_eq!(report.snapshot.queued, 1);
    assert_eq!(writer.unconfirmed().len(), 1);

    let directory = TestTempDir::new("audit-recovery");
    let recovery_directory = directory.path().canonicalize().unwrap().join("private");
    let recovery_path = preserve_unconfirmed(&writer, &recovery_directory)
        .unwrap()
        .expect("unconfirmed record should be preserved");
    let envelope: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&recovery_path).unwrap()).unwrap();
    assert_eq!(envelope["version"], 2);
    assert_eq!(envelope["requires_database_reconciliation"], true);
    assert_eq!(envelope["queued"], 1);
    assert_eq!(envelope["batch_failure_class"], "Permanent");
    assert!(envelope["direct_failure_class"].is_null());
    assert!(!envelope.to_string().contains("no such table"));
    assert_eq!(envelope["records"][0]["entity_id"], 991);
    // The key lets the operator write the record again without duplicating an entry an unknown
    // commit stored.
    assert_eq!(
        envelope["records"][0]["idempotency_key"],
        writer.unconfirmed()[0].idempotency_key.as_str()
    );
    assert_eq!(writer.unconfirmed().len(), 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&recovery_directory)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&recovery_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    db.close().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn recovery_requires_stopped_writer_and_finish_never_hides_incomplete_drain() {
    let (db, writer) = writer_without_table(4, 1, Duration::from_secs(30)).await;
    let root = aster_forge_test::temp::TestTempDir::new("audit-finish");
    let directory = root.path().canonicalize().unwrap().join("private");
    assert_eq!(
        preserve_unconfirmed(&writer, &directory)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
    assert!(!directory.exists());
    writer.start().await.unwrap();
    writer.record(request(992)).await.unwrap();
    let error = finish_audit(
        Err::<(), _>(std::io::Error::other("original service failure")),
        &writer,
        &directory,
        Duration::from_secs(1),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("original service failure"));
    assert!(error.to_string().contains("saved to"));
    assert!(
        finish_audit(Ok(()), &writer, &directory, Duration::ZERO)
            .await
            .is_err()
    );
    assert_eq!(writer.unconfirmed().len(), 1);
    let alias = root.path().canonicalize().unwrap().join("alias");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&directory, &alias).unwrap();
        assert!(preserve_unconfirmed(&writer, &alias).is_err());
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn empty_recovery_preserves_service_result_without_creating_storage() {
    let db = sqlite().await;
    let writer = AuditWriter::new(store(&db).await);
    let root = aster_forge_test::temp::TestTempDir::new("audit-empty");
    let directory = root.join("absent");
    assert_eq!(
        finish_audit(Ok(42), &writer, &directory, Duration::ZERO)
            .await
            .unwrap(),
        42
    );
    assert!(preserve_unconfirmed(&writer, &directory).unwrap().is_none());
    assert!(!directory.exists());
    let error = finish_audit(
        Err::<(), _>(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "service",
        )),
        &writer,
        &directory,
        Duration::ZERO,
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
    db.close().await.unwrap();
}

#[cfg(not(unix))]
#[tokio::test]
async fn unsupported_recovery_platform_fails_closed() {
    let (db, writer) = writer_without_table(4, 1, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    writer.record(request(993)).await.unwrap();
    writer.stop(deadline()).await;
    let root = aster_forge_test::temp::TestTempDir::new("audit-unsupported");
    let path = root.join("absent");
    assert_eq!(
        preserve_unconfirmed(&writer, &path).unwrap_err().kind(),
        std::io::ErrorKind::Unsupported
    );
    assert!(!path.exists());
}
