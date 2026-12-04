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

use aster_forge_api::CursorSlice;
use aster_forge_db::schema::{ForgeStore, ReverseDns, TableSpec, Verified};
use aster_forge_db::transaction::InTransaction;
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_utils::idempotency_key::IdempotencyKey;
use chrono::{DateTime, SubsecRound, Utc};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseBackend, DatabaseConnection, EntityTrait,
    ExprTrait, Iterable, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set,
    TryInsertResult, sea_query::Expr,
};

pub(crate) mod digest;
pub(crate) mod entity;

use digest::{REQUEST_DIGEST_BYTES, RequestFields, request_digest};
use entity::{ActiveModel, Column, Entity, KeyColumn, Model};

/// The audit domain: the name of its migration set, the prefix of its migration entries
/// (`com.astercosm.forge.audit/<entry>`) and [`AuditLogStore`]'s `ForgeStore::DOMAIN`.
pub const DOMAIN: ReverseDns = ReverseDns::new("com.astercosm.forge.audit");

const AUDIT_LOG_ACTION_MAX_BYTES: usize = 64;
const AUDIT_LOG_ENTITY_TYPE_MAX_BYTES: usize = 64;
const AUDIT_LOG_ENTITY_NAME_MAX_BYTES: usize = 255;
/// `MySQL`'s `TEXT` holds 65,535 bytes. The limit applies on every backend, so all three accept
/// the same records and `MySQL` never truncates one.
const AUDIT_LOG_DETAILS_MAX_BYTES: usize = 65_535;
/// The earliest `created_at` every backend stores, in microseconds since the epoch:
/// 1000-01-01T00:00:00Z, where `MySQL`'s `datetime(6)` starts.
const AUDIT_LOG_CREATED_AT_MIN_MICROS: i64 = -30_610_224_000_000_000;
/// The latest `created_at` every backend stores, in microseconds since the epoch:
/// 9999-12-31T23:59:59.999999Z, where `MySQL`'s `datetime(6)` ends.
const AUDIT_LOG_CREATED_AT_MAX_MICROS: i64 = 253_402_300_799_999_999;
/// The finest `created_at` precision every backend stores: microseconds (`MySQL`'s
/// `datetime(6)`, `PostgreSQL`'s `timestamptz`). `SQLite` would keep nanoseconds, so the store
/// truncates to this on every backend and all three hold, and return, the same value.
const AUDIT_LOG_CREATED_AT_SUBSEC_DIGITS: u16 = 6;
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
    /// The creation timestamp.
    CreatedAt,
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
            Self::CreatedAt => "audit log created at",
        })
    }
}

/// Why an [`AuditLogField`] was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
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
    /// The timestamp lies outside 1000-01-01 to 9999-12-31 (UTC), the range every backend
    /// stores.
    OutOfRange,
}

impl std::fmt::Display for AuditLogFieldProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => formatter.write_str("must not be empty"),
            Self::TooLong { max_bytes } => write!(formatter, "must be at most {max_bytes} bytes"),
            Self::Negative => formatter.write_str("must be non-negative"),
            Self::ContainsNul => formatter.write_str("must not contain NUL characters"),
            Self::OutOfRange => {
                formatter.write_str("must lie between 1000-01-01 and 9999-12-31 (UTC)")
            }
        }
    }
}

/// Errors returned by [`AuditLogStore`] and the [`crate::AuditWriter`] built on it.
///
/// `Display` never shows record values, keys or driver text: [`Self::InvalidEntry`] names the
/// field and the rule, [`Self::IdempotencyConflict`] names no key, and [`Self::Database`] keeps
/// the driver error as its `source()`.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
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

/// One stored audit log row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditLogEntry {
    /// Stable row id.
    pub id: i64,
    /// The idempotency key the row was created with (`legacy:<id>` for an imported legacy row).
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
    /// Row creation timestamp.
    pub created_at: DateTime<Utc>,
}

