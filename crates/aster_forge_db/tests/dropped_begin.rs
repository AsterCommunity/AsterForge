//! Beginning a transaction is cancellation-safe on real servers: a caller dropped while it waits
//! for the answer to BEGIN leaves a transaction that is rolled back before the connection is used
//! again.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use aster_forge_db::transaction::{begin_write, with_read_snapshot};
use aster_forge_db::{DatabaseConfig, ExecuteSql as _};
use aster_forge_test::{
    mysql::MysqlTestContainer, postgres::PostgresTestContainer, suite::TestContainerSuite,
};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};

/// A proxy that records what the client sends and can hold back the answer to a BEGIN.
struct Proxy {
    sent: Mutex<Sent>,
    holding: watch::Sender<bool>,
    begin_sent: Notify,
}

#[derive(Default)]
struct Sent {
    bytes: Vec<u8>,
    hold_next_begin: bool,
}

impl Proxy {
    async fn start(server: String) -> (Arc<Self>, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        let proxy = Arc::new(Self {
            sent: Mutex::default(),
            holding: watch::Sender::new(false),
            begin_sent: Notify::new(),
        });
        let accepting = Arc::clone(&proxy);
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let server = TcpStream::connect(&server).await.expect("server");
                let (from_client, to_client) = client.into_split();
                let (from_server, to_server) = server.into_split();
                tokio::spawn(Arc::clone(&accepting).requests(from_client, to_server));
                tokio::spawn(Arc::clone(&accepting).answers(from_server, to_client));
            }
        });
        (proxy, address)
    }

    async fn requests(
        self: Arc<Self>,
        mut client: tokio::net::tcp::OwnedReadHalf,
        mut server: tokio::net::tcp::OwnedWriteHalf,
    ) {
        let mut buffer = vec![0; 65_536];
        while let Ok(read @ 1..) = client.read(&mut buffer).await {
            let hold = {
                let mut sent = self.sent.lock().expect("sent");
                sent.bytes.extend_from_slice(&buffer[..read]);
                let hold = sent.hold_next_begin && position(&sent.bytes, "BEGIN").is_some();
                sent.hold_next_begin &= !hold;
                hold
            };
            // Before the server sees it, so its answer cannot slip through.
            if hold {
                self.holding.send_replace(true);
            }
            if server.write_all(&buffer[..read]).await.is_err() {
                return;
            }
            if hold {
                self.begin_sent.notify_one();
            }
        }
    }

    async fn answers(
        self: Arc<Self>,
        mut server: tokio::net::tcp::OwnedReadHalf,
        mut client: tokio::net::tcp::OwnedWriteHalf,
    ) {
        let mut holding = self.holding.subscribe();
        let mut buffer = vec![0; 65_536];
        while let Ok(read @ 1..) = server.read(&mut buffer).await {
            holding.wait_for(|holding| !holding).await.expect("proxy");
            if client.write_all(&buffer[..read]).await.is_err() {
                return;
            }
        }
    }

    /// Drops `begin` while the answer to its BEGIN is held back, then lets the answer through.
    async fn drop_waiting(&self, begin: impl Future) {
        *self.sent.lock().expect("sent") = Sent {
            bytes: Vec::new(),
            hold_next_begin: true,
        };
        tokio::select! {
            () = self.begin_sent.notified() => {}
            _ = begin => panic!("begin finished before its answer"),
        }
        self.holding.send_replace(false);
    }
}

fn position(bytes: &[u8], text: &str) -> Option<usize> {
    bytes
        .windows(text.len())
        .position(|window| window == text.as_bytes())
}

async fn a_dropped_begin_rolls_back(url: &str, options: &str) {
    let (credentials, location) = url.rsplit_once('@').expect("credentials");
    let (server, database) = location.split_once('/').expect("database");
    let (proxy, address) = Proxy::start(server.to_owned()).await;
    let handles = (DatabaseConfig {
        url: format!("{credentials}@{address}/{database}{options}")
            .as_str()
            .into(),
        pool_size: 1,
        retry_count: 0,
    })
    .opener()
    .open()
    .await
    .expect("connect");
    let db = handles.writer();

    // Each round has its own next statement: a repeated one is prepared and its text not sent.
    for (snapshot, next_use) in [(false, "SELECT 4711"), (true, "SELECT 4712")] {
        if snapshot {
            proxy
                .drop_waiting(with_read_snapshot(db, async |_snapshot| {
                    Ok::<_, aster_forge_db::DbError>(())
                }))
                .await;
        } else {
            proxy.drop_waiting(begin_write(db)).await;
        }
        // The pool has one connection, so this is its next use.
        db.execute_sql(next_use).await.expect("next use");
        let sent = std::mem::take(&mut proxy.sent.lock().expect("sent").bytes);
        let rollback = position(&sent, "ROLLBACK");
        let next = position(&sent, next_use).expect("the next use was sent");
        assert!(
            rollback.is_some_and(|rollback| rollback < next),
            "no ROLLBACK before the next use (snapshot: {snapshot})"
        );
    }
    handles.close().await.expect("close");
}

fn suite() -> TestContainerSuite {
    TestContainerSuite::new("asterforge-db-transactions")
}

#[tokio::test]
async fn mysql_dropped_begin_rolls_back() {
    let database = MysqlTestContainer::start(&suite())
        .await
        .create_database("dropped_begin")
        .await;
    // The proxy reads the statements, so no TLS.
    a_dropped_begin_rolls_back(database.url(), "?ssl-mode=DISABLED").await;
    database.cleanup().await;
}

#[tokio::test]
async fn postgres_dropped_begin_rolls_back() {
    let database = PostgresTestContainer::start(&suite())
        .await
        .create_database("dropped_begin")
        .await;
    a_dropped_begin_rolls_back(database.url(), "?sslmode=disable").await;
    database.cleanup().await;
}
