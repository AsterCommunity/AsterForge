//! The `aster_forge_mail_outbox` table and its store (feature `store`).
//!
//! Aster products share the same mail outbox persistence mechanics: enqueue a rendered-template
//! payload, claim due rows, move failed deliveries to retry or failed, clear sensitive payload JSON
//! after terminal states, and count active rows. Products still own template rendering, audit
//! records, and the business context that creates outbox rows.
//!
//! [`MailOutboxStore`] is a `ForgeStore`: it is built only from a `ForgeReady` whose verified set
//! contains the table (`run_product_migrations` with [`crate::migrations()`] extended, or a
//! `SchemaPreflight` requiring the store). The entity is crate-private: products use the store.

use std::future::Future;

use aster_forge_db::DbError;
use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec, Verified};
use chrono::{DateTime, Duration, Utc};
use sea_orm::{
    ActiveEnum, ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection,
    DatabaseTransaction, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set,
    sea_query::Expr,
};

use crate::{
    DispatchStats, MailOutboxDispatchConfig, MailOutboxDispatchContext, MailOutboxDispatchRow,
    MailOutboxStatus, MailTemplateCode, StoredMailPayload,
};

pub(crate) mod entity;

use entity::{ActiveModel, Column, Entity, Model};

/// The mail domain: the name of its migration set, the prefix of its migration entries
/// (`com.astercosm.forge.mail/<entry>`) and [`MailOutboxStore`]'s `ForgeStore::DOMAIN`.
pub const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.mail");

const MAIL_TEMPLATE_CODE_MAX_BYTES: usize = 64;
const MAIL_OUTBOX_TO_ADDRESS_MAX_LEN: usize = 255;
const MAIL_OUTBOX_TO_NAME_MAX_LEN: usize = 255;

/// The value of a [`MailOutboxCreate`] that [`MailOutboxStoreError::InvalidEntry`] refers to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum MailOutboxField {
    /// The recipient email address.
    RecipientAddress,
    /// The optional recipient display name.
    RecipientName,
    /// The template code's stored wire value.
    TemplateCode,
}

impl std::fmt::Display for MailOutboxField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::RecipientAddress => "mail outbox recipient address",
            Self::RecipientName => "mail outbox recipient name",
            Self::TemplateCode => "mail outbox template code",
        })
    }
}

/// Why a [`MailOutboxField`] was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum MailOutboxFieldProblem {
    /// The value is empty or only whitespace.
    Empty,
    /// The value is longer than the column holds.
    TooLong {
        /// The maximum length in bytes.
        max_bytes: usize,
    },
}

impl std::fmt::Display for MailOutboxFieldProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => formatter.write_str("must not be empty"),
            Self::TooLong { max_bytes } => write!(formatter, "must be at most {max_bytes} bytes"),
        }
    }
}

/// Errors returned by [`MailOutboxStore`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MailOutboxStoreError {
    /// A request value was refused before the database was touched. Retrying the same request
    /// fails the same way.
    #[error("{field} {problem}")]
    InvalidEntry {
        /// The refused value.
        field: MailOutboxField,
        /// Why it was refused.
        problem: MailOutboxFieldProblem,
    },
    /// A database operation failed. The driver's text stays in the source, with Forge's
    /// classification ([`DbError::is_retryable`], [`DbError::database_error_kind`]).
    #[error("the mail outbox database operation failed")]
    Database(#[from] DbError),
}

/// The time source of [`MailOutboxStore::dispatch_due`]: when a row is due, when a processing
/// row may be taken over, and the timestamps the dispatch writes.
///
/// Every step of a dispatch pass reads it when the step runs, so it must return promptly and must
/// not wait on the dispatch it serves.
pub trait MailOutboxClock: Send + Sync {
    /// The current time.
    fn now(&self) -> DateTime<Utc>;
}

/// [`MailOutboxClock`] reading the system clock; what production passes.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemMailOutboxClock;

