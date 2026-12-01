//! Postgres test container contracts: reusable startup, database provisioning, and
//! isolation between suites against a real server.
#![cfg(feature = "postgres")]

use aster_forge_test::{postgres::PostgresTestContainer, suite::TestContainerSuite};
use sea_orm::{ConnectionTrait, DbBackend, Statement};

fn unique_database_name(role: &str) -> String {
    // The clock may only have microsecond resolution; the counter keeps parallel tests apart.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock should follow the Unix epoch")
        .as_nanos();
    let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("forge_{role}_{}_{nonce}_{sequence}", std::process::id())
}

#[tokio::test]
async fn postgres_database_can_clone_a_product_owned_template() {
    let suite = TestContainerSuite::new("forge-test-postgres-template");
    let container = PostgresTestContainer::start(&suite).await;
    let template = container
        .create_shared_database(&unique_database_name("template"))
        .await;
    let template_connection = template.connect().await;
    template_connection
        .execute_unprepared(
            "CREATE TABLE template_marker (id BIGINT PRIMARY KEY, value TEXT NOT NULL)",
        )
        .await
        .expect("template schema should be created");
    template_connection
        .execute_unprepared("INSERT INTO template_marker (id, value) VALUES (1, 'copied')")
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
    let other_suite = TestContainerSuite::new("forge-test-postgres-other-suite");
    let (first, second, other) = tokio::join!(
        PostgresTestContainer::start(&suite),
        PostgresTestContainer::start(&suite),
        PostgresTestContainer::start(&other_suite)
    );

    assert_eq!(first.container_identity(), second.container_identity());
    assert_eq!(
        first.container_identity(),
        other.container_identity(),
        "every suite of a checkout shares one PostgreSQL container"
    );
}