impl From<Model> for AuditLogEntry {
    fn from(model: Model) -> Self {
        Self {
            id: model.id,
            idempotency_key: model.idempotency_key.0,
            user_id: model.user_id,
            action: model.action,
            entity_type: model.entity_type,
            entity_id: model.entity_id,
            entity_name: model.entity_name,
            details: model.details,
            ip_address: model.ip_address,
            user_agent: model.user_agent,
            created_at: model.created_at,
        }
    }
}

/// What [`AuditLogStore::create`] and [`AuditLogStore::create_in`] did with a request.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "an outcome tells whether this call recorded the entry"]
pub enum AuditLogCreateOutcome {
    /// The request stored a new row; the entry is that row.
    Created(AuditLogEntry),
    /// A row with the request's idempotency key was already stored, created from the same
    /// request: an earlier attempt recorded it (its response may have been lost). Nothing was
    /// written. The entry is the stored row, with the first attempt's `created_at`.
    AlreadyPresent(AuditLogEntry),
}

impl AuditLogCreateOutcome {
    /// The row, created now or earlier.
    #[must_use]
    pub fn entry(&self) -> &AuditLogEntry {
        match self {
            Self::Created(entry) | Self::AlreadyPresent(entry) => entry,
        }
    }

    /// The row, created now or earlier.
    #[must_use]
    pub fn into_entry(self) -> AuditLogEntry {
        match self {
            Self::Created(entry) | Self::AlreadyPresent(entry) => entry,
        }
    }
}

/// What [`AuditLogStore::create_many`] and [`AuditLogStore::create_many_in`] stored.
///
/// It does not split the entries into created now and stored earlier: one multi-row insert
/// cannot report that on `MySQL`, whose driver counts a skipped duplicate like an inserted row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct AuditLogBatchOutcome {
    /// The distinct entries of the batch (requests repeating a key with the same content count
    /// once), every one of them now stored: created by this call or by an earlier one.
    pub entries: u64,
}

/// Why [`AuditLogStore::create_many`] stopped, and the requests it did not confirm.
///
/// The batch is stored in chunks of at most the backend's bind-parameter limit, each in its own
/// transaction: every chunk committed before the failure stays stored. `unconfirmed` holds every
/// request of the batch whose entry is not among them, in request order (all of them when the
/// batch was refused before any write, for an invalid request or a key repeated with different
/// content). It may include entries of the failed chunk that are stored after all, when the
/// failure left the commit outcome unknown: writing the unconfirmed requests again is safe, since
/// each carries its idempotency key.
///
/// `Display` and `Debug` show no record values, keys or driver text: `Display` the error's fixed
/// text and how many requests are unconfirmed, `Debug` the error's variant and classification
/// and the same count. The driver error stays reachable through `error`.
#[derive(thiserror::Error)]
#[error("an audit log batch stopped with {} requests unconfirmed", .unconfirmed.len())]
pub struct AuditLogBatchError {
    /// What stopped the batch.
    #[source]
    pub error: AuditLogStoreError,
    /// The requests whose entries are not confirmed stored, in request order.
    pub unconfirmed: Vec<AuditLogCreate>,
}

/// The same contract as `Display`: the error's variant and classification, never a record
/// value, a key or driver text (a driver error can quote the values of a row).
impl std::fmt::Debug for AuditLogBatchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AuditLogBatchError")
            .field("error", &ErrorClass(&self.error))
            .field("unconfirmed", &self.unconfirmed.len())
            .finish()
    }
}

/// An [`AuditLogStoreError`] shown without driver text.
struct ErrorClass<'a>(&'a AuditLogStoreError);

impl std::fmt::Debug for ErrorClass<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            AuditLogStoreError::InvalidEntry { field, problem } => formatter
                .debug_struct("InvalidEntry")
                .field("field", field)
                .field("problem", problem)
                .finish(),
            AuditLogStoreError::IdempotencyConflict => formatter.write_str("IdempotencyConflict"),
            AuditLogStoreError::Database(error) => formatter
                .debug_struct("Database")
                .field("kind", &error.database_error_kind())
                .field("retryable", &error.is_retryable())
                .field("commit_outcome_unknown", &error.commit_outcome_is_unknown())
                .finish_non_exhaustive(),
        }
    }
}

