//! The `aster_forge_audit_logs` table and its store (feature `store`).
//!
//! Aster products share one audit log shape: an actor id, a stable action wire value, target
//! entity metadata, optional detail JSON, request metadata and a creation timestamp. Products own
//! typed action enums, detail schemas, presentation, retention policy and authorization; this
//! module owns the table and the product-neutral write, count, query and delete operations.
//!
//! [`AuditLogStore`] is a `ForgeStore`: it is built only from a `ForgeReady` whose verified set
//! contains the table (`run_product_migrations` with `aster_forge_audit::migrations()` extended, or a
//! `SchemaPreflight` requiring the store). The entity is crate-private: products use the store.

use std::time::Duration;

use aster_forge_db::DbError;
use aster_forge_db::clock::{StoreClock, WaitBound};
use aster_forge_db::lock::StampError;
use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec, Verified};
use aster_forge_db::transaction::InTransaction;
use aster_forge_utils::time::TimestampProblem;
use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};

mod batch;
mod create;
pub(crate) mod digest;
pub(crate) mod entity;
mod entry;
mod export;
mod order;
mod query;

#[cfg(test)]
use batch::StoredBatch;
pub(crate) use batch::create_rows;
use batch::{create_rows_in, create_rows_in_chunks};
use create::create_row;
pub use create::{AuditLogCreate, AuditRecord};
use entity::{Column, Entity};
pub use entry::{AuditLogBatchError, AuditLogBatchOutcome, AuditLogCreateOutcome, AuditLogEntry};
pub(crate) use export::ExportScan;
pub use order::{AuditLogCursor, AuditLogOrder, AuditLogSortKey, AuditLogSortValue};
pub use query::{AuditLogFilter, AuditLogPage, AuditLogQuery, AuditLogQueryError};

/// The audit domain: the name of its migration set, the prefix of its migration entries
/// (`com.astercosm.forge.audit/<entry>`) and [`AuditLogStore`]'s `ForgeStore::DOMAIN`.
pub const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.audit");

const AUDIT_LOG_ACTION_MAX_BYTES: usize = 64;
const AUDIT_LOG_ENTITY_TYPE_MAX_BYTES: usize = 64;
const AUDIT_LOG_ENTITY_NAME_MAX_BYTES: usize = 255;
/// `MySQL`'s `TEXT` holds 65,535 bytes. The limit applies on every backend, so all three accept
/// the same records and `MySQL` never truncates one.
const AUDIT_LOG_DETAILS_MAX_BYTES: usize = 65_535;
const AUDIT_LOG_IP_ADDRESS_MAX_BYTES: usize = 128;
const AUDIT_LOG_USER_AGENT_MAX_BYTES: usize = 512;

/// The value of an [`AuditLogCreate`] that [`AuditLogStoreError::InvalidEntry`] refers to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum AuditLogField {
    /// The actor user id.
    UserId,
    /// The action wire value.
    Action,
    /// The target entity type.
    EntityType,
    /// The target entity display name.
    EntityName,
    /// The product-owned JSON detail payload.
    Details,
    /// The client IP.
    IpAddress,
    /// The user-agent.
    UserAgent,
}

impl std::fmt::Display for AuditLogField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::UserId => "audit log user id",
            Self::Action => "audit log action",
            Self::EntityType => "audit log entity type",
            Self::EntityName => "audit log entity name",
            Self::Details => "audit log details",
            Self::IpAddress => "audit log ip address",
            Self::UserAgent => "audit log user agent",
        })
    }
}

/// Why an [`AuditLogField`] was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuditLogFieldProblem {
    /// The value is empty or only whitespace.
    Empty,
    /// The value is longer than the column holds.
    TooLong {
        /// The maximum length in bytes.
        max_bytes: usize,
    },
    /// The id is negative; system events use `0`.
    Negative,
    /// The text contains a NUL character, which `PostgreSQL` cannot store in a text column.
    ContainsNul,
}

impl std::fmt::Display for AuditLogFieldProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => formatter.write_str("must not be empty"),
            Self::TooLong { max_bytes } => write!(formatter, "must be at most {max_bytes} bytes"),
            Self::Negative => formatter.write_str("must be non-negative"),
            Self::ContainsNul => formatter.write_str("must not contain NUL characters"),
        }
    }
}

