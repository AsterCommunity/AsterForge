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
use std::sync::Arc;

use aster_forge_db::lock::LockingSelect as _;
use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec, Verified};
use aster_forge_db::transaction::InTransaction;
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::idempotency_key::IdempotencyKey;
use chrono::{DateTime, Duration, SubsecRound, Timelike, Utc};
use sea_orm::{
    ActiveEnum, ColumnTrait, Condition, DatabaseConnection, EntityTrait, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect, Set, TryInsertResult, sea_query::Expr,
};

use crate::{
    DispatchStats, MailOutboxClaim, MailOutboxDelivery, MailOutboxDispatchConfig,
    MailOutboxDispatchContext, MailOutboxDispatchRow, MailOutboxFieldProblem, MailOutboxMark,
    MailOutboxStatus, MailSender, MailTemplateCode, StoredMailPayload,
};

pub(crate) mod digest;
pub(crate) mod entity;

use digest::{REQUEST_DIGEST_BYTES, RequestFields, request_digest};
use entity::{ActiveModel, ClaimantColumn, Column, Entity, KeyColumn, Model};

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
    /// The idempotency key is already taken by a row created from a different request: another
    /// mail, or the same mail with different content or a different requested
    /// `next_attempt_at`. Nothing was written. Retrying the same request fails the same way; the
    /// caller reused a key for two requests.
    #[error("the mail outbox idempotency key is already used by a different request")]
    IdempotencyConflict,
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
    /// The idempotency key the row was created with (`legacy:<id>` for an imported legacy row).
    pub idempotency_key: IdempotencyKey,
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
    /// The current claim's deadline: the claim time plus the claimant's own takeover window
    /// (`MailOutboxDispatchConfig::processing_stale` for its sender's send timeout). Another
    /// dispatcher may take the processing row over once it has passed. `None` unless the row is
    /// processing, and for a processing row imported from the legacy table, which has no
    /// claimant left after the adoption's hard cutover and is claimable at once.
    pub claim_stale_at: Option<DateTime<Utc>>,
    /// Sent timestamp.
    pub sent_at: Option<DateTime<Utc>>,
    /// Last delivery error.
    pub last_error: Option<String>,
    /// Row creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Row update timestamp.
    pub updated_at: DateTime<Utc>,
    /// The runtime instance that claimed the row last, for operators (admin views, finding the
    /// instance that sent or failed a mail). `None` until the first claim; kept after a sent,
    /// retry or failed mark. It is never part of a fence: two claims by one instance are told
    /// apart by the row's state version, not by this.
    pub claimed_by: Option<RuntimeId>,
}

impl From<Model> for MailOutboxEntry {
    fn from(model: Model) -> Self {
        Self {
            id: model.id,
            idempotency_key: model.idempotency_key.0,
            template_code: model.template_code,
            to_address: model.to_address,
            to_name: model.to_name,
            payload_json: model.payload_json,
            status: model.status,
            attempt_count: model.attempt_count,
            next_attempt_at: model.next_attempt_at,
            processing_started_at: model.processing_started_at,
            claim_stale_at: model.claim_stale_at,
            sent_at: model.sent_at,
            last_error: model.last_error,
            created_at: model.created_at,
            updated_at: model.updated_at,
            claimed_by: model.claimed_by.map(|claimant| claimant.0),
        }
    }
}

/// The listed and claimed rows `dispatch_due` works with: the model, so the claim can match the
/// `state_version` the listing read. Delivery receives it as a [`MailOutboxEntry`].
impl MailOutboxDispatchRow for Model {
    fn idempotency_key(&self) -> &IdempotencyKey {
        &self.idempotency_key.0
    }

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
    fn idempotency_key(&self) -> &IdempotencyKey {
        &self.idempotency_key
    }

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

/// What [`MailOutboxStore::create_in`] did with a request.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "an outcome tells whether this call queued the mail"]
pub enum MailOutboxCreateOutcome {
    /// The request queued a new pending row; the entry is that row.
    Created(MailOutboxEntry),
    /// A row with the request's idempotency key was already stored, created from the same
    /// request: an earlier attempt queued it (its response may have been lost). Nothing was
    /// written. The entry is the row as it is now, in whatever state dispatch moved it to (it may
    /// be sent, with its payload cleared).
    AlreadyPresent(MailOutboxEntry),
}

impl MailOutboxCreateOutcome {
    /// The row, created now or earlier.
    #[must_use]
    pub fn entry(&self) -> &MailOutboxEntry {
        match self {
            Self::Created(entry) | Self::AlreadyPresent(entry) => entry,
        }
    }

