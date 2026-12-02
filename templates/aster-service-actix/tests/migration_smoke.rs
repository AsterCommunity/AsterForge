//! Migration smoke tests.

use aster_forge_test::temp::SqliteTestDatabase;
use sea_orm::Database;
use sea_orm_migration::prelude::MigratorTrait;
use sea_orm_migration::prelude::SchemaManager;

const FORGE_TABLES: [&str; 5] = [
    "aster_forge_runtime_leases",
    "aster_forge_scheduled_tasks",
    "aster_forge_system_config",
    "aster_forge_mail_outbox",
    "aster_forge_audit_logs",
];

#[test]
fn forge_tables_come_from_their_own_migrator() {
    let product: Vec<String> = {{crate_name}}_migration::Migrator::migrations()
        .iter()
        .map(|migration| migration.name().to_string())
        .collect();
    let forge: Vec<String> = aster_forge_db_migration::ForgeMigrator::migrations()
        .iter()
        .map(|migration| migration.name().to_string())
        .collect();
    assert!(
        product.iter().all(|name| !forge.contains(name)),
        "the product list never repeats Forge entries: {product:?}"
    );
    for entry in [
        "m20261202_000101_scheduled_tasks",
        "m20261202_000102_mail_outbox",
        "m20261202_000103_audit_logs",
        "m20261202_000104_system_config",
    ] {
        assert!(forge.iter().any(|name| name == entry), "{entry} enabled");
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
            .has_table(aster_forge_db_migration::FORGE_MIGRATION_TABLE)
            .await
            .expect("query the Forge history"),
        "Forge records its migrations in its own history"
    );
    for (table, column) in [
        ("aster_forge_mail_outbox", "supersede_key"),
        ("aster_forge_mail_outbox", "correlation_id"),
        ("aster_forge_mail_outbox", "claim_token"),
        ("aster_forge_audit_logs", "correlation_id"),
    ] {
        assert!(
            manager
                .has_column(table, column)
                .await
                .expect("query forge column"),
            "the Forge entry creates {table}.{column}"
        );
    }

    {{crate_name}}_migration::run(&db)
        .await
        .expect("a second start is a no-op");
    db.close()
        .await
        .expect("close sqlite migration test database");
}
