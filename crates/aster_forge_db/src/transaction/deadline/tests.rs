//! The cancel's task is stopped at the grace period's end and when it is dropped (#844): a cancel
//! sent later could reach whichever transaction runs on the session next. The cancel connects to
//! a listener that takes the connection and never answers, so it waits until it is stopped, and
//! its connection closes when its future is dropped.

use super::{CancelError, CancelTask, Session};
use sea_orm::sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use std::time::Duration;
use tokio::io::AsyncReadExt as _;
use tokio::net::{TcpListener, TcpStream};

/// A bound on waits that end at once when the task is stopped.
const BOUND: Duration = Duration::from_secs(10);

/// A cancel's task waiting for the server's first answer, and the server's end of its connection.
async fn waiting_cancel() -> (CancelTask, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("address").port();
    // Lazy: the pool itself never connects; only the cancel's own connection does.
    let pool = PgPoolOptions::new().connect_lazy_with(
        PgConnectOptions::new()
            .host("127.0.0.1")
            .port(port)
            .username("forge"),
    );
    let db = sea_orm::SqlxPostgresConnector::from_sqlx_postgres_pool(pool);
    let task = CancelTask::start(Session::Postgres(1), &db);
    let (mut server, _) = tokio::time::timeout(BOUND, listener.accept())
        .await
        .expect("the cancel connects")
        .expect("accept");
    let mut first = [0_u8; 8];
    let read = tokio::time::timeout(BOUND, server.read(&mut first))
        .await
        .expect("the cancel speaks first")
        .expect("read");
    assert!(read > 0, "the cancel sends its first message");
    (task, server)
}

/// The cancel's connection closes: its future was dropped, and nothing more can be sent.
async fn closed(mut server: TcpStream) {
    let mut rest = [0_u8; 512];
    tokio::time::timeout(BOUND, async {
        while server.read(&mut rest).await.expect("read") > 0 {}
    })
    .await
    .expect("the cancel's connection closes once its task is stopped");
}

#[tokio::test]
async fn a_cancel_past_the_grace_period_is_stopped() {
    let (task, server) = waiting_cancel().await;
    let answer = task.within(tokio::time::Instant::now()).await;
    assert!(matches!(answer, Err(CancelError::Late)), "{answer:?}");
    closed(server).await;
}

#[tokio::test]
async fn a_dropped_cancel_is_stopped() {
    let (task, server) = waiting_cancel().await;
    drop(task);
    closed(server).await;
}