    /// The row, created now or earlier.
    #[must_use]
    pub fn into_entry(self) -> MailOutboxEntry {
        match self {
            Self::Created(entry) | Self::AlreadyPresent(entry) => entry,
        }
    }
}

/// Product request to enqueue one mail outbox row.
///
/// A retry of a create is the same mail when it carries the same key and content. The store
/// compares a retry with the stored row through a digest of the content only: the template code,
/// the recipient address and name, and the payload. Times are not compared: a retry rebuilt later,
/// with a fresh `next_attempt_at` or `now`, returns
/// [`MailOutboxCreateOutcome::AlreadyPresent`] with the stored row, which keeps the first
/// create's schedule. A different content under the same key fails with
/// [`MailOutboxStoreError::IdempotencyConflict`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailOutboxCreate {
    /// Identifies this mail across retries: a create whose key is already stored returns that row
    /// instead of queueing the mail again. Derive it from what makes the mail unique in the
    /// product (the action and its id, for example `password_reset:<request id>`), never from a
    /// fresh random value per attempt. Keys starting with `legacy:` are taken by imported legacy
    /// rows.
    pub idempotency_key: IdempotencyKey,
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
        Ok(StoredMailOutbox::new(self))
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
/// entry built from it equals a later read of the row on every backend, and its request digest.
#[derive(Clone)]
struct StoredMailOutbox {
    request: MailOutboxCreate,
    digest: [u8; REQUEST_DIGEST_BYTES],
}

impl StoredMailOutbox {
    fn new(request: MailOutboxCreate) -> Self {
        let digest = request_digest(&RequestFields {
            template_code: request.template_code.as_str(),
            to_address: &request.to_address,
            to_name: request.to_name.as_deref(),
            payload_json: request.payload_json.as_ref(),
        });
        Self { request, digest }
    }

    fn into_active_model(self) -> ActiveModel {
        let Self { request, digest } = self;
        ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
            idempotency_key: Set(KeyColumn(request.idempotency_key)),
            request_digest: Set(digest.to_vec()),
            template_code: Set(request.template_code),
            to_address: Set(request.to_address),
            to_name: Set(request.to_name),
            payload_json: Set(request.payload_json),
            status: Set(MailOutboxStatus::Pending),
            attempt_count: Set(0),
            next_attempt_at: Set(request.next_attempt_at),
            processing_started_at: Set(None),
            claim_stale_at: Set(None),
            sent_at: Set(None),
            last_error: Set(None),
            created_at: Set(request.now),
            updated_at: Set(request.now),
            state_version: Set(0),
            claimed_by: Set(None),
        }
    }

    /// The pending row this request became under the id the insert reported.
    fn into_entry(self, id: i64) -> MailOutboxEntry {
        let Self { request, .. } = self;
        MailOutboxEntry {
            id,
            idempotency_key: request.idempotency_key,
            template_code: request.template_code,
            to_address: request.to_address,
            to_name: request.to_name,
            payload_json: request.payload_json,
            status: MailOutboxStatus::Pending,
            attempt_count: 0,
            next_attempt_at: request.next_attempt_at,
            processing_started_at: None,
            claim_stale_at: None,
            sent_at: None,
            last_error: None,
            created_at: request.now,
            updated_at: request.now,
            claimed_by: None,
        }
    }
}

/// The mail outbox store over `aster_forge_mail_outbox`.
///
/// Built once at startup with [`ForgeStore::connect_with`] (the process's runtime id, recorded
/// in `claimed_by`) and cloned where mail is enqueued or dispatched (clones share the pool).
/// Products enqueue with [`Self::create_in`] (in a transaction: their own, or one opened for the
/// mail alone), dispatch with [`Self::dispatch_due`], and read the backlog with
/// [`Self::count_active`]; claiming and marking rows stay inside [`Self::dispatch_due`].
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
    /// This process's runtime instance, written to `claimed_by` by every claim.
    instance: RuntimeId,
}

/// Built with `MailOutboxStore::connect_with(&ready, instance)`: `instance` is the process's
/// runtime id, generated once at startup with `RuntimeId::generate` and shared with the runtime
/// lease, which every claim records in `claimed_by` for operators.
impl ForgeStore for MailOutboxStore {
    const DOMAIN: ReverseDns = DOMAIN;
    type Config = RuntimeId;

    fn tables() -> Vec<TableSpec> {
        vec![TableSpec::of::<Entity>()]
    }

    fn assemble(proof: Verified<Self>, instance: RuntimeId) -> Self {
        Self {
            db: proof.into_connection(),
            instance,
        }
    }
}

