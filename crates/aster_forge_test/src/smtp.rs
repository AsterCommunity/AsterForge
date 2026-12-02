//! Shared Mailpit SMTP service with per-test mailboxes.
//!
//! The Mailpit container is shared by every test process on the machine, so tests never clear or
//! count the whole mailbox. Each test takes a [`Mailbox`]: a unique recipient domain, with message
//! counts and deletion scoped to it through Mailpit's search API.

use std::net::SocketAddr;
use std::time::Duration;

use crate::docker::{ProbeFuture, ServiceCache, ServiceEndpoint, ServiceSpec};

const SMTP_PORT: u16 = 1025;
const API_PORT: u16 = 8025;
/// Search and delete page size.
const PAGE_SIZE: usize = 500;

/// Container configuration of the shared Mailpit service.
#[must_use]
pub fn service_spec() -> ServiceSpec {
    ServiceSpec {
        service: "mailpit",
        image: "axllent/mailpit",
        tag: "v1.21.8",
        // No count-based eviction, which would let other tests' traffic evict this test's mail;
        // age-based retention bounds the store instead.
        cmd: ["--max", "0", "--max-age", "6h"]
            .map(str::to_owned)
            .to_vec(),
        env: Vec::new(),
        ports: vec![SMTP_PORT, API_PORT],
        shm_size: None,
        probe,
    }
}

fn probe(endpoint: ServiceEndpoint) -> ProbeFuture {
    Box::pin(async move {
        let smtp = SocketAddr::from(([127, 0, 0, 1], endpoint.port(SMTP_PORT)));
        tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(smtp))
            .await
            .map_err(|_| "SMTP connect timed out".to_owned())?
            .map_err(|error| format!("SMTP connect: {error}"))?;
        let client = aster_forge_http::HttpClient::builder()
            .build()
            .map_err(|error| format!("HTTP client: {error}"))?;
        let response = client
            .get(format!(
                "http://127.0.0.1:{}/api/v1/messages?limit=1",
                endpoint.port(API_PORT)
            ))
            .send()
            .await
            .map_err(|error| format!("Mailpit API: {error}"))?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(format!("Mailpit API answered {}", response.status()))
        }
    })
}

/// Handle to the machine-wide shared Mailpit service.
#[derive(Clone, Debug)]
pub struct MailpitService {
    smtp_address: SocketAddr,
    api_base_url: String,
}

/// Ensures the shared Mailpit container and returns its handle (cached per process while the
/// container is unchanged).
///
/// # Panics
///
/// Panics when Docker or Mailpit is unusable.
pub async fn mailpit() -> MailpitService {
    static SERVICE: ServiceCache<MailpitService> = ServiceCache::new();
    SERVICE
        .get(&service_spec(), |endpoint| async move {
            MailpitService {
                smtp_address: SocketAddr::from(([127, 0, 0, 1], endpoint.port(SMTP_PORT))),
                api_base_url: format!("http://127.0.0.1:{}", endpoint.port(API_PORT)),
            }
        })
        .await
}

impl MailpitService {
    /// SMTP endpoint (no authentication, no TLS).
    #[must_use]
    pub fn smtp_address(&self) -> SocketAddr {
        self.smtp_address
    }

    /// Base URL of the Mailpit HTTP API.
    #[must_use]
    pub fn api_base_url(&self) -> &str {
        &self.api_base_url
    }

    /// A fresh mailbox for one test.
    #[must_use]
    pub fn mailbox(&self) -> Mailbox {
        let random = uuid::Uuid::new_v4().simple().to_string();
        Mailbox {
            api_base_url: self.api_base_url.clone(),
            domain: format!("t{}.test", &random[..16]),
        }
    }
}

/// A per-test recipient domain on the shared Mailpit server.
///
/// Send test mail to [`Self::address`] recipients; [`Self::message_count`] and
/// [`Self::clear`] only see messages addressed to this domain.
#[derive(Clone, Debug)]
pub struct Mailbox {
    api_base_url: String,
    domain: String,
}

impl Mailbox {
    /// The mailbox's recipient domain, `t<16 hex>.test`.
    #[must_use]
    pub fn domain(&self) -> &str {
        &self.domain
    }

    /// A recipient address in this mailbox.
    #[must_use]
    pub fn address(&self, local_part: &str) -> String {
        format!("{local_part}@{}", self.domain)
    }

    /// Number of messages addressed to this mailbox.
    ///
    /// # Panics
    ///
    /// Panics when the Mailpit API fails or returns an unexpected body.
    pub async fn message_count(&self) -> u64 {
        u64::try_from(self.message_ids().await.len()).unwrap_or(u64::MAX)
    }

    /// Deletes the messages addressed to this mailbox.
    ///
    /// # Panics
    ///
    /// Panics when the Mailpit API fails.
    pub async fn clear(&self) {
        // Collect every matching ID first (from one search response), then delete in batches. An empty ID list would delete the whole mailbox, so it is never sent.
        let ids = self.message_ids().await;
        for batch in ids.chunks(PAGE_SIZE) {
            let response = client()
                .delete(format!("{}/api/v1/messages", self.api_base_url))
                .json(&serde_json::json!({ "IDs": batch }))
                .send()
                .await
                .expect("failed to delete Mailpit messages");
            assert!(
                response.status().is_success(),
                "Mailpit message deletion failed with {}",
                response.status()
            );
        }
    }

