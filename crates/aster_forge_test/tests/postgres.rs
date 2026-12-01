//! `PostgreSQL` test server contracts against a real server: the shared container, the
//! server-side database registry, schema templates, and cleanup of what exited processes left.
#![cfg(feature = "postgres")]

use aster_forge_test::fixture::SchemaFixtureSpec;
use aster_forge_test::{postgres::PostgresTestContainer, suite::TestContainerSuite};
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

/// A suite name unique to this run, so concurrent runs of one test never share a fixture.
fn run_suite(prefix: &str) -> String {
    format!(
        "{prefix}-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    )
}

fn url_of(container: &PostgresTestContainer, database: &str) -> String {
    let (base, _) = container.admin_url().rsplit_once('/').unwrap();
    format!("{base}/{database}")
}

async fn sql(url: &str, statement: &str) {
    let connection = sea_orm::Database::connect(url).await.unwrap();
    connection.execute_unprepared(statement).await.unwrap();
    connection.close().await.unwrap();
}

async fn exists(container: &PostgresTestContainer, name: &str) -> bool {
    let admin = sea_orm::Database::connect(container.admin_url())
        .await
        .unwrap();
    let found = admin
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT 1 FROM pg_database WHERE datname = $1",
            [name.into()],
        ))
        .await
        .unwrap()
        .is_some();
    admin.close().await.unwrap();
    found
}

/// The registry row of `name` as (kind, suite, holder).
async fn registry_row(
    container: &PostgresTestContainer,
    name: &str,
) -> Option<(String, String, Option<String>)> {
    let registry = sea_orm::Database::connect(url_of(container, "aster_forge_test_registry"))
        .await
        .unwrap();
    let row = registry
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT kind, suite, holder FROM resources WHERE name = $1",
            [name.into()],
        ))
        .await
        .unwrap()
        .map(|row| {
            (
                row.try_get::<String>("", "kind").unwrap(),
                row.try_get::<String>("", "suite").unwrap(),
                row.try_get::<Option<String>>("", "holder").unwrap(),
            )
        });
    registry.close().await.unwrap();
    row
}

/// Plants what a process that died mid-operation leaves behind: a row held by a gone token,
/// with or without the database itself.
async fn plant_orphan(container: &PostgresTestContainer, name: &str, kind: &str, database: bool) {
    // The database first: a concurrent start may reap the row as soon as it exists.
    if database {
        sql(
            container.admin_url(),
            &format!("CREATE DATABASE \"{name}\""),
        )
        .await;
    }
    sql(
        &url_of(container, "aster_forge_test_registry"),
        &format!(
            "INSERT INTO resources (name, kind, suite, instance, holder, created) \
             VALUES ('{name}', '{kind}', 'forge-test-orphans', '{GONE}', '{GONE}', {database})"
        ),
    )
    .await;
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast::<String>()
        .map(|message| *message)
        .or_else(|payload| {
            payload
                .downcast::<&str>()
                .map(|message| (*message).to_owned())
        })
        .unwrap_or_default()
}