#[tokio::test]
async fn dedicated_postgres_is_a_separate_server() {
    let suite = TestContainerSuite::new("forge-test-postgres-dedicated");
    let shared = PostgresTestContainer::start(&suite).await;
    let dedicated = PostgresTestContainer::start_dedicated(&suite).await;
    assert_ne!(shared.admin_url(), dedicated.admin_url());
    let database = dedicated
        .create_database(&unique_database_name("dedicated"))
        .await;
    let connection = database.connect().await;
    connection
        .execute_unprepared("SELECT 1")
        .await
        .expect("dedicated server should accept queries");
    connection.close().await.expect("connection should close");
    database.cleanup().await;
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
    // A build interrupted after its database was created leaves an ownership reservation, so
    // the retry removes the half-built database before migrating again.
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let signal = entered.clone();
    tokio::select! {
        _ = container.ensure_schema_template(spec, |_db| async move {
            signal.notify_one();
            std::future::pending::<()>().await;
        }) => panic!("the interrupted build never completes"),
        () = entered.notified() => {}
    }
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
                db.execute_unprepared("CREATE TABLE marker (id BIGINT PRIMARY KEY)")
                    .await
                    .unwrap();
                db.execute_unprepared("INSERT INTO marker VALUES (1)")
                    .await
                    .unwrap();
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
        db.execute_unprepared("CREATE TABLE marker (id BIGINT PRIMARY KEY)")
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

#[tokio::test]
async fn suites_sharing_a_server_cannot_drop_each_others_template() {
    use aster_forge_test::fixture::SchemaFixtureSpec;
    let first = PostgresTestContainer::start(&TestContainerSuite::new("forge-test-owner-a")).await;
    let second = PostgresTestContainer::start(&TestContainerSuite::new("forge-test-owner-b")).await;
    let resource = unique_database_name("owned");
    // Per-process owner: concurrent runs of this test must not share a logical template.
    let owner_fixture = format!("owned-template-{}", std::process::id());
    let conflicting_fixture = owner_fixture.clone();
    let spec = SchemaFixtureSpec {
        fixture: &owner_fixture,
        resource: &resource,
        fingerprint: "schema-v1",
        producer_version: "producer-v1",
    };
    first
        .ensure_schema_template(spec, |db| async move {
            db.execute_unprepared("CREATE TABLE marker (id BIGINT PRIMARY KEY)")
                .await
                .unwrap();
        })
        .await;

    // Same physical name from another suite: a reported conflict, not a dropped template.
    let conflicting = resource.clone();
    let conflict = tokio::spawn(async move {
        second
            .ensure_schema_template(
                SchemaFixtureSpec {
                    fixture: &conflicting_fixture,
                    resource: &conflicting,
                    fingerprint: "schema-v1",
                    producer_version: "producer-v1",
                },
                |_| async {},
            )
            .await
    })
    .await;
    assert!(conflict.is_err_and(|error| error.is_panic()));

    let clone = first
        .create_database_from_template(&unique_database_name("owned_clone"), &resource)
        .await;
    let connection = clone.connect().await;
    connection
        .execute_unprepared("SELECT id FROM marker")
        .await
        .expect("the first suite's template must survive the conflict");
    connection.close().await.expect("connection should close");
    clone.cleanup().await;
    first.drop_shared_database(&resource).await;
}

#[tokio::test]
async fn shared_and_dedicated_servers_keep_separate_template_state() {
    use aster_forge_test::fixture::SchemaFixtureSpec;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let suite = TestContainerSuite::new("forge-test-template-servers");
    let shared = PostgresTestContainer::start(&suite).await;
    let dedicated = PostgresTestContainer::start_dedicated(&suite).await;
    let resource = unique_database_name("per_server");
    let server_fixture = format!("per-server-template-{}", std::process::id());
    let spec = SchemaFixtureSpec {
        fixture: &server_fixture,
        resource: &resource,
        fingerprint: "schema-v1",
        producer_version: "producer-v1",
    };
    let builds = &AtomicUsize::new(0);
    let build = |db: sea_orm::DatabaseConnection| async move {
        builds.fetch_add(1, Ordering::SeqCst);
        db.execute_unprepared("CREATE TABLE marker (id BIGINT PRIMARY KEY)")
            .await
            .unwrap();
    };
    shared.ensure_schema_template(spec, build).await;
    dedicated.ensure_schema_template(spec, build).await;
    // The dedicated build must not have invalidated the shared server's template.
    shared.ensure_schema_template(spec, build).await;
    assert_eq!(builds.load(Ordering::SeqCst), 2);
    shared.drop_shared_database(&resource).await;
}

#[tokio::test]
async fn renamed_template_drops_the_previous_database() {
    use aster_forge_test::fixture::SchemaFixtureSpec;
    let container =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-template-rename")).await;
    let fixture = format!("renamed-{}", unique_database_name("fixture"));
    let first = unique_database_name("seed_v1");
    let second = unique_database_name("seed_v2");
    let build = |db: sea_orm::DatabaseConnection| async move {
        db.execute_unprepared("CREATE TABLE marker (id BIGINT PRIMARY KEY)")
            .await
            .unwrap();
    };
    for resource in [&first, &second] {
        container
            .ensure_schema_template(
                SchemaFixtureSpec {
                    fixture: &fixture,
                    resource,
                    fingerprint: "schema-v1",
                    producer_version: "producer-v1",
                },
                build,
            )
            .await;
    }

    let admin = sea_orm::Database::connect(container.admin_url())
        .await
        .unwrap();
    let exists = |name: String| {
        let admin = &admin;
        async move {
            admin
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT 1 FROM pg_database WHERE datname = $1",
                    [name.into()],
                ))
                .await
                .unwrap()
                .is_some()
        }
    };
    assert!(
        !exists(first.clone()).await,
        "the superseded template is dropped"
    );
    assert!(exists(second.clone()).await);
    admin.close().await.unwrap();
    container.drop_shared_database(&second).await;
}

async fn database_exists(admin_url: &str, name: &str) -> bool {
    let admin = sea_orm::Database::connect(admin_url).await.unwrap();
    let exists = admin
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT 1 FROM pg_database WHERE datname = $1",
            [name.into()],
        ))
        .await
        .unwrap()
        .is_some();
    admin.close().await.unwrap();
    exists
}