impl MailOutboxClock for SystemMailOutboxClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

type Result<T> = std::result::Result<T, MailOutboxStoreError>;

/// A driver error, classified by `DbError`.
fn database(error: sea_orm::DbErr) -> MailOutboxStoreError {
    MailOutboxStoreError::Database(DbError::from(error))
}

/// One stored mail outbox row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailOutboxEntry {
    /// Stable row id.
    pub id: i64,
    /// Shared Aster mail template code.
    pub template_code: MailTemplateCode,
    /// Recipient email address.
    pub to_address: String,
    /// Optional recipient display name.
    pub to_name: Option<String>,
    /// Stored template payload JSON; [`StoredMailPayload::CLEARED_JSON`] after a terminal state.
    pub payload_json: StoredMailPayload,
    /// Dispatch status.
    pub status: MailOutboxStatus,
    /// Delivery attempt count.
    pub attempt_count: i32,
    /// Next delivery attempt timestamp.
    pub next_attempt_at: DateTime<Utc>,
    /// Processing claim timestamp.
    pub processing_started_at: Option<DateTime<Utc>>,
    /// Sent timestamp.
    pub sent_at: Option<DateTime<Utc>>,
    /// Last delivery error.
    pub last_error: Option<String>,
    /// Row creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Row update timestamp.
    pub updated_at: DateTime<Utc>,
}

impl From<Model> for MailOutboxEntry {
    fn from(model: Model) -> Self {
        Self {
            id: model.id,
            template_code: model.template_code,
            to_address: model.to_address,
            to_name: model.to_name,
            payload_json: model.payload_json,
            status: model.status,
            attempt_count: model.attempt_count,
            next_attempt_at: model.next_attempt_at,
            processing_started_at: model.processing_started_at,
            sent_at: model.sent_at,
            last_error: model.last_error,
            created_at: model.created_at,
            updated_at: model.updated_at,
        }
    }
}

impl MailOutboxDispatchRow for MailOutboxEntry {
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

/// The mail outbox store over `aster_forge_mail_outbox`.
///
/// Built once at startup with [`ForgeStore::connect`] and cloned where mail is enqueued or
/// dispatched (clones share the pool). Products enqueue with [`Self::create`] (or
/// [`Self::create_in`] inside their own transaction), dispatch with [`Self::dispatch_due`], and
/// read the backlog with [`Self::count_active`]; claiming and marking rows stay inside
/// [`Self::dispatch_due`].
///
/// The entity is crate-private and there is no other constructor:
///
/// ```compile_fail,E0603
/// let _ = aster_forge_mail::store::entity::Entity;
/// ```
///
/// ```compile_fail,E0425
/// let _ = aster_forge_mail::Entity;
/// ```
///
/// ```compile_fail,E0412
/// fn row(_: aster_forge_mail::Model) {}
/// ```
///
/// ```compile_fail,E0599
/// fn build(db: sea_orm::DatabaseConnection) -> aster_forge_mail::MailOutboxStore {
///     aster_forge_mail::MailOutboxStore::new(db)
/// }
/// ```
///
/// The free enqueue function over any connection is gone; enqueue through the store:
///
/// ```compile_fail,E0425
/// let _ = aster_forge_mail::create_mail_outbox_row;
/// ```
#[derive(Clone, Debug)]
pub struct MailOutboxStore {
    db: DatabaseConnection,
}

impl ForgeStore for MailOutboxStore {
    const DOMAIN: ReverseDns = DOMAIN;
    type Config = ();

    fn tables() -> Vec<TableSpec> {
        vec![TableSpec::of::<Entity>()]
    }

    fn assemble(proof: Verified<Self>, (): ()) -> Self {
        Self {
            db: proof.into_connection(),
        }
    }
}

impl MailOutboxStore {
    /// Enqueues one pending mail outbox row.
    ///
    /// # Errors
    ///
    /// Returns an error when the request is invalid or the database operation fails.
    pub async fn create(&self, request: MailOutboxCreate) -> Result<MailOutboxEntry> {
        create_row(&self.db, request).await
    }

