//! The send timeout is the sender's (#239): it bounds each delivery, and the takeover window
//! derives from it.

use std::any::Any;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use super::{NonCloneDispatchRow, config, row, send};
use crate::{
    DEFAULT_MARK_SENT_RETRY_DELAYS_MS, MAIL_OUTBOX_TAKEOVER_MARGIN, MailMessage, MailOutboxClaim,
    MailOutboxDelivery, MailOutboxMark, MailSendResult, MailSendTimeout, MailSender,
    MemoryMailSender, dispatch_mail_outbox,
};

/// A memory sender with its own send timeout, so the dispatcher can only have read it from the
/// sender.
struct TimedSender {
    timeout: MailSendTimeout,
    inner: MemoryMailSender,
}

#[async_trait]
impl MailSender for TimedSender {
    async fn send(&self, message: MailMessage) -> MailSendResult<()> {
        self.inner.send(message).await
    }

    fn send_timeout(&self) -> MailSendTimeout {
        self.timeout
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn timeout(duration: Duration) -> MailSendTimeout {
    MailSendTimeout::new(duration).expect("a valid send timeout")
}

fn timed_sender(duration: Duration) -> Arc<dyn MailSender> {
    Arc::new(TimedSender {
        timeout: timeout(duration),
        inner: MemoryMailSender::default(),
    })
}

/// The window is the send timeout, plus every `mark_sent` retry delay, plus the margin: past it
/// the first dispatcher has given up on the row.
#[test]
fn the_takeover_window_derives_from_the_send_timeout() {
    let mut config = config();
    let fifteen = timeout(Duration::from_secs(15));
    let mark_sent: u64 = DEFAULT_MARK_SENT_RETRY_DELAYS_MS.iter().sum();
    assert_eq!(mark_sent, 7_600);
    assert_eq!(
        config.processing_stale(fifteen),
        Duration::from_secs(15) + Duration::from_millis(7_600) + MAIL_OUTBOX_TAKEOVER_MARGIN
    );
    assert_eq!(
        config.processing_stale(timeout(Duration::from_secs(16))),
        config.processing_stale(fifteen) + Duration::from_secs(1),
        "the window follows the send timeout"
    );
    config.mark_sent_retry_delays_ms = &[0, 250];
    assert_eq!(
        config.processing_stale(fifteen),
        Duration::from_millis(15_250) + MAIL_OUTBOX_TAKEOVER_MARGIN
    );
    // Delays that would overflow saturate instead of wrapping to a short window.
    config.mark_sent_retry_delays_ms = &[u64::MAX, u64::MAX];
    assert!(config.processing_stale(fifteen) > Duration::from_secs(u64::MAX / 1_000 - 1));
}

/// One dispatch through a sender with a 50 ms send timeout and a delivery that never finishes,
/// on paused time: the delivery is abandoned exactly at the sender's timeout and scheduled for
/// retry with the timeout error, and the claim received the window derived from it.
#[tokio::test(start_paused = true)]
async fn a_delivery_past_the_send_timeout_is_abandoned_and_retried() {
    let config = config();
    let sender = timed_sender(Duration::from_millis(50));
    let claim_window = Mutex::new(None);
    let retried = Mutex::new(Vec::new());
    let started = tokio::time::Instant::now();
    let stats = dispatch_mail_outbox(
        &config,
        &sender,
        |_batch_size| async { Ok::<_, String>(vec![row(0)]) },
        |listed: NonCloneDispatchRow, window| {
            *claim_window.lock().expect("window") = Some(window);
            async move {
                Ok::<_, String>(Some(MailOutboxClaim {
                    row: listed,
                    fence: (),
                }))
            }
        },
        |_delivery: MailOutboxDelivery<NonCloneDispatchRow>| {
            std::future::pending::<Result<(), String>>()
        },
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
        claim_window.into_inner().expect("window"),
        Some(config.processing_stale(sender.send_timeout()))
    );
}

/// A delivery that finishes one tick before the sender's timeout is sent.
#[tokio::test(start_paused = true)]
async fn a_delivery_within_the_send_timeout_is_sent() {
    let stats = dispatch_mail_outbox(
        &config(),
        &timed_sender(Duration::from_millis(50)),
        |_batch_size| async { Ok::<_, String>(vec![row(0)]) },
        |listed: NonCloneDispatchRow, _window| async move {
            Ok::<_, String>(Some(MailOutboxClaim {
                row: listed,
                fence: (),
            }))
        },
        |delivery: MailOutboxDelivery<NonCloneDispatchRow>| async {
            tokio::time::sleep(Duration::from_millis(49)).await;
            send(delivery).await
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

/// How one delivery that sends and then misbehaves ends: the stats, the subjects `on_sent`
/// received, and the messages the sender captured.
async fn send_then(misbehave: Misbehave) -> (crate::DispatchStats, Vec<String>, usize) {
    let sender = timed_sender(Duration::from_millis(50));
    let sent_subjects = Mutex::new(Vec::new());
    let stats = dispatch_mail_outbox(
        &config(),
        &sender,
        |_batch_size| async { Ok::<_, String>(vec![row(0)]) },
        |listed: NonCloneDispatchRow, _window| async move {
            Ok::<_, String>(Some(MailOutboxClaim {
                row: listed,
                fence: (),
            }))
        },
        |delivery: MailOutboxDelivery<NonCloneDispatchRow>| async move {
            send(delivery).await?;
            match misbehave {
                // Work after the send that outlives the send timeout.
                Misbehave::RunPastTheTimeout => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    Err("never reached".to_owned())
                }
                Misbehave::Fail => Err("audit write failed".to_owned()),
            }
        },
        |(), _attempt| async { Ok::<_, String>(MailOutboxMark::Applied) },
        |(), _attempt_count, _delay, _error| async { Ok::<_, String>(MailOutboxMark::Applied) },
        |(), _attempt_count, _error| async { Ok::<_, String>(MailOutboxMark::Applied) },
        |_context, _attempt_count, subject| {
            sent_subjects.lock().expect("subjects").push(subject);
            async {}
        },
        |_context, _attempt_count, _error| async {},
    )
    .await
    .expect("dispatch");
    let captured = sender
        .as_any()
        .downcast_ref::<TimedSender>()
        .expect("the timed sender")
        .inner
        .messages()
        .len();
    (
        stats,
        sent_subjects.into_inner().expect("subjects"),
        captured,
    )
}

#[derive(Clone, Copy, Debug)]
enum Misbehave {
    RunPastTheTimeout,
    Fail,
}

/// Once `send` succeeded the mail went out: a `deliver` that then runs past the send timeout or
/// fails is still counted as sent (and `on_sent` gets the subject), never scheduled for a retry
/// that would send the mail again.
#[tokio::test(start_paused = true)]
async fn a_delivery_that_already_sent_is_sent_however_deliver_ends() {
    for misbehave in [Misbehave::RunPastTheTimeout, Misbehave::Fail] {
        let (stats, subjects, captured) = send_then(misbehave).await;
        assert_eq!(
            (stats.claimed, stats.sent, stats.retried, stats.failed),
            (1, 1, 0, 0),
            "{misbehave:?}"
        );
        assert_eq!(subjects, ["Subject"], "{misbehave:?}");
        assert_eq!(captured, 1, "{misbehave:?}: sent once");
    }
}
