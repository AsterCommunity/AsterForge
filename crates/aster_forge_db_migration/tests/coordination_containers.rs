//! Migration-lock coordination contracts against real `MySQL` and Postgres containers:
//! same-namespace serialization, release on callback error, timeout behavior, the lock-wait
//! events (on `SQLite` too), and idempotent index helpers.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
use aster_forge_db::ExecuteSql as _;
use std::io::{Read as _, Write as _};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use aster_forge_db_migration::{
    MigrationLockError, MigrationLockOptions, drop_index_if_exists, rename_mysql_index_if_exists,
    with_migration_lock,
};
use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;
use aster_forge_test::mysql::MysqlTestContainer;
use aster_forge_test::postgres::PostgresTestContainer;
use aster_forge_test::suite::TestContainerSuite;
use sea_orm_migration::sea_orm::{
    ConnectionTrait, Database, DatabaseConnection, DbBackend, DbErr, Statement,
};
use tokio::sync::{Barrier, Notify};

/// The callback's own error, which only the never-log accessor returns.
fn callback_error(error: &MigrationLockError) -> String {
    let MigrationLockError::Migration(driver) = error else {
        panic!("expected the callback error, got {error:?}");
    };
    assert_eq!(error.to_string(), "the migration failed");
    driver.driver().to_string()
}

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("aster-forge-db-migration"))
}

