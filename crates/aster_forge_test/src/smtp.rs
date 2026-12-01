//! Shared Mailpit container for integration tests.

use crate::lifecycle::{ContainerSpec, PublishedPorts, ensure_shared};
use crate::state::{ContainerLease, ContainerStateLock};
use crate::suite::TestContainerSuite;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

const SMTP_PORT: u16 = 1025;
const API_PORT: u16 = 8025;

/// The suite's reusable Mailpit SMTP/API container.
///
/// Unlike the database and Redis containers, Mailpit is shared per suite rather than per
/// checkout: [`Self::clear_messages`] and [`Self::message_count`] act on the whole mailbox, so
/// suites never see or clear each other's mail. Tests of one suite still share the mailbox.
pub struct SmtpTestContainer {
    smtp_address: SocketAddr,
    api_base_url: String,
    client: aster_forge_http::HttpClient,
    _lease: ContainerLease,
}

impl SmtpTestContainer {
    /// Starts or reuses the suite's Mailpit container once both SMTP and the HTTP API are
    /// ready. A reused container that is stopped or lost a port mapping is restarted in place
    /// while test processes are registered on it, and recreated when none are. A running
    /// container that does not answer is recreated only without registered processes;
    /// otherwise startup panics and names them.
    ///
    /// # Panics
    ///
    /// Panics when shared state, Docker, container startup, or SMTP/API readiness fails.
    pub async fn start(suite: &TestContainerSuite) -> Self {
        let lock = ContainerStateLock::acquire(suite, "mailpit");
        let mut state = lock.load();
        let _ = state.prune_stale_before_current_execution();
        state.register_current_process();
        lock.save(&state);
        drop(lock);

        let client = aster_forge_http::HttpClient::builder()
            .build()
            .expect("test HTTP client");
        let spec = ContainerSpec {
            backend: "mailpit",
            image: "axllent/mailpit",
            tag: "v1.21.8",
            ports: vec![SMTP_PORT, API_PORT],
            env: Vec::new(),
            cmd: Vec::new(),
            shm_size: None,
            // Clearing and counting messages act on the whole mailbox, so each suite gets its
            // own: a shared mailbox would let one suite's clear erase another suite's mail.
            partition: Some(mailbox_partition(suite.name())),
        };
        let ports = ensure_shared(suite.checkout(), &spec, |ports: PublishedPorts| {
            let client = client.clone();
            async move {
                let smtp_address = smtp_address(&ports);
                let smtp_ready = tokio::task::spawn_blocking(move || smtp_greets(smtp_address))
                    .await
                    .unwrap_or(false);
                smtp_ready
                    && client
                        .get(format!("{}/api/v1/messages", api_base_url(&ports)))
                        .send()
                        .await
                        .is_ok_and(|response| response.status().is_success())
            }
        })
        .await
        .ports;

        Self {
            smtp_address: smtp_address(&ports),
            api_base_url: api_base_url(&ports),
            client,
            _lease: ContainerLease::new(suite.clone(), "mailpit"),
        }
    }

    /// Returns the SMTP endpoint host and port.
    #[must_use]
    pub fn smtp_address(&self) -> SocketAddr {
        self.smtp_address
    }

    /// Deletes all messages currently stored by Mailpit.
    ///
    /// # Panics
    ///
    /// Panics when the HTTP request fails or Mailpit returns a non-success status.
    pub async fn clear_messages(&self) {
        let response = self
            .client
            .delete(format!("{}/api/v1/messages", self.api_base_url))
            .send()
            .await
            .expect("failed to clear Mailpit messages");
        assert!(
            response.status().is_success(),
            "Mailpit message cleanup failed with {}",
            response.status()
        );
    }

    /// Returns the number of messages currently stored by Mailpit.
    ///
    /// # Panics
    ///
    /// Panics when the HTTP request fails, the response is unsuccessful or invalid JSON, or the
    /// response omits its numeric `total` field.
    pub async fn message_count(&self) -> u64 {
        let response = self
            .client
            .get(format!("{}/api/v1/messages", self.api_base_url))
            .send()
            .await
            .expect("failed to query Mailpit messages");
        let status = response.status();
        let body: serde_json::Value = response
            .json()
            .await
            .expect("failed to decode Mailpit messages response");
        assert!(status.is_success(), "Mailpit API failed: {body}");
        body["total"]
            .as_u64()
            .expect("Mailpit response should include total")
    }
}

fn smtp_address(ports: &PublishedPorts) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], ports.host_port(SMTP_PORT)))
}

fn api_base_url(ports: &PublishedPorts) -> String {
    format!("http://127.0.0.1:{}", ports.host_port(API_PORT))
}

