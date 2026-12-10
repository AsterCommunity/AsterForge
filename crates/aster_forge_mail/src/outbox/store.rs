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

use aster_forge_db::DbError;
use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::lock::{KeyOrdered, StampError};
use aster_forge_db::schema::{ForgeStore, TableSpec, Verified};
use aster_forge_db::transaction;
use aster_forge_db::transaction::InTransaction;
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::{LATEST_STORABLE, TimestampProblem, storable};
use chrono::{DateTime, Duration, Utc};
use sea_orm::{
    ActiveEnum, ColumnTrait, Condition, DatabaseConnection, EntityTrait, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect, sea_query::Expr,
};

use crate::outbox::{MailOutboxClaim, MailOutboxMark};
use crate::{MailOutboxFieldProblem, MailOutboxStatus, StoredMailPayload};

mod consumer;
mod create;
pub(crate) mod digest;
pub(crate) mod entity;
mod entry;
mod supersede;
#[cfg(feature = "test-support")]
mod test_support;

pub use consumer::{
    DEFAULT_MAIL_OUTBOX_CONCURRENCY, DEFAULT_MAIL_OUTBOX_IDLE_MAX_INTERVAL,
    DEFAULT_MAIL_OUTBOX_POLL_INTERVAL, MailOutboxClaimed, MailOutboxConsumer, MailOutboxHandler,
};
use create::create_row;
pub use create::{MailOutboxCreate, MailSupersede};
use entity::{ClaimantColumn, Column, Entity, Model};
pub use entry::{MailOutboxCreateOutcome, MailOutboxEntry};

/// The mail domain: the name of its migration set, the prefix of its migration entries
/// (`com.astercosm.forge.mail/<entry>`) and [`MailOutboxStore`]'s `ForgeStore::DOMAIN`.
pub const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.mail");

/// The value of a [`MailOutboxCreate`] that [`MailOutboxStoreError::InvalidEntry`] refers to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum MailOutboxField {
    /// The recipient email address.
    RecipientAddress,
    /// The optional recipient display name.
    RecipientName,
}

impl std::fmt::Display for MailOutboxField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::RecipientAddress => "mail outbox recipient address",
            Self::RecipientName => "mail outbox recipient name",
        })
    }
}

/// Errors returned by [`MailOutboxStore`].
#[derive(Debug, thiserror::Error)]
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
    /// mail, or the same mail with different content. Nothing was written. Retrying the same
    /// request fails the same way; the caller reused a key for two requests.
    #[error("the mail outbox idempotency key is already used by a different request")]
    IdempotencyConflict,
    /// The dispatch clock read a time no backend stores the same way (a
    /// [`TimeSource`](aster_forge_utils::time::TimeSource) that breaks its contract, or a host clock
    /// outside the years 1000 to 9999). The step that read it wrote
    /// nothing; earlier steps of the same pass (claims, deliveries, marks) stand, so a claimed
    /// row may stay processing until it is taken over.
    #[error("the mail outbox dispatch clock read an unstorable time")]
    Clock(#[source] TimestampProblem),
    /// **A row was written**, then setting its times failed ([`StampError`]): the clock read
    /// after the insert gives a time no backend stores (as for [`Self::Clock`]), or the update
    /// failed (a `StampError::Database` may be retryable: a lock timeout or a deadlock). The
    /// caller's transaction must roll back, never commit (`with_transaction` rolls back on
    /// `Err`); a row committed anyway keeps its placeholder times (the Unix epoch), so it is due
    /// at once and epoch-dated. Rerunning the transaction is safe.
    #[error("a mail outbox row was written, then setting its times failed")]
    AfterInsert(#[source] StampError),
    /// A database operation failed. The driver's text stays in the source, with Forge's
    /// classification ([`DbError::is_retryable`], [`DbError::database_error_kind`]).
    #[error("the mail outbox database operation failed")]
    Database(#[from] DbError),
}

type Result<T> = std::result::Result<T, MailOutboxStoreError>;

/// A driver error, classified by `DbError`.
fn database(error: sea_orm::DbErr) -> MailOutboxStoreError {
    MailOutboxStoreError::Database(DbError::from(error))
}

/// What a dispatcher's claim holds: the row and the `state_version` the claim set. Sent,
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

/// What a mark's single fenced `UPDATE` may wait for after the clock was read: a takeover's
/// single-statement claim of the same row.
const MARK_WAIT: WaitBound = WaitBound::RowLocksOf("a dispatcher's claim of the same row");

/// What a claim's single fenced `UPDATE` may wait for after the clock was read: another
/// dispatcher's single-statement claim or mark of the same row, each holding the row only for
/// its own statement.
const CLAIM_WAIT: WaitBound =
    WaitBound::RowLocksOf("another dispatcher's claim or mark of the same row");

/// The mail outbox store over `aster_forge_mail_outbox`.
///
/// Built once at startup with [`ForgeStore::connect_with`] (the process's runtime id, recorded
/// in `claimed_by`) and cloned where mail is enqueued or dispatched (clones share the pool).
/// Products enqueue with [`Self::create_in`] (in a transaction: their own, or one opened for the
/// mail alone), dispatch with [`MailOutboxConsumer`](crate::MailOutboxConsumer), and read the
/// backlog with [`Self::count_active`]; claiming and marking rows stay inside the dispatcher. Product
/// tests inspect rows with `find` and `find_latest` (feature `test-support`, dev-dependencies
/// only).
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
    /// The dispatch clock: read after the claim's row lock, or with the wait it may precede.
    clock: Clock,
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
        let (db, clock) = proof.into_parts();
        Self {
            db,
            clock,
            instance,
        }
    }
}

