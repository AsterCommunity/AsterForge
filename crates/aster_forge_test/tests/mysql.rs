//! `MySQL` test server contracts against a real server: the shared container, the server-side
//! database registry, schema templates, and cleanup of what exited processes left.
#![cfg(feature = "mysql")]

use aster_forge_test::fixture::SchemaFixtureSpec;
use aster_forge_test::{mysql::MysqlTestContainer, suite::TestContainerSuite};
use futures::FutureExt;
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A token whose lease file can never exist: its process is gone.
const GONE: &str = "00000000000000000000000000000000";

fn unique(role: &str) -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
        % 1_000_000_000_000;
    format!(
        "forge_{role}_{}_{nonce}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

async fn sql(url: &str, statement: &str) {
    let connection = sea_orm::Database::connect(url).await.unwrap();
    connection.execute_unprepared(statement).await.unwrap();
    connection.close().await.unwrap();
}

async fn exists(container: &MysqlTestContainer, name: &str) -> bool {
    let root = sea_orm::Database::connect(container.root_url())
        .await
        .unwrap();
    let found = root
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::MySql,
            "SELECT 1 FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?",
            [name.into()],
        ))
        .await
        .unwrap()
        .is_some();
    root.close().await.unwrap();
    found
}

async fn registered(container: &MysqlTestContainer, name: &str) -> bool {
    let registry = sea_orm::Database::connect(container.database_url("aster_forge_test_registry"))
        .await
        .unwrap();
    let found = registry
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::MySql,
            "SELECT 1 FROM resources WHERE name = ?",
            [name.into()],
        ))
        .await
        .unwrap()
        .is_some();
    registry.close().await.unwrap();
    found
}

async fn panics_with<F: std::future::Future>(future: F) -> String {
    match AssertUnwindSafe(future).catch_unwind().await {
        Ok(_) => panic!("expected a panic"),
        Err(payload) => payload
            .downcast::<String>()
            .map(|message| *message)
            .or_else(|payload| {
                payload
                    .downcast::<&str>()
                    .map(|message| (*message).to_owned())
            })
            .unwrap_or_default(),
    }
}

fn spec<'a>(fixture: &'a str, resource: &'a str, fingerprint: &'a str) -> SchemaFixtureSpec<'a> {
    SchemaFixtureSpec {
        fixture,
        resource,
        fingerprint,
        producer_version: "producer-v1",
    }
}

#[tokio::test]
async fn suites_of_one_checkout_share_one_server() {
    let (suite_a, suite_b) = (
        TestContainerSuite::new("forge-test-mysql-start-a"),
        TestContainerSuite::new("forge-test-mysql-start-b"),
    );
    let (first, second) = tokio::join!(
        MysqlTestContainer::start(&suite_a),
        MysqlTestContainer::start(&suite_b)
    );
    assert_eq!(first.container_identity(), second.container_identity());
}

#[tokio::test]
async fn per_test_and_shared_databases_follow_their_owners() {
    let owner = MysqlTestContainer::start(&TestContainerSuite::new("forge-test-mysql-owner")).await;
    let other = MysqlTestContainer::start(&TestContainerSuite::new("forge-test-mysql-other")).await;
    let process = owner.create_database(&unique("process")).await;
    assert!(registered(&owner, process.name()).await);
    let taken = panics_with(other.create_database(process.name())).await;
    assert!(taken.contains("is taken by a process database"), "{taken}");

    let shared = owner.create_shared_database(&unique("shared")).await;
    let refusal = panics_with(other.drop_shared_database(shared.name())).await;
    assert!(refusal.contains("may not drop it"), "{refusal}");
    assert!(exists(&owner, shared.name()).await);

    process.cleanup().await;
    assert!(!exists(&owner, process.name()).await);
    assert!(!registered(&owner, process.name()).await);
    owner.drop_shared_database(shared.name()).await;
    assert!(!exists(&owner, shared.name()).await);
    // The stale handle never touches a later database under the same name.
    let successor = owner.create_shared_database(shared.name()).await;
    shared.cleanup().await;
    assert!(exists(&owner, shared.name()).await);
    successor.cleanup().await;
}

