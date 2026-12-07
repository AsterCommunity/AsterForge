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

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;

use aster_forge_db::clock::{StoreClock, WaitBound};
use aster_forge_db::lock::{StampError, insert_locked};
use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec, Verified};
use aster_forge_db::transaction::InTransaction;
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_utils::idempotency_key::IdempotencyKey;
use aster_forge_utils::time::TimestampProblem;
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, EntityTrait, Iterable,
    QueryFilter, QuerySelect, Set, TryInsertResult,
};

pub(crate) mod digest;
pub(crate) mod entity;
mod entry;
mod export;
mod order;
mod query;

use digest::{REQUEST_DIGEST_BYTES, RequestFields, request_digest};
use entity::{ActiveModel, Column, Entity, KeyColumn};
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
    /// The store's clock, read to date an atomic batch ([`AuditLogStore::create_many_in`]), gives
    /// a time no backend stores ([`aster_forge_utils::time::stored_now`]: before the Unix epoch,
    /// after [`aster_forge_utils::time::LATEST_STORABLE`], or inside a leap second, a
    /// [`Clock`](aster_forge_utils::time::Clock) that breaks its contract). The chunk it would
    /// date wrote nothing.
    #[error("the audit log store clock read an unstorable time")]
    Clock(#[source] TimestampProblem),
    /// **A row was written**, then setting its `created_at` failed ([`StampError`]): the clock
    /// read after the insert is unusable (as for [`Self::Clock`]), or the update failed. Roll the
    /// product's transaction back; a row committed anyway keeps its placeholder time (the Unix
    /// epoch).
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

/// Product-neutral request to insert one audit log row. It carries no time: the store dates the
/// row from its own clock ([`AuditLogStore::create_in`], [`AuditLogStore::create_many_in`]), and
/// the writer dates a record when it accepts it ([`crate::AuditWriter::record`], which hands
/// back an [`AuditRecord`]).
///
/// A retry of a create is the same entry when it carries the same key and content. The store
/// compares a retry with the stored row through a digest of the content: every field. A retry,
/// however much later, returns [`AuditLogCreateOutcome::AlreadyPresent`] with the stored row,
/// which keeps the first attempt's timestamp. A different content under the same key fails
/// with [`AuditLogStoreError::IdempotencyConflict`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditLogCreate {
    /// Identifies this entry across retries: a create whose key is already stored returns that
    /// row instead of recording the action again. Mint it once per audited event, before the
    /// first attempt, and reuse it for every retry of that event: an id the product already
    /// keeps for the event, or a UUID generated with the event and kept with it. Never a fresh
    /// value per attempt. `<action>:<request id>` is a valid key only when the request records
    /// at most one entry per action, and it covers only retries inside that request (a client's
    /// retry is a new request with a new id). Keys starting with `legacy:` are taken by imported
    /// legacy rows.
    pub idempotency_key: IdempotencyKey,
    /// Actor user id. System events use `0`.
    pub user_id: i64,
    /// Stable action wire value.
    pub action: String,
    /// Target entity type.
    pub entity_type: String,
    /// Optional target entity id.
    pub entity_id: Option<i64>,
    /// Optional target entity display name.
    pub entity_name: Option<String>,
    /// Optional product-owned JSON detail payload.
    pub details: Option<String>,
    /// Optional client IP.
    pub ip_address: Option<String>,
    /// Optional user-agent.
    pub user_agent: Option<String>,
}

impl AuditLogCreate {
    /// Validates deterministic field constraints without allocating models or performing I/O.
    ///
    /// # Errors
    /// [`AuditLogStoreError::InvalidEntry`] naming the first field, in declaration order, that
    /// violates the shared schema contract.
    pub fn validate(&self) -> Result<()> {
        validate_create(self)
            .map_err(|(field, problem)| AuditLogStoreError::invalid(field, problem))
    }

    /// The first field that violates the shared schema contract, and why.
    pub(crate) fn invalid_field(&self) -> Option<(AuditLogField, AuditLogFieldProblem)> {
        validate_create(self).err()
    }

    /// The request as every backend stores it, validated, dated `created_at`.
    fn into_stored(self, created_at: DateTime<Utc>) -> Result<StoredAuditLog> {
        self.validate()?;
        Ok(StoredAuditLog::new(self, created_at))
    }
}

