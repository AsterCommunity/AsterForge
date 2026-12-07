//! Due rows, stale claims, takeovers waiting for deadlines and claims released unsent.

use super::*;

/// A row is due exactly at `next_attempt_at` on the injected clock, not a tick before; a failed
/// delivery schedules the retry from the same clock, due exactly `retry_delay_secs(1)` later.
pub(super) async fn a_row_is_due_exactly_at_its_next_attempt(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let clock = ManualClock::new(instant());
    let store =
        MailOutboxStore::connect_with(&ready_at(&db, &clock).await, instance()).expect("store");
    let due = instant();
    enqueue(
        &store,
        &db,
        MailOutboxCreate {
            now: due - Duration::seconds(1),
            ..request("due@example.com", due)
        },
    )
    .await
    .expect("row")
    .created();
    assert_eq!(
        claimed_at(&store, &clock, due - TICK).await,
        0,
        "a tick early"
    );
    // Exactly due: claimed, and the failed delivery is scheduled from this same instant.
    let failed_at = due;
    let stats = at_time(&store, &clock, failed_at)
        .dispatch_due(
            &threshold_config(),
            &memory_sender(),
            |_delivery| async { Err::<(), _>(TestDispatchError::Delivery) },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!((stats.claimed, stats.retried), (1, 1), "exactly due");
    let retry_due = failed_at
        + Duration::seconds(
            MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN).retry_delay_secs(1),
        );
    assert_eq!(
        claimed_at(&store, &clock, retry_due - TICK).await,
        0,
        "a tick before the retry"
    );
    assert_eq!(
        claimed_at(&store, &clock, retry_due).await,
        1,
        "exactly at the retry"
    );
    assert_eq!(store.count_active().await.expect("count"), 0, "sent");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A processing row can be taken over exactly the takeover window (`processing_stale`) after its claim on the
/// injected clock, not a tick before.
pub(super) async fn a_processing_row_is_taken_over_exactly_when_stale(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let claimed = instant();
    let (store, _clock) = dispatcher(&db, claimed).await;
    enqueue(
        &store,
        &db,
        request("stuck@example.com", claimed - Duration::seconds(1)),
    )
    .await
    .expect("row")
    .created();
    let stale = claimed + takeover_window();
    let seen = std::sync::Mutex::new(Vec::new());
    let (taker, taker_clock) = dispatcher(&db, stale).await;
    let (taker, taker_clock, seen_ref) = (&taker, &taker_clock, &seen);
    let stats = store
        .dispatch_due(
            &threshold_config(),
            &memory_sender(),
            // While this claim is still processing, a second dispatcher looks at the row.
            |delivery| async move {
                let early = claimed_at(taker, taker_clock, stale - TICK).await;
                let takeover = claimed_at(taker, taker_clock, stale).await;
                seen_ref.lock().expect("seen").extend([early, takeover]);
                send(delivery).await
            },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!(stats.claimed, 1, "the first claim");
    assert_eq!(
        seen.into_inner().expect("seen"),
        [0, 1],
        "no takeover a tick before stale, a takeover exactly at it"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The claimant's own window decides when its claim may be taken over (#239). A dispatcher with
/// a one-hour send timeout claims a row; while it is still sending, a dispatcher with a
/// one-second timeout looks at the row: not at the end of its own, shorter window (where the
/// taker's window used to decide), not a tick before the claimant's deadline, and exactly at it.
pub(super) async fn a_takeover_waits_for_the_claimants_own_deadline(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let claimed = instant();
    let (long_store, _long_clock) = dispatcher(&db, claimed).await;
    let (short_store, short_clock) = dispatcher(&db, claimed).await;
    let (long, short) = (
        test_sender(std::time::Duration::from_hours(1), 0),
        test_sender(std::time::Duration::from_secs(1), 0),
    );
    let window = |sender: &Arc<dyn MailSender>| {
        Duration::from_std(threshold_config().processing_stale(sender.send_timeout()))
            .expect("a window")
    };
    let (long_window, short_window) = (window(&long), window(&short));
    assert!(short_window < long_window);
    let row = enqueue(
        &long_store,
        &db,
        request("long@example.com", claimed - Duration::seconds(1)),
    )
    .await
    .expect("row")
    .created();
    let seen = std::sync::Mutex::new(Vec::new());
    let (db_ref, short_store, short_clock, short, seen_ref) =
        (&db, &short_store, &short_clock, &short, &seen);
    let stats = long_store
        .dispatch_due(
            &threshold_config(),
            &long,
            |delivery| async move {
                assert_eq!(
                    fresh_entry(db_ref, delivery.row().id).await.claim_stale_at,
                    Some(claimed + long_window),
                    "the claim records the claimant's own deadline"
                );
                let mut takeovers = Vec::new();
                for at in [
                    claimed + short_window,
                    claimed + long_window - TICK,
                    claimed + long_window,
                ] {
                    takeovers.push(claimed_through(short_store, short_clock, short, at).await);
                }
                seen_ref.lock().expect("seen").extend(takeovers);
                send(delivery).await
            },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("long dispatch");
    assert_eq!(
        seen.into_inner().expect("seen"),
        [0, 0, 1],
        "no takeover at the taker's window or a tick before the claimant's deadline, one at it"
    );
    assert_eq!((stats.claimed, stats.claims_lost), (1, 1), "taken over");
    let taken = fresh_entry(&db, row.id).await;
    assert_eq!(taken.status, MailOutboxStatus::Sent, "the takeover's send");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// What a paused pass's `deliver` saw: the claim time and deadline stored for its row when it
/// started, or `None` when `deliver` never ran.
type Delivered = Arc<std::sync::Mutex<Option<(Option<DateTime<Utc>>, Option<DateTime<Utc>>)>>>;

/// Spawns one pass of `store` at `clock` through `sender` in `scenario`. Its `deliver` records
/// in `delivered` what is stored for the claimed row, then sends.
fn spawn_pass(
    scenario: &aster_forge_db::interleave::Scenario,
    store: &MailOutboxStore,
    db: &DatabaseConnection,
    sender: &Arc<dyn MailSender>,
    delivered: &Delivered,
) -> aster_forge_db::interleave::ScenarioTask<Result<DispatchStats, TestDispatchError>> {
    let (store, db, sender, delivered) =
        (store.clone(), db.clone(), sender.clone(), delivered.clone());
    scenario.spawn("dispatch", async move {
        store
            .dispatch_due(
                &threshold_config(),
                &sender,
                |delivery| {
                    let (db, delivered) = (db.clone(), delivered.clone());
                    async move {
                        let claimed = fresh_entry(&db, delivery.row().id).await;
                        *delivered.lock().expect("delivered") =
                            Some((claimed.processing_started_at, claimed.claim_stale_at));
                        send(delivery).await
                    }
                },
                |_context, _attempt, _subject| async {},
                |_context, _attempt, _error| async {},
            )
            .await
    })
}

/// A claim delayed before it takes effect records its claim time and deadline from when it took
/// effect, never from before the delay (#239). Another connection holds the row's write lock
/// while the pass lists the row and starts its claim, so the claim waits for it; the pass then
/// pauses right after it got the lock (`mail_outbox_claim.locked`), standing for the rest of
/// any wait, while the clock moves on ten minutes. The claim records the later time and the
/// full window from it. (A claim that read the clock before the lock would record a deadline
/// ten minutes early, and another dispatcher could take the row over while this one still
/// sends.)
pub(super) async fn a_delayed_claim_takes_its_deadline_from_after_the_lock(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let clock = ManualClock::new(instant());
    let store =
        MailOutboxStore::connect_with(&ready_at(&db, &clock).await, instance()).expect("store");
    let listed_at = instant();
    let row = enqueue(
        &store,
        &db,
        request("delayed@example.com", listed_at - Duration::seconds(1)),
    )
    .await
    .expect("row")
    .created();
    clock.set(listed_at);
    let other = second_connection(&database).await;
    // `BEGIN IMMEDIATE` holds the writer lock on SQLite; the row lock elsewhere.
    let holder = transaction::begin(&other).await.expect("begin");
    if !matches!(backend, Backend::Sqlite) {
        holder
            .execute_sql(&format!(
                "SELECT id FROM {TABLE} WHERE id = {} FOR UPDATE",
                row.id
            ))
            .await
            .expect("lock the row");
    }

    let scenario = aster_forge_db::interleave::Scenario::new();
    let locked = scenario.arm("mail_outbox_claim.locked").expect("arm");
    let delivered = Delivered::default();
    let pass = spawn_pass(&scenario, &store, &db, &memory_sender(), &delivered);
    transaction::rollback(holder)
        .await
        .expect("release the lock");
    let paused = locked.reached().await.expect("the claim got the lock");
    let effective = listed_at + Duration::minutes(10);
    clock.set(effective);
    paused.release();
    let stats = pass.join().await.expect("pass task").expect("dispatch");
    locked.disarm();
    assert_eq!((stats.claimed, stats.sent), (1, 1), "{stats:?}");
    assert_eq!(
        delivered.lock().expect("delivered").take(),
        Some((Some(effective), Some(effective + takeover_window()))),
        "the claim time and deadline are from after the lock"
    );
    other.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The window left after a claim must cover the whole send timeout before `deliver` starts
/// (#239). The pass pauses right after its claim committed (`mail_outbox_claim.committed`) and
/// the clock moves on: to one tick short of the send timeout before the deadline, the claim is
/// released unsent (due again at once, attempt count unchanged, the reason as its error); to
/// exactly the send timeout before it, the next pass delivers.
pub(super) async fn a_claim_without_a_send_timeout_left_is_released_unsent(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let clock = ManualClock::new(instant());
    let store =
        MailOutboxStore::connect_with(&ready_at(&db, &clock).await, instance()).expect("store");
    let first = instant();
    let row = enqueue(
        &store,
        &db,
        request("late@example.com", first - Duration::seconds(1)),
    )
    .await
    .expect("row")
    .created();
    let sender = memory_sender();
    let send_timeout = Duration::from_std(sender.send_timeout().get()).expect("a timeout");
    clock.set(first);
    let scenario = aster_forge_db::interleave::Scenario::new();
    let committed = scenario.arm("mail_outbox_claim.committed").expect("arm");

    // One tick short: released unsent.
    let delivered = Delivered::default();
    let pass = spawn_pass(&scenario, &store, &db, &sender, &delivered);
    let paused = committed.reached().await.expect("the claim committed");
    let released_at = first + takeover_window() - send_timeout + TICK;
    clock.set(released_at);
    paused.release();
    let stats = pass.join().await.expect("pass task").expect("dispatch");
    assert_eq!(
        (stats.claimed, stats.sent, stats.retried),
        (1, 0, 1),
        "{stats:?}"
    );
    assert_eq!(
        *delivered.lock().expect("delivered"),
        None,
        "never delivered"
    );
    assert!(captured(&sender).is_empty(), "nothing sent");
    let released = fresh_entry(&db, row.id).await;
    assert_eq!(
        (
            released.status,
            released.attempt_count,
            released.next_attempt_at,
            released.claim_stale_at,
        ),
        (MailOutboxStatus::Retry, 0, released_at, None),
        "due again at once, the attempt not counted"
    );
    assert!(
        released
            .last_error
            .as_deref()
            .is_some_and(|error| error.starts_with("mail outbox claim released unsent")),
        "{:?}",
        released.last_error
    );

    // Exactly the send timeout left: delivered.
    let second = released_at;
    clock.set(second);
    let pass = spawn_pass(&scenario, &store, &db, &sender, &delivered);
    let paused = committed.reached().await.expect("the claim committed");
    clock.set(second + takeover_window() - send_timeout);
    paused.release();
    let stats = pass.join().await.expect("pass task").expect("dispatch");
    committed.disarm();
    assert_eq!((stats.claimed, stats.sent), (1, 1), "{stats:?}");
    assert_eq!(
        *delivered.lock().expect("delivered"),
        Some((Some(second), Some(second + takeover_window()))),
        "delivered from the second claim"
    );
    assert_eq!(captured(&sender).len(), 1, "sent once");
    db.close().await.expect("close");
    database.cleanup().await;
}