    /// IDs of the messages with a recipient address in this mailbox's domain. Mailpit's search
    /// matches substrings of the whole message (display names included), so its results are only
    /// candidates, confirmed against the parsed recipient addresses.
    ///
    /// The IDs always come from one search response that lists every candidate: Mailpit pages by
    /// offset, and an offset goes stale when another mailbox deletes a candidate in between (the
    /// next message moves forward and would be skipped). When the first response does not hold
    /// every candidate, the search is repeated from the start with a limit of the candidate count
    /// it reported, until one response holds them all.
    async fn message_ids(&self) -> Vec<String> {
        self.message_ids_from(PAGE_SIZE).await
    }

    async fn message_ids_from(&self, first_limit: usize) -> Vec<String> {
        let suffix = format!("@{}", self.domain);
        let mut limit = u64::try_from(first_limit).unwrap_or(u64::MAX);
        loop {
            let response = client()
                .get(format!(
                    "{}/api/v1/search?query=%22%40{}%22&start=0&limit={limit}",
                    self.api_base_url, self.domain
                ))
                .send()
                .await
                .expect("failed to search Mailpit messages");
            let status = response.status();
            let body: serde_json::Value = response
                .json()
                .await
                .expect("failed to decode Mailpit search response");
            assert!(status.is_success(), "Mailpit search failed: {body}");
            let messages = body["messages"]
                .as_array()
                .expect("Mailpit search response should list messages");
            let candidates = body["messages_count"]
                .as_u64()
                .expect("Mailpit search response should include messages_count");
            if u64::try_from(messages.len()).unwrap_or(u64::MAX) < candidates {
                crate::pause::point(&format!("smtp.search_again:{}", self.domain)).await;
                limit = candidates;
                continue;
            }
            return messages
                .iter()
                .filter(|message| {
                    ["To", "Cc", "Bcc"].iter().any(|field| {
                        message[field].as_array().is_some_and(|recipients| {
                            recipients.iter().any(|recipient| {
                                recipient["Address"].as_str().is_some_and(|address| {
                                    address.to_ascii_lowercase().ends_with(&suffix)
                                })
                            })
                        })
                    })
                })
                .filter_map(|message| message["ID"].as_str().map(str::to_owned))
                .collect();
        }
    }
}

fn client() -> aster_forge_http::HttpClient {
    aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client")
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    use super::*;

    async fn send(smtp: SocketAddr, to: &str) {
        send_with_body(smtp, to, "body").await;
    }

    async fn send_with_body(smtp: SocketAddr, to: &str, body: &str) {
        let stream = tokio::net::TcpStream::connect(smtp).await.expect("SMTP");
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        for command in [
            String::new(),
            "EHLO forge.test".to_owned(),
            "MAIL FROM:<sender@forge.test>".to_owned(),
            format!("RCPT TO:<{to}>"),
            "DATA".to_owned(),
            format!("To: {to}\r\nSubject: page\r\n\r\n{body}\r\n."),
            "QUIT".to_owned(),
        ] {
            if !command.is_empty() {
                write
                    .write_all(format!("{command}\r\n").as_bytes())
                    .await
                    .expect("SMTP write");
            }
            // Read the (possibly multi-line) reply.
            loop {
                let line = lines.next_line().await.expect("reply").expect("open");
                if line.as_bytes().get(3) != Some(&b'-') {
                    break;
                }
            }
        }
    }

    /// Counting and clearing see every candidate, not just the first page.
    #[tokio::test]
    async fn every_page_is_counted_and_cleared() {
        let service = mailpit().await;
        let mailbox = service.mailbox();
        for index in 0..5 {
            send(
                service.smtp_address(),
                &mailbox.address(&format!("user{index}")),
            )
            .await;
        }
        assert_eq!(mailbox.message_ids_from(2).await.len(), 5);
        mailbox.clear().await;
        assert_eq!(mailbox.message_count().await, 0);
    }

    /// Another mailbox deleting a candidate (a message that only mentions this mailbox's address)
    /// between two searches hides none of this mailbox's messages.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_candidate_deleted_between_searches_hides_nothing() {
        let service = mailpit().await;
        let mailbox = service.mailbox();
        let other = service.mailbox();
        for index in 0..3 {
            send(
                service.smtp_address(),
                &mailbox.address(&format!("user{index}")),
            )
            .await;
        }
        // Newest first, so it sits on the first page of this mailbox's candidates.
        send_with_body(
            service.smtp_address(),
            &other.address("user"),
            &format!("forwarded from {}", mailbox.address("user0")),
        )
        .await;
        let again = crate::pause::Pause::arm(format!("smtp.search_again:{}", mailbox.domain));
        let search = {
            let mailbox = mailbox.clone();
            tokio::spawn(async move { mailbox.message_ids_from(2).await })
        };
        again.reached().await;
        other.clear().await;
        again.release();
        assert_eq!(search.await.expect("search").len(), 3);
        mailbox.clear().await;
        assert_eq!(mailbox.message_count().await, 0);
    }
}