/// Product-neutral request to insert one audit log row.
///
/// A retry of a create is the same entry when it carries the same key and content. The store
/// compares a retry with the stored row through a digest of the content only: every field except
/// `created_at`. A retry rebuilt later, with a fresh `created_at`, returns
/// [`AuditLogCreateOutcome::AlreadyPresent`] with the stored row, which keeps the first attempt's
/// timestamp. A different content under the same key fails with
/// [`AuditLogStoreError::IdempotencyConflict`].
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
    /// Row creation timestamp. Stored at microsecond precision, the finest every backend keeps;
    /// finer digits are truncated, the same way on every backend.
    pub created_at: DateTime<Utc>,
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

    /// The request exactly as every backend stores it: validated, with `created_at` truncated to
    /// microseconds.
    fn into_stored(mut self) -> Result<StoredAuditLog> {
        self.validate()?;
        // Validated first: the range check keeps the truncation far from chrono's limits.
        self.created_at = self
            .created_at
            .trunc_subsecs(AUDIT_LOG_CREATED_AT_SUBSEC_DIGITS);
        Ok(StoredAuditLog::new(self))
    }
}

/// An [`AuditLogCreate`] that passed validation and holds the values the row will hold, so the
/// entry built from it equals a later read of the row on every backend, and its request digest.
#[derive(Clone)]
struct StoredAuditLog {
    request: AuditLogCreate,
    digest: [u8; REQUEST_DIGEST_BYTES],
}

impl StoredAuditLog {
    fn new(request: AuditLogCreate) -> Self {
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
        Self { request, digest }
    }

    fn into_active_model(self) -> ActiveModel {
        let Self { request, digest } = self;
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
            created_at: Set(request.created_at),
        }
    }

    /// The row this request became under the id the insert reported.
    fn into_entry(self, id: i64) -> AuditLogEntry {
        let Self { request, .. } = self;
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
            created_at: request.created_at,
        }
    }
}

/// Product-neutral cursor query for audit logs sorted by `(created_at, id)` descending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditLogQuery<'a> {
    /// Optional actor user id filter.
    pub user_id: Option<i64>,
    /// Optional action wire value filter.
    pub action: Option<&'a str>,
    /// Optional entity type wire value filter.
    pub entity_type: Option<&'a str>,
    /// Optional entity id filter.
    pub entity_id: Option<i64>,
    /// Optional inclusive lower created-at bound.
    pub after: Option<DateTime<Utc>>,
    /// Optional inclusive upper created-at bound.
    pub before: Option<DateTime<Utc>>,
    /// Requested page size. Clamped to `1..=200`.
    pub limit: u64,
    /// Cursor from the previous page, encoded as `(created_at, id)`.
    pub cursor: Option<(DateTime<Utc>, i64)>,
}

/// The audit log store, over the connection of the `ForgeReady` it was connected from. Build it
/// once at startup with `AuditLogStore::connect(&ready)` and clone it (clones share the pool).
///
/// Products record audit with one of two semantics (#272), each with one entry point (see the
/// crate docs' "which entry point"): best-effort through [`crate::AuditWriter`], the default,
/// which never rolls back the business; and atomic through [`Self::create_in`] /
/// [`Self::create_many_in`] in the product's transaction (`&impl InTransaction`), where an audit
/// failure rolls the business back. [`Self::create_many`] replays the writer's unconfirmed
/// records; [`Self::create`] and the reads run on the store's connection. There is no third
/// mode that writes on the caller's connection and swallows the error.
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
}

impl ForgeStore for AuditLogStore {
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

impl AuditLogStore {
    /// The verified connection, for the writer's transactions.
    pub(crate) const fn connection(&self) -> &DatabaseConnection {
        &self.db
    }

