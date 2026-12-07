//! `MySQL` test container contracts: reusable startup, database provisioning, and
//! connection-cache tuning against a real server.
#![cfg(feature = "mysql")]

use aster_forge_test::{
    mysql::{MYSQL_TEST_MAX_CONNECTIONS, MYSQL_TEST_TABLE_DEFINITION_CACHE, MysqlTestContainer},
    suite::TestContainerSuite,
};
use sea_orm::{ConnectionTrait, Database, DbBackend, DbErr, ExecResult, Statement};

/// Runs one statement through the prepared-statement protocol, as
/// `aster_forge_db::ExecuteSql::execute_sql` does. This crate's tests use `SeaORM` directly:
/// `aster_forge_db` dev-depends on this crate, and a dev-dependency back on it would be a cycle
/// that a release of both crates cannot publish.
async fn execute<C: ConnectionTrait>(db: &C, sql: &str) -> Result<ExecResult, DbErr> {
    db.execute_raw(Statement::from_string(db.get_database_backend(), sql))
        .await
}

fn unique_database_name(role: &str) -> String {
    // Random, so names never repeat across runs whatever the clock reads.
    let nonce = aster_forge_utils::id::new_uuid().replace('-', "");
    format!("forge_{role}_{}_{nonce}", std::process::id())
}

#[tokio::test]
async fn shared_mysql_configures_table_definition_cache_for_parallel_schemas() {
    let suite = TestContainerSuite::new("forge-test-mysql-cache");
    let container = MysqlTestContainer::start(&suite).await;
    let database = Database::connect(container.root_url())
        .await
        .expect("MySQL test connection should open");
    let row = database
        .query_one_raw(Statement::from_string(
            DbBackend::MySql,
            "SELECT @@GLOBAL.table_definition_cache",
        ))
        .await
        .expect("MySQL table definition cache should be readable")
        .expect("MySQL table definition cache query should return one row");
    let table_definition_cache: u64 = row
        .try_get_by_index(0)
        .expect("MySQL table definition cache should be an unsigned integer");

    assert!(
        table_definition_cache >= MYSQL_TEST_TABLE_DEFINITION_CACHE,
        "MySQL table definition cache must cover parallel isolated test schemas"
    );

    let max_connections: u64 = database
        .query_one_raw(Statement::from_string(
            DbBackend::MySql,
            "SELECT @@GLOBAL.max_connections",
        ))
        .await
        .expect("MySQL max connections should be readable")
        .expect("MySQL max connections query should return one row")
        .try_get_by_index(0)
        .expect("MySQL max connections should decode");
    assert!(
        max_connections >= MYSQL_TEST_MAX_CONNECTIONS,
        "MySQL max connections must cover nextest process pools"
    );

    database
        .close()
        .await
        .expect("MySQL test connection should close");
}

#[tokio::test]
async fn mysql_shared_database_has_explicit_lifecycle() {
    let suite = TestContainerSuite::new("forge-test-mysql-shared-database");
    let container = MysqlTestContainer::start(&suite).await;
    let database_name = unique_database_name("template");

    container.create_shared_database(&database_name).await;
    let database = Database::connect(container.database_url(&database_name))
        .await
        .expect("shared MySQL database should accept connections");
    execute(
        &database,
        "CREATE TABLE fixture_marker (id BIGINT PRIMARY KEY)",
    )
    .await
    .expect("shared MySQL database should be writable");
    database
        .close()
        .await
        .expect("shared MySQL database connection should close");

    container.drop_shared_database(&database_name).await;
}