#[tokio::test]
async fn cancelled_rename_target_is_dropped_by_the_next_rename() {
    use aster_forge_test::fixture::SchemaFixtureSpec;
    let container =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-template-pending")).await;
    let fixture = format!("pending-{}", unique_database_name("fixture"));
    let (first, cancelled, third) = (
        unique_database_name("seed_a"),
        unique_database_name("seed_b"),
        unique_database_name("seed_c"),
    );
    let spec = |resource| SchemaFixtureSpec {
        fixture: &fixture,
        resource,
        fingerprint: "schema-v1",
        producer_version: "producer-v1",
    };
    let build = |db: sea_orm::DatabaseConnection| async move {
        db.execute_unprepared("CREATE TABLE marker (id BIGINT PRIMARY KEY)")
            .await
            .unwrap();
    };
    container.ensure_schema_template(spec(&first), build).await;

    // Rename to `cancelled`, but drop the call while its database is being initialized.
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let signal = entered.clone();
    tokio::select! {
        _ = container.ensure_schema_template(spec(&cancelled), |db| async move {
            build(db).await;
            signal.notify_one();
            std::future::pending::<()>().await;
        }) => panic!("the pending build never completes"),
        () = entered.notified() => {}
    }
    assert!(database_exists(container.admin_url(), &cancelled).await);

    // The next rename drops the abandoned target and the superseded template.
    container.ensure_schema_template(spec(&third), build).await;
    assert!(!database_exists(container.admin_url(), &cancelled).await);
    assert!(!database_exists(container.admin_url(), &first).await);
    assert!(database_exists(container.admin_url(), &third).await);
    container.drop_shared_database(&third).await;
}

#[tokio::test]
async fn template_build_refuses_a_database_created_without_fixture_state() {
    use aster_forge_test::fixture::SchemaFixtureSpec;
    let other =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-plain-owner")).await;
    let builder =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-plain-builder")).await;
    let resource = unique_database_name("plain");
    // Another suite's plain shared database: registered only in that suite's registry.
    let plain = other.create_shared_database(&resource).await;
    let before = database_oid(other.admin_url(), &resource).await;

    let fixture = format!("plain-template-{}", std::process::id());
    let name = resource.clone();
    let attempt = tokio::spawn(async move {
        builder
            .ensure_schema_template(
                SchemaFixtureSpec {
                    fixture: &fixture,
                    resource: &name,
                    fingerprint: "schema-v1",
                    producer_version: "producer-v1",
                },
                |_| async {},
            )
            .await
    })
    .await;
    let refusal = attempt.expect_err("the build must be refused");
    assert!(refusal.is_panic());
    let payload = refusal.into_panic();
    let message = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or_default();
    assert!(
        message.contains("without fixture ownership state") || message.contains("@shared-database"),
        "the refusal must come from the ownership check, got: {message}"
    );
    assert!(
        database_exists(other.admin_url(), &resource).await,
        "the other suite's database must survive"
    );
    assert_eq!(
        database_oid(other.admin_url(), &resource).await,
        before,
        "the very same database survived, not a same-name replacement"
    );
    plain.cleanup().await;
}