#[tokio::test]
async fn a_database_created_outside_forge_is_neither_reused_nor_dropped() {
    let container =
        MysqlTestContainer::start(&TestContainerSuite::new("forge-test-mysql-foreign")).await;
    let name = unique("foreign");
    sql(container.root_url(), &format!("CREATE DATABASE `{name}`")).await;
    for refusal in [
        panics_with(container.create_database(&name)).await,
        panics_with(container.drop_shared_database(&name)).await,
    ] {
        assert!(refusal.contains("without a registry record"), "{refusal}");
    }
    assert!(exists(&container, &name).await);
    sql(container.root_url(), &format!("DROP DATABASE `{name}`")).await;
}

#[tokio::test]
async fn start_drops_what_gone_processes_left() {
    let suite = TestContainerSuite::new("forge-test-mysql-sweep");
    let container = MysqlTestContainer::start(&suite).await;
    let orphan = unique("orphan");
    // The database first: a concurrent start may reap the row as soon as it exists.
    sql(container.root_url(), &format!("CREATE DATABASE `{orphan}`")).await;
    sql(
        &container.database_url("aster_forge_test_registry"),
        &format!(
            "INSERT INTO resources (name, kind, suite, instance, holder, created) \
             VALUES ('{orphan}', 'process', 'forge-test-orphans', '{GONE}', '{GONE}', TRUE)"
        ),
    )
    .await;
    let live = container.create_database(&unique("live")).await;

    let _restarted = MysqlTestContainer::start(&suite).await;
    // Another test of this binary may have claimed the row first and still be dropping it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while exists(&container, &orphan).await || registered(&container, &orphan).await {
        assert!(
            std::time::Instant::now() < deadline,
            "the orphan is dropped and unregistered"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(exists(&container, live.name()).await);
    live.cleanup().await;
}

#[tokio::test]
async fn a_template_is_built_once_rebuilt_on_change_and_retired_on_rename() {
    // Unique to this run, so concurrent runs of this test never share the fixture.
    let suite_name = format!(
        "forge-test-mysql-template-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    );
    let suite = TestContainerSuite::new(&suite_name);
    let container = MysqlTestContainer::start(&suite).await;
    let (old, new) = (unique("template_old"), unique("template_new"));
    let builds = AtomicUsize::new(0);
    let ensure = |resource: &str, fingerprint: &'static str| {
        let (builds, container, resource) = (&builds, &container, resource.to_owned());
        async move {
            container
                .ensure_schema_template(
                    spec("tpl", &resource, fingerprint),
                    |connection| async move {
                        builds.fetch_add(1, Ordering::SeqCst);
                        connection
                            .execute_unprepared("CREATE TABLE marker (id INT)")
                            .await
                            .unwrap();
                        connection.close().await.unwrap();
                    },
                )
                .await
        }
    };
    let (first, second) = tokio::join!(ensure(&old, "v1"), ensure(&old, "v1"));
    assert_eq!((first, second), (old.clone(), old.clone()));
    assert_eq!(builds.load(Ordering::SeqCst), 1);
    ensure(&old, "v2").await;
    assert_eq!(builds.load(Ordering::SeqCst), 2);
    ensure(&new, "v2").await;
    assert!(
        !exists(&container, &old).await,
        "the renamed fixture's old template is dropped"
    );
    assert!(exists(&container, &new).await);

    let broken = unique("broken");
    let failure = panics_with(container.ensure_schema_template(
        spec("broken", &broken, "v1"),
        |_| async {
            panic!("migration failed");
        },
    ))
    .await;
    assert!(failure.contains("migration failed"), "{failure}");
    assert!(
        !exists(&container, &broken).await,
        "no half-built template is left"
    );
    assert!(
        !registered(&container, &broken).await,
        "no registry row is left"
    );
    container.drop_shared_database(&new).await;
}

#[tokio::test]
async fn a_dedicated_server_is_separate() {
    let suite = TestContainerSuite::new("forge-test-mysql-dedicated");
    let shared = MysqlTestContainer::start(&suite).await;
    let dedicated = MysqlTestContainer::start_dedicated(&suite).await;
    assert_ne!(shared.container_identity(), dedicated.container_identity());
    let name = unique("on_both");
    let on_shared = shared.create_database(&name).await;
    let on_dedicated = dedicated.create_database(&name).await;
    drop(dedicated);
    on_dedicated.connect().await.close().await.unwrap();
    on_dedicated.cleanup().await;
    assert!(exists(&shared, &name).await);
    on_shared.cleanup().await;
}
