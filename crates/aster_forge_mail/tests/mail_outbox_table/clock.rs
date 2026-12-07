//! Fresh reads, leap seconds, broken or backward clocks and failures after the insert.

use super::*;

fn utc(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("timestamp")
        .to_utc()
}

/// Every entry `create_in` returns equals a fresh read of its row, field by field, on
/// every backend: the timestamps are truncated to microseconds the same way everywhere,
/// including before 1970 and 2000 (where `PostgreSQL`'s wire format counts from) and at both
/// ends of `MySQL`'s `datetime(6)` range. The claimed row `deliver` receives, built from the
/// listing and a clock reading with sub-microsecond digits, equals a fresh read too.
pub(super) async fn returned_rows_equal_a_fresh_read(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let clock = ManualClock::new(instant());
    let store =
        MailOutboxStore::connect_with(&ready_at(&db, &clock).await, instance()).expect("store");
    let sub_micro = Duration::nanoseconds(999);
    let cases = [
        (at(0, 1) + sub_micro, at(0, 1)),
        (
            utc("1999-12-31T23:59:59.999999999Z"),
            utc("1999-12-31T23:59:59.999999Z"),
        ),
        (
            utc("1969-12-31T23:59:59.000000001Z"),
            utc("1969-12-31T23:59:59Z"),
        ),
        (
            utc("1000-01-01T00:00:00.000000999Z"),
            utc("1000-01-01T00:00:00Z"),
        ),
        (
            utc("9999-12-31T23:59:59.499999999Z"),
            utc("9999-12-31T23:59:59.499999Z"),
        ),
    ];
    let mut returned = Vec::new();
    for (written, stored) in cases {
        // `now` and `next_attempt_at` differ, so a swap between them shows.
        let entry = enqueue(
            &store,
            &db,
            MailOutboxCreate {
                next_attempt_at: written,
                ..request("returned@example.com", at(1, 2) + sub_micro)
            },
        )
        .await
        .expect("create")
        .created();
        assert_eq!(
            entry.next_attempt_at, stored,
            "{written} truncates to {stored}"
        );
        assert_eq!(entry.created_at, at(1, 2));
        returned.push(entry);
    }
    let txn = transaction::begin(&db).await.expect("begin");
    let in_txn = store
        .create_in(&txn, request("in-txn@example.com", at(5, 7) + sub_micro))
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

    // Every row except the one due in 9999 is due at this reading; its claim writes the reading.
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
    assert_eq!(stats.claimed, 5);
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

/// Requests with `next_attempt_at` or `now` inside a leap second (its first and last nanosecond
/// and one between) are refused with `LeapSecond` for that field, through `create_in` in a
/// transaction of its own (`enqueue`) and in one the test owns.
async fn leap_second_requests_are_refused(
    store: &MailOutboxStore,
    db: &DatabaseConnection,
    before: DateTime<Utc>,
) {
    let refused = |error: MailOutboxStoreError, field: MailOutboxField| {
        assert!(
            matches!(
                error,
                MailOutboxStoreError::InvalidEntry {
                    field: f,
                    problem: MailOutboxFieldProblem::Timestamp(TimestampProblem::LeapSecond),
                }
                    if f == field
            ),
            "{error:?}"
        );
    };
    for leap in [
        leap_second(0),
        leap_second(123_456_000),
        leap_second(999_999_999),
    ] {
        let error = enqueue(
            store,
            db,
            MailOutboxCreate {
                next_attempt_at: leap,
                ..request("leap@example.com", before)
            },
        )
        .await
        .expect_err("a leap-second next attempt");
        refused(error, MailOutboxField::NextAttemptAt);
        let error = enqueue(
            store,
            db,
            MailOutboxCreate {
                next_attempt_at: before,
                ..request("leap@example.com", leap)
            },
        )
        .await
        .expect_err("a leap-second now");
        refused(error, MailOutboxField::Now);
        let txn = transaction::begin(db).await.expect("begin");
        let error = store
            .create_in(&txn, request("leap@example.com", leap))
            .await
            .expect_err("a leap-second create_in");
        refused(error, MailOutboxField::NextAttemptAt);
        transaction::commit(txn).await.expect("commit");
    }
}

/// No timestamp inside a leap second is written, on every backend: they store it differently
/// (`SQLite` keeps `23:59:60`, `PostgreSQL` stores the next second, `MySQL` refuses it), so no
/// returned value could equal a later read everywhere. A request carrying one, as
/// `next_attempt_at` or `now`, at the leap second's first and last nanosecond, is refused with
/// `LeapSecond` before anything is written, through `create_in` in a transaction of its own
/// (`enqueue`) and in one the test owns; the nanosecond before it is stored as
/// `23:59:59.999999`. A `Clock` set inside it reads `23:59:59.999999` (the guarantee every clock
/// keeps, so the store no longer holds it itself): the claim and the sent mark write that, the
/// claim deadline counts from it, the claimed row equals a fresh read, and a row due at the next
/// second is not claimed early.
pub(super) async fn leap_seconds_are_refused_or_held(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let clock = ManualClock::new(instant());
    let store =
        MailOutboxStore::connect_with(&ready_at(&db, &clock).await, instance()).expect("store");
    let before = utc("2016-12-31T23:59:59.999999Z");
    let next_second = utc("2017-01-01T00:00:00Z");
    leap_second_requests_are_refused(&store, &db, before).await;
    assert_eq!(count_rows(&db, TABLE).await, 0);

    // The nanosecond before the leap second is an ordinary time.
    let last_nano = utc("2016-12-31T23:59:59.999999999Z");
    let due = enqueue(&store, &db, request("due@example.com", last_nano))
        .await
        .expect("create")
        .created();
    assert_eq!(due.next_attempt_at, before);
    let early = enqueue(
        &store,
        &db,
        MailOutboxCreate {
            next_attempt_at: next_second,
            ..request("early@example.com", before)
        },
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
    impl Clock for Broken {
        fn now(&self) -> DateTime<Utc> {
            leap_second(0)
        }
    }

    let database = backend.database().await;
    let db = database.connect().await;
    let store = MailOutboxStore::connect_with(
        &migrate_mail(&db)
            .await
            .expect("migrate")
            .with_clock(Arc::new(Broken)),
        instance(),
    )
    .expect("store");
    let due = enqueue(
        &store,
        &db,
        request("due@example.com", utc("2016-12-31T23:59:59Z")),
    )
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
    let database = backend.database().await;
    let db = database.connect().await;
    let start = instant();
    let (store, clock) = dispatcher(&db, start).await;
    // A dispatcher whose clock stays at `start` while `clock` steps back.
    let (steady, _steady_clock) = dispatcher(&db, start).await;
    let retry = enqueue(&store, &db, request("retry@example.com", start))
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
            MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN).retry_delay_secs(1),
        );

    // A row claimed at `start` whose delivery is still running while the clock steps back.
    let stuck = enqueue(&store, &db, request("stuck@example.com", start))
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
        claimed_at(&store, &clock, clock.now()).await,
        0,
        "a tick before the retry"
    );
    clock.set(retry_due);
    assert_eq!(
        claimed_at(&store, &clock, clock.now()).await,
        1,
        "exactly at the retry"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// A failure after the insert cannot fail the create, because nothing after the insert touches
/// the database (#211): a read-back failure used to report a queued mail as failed. The create
/// is paused right after its insert (`mail_outbox_create.after_insert`), and the test, in the
/// same transaction, reads the inserted row and deletes it: from then on a read-back finds no
/// row. The create still returns its entry, and the entry is the row the insert wrote.
pub(super) async fn a_failure_after_the_insert_cannot_fail_the_create(backend: Backend) {
    use aster_forge_db::interleave::Scenario;

    let database = backend.database().await;
    let db = database.connect().await;
    let store =
        MailOutboxStore::connect_with(&migrate_mail(&db).await.expect("migrate"), instance())
            .expect("store");
    let mail = MailOutboxCreate {
        idempotency_key: key("once:1"),
        ..request("once@example.com", at(30, 0))
    };

    let scenario = Scenario::new();
    let after_insert = scenario
        .arm("mail_outbox_create.after_insert")
        .expect("arm");
    let txn = std::sync::Arc::new(transaction::begin(&db).await.expect("begin"));
    let (writer, writer_txn) = (store.clone(), txn.clone());
    let create = scenario.spawn("create", async move {
        writer.create_in(writer_txn.as_ref(), mail).await
    });
    let paused = after_insert
        .reached()
        .await
        .expect("paused after the insert");
    let id = txn
        .query_one_raw(Statement::from_string(
            txn.get_database_backend(),
            format!("SELECT id FROM {TABLE} WHERE idempotency_key = 'once:1'"),
        ))
        .await
        .expect("read the inserted row's id")
        .expect("the insert wrote the row")
        .try_get_by_index::<i64>(0)
        .expect("id");
    let written = fresh_entry(txn.as_ref(), id).await;
    txn.execute_sql(&format!("DELETE FROM {TABLE} WHERE id = {id}"))
        .await
        .expect("delete the inserted row");
    assert_eq!(
        count_rows(txn.as_ref(), TABLE).await,
        0,
        "a read-back finds no row"
    );
    paused.release();
    let created = create.join().await.expect("create task");
    after_insert.disarm();
    let txn = std::sync::Arc::into_inner(txn).expect("the create released the transaction");
    transaction::rollback(txn).await.expect("rollback");

    let entry = created
        .unwrap_or_else(|error| {
            panic!("the queued mail was reported as failed: {error:?}");
        })
        .created();
    assert_eq!(entry, written, "the entry is the row the insert wrote");
    db.close().await.expect("close");
    database.cleanup().await;
}
