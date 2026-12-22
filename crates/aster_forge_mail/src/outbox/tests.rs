//! Unit tests of the shared outbox dispatcher, retry policy and value types.

mod dispatch_config;
mod drain;
mod failures;
mod logging;
mod ports;
mod retry_policy;
mod send_timeout;
mod unsent_delivery;

use super::{
    DEFAULT_ERROR_MAX_LEN, DispatchStats, MailOutboxClaim, MailOutboxDelivery,
    MailOutboxDispatchConfig, MailOutboxDispatchContext, MailOutboxDispatchRow,
    MailOutboxFieldProblem, MailOutboxMark, MailOutboxRetryPolicy, MailOutboxStatus,
    MailTemplateCode, StoredMailPayload, dispatch::retry_mark_sent, retry_delay_secs,
};
use crate::{DEFAULT_MAIL_SECURITY, DEFAULT_MAIL_SMTP_PORT, MailRuntimeSettings, RenderedMail};
use aster_forge_utils::idempotency_key::IdempotencyKey;
use ports::{deadline_in, dispatch};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

/// The product's error in these tests: only its text. The dispatcher's `E` is a
/// `std::error::Error`, so what it logs carries the source chain (#307 R6).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
struct ProductError(String);

fn settings() -> MailRuntimeSettings {
    MailRuntimeSettings {
        smtp_host: "smtp.example.com".to_owned(),
        smtp_port: DEFAULT_MAIL_SMTP_PORT,
        smtp_username: String::new(),
        smtp_password: String::new(),
        from_address: "ops@example.com".to_owned(),
        from_name: String::new(),
        encryption_enabled: DEFAULT_MAIL_SECURITY,
    }
}

/// Sends `delivery` with a fixed rendering through the dispatch's sender.
async fn send<R>(delivery: MailOutboxDelivery<R>) -> Result<(), ProductError> {
    delivery
        .send(
            &settings(),
            RenderedMail {
                subject: "Subject".to_owned(),
                text_body: "Text".to_owned(),
                html_body: "<p>Text</p>".to_owned(),
            },
        )
        .await
        .map_err(|error| ProductError(error.to_string()))
}

fn config() -> MailOutboxDispatchConfig {
    MailOutboxDispatchConfig::new(
        20,
        1,
        MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN).expect("valid retry policy"),
    )
    .expect("valid dispatch config")
}

#[test]
fn dispatch_stats_merge_adds_all_counters() {
    let mut stats = DispatchStats {
        claimed: 1,
        sent: 2,
        retried: 3,
        failed: 4,
        claims_lost: 5,
    };
    stats.merge(DispatchStats {
        claimed: 10,
        sent: 20,
        retried: 30,
        failed: 40,
        claims_lost: 50,
    });

    assert_eq!(
        stats,
        DispatchStats {
            claimed: 11,
            sent: 22,
            retried: 33,
            failed: 44,
            claims_lost: 55,
        }
    );
    assert!(!stats.is_empty());
    assert!(DispatchStats::default().is_empty());
    assert!(
        !DispatchStats {
            claims_lost: 1,
            ..DispatchStats::default()
        }
        .is_empty(),
        "a lost claim is visible work"
    );
}

#[test]
fn retry_policy_matches_default_mail_backoff() {
    let policy = MailOutboxRetryPolicy::new(6, DEFAULT_ERROR_MAX_LEN).expect("valid retry policy");

    assert!(!policy.should_permanently_fail(5));
    assert!(policy.should_permanently_fail(6));
    assert_eq!(policy.retry_delay_secs(1), 5);
    assert_eq!(policy.retry_delay_secs(2), 15);
    assert_eq!(policy.retry_delay_secs(3), 60);
    assert_eq!(policy.retry_delay_secs(4), 300);
    assert_eq!(policy.retry_delay_secs(5), 900);
    assert_eq!(retry_delay_secs(99), 1800);
}

#[test]
fn retry_policy_classifies_delivery_failures() {
    use crate::{MailAddressRole, MailDeliveryError};
    let policy = MailOutboxRetryPolicy::new(2, 3).expect("valid retry policy");
    let transient = MailDeliveryError::NotSent;

    assert_eq!(
        policy.delivery_failure_decision(1, &transient),
        super::MailOutboxDeliveryFailureDecision::Retry {
            attempt_count: 1,
            retry_delay_secs: 5,
            error_message: "mai".to_string(),
        }
    );
    assert_eq!(
        policy.delivery_failure_decision(2, &transient),
        super::MailOutboxDeliveryFailureDecision::PermanentFailure {
            attempt_count: 2,
            error_message: "mai".to_string(),
        }
    );
    // A permanent failure ends the row at its first attempt, with attempts left.
    let permanent = MailDeliveryError::InvalidAddress {
        role: MailAddressRole::Recipient,
        source: crate::MailAddressParseError::new(
            "victim-at-example.net"
                .parse::<lettre::Address>()
                .expect_err("an invalid address"),
        ),
    };
    assert_eq!(
        MailOutboxRetryPolicy::new(6, DEFAULT_ERROR_MAX_LEN)
            .expect("valid retry policy")
            .delivery_failure_decision(1, &permanent),
        super::MailOutboxDeliveryFailureDecision::PermanentFailure {
            attempt_count: 1,
            error_message: "the mail recipient address is invalid".to_string(),
        }
    );
}

