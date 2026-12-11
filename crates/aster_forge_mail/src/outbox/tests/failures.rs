//! A delivery's own send failure decides the outcome (#307): a permanent SMTP refusal fails the
//! row at its first attempt, a transient refusal or a connection failure is retried with the
//! backoff, and neither the stored error nor the logs carry the server's text or the recipient.

#![expect(clippy::map_err_ignore, reason = "test code: a panic fails the test")]

use std::sync::Mutex;

use super::ports::{deadline_in, dispatch};
use super::{NonCloneDispatchRow, ProductError, config, row};
use crate::outbox::retry_delay_secs;
use crate::outbox::{MailOutboxClaim, MailOutboxMark};
use crate::test_smtp::{RECIPIENT, REPLY_TEXT, closed_port, refusing_peer, settings};
use crate::{MailOutboxDelivery, RenderedMail};

/// What one pass over a row claimed with `attempt_count` did, sending through `port`.
#[derive(Debug, Default, PartialEq, Eq)]
struct Outcome {
    /// `(attempt_count, delay, error)` of the retry mark.
    retried: Vec<(i32, i64, String)>,
    /// `(attempt_count, error)` of the failed mark.
    failed: Vec<(i32, String)>,
    /// `(attempt_count, error)` `on_failed` received.
    on_failed: Vec<(i32, String)>,
}

async fn pass(port: u16, attempt_count: i32) -> (Outcome, String) {
    let outcome = Mutex::new(Outcome::default());
    let outcome_ref = &outcome;
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let stats = logs
        .capture_future(dispatch(
            &config(),
            &crate::smtp_sender(move || settings(port), crate::MailSendTimeout::DEFAULT),
            move |_batch_size| async move {
                Ok::<_, ProductError>(vec![NonCloneDispatchRow {
                    to_address: RECIPIENT.to_owned(),
                    ..row(attempt_count)
                }])
            },
            |row: NonCloneDispatchRow, window| async move {
                Ok::<_, ProductError>(Some(MailOutboxClaim {
                    row,
                    fence: (),
                    deadline: deadline_in(window),
                }))
            },
            move |delivery: MailOutboxDelivery<NonCloneDispatchRow>| async move {
                delivery
                    .send(
                        &settings(port),
                        RenderedMail {
                            subject: "Subject".to_owned(),
                            text_body: "Text".to_owned(),
                            html_body: "<p>Text</p>".to_owned(),
                        },
                    )
                    .await
                    // The product's own error text: the dispatcher decides on the send's typed
                    // error, never on this.
                    .map_err(|_| ProductError("product error".to_owned()))
            },
            |(), _attempt| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
            |(), attempt_count, delay, error| async move {
                outcome_ref
                    .lock()
                    .expect("outcome")
                    .retried
                    .push((attempt_count, delay, error));
                Ok::<_, ProductError>(MailOutboxMark::Applied)
            },
            |(), attempt_count, error| async move {
                outcome_ref
                    .lock()
                    .expect("outcome")
                    .failed
                    .push((attempt_count, error));
                Ok::<_, ProductError>(MailOutboxMark::Applied)
            },
            |_context, _attempt_count, _subject| async { panic!("nothing was sent") },
            |_context, attempt_count, error| async move {
                outcome_ref
                    .lock()
                    .expect("outcome")
                    .on_failed
                    .push((attempt_count, error));
            },
        ))
        .await
        .expect("dispatch");
    assert_eq!((stats.claimed, stats.sent), (1, 0));
    let outcome = outcome.into_inner().expect("outcome");
    assert_eq!(stats.retried, outcome.retried.len());
    assert_eq!(stats.failed, outcome.failed.len());
    (outcome, logs.text())
}

/// The server's text and the product's error text appear nowhere, and the recipient appears in
/// no stored error and no log line above debug level.
fn assert_no_leak(outcome: &Outcome, logs: &str) {
    assert_quiet(outcome, logs);
    assert!(
        logs.lines()
            .any(|line| line.trim_start().starts_with("WARN")),
        "a first or final failure is logged above debug level: {logs}"
    );
}

