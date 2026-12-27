//! Strict outbox log assertions: what the dispatch engine logs never carries a recipient, a
//! subject or the product's error text above DEBUG.

#![expect(
    clippy::indexing_slicing,
    clippy::map_err_ignore,
    reason = "test code: a panic fails the test"
)]
use std::sync::atomic::{AtomicUsize, Ordering};

use super::ports::{deadline_in, dispatch};
use crate::outbox::{MailOutboxClaim, MailOutboxMark};
use crate::{
    DEFAULT_ERROR_MAX_LEN, MailOutboxDelivery, MailOutboxDispatchConfig, MailOutboxDispatchRow,
    MailOutboxRetryPolicy, MailRuntimeSettings, RenderedMail,
};
use aster_forge_logging::Level;
use aster_forge_logging::test_support::{CapturedEvent, CapturedLogs};
use aster_forge_utils::idempotency_key::IdempotencyKey;

/// The product's error: only its text, which these rows try to forge log records with.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct ProductError(String);

const ADDRESS: &str = "ada.lovelace@example.com";
const DISPLAY_NAME: &str = "Ada Lovelace";
const SUBJECT: &str = "Your one-time code 314159";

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

fn row(attempt_count: i32) -> StoredRow {
    StoredRow {
        id: 7,
        idempotency_key: IdempotencyKey::parse("login:7").expect("a key"),
        attempt_count,
        template_code: "login_code".to_owned(),
        to_address: ADDRESS.to_owned(),
        to_name: Some(DISPLAY_NAME.to_owned()),
    }
}

fn config() -> MailOutboxDispatchConfig {
    MailOutboxDispatchConfig::new(
        20,
        1,
        MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN).expect("valid retry policy"),
    )
    .expect("valid dispatch config")
}

fn settings() -> MailRuntimeSettings {
    MailRuntimeSettings {
        smtp_host: "smtp.example.com".to_owned(),
        smtp_port: crate::SmtpPort::new::<587>(),
        smtp_username: String::new(),
        smtp_password: String::new(),
        from_address: "noreply@example.com".to_owned(),
        from_name: "Example".to_owned(),
        security: crate::MailSecurity::Plaintext,
    }
}

fn rendered() -> RenderedMail {
    RenderedMail {
        subject: SUBJECT.to_owned(),
        text_body: "Code 314159".to_owned(),
        html_body: "<p>Code 314159</p>".to_owned(),
    }
}

/// The value of `name` on the event, or on the innermost span framing it.
fn field<'e>(event: &'e CapturedEvent, name: &str) -> Option<&'e str> {
    event.field(name).or_else(|| {
        event.spans.iter().rev().find_map(|span| {
            span.fields
                .iter()
                .find(|(field, _)| *field == name)
                .map(|(_, value)| value.as_str())
        })
    })
}

fn event<'e>(events: &'e [CapturedEvent], message: &str) -> &'e CapturedEvent {
    events
        .iter()
        .find(|event| event.message == message)
        .unwrap_or_else(|| panic!("no event {message:?}"))
}

