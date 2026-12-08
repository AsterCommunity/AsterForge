//! `MySQL` test container contracts: reusable startup, database provisioning, and
//! connection-cache tuning against a real server.
#![cfg(feature = "mysql")]

mod common;

use aster_forge_test::{
    mysql::{MYSQL_TEST_MAX_CONNECTIONS, MYSQL_TEST_TABLE_DEFINITION_CACHE, MysqlTestContainer},
    state::{ContainerStateLock, TestResource},
    suite::TestContainerSuite,
};
use common::execute;
use sea_orm::{ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement};

fn unique_database_name(role: &str) -> String {
    // Random, so names never repeat across runs whatever the clock reads.
    let nonce = aster_forge_utils::id::new_uuid().replace('-', "");
    format!("forge_{role}_{}_{nonce}", std::process::id())
}

/// A random user name within `MySQL`'s 32 characters.
fn unique_user_name() -> String {
    let nonce = aster_forge_utils::id::new_uuid().replace('-', "");
    format!("forge_u_{}", &nonce[..24])
}

async fn count(root: &DatabaseConnection, sql: &str, name: &str) -> i64 {
    root.query_one_raw(Statement::from_sql_and_values(
        DbBackend::MySql,
        sql,
        [name.into()],
    ))
    .await
    .expect("the count should be readable")
    .expect("one row")
    .try_get_by_index::<i64>(0)
    .expect("count")
}

const SCHEMATA: &str = "SELECT COUNT(*) FROM information_schema.schemata WHERE schema_name = ?";
const USERS: &str = "SELECT COUNT(*) FROM mysql.user WHERE user = ?";

fn registered(suite: &TestContainerSuite, resource: &TestResource) -> bool {
    ContainerStateLock::acquire(suite, "mysql")
        .load()
        .live_resources()
        .contains(&resource)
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

/// A test user connects with its password (a quote included) to the database it was granted, is
/// registered while it exists, and `cleanup` drops it with its grant.
#[tokio::test]
async fn mysql_test_user_connects_with_its_grant_and_cleanup_drops_it() {
    let suite = TestContainerSuite::new("forge-test-mysql-user");
    let container = MysqlTestContainer::start(&suite).await;
    let database = container
        .create_database(&unique_database_name("user"))
        .await;
    let password = "it's#[]{}@:/?%secret";
    let user = container.create_user(&unique_user_name(), password).await;
    let resource = TestResource::User(user.name().to_owned());
    assert!(registered(&suite, &resource));
    user.grant_all_on(&database).await;

    let mut url = url::Url::parse(database.url()).expect("database URL");
    url.set_username(user.name()).expect("user");
    url.set_password(Some(password)).expect("password");
    let connection = Database::connect(url.as_str())
        .await
        .expect("the test user should connect with its password");
    execute(&connection, "CREATE TABLE granted (id BIGINT PRIMARY KEY)")
        .await
        .expect("the grant should cover the database");
    connection.close().await.expect("close");

    let root = Database::connect(container.root_url())
        .await
        .expect("MySQL root connection should open");
    database.cleanup().await;
    user.cleanup().await;
    assert_eq!(
        count(&root, USERS, user.name()).await,
        0,
        "the user is dropped"
    );
    assert_eq!(
        count(
            &root,
            "SELECT COUNT(*) FROM mysql.db WHERE user = ?",
            user.name()
        )
        .await,
        0,
        "with its grant"
    );
    assert!(!registered(&suite, &resource), "and forgotten");
    root.close().await.expect("close root");
}

/// Starting the container drops the databases and users a process of an earlier run registered
/// and then exited without dropping, and forgets them; a live process's database stays. A name
/// `MySQL` cannot drop (longer than 64 characters) does not stop the start: it stays registered
/// for the next run, and the other names are still handled.
#[tokio::test]
async fn start_drops_resources_left_by_exited_processes_and_keeps_live_ones() {
    let suite = TestContainerSuite::new("forge-test-mysql-stale");
    let container = MysqlTestContainer::start(&suite).await;
    let stale = unique_database_name("stale");
    // Unique to this process, so concurrent runs never share the registration, and 65
    // characters, one over MySQL's identifier limit.
    let undroppable = format!("{:x<65}", unique_database_name("undroppable"));
    assert_eq!(undroppable.len(), 65);
    let live = unique_database_name("live");
    let stale_user = unique_user_name();
    let root = Database::connect(container.root_url())
        .await
        .expect("MySQL root connection should open");
    for name in [&stale, &live] {
        execute(&root, &format!("CREATE DATABASE `{name}`"))
            .await
            .expect("test database should be created");
    }
    execute(&root, &format!("CREATE USER '{stale_user}'@'%'"))
        .await
        .expect("test user should be created");
    execute(
        &root,
        &format!("GRANT ALL PRIVILEGES ON `{stale}`.* TO '{stale_user}'@'%'"),
    )
    .await
    .expect("test user should be granted the stale database");
    let live = TestResource::Database(live);
    let undroppable = TestResource::Database(undroppable);
    container.remember_resource(&live);
    {
        // A process that no longer exists (no pid reaches u32::MAX) registered `stale` and
        // `stale_user`.
        let lock = ContainerStateLock::acquire(&suite, "mysql");
        let mut registry = lock.load();
        registry.remember_resource(u32::MAX, &undroppable);
        registry.remember_resource(u32::MAX, &TestResource::Database(stale.clone()));
        registry.remember_resource(u32::MAX, &TestResource::User(stale_user.clone()));
        lock.save(&registry);
    }

    let restarted = MysqlTestContainer::start(&suite).await;

    assert_eq!(
        count(&root, SCHEMATA, &stale).await,
        0,
        "the stale database is dropped"
    );
    assert_eq!(
        count(&root, USERS, &stale_user).await,
        0,
        "the stale user is dropped"
    );
    assert_eq!(
        count(&root, SCHEMATA, live.name()).await,
        1,
        "a live process's database stays"
    );
    assert!(
        !registered(&suite, &TestResource::Database(stale)),
        "and forgotten"
    );
    assert!(!registered(&suite, &TestResource::User(stale_user)));
    assert!(registered(&suite, &live));
    assert!(
        registered(&suite, &undroppable),
        "a failed drop stays registered for the next run"
    );

    execute(&root, &format!("DROP DATABASE `{}`", live.name()))
        .await
        .expect("drop the live database");
    restarted.forget_resource(&live);
    restarted.forget_resource(&undroppable);
    root.close().await.expect("close root");
}
