//! The writer's own connection on `PostgreSQL` and `MySQL` (feature `database-container-tests`):
//! opened by the first write with the product's metrics, the only one while the server leaves an
//! attempt unanswered, and closed when the answer never comes.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use super::*;
use aster_forge_db::testing::statement_log::{LoggedStatement, StatementLog};
use aster_forge_db::{DatabaseConfig, DbQueryKind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

/// What the proxy does to the connections it forwards.
#[derive(Default)]
struct Rules {
    /// Close new connections at once, as a server without a free one does.
    refusing: AtomicBool,
    /// Hold the next message with this statement back until `release`.
    stall: Mutex<Option<&'static str>>,
    /// The same for the next message after a `COMMIT`: the pool's check of a returned connection.
    stall_return: AtomicBool,
    stalled: Notify,
    release: Notify,
    accepted: AtomicUsize,
    /// Connections their client closed while a statement was held back.
    closed: AtomicUsize,
    /// Accepted connections that are gone.
    ended: AtomicUsize,
    /// Inserts sent for execution, after the answer to their preparation.
    inserts: AtomicUsize,
}

impl Rules {
    fn stall(&self, statement: &'static str) {
        *self.stall.lock().unwrap() = Some(statement);
    }
}

fn contains(message: &[u8], text: &str) -> bool {
    // A whole word: `COMMIT` is not the start of `READ COMMITTED` (#799's `SET TRANSACTION`).
    message.windows(text.len()).enumerate().any(|(at, window)| {
        window == text.as_bytes()
            && !message
                .get(at + text.len())
                .is_some_and(u8::is_ascii_alphanumeric)
    })
}

async fn proxy(server: String, rules: Arc<Rules>) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (client, _) = listener.accept().await.unwrap();
            if rules.refusing.load(Ordering::SeqCst) {
                continue;
            }
            rules.accepted.fetch_add(1, Ordering::SeqCst);
            let server = TcpStream::connect(&server).await.unwrap();
            let (mut client_read, mut client_write) = client.into_split();
            let (mut server_read, mut server_write) = server.into_split();
            let rules = rules.clone();
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut server_read, &mut client_write).await;
            });
            tokio::spawn(async move {
                let mut buffer = vec![0; 65536];
                // The end of what was read before: a statement may arrive in several reads.
                let mut seen = Vec::new();
                let mut prepared = false;
                let mut committed = false;
                while let Ok(length @ 1..) = client_read.read(&mut buffer).await {
                    let message = &buffer[..length];
                    seen.extend_from_slice(message);
                    if std::mem::take(&mut prepared) {
                        rules.inserts.fetch_add(1, Ordering::SeqCst);
                    }
                    let returned = std::mem::take(&mut committed)
                        && rules.stall_return.swap(false, Ordering::SeqCst);
                    let stalled = rules
                        .stall
                        .lock()
                        .unwrap()
                        .take_if(|statement| contains(&seen, statement))
                        .is_some()
                        || returned;
                    committed = contains(&seen, "COMMIT");
                    if contains(&seen, "INSERT INTO") {
                        prepared = true;
                        seen.clear();
                    } else if stalled || committed {
                        seen.clear();
                    } else {
                        seen.drain(..seen.len().saturating_sub("INSERT INTO".len()));
                    }
                    if stalled {
                        rules.stalled.notify_one();
                        let mut rest = Vec::new();
                        tokio::select! {
                            () = rules.release.notified() => {}
                            _ = client_read.read_to_end(&mut rest) => {
                                rules.closed.fetch_add(1, Ordering::SeqCst);
                                rules.release.notified().await;
                            }
                        }
                    }
                    if server_write.write_all(message).await.is_err() {
                        break;
                    }
                }
                rules.ended.fetch_add(1, Ordering::SeqCst);
            });
        }
    });
    address
}

