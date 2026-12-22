//! The send timeout is the sender's (#239): it bounds each delivery, and the takeover window
//! derives from it.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use super::ports::{deadline_in, dispatch};
use super::{NonCloneDispatchRow, ProductError, config, row, send};
use crate::outbox::{MailOutboxClaim, MailOutboxMark};
use crate::testing::MemoryMailSender;
use crate::{
    DEFAULT_MARK_SENT_RETRY_DELAYS_MS, MAIL_OUTBOX_TAKEOVER_MARGIN, MailMessage,
    MailOutboxDelivery, MailSendResult, MailSendTimeout, MailSender,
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
}

fn timeout(duration: Duration) -> MailSendTimeout {
    MailSendTimeout::new(duration).expect("a valid send timeout")
}

/// A [`TimedSender`] and the list its memory sender fills.
struct Timed {
    sender: Arc<dyn MailSender>,
    mailbox: MemoryMailSender,
}

impl std::ops::Deref for Timed {
    type Target = Arc<dyn MailSender>;

    fn deref(&self) -> &Self::Target {
        &self.sender
    }
}

fn timed_sender(duration: Duration) -> Timed {
    let mailbox = MemoryMailSender::default();
    Timed {
        sender: Arc::new(TimedSender {
            timeout: timeout(duration),
            inner: mailbox.clone(),
        }),
        mailbox,
    }
}

/// Every message a [`timed_sender`] captured.
fn captured(sender: &Timed) -> Vec<MailMessage> {
    sender.mailbox.messages()
}

