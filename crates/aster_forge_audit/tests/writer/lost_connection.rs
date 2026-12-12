//! A connection lost during a batch, on `PostgreSQL` and `MySQL` (feature
//! `database-container-tests`): the writer retries by itself and each entry is stored once,
//! whether the lost batch had committed or not.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

/// Forwards connections to the database server. Once armed, it closes the connection instead of
/// passing on the server's answer to the next client message containing `cut_at`.
struct CuttingProxy {
    address: std::net::SocketAddr,
    armed: Arc<AtomicBool>,
    /// One permit per connection let through; the first is there from the start.
    connections: Arc<Semaphore>,
    accepting: tokio::task::JoinHandle<()>,
}

impl CuttingProxy {
    async fn start(server: String, cut_at: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let armed = Arc::new(AtomicBool::new(false));
        let connections = Arc::new(Semaphore::new(1));
        let (cutting, permits) = (armed.clone(), connections.clone());
        let accepting = tokio::spawn(async move {
            loop {
                let (client, _) = listener.accept().await.unwrap();
                permits.acquire().await.unwrap().forget();
                let server = TcpStream::connect(&server).await.unwrap();
                tokio::spawn(forward(client, server, cut_at, cutting.clone()));
            }
        });
        Self {
            address,
            armed,
            connections,
            accepting,
        }
    }
}

async fn forward(
    mut client: TcpStream,
    mut server: TcpStream,
    cut_at: &'static str,
    armed: Arc<AtomicBool>,
) {
    let (mut request, mut answer) = (vec![0; 65536], vec![0; 65536]);
    // What the client sent since the server last answered: a message may take several reads.
    let mut message = Vec::new();
    loop {
        tokio::select! {
            read = client.read(&mut request) => {
                let Ok(length @ 1..) = read else { return };
                message.extend_from_slice(&request[..length]);
                if server.write_all(&request[..length]).await.is_err() {
                    return;
                }
            }
            read = server.read(&mut answer) => {
                let Ok(length @ 1..) = read else { return };
                // A whole word: `COMMIT` is not the start of `READ COMMITTED` (#799's
                // `SET TRANSACTION`).
                let cut = message.windows(cut_at.len()).enumerate().any(|(at, window)| {
                    window == cut_at.as_bytes()
                        && !message
                            .get(at + cut_at.len())
                            .is_some_and(u8::is_ascii_alphanumeric)
                });
                if cut && armed.swap(false, Ordering::SeqCst) {
                    return;
                }
                message.clear();
                if client.write_all(&answer[..length]).await.is_err() {
                    return;
                }
            }
        }
    }
}

/// `db` observes the database at `url` directly; the writer reaches it through the proxy.
async fn each_entry_is_stored_once(
    db: &DatabaseConnection,
    url: &str,
    cut_at: &'static str,
    committed: u64,
) {
    let (credentials, location) = url.rsplit_once('@').unwrap();
    let (server, database) = location.split_once('/').unwrap();
    let proxy = CuttingProxy::start(server.to_owned(), cut_at).await;
    let mut options =
        sea_orm::ConnectOptions::new(format!("{credentials}@{}/{database}", proxy.address));
    options.max_connections(1);
    let writer_db = sea_orm::Database::connect(options).await.unwrap();
    let writer = writer(&writer_db, 8, 3, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    proxy.armed.store(true, Ordering::SeqCst);
    for id in 1..=4 {
        writer.record(request(id)).await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        while writer.snapshot().writer.batch_failure.is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the cut fails the first batch");
    let snapshot = writer.snapshot().writer;
    assert_eq!(
        snapshot.batch_failure.unwrap().class,
        if committed > 0 {
            WriteFailureClass::UnknownCommit
        } else {
            WriteFailureClass::NotCommitted
        }
    );
    assert!(snapshot.batch_retry.is_some());
    assert_eq!((snapshot.persisted, snapshot.queued), (0, 4));
    // No retry can reach the server yet, so this is what the lost batch left.
    assert_eq!(count(db).await, committed, "cut at {cut_at}");

    proxy.connections.add_permits(Semaphore::MAX_PERMITS / 2);
    writer
        .flush(Instant::now() + Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(count(db).await, 4, "cut at {cut_at}");
    let snapshot = writer.stop(deadline()).await.snapshot;
    assert_eq!((snapshot.persisted, snapshot.queued), (4, 0));
    writer_db.close().await.unwrap();
    proxy.accepting.abort();
}

/// What the writer sends when the connection is cut, and how many rows that leaves: the insert
/// is rolled back with its transaction, the `COMMIT` took effect and only its answer was lost.
const CUTS: [(&str, u64); 2] = [("INSERT INTO", 0), ("COMMIT", 3)];

#[tokio::test]
async fn postgres_stores_each_entry_once_after_a_lost_connection() {
    use aster_forge_test::{postgres::PostgresTestContainer, suite::TestContainerSuite};
    let container =
        PostgresTestContainer::start(&TestContainerSuite::new("asterforge-audit-writer")).await;
    for (cut_at, committed) in CUTS {
        let fixture = container
            .create_database(&format!("audit_{}", uuid::Uuid::new_v4().simple()))
            .await;
        let db = fixture.connect().await;
        schema(&db).await;
        each_entry_is_stored_once(&db, fixture.url(), cut_at, committed).await;
        db.close().await.unwrap();
        fixture.cleanup().await;
    }
}

#[tokio::test]
async fn mysql_stores_each_entry_once_after_a_lost_connection() {
    use aster_forge_test::{mysql::MysqlTestContainer, suite::TestContainerSuite};
    let container =
        MysqlTestContainer::start(&TestContainerSuite::new("asterforge-audit-writer")).await;
    for (cut_at, committed) in CUTS {
        let fixture = container
            .create_database(&format!("audit_{}", uuid::Uuid::new_v4().simple()))
            .await;
        let db = fixture.connect().await;
        schema(&db).await;
        each_entry_is_stored_once(&db, fixture.url(), cut_at, committed).await;
        db.close().await.unwrap();
        fixture.cleanup().await;
    }
}
