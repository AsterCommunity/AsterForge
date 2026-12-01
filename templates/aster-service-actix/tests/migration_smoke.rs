//! Migration smoke tests.

use aster_forge_test::temp::SqliteTestDatabase;
use sea_orm::Database;
use sea_orm_migration::prelude::MigratorTrait;
use sea_orm_migration::prelude::SchemaManager;

#[test]
fn foundation_migration_is_registered_first_then_forge_migrations() {
    let names: Vec<String> = {{crate_name}}_migration::Migrator::migrations()
        .iter()
        .map(|migration| migration.name().to_string())
        .collect();
    assert_eq!(
        names,
        [
            "m20260627_000001_forge_foundation_schema",
            "forge_m20261201_000001_runtime_leases",
            "forge_m20261201_000002_runtime_lease_generation",
        ]
    );
}

#[tokio::test]
async fn foundation_migration_applies_and_rolls_back_on_sqlite() {
    let database = SqliteTestDatabase::new("foundation-migration");
    let db = Database::connect(database.url())
        .await
        .expect("connect sqlite migration test database");

    {{crate_name}}_migration::Migrator::up(&db, None)
        .await
        .expect("apply foundation migration");
    let manager = SchemaManager::new(&db);

    for table in [
        "runtime_leases",
        "scheduled_tasks",
        "system_config",
        "mail_outbox",
        "audit_logs",
    ] {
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

    {{crate_name}}_migration::Migrator::down(&db, None)
        .await
        .expect("roll back foundation migration");
    for table in [
        "runtime_leases",
        "scheduled_tasks",
        "system_config",
        "mail_outbox",
        "audit_logs",
    ] {
        assert!(
            !manager
                .has_table(table)
                .await
                .expect("query rolled back table"),
            "expected {table} to be dropped"
        );
    }
    db.close()
        .await
        .expect("close sqlite migration test database");
}
