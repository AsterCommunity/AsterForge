//! The outbox `Message-ID` is a persistent contract across redeliveries: pinned, stable, and
//! scoped by sender address and key.

use aster_forge_utils::idempotency_key::IdempotencyKey;

use super::{MailMessage, MailRecipient};

fn message(from: &str, key: Option<&str>) -> MailMessage {
    MailMessage {
        from: MailRecipient {
            address: from.to_owned(),
            display_name: Some("Ops".to_owned()),
        },
        to: MailRecipient {
            address: "user@example.com".to_owned(),
            display_name: None,
        },
        subject: "Subject".to_owned(),
        text_body: "Text".to_owned(),
        html_body: "<p>Text</p>".to_owned(),
        idempotency_key: key.map(|key| IdempotencyKey::parse(key).expect("a valid key")),
    }
}

/// The value was computed independently of this code, from the documented encoding:
///
/// ```text
/// sha256(b"com.astercosm.forge.mail/message-id/v1"
///        + u64be(15) + b"ops@example.com" + u64be(16) + b"password_reset:1")
/// ```
#[test]
fn the_message_id_is_pinned() {
    assert_eq!(
        message("ops@example.com", Some("password_reset:1"))
            .message_id()
            .as_deref(),
        Some("<fc53837bb4113ba231108f39ec687d9b4f97ce098bef5eb34d86dbb1587b6626@example.com>")
    );
}

/// The id depends on the key and the sender address only: the recipient, subject and bodies
/// (re-rendered on a redelivery) don't change it.
#[test]
fn the_message_id_is_stable_across_renderings() {
    let first = message("ops@example.com", Some("verify:9"));
    let rerendered = MailMessage {
        subject: "Another subject".to_owned(),
        text_body: "Other".to_owned(),
        html_body: "<p>Other</p>".to_owned(),
        to: MailRecipient {
            address: "changed@example.com".to_owned(),
            display_name: Some("Changed".to_owned()),
        },
        ..first.clone()
    };
    assert_eq!(first.message_id(), rerendered.message_id());
    assert_ne!(
        first.message_id(),
        message("ops@example.com", Some("verify:10")).message_id(),
        "another key"
    );
    assert_ne!(
        first.message_id(),
        message("noreply@example.com", Some("verify:9")).message_id(),
        "another product on the same domain"
    );
    assert!(
        message("ops@other.example", Some("verify:9"))
            .message_id()
            .is_some_and(|id| id.ends_with("@other.example>"))
    );
}

/// No key, no id: a direct send keeps the server's own `Message-ID`. An address without `@`
/// has no domain (the send fails on that address anyway).
#[test]
fn no_key_or_no_domain_gives_no_message_id() {
    assert_eq!(message("ops@example.com", None).message_id(), None);
    assert_eq!(message("ops", Some("verify:9")).message_id(), None);
}

#[test]
fn debug_shows_the_envelope_but_not_the_content() {
    let mut mail = message("ops@example.com", Some("verify:9"));
    mail.subject = "Your code is 314159".to_owned();
    mail.text_body = "Reset: https://example.com/reset?token=s3cr3t-link".to_owned();
    mail.html_body = "<a href=\"https://example.com/reset?token=s3cr3t-link\">reset</a>".to_owned();
    for debug in [format!("{mail:?}"), format!("{mail:#?}")] {
        for content in ["314159", "s3cr3t-link", "Your code", "reset"] {
            assert!(!debug.contains(content), "{content} in {debug}");
        }
        for kept in [
            "ops@example.com",
            "user@example.com",
            "verify:9",
            "<redacted>",
        ] {
            assert!(debug.contains(kept), "{kept} missing from {debug}");
        }
    }
}
