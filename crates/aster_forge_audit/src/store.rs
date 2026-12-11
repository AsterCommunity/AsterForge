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

use std::num::{NonZeroU32, NonZeroUsize};
use std::time::Duration;

use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::lock::{KeyOrdered, StampError};
use aster_forge_db::schema::{ForgeStore, TableSpec, Verified};
use aster_forge_db::transaction::{self, InTransaction};
use aster_forge_db::{DbError, DbHandles};
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::TimestampProblem;
use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder, QuerySelect};

mod batch;
mod create;
pub(crate) mod digest;
pub(crate) mod entity;
mod entry;
mod export;
mod order;
mod query;
mod truncation;

#[cfg(test)]
use batch::StoredBatch;
pub(crate) use batch::create_rows;
use batch::{MIN_ALLOWED_PACKET, create_rows_in, create_rows_in_chunks, rows_per_statement};
use create::create_row;
pub use create::{AuditLogCreate, AuditRecord};
use entity::{Column, Entity};
pub use entry::{AuditLogBatchError, AuditLogBatchOutcome, AuditLogCreateOutcome, AuditLogEntry};
pub(crate) use export::ExportScan;
pub use order::{AuditLogCursor, AuditLogOrder, AuditLogSortKey, AuditLogSortValue};
pub use query::{AuditLogFilter, AuditLogPage, AuditLogQuery, AuditLogQueryError};
pub use truncation::AuditLogTruncation;

/// The audit domain: the name of its migration set, the prefix of its migration entries
/// (`com.astercosm.forge.audit/<entry>`) and [`AuditLogStore`]'s `ForgeStore::DOMAIN`.
pub const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.audit");

/// The `VARCHAR(n)` lengths of the audit table, in characters: `PostgreSQL` and `MySQL`
/// (`utf8mb4`, which the startup schema check requires) count characters, `SQLite` does not limit
/// them. The migration's column definitions must match; `migrations::tests` compares them.
pub(crate) const AUDIT_LOG_ACTION_MAX_CHARACTERS: usize = 64;
pub(crate) const AUDIT_LOG_ENTITY_TYPE_MAX_CHARACTERS: usize = 64;
pub(crate) const AUDIT_LOG_ENTITY_NAME_MAX_CHARACTERS: usize = 255;
pub(crate) const AUDIT_LOG_IP_ADDRESS_MAX_CHARACTERS: usize = 128;
pub(crate) const AUDIT_LOG_USER_AGENT_MAX_CHARACTERS: usize = 512;
pub(crate) const AUDIT_LOG_TRUNCATED_MAX_CHARACTERS: usize = 255;
/// `MySQL`'s `TEXT` holds 65,535 bytes. The limit applies on every backend, so all three accept
/// the same records and `MySQL` never truncates one.
pub(crate) const AUDIT_LOG_DETAILS_MAX_BYTES: usize = 65_535;
/// Rows one batch of [`AuditLogStore::delete_expired`] deletes at most, so one batch of keys is
/// in memory at a time.
const AUDIT_DELETE_BATCH: u32 = 256;

/// The product-controlled value of an [`AuditLogCreate`] that [`AuditLogStoreError::InvalidEntry`] refers to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum AuditLogField {
    /// The actor user id.
    UserId,
    /// The action wire value.
    Action,
    /// The target entity type.
    EntityType,
}

impl std::fmt::Display for AuditLogField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::UserId => "audit log user id",
            Self::Action => "audit log action",
            Self::EntityType => "audit log entity type",
        })
    }
}

/// Why an [`AuditLogField`] was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuditLogFieldProblem {
    /// The value is empty or only whitespace.
    Empty,
    /// The value has more characters than its `VARCHAR` column holds.
    TooLong {
        /// The maximum length in characters (Unicode scalar values).
        max_characters: usize,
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
            Self::TooLong { max_characters } => {
                write!(formatter, "must be at most {max_characters} characters")
            }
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
    /// with different content are the same error. Only the atomic creates return it: the writer
    /// and [`AuditLogStore::create_many`] store such an entry under a key of its own. A single
    /// create, and a batch refused for a key repeated inside it, wrote nothing. A conflict with a
    /// stored row in [`AuditLogStore::create_many_in`] may leave the batch's other rows in the
    /// product's transaction, which the product rolls back. Retrying the same request fails the
    /// same way; the caller reused a key for two entries, a product bug.
    #[error("the audit log idempotency key is already used by a different request")]
    IdempotencyConflict,
    /// The store's clock, read to date an atomic batch ([`AuditLogStore::create_many_in`]) or to
    /// find expired rows ([`AuditLogStore::delete_expired`]), gives a time no backend stores
    /// (before the Unix epoch, after [`aster_forge_utils::time::LATEST_STORABLE`], or inside a
    /// leap second, a [`TimeSource`](aster_forge_utils::time::TimeSource) that breaks its
    /// contract). The chunk it would date wrote nothing; the delete deleted nothing.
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
/// once at startup with `AuditLogStore::connect(&ready, db_handles.clone())` (the handles
/// its writer opens its connection from) and clone it (clones share the pool).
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
/// ```compile_fail,E0425
/// let _ = aster_forge_audit::Entity;
/// ```
///
/// ```compile_fail,E0425
/// fn row(_: aster_forge_audit::Model) {}
/// ```
///
/// ```compile_fail,E0425
/// fn row(_: aster_forge_audit::ActiveModel) {}
/// ```
///
/// ```compile_fail,E0425
/// fn column(_: aster_forge_audit::Column) {}
/// ```
///
/// Nor can a store be built over an unverified connection:
///
/// ```compile_fail,E0451
/// fn build(db: sea_orm::DatabaseConnection) -> aster_forge_audit::AuditLogStore {
///     aster_forge_audit::AuditLogStore { db, ..todo!() }
/// }
/// ```
#[derive(Clone)]
pub struct AuditLogStore {
    db: DatabaseConnection,
    /// The handles the store was connected with: the writer opens its own connection from them
    /// ([`DbHandles::open_dedicated`]).
    handles: DbHandles,
    /// The store's clock (the one set on the `ForgeReady` it was connected from): it dates every
    /// row a create stores and every record the writer accepts.
    clock: Clock,
    /// The rows one insert may have on this server.
    rows_per_statement: NonZeroUsize,
}

impl std::fmt::Debug for AuditLogStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AuditLogStore")
            .field("rows_per_statement", &self.rows_per_statement)
            .finish_non_exhaustive()
    }
}

