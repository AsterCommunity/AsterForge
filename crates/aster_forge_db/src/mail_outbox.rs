//! Database-backed mail outbox table and dispatch store.
//!
//! Aster products share the same mail outbox persistence mechanics: enqueue a
//! rendered-template payload, claim due rows, move failed deliveries to retry or
//! failed, clear sensitive payload JSON after terminal states, and count active
//! rows. Products still own template rendering, audit records, and the business
//! context that creates outbox rows.

use std::future::Future;

use chrono::{DateTime, Duration, Utc};
use sea_orm::entity::prelude::*;
use sea_orm::{
    ActiveEnum, ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection,
    EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set, sea_query::Expr,
};

use crate::DbError;
use aster_forge_mail::{
    DispatchStats, MailOutboxDispatchConfig, MailOutboxDispatchContext, MailOutboxDispatchRow,
    MailOutboxStatus, MailTemplateCode, StoredMailPayload,
};

const MAIL_TEMPLATE_CODE_MAX_BYTES: usize = 64;
const MAIL_OUTBOX_TO_ADDRESS_MAX_LEN: usize = 255;
const MAIL_OUTBOX_TO_NAME_MAX_LEN: usize = 255;

/// `SeaORM` model for `mail_outbox`.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_mail_outbox")]
pub struct Model {
    /// Stable row id.
    #[sea_orm(primary_key)]
    pub id: i64,
    /// Shared Aster mail template code.
    #[sea_orm(column_type = "String(StringLen::N(64))")]
    pub template_code: MailTemplateCode,
    /// Recipient email address.
    #[sea_orm(column_type = "String(StringLen::N(255))")]
    pub to_address: String,
    /// Optional recipient display name.
    #[sea_orm(column_type = "String(StringLen::N(255))")]
    pub to_name: Option<String>,
    /// Stored template payload JSON.
    #[sea_orm(column_type = "Text")]
    pub payload_json: StoredMailPayload,
    /// Dispatch status.
    #[sea_orm(column_type = "String(StringLen::N(16))")]
    pub status: MailOutboxStatus,
    /// Delivery attempt count.
    #[sea_orm(default_value = 0)]
    pub attempt_count: i32,
    /// Next delivery attempt timestamp.
    pub next_attempt_at: DateTimeUtc,
    /// Processing claim timestamp.
    pub processing_started_at: Option<DateTimeUtc>,
    /// Sent timestamp.
    pub sent_at: Option<DateTimeUtc>,
    /// Last delivery error.
    #[sea_orm(column_type = "Text")]
    pub last_error: Option<String>,
    /// Row creation timestamp.
    pub created_at: DateTimeUtc,
    /// Row update timestamp.
    pub updated_at: DateTimeUtc,
}

impl MailOutboxDispatchRow for Model {
    fn id(&self) -> i64 {
        self.id
    }

    fn attempt_count(&self) -> i32 {
        self.attempt_count
    }

    fn template_code(&self) -> &str {
        self.template_code.as_str()
    }

    fn to_address(&self) -> &str {
        &self.to_address
    }

    fn to_name(&self) -> Option<&str> {
        self.to_name.as_deref()
    }
}

/// `SeaORM` relation marker; the entity defines no relations.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

/// Product request to enqueue one mail outbox row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailOutboxCreate {
    /// Shared Aster mail template code.
    pub template_code: MailTemplateCode,
    /// Recipient email address.
    pub to_address: String,
    /// Optional recipient display name.
    pub to_name: Option<String>,
    /// Stored template payload JSON.
    pub payload_json: StoredMailPayload,
    /// Initial next attempt timestamp.
    pub next_attempt_at: DateTime<Utc>,
    /// Row creation/update timestamp.
    pub now: DateTime<Utc>,
}

/// SeaORM-backed mail outbox store.
#[derive(Clone)]
pub struct MailOutboxDbStore {
    db: DatabaseConnection,
}

