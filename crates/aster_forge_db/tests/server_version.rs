//! `DatabaseOpen::open` refuses a `MySQL` server older than 8.0.19, opens one at 8.0.19, refuses
//! `MariaDB` that hides its `-MariaDB` suffix (#536), refuses `TiDB` (#863), and refuses a server
//! whose binary log is statement-based (#799), each on a real server. `check_server` gives the
//! same answer on a connection the test opened itself, and passes `PostgreSQL` and `SQLite`
//! connections (#866). The test changes nothing on any server, so all are reusable containers of
//! this suite.

#![cfg(feature = "database-container-tests")]
#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use std::time::{Duration, Instant};

use aster_forge_db::UnsupportedServer;
use aster_forge_db::{
    DatabaseConfig, DbOpenError, DbOpenErrorKind, ExecuteSql as _, ServerProblem, ServerVersion,
    check_server,
};
use aster_forge_test::postgres::PostgresTestContainer;
use aster_forge_test::reap::reap_orphaned_containers;
use aster_forge_test::suite::TestContainerSuite;
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};

fn suite() -> TestContainerSuite {
    TestContainerSuite::new("asterforge-db-server-version")
}

/// A single-session pool to `url` that the test opens itself, as an offline tool does: no
/// `DatabaseOpen::open`, so no server check ran on it.
async fn own_connection(url: &str) -> sea_orm::DatabaseConnection {
    let mut options = sea_orm::ConnectOptions::new(url);
    options.max_connections(1);
    Box::pin(sea_orm::Database::connect(options))
        .await
        .expect("a connection")
}

/// `check_server`'s refusal on a connection of the test's own, which must be the one `open`
/// returns for the same URL.
async fn refusal(url: &str) -> ServerProblem {
    let db = own_connection(url).await;
    let checked = check_server(&db).await;
    db.close().await.expect("close");
    let Err(DbOpenError::Server(problem)) = checked else {
        panic!("check_server refuses the server: {checked:?}");
    };
    let refused = Box::pin(config(url).opener().open())
        .await
        .expect_err("open refuses what check_server refuses");
    assert!(
        matches!(&refused, DbOpenError::Server(opened) if *opened == problem),
        "open answers as check_server ({problem:?}): {refused:?}"
    );
    assert_eq!(refused.kind(), DbOpenErrorKind::UnsupportedServer);
    problem
}

fn config(url: &str) -> DatabaseConfig {
    DatabaseConfig {
        url: url.into(),
        pool_size: aster_forge_db::DatabaseConfigInput::default().pool_size,
        retry_count: aster_forge_db::DEFAULT_RETRY_COUNT,
    }
}

/// A `MySQL` server of `tag`, and the URL of its `mysql` database.
async fn mysql(tag: &str) -> (ContainerAsync<GenericImage>, String) {
    let suite = suite();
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
async fn mysql_below_the_minimum_is_refused() {
    let (_container, url) = mysql("8.0.18").await;
    let problem = refusal(&url).await;
    assert_eq!(
        problem,
        ServerProblem::TooOld {
            found: ServerVersion::new(8, 0, 18),
            minimum: ServerVersion::new(8, 0, 19),
        }
    );
}

#[tokio::test]
async fn mysql_at_the_minimum_is_accepted() {
    let (_container, url) = mysql("8.0.19").await;
    let db = own_connection(&url).await;
    let checked = check_server(&db).await;
    db.close().await.expect("close");
    assert!(
        checked.is_ok(),
        "check_server accepts MySQL 8.0.19: {checked:?}"
    );
    let handles = Box::pin(config(&url).opener().open())
        .await
        .expect("MySQL 8.0.19 opens");
    handles
        .writer()
        .execute_sql("SELECT 1")
        .await
        .expect("a statement");
    handles.close().await.expect("close");
}

/// `PostgreSQL` has no minimum written down yet: `check_server` passes its connection.
#[tokio::test]
async fn a_postgres_connection_is_accepted() {
    let container = PostgresTestContainer::start(&suite()).await;
    let db = own_connection(container.admin_url()).await;
    let checked = check_server(&db).await;
    db.close().await.expect("close");
    assert!(
        checked.is_ok(),
        "check_server accepts PostgreSQL: {checked:?}"
    );
}

/// `SQLite` is the bundled library: `check_server` passes its connection.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_sqlite_connection_is_accepted() {
    let db = own_connection("sqlite::memory:").await;
    let checked = check_server(&db).await;
    db.close().await.expect("close");
    assert!(checked.is_ok(), "check_server accepts SQLite: {checked:?}");
}

