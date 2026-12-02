//! Migration-lock coordination contracts against real `MySQL` and Postgres containers:
//! same-namespace serialization, release on callback error, timeout behavior, and
//! idempotent index helpers.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use aster_forge_db_migration::{
    MigrationLockOptions, drop_index_if_exists, rename_mysql_index_if_exists, with_migration_lock,
};
use aster_forge_test::mysql::MysqlTestContainer;
use aster_forge_test::postgres::PostgresTestContainer;
use aster_forge_test::suite::TestContainerSuite;
use sea_orm_migration::sea_orm::{
    ConnectionTrait, Database, DatabaseConnection, DbBackend, DbErr, Statement,
};
use tokio::sync::{Barrier, Notify};

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("aster-forge-db-migration"))
}

fn unique_database_name(prefix: &str) -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    format!(
        "{prefix}_{}_{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn update_max(max_active: &AtomicUsize, active: usize) {
    let mut current = max_active.load(Ordering::SeqCst);
    while active > current {
        match max_active.compare_exchange(current, active, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return,
            Err(observed) => current = observed,
        }
    }
}

async fn assert_same_namespace_serializes(database: &DatabaseConnection, namespace: &str) {
    let start = Arc::new(Barrier::new(3));
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicUsize::new(0));
    let options = MigrationLockOptions::new(namespace).with_mysql_timeout_seconds(10);

    let spawn_runner = || {
        let database = database.clone();
        let start = start.clone();
        let active = active.clone();
        let max_active = max_active.clone();
        let completed = completed.clone();
        let options = options.clone();
        tokio::spawn(async move {
            start.wait().await;
            with_migration_lock(&database, &options, |_connection| {
                Box::pin(async move {
                    let now_active = active.fetch_add(1, Ordering::SeqCst) + 1;
                    update_max(&max_active, now_active);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    completed.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            })
            .await
        })
    };

    let first = spawn_runner();
    let second = spawn_runner();
    start.wait().await;
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();

    assert_eq!(completed.load(Ordering::SeqCst), 2);
    assert_eq!(max_active.load(Ordering::SeqCst), 1);
}

async fn assert_callback_error_releases_lock(database: &DatabaseConnection, namespace: &str) {
    let options = MigrationLockOptions::new(namespace).with_mysql_timeout_seconds(2);
    let error = with_migration_lock(database, &options, |_connection| {
        Box::pin(async { Err::<(), _>(DbErr::Custom("expected migration error".to_string())) })
    })
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "Custom Error: expected migration error");

    with_migration_lock(database, &options, |connection| {
        Box::pin(async move {
            connection
                .execute_unprepared("CREATE TABLE migration_lock_released (id INTEGER PRIMARY KEY)")
                .await?;
            Ok(())
        })
    })
    .await
    .unwrap();
}

async fn assert_different_namespaces_can_overlap(
    database: &DatabaseConnection,
    first_namespace: &str,
    second_namespace: &str,
) {
    let entered = Arc::new(Barrier::new(2));
    let spawn_runner = |namespace: String| {
        let database = database.clone();
        let entered = entered.clone();
        tokio::spawn(async move {
            let options = MigrationLockOptions::new(namespace).with_mysql_timeout_seconds(5);
            with_migration_lock(&database, &options, |_connection| {
                Box::pin(async move {
                    entered.wait().await;
                    Ok(())
                })
            })
            .await
        })
    };

    let first = spawn_runner(first_namespace.to_string());
    let second = spawn_runner(second_namespace.to_string());
    tokio::time::timeout(Duration::from_secs(5), async {
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
    })
    .await
    .expect("different migration lock namespaces should not block each other");
}

async fn assert_mysql_lock_timeout(database: &DatabaseConnection, namespace: &str) {
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Notify::new());
    let holder_database = database.clone();
    let holder_options = MigrationLockOptions::new(namespace).with_mysql_timeout_seconds(5);
    let holder_entered = entered.clone();
    let holder_release = release.clone();
    let holder = tokio::spawn(async move {
        with_migration_lock(&holder_database, &holder_options, |_connection| {
            Box::pin(async move {
                holder_entered.wait().await;
                holder_release.notified().await;
                Ok(())
            })
        })
        .await
    });

    entered.wait().await;
    let timeout_options = MigrationLockOptions::new(namespace).with_mysql_timeout_seconds(0);
    let error = with_migration_lock(database, &timeout_options, |_connection| {
        Box::pin(async { Ok(()) })
    })
    .await
    .unwrap_err();
    assert!(error.to_string().contains("timed out after 0 seconds"));

    release.notify_one();
    holder.await.unwrap().unwrap();
}

