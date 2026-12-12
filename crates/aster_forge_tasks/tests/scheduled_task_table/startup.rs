//! Startup: the tasks set makes the store ready, and broken or foreign schemas refuse to start.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// An empty database plus the tasks set gives a `ForgeReady` the store connects from, and the
/// store works; a runtime that runs no migrations gets the same proof from the preflight.
pub(super) async fn the_tasks_set_makes_the_store_ready(backend: Backend) {
    let (database, db) = backend.open().await;
    let (clock, process) = Tasks::clock();
    let ready = migrate_tasks(&db, process).await.expect("migrate");
    assert_eq!(
        ready
            .tables()
            .iter()
            .map(aster_forge_db::schema::TableSpec::table)
            .collect::<Vec<_>>(),
        [
            TABLE,
            "aster_forge_scheduled_task_events",
            "aster_forge_tasks",
            "aster_forge_task_lanes"
        ],
        "the domain's set declares the scheduled tables and the task queue's"
    );
    aster_forge_tasks::TaskStore::connect(&ready, owner("runtime-a")).expect("the task store too");
    let store = Tasks::connect(&ready, clock);
    store
        .at(at(0, 0))
        .ensure_scheduled_task(entry())
        .await
        .expect("write");
    let preflight = SchemaPreflight::new(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .require::<ScheduledTaskDbStore>()
    .require::<aster_forge_tasks::TaskStore>()
    .run()
    .await
    .expect("preflight");
    ScheduledTaskDbStore::connect(&preflight, ()).expect("store from the preflight");
    aster_forge_tasks::TaskStore::connect(&preflight, owner("runtime-a"))
        .expect("task store from the preflight");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Without the tasks set, the store refuses to connect and names exactly the missing table and
/// the domain to extend; the preflight reports the same table missing on the database.
pub(super) async fn without_the_tasks_set_the_table_is_missing(backend: Backend) {
    let (database, db) = backend.open().await;
    let ready = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("no domain");
    let error = ScheduledTaskDbStore::connect(&ready, ()).expect_err("tasks not extended");
    assert_eq!(error.domain(), &DOMAIN);
    assert_eq!(
        error.unverified(),
        [
            SchemaGap::Table(TABLE),
            SchemaGap::Table("aster_forge_scheduled_task_events")
        ]
    );
    assert!(
        error.store().ends_with("ScheduledTaskDbStore"),
        "{}",
        error.store()
    );
    assert!(
        error
            .to_string()
            .contains("extend `com.astercosm.forge.tasks`'s migrations"),
        "{error}"
    );

    let error = SchemaPreflight::new(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .require::<ScheduledTaskDbStore>()
    .run()
    .await
    .expect_err("no table");
    let SchemaPreflightError::Check(SchemaCheckError::SchemaOutdated(outdated)) = error else {
        panic!("expected a schema gap, got {error:?}");
    };
    assert_eq!(
        outdated.gaps(),
        [
            SchemaGap::Table(TABLE),
            SchemaGap::Table("aster_forge_scheduled_task_events")
        ]
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A column dropped after the migrations ran fails the next startup with exactly that column.
pub(super) async fn a_dropped_column_fails_startup_with_that_column(backend: Backend) {
    let (database, db) = backend.open().await;
    migrate_tasks(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("migrate");
    db.execute_sql(&format!("ALTER TABLE {TABLE} DROP COLUMN last_finished_at"))
        .await
        .expect("drop column");
    let error = migrate_tasks(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("column gone");
    let ForgeMigrationsError::Schema(SchemaCheckError::SchemaOutdated(outdated)) = &error else {
        panic!("expected a schema gap, got {error:?}");
    };
    assert_eq!(
        outdated.gaps(),
        [SchemaGap::Columns {
            table: TABLE,
            columns: vec!["last_finished_at"],
        }]
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Extending the tasks domain twice is an assembly error before any database access.
pub(super) async fn extending_tasks_twice_is_refused(backend: Backend) {
    let (database, db) = backend.open().await;
    let error = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new()
            .extend(migrations())
            .extend(migrations()),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("tasks twice");
    assert!(
        matches!(
            &error,
            ForgeMigrationsError::Assembly(ForgeMigrationsAssemblyError::DuplicateDomain(domain))
                if domain == &DOMAIN
        ),
        "{error:?}"
    );
    assert!(
        !has_table(&db, FORGE_MIGRATION_TABLE).await,
        "nothing touched the database"
    );
    assert!(!has_table(&db, TABLE).await);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// History entries this build does not know stop startup before any change: the tasks entries
/// when the domain is no longer extended, and a tasks entry from a newer build.
pub(super) async fn unknown_tasks_history_is_refused(backend: Backend) {
    let (database, db) = backend.open().await;
    migrate_tasks(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("migrate");

    let error = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("tasks dropped from the build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(
        unknown.unknown,
        [
            "com.astercosm.forge.tasks/m20261204_000001_scheduled_tasks",
            "com.astercosm.forge.tasks/m20261211_000001_tasks",
            "com.astercosm.forge.tasks/m20261211_000002_task_lanes",
            "com.astercosm.forge.tasks/m20261212_000001_scheduled_task_events",
        ]
    );

    let future = "com.astercosm.forge.tasks/m20991231_000001_future";
    db.execute_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        match db.get_database_backend() {
            DatabaseBackend::Postgres => {
                "INSERT INTO aster_forge_migrations (version, applied_at) VALUES ($1, 0)"
            }
            _ => "INSERT INTO aster_forge_migrations (version, applied_at) VALUES (?, 0)",
        },
        [future.into()],
    ))
    .await
    .expect("record a future entry");
    let error = migrate_tasks(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("entry from a newer build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(unknown.unknown, [future]);
    db.close().await.expect("close");
    database.cleanup().await;
}
