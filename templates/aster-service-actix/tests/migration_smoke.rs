//! Migration smoke tests.

use aster_forge_test::temp::SqliteTestDatabase;
use sea_orm::Database;
use sea_orm_migration::prelude::MigratorTrait;
use sea_orm_migration::prelude::SchemaManager;

const FORGE_TABLES: [&str; 5] = [
    "runtime_leases",
    "scheduled_tasks",
    "system_config",
    "mail_outbox",
    "audit_logs",
];

#[test]
fn forge_migrations_are_the_last_entries() {
    let names: Vec<String> = {{crate_name}}_migration::Migrator::migrations()
        .iter()
        .map(|migration| migration.name().to_string())
        .collect();
    let forge: Vec<String> = aster_forge_db_migration::forge_migrations()
        .iter()
        .map(|migration| migration.name().to_string())
        .collect();
    assert!(names.ends_with(&forge), "{names:?}");
    for table in [
        "forge_m20261202_000100_scheduled_tasks",
        "forge_m20261202_000101_mail_outbox",
        "forge_m20261202_000102_audit_logs",
        "forge_m20261202_000103_system_config",
    ] {
        assert!(forge.iter().any(|name| name == table), "{table} enabled");
    }
}

#[tokio::test]
async fn migrations_apply_and_verify_on_sqlite() {
    let database = SqliteTestDatabase::new("foundation-migration");
    let db = Database::connect(database.url())
        .await
        .expect("connect sqlite migration test database");

    {{crate_name}}_migration::run(&db)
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
            .has_column("runtime_leases", "generation")
            .await
            .expect("query runtime lease generation"),
        "forge_migrations() adds the lease generation column"
    );
    {{crate_name}}_migration::run(&db)
        .await
        .expect("a second start is a no-op");
    db.close()
        .await
        .expect("close sqlite migration test database");
}
