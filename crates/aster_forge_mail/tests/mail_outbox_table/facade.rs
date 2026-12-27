//! Round trips, invalid requests and creates inside the product transaction.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// Every field at its limit reads back unchanged, and the row's times are the store clock's
/// reading at the create: queued and due at once.
pub(super) async fn facade_round_trip(backend: Backend) {
    let (database, db) = backend.open().await;
    let clock = ManualClock::new(at(0, 2));
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let address = format!("{}@example.com", long("a", 255 - "@example.com".len()));
    // A product's own code at the column's width.
    let code = format!("share_notice_{}", long("x", 64 - "share_notice_".len()));
    let full = MailOutboxCreate {
        // A key at its limit.
        idempotency_key: long("k", IdempotencyKey::MAX_BYTES),
        template_code: MailTemplateCode::parse(&code).expect("64-byte code"),
        to_address: address.clone(),
        to_name: Some(long("Name ", 255)),
        payload_json: StoredMailPayload::from(format!("{{\"text\":\"{}\"}}", long("p", 60_000))),
        supersede: MailSupersede::Never,
    };
    let entry = enqueue(&store, &db, full.clone())
        .await
        .expect("create")
        .created();
    assert_eq!(entry.template_code, full.template_code);
    assert_eq!(entry.template_code.as_str().len(), 64);
    assert_eq!(entry.to_address, address);
    assert_eq!(entry.to_address.len(), 255);
    assert_eq!(entry.to_name, full.to_name);
    assert_eq!(entry.payload_json, full.payload_json);
    assert_eq!(entry.status, MailOutboxStatus::Pending);
    assert_eq!(entry.attempt_count, 0);
    assert_eq!(entry.next_attempt_at, at(0, 2));
    assert_eq!(entry.processing_started_at, None);
    assert_eq!(entry.sent_at, None);
    assert_eq!(entry.last_error, None);
    assert_eq!(entry.created_at, at(0, 2));
    assert_eq!(entry.updated_at, at(0, 2));
    assert_eq!(
        fresh_entry(&db, entry.id).await,
        entry,
        "the stamped row as stored"
    );
    assert_eq!(store.count_active().await.expect("count"), 1);
    assert_eq!(
        claimed_at(&store, &clock, at(0, 2) - TICK).await,
        0,
        "a tick before the create"
    );
    assert_eq!(
        claimed_at(&store, &clock, at(0, 2)).await,
        1,
        "due when queued"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Invalid requests are refused before anything is written, exactly one byte past each limit.
pub(super) async fn invalid_requests_write_nothing(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = MailOutboxStore::connect(
        &migrate_mail(
            &db,
            aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                aster_forge_utils::time::SystemClock,
            )),
        )
        .await
        .expect("migrate"),
        instance(),
    )
    .expect("store");
    for (invalid, field, problem) in [
        (
            MailOutboxCreate {
                to_address: " ".to_owned(),
                ..request("x@example.com")
            },
            MailOutboxField::RecipientAddress,
            MailOutboxFieldProblem::Empty,
        ),
        (
            MailOutboxCreate {
                to_address: long("a", 256),
                ..request("x@example.com")
            },
            MailOutboxField::RecipientAddress,
            MailOutboxFieldProblem::TooLong { max_bytes: 255 },
        ),
        (
            MailOutboxCreate {
                to_name: Some(long("n", 256)),
                ..request("x@example.com")
            },
            MailOutboxField::RecipientName,
            MailOutboxFieldProblem::TooLong { max_bytes: 255 },
        ),
        (
            MailOutboxCreate {
                payload_json: StoredMailPayload::from(long("p", MAIL_OUTBOX_PAYLOAD_MAX_BYTES + 1)),
                ..request("x@example.com")
            },
            MailOutboxField::Payload,
            MailOutboxFieldProblem::TooLong {
                max_bytes: MAIL_OUTBOX_PAYLOAD_MAX_BYTES,
            },
        ),
    ] {
        let error = enqueue(&store, &db, invalid).await.expect_err("invalid");
        assert!(
            matches!(
                error,
                MailOutboxStoreError::InvalidEntry { field: f, problem: p } if f == field && p == problem
            ),
            "{error:?}"
        );
    }
    assert_eq!(count_rows(&db, TABLE).await, 0);
    // At the cap, the payload is stored and read back whole on every backend: 1 MiB is over a
    // `MySQL` `text` (64 KiB), so the column is `mediumtext`.
    let at_cap = long("p", MAIL_OUTBOX_PAYLOAD_MAX_BYTES);
    let created = enqueue(
        &store,
        &db,
        MailOutboxCreate {
            payload_json: StoredMailPayload::from(at_cap.clone()),
            ..request("x@example.com")
        },
    )
    .await
    .expect("a payload at the cap");
    let MailOutboxCreateOutcome::Created(entry) = created else {
        panic!("created");
    };
    assert_eq!(fresh_entry(&db, entry.id).await.payload_json.0, at_cap);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The product error of a `with_transaction` callback in these tests.
#[derive(Debug)]
enum ProductError {
    Store(MailOutboxStoreError),
    Db(aster_forge_db::DbError),
    /// The product's own write failed, so its transaction rolls back.
    Refused,
}

impl From<aster_forge_db::DbError> for ProductError {
    fn from(error: aster_forge_db::DbError) -> Self {
        Self::Db(error)
    }
}

impl From<MailOutboxStoreError> for ProductError {
    fn from(error: MailOutboxStoreError) -> Self {
        Self::Store(error)
    }
}

impl std::fmt::Display for ProductError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => error.fmt(formatter),
            Self::Db(error) => error.fmt(formatter),
            Self::Refused => formatter.write_str("the product refused"),
        }
    }
}