/// [`assert_no_leak`] without the WARN: a later attempt's retry is DEBUG (P3).
fn assert_quiet(outcome: &Outcome, logs: &str) {
    let stored = format!("{outcome:?}");
    for secret in [RECIPIENT, REPLY_TEXT, "SERVER-SAYS", "product error"] {
        assert!(!stored.contains(secret), "{secret} in {stored}");
    }
    for secret in [REPLY_TEXT, "SERVER-SAYS", "product error"] {
        assert!(!logs.contains(secret), "{secret} in {logs}");
    }
    for line in logs
        .lines()
        .filter(|line| !line.trim_start().starts_with("DEBUG"))
    {
        assert!(!line.contains(RECIPIENT), "{line}");
    }
}

#[tokio::test]
async fn a_permanent_refusal_fails_the_row_at_the_first_attempt() {
    let (outcome, logs) = pass(refusing_peer("RCPT", 550).await, 0).await;
    let error = "the SMTP server refused the mail permanently (reply 550)".to_owned();
    assert_eq!(
        outcome,
        Outcome {
            failed: vec![(1, error.clone())],
            on_failed: vec![(1, error)],
            ..Outcome::default()
        },
        "a budget of 3 attempts is not spent on a permanent refusal"
    );
    assert!(
        logs.contains("mail outbox delivery permanently failed"),
        "{logs}"
    );
    assert!(logs.contains("permanent=true"), "{logs}");
    assert_no_leak(&outcome, &logs);
}

#[tokio::test]
async fn a_transient_refusal_is_retried_with_the_backoff() {
    let (outcome, logs) = pass(refusing_peer("RCPT", 450).await, 0).await;
    assert_eq!(
        outcome,
        Outcome {
            retried: vec![(
                1,
                retry_delay_secs(1),
                "the SMTP server refused the mail temporarily (reply 450)".to_owned()
            )],
            ..Outcome::default()
        }
    );
    assert!(logs.contains("scheduled retry"), "{logs}");
    assert_no_leak(&outcome, &logs);
}

#[tokio::test]
async fn a_refused_login_is_retried_not_failed() {
    let (outcome, logs) = pass(refusing_peer("MAIL", 530).await, 1).await;
    assert_eq!(
        outcome.retried,
        [(
            2,
            retry_delay_secs(2),
            "the SMTP server refused the login (reply 530)".to_owned()
        )]
    );
    // The row's second attempt: its retry is DEBUG, the first failure warned already (P3).
    assert!(
        logs.lines().any(|line| line.starts_with("DEBUG ")
            && line.contains("mail outbox delivery failed; scheduled retry")),
        "{logs}"
    );
    assert!(
        !logs.lines().any(|line| line.starts_with("WARN ")),
        "{logs}"
    );
    assert!(logs.contains("error_kind=smtp_authentication"), "{logs}");
    assert_quiet(&outcome, &logs);
}

#[tokio::test]
async fn a_connection_failure_is_retried_with_the_backoff() {
    let (outcome, logs) = pass(closed_port().await, 0).await;
    assert_eq!(
        outcome.retried,
        [(
            1,
            retry_delay_secs(1),
            "the SMTP connection failed".to_owned()
        )]
    );
    assert_no_leak(&outcome, &logs);
}

/// The attempt budget still bounds transient failures.
#[tokio::test]
async fn a_transient_refusal_at_the_last_attempt_fails_the_row() {
    let (outcome, logs) = pass(refusing_peer("RCPT", 451).await, 2).await;
    let error = "the SMTP server refused the mail temporarily (reply 451)".to_owned();
    assert_eq!(
        outcome,
        Outcome {
            failed: vec![(3, error.clone())],
            on_failed: vec![(3, error)],
            ..Outcome::default()
        }
    );
    assert!(logs.contains("permanent=false"), "{logs}");
    assert_no_leak(&outcome, &logs);
}
