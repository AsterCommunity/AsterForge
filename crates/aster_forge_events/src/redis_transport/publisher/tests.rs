//! The kept connection against a minimal Redis on a local socket, which counts connections and
//! can go silent, hang up or refuse `PUBLISH` on the ones it already has.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use super::{MAX_AGE, Publisher};

const ANSWER: u8 = 0;
/// Read the command and never reply: a peer that went away without closing the connection.
const SILENT: u8 = 1;
const HANG_UP: u8 = 2;
const REFUSE: u8 = 3;

struct FakeRedis {
    publisher: Publisher,
    connections: Arc<AtomicUsize>,
    published: Arc<AtomicUsize>,
    /// How connections accepted before the last [`Self::existing_connections`] call answer.
    old_behavior: Arc<AtomicU8>,
    /// Connections numbered below this are old.
    first_new: Arc<AtomicUsize>,
}

impl FakeRedis {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("address").port();
        let client = redis::Client::open(format!("redis://127.0.0.1:{port}/0")).expect("client");
        let redis = Self {
            publisher: Publisher::new(client),
            connections: Arc::default(),
            published: Arc::default(),
            old_behavior: Arc::default(),
            first_new: Arc::default(),
        };
        let (connections, published) = (redis.connections.clone(), redis.published.clone());
        let (old_behavior, first_new) = (redis.old_behavior.clone(), redis.first_new.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let number = connections.fetch_add(1, Ordering::SeqCst);
                let (published, old_behavior, first_new) =
                    (published.clone(), old_behavior.clone(), first_new.clone());
                tokio::spawn(serve(stream, published, move || {
                    if number < first_new.load(Ordering::SeqCst) {
                        old_behavior.load(Ordering::SeqCst)
                    } else {
                        ANSWER
                    }
                }));
            }
        });
        redis
    }

    /// From now on every connection already open behaves as `behavior`; new ones answer.
    fn existing_connections(&self, behavior: u8) {
        self.old_behavior.store(behavior, Ordering::SeqCst);
        self.first_new
            .store(self.connections.load(Ordering::SeqCst), Ordering::SeqCst);
    }

    async fn publish(&self) -> redis::RedisResult<()> {
        self.publisher.publish("channel", "payload").await
    }

    /// Connections accepted and payloads published so far.
    fn counts(&self) -> (usize, usize) {
        (
            self.connections.load(Ordering::SeqCst),
            self.published.load(Ordering::SeqCst),
        )
    }
}

/// Answers `PUBLISH` with 1 and everything else (the client's setup) with `OK`.
async fn serve(stream: TcpStream, published: Arc<AtomicUsize>, behavior: impl Fn() -> u8) {
    let mut stream = BufReader::new(stream);
    while let Some(command) = read_command(&mut stream).await {
        let publish = command.eq_ignore_ascii_case(b"PUBLISH");
        let reply: &[u8] = match behavior() {
            SILENT => continue,
            HANG_UP => return,
            REFUSE if publish => b"-NOPERM refused\r\n",
            _ if publish => {
                published.fetch_add(1, Ordering::SeqCst);
                b":1\r\n"
            }
            _ => b"+OK\r\n",
        };
        if stream.write_all(reply).await.is_err() {
            return;
        }
    }
}

/// Reads one command (a RESP array of bulk strings) and returns its name.
async fn read_command(stream: &mut BufReader<TcpStream>) -> Option<Vec<u8>> {
    let arguments = read_length(stream).await?;
    let mut name = None;
    for _ in 0..arguments {
        let length = read_length(stream).await?;
        let mut argument = vec![0; length + 2];
        stream.read_exact(&mut argument).await.ok()?;
        argument.truncate(length);
        name.get_or_insert(argument);
    }
    name
}

/// Reads a `*<n>` or `$<n>` line.
async fn read_length(stream: &mut BufReader<TcpStream>) -> Option<usize> {
    let mut line = String::new();
    stream.read_line(&mut line).await.ok()?;
    line.get(1..)?.trim_end().parse().ok()
}

#[tokio::test]
async fn publishes_share_one_connection() {
    let redis = FakeRedis::start().await;
    for _ in 0..5 {
        redis.publish().await.expect("publish");
    }
    let clone = redis.publisher.clone();
    clone.publish("channel", "payload").await.expect("publish");
    assert_eq!(redis.counts(), (1, 6));
}