#[tokio::test]
async fn dropping_a_template_revokes_its_ownership() {
    use aster_forge_test::fixture::SchemaFixtureSpec;
    let owner =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-revoke-owner")).await;
    let other =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-revoke-other")).await;
    let resource = unique_database_name("revoked");
    let fixture = format!("revoked-template-{}", std::process::id());
    let spec = |fingerprint| SchemaFixtureSpec {
        fixture: &fixture,
        resource: &resource,
        fingerprint,
        producer_version: "producer-v1",
    };
    owner
        .ensure_schema_template(spec("schema-v1"), |_| async {})
        .await;
    owner.drop_shared_database(&resource).await;

    // Another suite now owns a database under the same name; the old record must not let a
    // rebuild drop it.
    let plain = other.create_shared_database(&resource).await;
    let before = database_oid(other.admin_url(), &resource).await;
    let rebuild =
        std::panic::AssertUnwindSafe(owner.ensure_schema_template(spec("schema-v2"), |_| async {}));
    let refusal = futures::FutureExt::catch_unwind(rebuild)
        .await
        .expect_err("the rebuild must be refused");
    let message = refusal
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| refusal.downcast_ref::<&str>().copied())
        .unwrap_or_default();
    assert!(
        message.contains("without fixture ownership state") || message.contains("@shared-database"),
        "the refusal must come from the ownership check, got: {message}"
    );
    // The very same database survived, not a same-name replacement.
    assert_eq!(database_oid(other.admin_url(), &resource).await, before);
    plain.cleanup().await;
}

async fn database_oid(admin_url: &str, name: &str) -> Option<u32> {
    let admin = sea_orm::Database::connect(admin_url).await.unwrap();
    let oid = admin
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT oid::bigint FROM pg_database WHERE datname = $1",
            [name.into()],
        ))
        .await
        .unwrap()
        .map(|row| {
            let oid: i64 = row.try_get_by_index(0).unwrap();
            u32::try_from(oid).unwrap()
        });
    admin.close().await.unwrap();
    oid
}

#[tokio::test]
async fn plain_create_voids_a_stale_record_only_for_an_absent_name() {
    use aster_forge_test::fixture::SchemaFixtureSpec;
    let owner =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-stale-owner")).await;
    let other =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-stale-other")).await;
    let resource = unique_database_name("stale");
    let fixture = format!("stale-template-{}", std::process::id());
    let spec = |fingerprint| SchemaFixtureSpec {
        fixture: &fixture,
        resource: &resource,
        fingerprint,
        producer_version: "producer-v1",
    };
    owner
        .ensure_schema_template(spec("schema-v1"), |_| async {})
        .await;

    // While the template exists, a plain create of the name is refused and the record kept.
    let taken = std::panic::AssertUnwindSafe(other.create_shared_database(&resource));
    assert!(futures::FutureExt::catch_unwind(taken).await.is_err());

    // Simulate a DROP that committed before its record could be cleared: drop the database
    // behind the fixture's back. A plain create now voids the stale record, so a later rebuild
    // by the old owner sees an unowned database and refuses instead of dropping it.
    let admin = sea_orm::Database::connect(owner.admin_url()).await.unwrap();
    admin
        .execute_unprepared(&format!("DROP DATABASE \"{resource}\" WITH (FORCE)"))
        .await
        .unwrap();
    admin.close().await.unwrap();
    let plain = other.create_shared_database(&resource).await;
    let plain_oid = database_oid(other.admin_url(), &resource).await;
    let rebuild =
        std::panic::AssertUnwindSafe(owner.ensure_schema_template(spec("schema-v2"), |_| async {}));
    let reason = futures::FutureExt::catch_unwind(rebuild)
        .await
        .err()
        .and_then(|panic| panic.downcast::<String>().ok())
        .expect("the old owner's rebuild must be refused");
    assert!(reason.contains(&resource), "{reason}");
    assert_eq!(
        database_oid(other.admin_url(), &resource).await,
        plain_oid,
        "the refused rebuild left the plain database untouched"
    );
    plain.cleanup().await;
}

#[tokio::test]
async fn another_suite_cannot_drop_a_plain_shared_database() {
    let owner =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-plain-owner")).await;
    let other =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-plain-other")).await;
    let resource = unique_database_name("plain_shared");
    let _database = owner.create_shared_database(&resource).await;
    let before = database_oid(owner.admin_url(), &resource).await;

    let refused = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
        other.drop_shared_database(&resource),
    ))
    .await;
    let reason = refused
        .err()
        .and_then(|panic| panic.downcast::<String>().ok())
        .expect("another suite's drop must panic");
    assert!(reason.contains("another suite"), "{reason}");
    assert_eq!(database_oid(owner.admin_url(), &resource).await, before);

    owner.drop_shared_database(&resource).await;
    assert!(!database_exists(owner.admin_url(), &resource).await);
}