fn unique_database_name(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

fn update_max(max_active: &AtomicUsize, active: usize) {
    let mut current = max_active.load(Ordering::SeqCst);
    while active > current {
        match max_active.compare_exchange(current, active, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return,
            Err(observed) => current = observed,
        }
    }
}

async fn assert_same_namespace_serializes(database: &DatabaseConnection, namespace: &str) {
    let start = Arc::new(Barrier::new(3));
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicUsize::new(0));
    let options = MigrationLockOptions::new(namespace).with_lock_timeout_seconds(10);

    let spawn_runner = || {
        let database = database.clone();
        let start = start.clone();
        let active = active.clone();
        let max_active = max_active.clone();
        let completed = completed.clone();
        let options = options.clone();
        tokio::spawn(async move {
            start.wait().await;
            with_migration_lock(&database, &options, |_connection| {
                Box::pin(async move {
                    let now_active = active.fetch_add(1, Ordering::SeqCst) + 1;
                    update_max(&max_active, now_active);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    completed.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            })
            .await
        })
    };

    let first = spawn_runner();
    let second = spawn_runner();
    start.wait().await;
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();

    assert_eq!(completed.load(Ordering::SeqCst), 2);
    assert_eq!(max_active.load(Ordering::SeqCst), 1);
}

async fn assert_callback_error_releases_lock(database: &DatabaseConnection, namespace: &str) {
    let options = MigrationLockOptions::new(namespace).with_lock_timeout_seconds(2);
    let error = with_migration_lock(database, &options, |_connection| {
        Box::pin(async { Err::<(), _>(DbErr::Custom("expected migration error".to_string())) })
    })
    .await
    .unwrap_err();
    assert_eq!(
        callback_error(&error),
        "Custom Error: expected migration error"
    );

    with_migration_lock(database, &options, |connection| {
        Box::pin(async move {
            connection
                .execute_sql("CREATE TABLE migration_lock_released (id INTEGER PRIMARY KEY)")
                .await?;
            Ok(())
        })
    })
    .await
    .unwrap();
}

async fn assert_different_namespaces_can_overlap(
    database: &DatabaseConnection,
    first_namespace: &str,
    second_namespace: &str,
) {
    let entered = Arc::new(Barrier::new(2));
    let spawn_runner = |namespace: String| {
        let database = database.clone();
        let entered = entered.clone();
        tokio::spawn(async move {
            let options = MigrationLockOptions::new(namespace).with_lock_timeout_seconds(5);
            with_migration_lock(&database, &options, |_connection| {
                Box::pin(async move {
                    entered.wait().await;
                    Ok(())
                })
            })
            .await
        })
    };

    let first = spawn_runner(first_namespace.to_string());
    let second = spawn_runner(second_namespace.to_string());
    tokio::time::timeout(Duration::from_secs(5), async {
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
    })
    .await
    .expect("different migration lock namespaces should not block each other");
}

/// A start that finds the lock held by another instance says so once, at INFO, however long it
/// waits (`PostgreSQL` tries every 25 ms), then logs the wait at DEBUG when it takes the lock.
/// `holder` and `waiter` are two pools on one database, as two instances would have.
async fn assert_lock_wait_is_announced_once(
    holder: &DatabaseConnection,
    waiter: &DatabaseConnection,
    namespace: &str,
) {
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Notify::new());
    let options = MigrationLockOptions::new(namespace).with_lock_timeout_seconds(10);
    let holder_database = holder.clone();
    let holder_options = options.clone();
    let holder_entered = entered.clone();
    let holder_release = release.clone();
    let holder = tokio::spawn(async move {
        with_migration_lock(&holder_database, &holder_options, |_connection| {
            Box::pin(async move {
                holder_entered.wait().await;
                holder_release.notified().await;
                Ok(())
            })
        })
        .await
    });
    entered.wait().await;

    let logs = CapturedLogs::new();
    let waiting =
        "waiting for the migration lock held by another instance or another writer in this process";
    let announced = || logs.events().iter().any(|event| event.message == waiting);
    let release_once_announced = async {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !announced() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the waiter announces the wait");
        // Several more tries find the lock held while it stays announced once.
        tokio::time::sleep(Duration::from_millis(200)).await;
        release.notify_one();
    };
    let (migrated, ()) = logs
        .capture_future(async {
            tokio::join!(
                with_migration_lock(waiter, &options, |_connection| Box::pin(async { Ok(()) })),
                release_once_announced,
            )
        })
        .await;
    migrated.unwrap();
    holder.await.unwrap().unwrap();

    let text = logs.text();
    let events = logs.events();
    let announcements: Vec<_> = events
        .iter()
        .filter(|event| event.message == waiting)
        .collect();
    assert_eq!(announcements.len(), 1, "{text}");
    assert_eq!(announcements[0].level, Level::Info, "{text}");
    assert_eq!(
        announcements[0].field("backend"),
        Some(aster_forge_db::backend_name(waiter.get_database_backend())),
        "{text}"
    );
    let acquired = events
        .iter()
        .find(|event| event.message == "migration lock acquired")
        .unwrap_or_else(|| panic!("{text}"));
    assert_eq!(acquired.level, Level::Debug, "{text}");
    assert_eq!(acquired.field("contended"), Some("true"), "{text}");
    let waited_ms: u64 = acquired
        .field("waited_ms")
        .and_then(|waited| waited.parse().ok())
        .unwrap_or_else(|| panic!("{text}"));
    assert!(waited_ms >= 200, "{text}");
    assert!(
        acquired
            .spans
            .iter()
            .any(|span| span.name == "migration_lock"),
        "{text}"
    );
}

/// A TCP relay in front of `PostgreSQL` that swallows every server-to-client byte once the client
/// sends the lock probe: the query reaches the server (which may grant the lock) but its answer
/// never returns to the client.
struct StallingProxy {
    port: u16,
    stalled: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    accept: Option<std::thread::JoinHandle<()>>,
}

impl StallingProxy {
    fn start(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("proxy listener");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let port = listener.local_addr().expect("proxy address").port();
        let stalled = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let stalled_for_accept = Arc::clone(&stalled);
        let stop_for_accept = Arc::clone(&stop);
        let accept = std::thread::spawn(move || {
            while !stop_for_accept.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((client, _)) => {
                        let stalled = Arc::clone(&stalled_for_accept);
                        std::thread::spawn(move || relay(&client, upstream, &stalled));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            stalled,
            stop,
            accept: Some(accept),
        }
    }

    /// The database URL routed through this proxy, without TLS.
    fn url_for(&self, original: &str) -> String {
        let (scheme, rest) = original.split_once("://").expect("postgres URL scheme");
        let (auth, host_path) = rest.rsplit_once('@').expect("credentials in the test URL");
        let (_, database) = host_path.split_once('/').expect("database in the test URL");
        format!(
            "{scheme}://{auth}@127.0.0.1:{}/{database}?sslmode=disable",
            self.port
        )
    }
}

impl Drop for StallingProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(accept) = self.accept.take()
            && accept.join().is_err()
        {
            // The accept thread must not panic; Drop cannot unwind, so the test ignores it.
        }
    }
}

/// Tracks `PostgreSQL` frontend frames from the client so the relay starts swallowing replies only
/// once the lock probe is actually executed. `SQLx` prepares the statement first (`Parse`), waits
/// for `ParseComplete`, and only then sends `Bind`/`Execute`; stalling on the `Parse` bytes alone
/// would leave the server holding no lock at all.
struct ProbeFrames {
    handshake: bool,
    pending: Vec<u8>,
    parsed_probe: bool,
}

impl ProbeFrames {
    const LOCK_PROBE: &'static [u8] = b"pg_try_advisory_lock";

    fn new() -> Self {
        Self {
            handshake: true,
            pending: Vec::new(),
            parsed_probe: false,
        }
    }

    /// Consumes the complete frontend frames in `chunk`; returns true once the lock probe is about
    /// to be executed by the server.
    fn observe(&mut self, chunk: &[u8]) -> bool {
        self.pending.extend_from_slice(chunk);
        let mut executed = false;
        loop {
            if self.handshake {
                if self.pending.len() < 8 {
                    break;
                }
                let length = u32::from_be_bytes([
                    self.pending[0],
                    self.pending[1],
                    self.pending[2],
                    self.pending[3],
                ]) as usize;
                if length < 8 || self.pending.len() < length {
                    break;
                }
                let code = u32::from_be_bytes([
                    self.pending[4],
                    self.pending[5],
                    self.pending[6],
                    self.pending[7],
                ]);
                self.pending.drain(..length);
                // SSLRequest and GSSENCRequest are followed by another untyped startup packet.
                if code != 80_877_103 && code != 80_877_104 {
                    self.handshake = false;
                }
                continue;
            }
            if self.pending.len() < 5 {
                break;
            }
            let kind = self.pending[0];
            let length = u32::from_be_bytes([
                self.pending[1],
                self.pending[2],
                self.pending[3],
                self.pending[4],
            ]) as usize;
            if length < 4 {
                break;
            }
            let total = 1 + length;
            if self.pending.len() < total {
                break;
            }
            let has_probe = self.pending[5..total]
                .windows(Self::LOCK_PROBE.len())
                .any(|window| window == Self::LOCK_PROBE);
            match kind {
                b'P' if has_probe => self.parsed_probe = true,
                b'Q' if has_probe => executed = true,
                b'E' if self.parsed_probe => executed = true,
                _ => {}
            }
            self.pending.drain(..total);
        }
        executed
    }
}

fn relay(client: &TcpStream, upstream: SocketAddr, stalled: &Arc<AtomicBool>) {
    // On macOS an accepted socket inherits the listener's nonblocking flag.
    if client.set_nonblocking(false).is_err() {
        return;
    }
    let Ok(server) = TcpStream::connect(upstream) else {
        return;
    };
    let (Ok(mut client_read), Ok(mut client_write), Ok(mut server_read), Ok(mut server_write)) = (
        client.try_clone(),
        client.try_clone(),
        server.try_clone(),
        server.try_clone(),
    ) else {
        return;
    };
    let stalled_for_reader = Arc::clone(stalled);
    let reader = std::thread::spawn(move || {
        let mut buffer = [0_u8; 8192];
        let mut frames = ProbeFrames::new();
        loop {
            match client_read.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let chunk = &buffer[..read];
                    if !stalled_for_reader.load(Ordering::SeqCst) && frames.observe(chunk) {
                        stalled_for_reader.store(true, Ordering::SeqCst);
                    }
                    if server_write.write_all(chunk).is_err() {
                        break;
                    }
                }
            }
        }
        close_socket(&server_write);
        close_socket(&client_read);
    });
    let mut buffer = [0_u8; 8192];
    loop {
        match server_read.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                if !stalled.load(Ordering::SeqCst)
                    && client_write.write_all(&buffer[..read]).is_err()
                {
                    break;
                }
            }
        }
    }
    close_socket(&server_read);
    close_socket(&client_write);
    reader.join().expect("proxy reader thread");
}

