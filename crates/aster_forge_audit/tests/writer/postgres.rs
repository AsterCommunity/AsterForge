//! The writer against `PostgreSQL` (feature `database-container-tests`): constraint failures,
//! blocked drains and the writer's own retries.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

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
        "read_only",
    ] {
        let fixture = container
            .create_database(&format!("audit_{}", uuid::Uuid::new_v4().simple()))
            .await;
        let db = fixture.connect().await;
        schema(&db).await;
        match case {
            "persistence" => persistence_contract(&db).await,
            "failure" => invalid_batch_contract(&db).await,
            "runtime" => runtime_contract(db.clone(), Drain::Succeeds).await,
            "runtime_failure" => runtime_contract(db.clone(), Drain::Fails).await,
            "runtime_service_panic" => panic_cleanup_contract(db.clone(), "service").await,
            "runtime_cancel_panic" => cancellation_panic_cleanup_contract(db.clone()).await,
            "constraint" => postgres_constraint_failure(&db).await,
            "timeout" => postgres_blocked_drain(&db).await,
            "read_only" => postgres_read_only_server(fixture.url(), &db).await,
            _ => postgres_safe_retry(fixture.url(), &db).await,
        }
        if !case.starts_with("runtime") {
            db.close().await.unwrap();
        }
        fixture.cleanup().await;
    }
}

async fn postgres_constraint_failure(db: &DatabaseConnection) {
    use aster_forge_db::DatabaseErrorKind;
    db.execute_sql("CREATE UNIQUE INDEX audit_entity_unique ON aster_forge_audit_logs (entity_id)")
        .await
        .unwrap();
    let writer = writer(db, 4, 2, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    writer.record(request(1)).await.unwrap();
    writer.record(request(1)).await.unwrap();
    assert!(matches!(
        writer.flush(Instant::now() + Duration::from_secs(2)).await,
        Err(BufferFlushError::Deadline)
    ));
    let failure = writer.snapshot().writer.batch_failure.expect("refused");
    assert_eq!(failure.class, WriteFailureClass::NotCommitted);
    assert_eq!(failure.native_code.as_deref(), Some("sqlstate 23505"));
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
    // Halving stored the first record. The second waits for the index to go, and then is stored.
    assert_eq!(count(db).await, 1);
    db.execute_sql("DROP INDEX audit_entity_unique")
        .await
        .unwrap();
    writer
        .flush(Instant::now() + Duration::from_secs(15))
        .await
        .unwrap();
    assert_eq!(count(db).await, 2);
    assert_eq!(writer.stop(deadline()).await.snapshot.queued, 0);
}

async fn postgres_blocked_drain(db: &DatabaseConnection) {
    let lock = aster_forge_db::transaction::begin_write(db).await.unwrap();
    lock.execute_sql("LOCK TABLE aster_forge_audit_logs IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let writer = writer(db, 2, 1, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    writer.record(request(1)).await.unwrap();
    let report = writer
        .stop(Instant::now() + Duration::from_millis(100))
        .await;
    assert_eq!(report.drain, aster_forge_runtime::DrainDeadline::Elapsed);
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
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 0);
}

/// A lock the writer cannot get is ridden out: a flush with time left waits for the retry.
async fn postgres_safe_retry(url: &str, db: &DatabaseConnection) {
    // A dedicated one-connection writer pool makes the session lock timeout deterministic.
    let mut options = sea_orm::ConnectOptions::new(url);
    options.max_connections(1);
    let writer_db = sea_orm::Database::connect(options).await.unwrap();
    aster_forge_db::testing::lock_wait::short_lock_waits(&writer_db)
        .await
        .unwrap();
    let lock = aster_forge_db::transaction::begin_write(db).await.unwrap();
    lock.execute_sql("LOCK TABLE aster_forge_audit_logs IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let writer = writer(&writer_db, 2, 1, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    writer.record(request(1)).await.unwrap();
    assert!(matches!(
        writer.flush(Instant::now() + Duration::from_secs(1)).await,
        Err(BufferFlushError::Deadline)
    ));
    let snapshot = writer.snapshot().writer;
    assert!(snapshot.batch_retry.is_some());
    let failure = snapshot.batch_failure.expect("a lock timeout");
    assert_eq!(failure.class, WriteFailureClass::NotCommitted);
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
    assert_eq!(writer.snapshot().writer.persisted, 0);
    aster_forge_db::transaction::rollback(lock).await.unwrap();
    writer.flush(deadline()).await.unwrap();
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 1);
    assert_eq!(count(db).await, 1);
    writer_db.close().await.unwrap();
}

/// A server that turned read-only (a failover) refuses the batch with `25006`, a held
/// failure: the writer stores the batch once the server accepts writes again.
async fn postgres_read_only_server(url: &str, db: &DatabaseConnection) {
    // One connection, so the session setting reaches the writer's transactions.
    let mut options = sea_orm::ConnectOptions::new(url);
    options.max_connections(1);
    let writer_db = sea_orm::Database::connect(options).await.unwrap();
    let writer = writer(&writer_db, 2, 1, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    writer_db
        .execute_sql("SET default_transaction_read_only = on")
        .await
        .unwrap();
    writer.record(request(1)).await.unwrap();
    assert!(matches!(
        writer.flush(Instant::now() + Duration::from_secs(1)).await,
        Err(BufferFlushError::Deadline)
    ));
    let snapshot = writer.snapshot().writer;
    assert!(snapshot.batch_retry.is_some());
    let failure = snapshot.batch_failure.expect("a refused write");
    assert_eq!(failure.class, WriteFailureClass::NotCommitted);
    let WriteFailureCause::Persistence(error) = failure.cause else {
        panic!("lost database error")
    };
    let AuditLogStoreError::Database(aster_forge_db::DbError::Driver(driver)) = &*error else {
        panic!("expected a driver error, got {error:?}")
    };
    assert_eq!(
        driver.code(),
        aster_forge_db::SqlState::parse("25006").map(aster_forge_db::DriverCode::SqlState)
    );
    writer_db
        .execute_sql("SET default_transaction_read_only = off")
        .await
        .unwrap();
    writer.flush(deadline()).await.unwrap();
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 1);
    assert_eq!(count(db).await, 1);
    writer_db.close().await.unwrap();
}