async fn assert_mysql_callback_uses_lock_owning_session(
    database: &DatabaseConnection,
    namespace: &str,
) {
    let options = MigrationLockOptions::new(namespace).with_mysql_timeout_seconds(2);
    let namespace = namespace.to_owned();
    with_migration_lock(database, &options, |connection| {
        Box::pin(async move {
            let row = connection
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::MySql,
                    "SELECT CONNECTION_ID(), IS_USED_LOCK(?)",
                    [namespace.into()],
                ))
                .await?
                .ok_or_else(|| DbErr::Custom("session identity query returned no row".into()))?;
            let connection_id = row.try_get_by_index::<u64>(0)?;
            let lock_owner_id = row.try_get_by_index::<Option<u64>>(1)?.ok_or_else(|| {
                DbErr::Custom("migration lock did not have an owning session".into())
            })?;
            if connection_id != lock_owner_id {
                return Err(DbErr::Custom(
                    "migration callback did not use the lock-owning MySQL session".into(),
                ));
            }
            Ok(())
        })
    })
    .await
    .unwrap();
}

async fn assert_mysql_ddl_is_not_rolled_back(database: &DatabaseConnection, namespace: &str) {
    let table_name = format!("migration_lock_ddl_{}", std::process::id());
    let create_table_name = table_name.clone();
    let options = MigrationLockOptions::new(namespace).with_mysql_timeout_seconds(2);
    let error = with_migration_lock(database, &options, |connection| {
        Box::pin(async move {
            connection
                .execute_unprepared(&format!(
                    "CREATE TABLE `{create_table_name}` (id BIGINT PRIMARY KEY)"
                ))
                .await?;
            Err::<(), _>(DbErr::Custom("expected DDL migration error".into()))
        })
    })
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Custom Error: expected DDL migration error"
    );

    database
        .execute_unprepared(&format!("INSERT INTO `{table_name}` (id) VALUES (1)"))
        .await
        .unwrap();
    database
        .execute_unprepared(&format!("DROP TABLE `{table_name}`"))
        .await
        .unwrap();
}

async fn mysql_index_exists(
    database: &DatabaseConnection,
    table_name: &str,
    index_name: &str,
) -> bool {
    database
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::MySql,
            "SELECT 1 FROM information_schema.statistics \
             WHERE table_schema = DATABASE() AND table_name = ? AND index_name = ? LIMIT 1",
            [table_name.into(), index_name.into()],
        ))
        .await
        .unwrap()
        .is_some()
}