impl MailOutboxDbStore {
    /// Creates a mail outbox store from a `SeaORM` database connection.
    #[must_use]
    pub const fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// Enqueues one pending mail outbox row.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn create(&self, request: MailOutboxCreate) -> crate::Result<Model> {
        create_mail_outbox_row(&self.db, request).await
    }

    /// Lists rows that are due or stale enough to be reclaimed.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn list_claimable(
        &self,
        now: DateTime<Utc>,
        stale_before: DateTime<Utc>,
        limit: u64,
    ) -> crate::Result<Vec<Model>> {
        list_claimable(&self.db, now, stale_before, limit).await
    }

    /// Attempts to claim one row for processing.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn try_claim(
        &self,
        id: i64,
        now: DateTime<Utc>,
        stale_before: DateTime<Utc>,
    ) -> crate::Result<bool> {
        try_claim(&self.db, id, now, stale_before).await
    }

    /// Marks a processing row as sent and clears its sensitive payload.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn mark_sent(&self, id: i64, sent_at: DateTime<Utc>) -> crate::Result<bool> {
        mark_sent(&self.db, id, sent_at).await
    }

    /// Marks a processing row for retry.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn mark_retry(
        &self,
        id: i64,
        attempt_count: i32,
        next_attempt_at: DateTime<Utc>,
        last_error: &str,
    ) -> crate::Result<bool> {
        mark_retry(&self.db, id, attempt_count, next_attempt_at, last_error).await
    }

    /// Marks a processing row as permanently failed and clears its sensitive payload.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn mark_failed(
        &self,
        id: i64,
        attempt_count: i32,
        failed_at: DateTime<Utc>,
        last_error: &str,
    ) -> crate::Result<bool> {
        mark_failed(&self.db, id, attempt_count, failed_at, last_error).await
    }

    /// Counts pending or retry rows.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn count_active(&self) -> crate::Result<u64> {
        count_active(&self.db).await
    }

    /// Runs one shared dispatch pass using the standard database-backed outbox mechanics.
    ///
    /// Forge owns list/claim/mark/retry/failure persistence for the shared `mail_outbox` table.
    /// Products only provide rendering/delivery and audit hooks, which keeps every Aster service on
    /// the same state machine without copying payload-heavy rows across persistence callbacks.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn dispatch_due<E, Deliver, DeliverFut, OnSent, OnSentFut, OnFailed, OnFailedFut>(
        &self,
        config: &MailOutboxDispatchConfig,
        deliver: Deliver,
        on_sent: OnSent,
        on_failed: OnFailed,
    ) -> std::result::Result<DispatchStats, E>
    where
        E: From<DbError> + std::fmt::Display,
        Deliver: FnMut(Model) -> DeliverFut,
        DeliverFut: Future<Output = std::result::Result<String, E>>,
        OnSent: FnMut(MailOutboxDispatchContext, i32, String) -> OnSentFut,
        OnSentFut: Future<Output = ()>,
        OnFailed: FnMut(MailOutboxDispatchContext, i32, String) -> OnFailedFut,
        OnFailedFut: Future<Output = ()>,
    {
        aster_forge_mail::dispatch_mail_outbox(
            config,
            |batch_size, stale_secs| async move {
                let now = Utc::now();
                let stale_before = now - Duration::seconds(stale_secs);
                self.list_claimable(now, stale_before, batch_size)
                    .await
                    .map_err(E::from)
            },
            |id| async move {
                let now = Utc::now();
                let stale_before = now - Duration::seconds(config.processing_stale_secs);
                self.try_claim(id, now, stale_before).await.map_err(E::from)
            },
            deliver,
            |id, _attempt| async move { self.mark_sent(id, Utc::now()).await.map_err(E::from) },
            |id, attempt_count, retry_delay_secs, error_message| async move {
                let retry_at = Utc::now() + Duration::seconds(retry_delay_secs);
                self.mark_retry(id, attempt_count, retry_at, &error_message)
                    .await
                    .map_err(E::from)
            },
            |id, attempt_count, error_message| async move {
                self.mark_failed(id, attempt_count, Utc::now(), &error_message)
                    .await
                    .map_err(E::from)
            },
            on_sent,
            on_failed,
        )
        .await
    }
}

