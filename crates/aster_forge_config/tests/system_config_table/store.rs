//! Startup: the config set makes the store ready, and broken or foreign schemas refuse to start.

use super::*;

/// An empty database plus the config set gives a `ForgeReady` the store connects from, and the
/// store works; a runtime that runs no migrations gets the same proof from the preflight.
pub(super) async fn the_config_set_makes_the_store_ready(backend: Backend) {
    let (database, db) = backend.open().await;
    let ready = migrate_config(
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
        [TABLE, "aster_forge_system_config_lock"]
    );
    let store = SystemConfigStore::connect(&ready, SEED_CONFIG).expect("store");
    assert_eq!(
        store.ensure_defaults().await.expect("seed"),
        SeedReport {
            inserted: 2,
            deprecated_deleted: 0,
        }
    );
    let preflight = SchemaPreflight::new(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .require::<SystemConfigStore>()
    .run()
    .await
    .expect("preflight");
    let reader =
        SystemConfigStore::connect(&preflight, SEED_CONFIG).expect("store from the preflight");
    assert_eq!(
        reader.list_all().await.expect("list"),
        store.list_all().await.expect("list")
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Without the config set, the store refuses to connect and names exactly the missing tables and
/// the domain to extend; the preflight reports the same tables missing on the database.
pub(super) async fn without_the_config_set_the_table_is_missing(backend: Backend) {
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
    let error = SystemConfigStore::connect(&ready, SEED_CONFIG).expect_err("not extended");
    assert_eq!(error.domain(), &DOMAIN);
    assert_eq!(
        error.unverified(),
        [
            SchemaGap::Table(TABLE),
            SchemaGap::Table("aster_forge_system_config_lock")
        ]
    );
    assert!(
        error.store().ends_with("SystemConfigStore"),
        "{}",
        error.store()
    );
    assert!(
        error
            .to_string()
            .contains("extend `com.astercosm.forge.config`'s migrations"),
        "{error}"
    );
    let error = SchemaPreflight::new(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .require::<SystemConfigStore>()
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
            SchemaGap::Table("aster_forge_system_config_lock")
        ]
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A column dropped after the migrations ran fails the next startup with exactly that column.
pub(super) async fn a_dropped_column_fails_startup_with_that_column(backend: Backend) {
    let (database, db) = backend.open().await;
    migrate_config(
        &db,
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("migrate");
    db.execute_sql(&format!("ALTER TABLE {TABLE} DROP COLUMN namespace"))
        .await
        .expect("drop column");
    let error = migrate_config(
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
            columns: vec!["namespace"],
        }]
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Extending the config domain twice is an assembly error before any database access.
pub(super) async fn extending_config_twice_is_refused(backend: Backend) {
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
    .expect_err("config twice");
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

/// History entries this build does not know stop startup before any change: the config entries
/// when the domain is no longer extended, and a config entry from a newer build.
pub(super) async fn unknown_config_history_is_refused(backend: Backend) {
    let (database, db) = backend.open().await;
    migrate_config(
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
    .expect_err("config dropped from the build");
    let ForgeMigrationsError::UnknownHistory(unknown) = &error else {
        panic!("expected unknown history, got {error:?}");
    };
    assert_eq!(
        unknown.unknown,
        [
            "com.astercosm.forge.config/m20261204_000001_system_config",
            "com.astercosm.forge.config/m20261223_000001_system_config_lock",
        ]
    );
    let future = "com.astercosm.forge.config/m20991231_000001_future";
    db.execute_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        placeholders(
            db.get_database_backend(),
            "INSERT INTO aster_forge_migrations (version, applied_at) VALUES (?, 0)",
        ),
        [future.into()],
    ))
    .await
    .expect("record a future entry");
    let error = migrate_config(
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