impl MailOutboxStore {
    /// Enqueues one pending mail outbox row in `txn`, once per idempotency key.
    ///
    /// `txn` is any [`InTransaction`]: the product's transaction (`&txn` for one it owns, `txn`
    /// itself inside a `with_transaction` callback, `auth.transaction()` inside
    /// `with_auth_transaction`), so the mail is queued only when the product's writes commit. A
    /// mail queued on its own runs in a `with_transaction` of its own. A pool does not compile.
    /// It must reach the database the store was connected to.
    ///
    /// One `INSERT` that does nothing when the key is taken (`ON CONFLICT DO NOTHING` on
    /// `PostgreSQL` and `SQLite`, `ON DUPLICATE KEY UPDATE id = id` on `MySQL`, never
    /// `INSERT IGNORE`, which would hide other errors):
    ///
    /// - **Inserted:** [`MailOutboxCreateOutcome::Created`], built from the request and the id the
    ///   insert reported, never read back (#211): no statement runs after the write.
    /// - **Key taken:** the stored row is read (a locking read, so a transaction sees the latest
    ///   committed row) and its request digest compared with this request's. Equal is
    ///   [`MailOutboxCreateOutcome::AlreadyPresent`] with the row as it is now; different is
    ///   [`MailOutboxStoreError::IdempotencyConflict`]. Nothing is written either way.
    ///
    /// A lost response to the commit of `txn` leaves its outcome unknown
    /// (`DbError::CommitOutcomeUnknown`), as for any write, and the error is not classified
    /// retryable. Retrying the same request with the same key is safe all the same: it returns
    /// the row the lost attempt stored, or queues the mail if that attempt stored nothing. The
    /// retry belongs to the product's transaction retry, since a failed statement may have ended
    /// the transaction.
    ///
    /// The returned entry equals what a later read returns, on every backend (timestamps at
    /// microsecond precision; a timestamp inside a leap second is refused, since the backends
    /// store it differently).
    ///
    /// # Errors
    ///
    /// [`MailOutboxStoreError::InvalidEntry`] when the request is invalid,
    /// [`MailOutboxStoreError::IdempotencyConflict`] when its key belongs to a different request,
    /// and [`MailOutboxStoreError::Database`] when a statement fails. A row whose key the insert
    /// found taken but the read then could not find (deleted in between) is a retryable
    /// `Database` error classified as a serialization failure: nothing was written.
    pub async fn create_in(
        &self,
        txn: &impl InTransaction,
        request: MailOutboxCreate,
    ) -> Result<MailOutboxCreateOutcome> {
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
    /// `deliver` receives each claimed row as a [`MailOutboxDelivery`], renders it and sends it
    /// with [`MailOutboxDelivery::send`] through `sender`, whose send timeout bounds the delivery
    /// and sets the takeover window ([`crate::dispatch_mail_outbox`]). Only a successful `send`
    /// of the row's own delivery marks it sent (a `deliver` returning `Ok(())` without sending is
    /// a failed attempt), and the sent subject reaches `on_sent`.
    ///
    /// Every step reads `clock` when it runs, after the step before it finished: the listing,
    /// each claim and each sent/retry/failed mark. A row is due when `next_attempt_at <= now`. A
    /// claim records its deadline, `claim_stale_at = now + config.processing_stale(window)` with
    /// the window of the claiming dispatcher's own sender (`sender.send_timeout()`), and a
    /// processing row can be taken over when `claim_stale_at <= now`: the claimant's window
    /// decides, so a dispatcher with a shorter send timeout never takes over a claim whose
    /// longer-running delivery may still be sending. Production passes [`SystemMailOutboxClock`].
    /// Each reading is truncated to microseconds, the precision every backend stores, and a
    /// reading inside a leap second (`23:59:60`, which the backends store differently) is held at
    /// `23:59:59.999999`, so the claimed row that `deliver` receives equals a fresh read of it.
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
        sender: &Arc<dyn MailSender>,
        mut deliver: Deliver,
        on_sent: OnSent,
        on_failed: OnFailed,
    ) -> std::result::Result<DispatchStats, E>
    where
        C: MailOutboxClock + ?Sized,
        E: From<MailOutboxStoreError> + std::fmt::Display,
        Deliver: FnMut(MailOutboxDelivery<MailOutboxEntry>) -> DeliverFut,
        DeliverFut: Future<Output = std::result::Result<(), E>>,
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
            sender,
            |batch_size| async move {
                self.list_claimable(clock_now(), batch_size)
                    .await
                    .map_err(E::from)
            },
            |listed, processing_stale| async move {
                self.try_claim(listed, clock, processing_stale)
                    .await
                    .map_err(E::from)
            },
            |delivery| deliver(delivery.map(MailOutboxEntry::from)),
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

