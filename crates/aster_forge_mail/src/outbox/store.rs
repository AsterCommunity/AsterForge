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

use std::num::NonZeroU32;
use std::time::Duration;

use aster_forge_db::DbError;
use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::lock::{KeyOrdered, StampError};
use aster_forge_db::schema::{ForgeStore, TableSpec, Verified};
use aster_forge_db::transaction::{self, InTransaction};
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::TimestampProblem;
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, Condition, DatabaseConnection, EntityTrait, Iterable as _, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect,
};

use crate::{MailOutboxFieldProblem, MailOutboxStatus};

// The dispatcher's side: claims and fenced marks (#605: it exists with `runtime-component`).
#[cfg(feature = "runtime-component")]
mod claims;
#[cfg(feature = "runtime-component")]
pub(crate) mod consumer;
mod create;
pub(crate) mod digest;
pub(crate) mod entity;
mod entry;
mod supersede;
#[cfg(feature = "test-support")]
mod test_support;

#[cfg(feature = "runtime-component")]
pub(crate) use claims::ClaimFence;
#[cfg(feature = "runtime-component")]
pub use consumer::{
    DEFAULT_MAIL_OUTBOX_CONCURRENCY, DEFAULT_MAIL_OUTBOX_IDLE_MAX_INTERVAL,
    DEFAULT_MAIL_OUTBOX_POLL_INTERVAL, MailOutboxClaimed, MailOutboxConsumer, MailOutboxHandler,
};
use create::create_row;
pub use create::{MailOutboxCreate, MailSupersede};
use entity::{Column, Entity};
pub use entry::{MailOutboxCreateOutcome, MailOutboxEntry};

/// The largest template payload the outbox stores, in bytes: a create with more is refused before
/// any statement ([`MailOutboxField::Payload`], [`MailOutboxFieldProblem::TooLong`]), on every
/// backend alike. The column is `mediumtext` on `MySQL` (16 MiB).
pub const MAIL_OUTBOX_PAYLOAD_MAX_BYTES: usize = 1024 * 1024;

/// How long a finished row (sent, failed or superseded) stays by default before
/// [`MailOutboxStore::delete_expired`] deletes it: 90 days. A finished row holds no payload (it
/// is cleared the moment the row finishes), only the recipient, template code and delivery
/// metadata, so the retention bounds how long that metadata stays. Products may pass another age.
pub const DEFAULT_MAIL_OUTBOX_RETENTION: Duration = Duration::from_hours(90 * 24);

/// Rows one batch of [`MailOutboxStore::delete_expired`] deletes at most, so one batch of keys is
/// in memory at a time.
const DELETE_BATCH: u32 = 256;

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
    /// The stored template payload (at most [`MAIL_OUTBOX_PAYLOAD_MAX_BYTES`]).
    Payload,
}

impl std::fmt::Display for MailOutboxField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::RecipientAddress => "mail outbox recipient address",
            Self::RecipientName => "mail outbox recipient name",
            Self::Payload => "mail outbox payload",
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

/// The mail outbox store over `aster_forge_mail_outbox`.
///
/// Built once at startup with [`ForgeStore::connect`] (the process's runtime id, recorded
/// in `claimed_by`) and cloned where mail is enqueued or dispatched (clones share the pool).
/// Products enqueue with [`Self::create_in`] (in a transaction: their own, or one opened for the
/// mail alone), dispatch with `MailOutboxConsumer` (feature `runtime-component`), read the
/// backlog with [`Self::count_active`], and delete finished rows past their retention with
/// [`Self::delete_expired`] from a maintenance task; claiming and marking rows stay inside the
/// dispatcher. Product tests inspect rows with `find` and `find_latest` (feature
/// `test-support`, dev-dependencies only).
///
/// The entity is crate-private and there is no other constructor:
///
/// ```compile_fail,E0425
/// let _ = aster_forge_mail::Entity;
/// ```
///
/// ```compile_fail,E0425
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
    #[cfg_attr(
        not(feature = "runtime-component"),
        expect(dead_code, reason = "only the dispatcher's claims record it")
    )]
    instance: RuntimeId,
}