#[tokio::test]
async fn shared_handle_cleanup_never_drops_a_same_name_successor() {
    let first =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-successor-a")).await;
    let second =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-successor-b")).await;
    let resource = unique_database_name("successor");

    // A repeated cleanup after another suite re-created the name is a no-op.
    let handle = first.create_shared_database(&resource).await;
    handle.cleanup().await;
    let successor = second.create_shared_database(&resource).await;
    let successor_oid = database_oid(second.admin_url(), &resource).await;
    handle.cleanup().await;
    assert_eq!(
        database_oid(second.admin_url(), &resource).await,
        successor_oid
    );
    successor.cleanup().await;

    // A first cleanup of a handle whose database was replaced behind its back drops nothing.
    let stale = first.create_shared_database(&resource).await;
    let admin = sea_orm::Database::connect(first.admin_url()).await.unwrap();
    admin
        .execute_unprepared(&format!("DROP DATABASE \"{resource}\" WITH (FORCE)"))
        .await
        .unwrap();
    admin.close().await.unwrap();
    let replacement = second.create_shared_database(&resource).await;
    let replacement_oid = database_oid(second.admin_url(), &resource).await;
    stale.cleanup().await;
    assert_eq!(
        database_oid(second.admin_url(), &resource).await,
        replacement_oid,
        "the replacement must survive the stale handle's cleanup"
    );
    replacement.cleanup().await;
}

#[tokio::test]
async fn an_unfinished_build_reservation_survives_plain_creates_and_stale_cleanups() {
    use aster_forge_test::fixture::SchemaFixtureSpec;
    let owner =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-building-owner")).await;
    let other =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-building-other")).await;
    let resource = unique_database_name("building");
    let fixture = format!("building-template-{}", std::process::id());
    let spec = SchemaFixtureSpec {
        fixture: &fixture,
        resource: &resource,
        fingerprint: "schema-v1",
        producer_version: "producer-v1",
    };
    let drop_raw = || async {
        let admin = sea_orm::Database::connect(owner.admin_url()).await.unwrap();
        admin
            .execute_unprepared(&format!("DROP DATABASE \"{resource}\" WITH (FORCE)"))
            .await
            .unwrap();
        admin.close().await.unwrap();
    };

    // A handle from an earlier life of the name, whose database is already gone.
    let stale = other.create_shared_database(&resource).await;
    drop_raw().await;

    // A build interrupted after its reservation, before the database is committed: the
    // reservation stays and the database is absent (as if the build died before CREATE).
    let interrupted = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
        owner.ensure_schema_template(spec, |_| async {
            panic!("interrupted build");
        }),
    ))
    .await;
    assert!(interrupted.is_err());
    drop_raw().await;

    // The stale handle's cleanup finds the name gone and must not void the reservation.
    stale.cleanup().await;
    // A plain create must not take the reserved name either.
    let takeover = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
        other.create_shared_database(&resource),
    ))
    .await;
    let reason = takeover
        .err()
        .and_then(|panic| panic.downcast::<String>().ok())
        .expect("a plain create of a reserved name must panic");
    assert!(reason.contains("in-progress"), "{reason}");
    assert!(!database_exists(owner.admin_url(), &resource).await);

    // The owner's retry still finishes its build.
    owner.ensure_schema_template(spec, |_| async {}).await;
    assert!(database_exists(owner.admin_url(), &resource).await);
    owner.drop_shared_database(&resource).await;
}