/// Enqueues one pending mail outbox row using any `SeaORM` connection or transaction.
///
/// # Errors
///
/// Returns an error when the database operation fails.
pub async fn create_mail_outbox_row<C>(db: &C, request: MailOutboxCreate) -> crate::Result<Model>
where
    C: ConnectionTrait,
{
    validate_create(&request)?;
    ActiveModel {
        template_code: Set(request.template_code),
        to_address: Set(request.to_address),
        to_name: Set(request.to_name),
        payload_json: Set(request.payload_json),
        status: Set(MailOutboxStatus::Pending),
        attempt_count: Set(0),
        next_attempt_at: Set(request.next_attempt_at),
        processing_started_at: Set(None),
        sent_at: Set(None),
        last_error: Set(None),
        created_at: Set(request.now),
        updated_at: Set(request.now),
        ..Default::default()
    }
    .insert(db)
    .await
    .map_err(DbError::from)
}

async fn list_claimable<C>(
    db: &C,
    now: DateTime<Utc>,
    stale_before: DateTime<Utc>,
    limit: u64,
) -> crate::Result<Vec<Model>>
where
    C: ConnectionTrait,
{
    Entity::find()
        .filter(claimable_condition(now, stale_before))
        .order_by_asc(Column::CreatedAt)
        .limit(limit)
        .all(db)
        .await
        .map_err(DbError::from)
}

async fn try_claim<C>(
    db: &C,
    id: i64,
    now: DateTime<Utc>,
    stale_before: DateTime<Utc>,
) -> crate::Result<bool>
where
    C: ConnectionTrait,
{
    let result = Entity::update_many()
        .col_expr(
            Column::Status,
            Expr::value(MailOutboxStatus::Processing.to_value()),
        )
        .col_expr(Column::ProcessingStartedAt, Expr::value(Some(now)))
        .col_expr(Column::UpdatedAt, Expr::value(now))
        .filter(Column::Id.eq(id))
        .filter(claimable_condition(now, stale_before))
        .exec(db)
        .await
        .map_err(DbError::from)?;
    Ok(result.rows_affected == 1)
}

async fn mark_sent<C>(db: &C, id: i64, sent_at: DateTime<Utc>) -> crate::Result<bool>
where
    C: ConnectionTrait,
{
    let result = Entity::update_many()
        .col_expr(
            Column::Status,
            Expr::value(MailOutboxStatus::Sent.to_value()),
        )
        .col_expr(Column::SentAt, Expr::value(Some(sent_at)))
        .col_expr(
            Column::ProcessingStartedAt,
            Expr::value(Option::<DateTime<Utc>>::None),
        )
        .col_expr(Column::LastError, Expr::value(Option::<String>::None))
        .col_expr(
            Column::PayloadJson,
            Expr::value(StoredMailPayload::CLEARED_JSON),
        )
        .col_expr(Column::UpdatedAt, Expr::value(sent_at))
        .filter(Column::Id.eq(id))
        .filter(Column::Status.eq(MailOutboxStatus::Processing))
        .exec(db)
        .await
        .map_err(DbError::from)?;
    Ok(result.rows_affected == 1)
}

async fn mark_retry<C>(
    db: &C,
    id: i64,
    attempt_count: i32,
    next_attempt_at: DateTime<Utc>,
    last_error: &str,
) -> crate::Result<bool>
where
    C: ConnectionTrait,
{
    let result = Entity::update_many()
        .col_expr(
            Column::Status,
            Expr::value(MailOutboxStatus::Retry.to_value()),
        )
        .col_expr(Column::AttemptCount, Expr::value(attempt_count))
        .col_expr(Column::NextAttemptAt, Expr::value(next_attempt_at))
        .col_expr(
            Column::ProcessingStartedAt,
            Expr::value(Option::<DateTime<Utc>>::None),
        )
        .col_expr(Column::LastError, Expr::value(Some(last_error)))
        .col_expr(Column::UpdatedAt, Expr::value(Utc::now()))
        .filter(Column::Id.eq(id))
        .filter(Column::Status.eq(MailOutboxStatus::Processing))
        .exec(db)
        .await
        .map_err(DbError::from)?;
    Ok(result.rows_affected == 1)
}

