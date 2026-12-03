//! Store mechanics on `SQLite`, over the table the domain's migrations create: claiming, marking
//! and dispatching, which the public API reaches only through `dispatch_due`. The startup contract
//! and the facade run on every backend in `tests/mail_outbox_table.rs`.

use chrono::{Duration as ChronoDuration, TimeZone, Utc};

use aster_forge_db::DbError;
use aster_forge_db::schema::ForgeStore;
use aster_forge_db_migration::{ForgeMigrations, MigrationLockOptions, run_product_migrations};
use sea_orm::{ConnectOptions, Database, EntityTrait};
use sea_orm_migration::{MigrationTrait, MigratorTrait};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use super::{
    Entity, MailOutboxCreate, MailOutboxField, MailOutboxFieldProblem, MailOutboxStore,
    MailOutboxStoreError,
};
use crate::{
    DEFAULT_ERROR_MAX_LEN, MailOutboxDispatchConfig, MailOutboxDispatchContext,
    MailOutboxRetryPolicy, MailOutboxStatus, MailTemplateCode, StoredMailPayload,
};

/// A product without migrations of its own.
struct NoProduct;

impl MigratorTrait for NoProduct {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        Vec::new()
    }
}

/// One in-memory `SQLite` database (a single connection, so every handle sees it) migrated by
/// this domain's entries, and the store connected from it.
async fn sqlite_store() -> MailOutboxStore {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    let db = Database::connect(options)
        .await
        .expect("sqlite memory database should connect");
    let ready = run_product_migrations::<NoProduct>(
        &db,
        ForgeMigrations::new().extend(crate::migrations()),
        &MigrationLockOptions::new("aster-forge-mail-store-test"),
    )
    .await
    .expect("the mail migrations run");
    MailOutboxStore::connect(&ready).expect("the store connects")
}

fn create_request(now: chrono::DateTime<Utc>) -> MailOutboxCreate {
    MailOutboxCreate {
        template_code: MailTemplateCode::LoginEmailCode,
        to_address: "operator@example.com".to_string(),
        to_name: Some("Operator".to_string()),
        payload_json: StoredMailPayload::from("{\"code\":\"123456\"}".to_string()),
        next_attempt_at: now,
        now,
    }
}

#[tokio::test]
async fn mail_outbox_store_creates_and_counts_active_rows() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();

    let row = store
        .create(create_request(now))
        .await
        .expect("mail outbox row should insert");

    assert_eq!(row.template_code, MailTemplateCode::LoginEmailCode);
    assert_eq!(row.status, MailOutboxStatus::Pending);
    assert_eq!(store.count_active().await.expect("count should query"), 1);
}

#[tokio::test]
async fn mail_outbox_store_rejects_invalid_create_values() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();

    let error = store
        .create(MailOutboxCreate {
            to_address: " ".to_string(),
            ..create_request(now)
        })
        .await
        .expect_err("blank recipient should be rejected");
    assert!(matches!(
        error,
        MailOutboxStoreError::InvalidEntry {
            field: MailOutboxField::RecipientAddress,
            problem: MailOutboxFieldProblem::Empty,
        }
    ));
    assert_eq!(
        error.to_string(),
        "mail outbox recipient address must not be empty"
    );
}

/// Every reachable field and problem, at the limit and one byte past it. The template code's
/// `TooLong` is unreachable while `MailTemplateCode` is a closed enum whose wire values fit
/// (`outbox::tests::mail_template_code_storage_names_fit_shared_schema`).
#[tokio::test]
async fn mail_outbox_store_reports_each_invalid_field_exactly() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    let at_limit = |length: usize| "a".repeat(length);
    let cases = [
        (
            MailOutboxCreate {
                to_address: String::new(),
                ..create_request(now)
            },
            MailOutboxField::RecipientAddress,
            MailOutboxFieldProblem::Empty,
        ),
        (
            MailOutboxCreate {
                to_address: at_limit(256),
                ..create_request(now)
            },
            MailOutboxField::RecipientAddress,
            MailOutboxFieldProblem::TooLong { max_bytes: 255 },
        ),
        (
            MailOutboxCreate {
                to_name: Some(at_limit(256)),
                ..create_request(now)
            },
            MailOutboxField::RecipientName,
            MailOutboxFieldProblem::TooLong { max_bytes: 255 },
        ),
    ];
    for (request, field, problem) in cases {
        let error = store.create(request).await.expect_err("invalid");
        assert!(
            matches!(
                error,
                MailOutboxStoreError::InvalidEntry { field: f, problem: p } if f == field && p == problem
            ),
            "{error:?}"
        );
    }
    assert_eq!(
        store.count_active().await.expect("count"),
        0,
        "nothing written"
    );
    for request in [
        MailOutboxCreate {
            to_address: at_limit(255),
            ..create_request(now)
        },
        MailOutboxCreate {
            to_name: Some(at_limit(255)),
            ..create_request(now)
        },
        MailOutboxCreate {
            to_name: Some(String::new()),
            ..create_request(now)
        },
    ] {
        store.create(request).await.expect("at the limit");
    }
    assert_eq!(
        MailOutboxStoreError::InvalidEntry {
            field: MailOutboxField::TemplateCode,
            problem: MailOutboxFieldProblem::TooLong { max_bytes: 64 },
        }
        .to_string(),
        "mail outbox template code must be at most 64 bytes"
    );
}

