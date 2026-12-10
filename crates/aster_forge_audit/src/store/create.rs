//! Requests, the records the writer accepts, their validated stored form, and the single
//! create: an insert, then its time stamped under the row's lock.

use aster_forge_db::clock::Clock;
use aster_forge_db::lock::{LockingSelect as _, Shared, insert_locked};
use aster_forge_db::transaction::InTransaction;
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_utils::idempotency_key::IdempotencyKey;
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QuerySelect, Set};

use super::digest::{REQUEST_DIGEST_BYTES, RequestFields, request_digest};
use super::entity::{ActiveModel, Column, Entity, KeyColumn, TruncationColumn};
use super::{
    AUDIT_LOG_ACTION_MAX_CHARACTERS, AUDIT_LOG_ENTITY_TYPE_MAX_CHARACTERS, AuditLogCreateOutcome,
    AuditLogEntry, AuditLogField, AuditLogFieldProblem, AuditLogStoreError, AuditLogTruncation,
    Result, database,
};

/// Product-neutral request to insert one audit log row. It carries no time: the store dates the
/// row from its own clock ([`super::AuditLogStore::create_in`],
/// [`super::AuditLogStore::create_many_in`]), and the writer dates a record when it accepts it
/// ([`crate::AuditWriter::record`], which returns the admission; the dated [`AuditRecord`]s a
/// replay needs come from [`crate::AuditWriter::unconfirmed`]).
///
/// A retry of a create is the same entry when it carries the same key and content. The store
/// compares a retry with the stored row through a digest of the content: every field. While the
/// first attempt's row exists, a retry, however much later, returns
/// [`AuditLogCreateOutcome::AlreadyPresent`] with that row, which keeps the first attempt's
/// timestamp; once retention ([`super::AuditLogStore::delete_expired`]) has purged it, the retry
/// creates the entry again, dated by the clock at the retry. A different content under the same key fails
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
    /// legacy rows, and `conflict:` by the writer's entries whose own key was taken.
    ///
    /// Never build a key from a value a client chooses, a request id header included: two
    /// requests with one id would be one key for two entries.
    ///
    /// TODO(1.0): the reserved `legacy:<id>` key keeps imported legacy rows apart from new
    /// requests; remove when every product has squashed its migration history and no imported
    /// row's key can still collide (#399).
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
    /// Validates the fields the product controls (the user id, the action and the entity type)
    /// without allocating models or performing I/O. The optional text is never refused: the store
    /// fits it into its columns ([`AuditLogTruncation`]).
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

    /// The request as every backend stores it, validated and fitted, dated `created_at`.
    pub(super) fn into_stored(self, created_at: DateTime<Utc>) -> Result<StoredAuditLog> {
        AuditRecord::accepted(self, created_at).into_stored()
    }
}

/// An audit entry [`crate::AuditWriter::record`] accepted, dated with the store's clock when it
/// was accepted: what [`crate::AuditWriter::unconfirmed`] hands back and
/// [`super::AuditLogStore::create_many`] replays, so a replay, however much later, stores the time the
/// event was recorded. Only the writer and [`crate::recovered`] (the operator's reconciliation
/// of a recovery file) make one, so callers no longer pass times. The rows are dated by the
/// store's clock, the process's own the product passed where its `ForgeReady` was made: this keeps
/// times out of requests, it is not a tamper-proof property.
///
/// ```compile_fail,E0451
/// fn backdated(request: aster_forge_audit::AuditLogCreate) -> aster_forge_audit::AuditRecord {
///     aster_forge_audit::AuditRecord { request, created_at: chrono::DateTime::UNIX_EPOCH }
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRecord {
    request: AuditLogCreate,
    truncated: AuditLogTruncation,
    created_at: DateTime<Utc>,
}

impl AuditRecord {
    /// A record accepted at `created_at`, a reading of the store's clock (stored form), its free
    /// text fitted into the columns.
    pub(crate) fn accepted(request: AuditLogCreate, created_at: DateTime<Utc>) -> Self {
        Self::recovered(request, created_at, AuditLogTruncation::default())
    }

    /// A record read back from a recovery file, `truncated` when it was accepted.
    pub(crate) fn recovered(
        mut request: AuditLogCreate,
        created_at: DateTime<Utc>,
        truncated: AuditLogTruncation,
    ) -> Self {
        let truncated = truncated.and(AuditLogTruncation::fit(&mut request));
        Self {
            request,
            truncated,
            created_at,
        }
    }

    /// The request the writer accepted, its free text as the row stores it.
    #[must_use]
    pub const fn request(&self) -> &AuditLogCreate {
        &self.request
    }

    /// The free-text fields that are not as the caller requested them.
    #[must_use]
    pub const fn truncated(&self) -> AuditLogTruncation {
        self.truncated
    }

    /// When the writer accepted it, from the store's clock: the row's `created_at`.
    #[must_use]
    pub const fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    pub(super) fn into_stored(self) -> Result<StoredAuditLog> {
        self.request.validate()?;
        Ok(StoredAuditLog::new(self))
    }
}