async fn assert_mysql_index_helpers_are_idempotent(database: &DatabaseConnection) {
    database
        .execute_unprepared(
            "CREATE TABLE forge_index_helper_test (id BIGINT PRIMARY KEY, value BIGINT NOT NULL)",
        )
        .await
        .unwrap();
    database
        .execute_unprepared("CREATE INDEX idx_forge_helper_old ON forge_index_helper_test (value)")
        .await
        .unwrap();

    rename_mysql_index_if_exists(
        database,
        "forge_index_helper_test",
        "idx_forge_helper_old",
        "idx_forge_helper_new",
    )
    .await
    .unwrap();
    assert!(mysql_index_exists(database, "forge_index_helper_test", "idx_forge_helper_new").await);
    assert!(!mysql_index_exists(database, "forge_index_helper_test", "idx_forge_helper_old").await);

    rename_mysql_index_if_exists(
        database,
        "forge_index_helper_test",
        "idx_forge_helper_old",
        "idx_forge_helper_new",
    )
    .await
    .unwrap();
    database
        .execute_unprepared("CREATE INDEX idx_forge_helper_old ON forge_index_helper_test (value)")
        .await
        .unwrap();
    rename_mysql_index_if_exists(
        database,
        "forge_index_helper_test",
        "idx_forge_helper_old",
        "idx_forge_helper_new",
    )
    .await
    .unwrap();
    assert!(mysql_index_exists(database, "forge_index_helper_test", "idx_forge_helper_old").await);
    assert!(mysql_index_exists(database, "forge_index_helper_test", "idx_forge_helper_new").await);

    for index_name in ["idx_forge_helper_old", "idx_forge_helper_new"] {
        drop_index_if_exists(database, "forge_index_helper_test", index_name)
            .await
            .unwrap();
        drop_index_if_exists(database, "forge_index_helper_test", index_name)
            .await
            .unwrap();
        assert!(!mysql_index_exists(database, "forge_index_helper_test", index_name).await);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_serializes_migrations_and_releases_after_error() {
    let container = PostgresTestContainer::start(test_suite()).await;
    let test_database = container
        .create_database(&unique_database_name("forge_migration_pg"))
        .await;
    let database = test_database.connect().await;

    assert_same_namespace_serializes(&database, "forge:postgres:migration-lock").await;
    assert_different_namespaces_can_overlap(
        &database,
        "forge:postgres:independent-a",
        "forge:postgres:independent-b",
    )
    .await;
    assert_callback_error_releases_lock(&database, "forge:postgres:error-release").await;

    database.close().await.unwrap();
    test_database.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_serializes_migrations_and_releases_after_error() {
    let container = MysqlTestContainer::start(test_suite()).await;
    let database_name = unique_database_name("forge_migration_mysql");
    container.remember_resource(&database_name);
    let root = Database::connect(container.root_url()).await.unwrap();
    root.execute_unprepared(&format!("CREATE DATABASE `{database_name}`"))
        .await
        .unwrap();
    let database = Database::connect(container.database_url(&database_name))
        .await
        .unwrap();

    assert_same_namespace_serializes(&database, "forge:mysql:migration-lock").await;
    assert_different_namespaces_can_overlap(
        &database,
        "forge:mysql:independent-a",
        "forge:mysql:independent-b",
    )
    .await;
    assert_mysql_lock_timeout(&database, "forge:mysql:timeout").await;
    assert_mysql_callback_uses_lock_owning_session(&database, "forge:mysql:session").await;
    assert_mysql_ddl_is_not_rolled_back(&database, "forge:mysql:ddl").await;
    assert_callback_error_releases_lock(&database, "forge:mysql:error-release").await;
    assert_mysql_index_helpers_are_idempotent(&database).await;

    database.close().await.unwrap();
    root.execute_unprepared(&format!("DROP DATABASE `{database_name}`"))
        .await
        .unwrap();
    root.close().await.unwrap();
    container.forget_resource(&database_name);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_waiting_migrator_does_not_block_concurrent_index_and_cancellation_releases_lock()
{
    let container = PostgresTestContainer::start(test_suite()).await;
    let test_database = container
        .create_database(&unique_database_name("forge_migration_concurrent"))
        .await;
    let database = test_database.connect().await;
    database
        .execute_unprepared("CREATE TABLE samples (value BIGINT)")
        .await
        .unwrap();
    let options = MigrationLockOptions::new("forge:postgres:concurrent-index")
        .with_postgres_transaction(false);
    let entered = Arc::new(Notify::new());
    let build = Arc::new(Notify::new());
    let holder_db = database.clone();
    let holder_options = options.clone();
    let holder_entered = entered.clone();
    let holder_build = build.clone();
    let holder = tokio::spawn(async move {
        with_migration_lock(&holder_db, &holder_options, |connection| {
            Box::pin(async move {
                holder_entered.notify_one();
                holder_build.notified().await;
                connection
                    .execute_unprepared("CREATE INDEX CONCURRENTLY samples_value ON samples(value)")
                    .await?;
                Ok(())
            })
        })
        .await
    });
    entered.notified().await;
    let waiter_db = database.clone();
    let waiter_options = options.clone();
    let waiter = tokio::spawn(async move {
        with_migration_lock(&waiter_db, &waiter_options, |_| Box::pin(async { Ok(()) })).await
    });
    // Observe the real waiting session, instead of assuming a scheduling delay.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let row = database.query_one_raw(Statement::from_string(DbBackend::Postgres,
                "SELECT COUNT(*) AS count FROM pg_stat_activity WHERE datname = current_database() AND query = 'SELECT pg_try_advisory_lock($1)'"))
                .await.unwrap().unwrap();
            if row.try_get::<i64>("", "count").unwrap() >= 2 { break; }
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    build.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        holder.await.unwrap().unwrap();
        waiter.await.unwrap().unwrap();
    })
    .await
    .expect("lock waiter must not deadlock concurrent index creation");

    let cancel_db = database.clone();
    let cancel_options = options.clone();
    let cancel_entered = entered.clone();
    let cancelled = tokio::spawn(async move {
        with_migration_lock(&cancel_db, &cancel_options, |_| {
            Box::pin(async move {
                cancel_entered.notify_one();
                std::future::pending::<Result<(), DbErr>>().await
            })
        })
        .await
    });
    entered.notified().await;
    cancelled.abort();
    assert!(cancelled.await.unwrap_err().is_cancelled());
    tokio::time::timeout(
        Duration::from_secs(5),
        with_migration_lock(&database, &options, |_| Box::pin(async { Ok(()) })),
    )
    .await
    .expect("cancelled session must release advisory lock")
    .unwrap();

    // Default callback transaction still rolls back on failure.
    let error = with_migration_lock(
        &database,
        &options.clone().with_postgres_transaction(true),
        |connection| {
            Box::pin(async move {
                connection
                    .execute_unprepared("CREATE TABLE rolled_back (id BIGINT)")
                    .await?;
                Err::<(), _>(DbErr::Custom("rollback".into()))
            })
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "Custom Error: rollback");
    assert!(
        database
            .execute_unprepared("SELECT * FROM rolled_back")
            .await
            .is_err()
    );
    database.close().await.unwrap();
    test_database.cleanup().await;
}

#[tokio::test]
async fn postgres_extension_and_index_names_remain_data() {
    let container = PostgresTestContainer::start(test_suite()).await;
    let fixture = container
        .create_database(&unique_database_name("identifier"))
        .await;
    let db = fixture.connect().await;
    db.execute_unprepared("CREATE TABLE sentinel (id BIGINT)")
        .await
        .unwrap();
    let manager = sea_orm_migration::SchemaManager::new(&db);
    aster_forge_db_migration::ensure_postgres_extension(&manager, "pg_trgm")
        .await
        .unwrap();
    assert!(
        aster_forge_db_migration::ensure_postgres_extension(
            &manager,
            "pg_trgm; DROP TABLE sentinel; --"
        )
        .await
        .is_err()
    );
    db.execute_unprepared("INSERT INTO sentinel VALUES (1)")
        .await
        .unwrap();
    let hostile_name = "missing\"; DROP TABLE sentinel; --";
    aster_forge_db_migration::drop_index_if_exists(&db, "sentinel", hostile_name)
        .await
        .unwrap();
    db.execute_unprepared("INSERT INTO sentinel VALUES (2)")
        .await
        .unwrap();
    db.close().await.unwrap();
    fixture.cleanup().await;
}

/// The in-place username migration on a real backend, run through a
/// migration's `SchemaManager`: collisions fail before anything changes, the
/// data is lowercased, the column compares bytes afterwards, and a rerun
/// changes nothing.
async fn assert_username_migration(db: &DatabaseConnection, collisions_possible: bool) {
    use aster_forge_db_migration::{UsernameMigrationError, canonicalize_username_column};
    let backend = db.get_database_backend();
    db.execute_unprepared(
        "CREATE TABLE users (id INTEGER NOT NULL PRIMARY KEY, username VARCHAR(64) NOT NULL)",
    )
    .await
    .unwrap();
    db.execute_unprepared("CREATE UNIQUE INDEX idx_users_username ON users (username)")
        .await
        .unwrap();
    db.execute_unprepared("INSERT INTO users (id, username) VALUES (1, 'Alice'), (2, 'bob')")
        .await
        .unwrap();
    let manager = sea_orm_migration::SchemaManager::new(db);
    let names = || async {
        db.query_all_raw(Statement::from_string(
            backend,
            "SELECT username FROM users ORDER BY id",
        ))
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get_by_index::<String>(0).unwrap())
        .collect::<Vec<_>>()
    };
    if collisions_possible {
        db.execute_unprepared("INSERT INTO users (id, username) VALUES (3, 'ALICE')")
            .await
            .unwrap();
        let error = canonicalize_username_column(manager.get_connection(), "users", "username")
            .await
            .unwrap_err();
        assert!(
            matches!(&error, UsernameMigrationError::Collisions { collisions }
                if collisions.groups() == [vec!["ALICE".to_string(), "Alice".into()]]),
            "{error:?}"
        );
        assert_eq!(names().await, ["Alice", "bob", "ALICE"], "nothing changed");
        db.execute_unprepared("DELETE FROM users WHERE id = 3")
            .await
            .unwrap();
    }
    let first = canonicalize_username_column(manager.get_connection(), "users", "username")
        .await
        .unwrap();
    assert_eq!(first.lowercased, 1);
    assert_eq!(first.collation_changed, backend == DbBackend::MySql);
    assert_eq!(names().await, ["alice", "bob"]);
    let again = canonicalize_username_column(manager.get_connection(), "users", "username")
        .await
        .unwrap();
    assert_eq!((again.lowercased, again.collation_changed), (0, false));
    // Byte-exact afterwards: a lookup by another case finds nothing, and
    // names differing only by an accent are distinct under the unique index.
    let found = db
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT id FROM users WHERE username = 'ALICE'",
        ))
        .await
        .unwrap();
    assert!(found.is_none());
    db.execute_unprepared("INSERT INTO users (id, username) VALUES (4, 'abc'), (5, 'abç')")
        .await
        .unwrap();
    assert!(
        db.execute_unprepared("INSERT INTO users (id, username) VALUES (6, 'abc')")
            .await
            .is_err(),
        "the unique index still holds"
    );
}