    /// Records one audit entry on the store's connection, once per idempotency key.
    ///
    /// One `INSERT` that does nothing when the key is taken (`ON CONFLICT DO NOTHING` on
    /// `PostgreSQL` and `SQLite`, `ON DUPLICATE KEY UPDATE id = id` on `MySQL`, never
    /// `INSERT IGNORE`, which would hide other errors):
    ///
    /// - **Inserted:** [`AuditLogCreateOutcome::Created`], built from the request and the id the
    ///   insert reported (`RETURNING id` where the backend supports it, the driver's last insert
    ///   id on `MySQL`), never read back, so no failure after the write can report a stored row
    ///   as failed.
    /// - **Key taken:** the stored row is read (a locking read, so a transaction sees the latest
    ///   committed row) and its request digest compared with this request's. Equal is
    ///   [`AuditLogCreateOutcome::AlreadyPresent`] with the stored row; different is
    ///   [`AuditLogStoreError::IdempotencyConflict`]. Nothing is written either way.
    ///
    /// A retryable error comes from one of two statements, and nothing was written either way:
    /// the insert itself (lock timeout, deadlock), or, only after the insert found the key taken,
    /// the read of the stored row (a lock timeout, or a serialization failure when the row was
    /// deleted between the insert and the read, for example by
    /// [`Self::delete_before`] purging it concurrently). A create whose insert stored the row
    /// never reads it back, so it never fails after the write. A lost response to the insert (a
    /// dropped connection) leaves its outcome unknown, as for any write, and the error is not
    /// classified retryable. Retrying the same request with the same key is safe all the same:
    /// it returns the row the lost attempt stored, or records the entry if that attempt stored
    /// nothing. The returned entry equals what a later read returns, on every backend
    /// (`created_at` at microsecond precision).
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
    /// and [`AuditLogStoreError::Database`] when the insert or the read after a conflict fails.
    /// A row whose key the insert found taken but the read then could not find (deleted in
    /// between) is a retryable `Database` error classified as a serialization failure.
    pub async fn create(&self, request: AuditLogCreate) -> Result<AuditLogCreateOutcome> {
        create_row(&self.db, request).await
    }

    /// [`Self::create`] in the product's transaction, so the entry commits or rolls back with the
    /// product's own writes: **atomic audit only** (#272), for changes that must not happen
    /// without their entry (a role or permission change, a forced purge). Any error, an
    /// [`AuditLogStoreError::IdempotencyConflict`] included, is meant to roll the product's
    /// transaction back: the operation must not count without its entry. Ordinary operations
    /// (logins, downloads) record best-effort through [`crate::AuditWriter`] after their own
    /// commit, which never rolls the business back; don't call this and swallow the error.
    /// Retrying after a failed statement belongs to the product's transaction retry, since the
    /// failure may have ended the transaction.
    ///
    /// # Errors
    ///
    /// As [`Self::create`].
    pub async fn create_in(
        &self,
        txn: &impl InTransaction,
        request: AuditLogCreate,
    ) -> Result<AuditLogCreateOutcome> {
        create_row(txn, request).await
    }

    /// Records a batch of audit entries on the store's connection, once per idempotency key, in
    /// chunks that each commit on their own: the call to replay records with, such as the
    /// writer's [`crate::AuditWriter::unconfirmed`] ones.
    ///
    /// Every request is validated and its digest computed before the database is touched. Two
    /// requests sharing a key are one entry when their content is the same (the first one's
    /// `created_at` is stored) and [`AuditLogStoreError::IdempotencyConflict`] when it differs;
    /// either refusal writes nothing. The entries are then split into chunks within the
    /// backend's bind-parameter limit ([`aster_forge_db::bind_limit`]), in request order. Each
    /// chunk is one transaction: one multi-row `INSERT` skips every key already taken (the same
    /// conflict clause as [`Self::create`]), and one locking read fetches the digest stored under
    /// every key of the chunk. Each must equal its request's, or the chunk rolls back with
    /// [`AuditLogStoreError::IdempotencyConflict`]: a conflict found in the table undoes only the
    /// failing chunk, unlike a key repeated inside the batch, which is refused before any write.
    /// A failed chunk stops the batch; the chunks before it stay committed, and the caller learns
    /// what is left from [`AuditLogBatchError::unconfirmed`]. An empty batch does nothing.
    ///
    /// A retry of a batch, or of its unconfirmed requests, after a failure or a lost response is
    /// safe: entries already stored are found, and only missing ones are created, as long as
    /// their rows still exist (an entry whose row retention removed is created again). Concurrent
    /// batches sharing keys can deadlock on `MySQL` (`InnoDB`'s duplicate-key locks); the error is
    /// a retryable `Database` error, and retrying is safe for the same reason.
    ///
    /// # Errors
    ///
    /// [`AuditLogBatchError`], whose `error` is [`AuditLogStoreError::InvalidEntry`] for the
    /// first invalid request, [`AuditLogStoreError::IdempotencyConflict`] as above, or
    /// [`AuditLogStoreError::Database`] when a statement or a commit fails (a key that
    /// disappeared between a chunk's insert and its read is a retryable serialization failure),
    /// and whose `unconfirmed` holds the requests to write again.
    pub async fn create_many(
        &self,
        requests: Vec<AuditLogCreate>,
    ) -> std::result::Result<AuditLogBatchOutcome, AuditLogBatchError> {
        create_rows_in_chunks(&self.db, requests).await
    }

