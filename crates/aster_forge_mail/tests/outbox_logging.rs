//! Strict outbox log assertions run in their own test binary so unrelated
//! subscriber registration and callsite-interest rebuilds cannot affect capture.
use aster_forge_mail::{
    DEFAULT_ERROR_MAX_LEN, MailOutboxClaim, MailOutboxDispatchConfig, MailOutboxDispatchRow,
    MailOutboxMark, MailOutboxRetryPolicy, dispatch_mail_outbox, memory_sender,
};
use aster_forge_utils::idempotency_key::IdempotencyKey;

/// The product's error: only its text, which these rows try to forge log records with.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct ProductError(String);

struct StoredRow {
    id: i64,
    idempotency_key: IdempotencyKey,
    attempt_count: i32,
    template_code: String,
    to_address: String,
    to_name: Option<String>,
}

impl MailOutboxDispatchRow for StoredRow {
    fn id(&self) -> i64 {
        self.id
    }
    fn attempt_count(&self) -> i32 {
        self.attempt_count
    }
    fn template_code(&self) -> &str {
        &self.template_code
    }
    fn to_address(&self) -> &str {
        &self.to_address
    }
    fn to_name(&self) -> Option<&str> {
        self.to_name.as_deref()
    }
    fn idempotency_key(&self) -> &IdempotencyKey {
        &self.idempotency_key
    }
}

#[tokio::test]
async fn historical_rows_cannot_inject_retry_or_permanent_failure_log_records() {
    for attempt_count in [0, 2] {
        let logs = aster_forge_logging::test_support::CapturedLogs::new();
        let stats = logs
            .capture_future(dispatch_mail_outbox(
                &MailOutboxDispatchConfig::new(
                    20,
                    1,
                    MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN),
                ),
                &memory_sender(),
                move |_| async move {
                    Ok::<_, ProductError>(vec![StoredRow {
                        id: 7,
                        idempotency_key: IdempotencyKey::parse("login:7").expect("a key"),
                        attempt_count,
                        template_code: "template\nforged".to_string(),
                        to_address: "a\r\nforged@example.com".to_string(),
                        to_name: None,
                    }])
                },
                |row, window| async move {
                    Ok::<_, ProductError>(Some(MailOutboxClaim {
                        row,
                        fence: (),
                        window_left: window,
                    }))
                },
                |_| async { Err::<(), _>(ProductError("transport\nforged\u{1b}[31m".to_owned())) },
                |(), _| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
                |(), _, _, _| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
                |(), _, _| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
                |_, _, _| async {},
                |_, _, _| async {},
            ))
            .await
            .unwrap();
        assert_eq!(stats.claimed, 1);
        assert_eq!(stats.sent, 0);
        assert_eq!(stats.retried, usize::from(attempt_count == 0));
        assert_eq!(stats.failed, usize::from(attempt_count == 2));
        let text = logs.text();
        assert_eq!(text.lines().count(), 5, "{text}");
        assert_eq!(
            text.lines()
                .filter(|line| line.starts_with("WARN "))
                .count(),
            1,
            "{text}"
        );
        assert!(text.contains("dispatching due mail outbox rows"), "{text}");
        assert!(text.contains("claimed mail outbox row"), "{text}");
        // The product's own error is logged once, escaped, at debug level only: its text may
        // hold personal data.
        let product_error = text
            .lines()
            .filter(|line| line.contains("transport\\nforged"))
            .collect::<Vec<_>>();
        assert_eq!(product_error.len(), 1, "{text}");
        assert!(product_error[0].starts_with("DEBUG "), "{text}");
        assert!(
            product_error[0].contains("mail outbox deliver failed before sending the mail"),
            "{text}"
        );
        let expected_failure = if attempt_count == 0 {
            "mail outbox delivery failed; scheduled retry"
        } else {
            "mail outbox delivery permanently failed"
        };
        assert!(text.contains(expected_failure), "{text}");
        // The recipient is never logged (#307).
        assert!(!text.contains("forged@example.com"), "{text}");
        assert!(text.contains("transport\\nforged"), "{text}");
        assert!(text.contains("template\\nforged"), "{text}");
        assert!(
            text.contains("finished dispatching due mail outbox rows"),
            "{text}"
        );
        assert!(!text.contains("template\nforged"), "{text}");
        assert!(!text.contains("transport\nforged"), "{text}");
        assert!(!text.contains('\u{1b}'));
    }
}
