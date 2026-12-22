//! What a product's tests drive through `dispatch_due`: a row its `deliver` cannot render (a
//! template code it does not send, a payload it cannot decode) and a test sender refusing with
//! `SmtpFailure::refused` (test support).

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use aster_forge_mail::SmtpFailure;

use super::*;

/// A payload no product decodes.
const UNDECODABLE: &str = "{not json";

/// A product's `deliver`: it renders only `login_email_code` rows whose payload decodes, and
/// returns its own error for any other row without sending.
async fn product_deliver(delivery: Delivery) -> Result<(), TestDispatchError> {
    let row = delivery.row();
    if row.template_code != MailTemplateCode::new("login_email_code")
        || serde_json::from_str::<serde_json::Value>(row.payload_json.as_ref()).is_err()
    {
        return Err(TestDispatchError::Delivery);
    }
    send(delivery).await
}

/// One pass at `at` through `sender` with `max_attempts`, counting the hooks it ran.
async fn pass_through(
    store: &MailOutboxStore,
    clock: &ManualClock,
    sender: &Arc<dyn MailSender>,
    at: DateTime<Utc>,
    max_attempts: i32,
) -> (DispatchStats, usize, usize) {
    let sent = std::sync::atomic::AtomicUsize::new(0);
    let failed = std::sync::atomic::AtomicUsize::new(0);
    let stats = at_time(store, clock, at)
        .dispatch_due(
            &MailOutboxDispatchConfig::new(
                20,
                1,
                MailOutboxRetryPolicy::new(max_attempts, DEFAULT_ERROR_MAX_LEN)
                    .expect("valid retry policy"),
            )
            .expect("valid dispatch config"),
            sender,
            product_deliver,
            |_context, _attempt, _subject| {
                sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                async {}
            },
            |_context, _attempt, _error| {
                failed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                async {}
            },
        )
        .await
        .expect("dispatch");
    (stats, sent.into_inner(), failed.into_inner())
}

/// A row the product's `deliver` cannot render, queued through `create_in` as any mail is (a
/// well-formed code the product does not send, a payload it cannot decode): `deliver` returns
/// its error without sending, so the row is retried with the unsent error, its code and payload
/// kept and nothing sent, and on its last attempt it fails with the payload cleared. `on_sent`
/// never runs; `on_failed` runs once.
pub(super) async fn a_row_the_product_cannot_render_is_retried_unsent(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let due = instant();
    let mut queued = Vec::new();
    for (template_code, payload) in [
        (MailTemplateCode::new("retired_template"), r#"{"code":"1"}"#),
        (MailTemplateCode::new("login_email_code"), UNDECODABLE),
    ] {
        let row = enqueue(
            at_time(&store, &clock, due),
            &db,
            MailOutboxCreate {
                template_code,
                payload_json: StoredMailPayload::from(payload.to_owned()),
                ..request("unrenderable@example.com")
            },
        )
        .await
        .expect("create_in takes any well-formed code and any payload text")
        .created();
        queued.push(row);
    }
    let sender = memory_sender();

    let (stats, sent, failed) = pass_through(&store, &clock, &sender, due, 2).await;
    assert_eq!(
        (stats.claimed, stats.sent, stats.retried, stats.failed),
        (2, 0, 2, 0)
    );
    assert_eq!((sent, failed), (0, 0));
    for row in &queued {
        let stored = store.find(row.id).await.expect("find").expect("row");
        assert_eq!(stored.status, MailOutboxStatus::Retry);
        assert_eq!(stored.attempt_count, 1);
        assert_eq!(
            stored.last_error.as_deref(),
            Some("mail outbox delivery returned without sending the mail")
        );
        assert_eq!(stored.template_code, row.template_code);
        assert_eq!(stored.payload_json, row.payload_json, "the payload is kept");
        assert_eq!(stored.sent_at, None);
    }

    let retry_at = due + Duration::hours(1);
    let (stats, sent, failed) = pass_through(&store, &clock, &sender, retry_at, 2).await;
    assert_eq!(
        (stats.claimed, stats.sent, stats.retried, stats.failed),
        (2, 0, 0, 2)
    );
    assert_eq!((sent, failed), (0, 2));
    for row in &queued {
        let stored = store.find(row.id).await.expect("find").expect("row");
        assert_eq!(stored.status, MailOutboxStatus::Failed);
        assert_eq!(stored.attempt_count, 2);
        assert_eq!(
            stored.payload_json.as_ref(),
            StoredMailPayload::CLEARED_JSON
        );
        assert_eq!(stored.sent_at, None);
    }
    assert!(captured(&sender).is_empty(), "no mail went out");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A product's test sender that refuses every mail with one reply code.
pub(super) struct RefusingSender(pub(super) u16);

#[async_trait::async_trait]
impl MailSender for RefusingSender {
    async fn send(&self, _message: MailMessage) -> MailSendResult<()> {
        Err(MailDeliveryError::Smtp(
            SmtpFailure::refused(self.0).expect("a refusal code"),
        ))
    }

    fn send_timeout(&self) -> MailSendTimeout {
        MailSendTimeout::DEFAULT
    }
}

/// The outbox decides on a test refusal as on a server's: a permanent refusal (550) fails the
/// row on its first attempt, and a transient one (450) or a refused login (535) is retried,
/// each with the refusal's fixed text as the row's error.
pub(super) async fn a_test_refusal_decides_like_a_servers(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    // One second apart: a retried row is due again only 5 seconds after its attempt, so each
    // pass claims only its own row.
    for (second, (code, status, text)) in (0..).zip([
        (
            550,
            MailOutboxStatus::Failed,
            "the SMTP server refused the mail permanently (reply 550)",
        ),
        (
            450,
            MailOutboxStatus::Retry,
            "the SMTP server refused the mail temporarily (reply 450)",
        ),
        (
            535,
            MailOutboxStatus::Retry,
            "the SMTP server refused the login (reply 535)",
        ),
    ]) {
        let due = instant() + Duration::seconds(second);
        let row = enqueue(
            at_time(&store, &clock, due),
            &db,
            request("refused@example.com"),
        )
        .await
        .expect("row")
        .created();
        let sender: Arc<dyn MailSender> = Arc::new(RefusingSender(code));
        let (stats, sent, failed) = pass_through(&store, &clock, &sender, due, 3).await;
        let permanent = status == MailOutboxStatus::Failed;
        assert_eq!(
            (stats.claimed, stats.sent, stats.failed, stats.retried),
            (1, 0, usize::from(permanent), usize::from(!permanent)),
            "{code}"
        );
        assert_eq!((sent, failed), (0, usize::from(permanent)), "{code}");
        let stored = store.find(row.id).await.expect("find").expect("row");
        assert_eq!(stored.status, status, "{code}");
        assert_eq!(stored.attempt_count, 1, "{code}");
        assert_eq!(stored.last_error.as_deref(), Some(text), "{code}");
    }
    db.close().await.expect("close");
    database.cleanup().await;
}