    /// Records a batch in the product's transaction, so it commits or rolls back with the
    /// product's writes: the same checks and chunked statements as [`Self::create_many`], run
    /// directly in `txn`. **Atomic audit only** (#272), as [`Self::create_in`]: an audit failure
    /// rolls the business back; best-effort callers use [`crate::AuditWriter`].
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
    /// [`AuditLogStoreError`] as in [`Self::create_many`].
    pub async fn create_many_in(
        &self,
        txn: &impl InTransaction,
        requests: Vec<AuditLogCreate>,
    ) -> Result<AuditLogBatchOutcome> {
        create_rows_in(txn, &requests).await
    }

    /// Counts rows created in `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn count_created_between(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<u64> {
        Entity::find()
            .filter(Column::CreatedAt.gte(start))
            .filter(Column::CreatedAt.lt(end))
            .count(&self.db)
            .await
            .map_err(database)
    }

    /// Counts rows for any of the supplied action wire values in `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn count_created_between_with_actions(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        actions: &[&str],
    ) -> Result<u64> {
        if actions.is_empty() {
            return Ok(0);
        }
        Entity::find()
            .filter(Column::CreatedAt.gte(start))
            .filter(Column::CreatedAt.lt(end))
            .filter(Column::Action.is_in(actions.iter().copied()))
            .count(&self.db)
            .await
            .map_err(database)
    }

    /// Counts distinct positive user ids for any supplied action wire value in `[start, end)`.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn count_distinct_users_created_between_with_actions(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        actions: &[&str],
    ) -> Result<u64> {
        if actions.is_empty() {
            return Ok(0);
        }
        let count = Entity::find()
            .select_only()
            .column_as(
                Expr::col(Column::UserId).count_distinct(),
                "distinct_user_count",
            )
            .filter(Column::CreatedAt.gte(start))
            .filter(Column::CreatedAt.lt(end))
            .filter(Column::Action.is_in(actions.iter().copied()))
            .filter(Column::UserId.gt(0))
            .into_tuple::<i64>()
            .one(&self.db)
            .await
            .map_err(database)?
            .unwrap_or(0);

        // `COUNT(DISTINCT ..)` is never negative.
        Ok(u64::try_from(count).unwrap_or(0))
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

    /// Finds audit logs with shared cursor filtering, newest first.
    ///
    /// The total and the page are read in one read-only snapshot
    /// (`aster_forge_db::transaction::with_read_snapshot`), so they describe the same committed
    /// state: a row written concurrently is in both or in neither.
    ///
    /// # Errors
    ///
    /// Returns an error when the database operation fails.
    pub async fn find_with_filters_cursor(
        &self,
        query: AuditLogQuery<'_>,
    ) -> Result<CursorSlice<AuditLogEntry>> {
        let mut statement = Entity::find();
        let limit = query.limit.clamp(1, 200);

        if let Some(user_id) = query.user_id {
            statement = statement.filter(Column::UserId.eq(user_id));
        }
        if let Some(action) = query.action {
            statement = statement.filter(Column::Action.eq(action));
        }
        if let Some(entity_type) = query.entity_type {
            statement = statement.filter(Column::EntityType.eq(entity_type));
        }
        if let Some(entity_id) = query.entity_id {
            statement = statement.filter(Column::EntityId.eq(entity_id));
        }
        if let Some(after) = query.after {
            statement = statement.filter(Column::CreatedAt.gte(after));
        }
        if let Some(before) = query.before {
            statement = statement.filter(Column::CreatedAt.lte(before));
        }
        let count = statement.clone();
        if let Some((created_at, id)) = query.cursor {
            statement = statement.filter(
                Condition::any().add(Column::CreatedAt.lt(created_at)).add(
                    Condition::all()
                        .add(Column::CreatedAt.eq(created_at))
                        .add(Column::Id.lt(id)),
                ),
            );
        }
        let page = statement
            .order_by_desc(Column::CreatedAt)
            .order_by_desc(Column::Id)
            .limit(limit.saturating_add(1));

        aster_forge_db::transaction::with_read_snapshot(&self.db, async |snapshot| {
            let total = count.count(snapshot).await.map_err(database)?;
            // Test hook: a write committed here must not reach the page read below.
            aster_forge_db::pause_point!("audit_log_cursor.after_count");
            let items = page
                .all(snapshot)
                .await
                .map_err(database)?
                .into_iter()
                .map(AuditLogEntry::from)
                .collect();
            Ok(CursorSlice::from_overfetch(items, total, limit))
        })
        .await
    }
}