/// `db` observes the database at `url` directly; the product's pool and the writer reach it
/// through the proxy.
async fn contract(db: &DatabaseConnection, url: &str) {
    let rules = Arc::new(Rules::default());
    let (credentials, location) = url.rsplit_once('@').unwrap();
    let (server, database) = location.split_once('/').unwrap();
    let address = proxy(server.to_owned(), rules.clone()).await;
    let log = Arc::new(StatementLog::default());
    let handles = (DatabaseConfig {
        url: format!("{credentials}@{address}/{database}")
            .as_str()
            .into(),
        pool_size: 1,
        retry_count: 0,
    })
    .opener()
    .metrics(log.clone())
    .open()
    .await
    .unwrap()
    .attach_reader()
    .await
    .expect("attach the reader");
    waits_for_a_connection(&handles, &rules, &log).await;
    waits_for_an_unanswered_attempt(db, &handles, &rules).await;
    closes_a_connection_without_an_answer(db, &handles, &rules).await;
    closes_a_connection_stuck_in_begin(db, &handles, &rules).await;
    replaces_a_connection_stuck_on_its_return(db, &handles, &rules).await;
    assert_eq!(
        store(handles.writer())
            .await
            .create_many(Vec::new())
            .await
            .unwrap()
            .entries,
        0,
        "the product's pool still works"
    );
    handles.close().await.unwrap();
}

async fn new_writer(handles: &DbHandles) -> AuditWriter {
    AuditWriter::with_config(
        store_over(handles).await,
        AuditLogBufferConfig::new(8, 4, Duration::from_secs(30)),
        OverflowPolicy::DirectWrite,
        None,
    )
}

/// No free connection: the start succeeds and the first records wait.
async fn waits_for_a_connection(handles: &DbHandles, rules: &Rules, log: &StatementLog) {
    let writer = new_writer(handles).await;
    rules.refusing.store(true, Ordering::SeqCst);
    writer.start().await.unwrap();
    assert_eq!(rules.accepted.load(Ordering::SeqCst), 1, "only the pool's");
    writer.record(request(1)).await.unwrap();
    assert!(
        writer
            .flush(Instant::now() + Duration::from_millis(500))
            .await
            .is_err()
    );
    let snapshot = writer.snapshot().writer;
    assert!(snapshot.batch_retry.is_some(), "held: {snapshot:?}");
    rules.refusing.store(false, Ordering::SeqCst);
    log.clear();
    writer
        .flush(Instant::now() + Duration::from_secs(20))
        .await
        .unwrap();
    assert_eq!(rules.accepted.load(Ordering::SeqCst), 2, "one of its own");
    assert!(
        log.take()
            .contains(&LoggedStatement::Succeeded(DbQueryKind::Insert)),
        "the product's metrics see the writer's insert"
    );
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 1);
}

/// More than the writer waits for an attempt, without waiting.
async fn a_minute_passes() {
    passes(Duration::from_secs(61)).await;
}

async fn passes(time: Duration) {
    tokio::time::pause();
    tokio::time::advance(time).await;
    tokio::time::resume();
    tokio::time::sleep(Duration::from_millis(100)).await;
}

/// A batch whose `COMMIT` gets no answer for a minute counts as failed, but keeps the connection:
/// the retry waits for it, and finds the rows once it commits. It needs a writer without earlier
/// failures, which would have reduced its batches to one record.
async fn waits_for_an_unanswered_attempt(
    db: &DatabaseConnection,
    handles: &DbHandles,
    rules: &Rules,
) {
    let writer = new_writer(handles).await;
    writer.start().await.unwrap();
    writer.record(request(2)).await.unwrap();
    writer
        .flush(Instant::now() + Duration::from_secs(20))
        .await
        .unwrap();
    assert_eq!(rules.accepted.load(Ordering::SeqCst), 3);
    rules.stall("COMMIT");
    for id in 3..=6 {
        writer.record(request(id)).await.unwrap();
    }
    stalled(rules).await;
    let inserts = rules.inserts.load(Ordering::SeqCst);
    a_minute_passes().await;
    let snapshot = writer.snapshot().writer;
    assert!(matches!(
        snapshot.batch_failure.unwrap().cause,
        WriteFailureCause::TimedOut
    ));
    assert_eq!(snapshot.batch_may_have_committed, 4);
    a_minute_passes().await;
    assert!(writer.snapshot().writer.retries > 0);
    assert_eq!(rules.accepted.load(Ordering::SeqCst), 3, "no other one");
    assert_eq!(rules.inserts.load(Ordering::SeqCst), inserts);
    assert_eq!(count(db).await, 2, "the attempt has not committed yet");
    rules.release.notify_one();
    writer
        .flush(Instant::now() + Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(rules.accepted.load(Ordering::SeqCst), 3);
    assert_eq!(count(db).await, 6);
    assert_eq!(writer.snapshot().key_conflicts, 0);
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 5);
}