/// Errors returned by [`AuditLogStore`] and the [`crate::AuditWriter`] built on it.
///
/// `Display` never shows record values, keys or driver text: [`Self::InvalidEntry`] names the
/// field and the rule, [`Self::IdempotencyConflict`] names no key, and [`Self::Database`] keeps
/// the driver error as its `source()`.
#[derive(Debug, thiserror::Error)]
pub enum AuditLogStoreError {
    /// A request value was refused before the database was touched. Retrying the same request
    /// fails the same way.
    #[error("{field} {problem}")]
    InvalidEntry {
        /// The refused value.
        field: AuditLogField,
        /// Why it was refused.
        problem: AuditLogFieldProblem,
    },
    /// An idempotency key is already taken by a row created from a different request: another
    /// entry, or the same action with different content. In a batch, two requests sharing a key
    /// with different content are the same error. A single create, and a batch refused for a key
    /// repeated inside it, wrote nothing. A conflict in a chunk of
    /// [`AuditLogStore::create_many`] undoes only that chunk: the chunks committed before it stay,
    /// and [`AuditLogBatchError::unconfirmed`] names what is left. A conflict with a stored row in
    /// [`AuditLogStore::create_many_in`] may leave the batch's other rows in the product's
    /// transaction, which the product rolls back. Retrying the same request fails
    /// the same way; the caller reused a key for two entries, a product bug.
    #[error("the audit log idempotency key is already used by a different request")]
    IdempotencyConflict,
    /// The store's clock, read to date an atomic batch ([`AuditLogStore::create_many_in`]) or to
    /// find expired rows ([`AuditLogStore::delete_expired`]), gives a time no backend stores
    /// ([`aster_forge_utils::time::stored_now`]: before the Unix epoch, after
    /// [`aster_forge_utils::time::LATEST_STORABLE`], or inside a leap second, a
    /// [`Clock`](aster_forge_utils::time::Clock) that breaks its contract). The chunk it would
    /// date wrote nothing; the delete deleted nothing.
    #[error("the audit log store clock read an unstorable time")]
    Clock(#[source] TimestampProblem),
    /// **A row was written**, then setting its `created_at` failed ([`StampError`]): the clock
    /// read after the insert is unusable (as for [`Self::Clock`]), or the update failed (a
    /// `StampError::Database` may be retryable: a lock timeout or a deadlock). Roll the
    /// product's transaction back, never commit it; a row committed anyway keeps its placeholder
    /// time (the Unix epoch). Rerunning the transaction is safe.
    #[error("an audit log row was written, then setting its time failed")]
    AfterInsert(#[source] StampError),
    /// A database operation failed. The `DbError` (its `source()`) carries Forge's
    /// classification: retryable or not, commit outcome unknown, driver error kind.
    #[error("the audit log database operation failed")]
    Database(#[from] DbError),
}

impl AuditLogStoreError {
    const fn invalid(field: AuditLogField, problem: AuditLogFieldProblem) -> Self {
        Self::InvalidEntry { field, problem }
    }
}

type Result<T> = std::result::Result<T, AuditLogStoreError>;

/// The audit log store, over the connection of the `ForgeReady` it was connected from. Build it
/// once at startup with `AuditLogStore::connect(&ready)` and clone it (clones share the pool).
///
/// Products record audit with one of two semantics (#272), each with one entry point (see the
/// crate docs' "which entry point"): best-effort through [`crate::AuditWriter`], the default,
/// which never rolls back the business; and atomic through [`Self::create_in`] /
/// [`Self::create_many_in`] in the product's transaction (`&impl InTransaction`), where an audit
/// failure rolls the business back. [`Self::create_many`] replays the writer's unconfirmed
/// records; it and the reads run on the store's connection. There is no third mode that writes
/// on the caller's connection and swallows the error, and no single create outside a
/// transaction:
///
/// ```compile_fail,E0599
/// async fn standalone(store: &aster_forge_audit::AuditLogStore, request: aster_forge_audit::AuditLogCreate) {
///     let _ = store.create(request).await;
/// }
/// ```
///
/// The entity and its row types stay inside this crate; products cannot name them:
///
/// ```compile_fail,E0603
/// let _ = aster_forge_audit::store::entity::Entity;
/// ```
///
/// ```compile_fail,E0425
/// let _ = aster_forge_audit::Entity;
/// ```
///
/// ```compile_fail,E0412
/// fn row(_: aster_forge_audit::Model) {}
/// ```
///
/// ```compile_fail,E0412
/// fn row(_: aster_forge_audit::ActiveModel) {}
/// ```
///
/// ```compile_fail,E0412
/// fn column(_: aster_forge_audit::Column) {}
/// ```
///
/// Nor can a store be built over an unverified connection:
///
/// ```compile_fail,E0451
/// fn build(db: sea_orm::DatabaseConnection) -> aster_forge_audit::AuditLogStore {
///     aster_forge_audit::AuditLogStore { db }
/// }
/// ```
#[derive(Debug, Clone)]
pub struct AuditLogStore {
    db: DatabaseConnection,
    /// The store's clock (the one set on the `ForgeReady` it was connected from): it dates every
    /// row a create stores and every record the writer accepts.
    clock: StoreClock,
}

impl ForgeStore for AuditLogStore {
    const DOMAIN: ReverseDns = DOMAIN;
    type Config = ();

    fn tables() -> Vec<TableSpec> {
        vec![TableSpec::of::<Entity>()]
    }

    fn assemble(proof: Verified<Self>, (): ()) -> Self {
        let (db, clock) = proof.into_parts();
        Self { db, clock }
    }
}

impl AuditLogStore {
    /// The verified connection, for the writer's transactions.
    pub(crate) const fn connection(&self) -> &DatabaseConnection {
        &self.db
    }

    /// The time a record is accepted, for the writer: no lock precedes it, and nothing written
    /// with it waits for one (the write happens later, with this time).
    pub(crate) fn accepted_at(&self) -> std::result::Result<DateTime<Utc>, TimestampProblem> {
        self.clock.now_unlocked(WaitBound::NoLock)
    }

    /// Records one audit entry in the product's transaction, once per idempotency key, so it
    /// commits or rolls back with the product's own writes: **atomic audit only** (#272), for
    /// changes that must not happen without their entry (a role or permission change, a forced
    /// purge). Any error, an [`AuditLogStoreError::IdempotencyConflict`] included, is meant to
    /// roll the product's transaction back: the operation must not count without its entry.
    /// Ordinary operations (logins, downloads) record best-effort through [`crate::AuditWriter`]
    /// after their own commit, which never rolls the business back; don't call this and swallow
    /// the error.
    ///
    /// The store dates the entry from its clock (the one set on the `ForgeReady` it was
    /// connected from). One `INSERT` that does nothing when the key is taken (`ON CONFLICT DO
    /// NOTHING` on `PostgreSQL` and `SQLite`, `ON DUPLICATE KEY UPDATE id = id` on `MySQL`, never
    /// `INSERT IGNORE`, which would hide other errors; [`aster_forge_db::lock::insert_locked`]):
    ///
    /// - **Inserted:** the clock is read only now, after the insert took the row's lock (D1,
    ///   #286), and one `UPDATE` sets `created_at` to the reading
    ///   ([`aster_forge_db::lock::Inserted::stamp`]). [`AuditLogCreateOutcome::Created`] is built
    ///   from the request, the id the insert reported (`RETURNING id` where the backend supports
    ///   it, the driver's last insert id on `MySQL`) and the stamped time, never read back.
    ///
    /// **Roll the transaction back after a `create_in` that failed or was cancelled**, never
    /// commit it: the insert and the stamp are two statements, so a create stopped between them
    /// leaves a row with its placeholder times (the Unix epoch) in the transaction.
    ///
    /// - **Key taken:** the stored row is read (a locking read, so the transaction sees the latest
    ///   committed row) and its request digest compared with this request's. Equal is
    ///   [`AuditLogCreateOutcome::AlreadyPresent`] with the stored row; different is
    ///   [`AuditLogStoreError::IdempotencyConflict`]. Nothing is written either way.
    ///
    /// A retryable error comes from one of three statements: the insert itself (lock timeout,
    /// deadlock) or, only after the insert found the key taken, the read of the stored row (a
    /// lock timeout, or a serialization failure when the row was deleted between the insert and
    /// the read, for example by [`Self::delete_expired`] purging it concurrently), and neither
    /// wrote anything; or the stamp after an insert that wrote the row
    /// ([`AuditLogStoreError::AfterInsert`]), which the product's rollback undoes. A create whose
    /// insert stored the row never reads it back. Retrying after a
    /// failed statement belongs to the product's transaction retry, since the failure may have
    /// ended the transaction. When the product's commit response is lost, rerunning its
    /// transaction with the same key and request is safe: it returns the row the lost commit
    /// stored, or records the entry if that commit stored nothing. The returned entry equals
    /// what a later read returns, on every backend (the clock's reading is in stored form:
    /// microseconds, outside a leap second).
    ///
    /// Inside a product transaction whose snapshot predates the row holding the key, the
    /// backends differ: `MySQL`'s repeatable read finds the row through the locking read, while
    /// `PostgreSQL` at repeatable read or serializable refuses the insert itself with a
    /// retryable serialization failure, and the product reruns its transaction.
    ///
    /// # Errors
    ///
    /// [`AuditLogStoreError::InvalidEntry`] when the request is invalid,
    /// [`AuditLogStoreError::IdempotencyConflict`] when its key belongs to a different request,
    /// [`AuditLogStoreError::AfterInsert`] when the row was inserted and dating it failed (roll
    /// the transaction back), and [`AuditLogStoreError::Database`] when the insert or the read
    /// after a conflict fails. An insert that skipped the row but whose read then finds no row
    /// under the key is a retryable `Database` error classified as a serialization failure,
    /// and nothing was written: the row was deleted in between, or another unique key collided
    /// (the insert skips any taken unique key; a lagging identity sequence on the primary key
    /// is the realistic case). Each attempt advances the sequence by one, so the create succeeds
    /// once the sequence has passed every id already taken: possibly after several retries.
    pub async fn create_in(
        &self,
        txn: &impl InTransaction,
        request: AuditLogCreate,
    ) -> Result<AuditLogCreateOutcome> {
        create_row(txn, request, &self.clock).await
    }

    /// Replays records the writer accepted, such as its [`crate::AuditWriter::unconfirmed`]
    /// ones, on the store's connection, once per idempotency key, in chunks that each commit on
    /// their own. Each row is dated with its record's [`AuditRecord::created_at`], the time the
    /// writer accepted it, however much later the replay runs; this reads no clock.
    ///
    /// Every record is validated and its digest computed before the database is touched. Two
    /// records sharing a key are one entry when their content is the same (the first one's time
    /// is stored) and [`AuditLogStoreError::IdempotencyConflict`] when it differs; either refusal
    /// writes nothing. The entries are then split into chunks within the backend's
    /// bind-parameter limit ([`aster_forge_db::bind_limit`]), in record order. Each chunk is one
    /// transaction: one multi-row `INSERT` skips every idempotency key already taken
    /// (`ON CONFLICT (idempotency_key) DO NOTHING`, `ON DUPLICATE KEY UPDATE id = id` on
    /// `MySQL`), and one locking read fetches the digest stored under every
    /// key of the chunk. Each must equal its record's, or the chunk rolls back with
    /// [`AuditLogStoreError::IdempotencyConflict`]: a conflict found in the table undoes only the
    /// failing chunk, unlike a key repeated inside the batch, which is refused before any write.
    /// A failed chunk stops the batch; the chunks before it stay committed, and the caller learns
    /// what is left from [`AuditLogBatchError::unconfirmed`]. An empty batch does nothing.
    ///
    /// A retry of a replay, or of its unconfirmed records, after a failure or a lost response is
    /// safe: entries already stored are found, and only missing ones are created, as long as
    /// their rows still exist (an entry whose row retention removed is created again). Concurrent
    /// batches sharing keys can deadlock on `MySQL` (`InnoDB`'s duplicate-key locks); the error is
    /// a retryable `Database` error, and retrying is safe for the same reason.
    ///
    /// # Errors
    ///
    /// [`AuditLogBatchError`], whose `error` is [`AuditLogStoreError::InvalidEntry`] for the
    /// first invalid record (never for records the writer accepted, which it validated, nor for
    /// [`crate::recovered`] ones written by a writer of a build with the same field limits),
    /// [`AuditLogStoreError::IdempotencyConflict`] as above, or
    /// [`AuditLogStoreError::Database`] when a statement or a commit fails (a key that
    /// disappeared between a chunk's insert and its read is a retryable serialization failure),
    /// and whose `unconfirmed` holds the records to replay again.
    pub async fn create_many(
        &self,
        records: Vec<AuditRecord>,
    ) -> std::result::Result<AuditLogBatchOutcome, AuditLogBatchError> {
        create_rows_in_chunks(&self.db, records).await
    }

    /// Records a batch in the product's transaction, so it commits or rolls back with the
    /// product's writes. **Atomic audit only** (#272), as [`Self::create_in`]: an audit failure
    /// rolls the business back; best-effort callers use [`crate::AuditWriter`].
    ///
    /// The same checks and chunked statements as [`Self::create_many`], run directly in `txn`,
    /// with each chunk dated by one reading of the store's clock taken right before its insert.
    /// No lock precedes that reading; the insert may then wait for another transaction inserting
    /// one of the chunk's keys, so a row can be dated earlier than its insert by that wait
    /// (nothing compares against `created_at`, so only the recorded time moves).
    ///
    /// `txn` is any [`InTransaction`]: `&txn` for a transaction the product owns, `txn` itself in a
    /// `with_transaction` callback, or a lent [`aster_forge_db::transaction::TransactionRef`].
    /// A lent transaction can't begin a savepoint, so the batch runs without one: an error may
    /// leave some of the batch's rows in the product's transaction. Only an
    /// [`AuditLogStoreError::InvalidEntry`], and an [`AuditLogStoreError::IdempotencyConflict`]
    /// for a key repeated inside the batch, are refused before any write. On any other error,
    /// a conflict with a stored row included, roll the product's transaction back (a key reused
    /// for two entries is a product bug, and a `Database` error may have ended the transaction
    /// already, as a `MySQL` deadlock does), and rerun it if the error was retryable.
    ///
    /// # Errors
    ///
    /// [`AuditLogStoreError`] as in [`Self::create_many`], and [`AuditLogStoreError::Clock`] when
    /// the clock reads a time no backend stores (the chunk it would date wrote nothing).
    pub async fn create_many_in(
        &self,
        txn: &impl InTransaction,
        requests: Vec<AuditLogCreate>,
    ) -> Result<AuditLogBatchOutcome> {
        create_rows_in(txn, requests, &self.clock).await
    }

    /// Deletes the rows older than `retention` by the store's clock (created before its reading
    /// minus `retention`), in one statement, and returns how many were deleted.
    ///
    /// The reading is taken before the statement, which may wait for the row locks of a
    /// product transaction writing audit rows; a reading that is stale by then only deletes
    /// less. A retention reaching back before the Unix epoch, where no row is dated, deletes
    /// nothing and touches no row. A zero retention deletes every row created before the
    /// reading: products that let operators disable retention skip the call.
    ///
    /// # Errors
    ///
    /// [`AuditLogStoreError::Clock`] when the store's clock reads a time no backend stores
    /// (nothing deleted), and [`AuditLogStoreError::Database`] when the statement fails.
    pub async fn delete_expired(&self, retention: Duration) -> Result<u64> {
        let now = self
            .clock
            .now_unlocked(WaitBound::RowLocksOf(
                "a product transaction creating audit rows",
            ))
            .map_err(AuditLogStoreError::Clock)?;
        let Some(cutoff) = retention_cutoff(now, retention) else {
            return Ok(0);
        };
        let result = Entity::delete_many()
            .filter(Column::CreatedAt.lt(cutoff))
            .exec(&self.db)
            .await
            .map_err(database)?;
        Ok(result.rows_affected)
    }
}

/// `now - retention`, or `None` when that is before the Unix epoch (or outside `chrono`'s range):
/// every stored time is at or after the epoch, so nothing is older.
fn retention_cutoff(now: DateTime<Utc>, retention: Duration) -> Option<DateTime<Utc>> {
    chrono::Duration::from_std(retention)
        .ok()
        .and_then(|retention| now.checked_sub_signed(retention))
        .filter(|cutoff| *cutoff > DateTime::UNIX_EPOCH)
}

/// A driver error, classified by `DbError`.
fn database(error: sea_orm::DbErr) -> AuditLogStoreError {
    AuditLogStoreError::Database(DbError::from(error))
}

#[cfg(test)]
mod tests;