/// An audit entry [`crate::AuditWriter::record`] accepted, dated with the store's clock when it
/// was accepted: what [`crate::AuditWriter::unconfirmed`] hands back and
/// [`AuditLogStore::create_many`] replays, so a replay, however much later, stores the time the
/// event was recorded. Only the writer makes one: a product cannot date a record itself.
///
/// ```compile_fail,E0451
/// fn backdated(request: aster_forge_audit::AuditLogCreate) -> aster_forge_audit::AuditRecord {
///     aster_forge_audit::AuditRecord { request, created_at: chrono::DateTime::UNIX_EPOCH }
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRecord {
    request: AuditLogCreate,
    created_at: DateTime<Utc>,
}

impl AuditRecord {
    /// A record accepted at `created_at`, a reading of the store's clock (stored form).
    pub(crate) const fn accepted(request: AuditLogCreate, created_at: DateTime<Utc>) -> Self {
        Self {
            request,
            created_at,
        }
    }

    /// The request the writer accepted.
    #[must_use]
    pub const fn request(&self) -> &AuditLogCreate {
        &self.request
    }

    /// When the writer accepted it, from the store's clock: the row's `created_at`.
    #[must_use]
    pub const fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    fn into_stored(self) -> Result<StoredAuditLog> {
        self.request.into_stored(self.created_at)
    }
}

/// An [`AuditLogCreate`] that passed validation and holds the values the row will hold, so the
/// entry built from it equals a later read of the row on every backend, and its request digest.
#[derive(Clone)]
struct StoredAuditLog {
    request: AuditLogCreate,
    created_at: DateTime<Utc>,
    digest: [u8; REQUEST_DIGEST_BYTES],
}

impl StoredAuditLog {
    fn new(request: AuditLogCreate, created_at: DateTime<Utc>) -> Self {
        let digest = request_digest(&RequestFields {
            user_id: request.user_id,
            action: &request.action,
            entity_type: &request.entity_type,
            entity_id: request.entity_id,
            entity_name: request.entity_name.as_deref(),
            details: request.details.as_deref(),
            ip_address: request.ip_address.as_deref(),
            user_agent: request.user_agent.as_deref(),
        });
        Self {
            request,
            created_at,
            digest,
        }
    }

    fn into_active_model(self) -> ActiveModel {
        let Self {
            request,
            created_at,
            digest,
        } = self;
        ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
            idempotency_key: Set(KeyColumn(request.idempotency_key)),
            request_digest: Set(digest.to_vec()),
            user_id: Set(request.user_id),
            action: Set(request.action),
            entity_type: Set(request.entity_type),
            entity_id: Set(request.entity_id),
            entity_name: Set(request.entity_name),
            details: Set(request.details),
            ip_address: Set(request.ip_address),
            user_agent: Set(request.user_agent),
            created_at: Set(created_at),
        }
    }

    /// The row this request became under the id the insert reported.
    fn into_entry(self, id: i64) -> AuditLogEntry {
        let Self {
            request,
            created_at,
            ..
        } = self;
        AuditLogEntry {
            id,
            idempotency_key: request.idempotency_key,
            user_id: request.user_id,
            action: request.action,
            entity_type: request.entity_type,
            entity_id: request.entity_id,
            entity_name: request.entity_name,
            details: request.details,
            ip_address: request.ip_address,
            user_agent: request.user_agent,
            created_at,
        }
    }
}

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
    /// - **Key taken:** the stored row is read (a locking read, so the transaction sees the latest
    ///   committed row) and its request digest compared with this request's. Equal is
    ///   [`AuditLogCreateOutcome::AlreadyPresent`] with the stored row; different is
    ///   [`AuditLogStoreError::IdempotencyConflict`]. Nothing is written either way.
    ///
    /// A retryable error comes from one of two statements, and the create wrote nothing: the
    /// insert itself (lock timeout, deadlock), or, only after the insert found the key taken, the
    /// read of the stored row (a lock timeout, or a serialization failure when the row was deleted
    /// between the insert and the read, for example by [`Self::delete_before`] purging it
    /// concurrently). A create whose insert stored the row never reads it back. Retrying after a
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
    /// after a conflict fails. A row whose key the insert found taken but the read then could
    /// not find (deleted in between) is a retryable `Database` error classified as a
    /// serialization failure.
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
    /// transaction: one multi-row `INSERT` skips every key already taken (the same conflict
    /// clause as [`Self::create_in`]), and one locking read fetches the digest stored under every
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
    /// first invalid record, [`AuditLogStoreError::IdempotencyConflict`] as above, or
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

    /// Deletes rows created before the supplied cutoff and returns how many were deleted.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn delete_before(&self, before: DateTime<Utc>) -> Result<u64> {
        let result = Entity::delete_many()
            .filter(Column::CreatedAt.lt(before))
            .exec(&self.db)
            .await
            .map_err(database)?;
        Ok(result.rows_affected)
    }
}

