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
use aster_forge_db::transaction::InTransaction;
use chrono::{DateTime, Duration, SubsecRound, Timelike, Utc};
use sea_orm::{
    ActiveEnum, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set, sea_query::Expr,
};

use crate::{
    DispatchStats, MailOutboxClaim, MailOutboxDispatchConfig, MailOutboxDispatchContext,
    MailOutboxDispatchRow, MailOutboxFieldProblem, MailOutboxMark, MailOutboxStatus,
    MailTemplateCode, StoredMailPayload,
};

pub(crate) mod entity;

use entity::{ActiveModel, Column, Entity, Model};

/// The mail domain: the name of its migration set, the prefix of its migration entries
/// (`com.astercosm.forge.mail/<entry>`) and [`MailOutboxStore`]'s `ForgeStore::DOMAIN`.
pub const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.mail");

/// The finest timestamp precision every backend stores: microseconds (`MySQL`'s `datetime(6)`,
/// `PostgreSQL`'s `timestamptz`). `SQLite` would keep nanoseconds, so the store truncates every
/// timestamp it writes to this, and all three backends hold, and return, the same value.
const MAIL_OUTBOX_TIMESTAMP_SUBSEC_DIGITS: u16 = 6;
/// chrono's sub-second nanoseconds start here inside a leap second (`23:59:60`).
const LEAP_SECOND_NANOS: u32 = 1_000_000_000;
/// The last microsecond of a second, in nanoseconds: where a clock reading inside a leap second
/// is held.
const LAST_MICROSECOND_NANOS: u32 = 999_999_000;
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
    /// The initial next attempt time.
    NextAttemptAt,
    /// The request's `now`: the row's creation and update time.
    Now,
}

impl std::fmt::Display for MailOutboxField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::RecipientAddress => "mail outbox recipient address",
            Self::RecipientName => "mail outbox recipient name",
            Self::NextAttemptAt => "mail outbox next attempt time",
            Self::Now => "mail outbox creation time",
        })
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
    /// The product's template code.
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

/// The listed and claimed rows `dispatch_due` works with: the model, so the claim can match the
/// `state_version` the listing read. Delivery receives it as a [`MailOutboxEntry`].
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

/// What a claim of `dispatch_due` holds: the row and the `state_version` the claim set. Sent,
/// retry and failed marks match both and move the version on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClaimFence {
    id: i64,
    state_version: i64,
}

impl ClaimFence {
    /// The rows a fenced mark may write: this row, still at this claim's version.
    fn held(self) -> Condition {
        Condition::all()
            .add(Column::Id.eq(self.id))
            .add(Column::StateVersion.eq(self.state_version))
    }

    /// The version a fenced mark writes, which ends this claim.
    const fn released(self) -> i64 {
        next_state_version(self.state_version)
    }
}

/// The version after `current`. Fencing needs only that it differs from every version the row
/// had since the claim it replaces, so wrapping at `i64::MAX` is harmless.
const fn next_state_version(current: i64) -> i64 {
    current.wrapping_add(1)
}

