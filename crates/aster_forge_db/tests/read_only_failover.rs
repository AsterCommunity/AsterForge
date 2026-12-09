//! A pool whose server turns read-only, the old primary after a failover, closes its idle
//! connections to it instead of handing them out, and writes again once the server accepts
//! writes (#467). Each backend runs on a server of its own (`disposable_container`, labelled like
//! every test container): the test changes server-wide settings, which a suite's shared server
//! must never see.

#![cfg(feature = "database-container-tests")]

use std::time::{Duration, Instant};

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::{Database, DatabaseConfig, DatabaseErrorKind, DbError, DbHandles};
use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;
use aster_forge_test::reap::reap_orphaned_containers;
use aster_forge_test::suite::TestContainerSuite;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement};
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};

fn suite() -> TestContainerSuite {
    TestContainerSuite::new("asterforge-db-read-only-failover")
}

const TABLE: &str = "CREATE TABLE rows_written (id INTEGER PRIMARY KEY)";

/// How the test reaches into one backend.
struct Server {
    backend: DatabaseBackend,
    /// The database URL the pool and the admin session use.
    url: String,
    _container: ContainerAsync<GenericImage>,
}

impl Server {
    async fn postgres() -> Self {
        let suite = suite();
        reap_orphaned_containers(&suite).await;
        let image = GenericImage::new("postgres", "16")
            .with_exposed_port(5432.tcp())
            .with_wait_for(WaitFor::message_on_stderr(
                "database system is ready to accept connections",
            ));
        let container = suite
            .disposable_container(image, "postgres")
            .with_env_var("POSTGRES_PASSWORD", "postgres")
            .start()
            .await
            .expect("a throwaway PostgreSQL server");
        let port = container
            .get_host_port_ipv4(5432.tcp())
            .await
            .expect("port");
        Self {
            backend: DatabaseBackend::Postgres,
            url: format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres"),
            _container: container,
        }
    }

    async fn mysql() -> Self {
        let suite = suite();
        reap_orphaned_containers(&suite).await;
        let image = GenericImage::new("mysql", "8.4")
            .with_exposed_port(3306.tcp())
            .with_wait_for(WaitFor::message_on_stderr(
                "port: 3306  MySQL Community Server",
            ));
        let container = suite
            .disposable_container(image, "mysql")
            .with_env_var("MYSQL_ROOT_PASSWORD", "rootpass")
            .with_env_var("MYSQL_DATABASE", "failover")
            .start()
            .await
            .expect("a throwaway MySQL server");
        let port = container
            .get_host_port_ipv4(3306.tcp())
            .await
            .expect("port");
        Self {
            backend: DatabaseBackend::MySql,
            url: format!("mysql://root:rootpass@127.0.0.1:{port}/failover"),
            _container: container,
        }
    }

    /// A session of its own, outside the pool under test, once the server takes connections
    /// (the `PostgreSQL` image restarts once after its first message).
    async fn admin(&self) -> DatabaseConnection {
        let deadline = Instant::now() + Duration::from_mins(1);
        loop {
            match Box::pin(sea_orm::Database::connect(&self.url)).await {
                Ok(db) if db.execute_sql("SELECT 1").await.is_ok() => return db,
                _ if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Ok(_) => panic!("the server takes no statement"),
                Err(error) => panic!("the server takes no connection: {error}"),
            }
        }
    }