/// The time an inserted row holds until [`Inserted::stamp`](aster_forge_db::lock::Inserted::stamp)
/// sets it in the same transaction: the Unix epoch, so a row committed without its stamp is
/// visibly misdated.
const UNSTAMPED: DateTime<Utc> = DateTime::UNIX_EPOCH;

/// One insert that writes nothing when the key is taken ([`insert_locked`]), then, for a row it
/// wrote, the clock read under the row's lock and `created_at` set to the reading in one `UPDATE`
/// (D1, #286); when the key was taken, the stored row if it came from the same request. The
/// entry is built from the request, the reported id and the stamped time: `ActiveModel::insert`
/// would read the row back on backends without `RETURNING` (`MySQL`, and `SQLite` unless
/// sea-orm's `sqlite-use-returning-for-3_35` happens to be unified in), an extra statement whose
/// failure would report a stored row as failed.
async fn create_row(
    txn: &impl InTransaction,
    request: AuditLogCreate,
    clock: &StoreClock,
) -> Result<AuditLogCreateOutcome> {
    let stored = request.into_stored(UNSTAMPED)?;
    let Some(inserted) = insert_locked(txn, stored.clone().into_active_model())
        .await
        .map_err(database)?
    else {
        return already_present(txn, stored).await;
    };
    // Test hook: the row is written in `txn` with its placeholder time; the clock is not read
    // yet.
    aster_forge_db::pause_point!("audit_log_create.after_insert");
    let id = *inserted.key();
    let [created_at] = inserted
        .stamp(clock, [(Column::CreatedAt, TimeDelta::zero())])
        .await
        .map_err(AuditLogStoreError::AfterInsert)?;
    Ok(AuditLogCreateOutcome::Created(
        StoredAuditLog {
            created_at,
            ..stored
        }
        .into_entry(id),
    ))
}

/// The stored row holding `stored`'s key, if it was created from the same request. Runs only
/// after an insert that wrote nothing, so any failure here leaves nothing written.
async fn already_present<C>(db: &C, stored: StoredAuditLog) -> Result<AuditLogCreateOutcome>
where
    C: ConnectionTrait,
{
    // A locking read: inside a `MySQL` repeatable-read transaction a plain read would use the
    // transaction's snapshot, which may predate the row that took the key. (`SQLite` has one
    // writer and no row locks; sea-query renders no lock clause there.)
    let existing = Entity::find()
        .filter(Column::IdempotencyKey.eq(stored.request.idempotency_key.as_str()))
        .lock_shared()
        .one(db)
        .await
        .map_err(database)?
        .ok_or_else(key_disappeared)?;
    if existing.request_digest.as_slice() != stored.digest.as_slice() {
        return Err(AuditLogStoreError::IdempotencyConflict);
    }
    Ok(AuditLogCreateOutcome::AlreadyPresent(AuditLogEntry::from(
        existing,
    )))
}

/// The key was taken when the insert ran and is free now: the row was deleted in between. A
/// retry inserts it.
fn key_disappeared() -> AuditLogStoreError {
    AuditLogStoreError::Database(DbError::Inferred {
        kind: DatabaseErrorKind::SerializationFailure,
        what: "the audit log row holding the idempotency key disappeared",
    })
}

/// A validated batch: one entry per distinct key, in the order of each key's first request.
struct StoredBatch {
    entries: Vec<StoredAuditLog>,
}