impl MailOutboxStore {
    /// Enqueues one pending mail outbox row in `txn`, once per idempotency key.
    ///
    /// `txn` is any [`InTransaction`]: the product's transaction (`&txn` for one it owns, `txn`
    /// itself inside a `with_transaction` callback, `&auth.transaction()` inside
    /// an auth transaction, a `TransactionRef` by value), so the mail is queued only when the product's writes commit. A
    /// mail queued on its own runs in a `with_transaction` of its own. A pool does not compile.
    /// It must reach the database the store was connected to.
    ///
    /// The store stamps the row's times from its clock (the one set on the `ForgeReady` it was
    /// connected from): `created_at`, `updated_at` and `next_attempt_at` are all the reading, so
    /// the mail is due as soon as it is queued.
    ///
    /// One `INSERT` that does nothing when the key is taken (`ON CONFLICT DO NOTHING` on
    /// `PostgreSQL` and `SQLite`, `ON DUPLICATE KEY UPDATE id = id` on `MySQL`, never
    /// `INSERT IGNORE`, which would hide other errors; [`aster_forge_db::lock::insert_locked`]):
    ///
    /// - **Inserted:** the clock is read only now, after the insert took the row's lock (D1,
    ///   #286), and one `UPDATE` sets the times ([`aster_forge_db::lock::Inserted::stamp`]).
    ///   [`MailOutboxCreateOutcome::Created`] is built from the request, the id the insert
    ///   reported and the times the stamp wrote, never read back (#211).
    ///
    /// **Roll the transaction back after a `create_in` that failed or was cancelled**, never
    /// commit it: the insert and the stamp are two statements, so a create stopped between them
    /// leaves a row with its placeholder times (the Unix epoch) in the transaction.
    ///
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
    /// The returned entry equals what a later read returns, on every backend: the store's clock
    /// readings are in stored form (microseconds, outside a leap second).
    ///
    /// # Errors
    ///
    /// [`MailOutboxStoreError::InvalidEntry`] when the request is invalid,
    /// [`MailOutboxStoreError::IdempotencyConflict`] when its key belongs to a different request,
    /// [`MailOutboxStoreError::AfterInsert`] when the row was inserted and setting its times
    /// failed (roll the transaction back), and [`MailOutboxStoreError::Database`] when a
    /// statement fails. An insert that skipped the row but whose read then finds no row under
    /// the key is a retryable `Database` error classified as a serialization failure, and
    /// nothing was written: the row was deleted in between, or another unique key collided
    /// (the insert skips any taken unique key; a lagging identity sequence on the primary key
    /// is the realistic case). Each attempt advances the sequence by one, so the create succeeds
    /// once the sequence has passed every id already taken: possibly after several retries.
    pub async fn create_in(
        &self,
        txn: &impl InTransaction,
        request: MailOutboxCreate,
    ) -> Result<MailOutboxCreateOutcome> {
        create_row(txn, request, &self.clock).await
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

    /// The rows due now (and the processing rows past their claim deadline), at most `limit`,
    /// oldest first: the listing step of a dispatch, dated by a clock reading taken now.
    pub(crate) async fn list_due(&self, limit: u64) -> Result<Vec<Model>> {
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(MailOutboxStoreError::Clock)?;
        self.list_claimable(now, limit).await
    }

    /// The dispatcher's clock now, for a claim's window left right before its send.
    pub(crate) fn now(&self) -> Result<DateTime<Utc>> {
        self.clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(MailOutboxStoreError::Clock)
    }

    /// Releases a claim the dispatcher never started: due again now, its attempt count and its
    /// last error unchanged (nothing was attempted), if the claim still holds.
    ///
    /// The write goes through [`KeyOrdered`] (#543) in a transaction of its own: the row by the
    /// claim's fence, written again only while the fence holds under its lock. It is one row, so
    /// the order is trivial; the transaction costs a `BEGIN` and a `COMMIT` on a path that runs
    /// only at shutdown and after a failed claim.
    pub(crate) async fn release_unstarted(&self, fence: ClaimFence) -> Result<MailOutboxMark> {
        let now = self.mark_reading()?;
        let released = transaction::with_transaction(&self.db, async |txn| {
            KeyOrdered::rows(Entity::find().filter(fence.held()))
                .recheck(fence.held())
                .update(txn, |update| {
                    update
                        .col_expr(
                            Column::Status,
                            Expr::value(MailOutboxStatus::Retry.to_value()),
                        )
                        .col_expr(Column::NextAttemptAt, Expr::value(now))
                        .col_expr(
                            Column::ProcessingStartedAt,
                            Expr::value(Option::<DateTime<Utc>>::None),
                        )
                        .col_expr(
                            Column::ClaimStaleAt,
                            Expr::value(Option::<DateTime<Utc>>::None),
                        )
                        .col_expr(Column::UpdatedAt, Expr::value(now))
                        .col_expr(Column::StateVersion, Expr::value(fence.released()))
                })
                .await
                .map_err(database)
        })
        .await?;
        Ok(mark(released))
    }

    /// A mark's clock reading: every sent, retry and failed mark is dated when it runs.
    fn mark_reading(&self) -> Result<DateTime<Utc>> {
        self.clock
            .now_unlocked(MARK_WAIT)
            .map_err(MailOutboxStoreError::Clock)
    }

    /// Marks the claimed row sent, dated now.
    pub(crate) async fn mark_sent_now(&self, fence: ClaimFence) -> Result<MailOutboxMark> {
        let now = self.mark_reading()?;
        self.mark_sent(fence, now).await
    }

    /// Schedules the claimed row for another attempt `retry_delay_secs` from now.
    pub(crate) async fn mark_retry_in(
        &self,
        fence: ClaimFence,
        attempt_count: i32,
        retry_delay_secs: i64,
        error_message: &str,
    ) -> Result<MailOutboxMark> {
        let now = self.mark_reading()?;
        // The delay is the retry policy's (at most 30 minutes) or 0, so only a reading within
        // that of the stored range's end can pass it: the retry is capped there, like a claim
        // deadline, instead of failing the write or overflowing.
        let retry_at = now
            .checked_add_signed(Duration::seconds(retry_delay_secs))
            .map_or(LATEST_STORABLE, |at| at.min(LATEST_STORABLE));
        self.mark_retry(fence, attempt_count, now, retry_at, error_message)
            .await
    }

    /// Marks the claimed row permanently failed, dated now.
    pub(crate) async fn mark_failed_now(
        &self,
        fence: ClaimFence,
        attempt_count: i32,
        error_message: &str,
    ) -> Result<MailOutboxMark> {
        let now = self.mark_reading()?;
        self.mark_failed(fence, attempt_count, now, error_message)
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
    /// fence and its deadline, or `None` when another dispatcher claimed or changed the row since
    /// it was listed.
    ///
    /// The claim is one conditional `UPDATE` (#452), fenced on the listed state version like every
    /// mark: two dispatchers claiming the same listed row both match the version, and only the
    /// first to write moves it on. The clock is read just before the statement
    /// ([`CLAIM_WAIT`]), so a claim delayed before it took effect (a pooled connection, the
    /// statement waiting for a mark of the same row) records its claim time and deadline from
    /// before the delay. The dispatcher recomputes the window left from the deadline right
    /// before the send and releases a claim whose rest cannot cover a send and its marks: a
    /// delay never lets a takeover race a send.
    pub(crate) async fn try_claim(
        &self,
        listed: Model,
        processing_stale: std::time::Duration,
    ) -> Result<Option<MailOutboxClaim<Model, ClaimFence>>> {
        let state_version = next_state_version(listed.state_version);
        let now = self
            .clock
            .now_unlocked(CLAIM_WAIT)
            .map_err(MailOutboxStoreError::Clock)?;
        let claim_stale_at = claim_deadline(now, processing_stale);
        aster_forge_db::pause_point!("mail_outbox_claim.read");
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR3: one outbox row by id, fenced on its state version (the single-statement claim, #603)"
        )]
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
                Expr::value(Some(ClaimantColumn(self.instance.clone()))),
            )
            .filter(Column::Id.eq(listed.id))
            .filter(Column::StateVersion.eq(listed.state_version))
            .filter(claimable_condition(now))
            .exec(&self.db)
            .await
            .map_err(database)?;
        if result.rows_affected != 1 {
            return Ok(None);
        }
        aster_forge_db::pause_point!("mail_outbox_claim.committed");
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
            deadline: claim_stale_at,
        }))
    }

    /// Marks the claimed row as sent and clears its sensitive payload, if the claim still holds.
    pub(crate) async fn mark_sent(
        &self,
        fence: ClaimFence,
        sent_at: DateTime<Utc>,
    ) -> Result<MailOutboxMark> {
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR3: one outbox row by its claim fence"
        )]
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
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR3: one outbox row by its claim fence"
        )]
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
        #[expect(
            clippy::disallowed_methods,
            reason = "pending #543 PR3: one outbox row by its claim fence"
        )]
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

/// The deadline of a claim made at `now` by a dispatcher whose takeover window is
/// `processing_stale`, checked by the shared [`storable`] (microseconds, never inside a leap
/// second). A window reaching past the latest time every backend stores ([`LATEST_STORABLE`]) is
/// capped there, which leaves the row claimed.
fn claim_deadline(now: DateTime<Utc>, processing_stale: std::time::Duration) -> DateTime<Utc> {
    Duration::from_std(processing_stale)
        .ok()
        .and_then(|window| now.checked_add_signed(window))
        // `now` is a stored reading and the window is not negative, so the capped deadline is in
        // range and outside a leap second: `storable` only truncates it.
        .and_then(|deadline| storable(deadline.min(LATEST_STORABLE)).ok())
        .unwrap_or(LATEST_STORABLE)
}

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
                        // TODO(1.0): a processing row without a deadline is one imported from the
                        // legacy `mail_outbox` table; remove when every product has squashed its
                        // migration history and every imported claim has been delivered (#399).
                        .add(Column::ClaimStaleAt.is_null()),
                ),
        )
}

#[cfg(all(test, feature = "migrations"))]
mod tests;