    /// Enqueues one pending mail outbox row in the product's transaction, so the mail is queued
    /// only when the product's own writes commit.
    ///
    /// # Errors
    ///
    /// Returns an error when the request is invalid or the database operation fails.
    pub async fn create_in(
        &self,
        txn: &DatabaseTransaction,
        request: MailOutboxCreate,
    ) -> Result<MailOutboxEntry> {
        create_row(txn, request).await
    }

    /// Counts pending or retry rows.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn count_active(&self) -> Result<u64> {
        Entity::find()
            .filter(Column::Status.is_in([MailOutboxStatus::Pending, MailOutboxStatus::Retry]))
            .count(&self.db)
            .await
            .map_err(database)
    }

    /// Runs one shared dispatch pass using the standard database-backed outbox mechanics.
    ///
    /// Forge owns list/claim/mark/retry/failure persistence for the shared outbox table.
    /// Products only provide rendering/delivery and audit hooks, which keeps every Aster service on
    /// the same state machine without copying payload-heavy rows across persistence callbacks.
    ///
    /// Every step reads `clock` when it runs, after the step before it finished: the listing,
    /// each claim (a row is due when `next_attempt_at <= now`, and a processing row can be taken
    /// over when `processing_started_at <= now - processing_stale_secs`), and each
    /// sent/retry/failed mark. Production passes [`SystemMailOutboxClock`].
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn dispatch_due<C, E, Deliver, DeliverFut, OnSent, OnSentFut, OnFailed, OnFailedFut>(
        &self,
        clock: &C,
        config: &MailOutboxDispatchConfig,
        deliver: Deliver,
        on_sent: OnSent,
        on_failed: OnFailed,
    ) -> std::result::Result<DispatchStats, E>
    where
        C: MailOutboxClock + ?Sized,
        E: From<MailOutboxStoreError> + std::fmt::Display,
        Deliver: FnMut(MailOutboxEntry) -> DeliverFut,
        DeliverFut: Future<Output = std::result::Result<String, E>>,
        OnSent: FnMut(MailOutboxDispatchContext, i32, String) -> OnSentFut,
        OnSentFut: Future<Output = ()>,
        OnFailed: FnMut(MailOutboxDispatchContext, i32, String) -> OnFailedFut,
        OnFailedFut: Future<Output = ()>,
    {
        crate::dispatch_mail_outbox(
            config,
            |batch_size, stale_secs| async move {
                let now = clock.now();
                let stale_before = now - Duration::seconds(stale_secs);
                self.list_claimable(now, stale_before, batch_size)
                    .await
                    .map_err(E::from)
            },
            |id| async move {
                let now = clock.now();
                let stale_before = now - Duration::seconds(config.processing_stale_secs);
                self.try_claim(id, now, stale_before).await.map_err(E::from)
            },
            deliver,
            |id, _attempt| async move { self.mark_sent(id, clock.now()).await.map_err(E::from) },
            |id, attempt_count, retry_delay_secs, error_message| async move {
                let now = clock.now();
                let retry_at = now + Duration::seconds(retry_delay_secs);
                self.mark_retry(id, attempt_count, now, retry_at, &error_message)
                    .await
                    .map_err(E::from)
            },
            |id, attempt_count, error_message| async move {
                self.mark_failed(id, attempt_count, clock.now(), &error_message)
                    .await
                    .map_err(E::from)
            },
            on_sent,
            on_failed,
        )
        .await
    }

    /// Lists rows that are due or stale enough to be reclaimed.
    pub(crate) async fn list_claimable(
        &self,
        now: DateTime<Utc>,
        stale_before: DateTime<Utc>,
        limit: u64,
    ) -> Result<Vec<MailOutboxEntry>> {
        Ok(Entity::find()
            .filter(claimable_condition(now, stale_before))
            .order_by_asc(Column::CreatedAt)
            .limit(limit)
            .all(&self.db)
            .await
            .map_err(database)?
            .into_iter()
            .map(MailOutboxEntry::from)
            .collect())
    }