/// The window is the send timeout, plus every `mark_sent` retry delay, plus the margin: past it
/// the first dispatcher has given up on the row.
#[test]
fn the_takeover_window_derives_from_the_send_timeout() {
    let config = config();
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
    let custom = config
        .clone()
        .mark_sent_retry_delays_ms(&[0, 250])
        .expect("delays within the cap");
    assert_eq!(
        custom.processing_stale(fifteen),
        Duration::from_millis(15_250) + MAIL_OUTBOX_TAKEOVER_MARGIN
    );
    // Delays that would overflow are refused at construction, never wrapped to a short window.
    assert_eq!(
        config
            .clone()
            .mark_sent_retry_delays_ms(&[u64::MAX, u64::MAX]),
        Err(crate::MailOutboxDispatchConfigError::MarkSentRetriesTooLong { max_ms: 300_000 })
    );
    let longest = config
        .mark_sent_retry_delays_ms(&[150_000, 150_000])
        .expect("five minutes in total is the cap");
    assert_eq!(
        longest.processing_stale(fifteen),
        Duration::from_secs(315) + MAIL_OUTBOX_TAKEOVER_MARGIN
    );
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
    let stats = dispatch(
        &config,
        &sender,
        |_batch_size| async { Ok::<_, ProductError>(vec![row(0)]) },
        |listed: NonCloneDispatchRow, window| {
            *claim_window.lock().expect("window") = Some(window);
            async move {
                Ok::<_, ProductError>(Some(MailOutboxClaim {
                    row: listed,
                    fence: (),
                    deadline: deadline_in(window),
                }))
            }
        },
        |_delivery: MailOutboxDelivery<NonCloneDispatchRow>| {
            std::future::pending::<Result<(), ProductError>>()
        },
        |(), _attempt| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
        |(), attempt_count, _delay, error| {
            retried
                .lock()
                .expect("retried")
                .push((attempt_count, error, started.elapsed()));
            async { Ok::<_, ProductError>(MailOutboxMark::Applied) }
        },
        |(), _attempt_count, _error| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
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
    let stats = dispatch(
        &config(),
        &timed_sender(Duration::from_millis(50)),
        |_batch_size| async { Ok::<_, ProductError>(vec![row(0)]) },
        |listed: NonCloneDispatchRow, window| async move {
            Ok::<_, ProductError>(Some(MailOutboxClaim {
                row: listed,
                fence: (),
                deadline: deadline_in(window),
            }))
        },
        |delivery: MailOutboxDelivery<NonCloneDispatchRow>| async {
            tokio::time::sleep(Duration::from_millis(49)).await;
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
    .expect("dispatch");
    assert_eq!((stats.claimed, stats.sent, stats.retried), (1, 1, 0));
}

/// How one delivery that sends and then misbehaves ends: the stats, the subjects `on_sent`
/// received, and the messages the sender captured.
async fn send_then(misbehave: Misbehave) -> (crate::DispatchStats, Vec<String>, usize) {
    let sender = timed_sender(Duration::from_millis(50));
    let sent_subjects = Mutex::new(Vec::new());
    let stats = dispatch(
        &config(),
        &sender,
        |_batch_size| async { Ok::<_, ProductError>(vec![row(0)]) },
        |listed: NonCloneDispatchRow, window| async move {
            Ok::<_, ProductError>(Some(MailOutboxClaim {
                row: listed,
                fence: (),
                deadline: deadline_in(window),
            }))
        },
        |delivery: MailOutboxDelivery<NonCloneDispatchRow>| async move {
            send(delivery).await?;
            match misbehave {
                // Work after the send that outlives the send timeout.
                Misbehave::RunPastTheTimeout => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    Err(ProductError("never reached".to_owned()))
                }
                Misbehave::Fail => Err(ProductError("audit write failed".to_owned())),
            }
        },
        |(), _attempt| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
        |(), _attempt_count, _delay, _error| async {
            Ok::<_, ProductError>(MailOutboxMark::Applied)
        },
        |(), _attempt_count, _error| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
        |_context, _attempt_count, subject| {
            sent_subjects.lock().expect("subjects").push(subject);
            async {}
        },
        |_context, _attempt_count, _error| async {},
    )
    .await
    .expect("dispatch");
    let captured = captured(&sender).len();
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

/// A `deliver` that moves its delivery into a spawned task and returns; the task sends only after
/// the send timeout, on paused time. The dispatcher closed the claim at the timeout, so the send
/// is refused with `ClaimEnded`, nothing reaches the sender, and the row is retried, never
/// marked sent.
#[tokio::test(start_paused = true)]
async fn a_spawned_delivery_sending_after_the_timeout_is_refused() {
    let sender = timed_sender(Duration::from_millis(50));
    let spawned = Mutex::new(None);
    let retried = Mutex::new(Vec::new());
    let stats = dispatch(
        &config(),
        &sender,
        |_batch_size| async { Ok::<_, ProductError>(vec![row(0)]) },
        |listed: NonCloneDispatchRow, window| async move {
            Ok::<_, ProductError>(Some(MailOutboxClaim {
                row: listed,
                fence: (),
                deadline: deadline_in(window),
            }))
        },
        |delivery: MailOutboxDelivery<NonCloneDispatchRow>| {
            *spawned.lock().expect("spawned") = Some(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(60)).await;
                send(delivery).await
            }));
            std::future::pending::<Result<(), ProductError>>()
        },
        |(), _attempt| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
        |(), attempt_count, _delay, error| {
            retried
                .lock()
                .expect("retried")
                .push((attempt_count, error));
            async { Ok::<_, ProductError>(MailOutboxMark::Applied) }
        },
        |(), _attempt_count, _error| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
        |_context, _attempt_count, _subject| async { panic!("the row was not sent") },
        |_context, _attempt_count, _error| async {},
    )
    .await
    .expect("dispatch");
    assert_eq!((stats.claimed, stats.sent, stats.retried), (1, 0, 1));
    assert_eq!(
        *retried.lock().expect("retried"),
        [(1, "mail delivery timed out after 50 ms".to_owned())]
    );
    let late = spawned
        .into_inner()
        .expect("spawned")
        .expect("deliver spawned the send")
        .await
        .expect("the spawned task");
    assert_eq!(
        late,
        Err(ProductError(
            crate::MailDeliveryError::ClaimEnded.to_string()
        )),
        "the late send is refused"
    );
    let captured = captured(&sender).len();
    assert_eq!(captured, 0, "nothing reached the sender");
}

/// How one dispatch of a claim with `window_left` ends under `config`: the stats, whether
/// `deliver` ran, and the retry marks (attempt count, delay, error).
async fn claim_with_window_left(
    config: &crate::MailOutboxDispatchConfig,
    window_left: Duration,
) -> (crate::DispatchStats, bool, Vec<(i32, i64, String)>) {
    let delivered = Mutex::new(false);
    let retried = Mutex::new(Vec::new());
    let stats = dispatch(
        config,
        &timed_sender(Duration::from_millis(50)),
        |_batch_size| async { Ok::<_, ProductError>(vec![row(2)]) },
        |listed: NonCloneDispatchRow, _window| async move {
            Ok::<_, ProductError>(Some(MailOutboxClaim {
                row: listed,
                fence: (),
                deadline: deadline_in(window_left),
            }))
        },
        |delivery: MailOutboxDelivery<NonCloneDispatchRow>| {
            *delivered.lock().expect("delivered") = true;
            send(delivery)
        },
        |(), _attempt| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
        |(), attempt_count, delay, error| {
            retried
                .lock()
                .expect("retried")
                .push((attempt_count, delay, error));
            async { Ok::<_, ProductError>(MailOutboxMark::Applied) }
        },
        |(), _attempt_count, _error| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
        |_context, _attempt_count, _subject| async {},
        |_context, _attempt_count, _error| async {},
    )
    .await
    .expect("dispatch");
    (
        stats,
        delivered.into_inner().expect("delivered"),
        retried.into_inner().expect("retried"),
    )
}

