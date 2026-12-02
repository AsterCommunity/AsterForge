//! Shared Mailpit contracts: per-test mailboxes count and clear only their own messages.
#![cfg(feature = "smtp")]

use std::net::SocketAddr;

use aster_forge_test::mailpit;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

/// Minimal SMTP client: enough to hand Mailpit one message.
async fn send(smtp: SocketAddr, to: &str) {
    send_named(smtp, "", to).await;
}

async fn send_named(smtp: SocketAddr, display_name: &str, to: &str) {
    let stream = TcpStream::connect(smtp).await.expect("connect SMTP");
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let mut expect = async |code: &str| {
        loop {
            let line = lines
                .next_line()
                .await
                .expect("SMTP reply")
                .expect("SMTP open");
            assert!(line.starts_with(code), "expected {code}, got {line}");
            if line.as_bytes().get(3) != Some(&b'-') {
                return;
            }
        }
    };
    expect("220").await;
    for (command, code) in [
        ("EHLO forge.test".to_owned(), "250"),
        ("MAIL FROM:<sender@forge.test>".to_owned(), "250"),
        (format!("RCPT TO:<{to}>"), "250"),
        ("DATA".to_owned(), "354"),
        (
            format!(
                "From: sender@forge.test\r\nTo: \"{display_name}\" <{to}>\r\n\
                 Subject: forge test\r\n\r\nbody\r\n."
            ),
            "250",
        ),
        ("QUIT".to_owned(), "221"),
    ] {
        write
            .write_all(format!("{command}\r\n").as_bytes())
            .await
            .expect("SMTP write");
        expect(code).await;
    }
}

#[tokio::test]
async fn mailboxes_see_and_clear_only_their_own_messages() {
    let service = mailpit().await;
    let first = service.mailbox();
    let second = service.mailbox();
    assert_ne!(first.domain(), second.domain());
    send(service.smtp_address(), &first.address("alice")).await;
    // A display name that mentions the other mailbox's domain does not count for it.
    send_named(
        service.smtp_address(),
        &format!("Fake {}", first.address("x")),
        &second.address("dave"),
    )
    .await;
    send(service.smtp_address(), &first.address("bob")).await;
    send(service.smtp_address(), &second.address("carol")).await;
    assert_eq!(first.message_count().await, 2);
    assert_eq!(second.message_count().await, 2);
    first.clear().await;
    assert_eq!(first.message_count().await, 0);
    assert_eq!(second.message_count().await, 2, "other mailboxes untouched");
    second.clear().await;
}