#[tokio::test]
async fn mysql_schema_fixture_reuses_rebuilds_and_recovers_missing_database() {
    use aster_forge_test::fixture::{SchemaFixtureSpec, SuiteFixtureLock};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let suite = TestContainerSuite::new("forge-mysql-schema-fixture");
    let container = MysqlTestContainer::start(&suite).await;
    let resource = unique_database_name("schema");
    let fixture = format!("migrated-{resource}");
    let builds = &AtomicUsize::new(0);
    let spec = SchemaFixtureSpec {
        fixture: &fixture,
        resource: &resource,
        fingerprint: "schema-v1",
        producer_version: "producer-v1",
    };
    // A database left behind before state publication must be removed before migration.
    let _leftover = container.create_shared_database(&resource).await;
    for current in [
        spec,
        spec,
        SchemaFixtureSpec {
            fingerprint: "schema-v2",
            ..spec
        },
        SchemaFixtureSpec {
            fingerprint: "schema-v2",
            producer_version: "producer-v2",
            ..spec
        },
    ] {
        let name = container
            .ensure_schema_template(current, |db| async move {
                builds.fetch_add(1, Ordering::SeqCst);
                execute(&db, "CREATE TABLE marker (id BIGINT PRIMARY KEY)")
                    .await
                    .unwrap();
                execute(&db, "INSERT INTO marker VALUES (1)").await.unwrap();
            })
            .await;
        assert_eq!(name, resource);
    }
    assert_eq!(builds.load(Ordering::SeqCst), 3);
    container.drop_shared_database(&resource).await;
    let current = SchemaFixtureSpec {
        fingerprint: "schema-v2",
        producer_version: "producer-v2",
        ..spec
    };
    let build = |db: sea_orm::DatabaseConnection| async move {
        builds.fetch_add(1, Ordering::SeqCst);
        execute(&db, "CREATE TABLE marker (id BIGINT PRIMARY KEY)")
            .await
            .unwrap();
    };
    let (one, two) = tokio::join!(
        container.ensure_schema_template(current, build),
        container.ensure_schema_template(current, build)
    );
    assert_eq!(one, two);
    assert_eq!(builds.load(Ordering::SeqCst), 4);
    container.drop_shared_database(&resource).await;
    SuiteFixtureLock::acquire(&suite, spec.fixture).clear();
}

/// Starting the container drops the databases a process of an earlier run registered and then
/// exited without dropping, and forgets them; a live process's database stays. A name `MySQL`
/// cannot drop (longer than 64 characters) does not stop the start: it stays registered for the
/// next run, and the other names are still handled.
#[tokio::test]
async fn start_drops_databases_left_by_exited_processes_and_keeps_live_ones() {
    use aster_forge_test::state::ContainerStateLock;
    let suite = TestContainerSuite::new("forge-test-mysql-stale");
    let container = MysqlTestContainer::start(&suite).await;
    let stale = unique_database_name("stale");
    // Unique to this process, so concurrent runs never share the registration, and 65
    // characters, one over MySQL's identifier limit.
    let undroppable = format!("{:x<65}", unique_database_name("undroppable"));
    assert_eq!(undroppable.len(), 65);
    let live = unique_database_name("live");
    let root = Database::connect(container.root_url())
        .await
        .expect("MySQL root connection should open");
    for name in [&stale, &live] {
        execute(&root, &format!("CREATE DATABASE `{name}`"))
            .await
            .expect("test database should be created");
    }
    container.remember_resource(&live);
    {
        // A process that no longer exists (no pid reaches u32::MAX) registered `stale`.
        let lock = ContainerStateLock::acquire(&suite, "mysql");
        let mut registry = lock.load();
        registry.remember_resource(u32::MAX, &undroppable);
        registry.remember_resource(u32::MAX, &stale);
        lock.save(&registry);
    }

    let restarted = MysqlTestContainer::start(&suite).await;

    let existing = |name: String| {
        let root = &root;
        async move {
            root.query_one_raw(Statement::from_sql_and_values(
                DbBackend::MySql,
                "SELECT COUNT(*) FROM information_schema.schemata WHERE schema_name = ?",
                [name.into()],
            ))
            .await
            .expect("schemata should be readable")
            .expect("one row")
            .try_get_by_index::<i64>(0)
            .expect("count")
        }
    };
    assert_eq!(
        existing(stale.clone()).await,
        0,
        "the stale database is dropped"
    );
    assert_eq!(
        existing(live.clone()).await,
        1,
        "a live process's database stays"
    );
    let registry = ContainerStateLock::acquire(&suite, "mysql").load();
    assert!(
        !registry.live_resources().contains(&stale.as_str()),
        "and forgotten"
    );
    assert!(registry.live_resources().contains(&live.as_str()));
    assert!(
        registry.live_resources().contains(&undroppable.as_str()),
        "a failed drop stays registered for the next run"
    );

    execute(&root, &format!("DROP DATABASE `{live}`"))
        .await
        .expect("drop the live database");
    restarted.forget_resource(&live);
    restarted.forget_resource(&undroppable);
    root.close().await.expect("close root");
}