/// A peer that never answers: after five minutes the writer closes the connection and opens
/// another. That one waits for the old transaction's rows, and the clock jumps past its limit of ten
/// minutes before the server's real lock limit ends the wait. The old `COMMIT` still arrives in the end; each entry is stored once.
async fn closes_a_connection_without_an_answer(
    db: &DatabaseConnection,
    handles: &DbHandles,
    rules: &Rules,
) {
    let writer = new_writer(handles).await;
    writer.start().await.unwrap();
    rules.stall("COMMIT");
    for id in 7..=10 {
        writer.record(request(id)).await.unwrap();
    }
    stalled(rules).await;
    assert_eq!(rules.accepted.load(Ordering::SeqCst), 4);
    for _ in 0..4 {
        a_minute_passes().await;
    }
    assert_eq!(rules.accepted.load(Ordering::SeqCst), 4, "four minutes");
    assert_eq!(rules.closed.load(Ordering::SeqCst), 0);
    reconnects(rules, 5).await;
    assert_eq!(rules.closed.load(Ordering::SeqCst), 1, "the old one");
    for _ in 0..9 {
        a_minute_passes().await;
    }
    assert_eq!(rules.accepted.load(Ordering::SeqCst), 5, "nine minutes");
    reconnects(rules, 6).await;
    rules.release.notify_one();
    writer
        .flush(Instant::now() + Duration::from_mins(1))
        .await
        .unwrap();
    assert_eq!(rules.accepted.load(Ordering::SeqCst), 6);
    assert_eq!(count(db).await, 10);
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 4);
}

/// The same for a `BEGIN`, which `MySQL` runs in a task of its own that outlives the attempt: the
/// retry stores the records meanwhile, and the old connection is closed once its answer comes.
async fn closes_a_connection_stuck_in_begin(
    db: &DatabaseConnection,
    handles: &DbHandles,
    rules: &Rules,
) {
    let writer = new_writer(handles).await;
    writer.start().await.unwrap();
    rules.stall("BEGIN");
    for id in 11..=14 {
        writer.record(request(id)).await.unwrap();
    }
    stalled(rules).await;
    for _ in 0..4 {
        a_minute_passes().await;
    }
    assert!(matches!(
        writer.snapshot().writer.batch_failure.unwrap().cause,
        WriteFailureCause::TimedOut
    ));
    assert_eq!(rules.accepted.load(Ordering::SeqCst), 7, "no other one");
    reconnects(rules, 8).await;
    writer
        .flush(Instant::now() + Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(count(db).await, 14, "the old BEGIN has no answer yet");
    rules.release.notify_one();
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 4);
    ended(rules, 7).await;
    assert_eq!(rules.accepted.load(Ordering::SeqCst), 8);
    assert_eq!(count(db).await, 14);
}

/// After a stored batch the pool checks the connection before it lends it again. Without an
/// answer the next attempt gets none, and the one after it uses a new connection.
async fn replaces_a_connection_stuck_on_its_return(
    db: &DatabaseConnection,
    handles: &DbHandles,
    rules: &Rules,
) {
    let writer = new_writer(handles).await;
    writer.start().await.unwrap();
    rules.stall_return.store(true, Ordering::SeqCst);
    for id in 15..=18 {
        writer.record(request(id)).await.unwrap();
    }
    stalled(rules).await;
    assert_eq!(count(db).await, 18);
    for id in 19..=22 {
        writer.record(request(id)).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    // The pool's own limit is 30 seconds, less than an attempt's.
    passes(Duration::from_secs(31)).await;
    writer
        .flush(Instant::now() + Duration::from_secs(20))
        .await
        .unwrap();
    assert_eq!(rules.accepted.load(Ordering::SeqCst), 10);
    assert_eq!(count(db).await, 22);
    rules.release.notify_one();
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 8);
    ended(rules, 9).await;
}

/// Waits until `connections` are gone: all but the product's.
async fn ended(rules: &Rules, connections: usize) {
    let ended = async {
        while rules.ended.load(Ordering::SeqCst) < connections {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), ended)
        .await
        .expect("only the product's connection is left");
}

