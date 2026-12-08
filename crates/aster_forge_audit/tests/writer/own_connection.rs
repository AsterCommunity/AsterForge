//! The writer's own connection on `PostgreSQL` and `MySQL` (feature `database-container-tests`):
//! opened by the first write with the product's metrics, and given up with an attempt that took
//! too long, which may still commit while its retry runs.

use super::*;
use aster_forge_db::statement_log::{LoggedStatement, StatementLog};
use aster_forge_db::{Database, DatabaseConfig, DbQueryKind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

/// What the proxy does to the connections it forwards.
#[derive(Default)]
struct Rules {
    /// Close new connections at once, as a server without a free one does.
    refusing: AtomicBool,
    /// Hold the next `COMMIT` back until `release`.
    stall_commit: AtomicBool,
    stalled: Notify,
    release: Notify,
    accepted: AtomicUsize,
    /// Inserts sent for execution, after the answer to their preparation.
    inserts: AtomicUsize,
}

fn contains(message: &[u8], text: &str) -> bool {
    message.windows(text.len()).any(|w| w == text.as_bytes())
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
                while let Ok(length @ 1..) = client_read.read(&mut buffer).await {
                    let message = &buffer[..length];
                    seen.extend_from_slice(message);
                    if std::mem::take(&mut prepared) {
                        rules.inserts.fetch_add(1, Ordering::SeqCst);
                    }
                    if contains(&seen, "INSERT INTO") {
                        prepared = true;
                        seen.clear();
                    } else if contains(&seen, "COMMIT") {
                        seen.clear();
                        if rules.stall_commit.swap(false, Ordering::SeqCst) {
                            rules.stalled.notify_one();
                            rules.release.notified().await;
                        }
                    } else {
                        seen.drain(..seen.len().saturating_sub("INSERT INTO".len()));
                    }
                    if server_write.write_all(message).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    address
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out: {what}"));
}

/// `db` observes the database at `url` directly; the product's pool and the writer reach it
/// through the proxy.
async fn contract(db: &DatabaseConnection, url: &str) {
    let rules = Arc::new(Rules::default());
    let (credentials, location) = url.rsplit_once('@').unwrap();
    let (server, database) = location.split_once('/').unwrap();
    let address = proxy(server.to_owned(), rules.clone()).await;
    let log = Arc::new(StatementLog::default());
    let handles = Database::connect(&DatabaseConfig {
        url: format!("{credentials}@{address}/{database}")
            .as_str()
            .into(),
        pool_size: 1,
        retry_count: 0,
    })
    .metrics(log.clone())
    .open()
    .await
    .unwrap();
    waits_for_a_connection(&handles, &rules, &log).await;
    gives_up_a_batch(db, &handles, &rules).await;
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
        store(handles.writer()).await,
        handles,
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

/// A batch whose COMMIT is under way when the attempt runs out of time. It needs a writer without
/// earlier failures, which would have reduced its batches to one record.
async fn gives_up_a_batch(db: &DatabaseConnection, handles: &DbHandles, rules: &Rules) {
    let writer = new_writer(handles).await;
    writer.start().await.unwrap();
    writer.record(request(2)).await.unwrap();
    writer
        .flush(Instant::now() + Duration::from_secs(20))
        .await
        .unwrap();
    assert_eq!(rules.accepted.load(Ordering::SeqCst), 3);
    rules.stall_commit.store(true, Ordering::SeqCst);
    for id in 3..=6 {
        writer.record(request(id)).await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(20), rules.stalled.notified())
        .await
        .expect("the batch reaches its COMMIT");
    let inserts = rules.inserts.load(Ordering::SeqCst);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::resume();
    until("the attempt is given up", || {
        writer.snapshot().writer.batch_failure.is_some()
    })
    .await;
    let snapshot = writer.snapshot().writer;
    assert!(matches!(
        snapshot.batch_failure.unwrap().cause,
        WriteFailureCause::TimedOut
    ));
    assert_eq!(snapshot.batch_may_have_committed, 4);
    // The retry, half the batch, sends its insert of the same keys on a new connection while the
    // old transaction, which holds them, is open; the proxy releases the old COMMIT only after that.
    until("the retry inserts", || {
        rules.inserts.load(Ordering::SeqCst) > inserts
    })
    .await;
    assert_eq!(rules.accepted.load(Ordering::SeqCst), 4);
    assert_eq!(count(db).await, 2, "the old attempt has not committed yet");
    assert_eq!(writer.snapshot().writer.persisted, 1, "the retry waits");
    rules.release.notify_one();
    writer
        .flush(Instant::now() + Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(count(db).await, 6);
    assert_eq!(writer.snapshot().key_conflicts, 0);
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 5);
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
