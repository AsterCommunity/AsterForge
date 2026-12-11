//! Startup: the mail set makes the store ready, and broken or foreign schemas refuse to start.

#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// An empty database plus the mail set gives a `ForgeReady` the store connects from, and the
/// store works; a runtime that runs no migrations gets the same proof from the preflight.
pub(super) async fn the_mail_set_makes_the_store_ready(backend: Backend) {
    let (database, db) = backend.open().await;
    let ready = migrate_mail(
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
    let store = MailOutboxStore::connect(&ready, instance()).expect("store");
    enqueue(&store, &db, request("operator@example.com"))
        .await
        .expect("write")
        .created();
    assert_eq!(store.count_active().await.expect("count"), 1);
    let preflight = SchemaPreflight::new(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .require::<MailOutboxStore>()
    .run()
    .await
    .expect("preflight");
    MailOutboxStore::connect(&preflight, instance()).expect("store from the preflight");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Without the mail set, the store refuses to connect and names exactly the missing table and
/// the domain to extend; the preflight reports the same table missing on the database.
pub(super) async fn without_the_mail_set_the_table_is_missing(backend: Backend) {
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
    let error = MailOutboxStore::connect(&ready, instance()).expect_err("mail not extended");
    assert_eq!(error.domain(), &DOMAIN);
    assert_eq!(error.unverified(), [SchemaGap::Table(TABLE)]);
    assert!(
        error.store().ends_with("MailOutboxStore"),
        "{}",
        error.store()
    );
    assert!(
        error
            .to_string()
            .contains("extend `com.astercosm.forge.mail`'s migrations"),
        "{error}"
    );

    let error = SchemaPreflight::new(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .require::<MailOutboxStore>()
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
    migrate_mail(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("migrate");
    db.execute_sql(&format!("ALTER TABLE {TABLE} DROP COLUMN last_error"))
        .await
        .expect("drop column");
    let error = migrate_mail(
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
            columns: vec!["last_error"],
        }]
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Extending the mail domain twice is an assembly error before any database access.
pub(super) async fn extending_mail_twice_is_refused(backend: Backend) {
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
    .expect_err("mail twice");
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

/// History entries this build does not know stop startup before any change: the mail entries
/// when the domain is no longer extended, and a mail entry from a newer build.
pub(super) async fn unknown_mail_history_is_refused(backend: Backend) {
    let (database, db) = backend.open().await;
    migrate_mail(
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
    .expect_err("mail dropped from the build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(
        unknown.unknown,
        ["com.astercosm.forge.mail/m20261204_000001_mail_outbox"]
    );

    let future = "com.astercosm.forge.mail/m20991231_000001_future";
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
    let error = migrate_mail(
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