    /// Lists rows that are due, or processing past their claim deadline, at `now`.
    pub(crate) async fn list_claimable(
        &self,
        now: DateTime<Utc>,
        limit: u64,
    ) -> Result<Vec<Model>> {
        Entity::find()
            .filter(claimable_condition(now))
            .order_by_asc(Column::CreatedAt)
            .limit(limit)
            .all(&self.db)
            .await
            .map_err(database)
    }

    /// Claims `listed` for processing for `processing_stale` if it is still claimable and still
    /// carries the state version it was listed with. Returns the row as claimed, the claim's
    /// fence and how much of its window is left after the commit, or `None` when another
    /// dispatcher claimed or changed the row since it was listed.
    ///
    /// The claim locks the row first (`FOR UPDATE` on `PostgreSQL` and `MySQL`; `BEGIN
    /// IMMEDIATE` holds the writer lock on `SQLite`) and reads `clock` only then: a claim delayed
    /// by a lock wait (or by waiting for a pooled connection) records its claim time and deadline
    /// from when it took effect, never from before the wait, which would end the window early
    /// and let another dispatcher take the row over while this one still sends. The window left
    /// is read from `clock` again after the commit.
    pub(crate) async fn try_claim<C: MailOutboxClock + ?Sized>(
        &self,
        listed: Model,
        clock: &C,
        processing_stale: std::time::Duration,
    ) -> Result<Option<MailOutboxClaim<Model, ClaimFence>>> {
        let state_version = next_state_version(listed.state_version);
        let instance = &self.instance;
        let claimed = aster_forge_db::transaction::with_transaction(&self.db, async |txn| {
            let locked = Entity::find()
                .filter(Column::Id.eq(listed.id))
                .filter(Column::StateVersion.eq(listed.state_version))
                .one_for_update(txn)
                .await
                .map_err(database)?;
            aster_forge_db::pause_point!("mail_outbox_claim.locked");
            if locked.is_none() {
                return Ok(None);
            }
            let now = stored_clock_reading(clock.now());
            let claim_stale_at = claim_deadline(now, processing_stale);
            let result = Entity::update_many()
                .col_expr(
                    Column::Status,
                    Expr::value(MailOutboxStatus::Processing.to_value()),
                )
                .col_expr(Column::ProcessingStartedAt, Expr::value(Some(now)))
                .col_expr(Column::ClaimStaleAt, Expr::value(Some(claim_stale_at)))
                .col_expr(Column::UpdatedAt, Expr::value(now))
                .col_expr(Column::StateVersion, Expr::value(state_version))
                // For operators only: the fence is the version alone, so a takeover by this same
                // instance still ends the earlier claim.
                .col_expr(
                    Column::ClaimedBy,
                    Expr::value(Some(ClaimantColumn(instance.clone()))),
                )
                .filter(Column::Id.eq(listed.id))
                .filter(Column::StateVersion.eq(listed.state_version))
                .filter(claimable_condition(now))
                .exec(txn)
                .await
                .map_err(database)?;
            Ok::<_, MailOutboxStoreError>(
                (result.rows_affected == 1).then_some((now, claim_stale_at)),
            )
        })
        .await?;
        let Some((now, claim_stale_at)) = claimed else {
            return Ok(None);
        };
        aster_forge_db::pause_point!("mail_outbox_claim.committed");
        let window_left = (claim_stale_at - stored_clock_reading(clock.now()))
            .to_std()
            .unwrap_or_default();
        // The version matched, so every other column still holds what the listing read.
        let fence = ClaimFence {
            id: listed.id,
            state_version,
        };
        Ok(Some(MailOutboxClaim {
            row: Model {
                status: MailOutboxStatus::Processing,
                processing_started_at: Some(now),
                claim_stale_at: Some(claim_stale_at),
                updated_at: now,
                state_version,
                claimed_by: Some(ClaimantColumn(self.instance.clone())),
                ..listed
            },
            fence,
            window_left,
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
            .col_expr(
                Column::ClaimStaleAt,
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
            .col_expr(
                Column::ClaimStaleAt,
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
            .col_expr(
                Column::ClaimStaleAt,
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

/// One `INSERT ... ON CONFLICT DO NOTHING`, and the entry built from what it stored or, when the
/// key was taken, the stored row if it came from the same request. `ActiveModel::insert` would
/// read the row back on backends without `RETURNING` (`MySQL`, and `SQLite` unless sea-orm's
/// `sqlite-use-returning-for-3_35` happens to be unified in): a failure of that read after an
/// autocommitted insert reported a queued mail as a retryable error, and the retry queued it, and
/// sent it, twice (#211).
async fn create_row(
    txn: &impl InTransaction,
    request: MailOutboxCreate,
) -> Result<MailOutboxCreateOutcome> {
    let stored = request.into_stored()?;
    // On `MySQL` sea-orm renders `ON DUPLICATE KEY UPDATE id = id` (the primary key, a no-op
    // update) and reports the no-op as a conflict: `last_insert_id` is 0 when no row was inserted.
    let inserted = Entity::insert(stored.clone().into_active_model())
        .on_conflict_do_nothing_on([Column::IdempotencyKey])
        .exec(txn)
        .await
        .map_err(database)?;
    match inserted {
        TryInsertResult::Inserted(result) => {
            // Test hook: the row is written in `txn`. Nothing after this point touches the
            // database (#211): the entry is built from the request and the reported id.
            aster_forge_db::pause_point!("mail_outbox_create.after_insert");
            Ok(MailOutboxCreateOutcome::Created(
                stored.into_entry(result.last_insert_id),
            ))
        }
        // `Empty` means no statement ran, which a single row never produces; reading by the key
        // is correct for it too.
        TryInsertResult::Conflicted | TryInsertResult::Empty => already_present(txn, stored).await,
    }
}

/// The stored row holding `stored`'s key, if it was created from the same request. Runs only
/// after an insert that wrote nothing, so any failure here leaves nothing written.
async fn already_present(
    txn: &impl InTransaction,
    stored: StoredMailOutbox,
) -> Result<MailOutboxCreateOutcome> {
    // A locking read: inside a `MySQL` repeatable-read transaction a plain read would use the
    // transaction's snapshot, which may predate the row that took the key. (`SQLite` has one
    // writer and no row locks; sea-query renders no lock clause there.)
    let existing = Entity::find()
        .filter(Column::IdempotencyKey.eq(stored.request.idempotency_key.as_str()))
        .lock_shared()
        .one(txn)
        .await
        .map_err(database)?;
    let Some(existing) = existing else {
        // The key was taken when the insert ran and is free now: the row was deleted in
        // between. A retry inserts it.
        return Err(MailOutboxStoreError::Database(
            DbError::database_operation_classified(
                "the mail outbox row holding the idempotency key disappeared",
                DatabaseErrorKind::SerializationFailure,
            ),
        ));
    };
    if existing.request_digest.as_slice() != stored.digest.as_slice() {
        return Err(MailOutboxStoreError::IdempotencyConflict);
    }
    Ok(MailOutboxCreateOutcome::AlreadyPresent(
        MailOutboxEntry::from(existing),
    ))
}

/// The deadline of a claim made at `now` by a dispatcher whose takeover window is
/// `processing_stale`, stored like a clock reading ([`stored_clock_reading`]): at microsecond
/// precision and never inside a leap second. A window reaching past the latest time every backend
/// stores (`MySQL`'s `datetime` ends with year 9999) is capped there, which leaves the row
/// claimed.
fn claim_deadline(now: DateTime<Utc>, processing_stale: std::time::Duration) -> DateTime<Utc> {
    let latest = DateTime::<Utc>::from_timestamp(LATEST_STORED_SECS, 999_999_000)
        .unwrap_or(DateTime::<Utc>::MAX_UTC);
    Duration::from_std(processing_stale)
        .ok()
        .and_then(|window| now.checked_add_signed(window))
        .map_or(latest, |deadline| {
            stored_clock_reading(deadline.min(latest))
        })
}

/// `9999-12-31T23:59:59Z`, the last second `MySQL`'s `datetime(6)` holds.
const LATEST_STORED_SECS: i64 = 253_402_300_799;

/// The rows a dispatcher may claim at `now`: due pending and retry rows, and processing rows
/// whose claim deadline has passed. A processing row without a deadline is an imported legacy
/// claim, whose dispatcher stopped before the adoption's hard cutover: claimable at once.
fn claimable_condition(now: DateTime<Utc>) -> Condition {
    Condition::any()
        .add(
            Condition::all()
                .add(Column::Status.is_in([MailOutboxStatus::Pending, MailOutboxStatus::Retry]))
                .add(Column::NextAttemptAt.lte(now)),
        )
        .add(
            Condition::all()
                .add(Column::Status.eq(MailOutboxStatus::Processing))
                .add(
                    Condition::any()
                        .add(Column::ClaimStaleAt.lte(now))
                        .add(Column::ClaimStaleAt.is_null()),
                ),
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
