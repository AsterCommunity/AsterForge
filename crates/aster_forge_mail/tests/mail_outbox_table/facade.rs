//! Round trips, invalid requests and creates inside the product transaction.

use super::*;

/// Every field at its limit and microsecond timestamps read back unchanged.
pub(super) async fn facade_round_trip(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let store =
        MailOutboxStore::connect_with(&migrate_mail(&db).await.expect("migrate"), instance())
            .expect("store");
    let address = format!("{}@example.com", long("a", 255 - "@example.com".len()));
    // A product's own code at the column's width.
    let code = format!("share_notice_{}", long("x", 64 - "share_notice_".len()));
    let full = MailOutboxCreate {
        // A key at its limit.
        idempotency_key: IdempotencyKey::parse(&long("k", IdempotencyKey::MAX_BYTES))
            .expect("a 191-byte key"),
        template_code: MailTemplateCode::parse(&code).expect("64-byte code"),
        to_address: address.clone(),
        to_name: Some(long("Name ", 255)),
        payload_json: StoredMailPayload::from(format!("{{\"text\":\"{}\"}}", long("p", 60_000))),
        next_attempt_at: at(90, 1),
        now: at(0, 2),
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
    assert_eq!(entry.next_attempt_at, at(90, 1));
    assert_eq!(entry.processing_started_at, None);
    assert_eq!(entry.sent_at, None);
    assert_eq!(entry.last_error, None);
    assert_eq!(entry.created_at, at(0, 2));
    assert_eq!(entry.updated_at, at(0, 2));
    // Not due yet: nothing is active-and-due, but the row counts as active.
    assert_eq!(store.count_active().await.expect("count"), 1);
    db.close().await.expect("close");
    database.cleanup().await;
}

/// Invalid requests are refused before anything is written, exactly one byte past each limit.
pub(super) async fn invalid_requests_write_nothing(backend: Backend) {
    let database = backend.database().await;
    let db = database.connect().await;
    let store =
        MailOutboxStore::connect_with(&migrate_mail(&db).await.expect("migrate"), instance())
            .expect("store");
    let now = SystemClock.now();
    for (invalid, field, problem) in [
        (
            MailOutboxCreate {
                to_address: " ".to_owned(),
                ..request("x@example.com", now)
            },
            MailOutboxField::RecipientAddress,
            MailOutboxFieldProblem::Empty,
        ),
        (
            MailOutboxCreate {
                to_address: long("a", 256),
                ..request("x@example.com", now)
            },
            MailOutboxField::RecipientAddress,
            MailOutboxFieldProblem::TooLong { max_bytes: 255 },
        ),
        (
            MailOutboxCreate {
                to_name: Some(long("n", 256)),
                ..request("x@example.com", now)
            },
            MailOutboxField::RecipientName,
            MailOutboxFieldProblem::TooLong { max_bytes: 255 },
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
    let database = backend.database().await;
    let db = database.connect().await;
    let store =
        MailOutboxStore::connect_with(&migrate_mail(&db).await.expect("migrate"), instance())
            .expect("store");
    let rolled_back = request("rolled-back@example.com", at(1, 0));
    let lent_rolled_back = request("lent-rolled-back@example.com", at(1, 0));
    let result = transaction::with_transaction(&db, async |txn| {
        store.create_in(txn, rolled_back.clone()).await?.created();
        store
            .create_in(
                &transaction::TransactionRef::new(txn),
                lent_rolled_back.clone(),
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
        let entry = store.create_in(txn, rolled_back.clone()).await?.created();
        let lent = store
            .create_in(
                &transaction::TransactionRef::new(txn),
                lent_rolled_back.clone(),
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
            store.create_in(txn, rolled_back.clone()).await?,
            store
                .create_in(
                    &transaction::TransactionRef::new(txn),
                    lent_rolled_back.clone(),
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
