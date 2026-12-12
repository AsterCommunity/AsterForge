//! Migration smoke tests.

use aster_forge_test::temp::SqliteTestDatabase;
use sea_orm::{ConnectionTrait as _, Database};
use sea_orm_migration::prelude::MigratorTrait;
use sea_orm_migration::prelude::SchemaManager;

const FORGE_TABLES: [&str; 7] = [
    "aster_forge_runtime_leases",
    "aster_forge_scheduled_tasks",
    "aster_forge_tasks",
    "aster_forge_task_lanes",
    "aster_forge_system_config",
    "aster_forge_mail_outbox",
    "aster_forge_audit_logs",
];

/// The Forge entries come from the extended migration sets, under their domain prefixes, and
/// the product list never repeats one.
#[tokio::test]
async fn forge_tables_come_from_their_own_migration_sets() {
    let database = SqliteTestDatabase::new("foundation-forge-sets");
    let db = Database::connect(database.url())
        .await
        .expect("connect sqlite migration test database");
    let clock = aster_forge_db::clock::Clock::new(std::sync::Arc::new(
        aster_forge_utils::time::SystemClock,
    ));
    {{crate_name}}_migration::run(&db, clock)
        .await
        .expect("apply and verify migrations");
    let forge: Vec<String> = db
        .query_all_raw(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            format!(
                "SELECT version FROM {}",
                aster_forge_db_migration::FORGE_MIGRATION_TABLE
            ),
        ))
        .await
        .expect("read the Forge history")
        .into_iter()
        .map(|row| row.try_get_by_index(0).expect("version"))
        .collect();
    let product: Vec<String> = {{crate_name}}_migration::Migrator::migrations()
        .iter()
        .map(|migration| migration.name().to_string())
        .collect();
    // The history records `<domain>/<entry>`; the product list holds bare entry names.
    let forge_entries: Vec<&str> = forge
        .iter()
        .map(|name| {
            name.split_once('/')
                .map(|(_, entry)| entry)
                .expect("a Forge entry is recorded as <domain>/<entry>")
        })
        .collect();
    assert!(
        product
            .iter()
            .all(|name| !forge_entries.contains(&name.as_str())),
        "the product list never repeats Forge entries: {product:?}"
    );
    for entry in [
        "com.astercosm.forge.runtime/m20261204_000001_runtime_leases",
        "com.astercosm.forge.tasks/m20261204_000001_scheduled_tasks",
        "com.astercosm.forge.tasks/m20261211_000001_tasks",
        "com.astercosm.forge.tasks/m20261211_000002_task_lanes",
        "com.astercosm.forge.mail/m20261204_000001_mail_outbox",
        "com.astercosm.forge.audit/m20261204_000001_audit_logs",
        "com.astercosm.forge.config/m20261204_000001_system_config",
    ] {
        assert!(forge.iter().any(|name| name == entry), "{entry} extended");
    }
    db.close()
        .await
        .expect("close sqlite migration test database");
}

#[tokio::test]
async fn migrations_apply_and_verify_on_sqlite() {
    let database = SqliteTestDatabase::new("foundation-migration");
    let db = Database::connect(database.url())
        .await
        .expect("connect sqlite migration test database");

    let clock = aster_forge_db::clock::Clock::new(std::sync::Arc::new(
        aster_forge_utils::time::SystemClock,
    ));
    {{crate_name}}_migration::run(&db, clock.clone())
        .await
        .expect("apply and verify migrations");
    let manager = SchemaManager::new(&db);
    for table in FORGE_TABLES {
        assert!(
            manager
                .has_table(table)
                .await
                .expect("query migrated table"),
            "expected {table} to be created"
        );
    }
    assert!(
        manager
            .has_table(aster_forge_db_migration::FORGE_MIGRATION_TABLE)
            .await
            .expect("query the Forge history"),
        "Forge records its migrations in its own history"
    );
    {{crate_name}}_migration::run(&db, clock)
        .await
        .expect("a second start is a no-op");
    db.close()
        .await
        .expect("close sqlite migration test database");
}

/// A failed startup migration reports its real cause to the operator (stderr), and only there:
/// the error's own text leaves it out.
#[test]
fn a_failed_startup_migration_reports_its_cause_to_the_operator() {
    let error = aster_forge_db_migration::ForgeMigrationsError::ProductMigrations(
        aster_forge_db::DriverError::new(
            aster_forge_db::DriverStage::Operation,
            sea_orm::DbErr::Migration("legacy rows collide on key (email)".to_owned()),
        ),
    );
    let mut stderr = Vec::new();
    {{crate_name}}::db::runtime::report_migration_failure(&error, &mut stderr);
    let printed = String::from_utf8(stderr).expect("utf-8");
    assert!(
        printed.starts_with("startup migrations failed: "),
        "{printed}"
    );
    assert!(
        printed.contains("legacy rows collide on key (email)"),
        "{printed}"
    );
    assert!(
        !format!("{error} {error:?}").contains("collide"),
        "{error:?}"
    );
}