/// Closes a test proxy socket; its peer may already be gone by teardown.
fn close_socket(stream: &TcpStream) {
    if let Err(_error) = stream.shutdown(Shutdown::Both) {
        // A closed peer is expected during teardown.
    }
}

fn upstream_addr(url: &str) -> SocketAddr {
    let rest = url.split_once("://").expect("postgres URL scheme").1;
    let host_path = rest
        .rsplit_once('@')
        .map_or(rest, |(_, host_path)| host_path);
    let authority = host_path
        .split_once('/')
        .map_or(host_path, |(authority, _)| authority);
    authority.parse().expect("PostgreSQL test URL authority")
}

/// Whether another session currently holds the `PostgreSQL` advisory lock for `key`.
async fn advisory_lock_held(database: &DatabaseConnection, key: i64) -> bool {
    let row = database
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND granted \
             AND objsubid = 1 \
             AND classid = ((($1::bigint) >> 32) & 4294967295)::oid \
             AND objid = (($1::bigint) & 4294967295)::oid \
             AND pid <> pg_backend_pid())",
            [key.into()],
        ))
        .await
        .expect("advisory lock inquiry")
        .expect("row");
    row.try_get_by_index::<bool>(0)
        .expect("advisory lock result")
}

/// A probe whose response never arrives times out inside the lock wait, not only after the
/// driver returns, and the timed-out session releases any lock its probe acquired on the server.
async fn assert_lock_probe_stalled_times_out_and_releases(
    database: &DatabaseConnection,
    url: &str,
    namespace: &str,
) {
    const WAIT: Duration = Duration::from_secs(2);
    let proxy = StallingProxy::start(upstream_addr(url));
    let proxied = Database::connect(&proxy.url_for(url))
        .await
        .expect("connect through the proxy");
    let options = MigrationLockOptions::new(namespace).with_lock_timeout_seconds(WAIT.as_secs());
    let key = options.postgres_advisory_key();
    let task_connection = proxied.clone();
    let started = std::time::Instant::now();
    let probe = tokio::spawn(async move {
        with_migration_lock(&task_connection, &options, |_| Box::pin(async { Ok(()) })).await
    });
    // While the proxy swallows the lock reply, another session must see the probe holding the
    // advisory lock: the timeout below then exercises a held lock on a stalled session.
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(proxy.stalled.load(Ordering::SeqCst) && advisory_lock_held(database, key).await) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the stalled probe acquires and holds the advisory lock");
    assert!(
        !probe.is_finished(),
        "the lock probe is still waiting for its stalled reply"
    );
    let error = tokio::time::timeout(Duration::from_secs(8), probe)
        .await
        .expect("a stalled lock probe must time out instead of waiting forever")
        .expect("lock probe task")
        .unwrap_err();
    let elapsed = started.elapsed();
    assert!(matches!(error, MigrationLockError::Timeout), "{error:?}");
    assert!(
        elapsed >= WAIT,
        "the lock wait must last its configured budget: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "the lock wait must return on its own budget, not the outer guard: {elapsed:?}"
    );
    assert!(
        !advisory_lock_held(database, key).await,
        "the timed-out session must release the advisory lock"
    );
    // The timed-out session is closed; a transaction-scoped probe from another session can take
    // the same advisory lock.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let transaction = aster_forge_db::transaction::begin_write(database)
                .await
                .expect("probe transaction");
            let row = transaction
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "SELECT pg_try_advisory_xact_lock($1)",
                    [key.into()],
                ))
                .await
                .expect("probe xact lock")
                .expect("row");
            let acquired = row.try_get_by_index::<bool>(0).expect("try lock result");
            transaction.rollback().await.expect("rollback probe");
            if acquired {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the timed-out session must release the advisory lock");
    proxied.close().await.expect("close proxy connection");
}