/// A database failure keeps Forge's classification as the source, and the display text names
/// the operation, not the driver message.
#[test]
fn database_errors_are_sources_not_display_text() {
    use std::error::Error as _;
    let error = MailOutboxStoreError::from(DbError::database_operation("driver says no"));
    assert_eq!(
        error.to_string(),
        "the mail outbox database operation failed"
    );
    assert!(matches!(error, MailOutboxStoreError::Database(_)));
    assert!(
        error
            .source()
            .is_some_and(|source| source.to_string().contains("driver says no"))
    );
}
/// The product error a dispatch pass returns in these tests: a store failure, or a delivery
/// failure carried as the `DbError` the delivery callback returns.
#[derive(Debug)]
enum DispatchError {
    Store(MailOutboxStoreError),
    Delivery(DbError),
}

impl From<MailOutboxStoreError> for DispatchError {
    fn from(error: MailOutboxStoreError) -> Self {
        Self::Store(error)
    }
}

impl From<DbError> for DispatchError {
    fn from(error: DbError) -> Self {
        Self::Delivery(error)
    }
}

impl std::fmt::Display for DispatchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => error.fmt(formatter),
            Self::Delivery(error) => error.fmt(formatter),
        }
    }
}

#[tokio::test]
async fn mail_outbox_store_claims_due_rows_once() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    let row = store
        .create(create_request(now))
        .await
        .expect("mail outbox row should insert");

    let claimable = store
        .list_claimable(now, now - ChronoDuration::minutes(5), 10)
        .await
        .expect("claimable rows should query");
    assert_eq!(claimable.len(), 1);

    assert!(
        store
            .try_claim(row.id, now, now - ChronoDuration::minutes(5))
            .await
            .expect("claim should query")
    );
    assert!(
        !store
            .try_claim(
                row.id,
                now + ChronoDuration::seconds(1),
                now - ChronoDuration::minutes(5)
            )
            .await
            .expect("fresh duplicate claim should query")
    );
}

#[tokio::test]
async fn mail_outbox_store_reclaims_stale_processing_rows() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    let row = store
        .create(create_request(now))
        .await
        .expect("mail outbox row should insert");
    assert!(
        store
            .try_claim(row.id, now, now - ChronoDuration::minutes(5))
            .await
            .expect("claim should query")
    );

    let reclaimed = store
        .list_claimable(
            now + ChronoDuration::minutes(10),
            now + ChronoDuration::minutes(1),
            10,
        )
        .await
        .expect("stale processing rows should query");
    assert_eq!(reclaimed.len(), 1);
}

#[tokio::test]
async fn mail_outbox_store_marks_sent_and_clears_payload() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    let row = store
        .create(create_request(now))
        .await
        .expect("mail outbox row should insert");
    assert!(
        store
            .try_claim(row.id, now, now - ChronoDuration::minutes(5))
            .await
            .expect("claim should query")
    );

    assert!(
        store
            .mark_sent(row.id, now + ChronoDuration::seconds(2))
            .await
            .expect("mark sent should query")
    );

    let stored = Entity::find_by_id(row.id)
        .one(&store.db)
        .await
        .expect("sent row should query")
        .expect("sent row should exist");
    assert_eq!(stored.status, MailOutboxStatus::Sent);
    assert_eq!(
        stored.payload_json.as_ref(),
        StoredMailPayload::CLEARED_JSON
    );
    assert_eq!(store.count_active().await.expect("count should query"), 0);
}