async fn mark_failed<C>(
    db: &C,
    id: i64,
    attempt_count: i32,
    failed_at: DateTime<Utc>,
    last_error: &str,
) -> crate::Result<bool>
where
    C: ConnectionTrait,
{
    let result = Entity::update_many()
        .col_expr(
            Column::Status,
            Expr::value(MailOutboxStatus::Failed.to_value()),
        )
        .col_expr(Column::AttemptCount, Expr::value(attempt_count))
        .col_expr(Column::NextAttemptAt, Expr::value(failed_at))
        .col_expr(
            Column::ProcessingStartedAt,
            Expr::value(Option::<DateTime<Utc>>::None),
        )
        .col_expr(Column::LastError, Expr::value(Some(last_error)))
        .col_expr(
            Column::PayloadJson,
            Expr::value(StoredMailPayload::CLEARED_JSON),
        )
        .col_expr(Column::UpdatedAt, Expr::value(failed_at))
        .filter(Column::Id.eq(id))
        .filter(Column::Status.eq(MailOutboxStatus::Processing))
        .exec(db)
        .await
        .map_err(DbError::from)?;
    Ok(result.rows_affected == 1)
}

async fn count_active<C>(db: &C) -> crate::Result<u64>
where
    C: ConnectionTrait,
{
    Entity::find()
        .filter(Column::Status.is_in([MailOutboxStatus::Pending, MailOutboxStatus::Retry]))
        .count(db)
        .await
        .map_err(DbError::from)
}

fn claimable_condition(now: DateTime<Utc>, stale_before: DateTime<Utc>) -> Condition {
    Condition::any()
        .add(
            Condition::all()
                .add(Column::Status.is_in([MailOutboxStatus::Pending, MailOutboxStatus::Retry]))
                .add(Column::NextAttemptAt.lte(now)),
        )
        .add(
            Condition::all()
                .add(Column::Status.eq(MailOutboxStatus::Processing))
                .add(Column::ProcessingStartedAt.lte(stale_before)),
        )
}

fn validate_create(request: &MailOutboxCreate) -> crate::Result<()> {
    validate_non_empty("mail outbox recipient address", &request.to_address)?;
    validate_max_len(
        "mail outbox recipient address",
        &request.to_address,
        MAIL_OUTBOX_TO_ADDRESS_MAX_LEN,
    )?;
    if let Some(to_name) = &request.to_name {
        validate_max_len(
            "mail outbox recipient name",
            to_name,
            MAIL_OUTBOX_TO_NAME_MAX_LEN,
        )?;
    }
    validate_max_len(
        "mail outbox template code",
        request.template_code.as_str(),
        MAIL_TEMPLATE_CODE_MAX_BYTES,
    )
}

fn validate_non_empty(name: &str, value: &str) -> crate::Result<()> {
    if value.trim().is_empty() {
        return Err(DbError::non_retryable(format!("{name} must not be empty")));
    }
    Ok(())
}

fn validate_max_len(name: &str, value: &str, max_len: usize) -> crate::Result<()> {
    if value.len() > max_len {
        return Err(DbError::non_retryable(format!(
            "{name} must be at most {max_len} bytes"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::{Duration as ChronoDuration, TimeZone, Utc};

    use sea_orm::{Database, EntityTrait};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use super::{Entity, MailOutboxCreate, MailOutboxDbStore};
    use crate::DbError;
    use aster_forge_mail::{
        DEFAULT_ERROR_MAX_LEN, MailOutboxDispatchConfig, MailOutboxDispatchContext,
        MailOutboxRetryPolicy, MailOutboxStatus, MailTemplateCode, StoredMailPayload,
    };

    async fn sqlite_store() -> MailOutboxDbStore {
        let db = Database::connect("sqlite::memory:")
            .await
            .expect("sqlite memory database should connect");
        crate::schema::create_test_table(&db, Entity, &[]).await;
        MailOutboxDbStore::new(db)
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

    #[test]
    fn the_entity_uses_the_schema_names() {
        use crate::schema::mail_outbox as names;
        crate::schema::assert_entity_names(Entity, names::TABLE, names::COLUMNS);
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
        assert!(error.to_string().contains("must not be empty"));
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
                .mark_retry(row.id, 1, now + ChronoDuration::seconds(5), "smtp down")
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
                .mark_retry(row.id, 1, now + ChronoDuration::seconds(5), "smtp down")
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
                &config,
                move |row| {
                    let delivered_payload_len = delivered_payload_len_for_deliver.clone();
                    async move {
                        delivered_payload_len
                            .store(row.payload_json.as_ref().len(), Ordering::SeqCst);
                        Ok::<_, DbError>("Sent subject".to_string())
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
                &config,
                |_row| async { Err::<String, _>(DbError::non_retryable("smtp down")) },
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
}