/// One `INSERT ... ON CONFLICT DO NOTHING`, and the entry built from what it stored or, when the
/// key was taken, the stored row if it came from the same request. `ActiveModel::insert` would
/// read the row back on backends without `RETURNING` (`MySQL`, and `SQLite` unless sea-orm's
/// `sqlite-use-returning-for-3_35` happens to be unified in): a failure of that read after an
/// autocommitted insert reported a stored row as a retryable error, and the retry stored it twice.
async fn create_row<C>(db: &C, request: AuditLogCreate) -> Result<AuditLogCreateOutcome>
where
    C: ConnectionTrait,
{
    let stored = request.into_stored()?;
    // On `MySQL` sea-orm renders `ON DUPLICATE KEY UPDATE id = id` (the primary key, a no-op
    // update) and reports the no-op as a conflict: `last_insert_id` is 0 when no row was inserted.
    let inserted = Entity::insert(stored.clone().into_active_model())
        .on_conflict_do_nothing_on([Column::IdempotencyKey])
        .exec(db)
        .await
        .map_err(database)?;
    match inserted {
        TryInsertResult::Inserted(result) => {
            // Test hook: the row is written (committed, outside a transaction). Nothing after
            // this point may touch the database, or its failure would report a stored row as
            // failed.
            aster_forge_db::pause_point!("audit_log_create.after_insert");
            Ok(AuditLogCreateOutcome::Created(
                stored.into_entry(result.last_insert_id),
            ))
        }
        // `Empty` means no statement ran, which a single row never produces; reading by the key
        // is correct for it too.
        TryInsertResult::Conflicted | TryInsertResult::Empty => already_present(db, stored).await,
    }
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
    AuditLogStoreError::Database(DbError::database_operation_classified(
        "the audit log row holding the idempotency key disappeared",
        DatabaseErrorKind::SerializationFailure,
    ))
}

/// A validated batch: one entry per distinct key, in the order of each key's first request.
struct StoredBatch {
    entries: Vec<StoredAuditLog>,
}