    /// Turns the whole server read-only or writable, as a failover does to the old primary, and
    /// returns once a new session sees it.
    async fn set_read_only(&self, admin: &DatabaseConnection, read_only: bool) {
        let statements: &[&str] = match (self.backend, read_only) {
            (DatabaseBackend::Postgres, true) => &[
                "ALTER SYSTEM SET default_transaction_read_only = on",
                "SELECT pg_reload_conf()",
            ],
            (DatabaseBackend::Postgres, false) => &[
                "ALTER SYSTEM RESET default_transaction_read_only",
                "SELECT pg_reload_conf()",
            ],
            // `super_read_only` refuses the root account's writes too, and sets `read_only`.
            (_, true) => &["SET GLOBAL super_read_only = ON"],
            (_, false) => &[
                "SET GLOBAL super_read_only = OFF",
                "SET GLOBAL read_only = OFF",
            ],
        };
        for sql in statements {
            admin
                .execute_unprepared_sql(sql, None)
                .await
                .unwrap_or_else(|error| panic!("{sql}: {error}"));
        }
        let probe = match self.backend {
            DatabaseBackend::Postgres => {
                // `boolean` casts to `integer`, not to `bigint`.
                "SELECT CAST(CAST(current_setting('transaction_read_only') = 'on' AS INTEGER) AS BIGINT)"
            }
            _ => "SELECT CAST(@@global.read_only AS SIGNED)",
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let fresh = Box::pin(sea_orm::Database::connect(&self.url))
                .await
                .expect("connect");
            let seen = scalar(&fresh, probe).await.expect("read the setting") == 1;
            fresh.close().await.expect("close");
            if seen == read_only {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the server never became read_only={read_only}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// The server's id of the session that runs a statement on `db`.
    async fn session(&self, db: &DatabaseConnection) -> i64 {
        let sql = match self.backend {
            DatabaseBackend::Postgres => "SELECT CAST(pg_backend_pid() AS BIGINT)",
            _ => "SELECT CAST(CONNECTION_ID() AS SIGNED)",
        };
        scalar(db, sql).await.expect("the session id")
    }
}

async fn scalar(db: &DatabaseConnection, sql: &str) -> Result<i64, DbErr> {
    db.query_one_raw(Statement::from_string(db.get_database_backend(), sql))
        .await?
        .ok_or_else(|| DbErr::Custom("no row".to_owned()))?
        .try_get_by_index::<i64>(0)
}

/// A Forge pool of one connection, as a product opens it.
async fn pool(server: &Server) -> DbHandles {
    let config = DatabaseConfig {
        pool_size: 1,
        ..DatabaseConfig::new(&server.url)
    };
    Box::pin(Database::connect(&config).open())
        .await
        .expect("open the pool")
}

async fn insert(db: &DatabaseConnection, id: i64) -> Result<(), DbError> {
    db.execute_sql(&format!("INSERT INTO rows_written VALUES ({id})"))
        .await
        .map(|_| ())
        .map_err(DbError::from)
}

async fn failover(server: Server) {
    let admin = server.admin().await;
    admin.execute_sql(TABLE).await.expect("create the table");
    let handles = pool(&server).await;
    let db = handles.writer();
    let logs = CapturedLogs::new();

    logs.capture_future(async {
        // Writable: the pool keeps handing out its one connection.
        let writable = server.session(db).await;
        assert_eq!(
            server.session(db).await,
            writable,
            "an idle connection is reused"
        );
        insert(db, 1).await.expect("a write");

        server.set_read_only(&admin, true).await;
        // A `PostgreSQL` session applies a reloaded setting after its next statement.
        db.execute_sql("SELECT 1").await.expect("a read");
        let first = server.session(db).await;
        assert_ne!(
            first, writable,
            "the connection to the read-only server is closed"
        );
        let second = server.session(db).await;
        assert_ne!(
            second, first,
            "every idle connection to it is closed, none reused"
        );
        let refused = insert(db, 2).await.expect_err("the server refuses writes");
        assert_eq!(
            refused.database_error_kind(),
            Some(DatabaseErrorKind::ReadOnly),
            "{refused:?}"
        );

        // The host name reaches a writable server again: the pool writes, with no restart.
        server.set_read_only(&admin, false).await;
        db.execute_sql("SELECT 1").await.expect("a read");
        insert(db, 3).await.expect("the pool writes again");
        let recovered = server.session(db).await;
        assert_eq!(
            server.session(db).await,
            recovered,
            "connections are reused again"
        );
    })
    .await;

    let levels: Vec<Level> = logs
        .events()
        .into_iter()
        .filter(|event| event.message.starts_with("database server "))
        .map(|event| event.level)
        .filter(|level| matches!(level, Level::Warn | Level::Info))
        .collect();
    assert_eq!(levels, [Level::Warn, Level::Info], "{}", logs.text());

    handles.close().await.expect("close the pool");
    admin.close().await.expect("close the admin session");
}

#[tokio::test]
async fn postgres_a_pool_leaves_a_read_only_server() {
    Box::pin(failover(Server::postgres().await)).await;
}

#[tokio::test]
async fn mysql_a_pool_leaves_a_read_only_server() {
    Box::pin(failover(Server::mysql().await)).await;
}