async fn assert_lock_timeout(database: &DatabaseConnection, namespace: &str) {
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Notify::new());
    let holder_database = database.clone();
    let holder_options = MigrationLockOptions::new(namespace).with_lock_timeout_seconds(5);
    let holder_entered = entered.clone();
    let holder_release = release.clone();
    let holder = tokio::spawn(async move {
        with_migration_lock(&holder_database, &holder_options, |_connection| {
            Box::pin(async move {
                holder_entered.wait().await;
                holder_release.notified().await;
                Ok(())
            })
        })
        .await
    });

    entered.wait().await;
    let timeout_options = MigrationLockOptions::new(namespace).with_lock_timeout_seconds(1);
    let started = std::time::Instant::now();
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        with_migration_lock(database, &timeout_options, |_connection| {
            Box::pin(async { Ok(()) })
        }),
    )
    .await
    .expect("a held migration lock must time out instead of waiting forever")
    .unwrap_err();
    assert!(matches!(error, MigrationLockError::Timeout), "{error:?}");
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "the wait must last for the configured timeout"
    );
    assert_eq!(
        error.to_string(),
        "another instance held the migration lock for the whole wait"
    );

    release.notify_one();
    holder.await.unwrap().unwrap();
}

async fn assert_mysql_callback_uses_lock_owning_session(
    database: &DatabaseConnection,
    namespace: &str,
) {
    let options = MigrationLockOptions::new(namespace).with_lock_timeout_seconds(2);
    let namespace = namespace.to_owned();
    with_migration_lock(database, &options, |connection| {
        Box::pin(async move {
            let row = connection
                .query_one_raw(Statement::from_sql_and_values(
                    DbBackend::MySql,
                    "SELECT CONNECTION_ID(), IS_USED_LOCK(?)",
                    [namespace.into()],
                ))
                .await?
                .ok_or_else(|| DbErr::Custom("session identity query returned no row".into()))?;
            let connection_id = row.try_get_by_index::<u64>(0)?;
            let lock_owner_id = row.try_get_by_index::<Option<u64>>(1)?.ok_or_else(|| {
                DbErr::Custom("migration lock did not have an owning session".into())
            })?;
            if connection_id != lock_owner_id {
                return Err(DbErr::Custom(
                    "migration callback did not use the lock-owning MySQL session".into(),
                ));
            }
            Ok(())
        })
    })
    .await
    .unwrap();
}