#[test]
fn a_stored_payload_debug_shows_only_its_length() {
    let payload = StoredMailPayload::from("{\"code\":\"314159\"}".to_string());
    assert_eq!(
        format!("{payload:?}"),
        "StoredMailPayload(<redacted, 17 bytes>)"
    );
}

#[test]
fn truncate_error_preserves_utf8_boundaries_and_replaces_nul() {
    let policy = MailOutboxRetryPolicy::new(3, 3).expect("valid retry policy");
    assert_eq!(policy.truncate_error(&"界".repeat(4)), "界界界");
    assert_eq!(policy.truncate_error("a\0b"), "a\u{FFFD}b");
}

/// The codes Aster products store today, read back exactly as stored.
const PRODUCT_CODES: [&str; 8] = [
    "register_activation",
    "contact_change_confirmation",
    "password_reset",
    "password_reset_notice",
    "contact_change_notice",
    "external_auth_email_verification",
    "login_email_code",
    "user_invitation",
];

#[test]
fn mail_template_code_keeps_stored_strings() {
    const PASSWORD_RESET: MailTemplateCode = MailTemplateCode::new("password_reset");
    assert_eq!(PASSWORD_RESET.as_str(), "password_reset");
    assert_eq!(PASSWORD_RESET.to_string(), "password_reset");
    for code in PRODUCT_CODES {
        let parsed = MailTemplateCode::parse(code).expect("a stored code");
        assert_eq!(parsed.as_str(), code);
    }
    let product_only = MailTemplateCode::parse("quota_warning_2").expect("a product code");
    assert_eq!(product_only.as_str(), "quota_warning_2");
    assert_eq!(
        MailTemplateCode::parse("a").expect("one letter").as_str(),
        "a"
    );
}

#[test]
fn mail_template_code_length_boundaries() {
    let at_limit = format!("a{}", "_".repeat(MailTemplateCode::MAX_BYTES - 1));
    assert_eq!(at_limit.len(), 64);
    assert_eq!(
        MailTemplateCode::parse(&at_limit)
            .expect("64 bytes")
            .as_str(),
        at_limit
    );
    let over = format!("{at_limit}a");
    assert_eq!(
        MailTemplateCode::parse(&over),
        Err(MailOutboxFieldProblem::TooLong { max_bytes: 64 })
    );
    assert_eq!(
        MailTemplateCode::parse(""),
        Err(MailOutboxFieldProblem::Empty)
    );
    // The length is checked before the characters.
    assert_eq!(
        MailTemplateCode::parse(&"-".repeat(65)),
        Err(MailOutboxFieldProblem::TooLong { max_bytes: 64 })
    );
}

#[test]
fn mail_template_code_charset() {
    for start in ["1st_notice", "_notice", "Notice", " notice", "é_notice"] {
        assert_eq!(
            MailTemplateCode::parse(start),
            Err(MailOutboxFieldProblem::InvalidStart),
            "{start:?}"
        );
    }
    for invalid in [
        "password-reset",
        "password.reset",
        "password reset",
        "passwordReset",
        "password_reset\n",
        "password_reset\0",
        "password_résumé",
        "com/password",
    ] {
        assert_eq!(
            MailTemplateCode::parse(invalid),
            Err(MailOutboxFieldProblem::InvalidCharacter),
            "{invalid:?}"
        );
    }
    assert_eq!(
        MailOutboxFieldProblem::InvalidStart.to_string(),
        "must start with a lowercase ASCII letter"
    );
    assert_eq!(
        MailOutboxFieldProblem::InvalidCharacter.to_string(),
        "may contain only a-z, 0-9 and '_'"
    );
    assert_eq!(
        MailOutboxFieldProblem::TooLong { max_bytes: 64 }.to_string(),
        "must be at most 64 bytes"
    );
}