#[tokio::test]
async fn postgres_username_migration_is_checked_transactional_and_idempotent() {
    let container = PostgresTestContainer::start(test_suite()).await;
    let fixture = container
        .create_database(&unique_database_name("usernames"))
        .await;
    let db = fixture.connect().await;
    assert_username_migration(&db, true).await;
    // Types and collations that do not compare bytes are refused before any
    // row changes: citext ignores case, char pads, and a non-deterministic
    // collation on a unique index ignores case there.
    db.execute_unprepared("CREATE EXTENSION IF NOT EXISTS citext")
        .await
        .unwrap();
    db.execute_unprepared(
        "CREATE COLLATION ignore_case (provider = icu, locale = 'und-u-ks-level2', \
         deterministic = false)",
    )
    .await
    .unwrap();
    for (table, create) in [
        (
            "handles_citext",
            "CREATE TABLE handles_citext (id INTEGER PRIMARY KEY, username citext UNIQUE)",
        ),
        (
            "handles_char",
            "CREATE TABLE handles_char (id INTEGER PRIMARY KEY, username CHAR(16) UNIQUE)",
        ),
        (
            "handles_index",
            "CREATE TABLE handles_index (id INTEGER PRIMARY KEY, username TEXT); \
             CREATE UNIQUE INDEX handles_index_username \
             ON handles_index (username COLLATE ignore_case)",
        ),
    ] {
        db.execute_unprepared(create).await.unwrap();
        db.execute_unprepared(&format!(
            "INSERT INTO {table} (id, username) VALUES (1, 'Bob')"
        ))
        .await
        .unwrap();
        let error = aster_forge_db_migration::canonicalize_username_column(&db, table, "username")
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                aster_forge_db_migration::UsernameMigrationError::Unsupported { .. }
            ),
            "{table}: {error:?}"
        );
        let kept = db
            .query_one_raw(Statement::from_string(
                DbBackend::Postgres,
                format!("SELECT username::text FROM {table}"),
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index::<String>(0)
            .unwrap();
        assert_eq!(kept.trim_end(), "Bob", "{table}: nothing changed");
    }
}

