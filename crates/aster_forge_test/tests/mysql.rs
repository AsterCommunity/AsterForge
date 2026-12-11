//! `MySQL` test container contracts: reusable startup, database provisioning, and
//! connection-cache tuning against a real server.
#![cfg_attr(
    feature = "mysql",
    expect(clippy::string_slice, reason = "test code: a panic fails the test")
)]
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

/// Polls `sql` for `name` every 100 ms, for up to 30 s, until it counts nothing.
async fn until_gone(root: &DatabaseConnection, sql: &str, name: &str) -> bool {
    for _ in 0..300 {
        if count(root, sql, name).await == 0 {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    false
}

/// Runs `sql`, which the prepared-statement protocol refuses (`LOCK TABLES`).
async fn unprepared(db: &DatabaseConnection, sql: &str) {
    #[expect(
        clippy::disallowed_methods,
        reason = "LOCK TABLES is outside the prepared-statement protocol"
    )]
    db.execute_unprepared(sql)
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
}

/// Moves `resources` from this process to one that no longer exists (no pid reaches `u32::MAX`).
fn hand_to_an_exited_process(suite: &TestContainerSuite, resources: &[TestResource]) {
    let lock = ContainerStateLock::acquire(suite, "mysql");
    let mut registry = lock.load();
    for resource in resources {
        registry.forget_resource(std::process::id(), resource);
        registry.remember_resource(u32::MAX, resource);
    }
    lock.save(&registry);
}

/// Starting the container reclaims the databases and users an exited process registered, off the
/// test's path (#484): `start` returns while a leftover's drop waits for a lock another session
/// holds, and the server drops the leftovers once it is released. A live process's database
/// stays. A name that no longer exists is forgotten at once; the dropped ones are forgotten by a
/// later start that finds them gone.
#[tokio::test]
async fn start_reclaims_exited_processes_resources_off_its_path_and_keeps_live_ones() {
    let suite = TestContainerSuite::new("forge-test-mysql-stale");
    let container = MysqlTestContainer::start(&suite).await;
    let blocked = unique_database_name("blocked");
    let stale = unique_database_name("stale");
    let live = unique_database_name("live");
    let stale_user = unique_user_name();
    let never_created = unique_database_name("never");
    let root = Database::connect(container.root_url())
        .await
        .expect("MySQL root connection should open");
    for name in [&blocked, &stale, &live] {
        execute(&root, &format!("CREATE DATABASE `{name}`"))
            .await
            .expect("test database should be created");
    }
    execute(&root, &format!("CREATE TABLE `{blocked}`.t (id INT)"))
        .await
        .expect("a table to hold");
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
    container.remember_resource(&live);
    let leftovers = [
        TestResource::Database(blocked.clone()),
        TestResource::Database(stale.clone()),
        TestResource::User(stale_user.clone()),
        TestResource::Database(never_created.clone()),
    ];
    for resource in &leftovers {
        container.remember_resource(resource);
    }
    hand_to_an_exited_process(&suite, &leftovers);

    // Another session holds `blocked`'s table, so its drop waits.
    let mut holder = sea_orm::ConnectOptions::new(container.root_url());
    holder.max_connections(1).min_connections(1);
    let holder = Database::connect(holder).await.expect("holder");
    unprepared(&holder, &format!("LOCK TABLES `{blocked}`.t READ")).await;

    let restarted = MysqlTestContainer::start(&suite).await;

    assert_eq!(
        count(&root, SCHEMATA, &blocked).await,
        1,
        "start returned while the blocked leftover's drop still waits"
    );
    assert!(
        registered(&suite, &TestResource::Database(blocked.clone())),
        "a leftover stays registered until it is found gone"
    );
    assert!(
        !registered(&suite, &TestResource::Database(never_created)),
        "a name that does not exist is forgotten at once"
    );
    unprepared(&holder, "UNLOCK TABLES").await;
    holder.close().await.expect("close holder");
    for (sql, name) in [
        (SCHEMATA, &blocked),
        (SCHEMATA, &stale),
        (USERS, &stale_user),
    ] {
        assert!(
            until_gone(&root, sql, name).await,
            "{name} is dropped by the server"
        );
    }
    assert_eq!(
        count(&root, SCHEMATA, live.name()).await,
        1,
        "a live process's database stays"
    );
    assert!(registered(&suite, &live));

    // Once their owner has exited, a later start finds them gone and forgets them.
    hand_to_an_exited_process(&suite, &leftovers[..3]);
    let again = MysqlTestContainer::start(&suite).await;
    for resource in &leftovers[..3] {
        assert!(!registered(&suite, resource), "{resource:?} is forgotten");
    }

    execute(&root, &format!("DROP DATABASE `{}`", live.name()))
        .await
        .expect("drop the live database");
    again.forget_resource(&live);
    drop(restarted);
    root.close().await.expect("close root");
}
