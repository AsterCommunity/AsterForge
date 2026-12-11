//! Startup: the audit set makes the store ready, and broken or foreign schemas refuse to start.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// An empty database plus the audit set gives a `ForgeReady` the store connects from, and the
/// store works.
pub(super) async fn the_audit_set_makes_the_store_ready(backend: Backend) {
    let (database, db) = backend.open().await;
    let ready = migrate_audit(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("migrate");
    assert_eq!(
        ready
            .tables()
            .iter()
            .map(aster_forge_db::schema::TableSpec::table)
            .collect::<Vec<_>>(),
        [TABLE]
    );
    let store = AuditLogStore::connect(&ready, aster_forge_db::DbHandles::single(db.clone()))
        .expect("store");
    create(&store, &db, request("server_start"))
        .await
        .expect("write")
        .created();
    // A runtime that runs no migrations gets the same proof from the preflight.
    let preflight = SchemaPreflight::new(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .require::<AuditLogStore>()
    .run()
    .await
    .expect("preflight");
    AuditLogStore::connect(&preflight, aster_forge_db::DbHandles::single(db.clone()))
        .expect("store from the preflight");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Without the audit set, the store refuses to connect and names exactly the missing table and
/// the domain to extend; the preflight reports the same table missing on the database.
pub(super) async fn without_the_audit_set_the_table_is_missing(backend: Backend) {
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
    let error = AuditLogStore::connect(&ready, aster_forge_db::DbHandles::single(db.clone()))
        .expect_err("audit not extended");
    assert_eq!(error.domain(), &DOMAIN);
    assert_eq!(error.unverified(), [SchemaGap::Table(TABLE)]);
    assert!(
        error.store().ends_with("AuditLogStore"),
        "{}",
        error.store()
    );
    assert!(
        error
            .to_string()
            .contains("extend `com.astercosm.forge.audit`'s migrations"),
        "{error}"
    );

    let error = SchemaPreflight::new(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .require::<AuditLogStore>()
    .run()
    .await
    .expect_err("no table");
    let SchemaPreflightError::Check(SchemaCheckError::SchemaOutdated(outdated)) = error else {
        panic!("expected a schema gap, got {error:?}");
    };
    assert_eq!(outdated.gaps(), [SchemaGap::Table(TABLE)]);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A column dropped after the migrations ran fails the next startup with exactly that column.
pub(super) async fn a_dropped_column_fails_startup_with_that_column(backend: Backend) {
    let (database, db) = backend.open().await;
    migrate_audit(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("migrate");
    db.execute_sql(&format!("ALTER TABLE {TABLE} DROP COLUMN user_agent"))
        .await
        .expect("drop column");
    let error = migrate_audit(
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
            columns: vec!["user_agent"],
        }]
    );
    let error = SchemaPreflight::new(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .require::<AuditLogStore>()
    .run()
    .await
    .expect_err("column gone");
    let SchemaPreflightError::Check(SchemaCheckError::SchemaOutdated(outdated)) = error else {
        panic!("expected a schema gap, got {error:?}");
    };
    assert_eq!(
        outdated.gaps(),
        [SchemaGap::Columns {
            table: TABLE,
            columns: vec!["user_agent"],
        }],
        "the preflight names exactly the dropped column"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Extending the audit domain twice is an assembly error before any database access.
pub(super) async fn extending_audit_twice_is_refused(backend: Backend) {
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
    .expect_err("audit twice");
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

/// History entries this build does not know stop startup before any change: an audit entry from
/// a newer build, and the audit entries when the domain is no longer extended.
pub(super) async fn unknown_audit_history_is_refused(backend: Backend) {
    let (database, db) = backend.open().await;
    migrate_audit(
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
    .expect_err("audit dropped from the build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(
        unknown.unknown,
        ["com.astercosm.forge.audit/m20261204_000001_audit_logs"]
    );

    let future = "com.astercosm.forge.audit/m20991231_000001_future";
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
    let error = migrate_audit(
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