#[test]
fn mail_template_code_serializes_as_its_string_and_validates_input() {
    let code = MailTemplateCode::new("user_invitation");
    assert_eq!(
        serde_json::to_string(&code).expect("serialize"),
        r#""user_invitation""#
    );
    assert_eq!(
        serde_json::from_str::<MailTemplateCode>(r#""user_invitation""#).expect("deserialize"),
        code
    );
    let error =
        serde_json::from_str::<MailTemplateCode>(r#""User-Invitation""#).expect_err("invalid code");
    assert!(
        error
            .to_string()
            .starts_with("mail template code must start with a lowercase ASCII letter"),
        "{error}"
    );
}

#[test]
fn stored_mail_payload_helpers_preserve_raw_json() {
    let payload = StoredMailPayload::from("{\"token\":\"abc\"}".to_string());
    assert_eq!(payload.as_ref(), "{\"token\":\"abc\"}");

    let raw: String = payload.into();
    assert_eq!(raw, "{\"token\":\"abc\"}");
    assert_eq!(StoredMailPayload::cleared().as_ref(), "{}");
}

#[test]
fn mail_outbox_status_terminal_states_are_explicit() {
    assert!(!MailOutboxStatus::Pending.is_terminal());
    assert!(!MailOutboxStatus::Processing.is_terminal());
    assert!(!MailOutboxStatus::Retry.is_terminal());
    assert!(MailOutboxStatus::Sent.is_terminal());
    assert!(MailOutboxStatus::Failed.is_terminal());
}

#[derive(Debug)]
struct NonCloneDispatchRow {
    id: i64,
    idempotency_key: IdempotencyKey,
    attempt_count: i32,
    template_code: String,
    to_address: String,
    to_name: Option<String>,
    payload_json: String,
}

impl MailOutboxDispatchRow for NonCloneDispatchRow {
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
async fn dispatch_mail_outbox_does_not_require_cloning_rows() {
    let delivered_payload_len = Arc::new(AtomicUsize::new(0));
    let delivered_payload_len_for_deliver = delivered_payload_len.clone();
    let sent_context = Arc::new(std::sync::Mutex::new(None::<MailOutboxDispatchContext>));
    let sent_context_for_hook = sent_context.clone();

    let stats = dispatch(
        &config(),
        &crate::testing::MemoryMailSender::default().sender(),
        |_batch_size| async {
            Ok::<_, ProductError>(vec![NonCloneDispatchRow {
                id: 7,
                idempotency_key: IdempotencyKey::parse("login:7").expect("a key"),
                attempt_count: 0,
                template_code: "login_email_code".to_string(),
                to_address: "operator@example.com".to_string(),
                to_name: Some("Operator".to_string()),
                payload_json: "x".repeat(4096),
            }])
        },
        |row: NonCloneDispatchRow, window| async move {
            Ok::<_, ProductError>((row.id == 7).then_some(MailOutboxClaim {
                row,
                fence: (),
                deadline: deadline_in(window),
            }))
        },
        move |delivery: MailOutboxDelivery<NonCloneDispatchRow>| {
            let delivered_payload_len = delivered_payload_len_for_deliver.clone();
            async move {
                delivered_payload_len.store(delivery.row().payload_json.len(), Ordering::SeqCst);
                send(delivery).await
            }
        },
        |(), _attempt| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
        |(), _attempt_count, _retry_delay_secs, _error_message| async {
            Ok::<_, ProductError>(MailOutboxMark::Applied)
        },
        |(), _attempt_count, _error_message| async {
            Ok::<_, ProductError>(MailOutboxMark::Applied)
        },
        move |context, _attempt_count, _subject| {
            let sent_context = sent_context_for_hook.clone();
            async move {
                *sent_context
                    .lock()
                    .expect("sent context mutex should not be poisoned") = Some(context);
            }
        },
        |_context, _attempt_count, _error_message| async {},
    )
    .await
    .expect("dispatch should succeed");

    assert_eq!(
        stats,
        DispatchStats {
            claimed: 1,
            sent: 1,
            ..DispatchStats::default()
        }
    );
    assert_eq!(delivered_payload_len.load(Ordering::SeqCst), 4096);
    let context = sent_context
        .lock()
        .expect("sent context mutex should not be poisoned")
        .clone()
        .expect("sent hook should receive context");
    assert_eq!(context.id, 7);
    assert_eq!(context.template_code, "login_email_code");
    assert_eq!(context.to_address, "operator@example.com");
    assert_eq!(context.to_name.as_deref(), Some("Operator"));
}

fn row(attempt_count: i32) -> NonCloneDispatchRow {
    NonCloneDispatchRow {
        id: 7,
        idempotency_key: IdempotencyKey::parse("login:7").expect("a key"),
        attempt_count,
        template_code: "login_email_code".to_string(),
        to_address: "operator@example.com".to_string(),
        to_name: None,
        payload_json: "{}".to_string(),
    }
}

/// What the callbacks of one fenced dispatch saw.
#[derive(Debug, Default)]
struct Seen {
    delivered_attempts: Vec<i32>,
    /// `(fence, attempt_count)` of every mark: sent marks carry the `mark_sent` attempt.
    sent: Vec<(u32, usize)>,
    retried: Vec<(u32, i32)>,
    failed: Vec<(u32, i32)>,
    hooks: Vec<(i64, i32, i32)>,
}

/// One pass over a row listed with attempt count 0 and claimed (fence 70) with
/// `claimed_attempts`: the delivery outcome is `delivery`, `mark_sent` answers `sent_marks` in
/// turn, and retry and failed marks answer `mark`.
async fn fenced_pass(
    claimed_attempts: i32,
    delivery: Result<(), ()>,
    sent_marks: Vec<Result<MailOutboxMark, ProductError>>,
    mark: MailOutboxMark,
) -> (DispatchStats, Seen) {
    let seen = Mutex::new(Seen::default());
    let sent_marks = Mutex::new(sent_marks.into_iter());
    let mut config = config();
    config.mark_sent_retry_delays_ms = &[0, 0, 0];
    let (seen_ref, sent_marks) = (&seen, &sent_marks);
    let stats = dispatch(
        &config,
        &crate::testing::MemoryMailSender::default().sender(),
        |_batch_size| async { Ok::<_, ProductError>(vec![row(0)]) },
        |listed: NonCloneDispatchRow, window| async move {
            assert_eq!(listed.attempt_count, 0, "the claim receives the listed row");
            Ok::<_, ProductError>(Some(MailOutboxClaim {
                row: row(claimed_attempts),
                fence: 70_u32,
                deadline: deadline_in(window),
            }))
        },
        |claimed: MailOutboxDelivery<NonCloneDispatchRow>| async move {
            seen_ref
                .lock()
                .expect("seen")
                .delivered_attempts
                .push(claimed.row().attempt_count);
            match delivery {
                Ok(()) => send(claimed).await,
                Err(()) => Err(ProductError("smtp down".to_owned())),
            }
        },
        |fence, attempt| async move {
            seen_ref.lock().expect("seen").sent.push((fence, attempt));
            sent_marks.lock().expect("marks").next().expect("a mark")
        },
        |fence, attempt_count, _delay, _error| async move {
            seen_ref
                .lock()
                .expect("seen")
                .retried
                .push((fence, attempt_count));
            Ok::<_, ProductError>(mark)
        },
        |fence, attempt_count, _error| async move {
            seen_ref
                .lock()
                .expect("seen")
                .failed
                .push((fence, attempt_count));
            Ok::<_, ProductError>(mark)
        },
        |context, attempt_count, _subject| async move {
            seen_ref.lock().expect("seen").hooks.push((
                context.id,
                context.attempt_count,
                attempt_count,
            ));
        },
        |context, attempt_count, _error| async move {
            seen_ref.lock().expect("seen").hooks.push((
                context.id,
                context.attempt_count,
                attempt_count,
            ));
        },
    )
    .await
    .expect("dispatch should succeed");
    (stats, seen.into_inner().expect("seen"))
}

/// Delivery, the context and the retry decision use the row as claimed (attempt count 1),
/// not as listed (0), and the marks carry the claim's fence.
#[tokio::test]
async fn dispatch_works_with_the_claimed_row() {
    let (stats, seen) = fenced_pass(1, Ok(()), vec![Ok(MailOutboxMark::Applied)], {
        MailOutboxMark::Applied
    })
    .await;
    assert_eq!(
        stats,
        DispatchStats {
            claimed: 1,
            sent: 1,
            ..DispatchStats::default()
        }
    );
    assert_eq!(seen.delivered_attempts, [1]);
    assert_eq!(seen.sent, [(70, 1)]);
    assert_eq!(seen.hooks, [(7, 1, 2)], "the context is the claimed row's");

    let (stats, seen) = fenced_pass(1, Err(()), Vec::new(), MailOutboxMark::Applied).await;
    assert_eq!((stats.claimed, stats.retried), (1, 1));
    assert_eq!(
        seen.retried,
        [(70, 2)],
        "the claimed attempt count plus one"
    );

    let (stats, seen) = fenced_pass(2, Err(()), Vec::new(), MailOutboxMark::Applied).await;
    assert_eq!((stats.claimed, stats.failed), (1, 1));
    assert_eq!(seen.failed, [(70, 3)], "the third attempt is the last one");
    assert_eq!(seen.hooks, [(7, 2, 3)]);
}

/// Every `mark_sent` retry carries the same claim fence.
#[tokio::test]
async fn every_mark_sent_retry_carries_the_claim_fence() {
    let (stats, seen) = fenced_pass(
        0,
        Ok(()),
        vec![
            Err(ProductError("database down".to_owned())),
            Err(ProductError("database down".to_owned())),
            Ok(MailOutboxMark::Applied),
        ],
        MailOutboxMark::Applied,
    )
    .await;
    assert_eq!(stats.sent, 1);
    assert_eq!(seen.sent, [(70, 1), (70, 2), (70, 3)]);
}

/// A lost claim at the sent, retry or failed mark is counted in `claims_lost`, no outcome is
/// counted and no hook runs.
#[tokio::test]
async fn a_lost_claim_is_counted_and_calls_no_hook() {
    let lost = DispatchStats {
        claimed: 1,
        claims_lost: 1,
        ..DispatchStats::default()
    };
    for (claimed_attempts, delivery, sent_marks, mark) in [
        (
            0,
            Ok(()),
            vec![Ok(MailOutboxMark::ClaimLost)],
            MailOutboxMark::Applied,
        ),
        (0, Err(()), Vec::new(), MailOutboxMark::ClaimLost),
        (2, Err(()), Vec::new(), MailOutboxMark::ClaimLost),
    ] {
        let (stats, seen) = fenced_pass(claimed_attempts, delivery, sent_marks, mark).await;
        assert_eq!(stats, lost, "{seen:?}");
        assert!(seen.hooks.is_empty(), "{seen:?}");
        assert_eq!(
            seen.sent.len() + seen.retried.len() + seen.failed.len(),
            1,
            "one mark, no retry after a lost claim: {seen:?}"
        );
    }
}

/// A claim that returns `None` skips the row without delivering it.
#[tokio::test]
async fn a_row_that_is_not_claimed_is_skipped() {
    let delivered = AtomicUsize::new(0);
    let delivered_ref = &delivered;
    let stats = dispatch(
        &config(),
        &crate::testing::MemoryMailSender::default().sender(),
        |_batch_size| async { Ok::<_, ProductError>(vec![row(0), row(0)]) },
        |_listed: NonCloneDispatchRow, _window| async {
            Ok::<Option<MailOutboxClaim<NonCloneDispatchRow, ()>>, ProductError>(None)
        },
        |delivery: MailOutboxDelivery<NonCloneDispatchRow>| async move {
            delivered_ref.fetch_add(1, Ordering::SeqCst);
            send(delivery).await
        },
        |(), _attempt| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
        |(), _attempt_count, _delay, _error| async {
            Ok::<_, ProductError>(MailOutboxMark::Applied)
        },
        |(), _attempt_count, _error| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
        |_context, _attempt_count, _subject| async {},
        |_context, _attempt_count, _error| async {},
    )
    .await
    .expect("dispatch should succeed");
    assert!(stats.is_empty(), "{stats:?}");
    assert_eq!(delivered.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn retry_mark_sent_stops_at_a_lost_claim() {
    let attempts = AtomicUsize::new(0);
    let attempts_ref = &attempts;
    let mark = retry_mark_sent(42, &[0, 0, 0], |_id, _attempt| async move {
        attempts_ref.fetch_add(1, Ordering::SeqCst);
        Ok::<_, ProductError>(MailOutboxMark::ClaimLost)
    })
    .await
    .expect("mark_sent should answer");
    assert_eq!(mark, MailOutboxMark::ClaimLost);
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn retry_mark_sent_retries_until_success() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_for_closure = attempts.clone();

    let updated = retry_mark_sent(42, &[0, 0, 0], move |_id, _attempt| {
        let attempts = attempts_for_closure.clone();
        async move {
            let current = attempts.fetch_add(1, Ordering::SeqCst) + 1;
            if current < 3 {
                Err(ProductError("temporary db error".to_owned()))
            } else {
                Ok(MailOutboxMark::Applied)
            }
        }
    })
    .await
    .expect("mark_sent should eventually succeed");

    assert_eq!(updated, MailOutboxMark::Applied);
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn retry_mark_sent_without_delays_runs_one_attempt() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_for_closure = attempts.clone();

    let error = retry_mark_sent(42, &[], move |_id, _attempt| {
        let attempts = attempts_for_closure.clone();
        async move {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err::<MailOutboxMark, _>(ProductError("db down".to_owned()))
        }
    })
    .await
    .expect_err("mark_sent should fail");

    assert_eq!(error.0, "db down");
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}