/// Bounded, readable partition id for a suite's mailbox.
///
/// Suite names are unbounded, but the partition becomes part of a container name and of the
/// lifecycle lock file name; a 24-character prefix plus the full 64-bit hash of the whole name
/// keeps both short and makes distinct suites collide only with negligible probability.
fn mailbox_partition(suite: &str) -> String {
    let prefix = suite.chars().take(24).collect::<String>();
    format!(
        "{}-{}",
        prefix.trim_end_matches('-'),
        crate::suite::stable_hash(suite.as_bytes())
    )
}

/// Completes a minimal SMTP exchange: a `220` greeting, then `QUIT` answered by `221`.
///
/// An accepted TCP connection alone is not readiness: the listener can accept before the SMTP
/// service answers.
fn smtp_greets(address: SocketAddr) -> bool {
    smtp_greets_within(address, Duration::from_secs(5))
}

/// [`smtp_greets`] with an explicit total budget. Every socket operation gets only the time
/// that is left, reply lines are length-limited, and the number of continuation lines is
/// bounded, so a server that trickles bytes without a newline cannot hold the blocking thread
/// past the budget.
fn smtp_greets_within(address: SocketAddr, total: Duration) -> bool {
    let deadline = std::time::Instant::now() + total;
    let remaining = || {
        deadline
            .checked_duration_since(std::time::Instant::now())
            .filter(|left| !left.is_zero())
    };
    let Some(budget) = remaining() else {
        return false;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&address, budget) else {
        return false;
    };
    smtp_exchange(&mut stream, &remaining)
}

/// A byte stream whose blocking reads and writes can be bounded, as a socket's can.
trait BoundedStream: Read + Write {
    fn bound_reads(&mut self, timeout: Duration) -> std::io::Result<()>;
    fn bound_writes(&mut self, timeout: Duration) -> std::io::Result<()>;
}

impl BoundedStream for TcpStream {
    fn bound_reads(&mut self, timeout: Duration) -> std::io::Result<()> {
        self.set_read_timeout(Some(timeout))
    }

    fn bound_writes(&mut self, timeout: Duration) -> std::io::Result<()> {
        self.set_write_timeout(Some(timeout))
    }
}

/// The greeting and `QUIT` exchange of [`smtp_greets_within`] over an open stream.
fn smtp_exchange(
    stream: &mut impl BoundedStream,
    remaining: &impl Fn() -> Option<Duration>,
) -> bool {
    let mut pending = Vec::new();
    let reply = |stream: &mut _, pending: &mut Vec<u8>, code: &str| {
        for _ in 0..MAX_REPLY_LINES {
            let Some(line) = read_reply_line(stream, pending, remaining) else {
                return false;
            };
            match smtp_reply_line(&line, code) {
                Some(true) => return true,
                Some(false) => {}
                None => return false,
            }
        }
        false
    };
    // Bytes already buffered after the greeting were sent before `QUIT`: they cannot be its
    // answer, so a server that does not wait for the command fails the probe.
    if !reply(stream, &mut pending, "220") || !pending.is_empty() {
        return false;
    }
    let Some(budget) = remaining() else {
        return false;
    };
    stream.bound_writes(budget).is_ok()
        && stream.write_all(b"QUIT\r\n").is_ok()
        && reply(stream, &mut pending, "221")
}

/// Maximum continuation lines accepted in one reply.
const MAX_REPLY_LINES: usize = 32;
/// RFC 5321 limits a reply line to 512 octets including CRLF.
const MAX_REPLY_LINE_BYTES: usize = 512;

/// Reads one CRLF- or LF-terminated line, bounding every socket read by the remaining budget.
fn read_reply_line(
    stream: &mut impl BoundedStream,
    pending: &mut Vec<u8>,
    remaining: &impl Fn() -> Option<Duration>,
) -> Option<String> {
    loop {
        if let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
            // The limit covers the whole line, including one that arrives in a single read.
            if end + 1 > MAX_REPLY_LINE_BYTES {
                return None;
            }
            let line = pending.drain(..=end).collect::<Vec<_>>();
            return String::from_utf8(line).ok();
        }
        if pending.len() >= MAX_REPLY_LINE_BYTES {
            return None;
        }
        stream.bound_reads(remaining()?).ok()?;
        let mut chunk = [0_u8; 256];
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(read) => pending.extend_from_slice(&chunk[..read]),
        }
    }
}