impl ForgeStore for AuditLogStore {
    const DOMAIN: ReverseDns = DOMAIN;
    const MIN_ALLOWED_PACKET: u64 = MIN_ALLOWED_PACKET;
    /// The handles `ready` was migrated over, from which [`crate::AuditWriter`] opens its own
    /// connection.
    type Config = DbHandles;

    fn tables() -> Vec<TableSpec> {
        vec![TableSpec::of::<Entity>()]
    }

    fn assemble(proof: Verified<Self>, handles: DbHandles) -> Self {
        let max_allowed_packet = proof.max_allowed_packet();
        let (db, clock) = proof.into_parts();
        Self {
            handles,
            rows_per_statement: rows_per_statement(db.get_database_backend(), max_allowed_packet),
            db,
            clock,
        }
    }
}

impl AuditLogStore {
    /// The verified connection, for the writer's transactions.
    pub(crate) const fn connection(&self) -> &DatabaseConnection {
        &self.db
    }

    /// The handles the store was connected with, from which its writer opens its own connection.
    #[must_use]
    pub const fn handles(&self) -> &DbHandles {
        &self.handles
    }

    /// The rows one insert may have, the most the writer puts in a batch.
    pub(crate) const fn rows_per_statement(&self) -> NonZeroUsize {
        self.rows_per_statement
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
    /// is stored). The entries are then split into chunks one statement can carry on this server
    /// (its bind-parameter and packet limits), in record order. Each chunk is one transaction: one multi-row `INSERT` skips every idempotency key already taken
    /// (`ON CONFLICT (idempotency_key) DO NOTHING`, `ON DUPLICATE KEY UPDATE id = id` on
    /// `MySQL`), and one locking read fetches the digest stored under every
    /// key of the chunk. An entry whose key belongs to a different one, in the batch or in the
    /// table, is stored under the key `conflict:<hash of its key and content>` instead, the same
    /// on every attempt, and counted ([`AuditLogBatchOutcome::key_conflicts`]). A failed chunk stops the batch; the chunks before it stay committed, and the caller learns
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
    /// or [`AuditLogStoreError::Database`] when a statement or a commit fails (a key that
    /// disappeared between a chunk's insert and its read is a retryable serialization failure),
    /// and whose `unconfirmed` holds the records to replay again.
    pub async fn create_many(
        &self,
        records: Vec<AuditRecord>,
    ) -> std::result::Result<AuditLogBatchOutcome, AuditLogBatchError> {
        create_rows_in_chunks(&self.db, self.rows_per_statement, records).await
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
        create_rows_in(txn, self.rows_per_statement, requests, &self.clock).await
    }

    /// Deletes up to `limit` of the rows older than `retention` by the store's clock (created
    /// before its reading minus `retention`), oldest first, and returns how many it deleted.
    /// `limit` is one maintenance tick's budget: a product calls this once per tick, and a backlog
    /// larger than the budget is caught up over the following ticks.
    ///
    /// The rows go in batches of at most 256, one transaction each, through
    /// [`KeyOrdered`] (#543): a batch reads the primary keys of its oldest expired rows, then
    /// deletes them one primary key at a time in key order, skipping a row another transaction
    /// holds (`SKIP LOCKED`, left for the next tick). The call ends when a batch reads fewer rows
    /// than it asked for (none left), when a batch deletes nothing (another cleanup holds it), or
    /// when the budget is spent. So it never reads more than one batch of keys into memory, never
    /// waits for a product transaction on `PostgreSQL` or `MySQL`, and never locks a range. On
    /// `SQLite` each batch's transaction begins with `BEGIN IMMEDIATE`, so it waits for the writer
    /// lock like any other write, and nothing is ever skipped. The reading is taken once, before
    /// the first batch. A retention reaching back before the Unix epoch,
    /// where no row is dated, deletes nothing and touches no row. A zero retention deletes the
    /// rows created before the reading: products that let operators disable retention skip the
    /// call.
    ///
    /// # Errors
    ///
    /// [`AuditLogStoreError::Clock`] when the store's clock reads a time no backend stores
    /// (nothing deleted), and [`AuditLogStoreError::Database`] when a statement fails; batches
    /// deleted before it stay deleted.
    pub async fn delete_expired(&self, retention: Duration, limit: NonZeroU32) -> Result<u64> {
        let now = self
            .clock
            .now_unlocked(WaitBound::NoLock)
            .map_err(AuditLogStoreError::Clock)?;
        let Some(cutoff) = retention_cutoff(now, retention) else {
            return Ok(0);
        };
        let mut deleted = 0_u64;
        let mut left = limit.get();
        while left > 0 {
            let batch = left.min(AUDIT_DELETE_BATCH);
            let (read, removed) =
                transaction::with_transaction(&self.db, async |txn| -> Result<(u32, u64)> {
                    let ids: Vec<i64> = Entity::find()
                        .select_only()
                        .column(Column::Id)
                        .filter(Column::CreatedAt.lt(cutoff))
                        .order_by_asc(Column::CreatedAt)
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
