//! A pool whose server turns read-only, the old primary after a failover, replaces its
//! connections to it, at most one per interval, and lands on the new primary once the host name
//! points there (#467). The pool connects through a forwarder the test switches from one server
//! to another, as DNS moves a name; each server is a container of its own
//! (`disposable_container`, labelled like every test container), since the test changes
//! server-wide settings, which a suite's shared server must never see.

#![cfg(feature = "database-container-tests")]
#![expect(
    clippy::arithmetic_side_effects,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::{DatabaseConfig, DatabaseErrorKind, DbError, DbHandles};
use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;
use aster_forge_test::reap::reap_orphaned_containers;
use aster_forge_test::suite::TestContainerSuite;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement};
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};
use tokio::net::{TcpListener, TcpStream};

/// `aster_forge_db`'s private `connection::writable::REPLACE_INTERVAL`: the least time between
/// two connections a pool closes because their server refuses writes.
const REPLACE_INTERVAL: Duration = Duration::from_secs(2);

fn suite() -> TestContainerSuite {
    TestContainerSuite::new("asterforge-db-read-only-failover")
}

const TABLE: &str = "CREATE TABLE rows_written (id INTEGER PRIMARY KEY)";

/// How the test reaches into one server.
struct Server {
    backend: DatabaseBackend,
    /// The port its container publishes.
    port: u16,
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
            port,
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
            port,
            _container: container,
        }
    }

    /// The URL of this server's test database on `port`: its own, or a forwarder's.
    fn url_at(&self, port: u16) -> String {
        match self.backend {
            DatabaseBackend::Postgres => {
                format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres")
            }
            _ => format!("mysql://root:rootpass@127.0.0.1:{port}/failover"),
        }
    }

    /// A session of its own, outside the pool under test, once the server takes connections
    /// (the images restart once after their first ready message).
    async fn admin(&self) -> DatabaseConnection {
        let url = self.url_at(self.port);
        let deadline = Instant::now() + Duration::from_mins(1);
        loop {
            match Box::pin(sea_orm::Database::connect(&url)).await {
                Ok(db) if db.execute_sql("SELECT 1").await.is_ok() => return db,
                _ if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Ok(_) => panic!("the server takes no statement"),
                Err(error) => panic!("the server takes no connection: {error}"),
            }
        }
    }

    /// Turns the whole server read-only, as a failover does to the old primary, and returns
    /// once a new session sees it.
    async fn turn_read_only(&self, admin: &DatabaseConnection) {
        let statements: &[&str] = match self.backend {
            DatabaseBackend::Postgres => &[
                "ALTER SYSTEM SET default_transaction_read_only = on",
                "SELECT pg_reload_conf()",
            ],
            // `super_read_only` refuses the root account's writes too, and sets `read_only`.
            _ => &["SET GLOBAL super_read_only = ON"],
        };
        for sql in statements {
            admin
                .execute_unprepared_sql(sql, None)
                .await
                .unwrap_or_else(|error| panic!("{sql}: {error}"));
        }
        let probe = match self.backend {
            // `boolean` casts to `integer`, not to `bigint`.
            DatabaseBackend::Postgres => {
                "SELECT CAST(CAST(current_setting('transaction_read_only') = 'on' AS INTEGER) AS BIGINT)"
            }
            _ => "SELECT CAST(@@global.read_only AS SIGNED)",
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let fresh = Box::pin(sea_orm::Database::connect(self.url_at(self.port)))
                .await
                .expect("connect");
            let seen = scalar(&fresh, probe).await.expect("read the setting") == 1;
            fresh.close().await.expect("close");
            if seen {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the server never became read-only"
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

/// A TCP forwarder on a local port, standing in for a host name: each new connection goes to the
/// server it points at then, and connections it already made stay where they are.
struct Forwarder {
    port: u16,
    upstream: Arc<Mutex<u16>>,
    task: tokio::task::JoinHandle<()>,
}

impl Forwarder {
    async fn start(upstream: u16) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("a local port");
        let port = listener.local_addr().expect("the local port").port();
        let upstream = Arc::new(Mutex::new(upstream));
        let target = Arc::clone(&upstream);
        let task = tokio::spawn(async move {
            while let Ok((mut inbound, _)) = listener.accept().await {
                let port = *target.lock().unwrap_or_else(PoisonError::into_inner);
                tokio::spawn(async move {
                    if let Ok(mut outbound) = TcpStream::connect(("127.0.0.1", port)).await {
                        let _ignored =
                            tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    }
                });
            }
        });
        Self {
            port,
            upstream,
            task,
        }
    }

    /// Points new connections at `upstream`, as a failover moves the host name.
    fn point_at(&self, upstream: u16) {
        *self.upstream.lock().unwrap_or_else(PoisonError::into_inner) = upstream;
    }
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn scalar(db: &DatabaseConnection, sql: &str) -> Result<i64, DbErr> {
    db.query_one_raw(Statement::from_string(db.get_database_backend(), sql))
        .await?
        .ok_or_else(|| DbErr::Custom("no row".to_owned()))?
        .try_get_by_index::<i64>(0)
}

/// A Forge pool of one connection to `url`, as a product opens it.
async fn pool(url: &str) -> DbHandles {
    let config = DatabaseConfig {
        url: url.into(),
        pool_size: 1,
        retry_count: aster_forge_db::DEFAULT_RETRY_COUNT,
    };
    Box::pin(config.opener().open())
        .await
        .expect("open the pool")
        .attach_reader()
        .await
        .expect("attach the reader")
}

async fn insert(db: &DatabaseConnection, id: i64) -> Result<(), DbError> {
    db.execute_sql(&format!("INSERT INTO rows_written VALUES ({id})"))
        .await
        .map(|_| ())
        .map_err(DbError::from)
}

fn assert_read_only(error: &DbError) {
    assert_eq!(
        error.database_error_kind(),
        Some(DatabaseErrorKind::ReadOnly),
        "{error:?}"
    );
}

/// `old` is the primary, then turns read-only while the name moves to `new`.
async fn failover(old: Server, new: Server) {
    let old_admin = old.admin().await;
    let new_admin = new.admin().await;
    for admin in [&old_admin, &new_admin] {
        admin.execute_sql(TABLE).await.expect("create the table");
    }
    let name = Forwarder::start(old.port).await;
    let handles = pool(&old.url_at(name.port)).await;
    let db = handles.writer();
    let logs = CapturedLogs::new();

    logs.capture_future(async {
        // Writable: the pool keeps handing out its one connection.
        let writable = old.session(db).await;
        assert_eq!(
            old.session(db).await,
            writable,
            "an idle connection is reused"
        );
        insert(db, 1).await.expect("a write");

        // Read-only: the first refusal replaces the connection at once, with no statement in
        // between (`PostgreSQL` applies a reloaded setting before the next command it reads).
        old.turn_read_only(&old_admin).await;
        let replaced = old.session(db).await;
        assert_ne!(
            replaced, writable,
            "the connection to the read-only server is closed"
        );
        // Inside the interval the pool keeps its connection: reads work, writes fail as before.
        for _ in 0..5 {
            assert_eq!(
                old.session(db).await,
                replaced,
                "one connection replaced per interval, not one per acquire"
            );
        }
        assert_read_only(&insert(db, 2).await.expect_err("the server refuses writes"));
        assert_eq!(
            old.session(db).await,
            replaced,
            "a refused write keeps it too"
        );

        // One interval later, one more is replaced, and the next acquire keeps that one.
        tokio::time::sleep(REPLACE_INTERVAL + Duration::from_millis(200)).await;
        let next = old.session(db).await;
        assert_ne!(next, replaced, "replaced again after the interval");
        assert_eq!(old.session(db).await, next);

        // The name moves to the new primary: within an interval the pool's next replacement
        // lands there, and the pool writes, with no restart.
        name.point_at(new.port);
        let deadline = Instant::now() + REPLACE_INTERVAL * 2;
        loop {
            match insert(db, 3).await {
                Ok(()) => break,
                Err(error) => {
                    assert_read_only(&error);
                    assert!(
                        Instant::now() < deadline,
                        "the pool never reached the new primary"
                    );
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
        assert_eq!(
            scalar(&new_admin, "SELECT COUNT(*) FROM rows_written WHERE id = 3")
                .await
                .expect("count"),
            1,
            "the write landed on the new primary"
        );
        let recovered = new.session(db).await;
        assert_eq!(
            new.session(db).await,
            recovered,
            "connections are reused again"
        );
        insert(db, 4).await.expect("the pool keeps writing");
    })
    .await;

    let notable: Vec<_> = logs
        .events()
        .into_iter()
        .filter(|event| event.message.starts_with("database server "))
        .filter(|event| matches!(event.level, Level::Warn | Level::Info))
        .map(|event| (event.level, event.field("role").map(str::to_owned)))
        .collect();
    let writer = Some("writer".to_owned());
    assert_eq!(
        notable,
        [(Level::Warn, writer.clone()), (Level::Info, writer)],
        "{}",
        logs.text()
    );

    handles.close().await.expect("close the pool");
    old_admin
        .close()
        .await
        .expect("close the old admin session");
    new_admin
        .close()
        .await
        .expect("close the new admin session");
}

#[tokio::test]
async fn postgres_a_pool_follows_the_name_to_the_new_primary() {
    let (old, new) = tokio::join!(Server::postgres(), Server::postgres());
    Box::pin(failover(old, new)).await;
}

#[tokio::test]
async fn mysql_a_pool_follows_the_name_to_the_new_primary() {
    let (old, new) = tokio::join!(Server::mysql(), Server::mysql());
    Box::pin(failover(old, new)).await;
}
