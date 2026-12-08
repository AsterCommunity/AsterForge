//! Postgres test container contracts: reusable startup, database provisioning, and
//! isolation between suites against a real server.
#![cfg(feature = "postgres")]

mod common;

use aster_forge_test::{
    postgres::PostgresTestContainer,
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

#[tokio::test]
async fn postgres_database_can_clone_a_product_owned_template() {
    let suite = TestContainerSuite::new("forge-test-postgres-template");
    let container = PostgresTestContainer::start(&suite).await;
    let template = container
        .create_shared_database(&unique_database_name("template"))
        .await;
    let template_connection = template.connect().await;
    execute(
        &template_connection,
        "CREATE TABLE template_marker (id BIGINT PRIMARY KEY, value TEXT NOT NULL)",
    )
    .await
    .expect("template schema should be created");
    execute(
        &template_connection,
        "INSERT INTO template_marker (id, value) VALUES (1, 'copied')",
    )
    .await
    .expect("template data should be created");
    template_connection
        .close()
        .await
        .expect("template connection should close before cloning");

    let cloned = container
        .create_database_from_template(&unique_database_name("clone"), template.name())
        .await;
    let cloned_connection = cloned.connect().await;
    let row = cloned_connection
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            "SELECT value FROM template_marker WHERE id = 1",
        ))
        .await
        .expect("cloned template marker should be queryable")
        .expect("cloned template marker should exist");
    let value: String = row
        .try_get_by_index(0)
        .expect("cloned template marker should decode");
    assert_eq!(value, "copied");
    cloned_connection
        .close()
        .await
        .expect("cloned database connection should close");

    cloned.cleanup().await;
    template.cleanup().await;
}

#[tokio::test]
async fn concurrent_postgres_container_starts_share_one_reusable_container() {
    let suite = TestContainerSuite::new("forge-test-postgres-concurrent-start");
    let (first, second) = tokio::join!(
        PostgresTestContainer::start(&suite),
        PostgresTestContainer::start(&suite)
    );

    assert_eq!(first.container_identity(), second.container_identity());
}

#[tokio::test]
async fn postgres_schema_fixture_reuses_rebuilds_and_recovers_missing_database() {
    use aster_forge_test::fixture::{SchemaFixtureSpec, SuiteFixtureLock};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let suite = TestContainerSuite::new("forge-postgres-schema-fixture");
    let container = PostgresTestContainer::start(&suite).await;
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

async fn count(admin: &DatabaseConnection, sql: &str, name: &str) -> i64 {
    admin
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            sql,
            [name.into()],
        ))
        .await
        .expect("the count should be readable")
        .expect("one row")
        .try_get_by_index::<i64>(0)
        .expect("count")
}

const DATABASES: &str = "SELECT COUNT(*) FROM pg_database WHERE datname = $1";
const ROLES: &str = "SELECT COUNT(*) FROM pg_roles WHERE rolname = $1";

fn registered(suite: &TestContainerSuite, resource: &TestResource) -> bool {
    ContainerStateLock::acquire(suite, "postgres")
        .load()
        .live_resources()
        .contains(&resource)
}

/// A test role logs in with its password (a quote included), is registered while it exists, and
/// `cleanup` drops it.
#[tokio::test]
async fn postgres_test_user_logs_in_and_cleanup_drops_it() {
    let suite = TestContainerSuite::new("forge-test-postgres-user");
    let container = PostgresTestContainer::start(&suite).await;
    let database = container
        .create_database(&unique_database_name("user"))
        .await;
    let password = "it's#[]{}@:/?%secret";
    let user = container
        .create_user(&unique_database_name("role"), password)
        .await;
    let resource = TestResource::User(user.name().to_owned());
    assert!(registered(&suite, &resource));

    let mut url = url::Url::parse(database.url()).expect("database URL");
    url.set_username(user.name()).expect("user");
    url.set_password(Some(password)).expect("password");
    let connection = Database::connect(url.as_str())
        .await
        .expect("the test role should log in with its password");
    execute(&connection, "SELECT 1")
        .await
        .expect("the role should query");
    connection.close().await.expect("close");

    let admin = Database::connect(container.admin_url())
        .await
        .expect("PostgreSQL admin connection should open");
    database.cleanup().await;
    user.cleanup().await;
    assert_eq!(
        count(&admin, ROLES, user.name()).await,
        0,
        "the role is dropped"
    );
    assert!(!registered(&suite, &resource), "and forgotten");
    admin.close().await.expect("close admin");
}

/// Starting the container drops the databases and roles of exited processes and forgets them.
#[tokio::test]
async fn start_drops_databases_and_roles_left_by_exited_processes() {
    let suite = TestContainerSuite::new("forge-test-postgres-stale");
    let container = PostgresTestContainer::start(&suite).await;
    let stale_database = unique_database_name("stale");
    let stale_role = unique_database_name("stale_role");
    let admin = Database::connect(container.admin_url())
        .await
        .expect("PostgreSQL admin connection should open");
    execute(&admin, &format!("CREATE DATABASE \"{stale_database}\""))
        .await
        .expect("test database should be created");
    execute(&admin, &format!("CREATE ROLE \"{stale_role}\" LOGIN"))
        .await
        .expect("test role should be created");
    // The role's privilege on the database goes with the database, which is dropped first.
    execute(
        &admin,
        &format!("GRANT ALL ON DATABASE \"{stale_database}\" TO \"{stale_role}\""),
    )
    .await
    .expect("test role should be granted the database");
    let stale = [
        TestResource::Database(stale_database.clone()),
        TestResource::User(stale_role.clone()),
    ];
    {
        // A process that no longer exists (no pid reaches u32::MAX) registered both.
        let lock = ContainerStateLock::acquire(&suite, "postgres");
        let mut registry = lock.load();
        for resource in &stale {
            registry.remember_resource(u32::MAX, resource);
        }
        lock.save(&registry);
    }

    let _restarted = PostgresTestContainer::start(&suite).await;

    assert_eq!(count(&admin, DATABASES, &stale_database).await, 0);
    assert_eq!(count(&admin, ROLES, &stale_role).await, 0);
    for resource in &stale {
        assert!(!registered(&suite, resource), "{resource:?} is forgotten");
    }
    admin.close().await.expect("close admin");
}
