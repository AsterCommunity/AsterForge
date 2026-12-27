//! A scripted plaintext SMTP peer for tests: it accepts one connection, answers every command
//! with `250` (`221` to `QUIT`, `354` to `DATA`) except the one it was told to refuse, and
//! answers that with a given reply, so lettre returns a real error for it.

#![expect(
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use std::time::Duration;

use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;

use crate::{MailMessage, MailRecipient, MailRuntimeSettings};

/// Text the scripted refusals carry, which must never reach `Display`, `Debug`, logs or
/// `last_error`.
pub(crate) const REPLY_TEXT: &str = "SERVER-SAYS-mailbox-of-victim@example.net-is-full";

/// The recipient the test messages go to, which must never reach logs or `last_error` either.
pub(crate) const RECIPIENT: &str = "victim@example.net";

/// Starts a peer that refuses the first command starting with `command` (`"RCPT"`, `"MAIL"`,
/// ...) with `code`, and returns its port.
pub(crate) async fn refusing_peer(command: &'static str, code: u16) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("address").port();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        if write.write_all(b"220 scripted ESMTP\r\n").await.is_err() {
            return;
        }
        let mut refused = false;
        let mut in_data = false;
        while let Ok(Some(line)) = lines.next_line().await {
            let reply = if in_data {
                if line != "." {
                    continue;
                }
                in_data = false;
                "250 queued".to_owned()
            } else if !refused && line.to_ascii_uppercase().starts_with(command) {
                refused = true;
                format!("{code} {REPLY_TEXT}")
            } else if line.to_ascii_uppercase().starts_with("DATA") {
                in_data = true;
                "354 go ahead".to_owned()
            } else if line.to_ascii_uppercase().starts_with("QUIT") {
                let _ = write.write_all(b"221 bye\r\n").await;
                return;
            } else {
                "250 ok".to_owned()
            };
            if write
                .write_all(format!("{reply}\r\n").as_bytes())
                .await
                .is_err()
            {
                return;
            }
        }
    });
    port
}

/// A port nothing listens on: connecting to it is refused.
pub(crate) async fn closed_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("address").port();
    drop(listener);
    port
}

/// Plaintext settings for a peer on `port`.
pub(crate) fn settings(port: u16) -> MailRuntimeSettings {
    MailRuntimeSettings {
        smtp_host: "127.0.0.1".to_owned(),
        smtp_port: crate::SmtpPort::try_from(u64::from(port)).expect("a bound port"),
        smtp_username: String::new(),
        smtp_password: String::new(),
        from_address: "ops@example.com".to_owned(),
        from_name: String::new(),
        security: crate::MailSecurity::Plaintext,
    }
}

/// A message to [`RECIPIENT`].
pub(crate) fn message() -> MailMessage {
    MailMessage {
        from: MailRecipient {
            address: "ops@example.com".to_owned(),
            display_name: None,
        },
        to: MailRecipient {
            address: RECIPIENT.to_owned(),
            display_name: None,
        },
        subject: "Subject".to_owned(),
        text_body: "Text".to_owned(),
        html_body: "<p>Text</p>".to_owned(),
        idempotency_key: None,
    }
}

/// How long the tests let a scripted exchange run.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(10);
