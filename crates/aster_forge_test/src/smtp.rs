//! Shared Mailpit container for integration tests.

use crate::containers::{ContainerSpec, Endpoint, ensure_shared};
use crate::suite::TestContainerSuite;
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

const SMTP_PORT: u16 = 1025;
const API_PORT: u16 = 8025;

/// Reusable Mailpit SMTP/API container.
pub struct SmtpTestContainer {
    smtp_address: SocketAddr,
    api_base_url: String,
    client: aster_forge_http::HttpClient,
}

fn smtp_address(endpoint: &Endpoint) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], endpoint.host_port(SMTP_PORT)))
}

fn api_base_url(endpoint: &Endpoint) -> String {
    format!("http://127.0.0.1:{}", endpoint.host_port(API_PORT))
}

impl SmtpTestContainer {
    /// Ensures one healthy shared Mailpit container exists for the test suite.
    ///
    /// A reused container must be running, carry the current configuration labels, publish its
    /// declared SMTP and API ports, accept SMTP connections and answer the message API.
    ///
    /// # Panics
    ///
    /// Panics when Docker fails or a freshly created container does not become ready.
    pub async fn start(suite: &TestContainerSuite) -> Self {
        let client = aster_forge_http::HttpClient::builder()
            .build()
            .expect("test HTTP client");
        let spec = ContainerSpec {
            service: "mailpit",
            image: "axllent/mailpit",
            tag: "v1.21.8",
            env: Vec::new(),
            cmd: Vec::new(),
            ports: &[SMTP_PORT, API_PORT],
            shm_size: None,
        };
        let container = ensure_shared(suite, &spec, |endpoint| {
            let client = &client;
            async move {
                TcpStream::connect_timeout(&smtp_address(&endpoint), Duration::from_millis(500))
                    .is_ok()
                    && client
                        .get(format!("{}/api/v1/messages", api_base_url(&endpoint)))
                        .send()
                        .await
                        .is_ok_and(|response| response.status().is_success())
            }
        })
        .await;

        Self {
            smtp_address: smtp_address(&container.endpoint),
            api_base_url: api_base_url(&container.endpoint),
            client,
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