/// A claim whose window left right before the send covers the send, its `mark_sent` retries and
/// half the takeover margin exactly is delivered; one a nanosecond short is released unsent: due
/// again at once, its attempt count unchanged (2), with the reason as its error. A window that
/// covers only the send timeout is short too (#452 review).
#[tokio::test]
async fn a_claim_whose_window_cannot_cover_a_send_and_its_marks_is_released_unsent() {
    let needed = config().send_budget(timeout(Duration::from_millis(50)));
    assert_eq!(
        needed,
        Duration::from_millis(50 + 7_600) + crate::MAIL_OUTBOX_TAKEOVER_MARGIN / 2
    );
    let (stats, delivered, retried) = claim_with_window_left(&config(), needed).await;
    assert!(delivered, "a window that covers the budget delivers");
    assert_eq!((stats.claimed, stats.sent, stats.retried), (1, 1, 0));
    assert_eq!(retried, Vec::<(i32, i64, String)>::new());

    for short in [
        needed
            .checked_sub(Duration::from_nanos(1))
            .expect("a budget"),
        Duration::from_millis(50),
    ] {
        let (stats, delivered, retried) = claim_with_window_left(&config(), short).await;
        assert!(!delivered, "a window short of the budget never delivers");
        assert_eq!((stats.claimed, stats.sent, stats.retried), (1, 0, 1));
        assert_eq!(
            retried,
            [(
                2,
                0,
                format!(
                    "mail outbox claim released unsent: {} ms of its takeover window were left, \
                     less than the {} ms a send and its marks need",
                    short.as_millis(),
                    needed.as_millis()
                )
            )]
        );
    }
}

/// The release reason is stored through the retry policy's error cap, like every other error.
#[tokio::test]
async fn a_released_claims_error_respects_the_error_cap() {
    let mut capped = config();
    capped.retry_policy = crate::MailOutboxRetryPolicy::new(3, 16).expect("valid retry policy");
    let (_, delivered, retried) = claim_with_window_left(&capped, Duration::ZERO).await;
    assert!(!delivered);
    assert_eq!(
        retried,
        [(
            2,
            0,
            crate::MailOutboxRetryPolicy::new(3, 16)
                .expect("valid retry policy")
                .truncate_error("mail outbox claim released unsent")
        )]
    );
    assert_eq!(retried[0].2.chars().count(), 16);
}

/// A dispatch pass cancelled while its `deliver` runs: `deliver` moved the delivery into a
/// spawned task, and the caller drops the pass before the send timeout (on paused time). The
/// claim ends with the pass, so the task's later send is refused with `ClaimEnded` and nothing
/// reaches the sender; the row stays claimed for a later takeover.
#[tokio::test(start_paused = true)]
async fn a_spawned_delivery_cannot_send_after_its_pass_was_cancelled() {
    let sender = timed_sender(Duration::from_millis(50));
    let spawned = Mutex::new(None);
    let config = config();
    let pass = dispatch(
        &config,
        &sender,
        |_batch_size| async { Ok::<_, ProductError>(vec![row(0)]) },
        |listed: NonCloneDispatchRow, window| async move {
            Ok::<_, ProductError>(Some(MailOutboxClaim {
                row: listed,
                fence: (),
                deadline: deadline_in(window),
            }))
        },
        |delivery: MailOutboxDelivery<NonCloneDispatchRow>| {
            *spawned.lock().expect("spawned") = Some(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                send(delivery).await
            }));
            std::future::pending::<Result<(), ProductError>>()
        },
        |(), _attempt| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
        |(), _attempt_count, _delay, _error| async {
            Ok::<_, ProductError>(MailOutboxMark::Applied)
        },
        |(), _attempt_count, _error| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
        |_context, _attempt_count, _subject| async { panic!("the pass was cancelled") },
        |_context, _attempt_count, _error| async { panic!("the pass was cancelled") },
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(10), pass)
            .await
            .is_err(),
        "the pass is cancelled while deliver runs"
    );
    let late = spawned
        .into_inner()
        .expect("spawned")
        .expect("deliver spawned the send")
        .await
        .expect("the spawned task");
    assert_eq!(
        late,
        Err(ProductError(
            crate::MailDeliveryError::ClaimEnded.to_string()
        )),
        "the send after the cancelled pass is refused"
    );
    let captured = captured(&sender).len();
    assert_eq!(captured, 0, "nothing reached the sender");
}