/// An [`AuditLogCreate`] that passed validation and holds the values the row will hold, so the
/// entry built from it equals a later read of the row on every backend, and its request digest.
#[derive(Clone)]
pub(super) struct StoredAuditLog {
    pub(super) request: AuditLogCreate,
    pub(super) truncated: AuditLogTruncation,
    pub(super) created_at: DateTime<Utc>,
    pub(super) digest: [u8; REQUEST_DIGEST_BYTES],
}

impl StoredAuditLog {
    fn new(record: AuditRecord) -> Self {
        let AuditRecord {
            request,
            truncated,
            created_at,
        } = record;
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
            truncated,
            created_at,
            digest,
        }
    }

    pub(super) fn into_active_model(self) -> ActiveModel {
        let Self {
            request,
            truncated,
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
            truncated: Set(TruncationColumn::of(truncated)),
            created_at: Set(created_at),
        }
    }

    /// The row this request became under the id the insert reported.
    pub(super) fn into_entry(self, id: i64) -> AuditLogEntry {
        let Self {
            request,
            truncated,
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
            truncated,
            created_at,
        }
    }
}

/// The time an inserted row holds until [`Inserted::stamp`](aster_forge_db::lock::Inserted::stamp)
/// sets it in the same transaction: the Unix epoch, so a row committed without its stamp is
/// visibly misdated.
pub(super) const UNSTAMPED: DateTime<Utc> = DateTime::UNIX_EPOCH;

/// One insert that writes nothing when the key is taken ([`insert_locked`]), then, for a row it
/// wrote, the clock read under the row's lock and `created_at` set to the reading in one `UPDATE`
/// (D1, #286); when the key was taken, the stored row if it came from the same request. The
/// entry is built from the request, the reported id and the stamped time: `ActiveModel::insert`
/// would read the row back on backends without `RETURNING` (`MySQL`, and `SQLite` unless
/// sea-orm's `sqlite-use-returning-for-3_35` happens to be unified in), an extra statement whose
/// failure would report a stored row as failed.
pub(super) async fn create_row(
    txn: &impl InTransaction,
    request: AuditLogCreate,
    clock: &Clock,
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
async fn already_present(
    txn: &impl InTransaction,
    stored: StoredAuditLog,
) -> Result<AuditLogCreateOutcome> {
    // A locking read: inside a `MySQL` repeatable-read transaction a plain read would use the
    // transaction's snapshot, which may predate the row that took the key. (`SQLite` has one
    // writer and no row locks; sea-query renders no lock clause there.)
    let existing = Entity::find()
        .filter(Column::IdempotencyKey.eq(stored.request.idempotency_key.as_str()))
        .one_for_share(txn)
        .await
        .map_err(database)?
        .map(Shared::into_row)
        .ok_or_else(key_disappeared)?;
    if existing.request_digest.as_slice() != stored.digest.as_slice() {
        return Err(AuditLogStoreError::IdempotencyConflict);
    }
    Ok(AuditLogCreateOutcome::AlreadyPresent(AuditLogEntry::from(
        existing,
    )))
}

/// The insert skipped the row, yet no row holds its idempotency key: the row was deleted in
/// between, or another unique key collided (a lagging identity sequence: each attempt advances the sequence by one, so the create succeeds once the sequence has passed every id already taken, after one retry per taken id).
pub(super) fn key_disappeared() -> AuditLogStoreError {
    AuditLogStoreError::Database(DbError::Inferred {
        kind: DatabaseErrorKind::SerializationFailure,
        what: "the audit log row was not found under its idempotency key after the insert skipped it",
    })
}

/// A field the shared schema refuses, and why.
type Invalid = (AuditLogField, AuditLogFieldProblem);

fn validate_create(request: &AuditLogCreate) -> std::result::Result<(), Invalid> {
    if request.user_id < 0 {
        return Err((AuditLogField::UserId, AuditLogFieldProblem::Negative));
    }
    validate_name(
        AuditLogField::Action,
        &request.action,
        AUDIT_LOG_ACTION_MAX_CHARACTERS,
    )?;
    validate_name(
        AuditLogField::EntityType,
        &request.entity_type,
        AUDIT_LOG_ENTITY_TYPE_MAX_CHARACTERS,
    )
}

/// A name the product chose: not blank, no NUL (the same rule on every backend, since
/// `PostgreSQL` refuses it in text), and within its column's limit.
fn validate_name(
    field: AuditLogField,
    value: &str,
    max_characters: usize,
) -> std::result::Result<(), Invalid> {
    let problem = if value.trim().is_empty() {
        AuditLogFieldProblem::Empty
    } else if value.contains('\0') {
        AuditLogFieldProblem::ContainsNul
    } else if value.chars().nth(max_characters).is_some() {
        AuditLogFieldProblem::TooLong { max_characters }
    } else {
        return Ok(());
    };
    Err((field, problem))
}