#[tokio::test]
async fn another_suite_cannot_drop_a_fixture_template() {
    use aster_forge_test::fixture::SchemaFixtureSpec;
    let owner =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-drop-owner")).await;
    let other =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-drop-other")).await;
    let resource = unique_database_name("owned_template");
    let fixture = format!("owned-template-{}", std::process::id());
    owner
        .ensure_schema_template(
            SchemaFixtureSpec {
                fixture: &fixture,
                resource: &resource,
                fingerprint: "schema-v1",
                producer_version: "producer-v1",
            },
            |_| async {},
        )
        .await;
    let before = database_oid(owner.admin_url(), &resource).await;

    let refused = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
        other.drop_shared_database(&resource),
    ))
    .await;
    let reason = refused
        .err()
        .and_then(|panic| panic.downcast::<String>().ok())
        .expect("another suite's drop must panic");
    assert!(reason.contains("another suite"), "{reason}");
    assert_eq!(database_oid(owner.admin_url(), &resource).await, before);

    // The owning suite still drops its own template.
    owner.drop_shared_database(&resource).await;
    assert!(!database_exists(owner.admin_url(), &resource).await);
}

#[tokio::test]
async fn a_clone_waits_for_a_brief_session_on_its_template() {
    use aster_forge_test::fixture::SchemaFixtureSpec;
    let container =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-busy-template")).await;
    let template = unique_database_name("busy_template");
    container
        .ensure_schema_template(
            SchemaFixtureSpec {
                fixture: &format!("busy-template-{}", std::process::id()),
                resource: &template,
                fingerprint: "schema-v1",
                producer_version: "producer-v1",
            },
            |_| async {},
        )
        .await;
    // Another session (like a concurrent fixture probe) holds the template until the first
    // clone attempt has been running longer than the five seconds PostgreSQL itself waits
    // before refusing the copy, so that attempt fails and only Forge's retry can succeed.
    let probe_url = container
        .admin_url()
        .rsplit_once('/')
        .map(|(base, _)| format!("{base}/{template}"))
        .unwrap();
    let probe = sea_orm::Database::connect(&probe_url).await.unwrap();
    probe.execute_unprepared("SELECT 1").await.unwrap();
    let clone_name = unique_database_name("busy_clone");
    let admin_url = container.admin_url().to_owned();
    let watched = clone_name.clone();
    let release = tokio::spawn(async move {
        let admin = sea_orm::Database::connect(&admin_url).await.unwrap();
        let started = format!(
            "SELECT 1 FROM pg_stat_activity WHERE state = 'active' \
             AND query LIKE 'CREATE DATABASE%{watched}%'"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_mins(1);
        loop {
            let running = admin
                .query_one_raw(Statement::from_string(DbBackend::Postgres, started.clone()))
                .await
                .unwrap();
            if running.is_some() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the clone never started"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        admin.close().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        probe.close().await.unwrap();
    });

    let clone = container
        .create_database_from_template(&clone_name, &template)
        .await;
    release.await.unwrap();
    clone.cleanup().await;
    container.drop_shared_database(&template).await;
}

#[tokio::test]
async fn per_test_database_cannot_take_over_a_fixture_name() {
    use aster_forge_test::fixture::SchemaFixtureSpec;
    let owner =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-reserved-owner")).await;
    let other =
        PostgresTestContainer::start(&TestContainerSuite::new("forge-test-reserved-other")).await;
    let resource = unique_database_name("reserved");
    let fixture = format!("reserved-template-{}", std::process::id());
    owner
        .ensure_schema_template(
            SchemaFixtureSpec {
                fixture: &fixture,
                resource: &resource,
                fingerprint: "schema-v1",
                producer_version: "producer-v1",
            },
            |_| async {},
        )
        .await;
    let before = database_oid(owner.admin_url(), &resource).await;

    let takeover = std::panic::AssertUnwindSafe(other.create_database(&resource));
    let Err(refusal) = futures::FutureExt::catch_unwind(takeover).await else {
        panic!("a per-test database must not take a fixture's name");
    };
    let message = refusal
        .downcast_ref::<String>()
        .map(String::as_str)
        .unwrap_or_default();
    assert!(
        message.contains("is owned by fixture"),
        "unexpected refusal: {message}"
    );
    assert_eq!(database_oid(owner.admin_url(), &resource).await, before);
    owner.drop_shared_database(&resource).await;
}
