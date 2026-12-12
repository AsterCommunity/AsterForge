//! The first ensure is one insert, and a later failure cannot fail it.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use aster_forge_tasks::ScheduledTaskEnsured;

use super::*;

/// A store over `db`, verified by the preflight a runtime-only consumer runs.
pub(super) async fn preflight_store(db: &DatabaseConnection) -> Tasks {
    let (clock, process) = Tasks::clock();
    Tasks::connect(
        &SchemaPreflight::new(db, process)
            .require::<ScheduledTaskDbStore>()
            .run()
            .await
            .expect("preflight"),
        clock,
    )
}

/// The catalog row of [`KEY`], read the way `ActiveModel::insert` read it back after its insert.
async fn read_task_row(db: &DatabaseConnection) -> Result<Option<sea_orm::QueryResult>, DbErr> {
    db.query_one_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        match db.get_database_backend() {
            DatabaseBackend::Postgres => {
                "SELECT display_name, next_run_at FROM aster_forge_scheduled_tasks \
                 WHERE task_id = $1"
            }
            _ => {
                "SELECT display_name, next_run_at FROM aster_forge_scheduled_tasks \
                 WHERE task_id = ?"
            }
        },
        [KEY.id().into()],
    ))
    .await
}

/// The statements of every store call a tick makes, none of which fails (#449): `PostgreSQL` would
/// log each failure.
///
/// - The first ensure reads, then inserts, and nothing is read after the insert (#211), where
///   `ActiveModel::insert` read the row back on `MySQL`. The pause-point test below shows that a
///   statement after the insert could fail while the row is already stored; this shows none is
///   issued. Ensuring an existing task is one read, and an update only when the display name
///   changed.
/// - A claim is one `UPDATE ... RETURNING`, due or not; without `RETURNING` (`MySQL`) one read, and
///   the update only when the firing is due. A completion is one update.
pub(super) async fn store_calls_run_the_fewest_statements(backend: Backend) {
    use aster_forge_db::DbQueryKind::{Insert, Select, Update};
    use aster_forge_db::testing::statement_log::LoggedStatement::Succeeded;
    use aster_forge_db::testing::statement_log::StatementLog;

    let (database, db) = backend.open().await;
    migrate_tasks(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("migrate");
    let log = std::sync::Arc::new(StatementLog::default());
    let handles = recorded_connection(&database, log.clone()).await;
    let store = preflight_store(handles.writer()).await;
    log.clear();
    let added = store
        .at(at(0, 0))
        .ensure_scheduled_task(entry())
        .await
        .expect("ensure");
    assert_eq!(added, ScheduledTaskEnsured::Added);
    assert_eq!(
        log.take(),
        [Succeeded(Select), Succeeded(Insert)],
        "the first ensure"
    );
    let added = store
        .at(at(60, 0))
        .ensure_scheduled_task(entry())
        .await
        .expect("ensure again");
    assert_eq!(added, ScheduledTaskEnsured::Present);
    assert_eq!(log.take(), [Succeeded(Select)], "an unchanged task");
    store
        .at(at(60, 0))
        .ensure_scheduled_task(ScheduledTaskCatalogEntry {
            display_name: "Cleanup v2",
            ..entry()
        })
        .await
        .expect("refresh");
    assert_eq!(
        log.take(),
        [Succeeded(Select), Succeeded(Update)],
        "a renamed task"
    );
    assert_eq!(
        column(handles.writer(), &KEY.id(), "display_name")
            .await
            .as_deref(),
        Some("Cleanup v2")
    );

    let (due, declined) = match db.get_database_backend() {
        DatabaseBackend::MySql => (
            vec![Succeeded(Select), Succeeded(Update)],
            vec![Succeeded(Select)],
        ),
        // `RETURNING` makes the claim a query, which the log names by its first keyword too.
        _ => (vec![Succeeded(Update)], vec![Succeeded(Update)]),
    };
    log.clear();
    let claim = store
        .at(at(60, 0))
        .claim_scheduled_task(request(&owner("runtime-a")))
        .await
        .expect("claim")
        .expect("due");
    assert_eq!(claim.scheduled_at, at(0, 0));
    assert_eq!(log.take(), due, "a due claim");
    let held = store
        .at(at(61, 0))
        .claim_scheduled_task(request(&owner("runtime-b")))
        .await
        .expect("claim");
    assert_eq!(held, None);
    assert_eq!(log.take(), declined, "a declined claim");
    assert_eq!(
        store
            .at(at(62, 0))
            .complete_scheduled_task(ScheduledTaskCompletion {
                claim,
                outcome: ScheduledRunOutcome::Idle,
                started_at: at(62, 0),
                finished_at: at(62, 0),
                interval: std::time::Duration::from_secs(5),
            })
            .await
            .expect("complete"),
        FencedWrite::Applied
    );
    // The row is locked (the fence is checked on what it reads), then written; an idle run of a
    // healthy task appends no event. `PostgreSQL` probes for an aborted transaction before its
    // commit (`SELECT 1`).
    let completion = match db.get_database_backend() {
        DatabaseBackend::Postgres => vec![Succeeded(Select), Succeeded(Update), Succeeded(Select)],
        _ => vec![Succeeded(Select), Succeeded(Update)],
    };
    assert_eq!(log.take(), completion, "a completion");
    handles.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Two runtimes ensure a new task at once: the second inserts between the first's read (no row)
/// and its insert (`scheduled_task_ensure.before_insert`). The first's insert fails on the taken
/// key, and its ensure succeeds on the row the second wrote, whose schedule it keeps.
pub(super) async fn an_ensure_that_loses_the_first_insert_succeeds(backend: Backend) {
    use aster_forge_db::testing::interleave::Scenario;

    let (database, db) = backend.open().await;
    let store = store_on(&db).await;
    let scenario = Scenario::new();
    let before_insert = scenario
        .arm("scheduled_task_ensure.before_insert")
        .expect("arm");
    let first = store.clone();
    let ensure = scenario.spawn("first", async move {
        first
            .at(at(5, 0))
            .ensure_scheduled_task(ScheduledTaskCatalogEntry {
                display_name: "Cleanup v2",
                ..entry()
            })
            .await
    });
    let paused = before_insert.reached().await.expect("no row was read");
    // Not a scenario task, so the armed point does not stop it.
    assert_eq!(
        store
            .at(at(0, 0))
            .ensure_scheduled_task(entry())
            .await
            .expect("the second ensure"),
        ScheduledTaskEnsured::Added
    );
    paused.release();
    assert_eq!(
        ensure
            .join()
            .await
            .expect("ensure task")
            .expect("the row is there"),
        ScheduledTaskEnsured::Present,
        "the first ensure added nothing"
    );
    assert_eq!(count_rows(&db, TABLE).await, 1);
    assert_eq!(
        column(&db, &KEY.id(), "display_name").await.as_deref(),
        Some("Cleanup v2")
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Statements that lock every reader out of the catalog table on one connection, and the one
/// that lets them back in.
fn reader_lock(backend: Backend) -> (&'static [&'static str], &'static str) {
    match backend {
        // In the default rollback journal an exclusive lock keeps every reader out.
        Backend::Sqlite => (&["BEGIN EXCLUSIVE"], "ROLLBACK"),
        #[cfg(feature = "database-container-tests")]
        Backend::Postgres => (
            &[
                "BEGIN",
                "LOCK TABLE aster_forge_scheduled_tasks IN ACCESS EXCLUSIVE MODE",
            ],
            "ROLLBACK",
        ),
        #[cfg(feature = "database-container-tests")]
        Backend::MySql => (
            &["LOCK TABLES aster_forge_scheduled_tasks WRITE"],
            "UNLOCK TABLES",
        ),
    }
}

/// A failure after the insert cannot fail the ensure (#211). The ensure is paused right after its
/// insert (`scheduled_task_ensure.after_insert`) while another connection locks every reader out
/// of the table: from then on any statement on the store's connection fails with a retryable lock
/// timeout, the failure `ActiveModel::insert`'s read-back (on `MySQL`) reported as a failed ensure
/// although the row was stored. The ensure still succeeds, exactly one row exists, and it holds
/// what the ensure was given.
pub(super) async fn a_failure_after_the_insert_cannot_fail_the_ensure(backend: Backend) {
    use aster_forge_db::testing::interleave::Scenario;
    use aster_forge_db::{DatabaseErrorKind, DbError};

    let (database, db) = backend.open().await;
    migrate_tasks(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("migrate");
    // The store gets one connection whose lock waits end quickly, the locker another.
    let store_db = second_connection(&database).await;
    aster_forge_db::testing::lock_wait::short_lock_waits(&store_db)
        .await
        .expect("short lock waits");
    let store = preflight_store(&store_db).await;
    let locker = second_connection(&database).await;

    let scenario = Scenario::new();
    let after_insert = scenario
        .arm("scheduled_task_ensure.after_insert")
        .expect("arm");
    let writer = store.clone();
    let ensure = scenario.spawn("ensure", async move {
        writer.at(at(0, 0)).ensure_scheduled_task(entry()).await
    });
    let paused = after_insert
        .reached()
        .await
        .expect("paused after the insert");
    let (lock, unlock) = reader_lock(backend);
    for statement in lock {
        locker
            // `MySQL`'s `LOCK TABLES` is outside the prepared-statement protocol.
            .execute_unprepared_sql(statement, None)
            .await
            .expect("lock readers out");
    }
    paused.release();
    let ensured = ensure.join().await.expect("ensure task");

    // The lock is real for the read-back path: the read `ActiveModel::insert` issued after its
    // insert now fails on the store's connection with a retryable lock timeout.
    let read_back = read_task_row(&store_db)
        .await
        .expect_err("readers are locked out");
    assert_eq!(
        DbError::from(read_back).database_error_kind(),
        Some(DatabaseErrorKind::LockTimeout)
    );
    // An ensure fails with the same error.
    let blocked = store
        .at(at(0, 0))
        .ensure_scheduled_task(entry())
        .await
        .expect_err("readers are locked out");
    let ScheduledTaskStoreError::Database(blocked) = blocked else {
        panic!("expected a database error, got {blocked:?}");
    };
    assert_eq!(
        blocked.database_error_kind(),
        Some(DatabaseErrorKind::LockTimeout)
    );
    assert!(blocked.is_retryable());
    locker
        .execute_unprepared_sql(unlock, None)
        .await
        .expect("unlock");

    ensured.unwrap_or_else(|error| {
        panic!("the catalogued task was reported as failed: {error:?}");
    });
    assert_eq!(count_rows(&db, TABLE).await, 1, "exactly one row");
    let row = read_task_row(&db)
        .await
        .expect("the read works again")
        .expect("the inserted row is there");
    assert_eq!(
        row.try_get::<String>("", "display_name")
            .expect("display_name"),
        "Cleanup"
    );
    assert_eq!(
        row.try_get::<DateTime<Utc>>("", "next_run_at")
            .expect("next_run_at"),
        at(0, 0),
        "the row the ensure was given"
    );
    locker.close().await.expect("close");
    store_db.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}