impl StoredBatch {
    /// Folds validated entries repeating a key: the same content is one entry (the first one's
    /// time is kept), a different content is a conflict. Nothing touches the database.
    fn new(stored: impl IntoIterator<Item = Result<StoredAuditLog>>) -> Result<Self> {
        let stored = stored.into_iter();
        let mut entries: Vec<StoredAuditLog> = Vec::with_capacity(stored.size_hint().0);
        let mut digests = HashMap::with_capacity(stored.size_hint().0);
        for entry in stored {
            let entry = entry?;
            match digests.get(entry.request.idempotency_key.as_str()) {
                Some(digest) if digest == &entry.digest => {}
                Some(_) => return Err(AuditLogStoreError::IdempotencyConflict),
                None => {
                    digests.insert(
                        entry.request.idempotency_key.as_str().to_owned(),
                        entry.digest,
                    );
                    entries.push(entry);
                }
            }
        }
        Ok(Self { entries })
    }

    /// A replay: each record dated with the time the writer accepted it.
    fn of_records(records: &[AuditRecord]) -> Result<Self> {
        Self::new(records.iter().cloned().map(AuditRecord::into_stored))
    }

    /// An atomic batch: every request validated, dated later chunk by chunk.
    fn of_requests(requests: Vec<AuditLogCreate>) -> Result<Self> {
        Self::new(
            requests
                .into_iter()
                .map(|request| request.into_stored(UNSTAMPED)),
        )
    }

    fn outcome(&self) -> AuditLogBatchOutcome {
        AuditLogBatchOutcome {
            // A `usize` always fits a `u64` on the platforms Forge supports; saturate regardless.
            entries: u64::try_from(self.entries.len()).unwrap_or(u64::MAX),
        }
    }

    /// The entries split into statements `backend` accepts: each chunk's multi-row insert binds
    /// one value per column and row, and its read-back one value per key, both within
    /// [`aster_forge_db::bind_limit`].
    fn into_chunks(self, backend: DatabaseBackend) -> Vec<Vec<StoredAuditLog>> {
        // Every column but `id` is bound per row; counting them all stays on the safe side.
        let columns = NonZeroUsize::new(Column::iter().count()).unwrap_or(NonZeroUsize::MIN);
        let rows = aster_forge_db::bind_limit::items_per_statement(backend, columns).get();
        let mut chunks = Vec::with_capacity(self.entries.len().div_ceil(rows));
        let mut chunk = Vec::with_capacity(rows.min(self.entries.len()));
        for entry in self.entries {
            if chunk.len() == rows {
                chunks.push(std::mem::take(&mut chunk));
            }
            chunk.push(entry);
        }
        if !chunk.is_empty() {
            chunks.push(chunk);
        }
        chunks
    }
}

/// How a chunk's rows are dated: each with its record's own time (a replay), or all with one
/// reading of the store's clock taken right before the chunk's insert (an atomic batch).
#[derive(Clone, Copy)]
enum Dating<'c> {
    Recorded,
    Clock(&'c StoreClock),
}

/// Validates `records`, then inserts and checks them in one transaction on the store's
/// connection, in as many statements as the backend's bind-parameter limit needs: all of them or
/// none. The writer stores each of its chunks this way.
pub(crate) async fn create_rows(
    db: &DatabaseConnection,
    records: &[AuditRecord],
) -> Result<AuditLogBatchOutcome> {
    let batch = StoredBatch::of_records(records)?;
    let outcome = batch.outcome();
    if batch.entries.is_empty() {
        return Ok(outcome);
    }
    let inserted = aster_forge_db::transaction::with_transaction(db, async move |txn| {
        store_chunks(txn, batch, Dating::Recorded).await
    })
    .await?;
    log_stored(outcome, inserted);
    Ok(outcome)
}

/// An atomic batch in the product's transaction: the chunks run directly in it, since a lent
/// transaction can't begin a savepoint.
async fn create_rows_in(
    txn: &impl InTransaction,
    requests: Vec<AuditLogCreate>,
    clock: &StoreClock,
) -> Result<AuditLogBatchOutcome> {
    let batch = StoredBatch::of_requests(requests)?;
    let outcome = batch.outcome();
    let inserted = store_chunks(txn, batch, Dating::Clock(clock)).await?;
    log_stored(outcome, inserted);
    Ok(outcome)
}