    /// Attempts to claim one row for processing.
    pub(crate) async fn try_claim(
        &self,
        id: i64,
        now: DateTime<Utc>,
        stale_before: DateTime<Utc>,
    ) -> Result<bool> {
        let result = Entity::update_many()
            .col_expr(
                Column::Status,
                Expr::value(MailOutboxStatus::Processing.to_value()),
            )
            .col_expr(Column::ProcessingStartedAt, Expr::value(Some(now)))
            .col_expr(Column::UpdatedAt, Expr::value(now))
            .filter(Column::Id.eq(id))
            .filter(claimable_condition(now, stale_before))
            .exec(&self.db)
            .await
            .map_err(database)?;
        Ok(result.rows_affected == 1)
    }

    /// Marks a processing row as sent and clears its sensitive payload.
    pub(crate) async fn mark_sent(&self, id: i64, sent_at: DateTime<Utc>) -> Result<bool> {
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
            .exec(&self.db)
            .await
            .map_err(database)?;
        Ok(result.rows_affected == 1)
    }

    /// Marks a processing row for retry.
    pub(crate) async fn mark_retry(
        &self,
        id: i64,
        attempt_count: i32,
        now: DateTime<Utc>,
        next_attempt_at: DateTime<Utc>,
        last_error: &str,
    ) -> Result<bool> {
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
            .col_expr(Column::UpdatedAt, Expr::value(now))
            .filter(Column::Id.eq(id))
            .filter(Column::Status.eq(MailOutboxStatus::Processing))
            .exec(&self.db)
            .await
            .map_err(database)?;
        Ok(result.rows_affected == 1)
    }

    /// Marks a processing row as permanently failed and clears its sensitive payload.
    pub(crate) async fn mark_failed(
        &self,
        id: i64,
        attempt_count: i32,
        failed_at: DateTime<Utc>,
        last_error: &str,
    ) -> Result<bool> {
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
            .exec(&self.db)
            .await
            .map_err(database)?;
        Ok(result.rows_affected == 1)
    }
}

/// Inserts one pending row on `db`, the store's connection or the product's transaction.
async fn create_row<C>(db: &C, request: MailOutboxCreate) -> Result<MailOutboxEntry>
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
    .map(MailOutboxEntry::from)
    .map_err(database)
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

fn validate_create(request: &MailOutboxCreate) -> Result<()> {
    validate_non_empty(MailOutboxField::RecipientAddress, &request.to_address)?;
    validate_max_len(
        MailOutboxField::RecipientAddress,
        &request.to_address,
        MAIL_OUTBOX_TO_ADDRESS_MAX_LEN,
    )?;
    if let Some(to_name) = &request.to_name {
        validate_max_len(
            MailOutboxField::RecipientName,
            to_name,
            MAIL_OUTBOX_TO_NAME_MAX_LEN,
        )?;
    }
    validate_max_len(
        MailOutboxField::TemplateCode,
        request.template_code.as_str(),
        MAIL_TEMPLATE_CODE_MAX_BYTES,
    )
}

fn validate_non_empty(field: MailOutboxField, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(MailOutboxStoreError::InvalidEntry {
            field,
            problem: MailOutboxFieldProblem::Empty,
        });
    }
    Ok(())
}

fn validate_max_len(field: MailOutboxField, value: &str, max_bytes: usize) -> Result<()> {
    if value.len() > max_bytes {
        return Err(MailOutboxStoreError::InvalidEntry {
            field,
            problem: MailOutboxFieldProblem::TooLong { max_bytes },
        });
    }
    Ok(())
}

#[cfg(all(test, feature = "migrations"))]
mod tests;
