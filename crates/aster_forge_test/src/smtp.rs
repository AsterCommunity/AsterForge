//! Shared Mailpit container for integration tests.

use crate::lifecycle::{ContainerSpec, PublishedPorts, ensure_shared};
use crate::state::{ContainerLease, ContainerStateLock};
use crate::suite::TestContainerSuite;
use std::io::{BufRead, BufReader, Write};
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
    /// ready. A reused container that is stopped, lost a port mapping, or does not answer is
    /// recreated.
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
        .await;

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
/// lifecycle lock file name; a prefix plus a hash of the full name keeps both short and unique.
fn mailbox_partition(suite: &str) -> String {
    let prefix = suite.chars().take(24).collect::<String>();
    format!(
        "{}-{}",
        prefix.trim_end_matches('-'),
        &crate::suite::stable_hash(suite.as_bytes())[..8]
    )
}

/// Completes a minimal SMTP exchange: a `220` greeting, then `QUIT` answered by `221`.
///
/// An accepted TCP connection alone is not readiness: the listener can accept before the SMTP
/// service answers. The whole exchange is bounded in time and reply lines, so a server that
/// keeps sending continuation lines cannot hold the blocking thread.
fn smtp_greets(address: SocketAddr) -> bool {
    const STEP_TIMEOUT: Duration = Duration::from_secs(2);
    const TOTAL_TIMEOUT: Duration = Duration::from_secs(5);
    const MAX_REPLY_LINES: usize = 32;
    let started = std::time::Instant::now();
    let Ok(stream) = TcpStream::connect_timeout(&address, STEP_TIMEOUT) else {
        return false;
    };
    if stream.set_read_timeout(Some(STEP_TIMEOUT)).is_err()
        || stream.set_write_timeout(Some(STEP_TIMEOUT)).is_err()
    {
        return false;
    }
    let Ok(mut writer) = stream.try_clone() else {
        return false;
    };
    let mut reader = BufReader::new(stream);
    let mut reply = |code: &str| {
        let mut line = String::new();
        for _ in 0..MAX_REPLY_LINES {
            if started.elapsed() >= TOTAL_TIMEOUT {
                return false;
            }
            line.clear();
            if !matches!(reader.read_line(&mut line), Ok(read) if read > 0) {
                return false;
            }
            match smtp_reply_line(&line, code) {
                Some(true) => return true,
                Some(false) => {}
                None => return false,
            }
        }
        false
    };
    reply("220") && writer.write_all(b"QUIT\r\n").is_ok() && reply("221")
}

/// Classifies one reply line for `code`: `Some(true)` for the final line (`220 ...` or a bare
/// `220`), `Some(false)` for a continuation (`220-...`), and `None` for anything else.
fn smtp_reply_line(line: &str, code: &str) -> Option<bool> {
    let rest = line.strip_prefix(code)?;
    match rest.as_bytes().first() {
        Some(b'-') => Some(false),
        Some(b' ' | b'\r' | b'\n') | None => Some(true),
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{mailbox_partition, smtp_reply_line};

    #[test]
    fn smtp_reply_lines_require_the_full_code_and_separator() {
        assert_eq!(smtp_reply_line("220 mailpit ESMTP\r\n", "220"), Some(true));
        assert_eq!(smtp_reply_line("220\r\n", "220"), Some(true));
        assert_eq!(smtp_reply_line("220-first\r\n", "220"), Some(false));
        assert_eq!(smtp_reply_line("220broken\r\n", "220"), None);
        assert_eq!(smtp_reply_line("221 bye\r\n", "220"), None);
    }

    #[test]
    fn mailbox_partitions_are_bounded_and_distinct() {
        let long = "a".repeat(200);
        let partition = mailbox_partition(&long);
        assert!(partition.len() <= 33);
        assert_ne!(partition, mailbox_partition(&"a".repeat(201)));
        assert!(
            mailbox_partition("asterdrive-multi-primary").starts_with("asterdrive-multi-primar")
        );
    }
}