async fn panics_with<F: std::future::Future>(future: F) -> String {
    match AssertUnwindSafe(future).catch_unwind().await {
        Ok(_) => panic!("expected a panic"),
        Err(payload) => panic_message(payload),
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
async fn concurrent_starts_of_two_suites_share_one_server() {
    let (suite_a, suite_b) = (
        TestContainerSuite::new("forge-test-pg-start-a"),
        TestContainerSuite::new("forge-test-pg-start-b"),
    );
    let (first, second) = tokio::join!(
        PostgresTestContainer::start(&suite_a),
        PostgresTestContainer::start(&suite_b)
    );
    assert_eq!(first.container_identity(), second.container_identity());
}

#[tokio::test]
async fn a_per_test_database_is_registered_to_this_process_and_dropped_once() {
    let container =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-pg-process")).await;
    let name = unique("process");
    let database = container.create_database(&name).await;
    let (kind, suite, holder) = registry_row(&container, &name).await.unwrap();
    assert_eq!(
        (kind.as_str(), suite.as_str()),
        ("process", "forge-test-pg-process")
    );
    assert!(holder.is_some(), "this process holds its database");
    database.connect().await.close().await.unwrap();

    database.cleanup().await;
    assert!(!exists(&container, &name).await);
    assert!(registry_row(&container, &name).await.is_none());
    // Idempotent, and never touches a later database under the same name.
    let successor = container.create_database(&name).await;
    database.cleanup().await;
    assert!(exists(&container, &name).await);
    successor.cleanup().await;
}

#[tokio::test]
async fn a_taken_name_is_refused_for_every_kind_without_touching_its_owner() {
    let owner_suite = TestContainerSuite::new("forge-test-pg-taken-owner");
    let owner = PostgresTestContainer::start(&owner_suite).await;
    let other =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-pg-taken-other")).await;
    let name = unique("taken");
    let database = owner.create_database(&name).await;

    for attempt in [
        panics_with(other.create_database(&name)).await,
        panics_with(other.create_shared_database(&name)).await,
        panics_with(owner.create_database(&name)).await,
    ] {
        assert!(
            attempt.contains("is taken by a process database"),
            "{attempt}"
        );
    }
    let refusal = panics_with(other.drop_shared_database(&name)).await;
    assert!(refusal.contains("may not drop it"), "{refusal}");
    let template =
        panics_with(other.ensure_schema_template(spec("taken", &name, "v1"), |_| async {})).await;
    assert!(template.contains("must use another name"), "{template}");
    assert!(
        exists(&owner, &name).await,
        "the owner's database survives every attempt"
    );
    database.cleanup().await;
}

#[tokio::test]
async fn a_database_created_outside_forge_is_neither_reused_nor_dropped() {
    let suite = TestContainerSuite::new("forge-test-pg-foreign");
    let container = PostgresTestContainer::start(&suite).await;
    let name = unique("foreign");
    sql(
        container.admin_url(),
        &format!("CREATE DATABASE \"{name}\""),
    )
    .await;

    for refusal in [
        panics_with(container.create_database(&name)).await,
        panics_with(container.create_shared_database(&name)).await,
        panics_with(container.drop_shared_database(&name)).await,
        panics_with(container.ensure_schema_template(spec("foreign", &name, "v1"), |_| async {}))
            .await,
    ] {
        assert!(refusal.contains("without a registry record"), "{refusal}");
    }
    assert!(exists(&container, &name).await);
    assert!(
        registry_row(&container, &name).await.is_none(),
        "the name was given back"
    );
    sql(container.admin_url(), &format!("DROP DATABASE \"{name}\"")).await;
}

#[tokio::test]
async fn only_the_owning_suite_drops_a_shared_database() {
    let owner =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-pg-shared-a")).await;
    let other =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-pg-shared-b")).await;
    let name = unique("shared");
    let first = owner.create_shared_database(&name).await;
    let (kind, _, holder) = registry_row(&owner, &name).await.unwrap();
    assert_eq!(
        (kind.as_str(), holder),
        ("shared", None),
        "a settled shared database has no holder"
    );

    let refusal = panics_with(other.drop_shared_database(&name)).await;
    assert!(refusal.contains("may not drop it"), "{refusal}");
    assert!(exists(&owner, &name).await);

    // The owner drops it by name; the stale handle never touches a successor.
    owner.drop_shared_database(&name).await;
    assert!(!exists(&owner, &name).await);
    owner.drop_shared_database(&name).await;
    let successor = owner.create_shared_database(&name).await;
    first.cleanup().await;
    assert!(
        exists(&owner, &name).await,
        "the successor survives the stale handle"
    );
    successor.cleanup().await;
    assert!(!exists(&owner, &name).await);
    assert!(registry_row(&owner, &name).await.is_none());
}

#[tokio::test]
async fn start_drops_exactly_what_gone_processes_left() {
    let suite = TestContainerSuite::new("forge-test-pg-sweep");
    let container = PostgresTestContainer::start(&suite).await;
    // A process died after creating its database, one died before creating it, and one died
    // halfway through building a template or dropping a shared database.
    let created = unique("orphan_created");
    let reserved = unique("orphan_reserved");
    let template = unique("orphan_template");
    plant_orphan(&container, &created, "process", true).await;
    plant_orphan(&container, &reserved, "process", false).await;
    plant_orphan(&container, &template, "template", true).await;
    // This process's own database is held by a live lease and must survive.
    let live = container.create_database(&unique("live")).await;

    let _restarted = PostgresTestContainer::start(&suite).await;
    for name in [&created, &reserved, &template] {
        // Another test of this binary may have claimed the row first and still be dropping it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while exists(&container, name).await || registry_row(&container, name).await.is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "{name} is dropped and unregistered"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
    assert!(
        exists(&container, live.name()).await,
        "a live holder protects"
    );
    // The reserved name is free again.
    container.create_database(&reserved).await.cleanup().await;
    live.cleanup().await;
}

#[tokio::test]
async fn a_template_is_built_once_reused_and_rebuilt_on_change() {
    let suite = TestContainerSuite::new(&run_suite("forge-test-pg-template"));
    let container = PostgresTestContainer::start(&suite).await;
    let resource = unique("template");
    let builds = AtomicUsize::new(0);
    let ensure = |fingerprint: &'static str| {
        let builds = &builds;
        let resource = resource.clone();
        let container = &container;
        async move {
            container
                .ensure_schema_template(
                    spec("tpl", &resource, fingerprint),
                    |connection| async move {
                        builds.fetch_add(1, Ordering::SeqCst);
                        connection
                            .execute_unprepared(&format!(
                                "CREATE TABLE marker (fingerprint TEXT); \
                             INSERT INTO marker VALUES ('{fingerprint}')"
                            ))
                            .await
                            .unwrap();
                        connection.close().await.unwrap();
                    },
                )
                .await
        }
    };

    // Concurrent callers wait for exactly one build.
    let (first, second, third) = tokio::join!(ensure("v1"), ensure("v1"), ensure("v1"));
    assert_eq!(
        (first.as_str(), second.as_str()),
        (resource.as_str(), resource.as_str())
    );
    assert_eq!(third, resource);
    assert_eq!(builds.load(Ordering::SeqCst), 1);
    let (kind, _, holder) = registry_row(&container, &resource).await.unwrap();
    assert_eq!((kind.as_str(), holder), ("template", None));

    ensure("v1").await;
    assert_eq!(
        builds.load(Ordering::SeqCst),
        1,
        "a matching template is reused"
    );
    ensure("v2").await;
    assert_eq!(
        builds.load(Ordering::SeqCst),
        2,
        "a changed fingerprint rebuilds"
    );
    // A template dropped behind the registry's back is rebuilt.
    sql(
        container.admin_url(),
        &format!("DROP DATABASE \"{resource}\" WITH (FORCE)"),
    )
    .await;
    ensure("v2").await;
    assert_eq!(builds.load(Ordering::SeqCst), 3);

    let clone = container
        .create_database_from_template(&unique("clone"), &resource)
        .await;
    let connection = clone.connect().await;
    let row = connection
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            "SELECT fingerprint FROM marker",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.try_get_by_index::<String>(0).unwrap(), "v2");
    connection.close().await.unwrap();
    clone.cleanup().await;
    container.drop_shared_database(&resource).await;
    assert!(registry_row(&container, &resource).await.is_none());
}

#[tokio::test]
async fn a_renamed_template_drops_its_previous_database() {
    let suite = TestContainerSuite::new(&run_suite("forge-test-pg-rename"));
    let container = PostgresTestContainer::start(&suite).await;
    let old = unique("renamed_old");
    let new = unique("renamed_new");
    container
        .ensure_schema_template(spec("renamed", &old, "v1"), |_| async {})
        .await;
    container
        .ensure_schema_template(spec("renamed", &new, "v1"), |_| async {})
        .await;
    assert!(!exists(&container, &old).await);
    assert!(registry_row(&container, &old).await.is_none());
    assert!(exists(&container, &new).await);
    // Another fixture's template is never retired by this fixture's rename.
    let neighbour = unique("renamed_neighbour");
    container
        .ensure_schema_template(spec("neighbour", &neighbour, "v1"), |_| async {})
        .await;
    container
        .ensure_schema_template(spec("renamed", &new, "v1"), |_| async {})
        .await;
    assert!(exists(&container, &neighbour).await);
    container.drop_shared_database(&new).await;
    container.drop_shared_database(&neighbour).await;
}

#[tokio::test]
async fn a_failed_or_cancelled_build_leaves_nothing_behind() {
    let suite = TestContainerSuite::new(&run_suite("forge-test-pg-failed-build"));
    let container = PostgresTestContainer::start(&suite).await;
    let resource = unique("failed");

    let failure = panics_with(container.ensure_schema_template(
        spec("failed", &resource, "v1"),
        |_| async {
            panic!("migration failed");
        },
    ))
    .await;
    assert!(failure.contains("migration failed"), "{failure}");
    assert!(!exists(&container, &resource).await);
    assert!(registry_row(&container, &resource).await.is_none());

    // A build cancelled midway (its future dropped) is undone the same way.
    // Cancelled inside the build callback: wait until it runs, then drop the build.
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let build = container.ensure_schema_template(spec("failed", &resource, "v1"), |_| async move {
        entered_tx.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    tokio::select! {
        _ = build => panic!("the build never finishes"),
        entered = entered_rx => entered.unwrap(),
    }
    assert!(!exists(&container, &resource).await);
    assert!(registry_row(&container, &resource).await.is_none());

    // And the next call builds normally.
    container
        .ensure_schema_template(spec("failed", &resource, "v1"), |_| async {})
        .await;
    assert!(exists(&container, &resource).await);
    container.drop_shared_database(&resource).await;
}

#[tokio::test]
async fn a_half_built_template_of_a_gone_process_is_rebuilt() {
    let suite_name = run_suite("forge-test-pg-half-built");
    let suite = TestContainerSuite::new(&suite_name);
    // A server of its own: no other start sweeps the planted half-built row before the
    // takeover under test runs.
    let container = PostgresTestContainer::start_dedicated(&suite).await;
    let resource = unique("half_built");
    sql(
        container.admin_url(),
        &format!("CREATE DATABASE \"{resource}\""),
    )
    .await;
    sql(
        &url_of(&container, "aster_forge_test_registry"),
        &format!(
            "INSERT INTO resources \
             (name, kind, suite, fixture, fingerprint, instance, holder, created) \
             VALUES ('{resource}', 'template', '{suite_name}', \
             '{suite_name}/half', 'stale', '{GONE}', '{GONE}', TRUE)"
        ),
    )
    .await;

    let built = AtomicUsize::new(0);
    container
        .ensure_schema_template(spec("half", &resource, "v1"), |_| async {
            built.fetch_add(1, Ordering::SeqCst);
        })
        .await;
    assert_eq!(built.load(Ordering::SeqCst), 1);
    let (_, _, holder) = registry_row(&container, &resource).await.unwrap();
    assert_eq!(holder, None);
    container.drop_shared_database(&resource).await;
}

#[tokio::test]
async fn a_clone_waits_for_its_template_to_finish_building() {
    let suite = TestContainerSuite::new(&run_suite("forge-test-pg-clone-waits"));
    let container = PostgresTestContainer::start(&suite).await;
    let resource = unique("slow_template");
    let template_url = url_of(&container, &resource);
    let (building_tx, building_rx) = tokio::sync::oneshot::channel();
    let build =
        container.ensure_schema_template(spec("slow", &resource, "v1"), |connection| async move {
            // No session on the template while the clone waits: only the registry's wait,
            // not the retry on a busy template, can keep the clone from copying it empty.
            connection.close().await.unwrap();
            building_tx.send(()).unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            sql(&template_url, "CREATE TABLE built (id INT)").await;
        });
    let clone = async {
        building_rx.await.unwrap();
        container
            .create_database_from_template(&unique("waiting_clone"), &resource)
            .await
    };
    let (_, clone) = tokio::join!(build, clone);
    let connection = clone.connect().await;
    connection
        .execute_unprepared("SELECT * FROM built")
        .await
        .expect("the clone copied the finished template");
    connection.close().await.unwrap();
    clone.cleanup().await;
    container.drop_shared_database(&resource).await;
}

#[tokio::test]
async fn a_clone_waits_for_a_session_on_its_template() {
    let suite = TestContainerSuite::new("forge-test-pg-busy-template");
    let container = PostgresTestContainer::start(&suite).await;
    let template = container
        .create_shared_database(&unique("busy_template"))
        .await;
    let probe = sea_orm::Database::connect(template.url()).await.unwrap();
    probe.execute_unprepared("SELECT 1").await.unwrap();
    let clone_name = unique("busy_clone");
    let admin_url = container.admin_url().to_owned();
    let watched = clone_name.clone();
    // Holds the session until the first copy attempt has run longer than the five seconds
    // PostgreSQL itself waits, so only Forge's retry can succeed.
    let release = tokio::spawn(async move {
        let admin = sea_orm::Database::connect(&admin_url).await.unwrap();
        let started = format!(
            "SELECT 1 FROM pg_stat_activity WHERE state = 'active' \
             AND query LIKE 'CREATE DATABASE%{watched}%'"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_mins(1);
        while admin
            .query_one_raw(Statement::from_string(DbBackend::Postgres, started.clone()))
            .await
            .unwrap()
            .is_none()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the copy never started"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        admin.close().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        probe.close().await.unwrap();
    });
    let clone = container
        .create_database_from_template(&clone_name, template.name())
        .await;
    release.await.unwrap();
    clone.cleanup().await;
    template.cleanup().await;
}

#[tokio::test]
async fn a_dedicated_server_is_separate_and_outlives_its_database_handles() {
    let suite = TestContainerSuite::new("forge-test-pg-dedicated");
    let shared = PostgresTestContainer::start(&suite).await;
    let dedicated = PostgresTestContainer::start_dedicated(&suite).await;
    assert_ne!(shared.container_identity(), dedicated.container_identity());
    // One name on two servers: separate registries, no conflict.
    let name = unique("on_both");
    let on_shared = shared.create_database(&name).await;
    let on_dedicated = dedicated.create_database(&name).await;
    drop(dedicated);
    // The handle keeps the dedicated server alive.
    on_dedicated.connect().await.close().await.unwrap();
    on_dedicated.cleanup().await;
    assert!(
        exists(&shared, &name).await,
        "the shared server's database is untouched"
    );
    on_shared.cleanup().await;
}

#[tokio::test]
async fn a_cancelled_cleanup_can_be_retried() {
    let container =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-pg-retry-cleanup")).await;
    let database = container.create_database(&unique("retry_cleanup")).await;
    // Cancelled at its first await point, before anything was dropped.
    let cancelled = tokio::time::timeout(std::time::Duration::ZERO, database.cleanup()).await;
    assert!(cancelled.is_err());
    assert!(exists(&container, database.name()).await);
    database.cleanup().await;
    assert!(!exists(&container, database.name()).await);
    assert!(registry_row(&container, database.name()).await.is_none());
}