#[tokio::test]
async fn historical_rows_cannot_inject_retry_or_permanent_failure_log_records() {
    for attempt_count in [0, 2] {
        let logs = CapturedLogs::new();
        let stats = logs
            .capture_future(dispatch(
                &config(),
                &crate::testing::MemoryMailSender::default().sender(),
                move |_| async move {
                    Ok::<_, ProductError>(vec![StoredRow {
                        template_code: "template\nforged".to_string(),
                        to_address: "a\r\nforged@example.com".to_string(),
                        to_name: None,
                        ..row(attempt_count)
                    }])
                },
                |row, window| async move {
                    Ok::<_, ProductError>(Some(MailOutboxClaim {
                        row,
                        fence: (),
                        deadline: deadline_in(window),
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
        // The product's error, the decision, the WARN and the pass's summary: no per-row
        // claim or start line (#100).
        assert_eq!(text.lines().count(), 4, "{text}");
        assert_eq!(
            text.lines()
                .filter(|line| line.starts_with("WARN "))
                .count(),
            1,
            "{text}"
        );
        assert!(text.contains("mail outbox rows processed"), "{text}");
        assert!(!text.contains("claimed mail outbox row"), "{text}");
        assert!(
            text.contains("mail outbox delivery failure decided"),
            "{text}"
        );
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
        // An invalid historical template code is escaped in the delivery span.
        assert!(text.contains("template\\nforged"), "{text}");
        assert!(text.contains("mail outbox rows processed"), "{text}");
        assert!(!text.contains("template\nforged"), "{text}");
        assert!(!text.contains("transport\nforged"), "{text}");
        assert!(!text.contains('\u{1b}'));
    }
}

/// An idle tick logs at TRACE only: nothing at DEBUG or above, and never an INFO (P4).
#[tokio::test]
async fn an_idle_tick_logs_at_trace_only() {
    let logs = CapturedLogs::new();
    let stats = logs
        .capture_future(dispatch(
            &config(),
            &crate::testing::MemoryMailSender::default().sender(),
            |_| async { Ok::<Vec<StoredRow>, ProductError>(Vec::new()) },
            |row, window| async move {
                Ok::<_, ProductError>(Some(MailOutboxClaim {
                    row,
                    fence: (),
                    deadline: deadline_in(window),
                }))
            },
            |_| async { Ok::<(), ProductError>(()) },
            |(), _| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
            |(), _, _, _| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
            |(), _, _| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
            |_, _, _| async {},
            |_, _, _| async {},
        ))
        .await
        .unwrap();
    assert!(stats.is_empty());
    let events = logs.events();
    assert!(
        events.iter().all(|event| event.level == Level::Trace),
        "{}",
        logs.text()
    );
    let tick = event(&events, "no mail outbox rows due");
    assert_eq!(tick.spans[0].name, "mail_outbox_dispatch");
    assert_eq!(field(tick, "due"), Some("0"));
    assert_eq!(field(tick, "batch_size"), Some("20"));
}

/// A sent row and a row that fails and is retried: neither the address, the display name nor
/// the subject appears in any event or span at any level, TRACE included.
#[tokio::test]
async fn no_address_or_subject_at_any_level() {
    let sends = AtomicUsize::new(0);
    let sends = &sends;
    let mark_sent_calls = AtomicUsize::new(0);
    let mark_sent_calls = &mark_sent_calls;
    let logs = CapturedLogs::new();
    let stats = logs
        .capture_future(dispatch(
            &MailOutboxDispatchConfig {
                mark_sent_retry_delays_ms: &[0, 0],
                ..config()
            },
            &crate::testing::MemoryMailSender::default().sender(),
            |_| async { Ok::<_, ProductError>(vec![row(0), StoredRow { id: 8, ..row(1) }]) },
            |row, window| async move {
                Ok::<_, ProductError>(Some(MailOutboxClaim {
                    row,
                    fence: (),
                    deadline: deadline_in(window),
                }))
            },
            move |delivery: MailOutboxDelivery<StoredRow>| async move {
                if sends.fetch_add(1, Ordering::SeqCst) == 0 {
                    delivery
                        .send(&settings(), rendered())
                        .await
                        .map_err(|_| ProductError("send failed".to_owned()))
                } else {
                    // The second row's render fails with the product's error, holding the
                    // address: it is logged escaped at DEBUG, so it must not hold it here.
                    Err(ProductError("render failed".to_owned()))
                }
            },
            move |(), _| async move {
                // The first mark_sent fails once and is retried.
                if mark_sent_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(ProductError("database busy".to_owned()))
                } else {
                    Ok(MailOutboxMark::Applied)
                }
            },
            |(), _, _, _| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
            |(), _, _| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
            |_, _, _| async {},
            |_, _, _| async {},
        ))
        .await
        .unwrap();
    assert_eq!((stats.claimed, stats.sent, stats.retried), (2, 1, 1));
    let text = logs.text();
    for secret in [ADDRESS, DISPLAY_NAME, SUBJECT, "314159"] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
    // The mark_sent retry is DEBUG with what is left, and no event repeats the row's fields.
    let events = logs.events();
    let retry = event(&events, "mark_sent failed, will retry");
    assert_eq!(retry.level, Level::Debug);
    assert_eq!(retry.field("attempts_left"), Some("1"));
    assert_eq!(retry.field("mark_attempt"), Some("1"));
    assert_eq!(retry.field("mail_outbox_id"), None);
    assert_eq!(field(retry, "mail_outbox_id"), Some("7"));
    let marked = event(&events, "marked mail outbox row as sent");
    assert_eq!(marked.field("outcome"), Some("applied"));
    assert!(
        events
            .iter()
            .all(|event| event.level != Level::Info && event.level != Level::Error),
        "{text}"
    );
}

/// A failed delivery's retry events carry the decision and its inputs, and the delivery span
/// names the row, its template and the attempt.
#[tokio::test]
async fn the_retry_events_carry_the_fields() {
    for (attempt_count, level) in [(0, Level::Warn), (1, Level::Debug)] {
        let logs = CapturedLogs::new();
        let stats = logs
            .capture_future(dispatch(
                &config(),
                &crate::testing::MemoryMailSender::default().sender(),
                move |_| async move { Ok::<_, ProductError>(vec![row(attempt_count)]) },
                |row, window| async move {
                    Ok::<_, ProductError>(Some(MailOutboxClaim {
                        row,
                        fence: (),
                        deadline: deadline_in(window),
                    }))
                },
                |_| async { Err::<(), _>(ProductError("render failed".to_owned())) },
                |(), _| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
                |(), _, _, _| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
                |(), _, _| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
                |_, _, _| async {},
                |_, _, _| async {},
            ))
            .await
            .unwrap();
        assert_eq!(stats.retried, 1);
        let events = logs.events();
        let decided = event(&events, "mail outbox delivery failure decided");
        assert_eq!(decided.level, Level::Debug);
        assert_eq!(decided.field("decision"), Some("retry"));
        assert_eq!(decided.field("max_attempts"), Some("3"));
        assert_eq!(decided.field("error_kind"), Some("not_sent"));
        assert_eq!(decided.field("permanent"), Some("false"));
        let delay_secs = MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN)
            .expect("valid retry policy")
            .retry_delay_secs(attempt_count + 1);
        assert_eq!(
            decided.field("retry_delay_ms"),
            Some((delay_secs * 1000).to_string().as_str())
        );
        let scheduled = event(&events, "mail outbox delivery failed; scheduled retry");
        assert_eq!(scheduled.level, level, "attempt {}", attempt_count + 1);
        for event in [decided, scheduled] {
            let span = &event.spans[event.spans.len() - 1];
            assert_eq!(span.name, "mail_outbox_delivery");
            assert_eq!(event.spans[0].name, "mail_outbox_dispatch");
            assert_eq!(field(event, "mail_outbox_id"), Some("7"));
            assert_eq!(field(event, "template_code"), Some("login_code"));
            let attempt = (attempt_count + 1).to_string();
            assert_eq!(field(event, "attempt"), Some(attempt.as_str()));
            assert_eq!(event.field("attempt_count"), None);
        }
    }
}