async fn assert_mysql_ddl_is_not_rolled_back(database: &DatabaseConnection, namespace: &str) {
    let table_name = format!("migration_lock_ddl_{}", std::process::id());
    let create_table_name = table_name.clone();
    let options = MigrationLockOptions::new(namespace).with_lock_timeout_seconds(2);
    let error = with_migration_lock(database, &options, |connection| {
        Box::pin(async move {
            connection
                .execute_sql(&format!(
                    "CREATE TABLE `{create_table_name}` (id BIGINT PRIMARY KEY)"
                ))
                .await?;
            Err::<(), _>(DbErr::Custom("expected DDL migration error".into()))
        })
    })
    .await
    .unwrap_err();
    assert_eq!(
        callback_error(&error),
        "Custom Error: expected DDL migration error"
    );

    database
        .execute_sql(&format!("INSERT INTO `{table_name}` (id) VALUES (1)"))
        .await
        .unwrap();
    database
        .execute_sql(&format!("DROP TABLE `{table_name}`"))
        .await
        .unwrap();
}

async fn mysql_index_exists(
    database: &DatabaseConnection,
    table_name: &str,
    index_name: &str,
) -> bool {
    database
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::MySql,
            "SELECT 1 FROM information_schema.statistics \
             WHERE table_schema = DATABASE() AND table_name = ? AND index_name = ? LIMIT 1",
            [table_name.into(), index_name.into()],
        ))
        .await
        .unwrap()
        .is_some()
}

