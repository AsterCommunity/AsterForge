//! PostgreSQL and MySQL migration smoke tests used by the CI backend matrix.
//!
//! The databases come from Forge's shared test services: a migrated schema template is built
//! once per migration set (under a server-side lock, shared by every test process), and each
//! test gets its own database cloned from it, dropped when the guard goes out of scope.

use sea_orm_migration::prelude::SchemaManager;

const TEST_DATABASE_BACKEND_ENV: &str = "ASTER_TEST_DATABASE_BACKEND";
const TEMPLATE_PRODUCT: &str = "asterservice";
const FOUNDATION_TABLES: [&str; 5] = [
    "aster_forge_runtime_leases",
    "aster_forge_scheduled_tasks",
    "aster_forge_system_config",
    "aster_forge_mail_outbox",
    "aster_forge_audit_logs",
];

/// Template fingerprint: the product migrations (hashed by `build.rs`) plus the Forge tables this
/// build creates. Two projects share a template only when both are identical (then so are their
/// schemas).
fn schema_fingerprint() -> String {
    format!(
        "{}-{}",
        env!("ASTER_TEST_SCHEMA_FINGERPRINT"),
        aster_forge_db_migration::forge_schema_fingerprint()
    )
}

async fn migrate(db: sea_orm::DatabaseConnection) {
    {{crate_name}}_migration::run(&db)
        .await
        .expect("migrate the schema template");
}

#[tokio::test]
async fn foundation_migration_runs_on_configured_backend() {
    let Ok(backend) = std::env::var(TEST_DATABASE_BACKEND_ENV) else {
        return;
    };
    let fingerprint = schema_fingerprint();
    let spec = aster_forge_test::TemplateSpec::new(TEMPLATE_PRODUCT, &fingerprint);
    match backend.as_str() {
        "postgres" => {
            let postgres = aster_forge_test::postgres().await;
            let template = postgres.template(spec, migrate).await;
            let database = postgres.database_from(&template).await;
            exercise_migrated_database(&database.connect().await).await;
            database.cleanup().await;
        }
        "mysql" => {
            let mysql = aster_forge_test::mysql().await;
            let template = mysql.template(spec, migrate).await;
            let database = mysql.database_from(&template).await;
            exercise_migrated_database(&database.connect().await).await;
            database.cleanup().await;
        }
        other => panic!("unsupported {TEST_DATABASE_BACKEND_ENV} value: {other}"),
    }
}

async fn exercise_migrated_database(db: &sea_orm::DatabaseConnection) {
    let manager = SchemaManager::new(db);
    for table in FOUNDATION_TABLES {
        assert!(
            manager
                .has_table(table)
                .await
                .expect("query migrated table"),
            "expected {table} in the cloned database"
        );
    }
    // The clone carries the migration history: a startup finds nothing to do and verifies.
    {{crate_name}}_migration::run(db)
        .await
        .expect("a cloned database is fully migrated");
}