/// Classifies one reply line for `code`: `Some(true)` for the final line (`220 ...` or a bare
/// `220`), `Some(false)` for a continuation (`220-...`), and `None` for anything else.
fn smtp_reply_line(line: &str, code: &str) -> Option<bool> {
    let line = line
        .strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .unwrap_or(line);
    let rest = line.strip_prefix(code)?;
    if rest.is_empty() {
        return Some(true);
    }
    match rest.as_bytes()[0] {
        b'-' => Some(false),
        b' ' => Some(true),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{mailbox_partition, smtp_greets_within, smtp_reply_line};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    /// Serves one connection with `serve` on a loopback port.
    fn fake_server(
        serve: impl FnOnce(std::net::TcpStream) + Send + 'static,
    ) -> std::net::SocketAddr {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                serve(stream);
            }
        });
        address
    }

    #[test]
    fn smtp_probe_completes_a_greeting_and_quit() {
        let address = fake_server(|mut stream| {
            stream.write_all(b"220-mailpit\r\n220 ready\r\n").unwrap();
            let mut quit = [0_u8; 6];
            stream.read_exact(&mut quit).unwrap();
            assert_eq!(&quit, b"QUIT\r\n");
            stream.write_all(b"221 bye\r\n").unwrap();
        });
        assert!(smtp_greets_within(address, Duration::from_secs(2)));
    }

    /// A scripted server: each read returns the next chunk, and chunks after the first are
    /// only available once `QUIT` was written (reads time out before that).
    struct Scripted {
        chunks: std::collections::VecDeque<&'static [u8]>,
        written: Vec<u8>,
        first: bool,
    }

    impl Read for Scripted {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if !self.first && self.written != b"QUIT\r\n" {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            self.first = false;
            let chunk = self.chunks.pop_front().unwrap_or_default();
            buffer[..chunk.len()].copy_from_slice(chunk);
            Ok(chunk.len())
        }
    }

    impl Write for Scripted {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.written.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl super::BoundedStream for Scripted {
        fn bound_reads(&mut self, _: Duration) -> std::io::Result<()> {
            Ok(())
        }

        fn bound_writes(&mut self, _: Duration) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn exchange(chunks: &[&'static [u8]]) -> bool {
        let mut server = Scripted {
            chunks: chunks.iter().copied().collect(),
            written: Vec::new(),
            first: true,
        };
        super::smtp_exchange(&mut server, &|| Some(Duration::from_secs(1)))
    }

    #[test]
    fn smtp_probe_rejects_a_221_sent_before_quit() {
        assert!(exchange(&[b"220 ready\r\n", b"221 bye\r\n"]));
        assert!(
            !exchange(&[b"220 ready\r\n221 bye\r\n"]),
            "a 221 buffered with the greeting is not an answer to QUIT"
        );
    }

    #[test]
    fn smtp_probe_enforces_the_reply_line_limit_on_a_complete_exchange() {
        // A greeting of `len` bytes including CRLF, followed by a valid QUIT/221 exchange, so
        // only the length limit can make the probe fail.
        let probe = |len: usize| {
            let address = fake_server(move |mut stream| {
                let line = format!("220 {}\r\n", "x".repeat(len - 6));
                assert_eq!(line.len(), len);
                if stream.write_all(line.as_bytes()).is_err() {
                    return;
                }
                let mut quit = [0_u8; 6];
                if stream.read_exact(&mut quit).is_ok() && &quit == b"QUIT\r\n" {
                    let _ = stream.write_all(b"221 bye\r\n");
                }
            });
            smtp_greets_within(address, Duration::from_secs(2))
        };
        assert!(probe(512), "a 512-byte reply line is within RFC 5321");
        assert!(!probe(513), "a 513-byte reply line exceeds the limit");
    }

    #[test]
    fn smtp_probe_gives_up_on_a_trickle_without_newline() {
        let address = fake_server(|mut stream| {
            // One byte every 20ms, never a newline: each read succeeds, the line never ends.
            for _ in 0..200 {
                if stream.write_all(b"2").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let started = Instant::now();
        assert!(!smtp_greets_within(address, Duration::from_millis(300)));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the budget must bound the probe"
        );
    }

    #[test]
    fn smtp_reply_lines_require_the_full_code_and_separator() {
        assert_eq!(smtp_reply_line("220 mailpit ESMTP\r\n", "220"), Some(true));
        assert_eq!(smtp_reply_line("220\r\n", "220"), Some(true));
        assert_eq!(smtp_reply_line("220-first\r\n", "220"), Some(false));
        assert_eq!(smtp_reply_line("220broken\r\n", "220"), None);
        assert_eq!(smtp_reply_line("220\rgarbage\n", "220"), None);
        assert_eq!(smtp_reply_line("221 bye\r\n", "220"), None);
    }

    #[test]
    fn mailbox_partitions_are_bounded_and_distinct() {
        let long = "a".repeat(200);
        let partition = mailbox_partition(&long);
        assert!(partition.len() <= 41);
        assert_ne!(partition, mailbox_partition(&"a".repeat(201)));
        assert!(
            mailbox_partition("asterdrive-multi-primary").starts_with("asterdrive-multi-primar")
        );
    }
}