async fn assert_mysql_index_helpers_are_idempotent(database: &DatabaseConnection) {
    database
        .execute_sql(
            "CREATE TABLE forge_index_helper_test (id BIGINT PRIMARY KEY, value BIGINT NOT NULL)",
        )
        .await
        .unwrap();
    database
        .execute_sql("CREATE INDEX idx_forge_helper_old ON forge_index_helper_test (value)")
        .await
        .unwrap();

    rename_mysql_index_if_exists(
        database,
        "forge_index_helper_test",
        "idx_forge_helper_old",
        "idx_forge_helper_new",
    )
    .await
    .unwrap();
    assert!(mysql_index_exists(database, "forge_index_helper_test", "idx_forge_helper_new").await);
    assert!(!mysql_index_exists(database, "forge_index_helper_test", "idx_forge_helper_old").await);

    rename_mysql_index_if_exists(
        database,
        "forge_index_helper_test",
        "idx_forge_helper_old",
        "idx_forge_helper_new",
    )
    .await
    .unwrap();
    database
        .execute_sql("CREATE INDEX idx_forge_helper_old ON forge_index_helper_test (value)")
        .await
        .unwrap();
    rename_mysql_index_if_exists(
        database,
        "forge_index_helper_test",
        "idx_forge_helper_old",
        "idx_forge_helper_new",
    )
    .await
    .unwrap();
    assert!(mysql_index_exists(database, "forge_index_helper_test", "idx_forge_helper_old").await);
    assert!(mysql_index_exists(database, "forge_index_helper_test", "idx_forge_helper_new").await);

    for index_name in ["idx_forge_helper_old", "idx_forge_helper_new"] {
        drop_index_if_exists(database, "forge_index_helper_test", index_name)
            .await
            .unwrap();
        drop_index_if_exists(database, "forge_index_helper_test", index_name)
            .await
            .unwrap();
        assert!(!mysql_index_exists(database, "forge_index_helper_test", index_name).await);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_serializes_migrations_and_releases_after_error() {
    let container = PostgresTestContainer::start(test_suite()).await;
    let test_database = container
        .create_database(&unique_database_name("forge_migration_pg"))
        .await;
    let database = test_database.connect().await;

    assert_same_namespace_serializes(&database, "forge:postgres:migration-lock").await;
    let waiter = test_database.connect().await;
    assert_lock_wait_is_announced_once(&database, &waiter, "forge:postgres:lock-wait").await;
    waiter.close().await.unwrap();
    assert_different_namespaces_can_overlap(
        &database,
        "forge:postgres:independent-a",
        "forge:postgres:independent-b",
    )
    .await;
    assert_callback_error_releases_lock(&database, "forge:postgres:error-release").await;
    assert_lock_timeout(&database, "forge:postgres:timeout").await;
    assert_lock_probe_stalled_times_out_and_releases(
        &database,
        test_database.url(),
        "forge:postgres:stalled-probe",
    )
    .await;

    database.close().await.unwrap();
    test_database.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_serializes_migrations_and_releases_after_error() {
    let container = MysqlTestContainer::start(test_suite()).await;
    let test_database = container
        .create_database(&unique_database_name("forge_migration_mysql"))
        .await;
    let database = test_database.connect().await;

    assert_same_namespace_serializes(&database, "forge:mysql:migration-lock").await;
    let waiter = test_database.connect().await;
    assert_lock_wait_is_announced_once(&database, &waiter, "forge:mysql:lock-wait").await;
    waiter.close().await.unwrap();
    assert_different_namespaces_can_overlap(
        &database,
        "forge:mysql:independent-a",
        "forge:mysql:independent-b",
    )
    .await;
    assert_lock_timeout(&database, "forge:mysql:timeout").await;
    assert_mysql_callback_uses_lock_owning_session(&database, "forge:mysql:session").await;
    assert_mysql_ddl_is_not_rolled_back(&database, "forge:mysql:ddl").await;
    assert_callback_error_releases_lock(&database, "forge:mysql:error-release").await;
    assert_mysql_index_helpers_are_idempotent(&database).await;

    database.close().await.unwrap();
    test_database.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_waiting_migrator_does_not_block_concurrent_index_and_cancellation_releases_lock()
{
    let container = PostgresTestContainer::start(test_suite()).await;
    let test_database = container
        .create_database(&unique_database_name("forge_migration_concurrent"))
        .await;
    let database = test_database.connect().await;
    database
        .execute_sql("CREATE TABLE samples (value BIGINT)")
        .await
        .unwrap();
    let options =
        MigrationLockOptions::new("forge:postgres:concurrent-index").without_postgres_transaction();
    let entered = Arc::new(Notify::new());
    let build = Arc::new(Notify::new());
    let holder_db = database.clone();
    let holder_options = options.clone();
    let holder_entered = entered.clone();
    let holder_build = build.clone();
    let holder = tokio::spawn(async move {
        with_migration_lock(&holder_db, &holder_options, |connection| {
            Box::pin(async move {
                holder_entered.notify_one();
                holder_build.notified().await;
                connection
                    .execute_sql("CREATE INDEX CONCURRENTLY samples_value ON samples(value)")
                    .await?;
                Ok(())
            })
        })
        .await
    });
    entered.notified().await;
    let waiter_db = database.clone();
    let waiter_options = options.clone();
    let waiter = tokio::spawn(async move {
        with_migration_lock(&waiter_db, &waiter_options, |_| Box::pin(async { Ok(()) })).await
    });
    // Observe the real waiting session, instead of assuming a scheduling delay.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let row = database.query_one_raw(Statement::from_string(DbBackend::Postgres,
                "SELECT COUNT(*) AS count FROM pg_stat_activity WHERE datname = current_database() AND query = 'SELECT pg_try_advisory_lock($1)'"))
                .await.unwrap().unwrap();
            if row.try_get::<i64>("", "count").unwrap() >= 2 { break; }
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    build.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        holder.await.unwrap().unwrap();
        waiter.await.unwrap().unwrap();
    })
    .await
    .expect("lock waiter must not deadlock concurrent index creation");

    let cancel_db = database.clone();
    let cancel_options = options.clone();
    let cancel_entered = entered.clone();
    let cancelled = tokio::spawn(async move {
        with_migration_lock(&cancel_db, &cancel_options, |_| {
            Box::pin(async move {
                cancel_entered.notify_one();
                std::future::pending::<Result<(), DbErr>>().await
            })
        })
        .await
    });
    entered.notified().await;
    cancelled.abort();
    assert!(cancelled.await.unwrap_err().is_cancelled());
    tokio::time::timeout(
        Duration::from_secs(5),
        with_migration_lock(&database, &options, |_| Box::pin(async { Ok(()) })),
    )
    .await
    .expect("cancelled session must release advisory lock")
    .unwrap();

    // Default callback transaction still rolls back on failure.
    let error = with_migration_lock(
        &database,
        &MigrationLockOptions::new("forge:postgres:concurrent-index"),
        |connection| {
            Box::pin(async move {
                connection
                    .execute_sql("CREATE TABLE rolled_back (id BIGINT)")
                    .await?;
                Err::<(), _>(DbErr::Custom("rollback".into()))
            })
        },
    )
    .await
    .unwrap_err();
    assert_eq!(callback_error(&error), "Custom Error: rollback");
    assert!(
        database
            .execute_sql("SELECT * FROM rolled_back")
            .await
            .is_err()
    );
    database.close().await.unwrap();
    test_database.cleanup().await;
}