#[tokio::test]
async fn mysql_username_migration_is_checked_transactional_and_idempotent() {
    let container = MysqlTestContainer::start(test_suite()).await;
    let database_name = unique_database_name("usernames");
    container.remember_resource(&database_name);
    let root = Database::connect(container.root_url()).await.unwrap();
    root.execute_unprepared(&format!("CREATE DATABASE `{database_name}`"))
        .await
        .unwrap();
    let database = Database::connect(container.database_url(&database_name))
        .await
        .unwrap();
    // MySQL's default collation already refused case-colliding rows.
    assert_username_migration(&database, false).await;
    // Columns that already compare bytes keep their collation: a binary
    // NO PAD collation is not downgraded, and VARBINARY is left as it is.
    // `utf8mb4_bin` pads (it ignores trailing spaces), so it is converted.
    for (table, definition) in [
        (
            "handles_0900",
            "VARCHAR(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin",
        ),
        ("handles_bytes", "VARBINARY(64)"),
        (
            "handles_bin",
            "VARCHAR(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin",
        ),
    ] {
        database
            .execute_unprepared(&format!(
                "CREATE TABLE {table} (id INTEGER NOT NULL PRIMARY KEY, \
                 username {definition} NOT NULL UNIQUE)"
            ))
            .await
            .unwrap();
        database
            .execute_unprepared(&format!(
                "INSERT INTO {table} (id, username) VALUES (1, 'Bob')"
            ))
            .await
            .unwrap();
        let done =
            aster_forge_db_migration::canonicalize_username_column(&database, table, "username")
                .await
                .unwrap();
        assert_eq!(
            (done.lowercased, done.collation_changed),
            (1, table == "handles_bin"),
            "{table}"
        );
        let collation = database
            .query_one_raw(Statement::from_string(
                DbBackend::MySql,
                format!(
                    "SELECT COLLATION_NAME FROM information_schema.COLUMNS \
                     WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '{table}' \
                     AND COLUMN_NAME = 'username'"
                ),
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index::<Option<String>>(0)
            .unwrap();
        assert_eq!(
            collation.as_deref(),
            (table != "handles_bytes").then_some("utf8mb4_0900_bin"),
            "{table}"
        );
    }
}

/// The collision check runs inside the migration's transaction with writers
/// held off: a colliding insert that is still open when the migration starts
/// is waited for and seen, never slipped in between check and rewrite.
#[tokio::test]
async fn postgres_username_migration_sees_a_concurrent_colliding_insert() {
    use aster_forge_db_migration::{UsernameMigrationError, canonicalize_username_column};
    use sea_orm_migration::sea_orm::TransactionTrait as _;
    let container = PostgresTestContainer::start(test_suite()).await;
    let fixture = container
        .create_database(&unique_database_name("usernames_race"))
        .await;
    let db = fixture.connect().await;
    db.execute_unprepared(
        "CREATE TABLE users (id INTEGER NOT NULL PRIMARY KEY, username VARCHAR(64) NOT NULL UNIQUE)",
    )
    .await
    .unwrap();
    db.execute_unprepared("INSERT INTO users (id, username) VALUES (1, 'Alice')")
        .await
        .unwrap();
    #[expect(
        clippy::disallowed_methods,
        reason = "the test holds a raw open writer transaction"
    )]
    let writer = db.begin().await.unwrap();
    writer
        .execute_unprepared("INSERT INTO users (id, username) VALUES (2, 'ALICE')")
        .await
        .unwrap();
    let migration = tokio::spawn({
        let db = db.clone();
        async move { canonicalize_username_column(&db, "users", "username").await }
    });
    // The migration is queued for its table lock behind the open writer.
    let waiting = async {
        loop {
            let queued = db
                .query_one_raw(Statement::from_string(
                    DbBackend::Postgres,
                    "SELECT COUNT(*) FROM pg_locks l JOIN pg_class c ON c.oid = l.relation \
                     WHERE c.relname = 'users' AND l.mode = 'ShareRowExclusiveLock' \
                     AND NOT l.granted",
                ))
                .await
                .unwrap()
                .unwrap()
                .try_get_by_index::<i64>(0)
                .unwrap();
            if queued == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), waiting)
        .await
        .expect("the migration waits for its table lock behind the open writer");
    assert!(!migration.is_finished());
    #[expect(
        clippy::disallowed_methods,
        reason = "commits the raw writer transaction above"
    )]
    writer.commit().await.unwrap();
    let error = migration.await.unwrap().unwrap_err();
    assert!(
        matches!(&error, UsernameMigrationError::Collisions { collisions }
            if collisions.groups() == [vec!["ALICE".to_string(), "Alice".into()]]),
        "{error:?}"
    );
}
