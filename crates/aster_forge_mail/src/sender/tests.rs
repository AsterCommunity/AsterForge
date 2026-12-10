mod message_id;
mod security_regressions;
mod send_timeout;
mod smtp_failures;
#[cfg(any(feature = "rustls-aws-lc-rs", feature = "native-tls"))]
mod starttls_injection;
#[cfg(feature = "rustls-aws-lc-rs")]
mod tls_handshake;
use super::{MailDeliveryError, MailSendTimeout, SmtpMailSender, send_rendered_with};
use crate::testing::MemoryMailSender;
use crate::{
    DEFAULT_MAIL_SECURITY, DEFAULT_MAIL_SMTP_PORT, MailMessage, MailRecipient, MailRuntimeSettings,
    MailSender, RenderedMail,
};

fn settings() -> MailRuntimeSettings {
    MailRuntimeSettings {
        smtp_host: "smtp.example.com".to_string(),
        smtp_port: DEFAULT_MAIL_SMTP_PORT,
        smtp_username: String::new(),
        smtp_password: String::new(),
        from_address: "ops@example.com".to_string(),
        from_name: "Aster Ops".to_string(),
        encryption_enabled: DEFAULT_MAIL_SECURITY,
    }
}

#[tokio::test]
async fn memory_sender_captures_messages() {
    let sender = MemoryMailSender::default();
    sender
        .send(MailMessage {
            from: MailRecipient {
                address: "ops@example.com".to_string(),
                display_name: None,
            },
            to: MailRecipient {
                address: "user@example.com".to_string(),
                display_name: None,
            },
            subject: "Hello".to_string(),
            text_body: "Hello".to_string(),
            html_body: "<p>Hello</p>".to_string(),
            idempotency_key: None,
        })
        .await
        .unwrap();

    assert_eq!(sender.messages().len(), 1);
    assert_eq!(sender.last_message().unwrap().subject, "Hello");
}

#[tokio::test]
async fn send_rendered_with_uses_runtime_sender_identity() {
    let mailbox = MemoryMailSender::default();
    let sender: std::sync::Arc<dyn MailSender> = std::sync::Arc::new(mailbox.clone());
    send_rendered_with(
        &sender,
        &settings(),
        MailRecipient {
            address: "user@example.com".to_string(),
            display_name: Some("User".to_string()),
        },
        RenderedMail {
            subject: "Subject".to_string(),
            text_body: "Text".to_string(),
            html_body: "<p>Text</p>".to_string(),
        },
    )
    .await
    .unwrap();

    let message = mailbox.last_message().unwrap();
    assert_eq!(
        message.idempotency_key, None,
        "a direct send carries no outbox key"
    );
    assert_eq!(message.from.address, "ops@example.com");
    assert_eq!(message.from.display_name.as_deref(), Some("Aster Ops"));
    assert_eq!(message.to.display_name.as_deref(), Some("User"));
}

#[test]
fn smtp_auth_enabled_matches_readiness_trim_semantics() {
    let mut trimmed = settings();
    // Whitespace-only usernames count as "no auth" in readiness
    // validation (config.rs trims), so transport construction must not
    // attach credentials for them either.
    trimmed.smtp_username = " ".to_string();
    assert!(!super::smtp_auth_enabled(&trimmed));

    trimmed.smtp_username = " mailer ".to_string();
    assert!(super::smtp_auth_enabled(&trimmed));

    trimmed.smtp_username = String::new();
    assert!(!super::smtp_auth_enabled(&trimmed));
}

#[tokio::test]
async fn smtp_sender_rejects_incomplete_settings_before_transport() {
    let sender = SmtpMailSender::new(
        || MailRuntimeSettings {
            smtp_host: String::new(),
            smtp_port: DEFAULT_MAIL_SMTP_PORT,
            smtp_username: String::new(),
            smtp_password: String::new(),
            from_address: "ops@example.com".to_string(),
            from_name: String::new(),
            encryption_enabled: DEFAULT_MAIL_SECURITY,
        },
        MailSendTimeout::DEFAULT,
    );

    let err = sender
        .send(MailMessage {
            from: MailRecipient {
                address: "ops@example.com".to_string(),
                display_name: None,
            },
            to: MailRecipient {
                address: "user@example.com".to_string(),
                display_name: None,
            },
            subject: "Subject".to_string(),
            text_body: "Text".to_string(),
            html_body: "<p>Text</p>".to_string(),
            idempotency_key: None,
        })
        .await
        .unwrap_err();

    assert!(
        matches!(
            err,
            MailDeliveryError::NotConfigured(super::MailSettingsProblem::Missing)
        ),
        "{err:?}"
    );
}
#[tokio::test]
async fn rendered_dispatch_escapes_log_fields_without_changing_the_message() {
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let mailbox = MemoryMailSender::default();
    let sender: std::sync::Arc<dyn MailSender> = std::sync::Arc::new(mailbox.clone());
    let mut config = settings();
    config.from_address = "sender\nFORGED_SENDER".into();
    let recipient = "recipient\nFORGED_RECIPIENT";
    let subject = "subject\nFORGED_SUBJECT";
    logs.capture_future(send_rendered_with(
        &sender,
        &config,
        MailRecipient {
            address: recipient.into(),
            display_name: None,
        },
        RenderedMail {
            subject: subject.into(),
            text_body: "text".into(),
            html_body: "html".into(),
        },
    ))
    .await
    .unwrap();
    let text = logs.text();
    assert!(
        text.contains("mail: dispatching rendered message"),
        "{text}"
    );
    assert_eq!(text.lines().count(), 1, "{text}");
    // The sender, recipient and subject are personal data and are not logged at all (#295).
    for marker in ["FORGED_SENDER", "FORGED_RECIPIENT", "FORGED_SUBJECT"] {
        assert!(!text.contains(marker), "{text}");
    }
    let message = mailbox.last_message().unwrap();
    assert_eq!(message.from.address, config.from_address);
    assert_eq!(message.to.address, recipient);
    assert_eq!(message.subject, subject);
}

#[tokio::test]
async fn invalid_recipient_and_subject_cannot_create_extra_log_records() {
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let sender = SmtpMailSender::new(settings, MailSendTimeout::DEFAULT);
    let result = logs
        .capture_future(sender.send(MailMessage {
            from: MailRecipient {
                address: "ops@example.com".into(),
                display_name: None,
            },
            to: MailRecipient {
                address: "invalid\nFORGED_RECIPIENT".into(),
                display_name: None,
            },
            subject: "subject\nFORGED_SUBJECT".into(),
            text_body: "text".into(),
            html_body: "html".into(),
            idempotency_key: None,
        }))
        .await;
    assert!(result.is_err());
    let text = logs.text();
    assert!(text.contains("mail: preparing"), "{text}");
    assert_eq!(text.lines().count(), 1, "{text}");
    // The recipient and subject are not logged at all (#295).
    assert!(!text.contains("FORGED_RECIPIENT"), "{text}");
    assert!(!text.contains("FORGED_SUBJECT"), "{text}");
}
