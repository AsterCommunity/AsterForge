//! Fresh reads, leap seconds, broken or backward clocks and failures after the insert.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

fn utc(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("timestamp")
        .to_utc()
}

/// Every entry `create_in` returns equals a fresh read of its row, field by field, on every
/// backend: the store stamps it with its clock's reading in stored form (microseconds; a reading
/// with sub-microsecond digits is truncated the same way everywhere), including before 2000
/// (where `PostgreSQL`'s wire format counts from) and at the end of `MySQL`'s `datetime(6)`
/// range. The claimed row `deliver` receives, built from the listing and a clock reading with
/// sub-microsecond digits, equals a fresh read too.
pub(super) async fn returned_rows_equal_a_fresh_read(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let sub_micro = Duration::nanoseconds(999);
    let cases = [
        (at(0, 1) + sub_micro, at(0, 1)),
        (
            utc("1999-12-31T23:59:59.999999999Z"),
            utc("1999-12-31T23:59:59.999999Z"),
        ),
        (
            utc("9999-12-31T23:59:59.499999999Z"),
            utc("9999-12-31T23:59:59.499999Z"),
        ),
    ];
    let mut returned = Vec::new();
    for (reading, stored) in cases {
        let entry = enqueue(
            at_time(&store, &clock, reading),
            &db,
            request("returned@example.com"),
        )
        .await
        .expect("create")
        .created();
        assert_eq!(
            (entry.created_at, entry.updated_at, entry.next_attempt_at),
            (stored, stored, stored),
            "{reading} is stamped as {stored}"
        );
        returned.push(entry);
    }
    clock.set(at(5, 7) + sub_micro);
    let txn = transaction::begin_write(&db).await.expect("begin");
    let in_txn = store
        .create_in(&txn, request("in-txn@example.com"), &mut wake())
        .await
        .expect("create in the transaction")
        .created();
    transaction::commit(txn).await.expect("commit");
    assert_eq!(in_txn.next_attempt_at, at(5, 7));
    returned.push(in_txn);

    // A fresh read, on a connection the creates never used.
    let reader = second_connection(&database).await;
    for entry in &returned {
        assert_eq!(
            &fresh_entry(&reader, entry.id).await,
            entry,
            "the returned entry is the stored row"
        );
    }

    // Every row except the one queued in 9999 is due at this reading; its claim writes the
    // reading.
    let reading = at(60, 3) + sub_micro;
    let compared = std::sync::Mutex::new(Vec::new());
    let stats = at_time(&store, &clock, reading)
        .dispatch_due(
            &threshold_config(),
            &memory_sender(),
            |delivery| {
                let reader = &reader;
                let compared = &compared;
                async move {
                    let row = delivery.row().clone();
                    let fresh = fresh_entry(reader, row.id).await;
                    assert_eq!(row.processing_started_at, Some(at(60, 3)));
                    compared.lock().expect("compared").push((row, fresh));
                    send(delivery).await
                }
            },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!(stats.claimed, 3);
    for (claimed, fresh) in compared.into_inner().expect("compared") {
        assert_eq!(claimed, fresh, "the claimed row is the stored row");
    }
    reader.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// `2016-12-31T23:59:60` plus `nanos` nanoseconds: inside the leap second at the end of 2016,
/// in chrono's representation (sub-second nanoseconds of a billion or more).
fn leap_second(nanos: u32) -> DateTime<Utc> {
    chrono::NaiveDate::from_ymd_opt(2016, 12, 31)
        .and_then(|date| date.and_hms_nano_opt(23, 59, 59, 1_000_000_000 + nanos))
        .expect("leap second")
        .and_utc()
}

/// No timestamp inside a leap second is written, on every backend: they store it differently
/// (`SQLite` keeps `23:59:60`, `PostgreSQL` stores the next second, `MySQL` refuses it), so no
/// returned value could equal a later read everywhere. A `Clock` set inside it reads
/// `23:59:59.999999` (the guarantee every clock keeps, so the store does not hold it itself): a
/// create in it is stamped with that, as is one at the nanosecond before it; the claim and the
/// sent mark write that, the claim deadline counts from it, the claimed row equals a fresh read,
/// and a row queued at the next second is not claimed early.
pub(super) async fn leap_seconds_are_refused_or_held(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(instant());
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let before = utc("2016-12-31T23:59:59.999999Z");
    let next_second = utc("2017-01-01T00:00:00Z");
    for reading in [
        leap_second(0),
        leap_second(123_456_000),
        leap_second(999_999_999),
    ] {
        let held = enqueue(
            at_time(&store, &clock, reading),
            &db,
            request("leap@example.com"),
        )
        .await
        .expect("create inside the leap second")
        .created();
        assert_eq!(
            (held.created_at, held.next_attempt_at),
            (before, before),
            "{reading} is held"
        );
        db.execute_sql(&format!("DELETE FROM {TABLE} WHERE id = {}", held.id))
            .await
            .expect("delete");
    }
    assert_eq!(count_rows(&db, TABLE).await, 0);

    // The nanosecond before the leap second is an ordinary time.
    let last_nano = utc("2016-12-31T23:59:59.999999999Z");
    let due = enqueue(
        at_time(&store, &clock, last_nano),
        &db,
        request("due@example.com"),
    )
    .await
    .expect("create")
    .created();
    assert_eq!(due.next_attempt_at, before);
    let early = enqueue(
        at_time(&store, &clock, next_second),
        &db,
        request("early@example.com"),
    )
    .await
    .expect("create")
    .created();
    let reader = second_connection(&database).await;
    assert_eq!(fresh_entry(&reader, due.id).await, due);
    assert_eq!(fresh_entry(&reader, early.id).await, early);

    let compared = std::sync::Mutex::new(Vec::new());
    let stats = at_time(&store, &clock, leap_second(123_456_789))
        .dispatch_due(
            &threshold_config(),
            &memory_sender(),
            |delivery| {
                let reader = &reader;
                let compared = &compared;
                async move {
                    let row = delivery.row().clone();
                    let fresh = fresh_entry(reader, row.id).await;
                    compared.lock().expect("compared").push((row, fresh));
                    send(delivery).await
                }
            },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!((stats.claimed, stats.sent), (1, 1), "{stats:?}");
    let compared = compared.into_inner().expect("compared");
    assert_eq!(compared.len(), 1);
    for (claimed, fresh) in compared {
        assert_eq!(claimed.id, due.id);
        assert_eq!(claimed.processing_started_at, Some(before));
        assert_eq!(
            claimed.claim_stale_at,
            Some(before + takeover_window()),
            "the claim deadline counts from the held reading"
        );
        assert_eq!(claimed, fresh, "the claimed row is the stored row");
    }
    let sent = fresh_entry(&reader, due.id).await;
    assert_eq!(sent.status, MailOutboxStatus::Sent);
    assert_eq!(sent.sent_at, Some(before));
    assert_eq!(sent.updated_at, before);
    assert_eq!(fresh_entry(&reader, early.id).await, early, "not due yet");
    reader.close().await.expect("close");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A product `Clock` that returns a leap second breaks the contract: the dispatch refuses the
/// reading with `MailOutboxStoreError::Clock` instead of holding it, and writes nothing.
pub(super) async fn a_contract_breaking_clock_fails_the_dispatch(backend: Backend) {
    struct Broken;
    impl TimeSource for Broken {
        fn now(&self) -> DateTime<Utc> {
            leap_second(0)
        }
    }

    let (database, db) = backend.open().await;
    let store = MailOutboxStore::connect(
        &migrate_mail(&db, aster_forge_db::clock::Clock::new(Arc::new(Broken)))
            .await
            .expect("migrate"),
        instance(),
    )
    .expect("store");
    // A create through the broken clock is stamped with nothing: the insert rolls back.
    let refused = enqueue(&store, &db, request("refused@example.com"))
        .await
        .expect_err("a contract-breaking clock");
    assert!(
        matches!(
            refused,
            MailOutboxStoreError::AfterInsert(aster_forge_db::lock::StampError::Clock(
                TimestampProblem::LeapSecond
            ))
        ),
        "{refused:?}"
    );
    assert_eq!(
        count_rows(&db, TABLE).await,
        0,
        "the stamped insert rolled back"
    );
    let (queuer, _clock) = dispatcher(&db, utc("2016-12-31T23:59:59Z")).await;
    let due = enqueue(&queuer, &db, request("due@example.com"))
        .await
        .expect("create")
        .created();
    let error = store
        .dispatch_due(
            &threshold_config(),
            &memory_sender(),
            send,
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect_err("a contract-breaking clock");
    assert!(
        matches!(
            error,
            TestDispatchError::Store(MailOutboxStoreError::Clock(TimestampProblem::LeapSecond))
        ),
        "{error:?}"
    );
    assert_eq!(fresh_entry(&db, due.id).await, due, "nothing written");
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The dispatch clock steps back an hour (an NTP step, a VM migration; #219). Every comparison
/// is against stored timestamps, so a backward step only delays: a retry row is not claimed
/// before its `next_attempt_at`, a processing row is not taken over before its claim deadline,
/// and no difference is fed to anything that panics or wraps. Time moving forward again resumes
/// both.
pub(super) async fn a_clock_stepping_backwards_claims_and_takes_over_nothing_early(
    backend: Backend,
) {
    let (database, db) = backend.open().await;
    let start = instant();
    let (store, clock) = dispatcher(&db, start).await;
    // A dispatcher whose clock stays at `start` while `clock` steps back.
    let (steady, _steady_clock) = dispatcher(&db, start).await;
    let retry = enqueue(&store, &db, request("retry@example.com"))
        .await
        .expect("row")
        .created();
    let config = threshold_config();
    let stats = store
        .dispatch_due(
            &config,
            &memory_sender(),
            |_delivery| async { Err::<(), _>(TestDispatchError::Delivery) },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!((stats.claimed, stats.retried), (1, 1));
    let retry_due = start
        + Duration::seconds(
            MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN)
                .expect("valid retry policy")
                .retry_delay_secs(1),
        );

    // A row claimed at `start` whose delivery is still running while the clock steps back.
    let stuck = enqueue(&store, &db, request("stuck@example.com"))
        .await
        .expect("row")
        .created();
    let (store_ref, clock_ref, config_ref) = (&store, &clock, &config);
    let seen = std::sync::Mutex::new(Vec::new());
    let seen_ref = &seen;
    steady
        .dispatch_due(
            &config,
            &memory_sender(),
            |delivery| async move {
                if delivery.row().id == stuck.id {
                    clock_ref.advance(Duration::hours(-1));
                    let pass = store_ref
                        .dispatch_due(
                            config_ref,
                            &memory_sender(),
                            send,
                            |_context, _attempt, _subject| async {},
                            |_context, _attempt, _error| async {},
                        )
                        .await
                        .expect("dispatch behind");
                    seen_ref.lock().expect("seen").push(pass.claimed);
                }
                send(delivery).await
            },
            |_context, _attempt, _subject| async {},
            |_context, _attempt, _error| async {},
        )
        .await
        .expect("dispatch");
    assert_eq!(
        seen.into_inner().expect("seen"),
        [0],
        "an hour behind: the retry is not due and the processing row is not stale"
    );
    assert_eq!(
        fresh_entry(&db, retry.id).await.status,
        MailOutboxStatus::Retry
    );
    assert_eq!(
        fresh_entry(&db, stuck.id).await.status,
        MailOutboxStatus::Sent
    );

    // Forward again: the retry is due exactly when it was scheduled.
    clock.set(retry_due - TICK);
    assert_eq!(
        claimed_at(&store, &clock, retry_due - TICK).await,
        0,
        "a tick before the retry"
    );
    clock.set(retry_due);
    assert_eq!(
        claimed_at(&store, &clock, retry_due).await,
        1,
        "exactly at the retry"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A failure after the insert is `AfterInsert`, which says a row was written: the caller rolls
/// back, and a retry queues the mail exactly once (#211). The create is paused right after its
/// insert (`mail_outbox_create.after_insert`), and the test, in the same transaction, deletes the
/// inserted row: the stamp then finds no row (`StampError::RowGone`).
pub(super) async fn a_failed_stamp_rolls_back_and_a_retry_queues_once(backend: Backend) {
    use aster_forge_db::lock::StampError;
    use aster_forge_db::testing::interleave::Scenario;

    let (database, db) = backend.open().await;
    let clock = ManualClock::new(at(30, 0));
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let mail = MailOutboxCreate {
        idempotency_key: "once:1".to_owned(),
        ..request("once@example.com")
    };

    let scenario = Scenario::new();
    let after_insert = scenario
        .arm("mail_outbox_create.after_insert")
        .expect("arm");
    let txn = std::sync::Arc::new(transaction::begin_write(&db).await.expect("begin"));
    let (writer, writer_txn, first) = (store.clone(), txn.clone(), mail.clone());
    let create = scenario.spawn("create", async move {
        writer
            .create_in(writer_txn.as_ref(), first, &mut wake())
            .await
    });
    let paused = after_insert
        .reached()
        .await
        .expect("paused after the insert");
    txn.execute_sql(&format!(
        "DELETE FROM {TABLE} WHERE idempotency_key = 'once:1'"
    ))
    .await
    .expect("delete the inserted row");
    paused.release();
    let created = create.join().await.expect("create task");
    after_insert.disarm();
    let txn = std::sync::Arc::into_inner(txn).expect("the create released the transaction");
    transaction::rollback(txn).await.expect("rollback");
    assert!(
        matches!(
            created,
            Err(MailOutboxStoreError::AfterInsert(StampError::RowGone))
        ),
        "{created:?}"
    );

    let entry = enqueue(&store, &db, mail)
        .await
        .expect("the retry")
        .created();
    assert_eq!(fresh_entry(&db, entry.id).await, entry);
    assert_eq!(count_rows(&db, TABLE).await, 1, "queued exactly once");
    db.close().await.expect("close");
    database.cleanup().await;
}
