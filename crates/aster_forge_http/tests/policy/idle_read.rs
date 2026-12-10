//! The idle-read timer bounds each wait for the next read, never the whole download (#633).
//!
//! Deterministic: the test runs on a paused tokio clock that moves only when the test calls
//! `tokio::time::advance`. The origin is a blocking server inside `spawn_blocking`, and a running
//! blocking task keeps the paused clock from auto-advancing while the test waits for real socket
//! I/O (tokio documents this under `tokio::time::pause`). Every byte is written when the test asks
//! for it, so the elapsed time the client sees is exactly the time the test advanced, whatever the
//! machine's load.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

/// The idle-read timer the tests configure.
const READ_TIMEOUT: Duration = Duration::from_millis(100);

/// [`READ_TIMEOUT`] less 1 ms: the longest wait the timer still allows.
const JUST_WITHIN: Duration = Duration::from_millis(99);

/// An origin that answers one request with `Content-Length: body.len()` headers, then writes the
/// body one byte per message on the returned sender; dropping the sender ends the exchange.
struct ScriptedOrigin {
    url: String,
    next_byte: mpsc::Sender<()>,
    server: tokio::task::JoinHandle<()>,
}

impl ScriptedOrigin {
    fn start(body: &'static [u8]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (next_byte, commands) = mpsc::channel::<()>();
        let server = tokio::task::spawn_blocking(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buf = [0; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let len = socket.read(&mut buf).unwrap();
                assert!(len > 0, "the request ended before its headers");
                request.extend_from_slice(&buf[..len]);
            }
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            socket.flush().unwrap();
            for byte in body {
                if commands.recv().is_err() {
                    return;
                }
                socket.write_all(&[*byte]).unwrap();
                socket.flush().unwrap();
            }
            // Hold the connection (and the clock) until the test is done.
            while commands.recv().is_ok() {}
        });
        Self {
            url,
            next_byte,
            server,
        }
    }

    fn write_next_byte(&self) {
        self.next_byte.send(()).unwrap();
    }

    async fn finish(self) {
        drop(self.next_byte);
        self.server.await.unwrap();
    }
}

fn client() -> aster_forge_http::HttpClient {
    super::support::builder()
        .no_proxy()
        .without_total_timeout()
        .read_timeout(READ_TIMEOUT)
        .build()
        .unwrap()
}

/// A body whose bytes come in slower than a whole-download deadline would allow, but each well
/// within the idle-read timer, is read to the end: 4 bytes 60 ms apart is 180 ms after the first
/// read, past 100 ms, while no single wait exceeds 60 ms.
#[tokio::test(start_paused = true)]
async fn a_slow_body_with_short_gaps_is_read_to_the_end() {
    let origin = ScriptedOrigin::start(b"body");
    let mut response = client().get(&origin.url).send().await.unwrap();
    let start = tokio::time::Instant::now();
    let mut body = Vec::new();
    for index in 0..4 {
        if index > 0 {
            tokio::time::advance(Duration::from_millis(60)).await;
        }
        origin.write_next_byte();
        let chunk = response
            .chunk()
            .await
            .unwrap_or_else(|error| panic!("byte {index} after {:?}: {error}", start.elapsed()))
            .expect("a byte");
        body.extend_from_slice(&chunk);
    }
    assert_eq!(body, b"body");
    assert_eq!(start.elapsed(), Duration::from_millis(180));
    assert!(response.chunk().await.unwrap().is_none(), "the body ends");
    origin.finish().await;
}

/// A body that stops is a timeout once one wait for the next read passes the idle-read timer,
/// and not before.
#[tokio::test(start_paused = true)]
async fn a_stalled_body_times_out_after_the_idle_read_timer() {
    let origin = ScriptedOrigin::start(b"body");
    let mut response = client().get(&origin.url).send().await.unwrap();
    origin.write_next_byte();
    assert_eq!(&response.chunk().await.unwrap().unwrap()[..], b"b");
    // Nothing more comes. Each check polls the next read once: pending while the wait is within
    // the timer, a timeout once it is past it.
    let mut next = Box::pin(response.chunk());
    let mut context = Context::from_waker(Waker::noop());
    assert!(next.as_mut().poll(&mut context).is_pending(), "no wait yet");
    tokio::time::advance(JUST_WITHIN).await;
    assert!(
        next.as_mut().poll(&mut context).is_pending(),
        "1 ms short of the timer"
    );
    tokio::time::advance(Duration::from_millis(1)).await;
    let Poll::Ready(Err(error)) = next.as_mut().poll(&mut context) else {
        panic!("the idle-read timer elapsed, but the read did not fail");
    };
    assert!(error.is_timeout(), "{error}");
    drop(next);
    origin.finish().await;
}
