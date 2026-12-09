//! Only the current claim's own send record makes its row sent: a `deliver` that returns `Ok(())`
//! without sending, or sends another claim's delivery, is a failed attempt, and a delivery kept
//! past its claim sends nothing (#239).

use std::sync::Mutex;

use aster_forge_utils::idempotency_key::IdempotencyKey;

use super::{NonCloneDispatchRow, ProductError, config, row, send};
use crate::MailOutboxDelivery;
use crate::outbox::dispatch_mail_outbox;
use crate::outbox::{MailOutboxClaim, MailOutboxMark};

/// Two rows; `deliver` sends the first and returns `Ok(())` for the second without sending it.
/// The second is retried with the unsent error, never marked sent, and `on_sent` runs once.
#[tokio::test]
async fn a_delivery_that_returns_ok_without_sending_is_retried() {
    let second = NonCloneDispatchRow {
        id: 8,
        idempotency_key: IdempotencyKey::parse("login:8").expect("a key"),
        ..row(0)
    };
    let rows = Mutex::new(Some(vec![row(0), second]));
    let marked_sent = Mutex::new(Vec::new());
    let retried = Mutex::new(Vec::new());
    let on_sent = Mutex::new(Vec::new());
    let sender = crate::memory_sender();
    let stats = dispatch_mail_outbox(
        &config(),
        &sender,
        |_batch_size| {
            let listed = rows.lock().expect("rows").take().unwrap_or_default();
            async { Ok::<_, ProductError>(listed) }
        },
        |listed: NonCloneDispatchRow, window| async move {
            let fence = listed.id;
            Ok::<_, ProductError>(Some(MailOutboxClaim {
                row: listed,
                fence,
                window_left: window,
            }))
        },
        |delivery: MailOutboxDelivery<NonCloneDispatchRow>| async move {
            if delivery.row().id == 7 {
                send(delivery).await
            } else {
                Ok(())
            }
        },
        |fence, _attempt| {
            marked_sent.lock().expect("sent").push(fence);
            async { Ok::<_, ProductError>(MailOutboxMark::Applied) }
        },
        |fence, _attempt_count, _delay, error| {
            retried.lock().expect("retried").push((fence, error));
            async { Ok::<_, ProductError>(MailOutboxMark::Applied) }
        },
        |_fence, _attempt_count, _error| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
        |context, _attempt_count, subject| {
            on_sent.lock().expect("on_sent").push((context.id, subject));
            async {}
        },
        |_context, _attempt_count, _error| async {},
    )
    .await
    .expect("dispatch");
    assert_eq!(
        (stats.claimed, stats.sent, stats.retried),
        (2, 1, 1),
        "{stats:?}"
    );
    assert_eq!(*marked_sent.lock().expect("sent"), [7], "only the sent row");
    assert_eq!(
        *retried.lock().expect("retried"),
        [(
            8,
            "mail outbox delivery returned without sending the mail".to_owned()
        )]
    );
    assert_eq!(
        *on_sent.lock().expect("on_sent"),
        [(7, "Subject".to_owned())]
    );
    assert_eq!(
        crate::memory_sender_ref(&sender)
            .map(|memory| memory.messages().len())
            .expect("a memory sender"),
        1,
        "one mail went out"
    );
}

/// A `deliver` that stashes the first row's delivery unsent and sends it while delivering the
/// second row: the first claim had already ended, so the stashed delivery is refused with
/// `ClaimEnded` and sends nothing, and neither row is marked sent.
#[tokio::test]
async fn a_stashed_delivery_sent_for_another_row_marks_neither_sent() {
    let second = NonCloneDispatchRow {
        id: 8,
        idempotency_key: IdempotencyKey::parse("login:8").expect("a key"),
        to_address: "second@example.com".to_owned(),
        ..row(0)
    };
    let rows = Mutex::new(Some(vec![row(0), second]));
    let stash = Mutex::new(None::<MailOutboxDelivery<NonCloneDispatchRow>>);
    let retried = Mutex::new(Vec::new());
    let sender = crate::memory_sender();
    let stash_ref = &stash;
    let stats = dispatch_mail_outbox(
        &config(),
        &sender,
        |_batch_size| {
            let listed = rows.lock().expect("rows").take().unwrap_or_default();
            async { Ok::<_, ProductError>(listed) }
        },
        |listed: NonCloneDispatchRow, window| async move {
            let fence = listed.id;
            Ok::<_, ProductError>(Some(MailOutboxClaim {
                row: listed,
                fence,
                window_left: window,
            }))
        },
        |delivery: MailOutboxDelivery<NonCloneDispatchRow>| async move {
            if delivery.row().id == 7 {
                *stash_ref.lock().expect("stash") = Some(delivery);
                return Ok(());
            }
            let stashed = stash_ref.lock().expect("stash").take().expect("a stash");
            drop(delivery);
            send(stashed).await
        },
        |_fence, _attempt| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
        |fence, _attempt_count, _delay, error| {
            retried.lock().expect("retried").push((fence, error));
            async { Ok::<_, ProductError>(MailOutboxMark::Applied) }
        },
        |_fence, _attempt_count, _error| async { Ok::<_, ProductError>(MailOutboxMark::Applied) },
        |_context, _attempt_count, _subject| async { panic!("no row was sent") },
        |_context, _attempt_count, _error| async {},
    )
    .await
    .expect("dispatch");
    assert_eq!(
        (stats.claimed, stats.sent, stats.retried),
        (2, 0, 2),
        "{stats:?}"
    );
    assert_eq!(
        *retried.lock().expect("retried"),
        [
            (
                7,
                "mail outbox delivery returned without sending the mail".to_owned()
            ),
            // Row 8's own delivery was dropped unsent; sending row 7's stale delivery was
            // refused (`ClaimEnded`) and recorded nothing for row 8.
            (8, crate::MailDeliveryError::NotSent.to_string()),
        ]
    );
    let messages = crate::memory_sender_ref(&sender)
        .map(crate::MemoryMailSender::messages)
        .expect("a memory sender");
    assert!(messages.is_empty(), "the stashed delivery sent nothing");
}