/// Every chunk of `batch` within the backend's bind-parameter limit, on `txn`. Returns how many
/// rows the inserts wrote, where the backend tells ([`store_chunk`]).
async fn store_chunks<C>(txn: &C, batch: StoredBatch, dating: Dating<'_>) -> Result<Option<u64>>
where
    C: ConnectionTrait,
{
    let mut inserted = Some(0_u64);
    for chunk in batch.into_chunks(txn.get_database_backend()) {
        let written = store_chunk(txn, chunk, dating).await?;
        inserted = inserted
            .zip(written)
            .map(|(sum, rows)| sum.saturating_add(rows));
    }
    Ok(inserted)
}

/// A stored batch, at DEBUG: its distinct entries and how many of them an earlier attempt had
/// already stored, where the backend tells (`MySQL` does not). Never a record value or a key.
fn log_stored(outcome: AuditLogBatchOutcome, inserted: Option<u64>) {
    let already_present = inserted.map(|inserted| outcome.entries.saturating_sub(inserted));
    aster_forge_logging::debug!(
        entries = outcome.entries,
        already_present,
        "audit log batch stored"
    );
}

/// Validates `records`, then stores them chunk by chunk, each chunk in its own transaction on
/// `db`, so a failure keeps every chunk committed before it.
async fn create_rows_in_chunks(
    db: &DatabaseConnection,
    records: Vec<AuditRecord>,
) -> std::result::Result<AuditLogBatchOutcome, AuditLogBatchError> {
    let batch = match StoredBatch::of_records(&records) {
        Ok(batch) => batch,
        Err(error) => {
            return Err(AuditLogBatchError {
                error,
                unconfirmed: records,
            });
        }
    };
    let outcome = batch.outcome();
    let mut confirmed = HashSet::new();
    let mut inserted = Some(0_u64);
    for chunk in batch.into_chunks(db.get_database_backend()) {
        let keys: Vec<String> = chunk
            .iter()
            .map(|entry| entry.request.idempotency_key.as_str().to_owned())
            .collect();
        let stored = aster_forge_db::transaction::with_transaction(db, async move |txn| {
            store_chunk(txn, chunk, Dating::Recorded).await
        })
        .await;
        match stored {
            Ok(written) => {
                inserted = inserted
                    .zip(written)
                    .map(|(sum, rows)| sum.saturating_add(rows));
            }
            Err(error) => {
                let unconfirmed = records
                    .into_iter()
                    .filter(|record| !confirmed.contains(record.request.idempotency_key.as_str()))
                    .collect();
                return Err(AuditLogBatchError { error, unconfirmed });
            }
        }
        confirmed.extend(keys);
    }
    log_stored(outcome, inserted);
    Ok(outcome)
}

/// One multi-row `INSERT ... ON CONFLICT DO NOTHING`, then one locking read of the digest stored
/// under every key of the chunk, each compared with its request's. Returns how many rows the
/// insert wrote, or `None` on `MySQL`, whose count includes skipped duplicates.
async fn store_chunk<C>(
    txn: &C,
    chunk: Vec<StoredAuditLog>,
    dating: Dating<'_>,
) -> Result<Option<u64>>
where
    C: ConnectionTrait,
{
    // An atomic batch reads the clock once, before the insert, rather than stamping each row
    // after it as `create_row` does: telling which rows a multi-row insert wrote takes
    // `RETURNING`, which `MySQL` lacks. The reading can precede the insert by the wait for
    // another transaction inserting one of the same keys; `created_at` has no expiry semantics,
    // so that only moves the recorded time.
    let created_at = match dating {
        Dating::Recorded => None,
        Dating::Clock(clock) => Some(
            clock
                .now_unlocked(WaitBound::RowLocksOf(
                    "transactions inserting the same audit log keys",
                ))
                .map_err(AuditLogStoreError::Clock)?,
        ),
    };
    let mut digests = HashMap::with_capacity(chunk.len());
    let mut models = Vec::with_capacity(chunk.len());
    for entry in chunk {
        digests.insert(
            entry.request.idempotency_key.as_str().to_owned(),
            entry.digest,
        );
        let entry = match created_at {
            Some(created_at) => StoredAuditLog {
                created_at,
                ..entry
            },
            None => entry,
        };
        models.push(entry.into_active_model());
    }
    // How many rows the insert wrote only feeds the log: `MySQL`'s driver counts a skipped
    // duplicate as an affected row, so it says nothing there. The read below is what proves
    // every key holds its request.
    let written = Entity::insert_many(models)
        .on_conflict_do_nothing_on([Column::IdempotencyKey])
        .exec_without_returning(txn)
        .await
        .map_err(database)?;
    let written = match written {
        TryInsertResult::Inserted(rows) => rows,
        // Every row of the chunk was a conflict, or there was no row to insert.
        TryInsertResult::Conflicted | TryInsertResult::Empty => 0,
    };
    let inserted = (txn.get_database_backend() != DatabaseBackend::MySql).then_some(written);
    // A locking read, as in `already_present`: the latest committed rows, not a snapshot.
    let stored: Vec<(String, Vec<u8>)> = Entity::find()
        .select_only()
        .column(Column::IdempotencyKey)
        .column(Column::RequestDigest)
        .filter(Column::IdempotencyKey.is_in(digests.keys().map(String::as_str)))
        .lock_shared()
        .into_tuple()
        .all(txn)
        .await
        .map_err(database)?;
    let mut found = 0_usize;
    for (key, digest) in stored {
        // The key column is unique, so each key comes back at most once.
        let Some(expected) = digests.get(&key) else {
            continue;
        };
        if digest.as_slice() != expected.as_slice() {
            return Err(AuditLogStoreError::IdempotencyConflict);
        }
        found += 1;
    }
    if found != digests.len() {
        return Err(key_disappeared());
    }
    Ok(inserted)
}

/// A driver error, classified by `DbError`.
fn database(error: sea_orm::DbErr) -> AuditLogStoreError {
    AuditLogStoreError::Database(DbError::from(error))
}

/// A field the shared schema refuses, and why.
type Invalid = (AuditLogField, AuditLogFieldProblem);

fn validate_create(request: &AuditLogCreate) -> std::result::Result<(), Invalid> {
    if request.user_id < 0 {
        return Err((AuditLogField::UserId, AuditLogFieldProblem::Negative));
    }
    validate_non_empty(AuditLogField::Action, &request.action)?;
    validate_text(
        AuditLogField::Action,
        &request.action,
        AUDIT_LOG_ACTION_MAX_BYTES,
    )?;
    validate_non_empty(AuditLogField::EntityType, &request.entity_type)?;
    validate_text(
        AuditLogField::EntityType,
        &request.entity_type,
        AUDIT_LOG_ENTITY_TYPE_MAX_BYTES,
    )?;
    if let Some(value) = &request.entity_name {
        validate_text(
            AuditLogField::EntityName,
            value,
            AUDIT_LOG_ENTITY_NAME_MAX_BYTES,
        )?;
    }
    if let Some(value) = &request.details {
        validate_text(AuditLogField::Details, value, AUDIT_LOG_DETAILS_MAX_BYTES)?;
    }
    if let Some(value) = &request.ip_address {
        validate_text(
            AuditLogField::IpAddress,
            value,
            AUDIT_LOG_IP_ADDRESS_MAX_BYTES,
        )?;
    }
    if let Some(value) = &request.user_agent {
        validate_text(
            AuditLogField::UserAgent,
            value,
            AUDIT_LOG_USER_AGENT_MAX_BYTES,
        )?;
    }
    Ok(())
}

fn validate_non_empty(field: AuditLogField, value: &str) -> std::result::Result<(), Invalid> {
    if value.trim().is_empty() {
        return Err((field, AuditLogFieldProblem::Empty));
    }
    Ok(())
}

/// Every stored string: no NUL (the same rule on every backend, since `PostgreSQL` refuses it in
/// text), and at most `max_bytes`.
fn validate_text(
    field: AuditLogField,
    value: &str,
    max_bytes: usize,
) -> std::result::Result<(), Invalid> {
    if value.contains('\0') {
        return Err((field, AuditLogFieldProblem::ContainsNul));
    }
    if value.len() > max_bytes {
        return Err((field, AuditLogFieldProblem::TooLong { max_bytes }));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