/// `MariaDB` 11.4 started with `--version=11.4.2`: `VERSION()` has no `-MariaDB` suffix and its
/// numbers pass the `MySQL` minimum, and it is refused all the same.
#[tokio::test]
async fn mariadb_without_its_suffix_is_refused() {
    let suite = suite();
    reap_orphaned_containers(&suite).await;
    let image = GenericImage::new("mariadb", "11.4")
        .with_exposed_port(3306.tcp())
        .with_wait_for(WaitFor::message_on_stderr("ready for connections"));
    let container = suite
        .reusable_container(image, "mariadb-11.4")
        .with_env_var("MARIADB_ROOT_PASSWORD", "rootpass")
        .with_cmd(["--version=11.4.2"])
        .start()
        .await
        .unwrap_or_else(|error| panic!("a MariaDB server: {error}"));
    let port = container
        .get_host_port_ipv4(3306.tcp())
        .await
        .expect("port");
    let url = format!("mysql://root:rootpass@127.0.0.1:{port}/mysql");
    wait_for_statements(&url).await;
    let problem = refusal(&url).await;
    assert_eq!(
        problem,
        ServerProblem::Unsupported {
            server: UnsupportedServer::MariaDb,
            minimum: ServerVersion::new(8, 0, 19),
        }
    );
}

/// `TiDB` 8.5 (`VERSION()` is `8.0.11-TiDB-v8.5.3`, and it has no `@@log_bin`) is refused as
/// `TiDB`, not as an old `MySQL` or a failed query.
#[tokio::test]
async fn tidb_is_refused() {
    let suite = suite();
    reap_orphaned_containers(&suite).await;
    let image = GenericImage::new("pingcap/tidb", "v8.5.3")
        .with_exposed_port(4000.tcp())
        .with_wait_for(WaitFor::message_on_stdout(
            "server is running MySQL protocol",
        ));
    let container = suite
        .reusable_container(image, "tidb-v8.5.3")
        .start()
        .await
        .unwrap_or_else(|error| panic!("a TiDB server: {error}"));
    let port = container
        .get_host_port_ipv4(4000.tcp())
        .await
        .expect("port");
    let url = format!("mysql://root@127.0.0.1:{port}/mysql");
    wait_for_statements(&url).await;
    let problem = refusal(&url).await;
    assert_eq!(
        problem,
        ServerProblem::Unsupported {
            server: UnsupportedServer::TiDb,
            minimum: ServerVersion::new(8, 0, 19),
        }
    );
}

/// `MySQL` 8.4 started with `--binlog-format=STATEMENT` (binary logging is on by default): it
/// would refuse every write of Forge's `READ COMMITTED` transactions, so it is refused (#799).
#[tokio::test]
async fn a_statement_binary_log_is_refused() {
    let suite = suite();
    reap_orphaned_containers(&suite).await;
    let image = GenericImage::new("mysql", "8.4")
        .with_exposed_port(3306.tcp())
        .with_wait_for(WaitFor::message_on_stderr(
            "port: 3306  MySQL Community Server",
        ));
    let container = suite
        .reusable_container(image, "mysql-8.4-statement-binlog")
        .with_env_var("MYSQL_ROOT_PASSWORD", "rootpass")
        .with_cmd(["--binlog-format=STATEMENT"])
        .start()
        .await
        .expect("a MySQL server logging statements");
    let port = container
        .get_host_port_ipv4(3306.tcp())
        .await
        .expect("port");
    let url = format!("mysql://root:rootpass@127.0.0.1:{port}/mysql");
    wait_for_statements(&url).await;
    let problem = refusal(&url).await;
    assert_eq!(problem, ServerProblem::StatementBinlog);
}