/// Built with `MailOutboxStore::connect(&ready, instance)`: `instance` is the process's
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

    /// Deletes up to `limit` of the finished rows (sent, failed or superseded) that finished
    /// more than `retention` ago by the store's clock (`updated_at`, which the final mark sets,
    /// before its reading minus `retention`), lowest id first, and returns how many it deleted.
    /// [`DEFAULT_MAIL_OUTBOX_RETENTION`] is the default age. `limit` is one maintenance tick's
    /// budget: a product calls this once per tick, and a backlog larger than the budget is caught
    /// up over the following ticks. A pending, retry or processing row is never deleted, however
    /// old.
    ///
    /// The rows go in batches of at most 256, one transaction each, through [`KeyOrdered`]
    /// (#543): a batch reads the primary keys of its expired rows, then deletes them one primary
    /// key at a time in key order, skipping a row another transaction holds (`SKIP LOCKED`, left
    /// for the next tick). The call ends when a batch reads fewer rows than it asked for (none
    /// left), when a batch deletes nothing (another cleanup holds it), or when the budget is
    /// spent. So it never reads more than one batch of keys into memory, never waits for a
    /// product transaction on `PostgreSQL` or `MySQL`, and never locks a range. On `SQLite` each
    /// batch's transaction begins with `BEGIN IMMEDIATE`, so it waits for the writer lock like
    /// any other write, and nothing is ever skipped. The reading is taken once, before the first
    /// batch. A retention reaching back before the Unix epoch deletes nothing and touches no row.
    ///
    /// # Errors
    ///
    /// [`MailOutboxStoreError::Clock`] when the store's clock reads a time no backend stores
    /// (nothing deleted), and [`MailOutboxStoreError::Database`] when a statement fails; batches
    /// deleted before it stay deleted.
    pub async fn delete_expired(&self, retention: Duration, limit: NonZeroU32) -> Result<u64> {
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(MailOutboxStoreError::Clock)?;
        let Some(cutoff) = retention_cutoff(now, retention) else {
            return Ok(0);
        };
        let finished: Vec<MailOutboxStatus> = MailOutboxStatus::iter()
            .filter(|status| status.is_terminal())
            .collect();
        let expired = || {
            Condition::all()
                .add(Column::Status.is_in(finished.clone()))
                .add(Column::UpdatedAt.lt(cutoff))
        };
        let mut deleted = 0_u64;
        let mut left = limit.get();
        while left > 0 {
            let batch = left.min(DELETE_BATCH);
            let (read, removed) =
                transaction::with_transaction(&self.db, async |txn| -> Result<(u32, u64)> {
                    let ids: Vec<i64> = Entity::find()
                        .select_only()
                        .column(Column::Id)
                        .filter(expired())
                        .order_by_asc(Column::Id)
                        .limit(u64::from(batch))
                        .into_tuple()
                        .all(txn)
                        .await
                        .map_err(database)?;
                    if ids.is_empty() {
                        return Ok((0, 0));
                    }
                    let read = u32::try_from(ids.len()).unwrap_or(batch);
                    let removed = KeyOrdered::rows(Entity::find().filter(Column::Id.is_in(ids)))
                        .skip_locked()
                        .recheck(expired())
                        .delete(txn)
                        .await
                        .map_err(database)?;
                    Ok((read, removed))
                })
                .await?;
            deleted = deleted.saturating_add(removed);
            // A short read: no expired row is left. A batch that deleted nothing is held whole by
            // another transaction (an overlapping cleanup deleting the same rows): reading it again
            // would only spend the budget.
            if read < batch || removed == 0 {
                break;
            }
            left = left.saturating_sub(read);
        }
        Ok(deleted)
    }
}

/// `now - retention`, or `None` when that is at or before the Unix epoch (or outside `chrono`'s
/// range): every stored time is after the epoch, so nothing is older, and a cutoff far before it
/// is a value `MySQL` refuses to bind.
fn retention_cutoff(now: DateTime<Utc>, retention: Duration) -> Option<DateTime<Utc>> {
    chrono::Duration::from_std(retention)
        .ok()
        .and_then(|retention| now.checked_sub_signed(retention))
        .filter(|cutoff| *cutoff > DateTime::UNIX_EPOCH)
}

// The store's tests drive the dispatcher's claims and marks, which exist with
// `runtime-component`.
#[cfg(all(test, feature = "migrations", feature = "runtime-component"))]
mod tests;