impl StoredBatch {
    /// Validates every request and folds requests repeating a key: the same content is one
    /// entry, a different content is a conflict. Nothing touches the database.
    fn new(requests: &[AuditLogCreate]) -> Result<Self> {
        let mut entries: Vec<StoredAuditLog> = Vec::with_capacity(requests.len());
        let mut digests = HashMap::with_capacity(requests.len());
        for request in requests {
            let stored = request.clone().into_stored()?;
            match digests.get(stored.request.idempotency_key.as_str()) {
                Some(digest) if digest == &stored.digest => {}
                Some(_) => return Err(AuditLogStoreError::IdempotencyConflict),
                None => {
                    digests.insert(
                        stored.request.idempotency_key.as_str().to_owned(),
                        stored.digest,
                    );
                    entries.push(stored);
                }
            }
        }
        Ok(Self { entries })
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

/// Validates `requests`, then inserts and checks them in one transaction on the store's
/// connection, in as many statements as the backend's bind-parameter limit needs: all of them or
/// none. The writer stores each of its chunks this way.
pub(crate) async fn create_rows(
    db: &DatabaseConnection,
    requests: &[AuditLogCreate],
) -> Result<AuditLogBatchOutcome> {
    let batch = StoredBatch::new(requests)?;
    let outcome = batch.outcome();
    if batch.entries.is_empty() {
        return Ok(outcome);
    }
    aster_forge_db::transaction::with_transaction(db, async move |txn| {
        store_chunks(txn, batch).await
    })
    .await?;
    Ok(outcome)
}

/// [`create_rows`] in the product's transaction: the chunks run directly in it, since a lent
/// transaction can't begin a savepoint.
async fn create_rows_in(
    txn: &impl InTransaction,
    requests: &[AuditLogCreate],
) -> Result<AuditLogBatchOutcome> {
    let batch = StoredBatch::new(requests)?;
    let outcome = batch.outcome();
    store_chunks(txn, batch).await?;
    Ok(outcome)
}

/// Every chunk of `batch` within the backend's bind-parameter limit, on `txn`.
async fn store_chunks<C>(txn: &C, batch: StoredBatch) -> Result<()>
where
    C: ConnectionTrait,
{
    for chunk in batch.into_chunks(txn.get_database_backend()) {
        store_chunk(txn, chunk).await?;
    }
    Ok(())
}

/// Validates `requests`, then stores them chunk by chunk, each chunk in its own transaction on
/// `db`, so a failure keeps every chunk committed before it.
async fn create_rows_in_chunks(
    db: &DatabaseConnection,
    requests: Vec<AuditLogCreate>,
) -> std::result::Result<AuditLogBatchOutcome, AuditLogBatchError> {
    let batch = match StoredBatch::new(&requests) {
        Ok(batch) => batch,
        Err(error) => {
            return Err(AuditLogBatchError {
                error,
                unconfirmed: requests,
            });
        }
    };
    let outcome = batch.outcome();
    let mut confirmed = HashSet::new();
    for chunk in batch.into_chunks(db.get_database_backend()) {
        let keys: Vec<String> = chunk
            .iter()
            .map(|entry| entry.request.idempotency_key.as_str().to_owned())
            .collect();
        let stored = aster_forge_db::transaction::with_transaction(db, async move |txn| {
            store_chunk(txn, chunk).await
        })
        .await;
        if let Err(error) = stored {
            let unconfirmed = requests
                .into_iter()
                .filter(|request| !confirmed.contains(request.idempotency_key.as_str()))
                .collect();
            return Err(AuditLogBatchError { error, unconfirmed });
        }
        confirmed.extend(keys);
    }
    Ok(outcome)
}

/// One multi-row `INSERT ... ON CONFLICT DO NOTHING`, then one locking read of the digest stored
/// under every key of the chunk, each compared with its request's.
async fn store_chunk<C>(txn: &C, chunk: Vec<StoredAuditLog>) -> Result<()>
where
    C: ConnectionTrait,
{
    let mut digests = HashMap::with_capacity(chunk.len());
    let mut models = Vec::with_capacity(chunk.len());
    for entry in chunk {
        digests.insert(
            entry.request.idempotency_key.as_str().to_owned(),
            entry.digest,
        );
        models.push(entry.into_active_model());
    }
    // How many rows the insert wrote is not used: `MySQL`'s driver counts a skipped duplicate
    // as an affected row. The read below is what proves every key holds its request.
    Entity::insert_many(models)
        .on_conflict_do_nothing_on([Column::IdempotencyKey])
        .exec_without_returning(txn)
        .await
        .map_err(database)?;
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
    Ok(())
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
    if !(AUDIT_LOG_CREATED_AT_MIN_MICROS..=AUDIT_LOG_CREATED_AT_MAX_MICROS)
        .contains(&request.created_at.timestamp_micros())
    {
        return Err((AuditLogField::CreatedAt, AuditLogFieldProblem::OutOfRange));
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