/// The minute that ends the writer's patience passes: it opens connection number `accepted` and
/// sends its insert. The wait for that is real (a retry's backoff takes up to 5 s, the close 1 s):
/// another jump of the clock could time out the new connection's handshake.
async fn reconnects(rules: &Rules, accepted: usize) {
    let inserts = rules.inserts.load(Ordering::SeqCst);
    a_minute_passes().await;
    let reconnected = async {
        while rules.inserts.load(Ordering::SeqCst) == inserts {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(15), reconnected)
        .await
        .expect("an insert on a new connection");
    assert_eq!(rules.accepted.load(Ordering::SeqCst), accepted);
}

async fn stalled(rules: &Rules) {
    tokio::time::timeout(Duration::from_secs(20), rules.stalled.notified())
        .await
        .expect("the batch reaches its COMMIT");
}

/// The sessions of this database, as the server counts them.
async fn sessions(db: &DatabaseConnection) -> i64 {
    let sql = if db.get_database_backend() == sea_orm::DatabaseBackend::Postgres {
        "SELECT COUNT(*) FROM pg_stat_activity WHERE datname = current_database()"
    } else {
        "SELECT COUNT(*) FROM information_schema.processlist WHERE db = DATABASE()"
    };
    db.query_one_raw(Statement::from_string(db.get_database_backend(), sql))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap()
}

/// A locked audit table: the blocked statement fails by itself after 20 seconds (this test waits
/// for that), and however many attempts are given up, the server sees no further connection.
async fn locked_table(db: &DatabaseConnection, url: &str) {
    let handles = (DatabaseConfig {
        url: url.into(),
        pool_size: 1,
        retry_count: 0,
    })
    .opener()
    .open()
    .await
    .unwrap()
    .attach_reader()
    .await
    .expect("attach the reader");
    let writer = new_writer(&handles).await;
    writer.start().await.unwrap();
    writer.record(request(1)).await.unwrap();
    writer
        .flush(Instant::now() + Duration::from_secs(20))
        .await
        .unwrap();
    let (lock, unlock) = if db.get_database_backend() == sea_orm::DatabaseBackend::Postgres {
        (
            "LOCK TABLE aster_forge_audit_logs IN ACCESS EXCLUSIVE MODE",
            "SELECT 1",
        )
    } else {
        ("LOCK TABLES aster_forge_audit_logs WRITE", "UNLOCK TABLES")
    };
    let holder = aster_forge_db::transaction::begin_write(db).await.unwrap();
    holder.execute_unprepared_sql(lock, None).await.unwrap();
    let before = sessions(db).await;
    for id in 2..=5 {
        writer.record(request(id)).await.unwrap();
    }
    let started = Instant::now();
    while writer.snapshot().writer.batch_failure.is_none() {
        assert!(started.elapsed() < Duration::from_secs(50), "no timeout");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let failure = writer.snapshot().writer.batch_failure.unwrap();
    assert_eq!(failure.class, WriteFailureClass::NotCommitted);
    assert_eq!(failure.reason, Some("lock_timeout"));
    for _ in 0..3 {
        a_minute_passes().await;
        assert_eq!(sessions(db).await, before);
    }
    assert!(matches!(
        writer.snapshot().writer.batch_failure.unwrap().cause,
        WriteFailureCause::TimedOut
    ));
    holder.execute_unprepared_sql(unlock, None).await.unwrap();
    aster_forge_db::transaction::rollback(holder).await.unwrap();
    writer
        .flush(Instant::now() + Duration::from_mins(1))
        .await
        .unwrap();
    assert_eq!(count(db).await, 5);
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 5);
    handles.close().await.unwrap();
    a_locked_table_holds_no_request(db, url).await;
}

/// A request whose record takes the overflow slot returns after five seconds while the table
/// stays locked, and the record is stored once the lock is gone.
async fn a_locked_table_holds_no_request(db: &DatabaseConnection, url: &str) {
    let handles = (DatabaseConfig {
        url: url.into(),
        pool_size: 1,
        retry_count: 0,
    })
    .opener()
    .open()
    .await
    .unwrap()
    .attach_reader()
    .await
    .expect("attach the reader");
    let writer = AuditWriter::with_config(
        store_over(&handles).await,
        AuditLogBufferConfig::new(1, 1, Duration::from_secs(30)),
        OverflowPolicy::DirectWrite,
        None,
    );
    writer.start().await.unwrap();
    let (lock, unlock) = if db.get_database_backend() == sea_orm::DatabaseBackend::Postgres {
        (
            "LOCK TABLE aster_forge_audit_logs IN ACCESS EXCLUSIVE MODE",
            "SELECT 1",
        )
    } else {
        ("LOCK TABLES aster_forge_audit_logs WRITE", "UNLOCK TABLES")
    };
    let holder = aster_forge_db::transaction::begin_write(db).await.unwrap();
    holder.execute_unprepared_sql(lock, None).await.unwrap();
    assert_eq!(
        writer.record(request(6)).await.unwrap(),
        RecordAdmission::Queued
    );
    let started = Instant::now();
    assert!(matches!(
        writer.record(request(7)).await,
        Err(AuditRecordError::DirectPending)
    ));
    let waited = started.elapsed();
    assert!(
        (Duration::from_secs(5)..Duration::from_secs(8)).contains(&waited),
        "{waited:?}"
    );
    assert!(matches!(
        writer.record(request(8)).await,
        Err(AuditRecordError::Full)
    ));
    assert!(
        started.elapsed().saturating_sub(waited) < Duration::from_secs(1),
        "Full at once"
    );
    holder.execute_unprepared_sql(unlock, None).await.unwrap();
    aster_forge_db::transaction::rollback(holder).await.unwrap();
    writer
        .flush(Instant::now() + Duration::from_mins(1))
        .await
        .unwrap();
    assert_eq!(count(db).await, 7);
    let snapshot = writer.stop(deadline()).await.snapshot;
    assert_eq!((snapshot.persisted, snapshot.direct_persisted), (2, 1));
    handles.close().await.unwrap();
}

#[tokio::test]
async fn postgres_the_writer_has_its_own_connection() {
    use aster_forge_test::{postgres::PostgresTestContainer, suite::TestContainerSuite};
    let container =
        PostgresTestContainer::start(&TestContainerSuite::new("asterforge-audit-writer")).await;
    let fixture = container
        .create_database(&format!("audit_{}", uuid::Uuid::new_v4().simple()))
        .await;
    let db = fixture.connect().await;
    schema(&db).await;
    contract(&db, fixture.url()).await;
    db.close().await.unwrap();
    fixture.cleanup().await;
}

#[tokio::test]
async fn mysql_the_writer_has_its_own_connection() {
    use aster_forge_test::{mysql::MysqlTestContainer, suite::TestContainerSuite};
    let container =
        MysqlTestContainer::start(&TestContainerSuite::new("asterforge-audit-writer")).await;
    let fixture = container
        .create_database(&format!("audit_{}", uuid::Uuid::new_v4().simple()))
        .await;
    let db = fixture.connect().await;
    schema(&db).await;
    contract(&db, fixture.url()).await;
    db.close().await.unwrap();
    fixture.cleanup().await;
}

#[tokio::test]
async fn postgres_a_locked_table_costs_no_further_connection() {
    use aster_forge_test::{postgres::PostgresTestContainer, suite::TestContainerSuite};
    let container =
        PostgresTestContainer::start(&TestContainerSuite::new("asterforge-audit-writer")).await;
    let fixture = container
        .create_database(&format!("audit_{}", uuid::Uuid::new_v4().simple()))
        .await;
    let db = fixture.connect().await;
    schema(&db).await;
    locked_table(&db, fixture.url()).await;
    db.close().await.unwrap();
    fixture.cleanup().await;
}

#[tokio::test]
async fn mysql_a_locked_table_costs_no_further_connection() {
    use aster_forge_test::{mysql::MysqlTestContainer, suite::TestContainerSuite};
    let container =
        MysqlTestContainer::start(&TestContainerSuite::new("asterforge-audit-writer")).await;
    let fixture = container
        .create_database(&format!("audit_{}", uuid::Uuid::new_v4().simple()))
        .await;
    let db = fixture.connect().await;
    schema(&db).await;
    locked_table(&db, fixture.url()).await;
    db.close().await.unwrap();
    fixture.cleanup().await;
}
