//! Called from a product migration, and against a concurrent writer.

use aster_forge_db_migration::{ForgeMigrations, ForgeMigrationsError, run_product_migrations};

use super::database_support::lock;
use super::*;

struct CreateDriveSchema;

impl MigrationName for CreateDriveSchema {
    fn name(&self) -> &'static str {
        "m20261201_000001_create_drive_schema"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for CreateDriveSchema {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        create_drive_schema(manager).await
    }
}

struct CanonicalAddresses;

impl MigrationName for CanonicalAddresses {
    fn name(&self) -> &'static str {
        "m20261209_000001_canonical_addresses"
    }
}

#[async_trait::async_trait]
impl MigrationTrait for CanonicalAddresses {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        drive().run(manager).await?;
        Ok(())
    }
}

/// The release before adoption.
struct Before;

impl MigratorTrait for Before {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(CreateDriveSchema)]
    }
}

/// The adoption release: one more migration, calling the helper.
struct Adoption;

impl MigratorTrait for Adoption {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![Box::new(CreateDriveSchema), Box::new(CanonicalAddresses)]
    }
}

async fn recorded(db: &DatabaseConnection) -> i64 {
    count(
        db,
        "SELECT COUNT(*) FROM seaql_migrations \
         WHERE version = 'm20261209_000001_canonical_addresses'",
    )
    .await
}

/// Called from a product migration under `run_product_migrations` (inside the migration's own
/// transaction on `SQLite` and `PostgreSQL`), a refusal stops the startup with every listed row in
/// the operator detail, changes nothing and leaves the migration unrecorded; after the fix the
/// next start applies it.
pub(super) async fn a_product_migration_reports_every_row_to_the_operator(backend: Backend) {
    let database = Fixture::open(backend).await;
    let db = &database.db;
    run_product_migrations::<Before>(
        db,
        ForgeMigrations::new(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("the release before adoption");
    add_user(db, 1, "Alice", "alice@example.com", None).await;
    add_user(db, 2, " alice", "a2@example.com", None).await;
    add_user(db, 3, "Carol\u{7}", "carol@example.com", None).await;
    let snapshot = (users(db).await, claims(db).await);

    let error = run_product_migrations::<Adoption>(
        db,
        ForgeMigrations::new(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect_err("refused");
    assert!(
        matches!(
            error,
            ForgeMigrationsError::Lock(_) | ForgeMigrationsError::ProductMigrations(_)
        ),
        "{error:?}"
    );
    let detail = error.operator_detail().to_string();
    for expected in [
        "1 stored values do not parse or fit and 1 canonical values several rows share",
        "- users.username of key 3: \"Carol\\u{7}\" does not parse or fit (control_char:",
        "- users.username \"alice\" is the canonical value of key 1 (\"Alice\"), key 2 (\" alice\")",
    ] {
        assert!(detail.contains(expected), "{expected} not in {detail}");
    }
    assert!(!error.to_string().contains("Alice"), "{error}");
    assert_eq!((users(db).await, claims(db).await), snapshot);
    assert_eq!(recorded(db).await, 0);

    db.execute_sql("UPDATE users SET username = 'alice2' WHERE id = 2")
        .await
        .expect("rename");
    db.execute_sql("UPDATE users SET username = 'carol' WHERE id = 3")
        .await
        .expect("correct");
    run_product_migrations::<Adoption>(
        db,
        ForgeMigrations::new(),
        &lock(),
        aster_forge_db::clock::Clock::new(std::sync::Arc::new(
            aster_forge_utils::time::SystemClock,
        )),
    )
    .await
    .expect("the adoption release");
    assert_eq!(recorded(db).await, 1);
    assert_eq!(
        users(db).await,
        [
            user(1, "alice", "alice@example.com", None),
            user(2, "alice2", "a2@example.com", None),
            user(3, "carol", "carol@example.com", None),
        ]
    );
    database.cleanup().await;
}

/// A writer that arrives while the rewrite holds the tables (paused after its locking reads of
/// both) waits until the rewrite commits: the reads, the check and the writes see one state.
/// The writer claims an address, so it waits on the second table.
#[cfg(feature = "database-container-tests")]
pub(super) async fn writers_wait_for_the_rewrite(backend: Backend) {
    use aster_forge_db::interleave::Scenario;
    use aster_forge_db::lock_wait::{Session, wait_for_lock_waiter};

    let database = new_drive_database(backend).await;
    add_user(&database.db, 1, "Alice", "Alice@example.com", None).await;
    let mut connections = database.independent_connections(2).await;
    let scenario = Scenario::new();
    let locked = scenario.arm("canonical_columns.locked").expect("arm");
    let rewriter_db = connections.remove(0);
    let rewriter = scenario.spawn("rewriter", async move {
        let outcome = run(&rewriter_db, &drive()).await;
        rewriter_db.close().await.expect("close");
        outcome
    });
    let holding = locked
        .reached()
        .await
        .expect("the rewrite holds the tables");

    let writer_db = connections.remove(0);
    let session = Session::of(&writer_db)
        .await
        .expect("session")
        .expect("a network backend");
    let mut writer = tokio::spawn(async move {
        let backend = writer_db.get_database_backend();
        let inserted = writer_db
            .execute_raw(Statement::from_sql_and_values(
                backend,
                format!(
                    "INSERT INTO user_email_claims (id, user_id, email, kind) VALUES ({})",
                    placeholders(backend, 4)
                ),
                [
                    20_i64.into(),
                    1_i64.into(),
                    "Zed@Example.com".into(),
                    "pending_email".into(),
                ],
            ))
            .await
            .map(|_| ());
        writer_db.close().await.expect("close");
        inserted
    });
    wait_for_lock_waiter(&database.db, &[session], &mut writer, "the claim waits").await;
    holding.release();
    let outcome = rewriter
        .join()
        .await
        .expect("rewriter")
        .expect("canonicalize");
    assert_eq!(outcome.rewritten_rows, 2);
    writer
        .await
        .expect("task")
        .expect("the claim goes in after the commit");
    assert_eq!(
        claims(&database.db).await,
        [
            claim(1, 1, "alice@example.com", "email"),
            claim(20, 1, "Zed@Example.com", "pending_email"),
        ],
        "the claim inserted after the commit was not read by the rewrite"
    );
    database.cleanup().await;
}