/// On `SQLite` the database write lock is the migration lock: a second pool on the file waits in
/// `BEGIN IMMEDIATE`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_lock_wait_is_announced_once() {
    let database = aster_forge_test::temp::SqliteTestDatabase::new("lock-wait");
    let holder = Database::connect(database.url()).await.unwrap();
    let waiter = Database::connect(database.url()).await.unwrap();
    assert_lock_wait_is_announced_once(&holder, &waiter, "forge:sqlite:lock-wait").await;
    waiter.close().await.unwrap();
    holder.close().await.unwrap();
}

/// A `COMMIT` whose connection ends mid-commit is reported as an unknown outcome, not as a
/// rolled-back database error: the operator must check the migration history before retrying.
#[tokio::test]
async fn postgres_unknown_commit_outcome_is_reported_as_unknown() {
    use sea_orm_migration::sea_orm::DatabaseExecutor;
    let container = PostgresTestContainer::start(test_suite()).await;
    let test_database = container
        .create_database(&unique_database_name("forge_migration_commit_unknown"))
        .await;
    let database = test_database.connect().await;
    let error = with_migration_lock(
        &database,
        &MigrationLockOptions::new("forge:postgres:commit-unknown"),
        |connection| {
            Box::pin(async move {
                let DatabaseExecutor::Transaction(transaction) = connection else {
                    return Err(DbErr::Custom(
                        "expected the default transactional callback".to_owned(),
                    ));
                };
                aster_forge_db::testing::commit_failure::fail_commit(transaction)
                    .await
                    .map_err(|error| DbErr::Custom(error.to_string()))?;
                Ok(())
            })
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, MigrationLockError::CommitOutcomeUnknown(_)),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "the migration transaction commit outcome is unknown: it may have committed; restart \
         and check the migration history"
    );
    let detail = error.operator_detail().to_string();
    assert!(detail.contains("database commit failed"), "{detail}");
    database.close().await.unwrap();
    test_database.cleanup().await;
}

#[tokio::test]
async fn postgres_extension_and_index_names_remain_data() {
    let container = PostgresTestContainer::start(test_suite()).await;
    let fixture = container
        .create_database(&unique_database_name("identifier"))
        .await;
    let db = fixture.connect().await;
    db.execute_sql("CREATE TABLE sentinel (id BIGINT)")
        .await
        .unwrap();
    let manager = sea_orm_migration::SchemaManager::new(&db);
    aster_forge_db_migration::ensure_postgres_extension(&manager, "pg_trgm")
        .await
        .unwrap();
    assert!(
        aster_forge_db_migration::ensure_postgres_extension(
            &manager,
            "pg_trgm; DROP TABLE sentinel; --"
        )
        .await
        .is_err()
    );
    db.execute_sql("INSERT INTO sentinel VALUES (1)")
        .await
        .unwrap();
    let hostile_name = "missing\"; DROP TABLE sentinel; --";
    aster_forge_db_migration::drop_index_if_exists(&db, "sentinel", hostile_name)
        .await
        .unwrap();
    db.execute_sql("INSERT INTO sentinel VALUES (2)")
        .await
        .unwrap();
    db.close().await.unwrap();
    fixture.cleanup().await;
}
