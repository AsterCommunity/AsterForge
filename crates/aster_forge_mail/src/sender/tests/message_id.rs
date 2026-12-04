//! The SMTP message carries the outbox row's stable `Message-ID`, and a direct send none.

use aster_forge_utils::idempotency_key::IdempotencyKey;

use crate::{MailMessage, MailRecipient, sender::build_lettre_message};

fn message(key: Option<&str>) -> MailMessage {
    MailMessage {
        from: MailRecipient {
            address: "ops@example.com".to_owned(),
            display_name: None,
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

fn message_id_headers(message: MailMessage) -> Vec<String> {
    let formatted = build_lettre_message(message)
        .expect("a valid message")
        .formatted();
    String::from_utf8(formatted)
        .expect("ASCII headers")
        .lines()
        .take_while(|line| !line.is_empty())
        .filter(|line| line.to_ascii_lowercase().starts_with("message-id:"))
        .map(str::to_owned)
        .collect()
}

/// Two renderings of one outbox row carry one and the same `Message-ID` header, the one
/// [`MailMessage::message_id`] documents.
#[test]
fn an_outbox_message_carries_its_stable_message_id() {
    let first = message(Some("password_reset:1"));
    let expected = first.message_id().expect("an id");
    assert_eq!(
        message_id_headers(first),
        [format!("Message-ID: {expected}")]
    );
    assert_eq!(
        message_id_headers(MailMessage {
            subject: "Re-rendered".to_owned(),
            ..message(Some("password_reset:1"))
        }),
        [format!("Message-ID: {expected}")]
    );
}

/// A direct send sets no `Message-ID`; the relay adds its own, as before.
#[test]
fn a_direct_message_sets_no_message_id() {
    assert_eq!(message_id_headers(message(None)), Vec::<String>::new());
}
