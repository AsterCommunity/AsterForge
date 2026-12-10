//! The results the store hands out: stored entries, and what a create or a batch did.

use aster_forge_utils::idempotency_key::IdempotencyKey;
use chrono::{DateTime, Utc};

use super::entity::Model;
use super::{AuditLogStoreError, AuditLogTruncation, AuditRecord};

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
    /// The free-text fields above that are not stored as they were requested.
    pub truncated: AuditLogTruncation,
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
            truncated: model.truncated.map(|column| column.0).unwrap_or_default(),
            created_at: model.created_at,
        }
    }
}

/// What [`AuditLogStore::create_in`](super::AuditLogStore::create_in) did with a request.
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

/// What [`AuditLogStore::create_many`](super::AuditLogStore::create_many) and
/// [`AuditLogStore::create_many_in`](super::AuditLogStore::create_many_in) stored.
///
/// It does not split the entries into created now and stored earlier: one multi-row insert
/// cannot report that on `MySQL`, whose driver counts a skipped duplicate like an inserted row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct AuditLogBatchOutcome {
    /// The distinct entries of the batch (requests repeating a key with the same content count
    /// once), every one of them now stored: created by this call or by an earlier one.
    pub entries: u64,
    /// The entries stored under a key of their own because theirs belongs to a different entry
    /// ([`AuditLogStore::create_many`](super::AuditLogStore::create_many) only).
    pub key_conflicts: u64,
}

/// Why [`AuditLogStore::create_many`](super::AuditLogStore::create_many) stopped, and the records
/// it did not confirm.
///
/// The batch is stored in chunks of at most the backend's bind-parameter limit, each in its own
/// transaction: every chunk committed before the failure stays stored. `unconfirmed` holds every
/// record of the batch whose entry is not among them, in record order (all of them when the
/// batch was refused before any write, for an invalid record). It may include entries of the failed chunk that are stored after all, when the
/// failure left the commit outcome unknown: replaying the unconfirmed records again is safe,
/// since each carries its idempotency key, and each keeps the time the writer accepted it.
///
/// `Display` and `Debug` show no record values, keys or driver text: `Display` the error's fixed
/// text and how many requests are unconfirmed, `Debug` the error's variant and classification
/// and the same count. The driver error stays reachable through `error`.
#[derive(thiserror::Error)]
#[error("an audit log batch stopped with {} records unconfirmed", .unconfirmed.len())]
pub struct AuditLogBatchError {
    /// What stopped the batch.
    #[source]
    pub error: AuditLogStoreError,
    /// The records whose entries are not confirmed stored, in record order.
    pub unconfirmed: Vec<AuditRecord>,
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
            AuditLogStoreError::Clock(problem) => {
                formatter.debug_tuple("Clock").field(problem).finish()
            }
            AuditLogStoreError::AfterInsert(stamp) => {
                formatter.debug_tuple("AfterInsert").field(stamp).finish()
            }
            AuditLogStoreError::Database(error) => formatter
                .debug_struct("Database")
                .field("kind", &error.database_error_kind())
                .field("retryable", &error.is_retryable())
                .field(
                    "commit_outcome_unknown",
                    &(error.kind() == aster_forge_db::DbErrorKind::OutcomeUnknown),
                )
                .finish_non_exhaustive(),
        }
    }
}
