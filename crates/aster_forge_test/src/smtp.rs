//! Shared Mailpit container for integration tests.

use crate::lifecycle::{ContainerSpec, PublishedPorts, ensure_shared};
use crate::state::{ContainerLease, ContainerStateLock};
use crate::suite::TestContainerSuite;
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

const SMTP_PORT: u16 = 1025;
const API_PORT: u16 = 8025;

/// The checkout's reusable Mailpit SMTP/API container.
///
/// Every suite of the checkout shares the mailbox, so [`Self::clear_messages`] and
/// [`Self::message_count`] observe messages from concurrent tests of other suites as well.
pub struct SmtpTestContainer {
    smtp_address: SocketAddr,
    api_base_url: String,
    client: aster_forge_http::HttpClient,
    _lease: ContainerLease,
}

impl SmtpTestContainer {
    /// Starts or reuses the checkout's Mailpit container once both SMTP and the HTTP API are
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
        };
        let ports = ensure_shared(suite.checkout(), &spec, |ports: PublishedPorts| {
            let client = client.clone();
            async move {
                let smtp_address = smtp_address(&ports);
                let smtp_ready = tokio::task::spawn_blocking(move || {
                    TcpStream::connect_timeout(&smtp_address, Duration::from_millis(500)).is_ok()
                })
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
