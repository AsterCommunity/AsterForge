//! Strict outbox log assertions run in their own test binary so unrelated
//! subscriber registration and callsite-interest rebuilds cannot affect capture.
use aster_forge_mail::{
    DEFAULT_ERROR_MAX_LEN, DispatchStats, MailOutboxClaim, MailOutboxDispatchConfig,
    MailOutboxDispatchRow, MailOutboxRetryPolicy, dispatch_mail_outbox, drain_mail_outbox,
};

fn config() -> MailOutboxDispatchConfig {
    MailOutboxDispatchConfig::new(
        20,
        60,
        4,
        MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN),
    )
}

fn row(id: i64) -> StoredRow {
    StoredRow {
        id,
        attempt_count: 0,
        template_code: "password_reset".to_string(),
        to_address: "alice@example.com".to_string(),
        to_name: None,
    }
}

struct StoredRow {
    id: i64,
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
}

#[tokio::test]
async fn historical_rows_cannot_inject_retry_or_permanent_failure_log_records() {
    for attempt_count in [0, 2] {
        let logs = aster_forge_test::logs::CapturedLogs::default();
        let stats = logs
            .capture_future(dispatch_mail_outbox(
                &MailOutboxDispatchConfig::new(
                    20,
                    60,
                    1,
                    MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN),
                ),
                move |_, _| async move {
                    Ok::<_, String>(vec![StoredRow {
                        id: 7,
                        attempt_count,
                        template_code: "template\nforged".to_string(),
                        to_address: "a\r\nforged@example.com".to_string(),
                        to_name: None,
                    }])
                },
                |row: &StoredRow| {
                    let id = row.id;
                    async move { Ok::<_, String>(MailOutboxClaim::Claimed(id)) }
                },
                |_| async { Err::<String, _>("transport\nforged\u{1b}[31m".to_string()) },
                |_: &i64, _| async { Ok::<_, String>(true) },
                |_: &i64, _, _, _| async { Ok::<_, String>(true) },
                |_: &i64, _, _| async { Ok::<_, String>(true) },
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
        // One per-row warning plus the pass summary; no per-claim or per-list debug lines.
        assert_eq!(text.lines().count(), 2, "{text}");
        assert_eq!(
            text.lines()
                .filter(|line| line.starts_with(" WARN "))
                .count(),
            1,
            "{text}"
        );
        let expected_failure = if attempt_count == 0 {
            "mail outbox delivery failed; scheduled retry"
        } else {
            "mail outbox delivery permanently failed"
        };
        assert!(text.contains(expected_failure), "{text}");
        assert!(text.contains("a\\r\\nforged@example.com"), "{text}");
        assert!(text.contains("transport\\nforged"), "{text}");
        assert!(text.contains("template\\nforged"), "{text}");
        assert!(text.contains("mail outbox dispatch pass"), "{text}");
        assert!(!text.contains("template\nforged"), "{text}");
        assert!(!text.contains("a\r\nforged@example.com"), "{text}");
        assert!(!text.contains("transport\nforged"), "{text}");
        assert!(!text.contains('\u{1b}'));
    }
}

#[tokio::test]
async fn empty_pass_logs_nothing() {
    let logs = aster_forge_test::logs::CapturedLogs::default();
    let stats = logs
        .capture_future(dispatch_mail_outbox(
            &config(),
            |_, _| async { Ok::<Vec<StoredRow>, String>(Vec::new()) },
            |row: &StoredRow| {
                let id = row.id;
                async move { Ok::<_, String>(MailOutboxClaim::Claimed(id)) }
            },
            |_| async { Ok::<_, String>("subject".to_string()) },
            |_: &i64, _| async { Ok::<_, String>(true) },
            |_: &i64, _, _, _| async { Ok::<_, String>(true) },
            |_: &i64, _, _| async { Ok::<_, String>(true) },
            |_, _, _| async {},
            |_, _, _| async {},
        ))
        .await
        .unwrap();
    assert_eq!(stats, DispatchStats::default());
    assert_eq!(logs.text(), "", "an idle poll must not log");
}

#[tokio::test]
async fn busy_pass_logs_one_summary_and_no_per_row_debug() {
    let logs = aster_forge_test::logs::CapturedLogs::default();
    let stats = logs
        .capture_future(dispatch_mail_outbox(
            &config(),
            |_, _| async { Ok::<_, String>(vec![row(1), row(2), row(3), row(4)]) },
            |row: &StoredRow| {
                let id = row.id;
                async move {
                    Ok::<_, String>(match id {
                        2 => MailOutboxClaim::Skipped,
                        3 => MailOutboxClaim::Superseded,
                        _ => MailOutboxClaim::Claimed(id),
                    })
                }
            },
            |_| async { Ok::<_, String>("subject".to_string()) },
            |_: &i64, _| async { Ok::<_, String>(true) },
            |_: &i64, _, _, _| async { Ok::<_, String>(true) },
            |_: &i64, _, _| async { Ok::<_, String>(true) },
            |_, _, _| async {},
            |_, _, _| async {},
        ))
        .await
        .unwrap();
    assert_eq!(stats.claimed, 2);
    assert_eq!(stats.sent, 2);
    assert_eq!(stats.superseded, 1);
    let text = logs.text();
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.contains("mail outbox dispatch pass"), "{text}");
    assert!(text.contains("listed=4"), "{text}");
    assert!(text.contains("skipped=1"), "{text}");
    assert!(text.contains("superseded=1"), "{text}");
    assert!(
        !text.contains("alice@example.com"),
        "the summary must not log addresses: {text}"
    );
}

/// The drain composed with the real dispatcher: each pass with rows logs its own summary,
/// the final empty pass and the drain itself log nothing.
#[tokio::test]
async fn drain_logs_one_summary_per_active_pass_and_nothing_else() {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    let logs = aster_forge_test::logs::CapturedLogs::default();
    // Three batches: two rows, one row, then nothing.
    let batches = Arc::new(Mutex::new(VecDeque::from([
        vec![row(1), row(2)],
        vec![row(3)],
        Vec::new(),
    ])));
    let config = config();
    let total = logs
        .capture_future(drain_mail_outbox(&config, || {
            let batches = batches.clone();
            let config = config.clone();
            async move {
                dispatch_mail_outbox(
                    &config,
                    move |_, _| {
                        let next = batches.lock().unwrap().pop_front().unwrap_or_default();
                        async move { Ok::<_, String>(next) }
                    },
                    |row: &StoredRow| {
                        let id = row.id;
                        async move { Ok::<_, String>(MailOutboxClaim::Claimed(id)) }
                    },
                    |_| async { Ok::<_, String>("subject".to_string()) },
                    |_: &i64, _| async { Ok::<_, String>(true) },
                    |_: &i64, _, _, _| async { Ok::<_, String>(true) },
                    |_: &i64, _, _| async { Ok::<_, String>(true) },
                    |_, _, _| async {},
                    |_, _, _| async {},
                )
                .await
            }
        }))
        .await
        .unwrap();
    assert_eq!(total.sent, 3);
    assert_eq!(
        total,
        DispatchStats {
            claimed: 3,
            sent: 3,
            ..DispatchStats::default()
        }
    );
    let text = logs.text();
    assert_eq!(text.lines().count(), 2, "{text}");
    assert_eq!(
        text.lines()
            .filter(|line| line.contains("mail outbox dispatch pass"))
            .count(),
        2,
        "{text}"
    );
}