/// `create_in` inside a `with_transaction` callback commits and rolls back with the product's
/// transaction, taken as the transaction itself or lent through a `TransactionRef` (as
/// `aster_forge_auth`'s witness lends it); a retry of a committed request inside another
/// transaction, lent or not, finds the row.
pub(super) async fn create_in_follows_the_product_transaction(backend: Backend) {
    let (database, db) = backend.open().await;
    let store = MailOutboxStore::connect(
        &migrate_mail(
            &db,
            aster_forge_db::clock::Clock::new(std::sync::Arc::new(
                aster_forge_utils::time::SystemClock,
            )),
        )
        .await
        .expect("migrate"),
        instance(),
    )
    .expect("store");
    let rolled_back = request("rolled-back@example.com");
    let lent_rolled_back = request("lent-rolled-back@example.com");
    let result = transaction::with_transaction(&db, async |txn| {
        store
            .create_in(txn, rolled_back.clone(), &mut wake())
            .await?
            .created();
        store
            .create_in(
                &transaction::TransactionRef::new(txn),
                lent_rolled_back.clone(),
                &mut wake(),
            )
            .await?
            .created();
        Err::<(), _>(ProductError::Refused)
    })
    .await;
    assert!(matches!(result, Err(ProductError::Refused)), "{result:?}");
    assert_eq!(count_rows(&db, TABLE).await, 0);

    // The keys of the rolled-back rows are free again.
    let (entry, lent) = transaction::with_transaction(&db, async |txn| {
        let entry = store
            .create_in(txn, rolled_back.clone(), &mut wake())
            .await?
            .created();
        let lent = store
            .create_in(
                &transaction::TransactionRef::new(txn),
                lent_rolled_back.clone(),
                &mut wake(),
            )
            .await?
            .created();
        Ok::<_, ProductError>((entry, lent))
    })
    .await
    .expect("commit");
    assert_eq!(count_rows(&db, TABLE).await, 2);
    assert_eq!(entry.to_address, "rolled-back@example.com");
    assert_eq!(lent.to_address, "lent-rolled-back@example.com");
    assert_eq!(fresh_entry(&db, entry.id).await, entry);
    assert_eq!(fresh_entry(&db, lent.id).await, lent);

    let again = transaction::with_transaction(&db, async |txn| {
        Ok::<_, ProductError>((
            store
                .create_in(txn, rolled_back.clone(), &mut wake())
                .await?,
            store
                .create_in(
                    &transaction::TransactionRef::new(txn),
                    lent_rolled_back.clone(),
                    &mut wake(),
                )
                .await?,
        ))
    })
    .await
    .expect("retry");
    assert_eq!(
        again,
        (
            MailOutboxCreateOutcome::AlreadyPresent(entry),
            MailOutboxCreateOutcome::AlreadyPresent(lent)
        )
    );
    assert_eq!(count_rows(&db, TABLE).await, 2);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// The clock is read for a new row only after its insert (D1, #286): a create paused right after
/// the insert, while the clock moves on, stamps the later reading. A reading no backend stores
/// fails the stamp as `AfterInsert`, and the transaction rolls the row back.
pub(super) async fn a_create_is_stamped_after_its_insert(backend: Backend) {
    use aster_forge_db::lock::StampError;
    use aster_forge_db::testing::interleave::Scenario;

    let (database, db) = backend.open().await;
    let clock = ManualClock::new(at(10, 0));
    let store = MailOutboxStore::connect(&ready_at(&db, &clock).await, instance()).expect("store");
    let scenario = Scenario::new();
    let inserted = scenario
        .arm("mail_outbox_create.after_insert")
        .expect("arm");
    let (creator, creator_db, queued) = (store.clone(), db.clone(), request("late@example.com"));
    let create = scenario.spawn("create", async move {
        enqueue(&creator, &creator_db, queued).await
    });
    let paused = inserted.reached().await.expect("the insert ran");
    clock.set(at(25, 7));
    paused.release();
    let entry = create
        .join()
        .await
        .expect("join")
        .expect("create")
        .created();
    assert_eq!(
        (entry.created_at, entry.updated_at, entry.next_attempt_at),
        (at(25, 7), at(25, 7), at(25, 7)),
        "read after the insert, not when the create started"
    );
    assert_eq!(fresh_entry(&db, entry.id).await, entry);

    clock.set(DateTime::UNIX_EPOCH - Duration::microseconds(1));
    let refused = enqueue(&store, &db, request("pre-epoch@example.com"))
        .await
        .expect_err("a pre-epoch reading");
    assert!(
        matches!(
            refused,
            MailOutboxStoreError::AfterInsert(StampError::Clock(TimestampProblem::BeforeUnixEpoch))
        ),
        "{refused:?}"
    );
    assert_eq!(
        count_rows(&db, TABLE).await,
        1,
        "the stamped insert rolled back"
    );
    db.close().await.expect("close");
    database.cleanup().await;
}
