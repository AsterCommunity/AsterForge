//! `Database::open` refuses a `MySQL` server older than 8.0.19 and opens one at 8.0.19 (#536),
//! each on a real server of that version. The test changes nothing on either server, so both are
//! reusable containers of this suite.

#![cfg(feature = "database-container-tests")]

use std::time::{Duration, Instant};

use aster_forge_db::{Database, DatabaseConfig, DbError, ExecuteSql as _, ServerVersion};
use aster_forge_test::reap::reap_orphaned_containers;
use aster_forge_test::suite::TestContainerSuite;
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};

/// A `MySQL` server of `tag`, and the URL of its `mysql` database.
async fn mysql(tag: &str) -> (ContainerAsync<GenericImage>, String) {
    let suite = TestContainerSuite::new("asterforge-db-server-version");
    reap_orphaned_containers(&suite).await;
    let image = GenericImage::new("mysql", tag)
        .with_exposed_port(3306.tcp())
        .with_wait_for(WaitFor::message_on_stderr(
            "port: 3306  MySQL Community Server",
        ));
    let container = suite
        .reusable_container(image, &format!("mysql-{tag}"))
        .with_env_var("MYSQL_ROOT_PASSWORD", "rootpass")
        // MySQL publishes these old releases for amd64 only; an arm64 host runs them emulated.
        .with_platform("linux/amd64")
        // As `mysql`, the entrypoint skips `gosu`, whose old Go runtime fails under emulation.
        .with_user("mysql")
        .start()
        .await
        .unwrap_or_else(|error| panic!("a MySQL {tag} server: {error}"));
    let port = container
        .get_host_port_ipv4(3306.tcp())
        .await
        .expect("port");
    let url = format!("mysql://root:rootpass@127.0.0.1:{port}/mysql");
    wait_for_statements(&url).await;
    (container, url)
}

/// The image logs its ready line once for the temporary server it initializes with, then
/// restarts: wait until the real server runs a statement.
async fn wait_for_statements(url: &str) {
    let deadline = Instant::now() + Duration::from_mins(2);
    loop {
        if let Ok(db) = Box::pin(sea_orm::Database::connect(url)).await {
            let ran = db.execute_sql("SELECT 1").await.is_ok();
            let _closed = db.close().await;
            if ran {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "the server never ran a statement"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test]
async fn mysql_below_the_minimum_is_refused_at_open() {
    let (_container, url) = mysql("8.0.18").await;
    let refused = Box::pin(Database::connect(&DatabaseConfig::new(&url)).open())
        .await
        .expect_err("MySQL 8.0.18 is refused");
    assert!(
        matches!(
            refused,
            DbError::ServerTooOld { found, minimum }
                if found == ServerVersion::new(8, 0, 18) && minimum == ServerVersion::new(8, 0, 19)
        ),
        "{refused:?}"
    );
    assert!(!refused.is_retryable());
}

#[tokio::test]
async fn mysql_at_the_minimum_opens() {
    let (_container, url) = mysql("8.0.19").await;
    let handles = Box::pin(Database::connect(&DatabaseConfig::new(&url)).open())
        .await
        .expect("MySQL 8.0.19 opens");
    handles
        .writer()
        .execute_sql("SELECT 1")
        .await
        .expect("a statement");
    handles.close().await.expect("close");
}
