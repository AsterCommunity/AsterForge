//! The send timeout is the one configured time value (#239): it bounds each delivery, and the
//! takeover window derives from it.

use std::sync::Mutex;
use std::time::Duration;

use super::{NonCloneDispatchRow, row};
use crate::{
    DEFAULT_ERROR_MAX_LEN, DEFAULT_MARK_SENT_RETRY_DELAYS_MS, MAIL_OUTBOX_MAX_SEND_TIMEOUT,
    MAIL_OUTBOX_TAKEOVER_MARGIN, MailOutboxClaim, MailOutboxDispatchConfig,
    MailOutboxDispatchConfigError, MailOutboxMark, MailOutboxRetryPolicy, dispatch_mail_outbox,
};

fn config(
    send_timeout: Duration,
) -> Result<MailOutboxDispatchConfig, MailOutboxDispatchConfigError> {
    MailOutboxDispatchConfig::new(
        20,
        send_timeout,
        1,
        MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN),
    )
}

/// Zero and anything past the maximum are refused at construction; both limits are accepted.
#[test]
fn the_send_timeout_is_bounded_at_construction() {
    assert_eq!(
        config(Duration::ZERO),
        Err(MailOutboxDispatchConfigError::ZeroSendTimeout)
    );
    assert_eq!(
        config(MAIL_OUTBOX_MAX_SEND_TIMEOUT + Duration::from_nanos(1)),
        Err(MailOutboxDispatchConfigError::SendTimeoutTooLong { max_secs: 3600 })
    );
    for accepted in [Duration::from_nanos(1), MAIL_OUTBOX_MAX_SEND_TIMEOUT] {
        assert_eq!(config(accepted).expect("accepted").send_timeout(), accepted);
    }
    assert_eq!(
        MailOutboxDispatchConfigError::ZeroSendTimeout.to_string(),
        "the mail outbox send timeout must be greater than zero"
    );
}

/// The window is the send timeout, plus every `mark_sent` retry delay, plus the margin: past it
/// the first dispatcher has given up on the row.
#[test]
fn the_takeover_window_derives_from_the_send_timeout() {
    let mut config = config(Duration::from_secs(15)).expect("config");
    let mark_sent: u64 = DEFAULT_MARK_SENT_RETRY_DELAYS_MS.iter().sum();
    assert_eq!(mark_sent, 7_600);
    assert_eq!(
        config.processing_stale(),
        Duration::from_secs(15) + Duration::from_millis(7_600) + MAIL_OUTBOX_TAKEOVER_MARGIN
    );
    config.mark_sent_retry_delays_ms = &[0, 250];
    assert_eq!(
        config.processing_stale(),
        Duration::from_millis(15_250) + MAIL_OUTBOX_TAKEOVER_MARGIN
    );
    // Delays that would overflow saturate instead of wrapping to a short window.
    config.mark_sent_retry_delays_ms = &[u64::MAX, u64::MAX];
    assert!(config.processing_stale() > Duration::from_secs(u64::MAX / 1_000 - 1));
}

/// One dispatch with a delivery that never finishes, on paused time: the delivery is abandoned
/// exactly at the send timeout and scheduled for retry with the timeout error, and the listing
/// received the derived window.
#[tokio::test(start_paused = true)]
async fn a_delivery_past_the_send_timeout_is_abandoned_and_retried() {
    let config = config(Duration::from_millis(50)).expect("config");
    let listed_window = Mutex::new(None);
    let retried = Mutex::new(Vec::new());
    let started = tokio::time::Instant::now();
    let stats = dispatch_mail_outbox(
        &config,
        |_batch_size, window| {
            *listed_window.lock().expect("window") = Some(window);
            async { Ok::<_, String>(vec![row(0)]) }
        },
        |listed: NonCloneDispatchRow| async move {
            Ok::<_, String>(Some(MailOutboxClaim {
                row: listed,
                fence: (),
            }))
        },
        |_row| std::future::pending::<Result<String, String>>(),
        |(), _attempt| async { Ok::<_, String>(MailOutboxMark::Applied) },
        |(), attempt_count, _delay, error| {
            retried
                .lock()
                .expect("retried")
                .push((attempt_count, error, started.elapsed()));
            async { Ok::<_, String>(MailOutboxMark::Applied) }
        },
        |(), _attempt_count, _error| async { Ok::<_, String>(MailOutboxMark::Applied) },
        |_context, _attempt_count, _subject| async {},
        |_context, _attempt_count, _error| async {},
    )
    .await
    .expect("dispatch");
    assert_eq!((stats.claimed, stats.retried, stats.sent), (1, 1, 0));
    assert_eq!(
        *retried.lock().expect("retried"),
        [(
            1,
            "mail delivery timed out after 50 ms".to_owned(),
            Duration::from_millis(50)
        )]
    );
    assert_eq!(
        listed_window.into_inner().expect("window"),
        Some(config.processing_stale())
    );
}

/// A delivery that finishes one tick before the timeout is sent.
#[tokio::test(start_paused = true)]
async fn a_delivery_within_the_send_timeout_is_sent() {
    let config = config(Duration::from_millis(50)).expect("config");
    let stats = dispatch_mail_outbox(
        &config,
        |_batch_size, _window| async { Ok::<_, String>(vec![row(0)]) },
        |listed: NonCloneDispatchRow| async move {
            Ok::<_, String>(Some(MailOutboxClaim {
                row: listed,
                fence: (),
            }))
        },
        |_row| async {
            tokio::time::sleep(Duration::from_millis(49)).await;
            Ok::<_, String>("Subject".to_owned())
        },
        |(), _attempt| async { Ok::<_, String>(MailOutboxMark::Applied) },
        |(), _attempt_count, _delay, _error| async { Ok::<_, String>(MailOutboxMark::Applied) },
        |(), _attempt_count, _error| async { Ok::<_, String>(MailOutboxMark::Applied) },
        |_context, _attempt_count, _subject| async {},
        |_context, _attempt_count, _error| async {},
    )
    .await
    .expect("dispatch");
    assert_eq!((stats.claimed, stats.sent, stats.retried), (1, 1, 0));
}