#[tokio::test]
async fn mail_outbox_store_marks_retry_and_failed_only_from_processing() {
    let store = sqlite_store().await;
    let now = Utc.with_ymd_and_hms(2026, 6, 26, 1, 0, 0).unwrap();
    let row = store
        .create(create_request(now))
        .await
        .expect("mail outbox row should insert");
    assert!(
        !store
            .mark_retry(
                row.id,
                1,
                now,
                now + ChronoDuration::seconds(5),
                "smtp down"
            )
            .await
            .expect("retry without processing should query")
    );
    assert!(
        store
            .try_claim(row.id, now, now - ChronoDuration::minutes(5))
            .await
            .expect("claim should query")
    );
    assert!(
        store
            .mark_retry(
                row.id,
                1,
                now,
                now + ChronoDuration::seconds(5),
                "smtp down"
            )
            .await
            .expect("retry should query")
    );

    let retry = Entity::find_by_id(row.id)
        .one(&store.db)
        .await
        .expect("retry row should query")
        .expect("retry row should exist");
    assert_eq!(retry.status, MailOutboxStatus::Retry);
    assert_eq!(retry.attempt_count, 1);
    assert_eq!(retry.last_error.as_deref(), Some("smtp down"));

    assert!(
        store
            .try_claim(row.id, now + ChronoDuration::seconds(6), now)
            .await
            .expect("retry claim should query")
    );
    assert!(
        store
            .mark_failed(row.id, 2, now + ChronoDuration::seconds(7), "permanent")
            .await
            .expect("failed should query")
    );

    let failed = Entity::find_by_id(row.id)
        .one(&store.db)
        .await
        .expect("failed row should query")
        .expect("failed row should exist");
    assert_eq!(failed.status, MailOutboxStatus::Failed);
    assert_eq!(
        failed.payload_json.as_ref(),
        StoredMailPayload::CLEARED_JSON
    );
}

#[tokio::test]
async fn mail_outbox_store_dispatch_due_marks_sent_and_reports_context() {
    let store = sqlite_store().await;
    let now = Utc::now();
    let row = store
        .create(create_request(now - ChronoDuration::seconds(5)))
        .await
        .expect("mail outbox row should insert");
    let config = MailOutboxDispatchConfig::new(
        20,
        60,
        1,
        MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN),
    );
    let delivered_payload_len = Arc::new(AtomicUsize::new(0));
    let delivered_payload_len_for_deliver = delivered_payload_len.clone();
    let sent_context = Arc::new(Mutex::new(None::<MailOutboxDispatchContext>));
    let sent_context_for_hook = sent_context.clone();

    let stats = store
        .dispatch_due(
            &crate::SystemMailOutboxClock,
            &config,
            move |row| {
                let delivered_payload_len = delivered_payload_len_for_deliver.clone();
                async move {
                    delivered_payload_len.store(row.payload_json.as_ref().len(), Ordering::SeqCst);
                    Ok::<_, DispatchError>("Sent subject".to_string())
                }
            },
            move |context, _attempt_count, _subject| {
                let sent_context = sent_context_for_hook.clone();
                async move {
                    *sent_context
                        .lock()
                        .expect("sent context mutex should not be poisoned") = Some(context);
                }
            },
            |_context, _attempt_count, _error_message| async {},
        )
        .await
        .expect("dispatch should succeed");

    assert_eq!(stats.sent, 1);
    assert_eq!(stats.claimed, 1);
    assert_eq!(
        delivered_payload_len.load(Ordering::SeqCst),
        "{\"code\":\"123456\"}".len()
    );
    let context = sent_context
        .lock()
        .expect("sent context mutex should not be poisoned")
        .clone()
        .expect("sent hook should receive context");
    assert_eq!(context.id, row.id);
    assert_eq!(context.to_name.as_deref(), Some("Operator"));

    let stored = Entity::find_by_id(row.id)
        .one(&store.db)
        .await
        .expect("sent row should query")
        .expect("sent row should exist");
    assert_eq!(stored.status, MailOutboxStatus::Sent);
    assert_eq!(
        stored.payload_json.as_ref(),
        StoredMailPayload::CLEARED_JSON
    );
}

#[tokio::test]
async fn mail_outbox_store_dispatch_due_retries_delivery_errors() {
    let store = sqlite_store().await;
    let now = Utc::now();
    let row = store
        .create(create_request(now - ChronoDuration::seconds(5)))
        .await
        .expect("mail outbox row should insert");
    let config = MailOutboxDispatchConfig::new(
        20,
        60,
        1,
        MailOutboxRetryPolicy::new(3, DEFAULT_ERROR_MAX_LEN),
    );

    let stats = store
        .dispatch_due(
            &crate::SystemMailOutboxClock,
            &config,
            |_row| async {
                Err::<String, DispatchError>(DbError::non_retryable("smtp down").into())
            },
            |_context, _attempt_count, _subject| async {},
            |_context, _attempt_count, _error_message| async {},
        )
        .await
        .expect("dispatch should handle delivery failure as retry state");

    assert_eq!(stats.claimed, 1);
    assert_eq!(stats.retried, 1);
    let stored = Entity::find_by_id(row.id)
        .one(&store.db)
        .await
        .expect("retry row should query")
        .expect("retry row should exist");
    assert_eq!(stored.status, MailOutboxStatus::Retry);
    assert_eq!(stored.attempt_count, 1);
    assert_eq!(
        stored.last_error.as_deref(),
        Some("non-retryable error: smtp down")
    );
}
