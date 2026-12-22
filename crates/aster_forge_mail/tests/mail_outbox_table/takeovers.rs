//! Takeovers: the new claimant is recorded and the old one cannot overwrite it.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// What the first claimant's delivery does once the takeover is delivering.
#[derive(Clone, Copy, Debug)]
pub(super) enum FirstOutcome {
    Sent,
    Retry,
    Failed,
}

impl FirstOutcome {
    /// The first claimant's configuration: `Failed` needs its delivery to be the last attempt.
    fn config(self) -> MailOutboxDispatchConfig {
        let max_attempts = match self {
            Self::Sent | Self::Retry => 3,
            Self::Failed => 1,
        };
        MailOutboxDispatchConfig::new(
            20,
            1,
            MailOutboxRetryPolicy::new(max_attempts, DEFAULT_ERROR_MAX_LEN)
                .expect("valid retry policy"),
        )
        .expect("valid dispatch config")
    }

    async fn deliver(self, delivery: Delivery) -> Result<(), TestDispatchError> {
        match self {
            Self::Sent => send(delivery).await,
            Self::Retry | Self::Failed => Err(TestDispatchError::Delivery),
        }
    }
}

/// `claimed_by` records the instance that claimed the row last, for operators: unset on create,
/// the claimant while it delivers, overwritten by a takeover from another instance, and kept by
/// the sent mark. The first instance's mark is still refused by the version fence alone
/// (`a_taken_over_claim_cannot_overwrite_the_takeover` runs the same takeover within one
/// instance, where `claimed_by` cannot tell the claims apart).
pub(super) async fn a_takeover_records_the_new_claimant(backend: Backend) {
    let (database, db) = backend.open().await;
    let claimed = instant();
    let takeover_at = claimed + takeover_window();
    let (first_id, second_id) = (&instance(), &instance());
    let first_clock = ManualClock::new(claimed);
    let first_store =
        MailOutboxStore::connect(&ready_at(&db, &first_clock).await, first_id.clone())
            .expect("store");
    let second_store = MailOutboxStore::connect(
        &ready_at(&db, &ManualClock::new(takeover_at)).await,
        second_id.clone(),
    )
    .expect("store");
    let db_ref = &db;
    let row = enqueue(
        at_time(&first_store, &first_clock, claimed - Duration::seconds(1)),
        &db,
        request("claimant@example.com"),
    )
    .await
    .expect("row")
    .created();
    assert_eq!(row.claimed_by, None, "no claim yet");
    let (first_delivering, takeover_delivering, release_takeover) =
        (&Notify::new(), &Notify::new(), &Notify::new());
    first_clock.set(claimed);
    let first = async {
        first_store
            .dispatch_due(
                &threshold_config(),
                &memory_sender(),
                |delivery| async move {
                    let delivered = delivery.row();
                    assert_eq!(delivered.claimed_by.as_ref(), Some(first_id));
                    assert_eq!(
                        fresh_entry(db_ref, delivered.id).await.claimed_by,
                        Some(first_id.clone())
                    );
                    first_delivering.notify_one();
                    takeover_delivering.notified().await;
                    send(delivery).await
                },
                |_context, _attempt, _subject| async { panic!("the first claim was lost") },
                |_context, _attempt, _error| async { panic!("the first claim was lost") },
            )
            .await
            .expect("first dispatch")
    };
    let takeover = async {
        first_delivering.notified().await;
        let stats = second_store
            .dispatch_due(
                &threshold_config(),
                &memory_sender(),
                |delivery| async move {
                    let taken = delivery.row();
                    assert_eq!(taken.claimed_by.as_ref(), Some(second_id));
                    assert_eq!(
                        fresh_entry(db_ref, taken.id).await.claimed_by,
                        Some(second_id.clone()),
                        "the takeover overwrote the claimant"
                    );
                    takeover_delivering.notify_one();
                    release_takeover.notified().await;
                    send(delivery).await
                },
                |_context, _attempt, _subject| async {},
                |_context, _attempt, _error| async {},
            )
            .await
            .expect("takeover dispatch");
        assert_eq!(stats.claimed, 1, "the stale claim was not taken over");
        stats
    };
    // The first claimant finishes (and loses its mark) before the takeover is released.
    let (first_stats, takeover_stats) = tokio::join!(
        async {
            let stats = first.await;
            release_takeover.notify_one();
            stats
        },
        takeover
    );
    assert_eq!((first_stats.claimed, first_stats.claims_lost), (1, 1));
    assert_eq!((takeover_stats.claimed, takeover_stats.sent), (1, 1));
    let sent = fresh_entry(&db, row.id).await;
    assert_eq!(sent.status, MailOutboxStatus::Sent);
    assert_eq!(
        sent.claimed_by,
        Some(second_id.clone()),
        "the sent mark keeps the claimant"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A row claimed by a first dispatcher at `claimed` is taken over by a second one at the stale
/// threshold while the first is still delivering. The first then finishes with `outcome`: its
/// mark writes nothing and the pass reports the lost claim, the row stays the takeover's claim
/// with its payload, and the takeover's own mark applies.
pub(super) async fn a_taken_over_claim_cannot_overwrite_the_takeover(
    backend: Backend,
    outcome: FirstOutcome,
) {
    let (database, db) = backend.open().await;
    let claimed = instant();
    let takeover_at = claimed + takeover_window();
    let (store, clock) = dispatcher(&db, claimed).await;
    let (taker, _taker_clock) = dispatcher(&db, takeover_at).await;
    let row = enqueue(
        at_time(&store, &clock, claimed - Duration::seconds(1)),
        &db,
        request("contended@example.com"),
    )
    .await
    .expect("row")
    .created();
    clock.set(claimed);
    let (first_delivering, takeover_delivering, release_takeover) =
        (&Notify::new(), &Notify::new(), &Notify::new());

    let first = async {
        let stats = store
            .dispatch_due(
                &outcome.config(),
                &memory_sender(),
                |delivery| async move {
                    first_delivering.notify_one();
                    takeover_delivering.notified().await;
                    outcome.deliver(delivery).await
                },
                |_context, _attempt, _subject| async { panic!("the first claim was lost") },
                |_context, _attempt, _error| async { panic!("the first claim was lost") },
            )
            .await
            .expect("first dispatch");
        // The takeover is still delivering: the row must still be its claim.
        let row_now = stored_row(&db, row.id).await;
        release_takeover.notify_one();
        (stats, row_now)
    };
    let takeover = async {
        first_delivering.notified().await;
        let stats = taker
            .dispatch_due(
                &threshold_config(),
                &memory_sender(),
                |delivery| async move {
                    assert_eq!(delivery.row().processing_started_at, Some(takeover_at));
                    takeover_delivering.notify_one();
                    release_takeover.notified().await;
                    send(delivery).await
                },
                |_context, _attempt, _subject| async {},
                |_context, _attempt, _error| async {},
            )
            .await
            .expect("takeover dispatch");
        // Without a takeover the first claimant would wait for it forever: fail instead.
        assert_eq!(
            stats.claimed, 1,
            "{outcome:?}: the stale claim was not taken over"
        );
        stats
    };
    let ((first_stats, while_taken_over), takeover_stats) = tokio::join!(first, takeover);

    assert_eq!(
        first_stats,
        DispatchStats {
            claimed: 1,
            claims_lost: 1,
            ..DispatchStats::default()
        },
        "{outcome:?}"
    );
    assert_eq!(
        while_taken_over,
        StoredRow {
            status: "processing".to_owned(),
            attempt_count: 0,
            processing_started_at: Some(takeover_at),
            payload_json: r#"{"code":"123456"}"#.to_owned(),
        },
        "{outcome:?}: the first claimant's mark wrote nothing"
    );
    assert_eq!(
        (takeover_stats.claimed, takeover_stats.sent),
        (1, 1),
        "{outcome:?}: the takeover's outcome stands"
    );
    assert_eq!(
        stored_row(&db, row.id).await,
        StoredRow {
            status: "sent".to_owned(),
            attempt_count: 0,
            processing_started_at: None,
            payload_json: StoredMailPayload::CLEARED_JSON.to_owned(),
        },
        "{outcome:?}"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A row that a second dispatcher claims, fails and schedules for a retry after the first one
/// listed it, due again exactly when the first one reaches it, is not claimed from the first
/// one's stale listing. Every delivery sees the row as claimed, so this row is delivered exactly
/// `max_attempts` times.
pub(super) async fn a_retry_after_the_listing_does_not_lose_an_attempt(backend: Backend) {
    let (database, db) = backend.open().await;
    let first_at = instant();
    let (store, clock) = dispatcher(&db, first_at).await;
    let created = first_at - Duration::seconds(10);
    enqueue(
        at_time(&store, &clock, created),
        &db,
        request("first@example.com"),
    )
    .await
    .expect("row")
    .created();
    let contended = enqueue(&store, &db, request("contended@example.com"))
        .await
        .expect("row")
        .created();
    clock.set(first_at);
    let policy = MailOutboxRetryPolicy::new(2, DEFAULT_ERROR_MAX_LEN).expect("valid retry policy");
    let config =
        MailOutboxDispatchConfig::new(20, 1, policy.clone()).expect("valid dispatch config");
    // The second dispatcher's retry is due exactly at the first one's clock.
    let second_at = first_at - Duration::seconds(policy.retry_delay_secs(1));
    let deliveries = std::sync::Mutex::new(Vec::new());
    let (second_store, _second_clock) = dispatcher(&db, second_at).await;

    // Delivers at `now`: records the attempt count and claim, and fails the contended row.
    let (deliveries_ref, contended_id) = (&deliveries, contended.id);
    let deliver = move |delivery: Delivery, now: DateTime<Utc>| async move {
        let row = delivery.row();
        assert_eq!(row.status, MailOutboxStatus::Processing, "the claimed row");
        assert_eq!(row.processing_started_at, Some(now), "the claimed row");
        if row.id == contended_id {
            let mut seen = deliveries_ref.lock().expect("deliveries");
            seen.push(row.attempt_count);
            Err(TestDispatchError::Delivery)
        } else {
            send(delivery).await
        }
    };

    let stats = store
        .dispatch_due(
            &config,
            &memory_sender(),
            |delivery| async {
                if delivery.row().id != contended.id {
                    // While the first dispatcher delivers the first row, a second one with an
                    // earlier clock claims the contended row and fails it.
                    let second = second_store
                        .dispatch_due(
                            &config,
                            &memory_sender(),
                            |delivery| deliver(delivery, second_at),
                            |_context, _attempt, _subject| async {},
                            |_context, _attempt, _error| async {},
                        )
                        .await
                        .expect("second dispatch");
                    assert_eq!((second.claimed, second.retried), (1, 1));
                }
                deliver(delivery, first_at).await
            },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("first dispatch");
    assert_eq!(
        (stats.claimed, stats.sent, stats.retried),
        (1, 1, 0),
        "the stale listing does not claim the contended row: {stats:?}"
    );
    assert_eq!(*deliveries.lock().expect("deliveries"), [0]);

    // The contended row's retry is due at the first dispatcher's clock: its last attempt.
    let stats = store
        .dispatch_due(
            &config,
            &memory_sender(),
            |delivery| deliver(delivery, first_at),
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("last attempt");
    assert_eq!((stats.claimed, stats.failed), (1, 1));
    assert_eq!(
        *deliveries.lock().expect("deliveries"),
        [0, 1],
        "exactly max_attempts deliveries, each with the stored attempt count"
    );
    let failed = stored_row(&db, contended.id).await;
    assert_eq!(
        (failed.status.as_str(), failed.attempt_count),
        ("failed", 2)
    );
    assert_eq!(
        claimed_at(&store, &clock, first_at + Duration::days(1)).await,
        0
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