fn mark(rows_affected: u64) -> MailOutboxMark {
    if rows_affected == 1 {
        MailOutboxMark::Applied
    } else {
        MailOutboxMark::ClaimLost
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
    /// The product's template code.
    pub template_code: MailTemplateCode,
    /// Recipient email address.
    pub to_address: String,
    /// Optional recipient display name.
    pub to_name: Option<String>,
    /// Stored template payload JSON.
    pub payload_json: StoredMailPayload,
    /// Initial next attempt timestamp. Stored at microsecond precision, the finest every backend
    /// keeps; finer digits are truncated, the same way on every backend. A time inside a leap
    /// second is refused ([`MailOutboxFieldProblem::LeapSecond`]).
    pub next_attempt_at: DateTime<Utc>,
    /// Row creation/update timestamp, stored at microsecond precision and refused inside a leap
    /// second like `next_attempt_at`.
    pub now: DateTime<Utc>,
}

impl MailOutboxCreate {
    /// The request exactly as every backend stores it: validated, with its timestamps truncated
    /// to microseconds.
    fn into_stored(mut self) -> Result<StoredMailOutbox> {
        validate_create(&self)?;
        self.next_attempt_at =
            stored_request_time(MailOutboxField::NextAttemptAt, self.next_attempt_at)?;
        self.now = stored_request_time(MailOutboxField::Now, self.now)?;
        Ok(StoredMailOutbox(self))
    }
}

/// `instant` as every backend stores it, truncated to microseconds; `None` inside a leap second
/// (chrono's `23:59:60`, sub-second nanoseconds of a billion or more), which the backends store
/// differently: `SQLite` keeps `23:59:60`, `PostgreSQL` stores the next second and `MySQL`
/// refuses the value. No backend-independent value equals all three, so the store never writes
/// one.
fn stored_instant(instant: DateTime<Utc>) -> Option<DateTime<Utc>> {
    (instant.nanosecond() < LEAP_SECOND_NANOS)
        .then(|| instant.trunc_subsecs(MAIL_OUTBOX_TIMESTAMP_SUBSEC_DIGITS))
}

/// A request timestamp as stored, or [`MailOutboxFieldProblem::LeapSecond`] for `field`.
fn stored_request_time(field: MailOutboxField, instant: DateTime<Utc>) -> Result<DateTime<Utc>> {
    stored_instant(instant).ok_or(MailOutboxStoreError::InvalidEntry {
        field,
        problem: MailOutboxFieldProblem::LeapSecond,
    })
}

/// A [`MailOutboxClock`] reading as `dispatch_due` uses and writes it: truncated to microseconds,
/// and a reading inside a leap second held at the last microsecond before it (`23:59:59.999999`).
/// Held, not refused: the clock is the store's own time source, and failing every pass for a
/// second would stall delivery. Held back, not rolled forward, so the pass never runs ahead of
/// the clock and claims a row before it is due.
fn stored_clock_reading(reading: DateTime<Utc>) -> DateTime<Utc> {
    stored_instant(reading).unwrap_or_else(|| {
        // chrono subtracts from a leap second as if it were the only one: `23:59:60.3` minus
        // 0.5 s is `23:59:59.8`. Taking off everything past `LAST_MICROSECOND_NANOS` therefore
        // lands on `23:59:59.999999`, a time outside the leap second.
        reading - Duration::nanoseconds(i64::from(reading.nanosecond() - LAST_MICROSECOND_NANOS))
    })
}

/// A [`MailOutboxCreate`] that passed validation and holds the values the row will hold, so the
/// entry built from it equals a later read of the row on every backend.
#[derive(Clone)]
struct StoredMailOutbox(MailOutboxCreate);

impl StoredMailOutbox {
    fn into_active_model(self) -> ActiveModel {
        let Self(request) = self;
        ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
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
            state_version: Set(0),
        }
    }

    /// The pending row this request became under the id the insert reported.
    fn into_entry(self, id: i64) -> MailOutboxEntry {
        let Self(request) = self;
        MailOutboxEntry {
            id,
            template_code: request.template_code,
            to_address: request.to_address,
            to_name: request.to_name,
            payload_json: request.payload_json,
            status: MailOutboxStatus::Pending,
            attempt_count: 0,
            next_attempt_at: request.next_attempt_at,
            processing_started_at: None,
            sent_at: None,
            last_error: None,
            created_at: request.now,
            updated_at: request.now,
        }
    }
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
    /// Enqueues one pending mail outbox row and returns it.
    ///
    /// The insert is the only statement: the entry is built from the request and the id the
    /// insert reported (`RETURNING id` where the backend supports it, as `PostgreSQL` does, the
    /// driver's last insert id on `MySQL`), never read back, so no failure after the write can
    /// report a queued mail as failed and make a retry queue it, and send it, twice. A retryable
    /// error (lock timeout, deadlock) comes from the insert itself, which then wrote nothing. A
    /// lost response to the insert (a dropped connection) leaves the outcome unknown, as for any
    /// write; it is not classified retryable, and a caller that retries it anyway must check the
    /// table first. The entry equals what a later read returns, on every backend (timestamps at
    /// microsecond precision; a timestamp inside a leap second is refused, since the backends
    /// store it differently).
    ///
    /// # Errors
    ///
    /// Returns an error when the request is invalid or the insert fails.
    pub async fn create(&self, request: MailOutboxCreate) -> Result<MailOutboxEntry> {
        create_row(&self.db, request).await
    }

    /// Enqueues one pending mail outbox row in the product's transaction, so the mail is queued
    /// only when the product's own writes commit. Like [`Self::create`], one statement and no
    /// read-back.
    ///
    /// # Errors
    ///
    /// Returns an error when the request is invalid or the insert fails.
    pub async fn create_in(
        &self,
        txn: &impl InTransaction,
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
    /// sent/retry/failed mark. Production passes [`SystemMailOutboxClock`]. Each reading is
    /// truncated to microseconds, the precision every backend stores, and a reading inside a leap
    /// second (`23:59:60`, which the backends store differently) is held at `23:59:59.999999`, so
    /// the claimed row that `deliver` receives equals a fresh read of it.
    ///
    /// Claims and marks are fenced on the row's state version, which every claim and mark moves
    /// on in the same conditional `UPDATE`:
    ///
    /// - a claim succeeds only if the row is still claimable and unchanged since this pass listed
    ///   it, so `deliver` and the hooks see the row as claimed, with its current `attempt_count`;
    /// - a sent, retry or failed mark (every `mark_sent` retry included) writes only while the
    ///   row still carries this claim's version. When another dispatcher took the row over after
    ///   this claim went stale, the mark writes nothing, the takeover's outcome stands, and the
    ///   pass counts the row in [`DispatchStats::claims_lost`] without calling `on_sent` or
    ///   `on_failed`.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn dispatch_due<C, E, Deliver, DeliverFut, OnSent, OnSentFut, OnFailed, OnFailedFut>(
        &self,
        clock: &C,
        config: &MailOutboxDispatchConfig,
        mut deliver: Deliver,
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
        // Every timestamp the store writes is at microsecond precision and outside a leap
        // second, so the claimed row that delivery receives equals the stored row on every
        // backend.
        let clock_now = || stored_clock_reading(clock.now());
        crate::dispatch_mail_outbox(
            config,
            |batch_size, stale_secs| async move {
                let now = clock_now();
                let stale_before = now - Duration::seconds(stale_secs);
                self.list_claimable(now, stale_before, batch_size)
                    .await
                    .map_err(E::from)
            },
            |listed| async move {
                let now = clock_now();
                let stale_before = now - Duration::seconds(config.processing_stale_secs);
                self.try_claim(listed, now, stale_before)
                    .await
                    .map_err(E::from)
            },
            |row| deliver(MailOutboxEntry::from(row)),
            |fence, _attempt| async move {
                self.mark_sent(fence, clock_now()).await.map_err(E::from)
            },
            |fence, attempt_count, retry_delay_secs, error_message| async move {
                let now = clock_now();
                let retry_at = now + Duration::seconds(retry_delay_secs);
                self.mark_retry(fence, attempt_count, now, retry_at, &error_message)
                    .await
                    .map_err(E::from)
            },
            |fence, attempt_count, error_message| async move {
                self.mark_failed(fence, attempt_count, clock_now(), &error_message)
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
    ) -> Result<Vec<Model>> {
        Entity::find()
            .filter(claimable_condition(now, stale_before))
            .order_by_asc(Column::CreatedAt)
            .limit(limit)
            .all(&self.db)
            .await
            .map_err(database)
    }

    /// Claims `listed` for processing if it is still claimable at `now` and still carries the
    /// state version it was listed with. Returns the row as claimed and the claim's fence, or
    /// `None` when another dispatcher claimed or changed the row since it was listed.
    pub(crate) async fn try_claim(
        &self,
        listed: Model,
        now: DateTime<Utc>,
        stale_before: DateTime<Utc>,
    ) -> Result<Option<MailOutboxClaim<Model, ClaimFence>>> {
        let state_version = next_state_version(listed.state_version);
        let result = Entity::update_many()
            .col_expr(
                Column::Status,
                Expr::value(MailOutboxStatus::Processing.to_value()),
            )
            .col_expr(Column::ProcessingStartedAt, Expr::value(Some(now)))
            .col_expr(Column::UpdatedAt, Expr::value(now))
            .col_expr(Column::StateVersion, Expr::value(state_version))
            .filter(Column::Id.eq(listed.id))
            .filter(Column::StateVersion.eq(listed.state_version))
            .filter(claimable_condition(now, stale_before))
            .exec(&self.db)
            .await
            .map_err(database)?;
        if result.rows_affected != 1 {
            return Ok(None);
        }
        // The version matched, so every other column still holds what the listing read.
        let fence = ClaimFence {
            id: listed.id,
            state_version,
        };
        Ok(Some(MailOutboxClaim {
            row: Model {
                status: MailOutboxStatus::Processing,
                processing_started_at: Some(now),
                updated_at: now,
                state_version,
                ..listed
            },
            fence,
        }))
    }

    /// Marks the claimed row as sent and clears its sensitive payload, if the claim still holds.
    pub(crate) async fn mark_sent(
        &self,
        fence: ClaimFence,
        sent_at: DateTime<Utc>,
    ) -> Result<MailOutboxMark> {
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
            .col_expr(Column::StateVersion, Expr::value(fence.released()))
            .filter(fence.held())
            .exec(&self.db)
            .await
            .map_err(database)?;
        Ok(mark(result.rows_affected))
    }

    /// Schedules the claimed row for another attempt, if the claim still holds.
    pub(crate) async fn mark_retry(
        &self,
        fence: ClaimFence,
        attempt_count: i32,
        now: DateTime<Utc>,
        next_attempt_at: DateTime<Utc>,
        last_error: &str,
    ) -> Result<MailOutboxMark> {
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
            .col_expr(Column::StateVersion, Expr::value(fence.released()))
            .filter(fence.held())
            .exec(&self.db)
            .await
            .map_err(database)?;
        Ok(mark(result.rows_affected))
    }

    /// Marks the claimed row as permanently failed and clears its sensitive payload, if the
    /// claim still holds.
    pub(crate) async fn mark_failed(
        &self,
        fence: ClaimFence,
        attempt_count: i32,
        failed_at: DateTime<Utc>,
        last_error: &str,
    ) -> Result<MailOutboxMark> {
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
            .col_expr(Column::StateVersion, Expr::value(fence.released()))
            .filter(fence.held())
            .exec(&self.db)
            .await
            .map_err(database)?;
        Ok(mark(result.rows_affected))
    }
}

/// One `INSERT`, and the entry built from what it stored. `ActiveModel::insert` would read the
/// row back on backends without `RETURNING` (`MySQL`, and `SQLite` unless sea-orm's
/// `sqlite-use-returning-for-3_35` happens to be unified in): a failure of that read after an
/// autocommitted insert reported a queued mail as a retryable error, and the retry queued it, and
/// sent it, twice (#211).
async fn create_row<C>(db: &C, request: MailOutboxCreate) -> Result<MailOutboxEntry>
where
    C: ConnectionTrait,
{
    let stored = request.into_stored()?;
    let id = Entity::insert(stored.clone().into_active_model())
        .exec(db)
        .await
        .map_err(database)?
        .last_insert_id;
    // Test hook: the row is written (committed, outside a transaction). Nothing after this point
    // may touch the database, or its failure would report a queued mail as failed.
    aster_forge_db::pause_point!("mail_outbox_create.after_insert");
    Ok(stored.into_entry(id))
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
    // The template code is valid by construction (`MailTemplateCode`).
    Ok(())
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