/// A kept connection that fails, however it fails, costs no event: the payload goes out on a new
/// connection, which is then the kept one.
#[tokio::test]
async fn a_failed_kept_connection_is_replaced_and_the_event_published() {
    for behavior in [HANG_UP, SILENT, REFUSE] {
        let redis = FakeRedis::start().await;
        redis.publish().await.expect("publish");
        redis.existing_connections(behavior);
        redis
            .publish()
            .await
            .expect("published on a new connection");
        assert_eq!(redis.counts(), (2, 2), "behavior {behavior}");
        redis.publish().await.expect("publish");
        assert_eq!(redis.counts(), (2, 3), "behavior {behavior}");
    }
}

/// A failure on a new connection is final, and that connection is not kept.
#[tokio::test]
async fn a_failure_on_a_new_connection_is_returned() {
    let redis = FakeRedis::start().await;
    redis.old_behavior.store(REFUSE, Ordering::SeqCst);
    redis.first_new.store(usize::MAX, Ordering::SeqCst);
    redis.publish().await.expect_err("refused");
    assert_eq!(redis.counts(), (1, 0));
    redis.publish().await.expect_err("refused");
    assert_eq!(redis.counts(), (2, 0), "a new connection, tried once");
}

/// A connection is replaced at its maximum age though it still answers: it may lead to a primary
/// that a failover demoted.
#[tokio::test]
async fn a_kept_connection_is_replaced_at_its_maximum_age() {
    // Time stands still only while it is moved: the sockets need the real clock.
    async fn advance(duration: std::time::Duration) {
        tokio::time::pause();
        tokio::time::advance(duration).await;
        tokio::time::resume();
    }
    let redis = FakeRedis::start().await;
    redis.publish().await.expect("publish");
    advance(MAX_AGE / 2).await;
    redis.publish().await.expect("publish");
    assert_eq!(redis.counts(), (1, 2), "half its age");
    // Use does not make it younger.
    advance(MAX_AGE / 2).await;
    redis.publish().await.expect("publish");
    assert_eq!(redis.counts(), (2, 3), "its full age");
    redis.publish().await.expect("publish");
    assert_eq!(redis.counts(), (2, 4), "the new one is kept");
}

/// A caller that stops waiting for a publish on the kept connection drops that connection: the
/// next publish opens a new one.
#[tokio::test]
async fn a_cancelled_publish_drops_the_kept_connection() {
    let redis = FakeRedis::start().await;
    redis.publish().await.expect("publish");
    // Polled once, then dropped: it took the kept connection and waited for the answer.
    let cancelled = futures::FutureExt::now_or_never(redis.publish());
    assert!(cancelled.is_none(), "{cancelled:?}");
    redis.publish().await.expect("publish");
    let (connections, _) = redis.counts();
    assert_eq!(connections, 2);
}

/// A kept peer that reads the command and never answers is bounded by the operation timeout,
/// and its payload still goes out on a new connection: the timeout is just another failure in
/// the existing forget-and-republish path.
#[tokio::test]
async fn a_silent_kept_connection_times_out_and_the_event_is_published_on_a_new_one() {
    let redis = FakeRedis::start().await;
    redis.publish().await.expect("publish");
    redis.existing_connections(SILENT);
    redis
        .publish()
        .await
        .expect("the timed-out attempt is republished on a new connection");
    // Two connections were opened and both carries a delivered publish: the first before the
    // peer went silent, the republish on the fresh one after the timeout.
    assert_eq!(redis.counts(), (2, 2));
}

/// A peer that never answers on either attempt is a bounded failure, not a hung publish: two
/// connections are tried once each, no event is reported delivered, and neither connection is
/// kept.
#[tokio::test]
async fn a_peer_that_never_answers_is_a_bounded_failure() {
    let redis = FakeRedis::start().await;
    redis.old_behavior.store(SILENT, Ordering::SeqCst);
    redis.first_new.store(usize::MAX, Ordering::SeqCst);
    redis
        .publish()
        .await
        .expect_err("the first attempt times out");
    redis.publish().await.expect_err("so does the second");
    assert_eq!(redis.counts(), (2, 0));
}
