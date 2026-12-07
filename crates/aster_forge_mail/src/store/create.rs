//! The create path: a request, its validated stored form, and the idempotent insert.

use aster_forge_db::transaction::InTransaction;
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_utils::idempotency_key::IdempotencyKey;
use aster_forge_utils::time::storable;
use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect, Set, TryInsertResult};

use super::digest::{REQUEST_DIGEST_BYTES, RequestFields, request_digest};
use super::entity::{ActiveModel, Column, Entity, KeyColumn};
use super::{
    MailOutboxCreateOutcome, MailOutboxEntry, MailOutboxField, MailOutboxStoreError, Result,
    database,
};
use crate::{MailOutboxFieldProblem, MailOutboxStatus, MailTemplateCode, StoredMailPayload};

const MAIL_OUTBOX_TO_ADDRESS_MAX_LEN: usize = 255;
const MAIL_OUTBOX_TO_NAME_MAX_LEN: usize = 255;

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
    ///
    /// TODO(1.0): the reserved `legacy:<id>` key keeps imported legacy rows apart from new mail;
    /// remove when every product has squashed its migration history and no imported row's key can
    /// still collide (#399).
    pub idempotency_key: IdempotencyKey,
    /// The product's template code.
    pub template_code: MailTemplateCode,
    /// Recipient email address.
    pub to_address: String,
    /// Optional recipient display name.
    pub to_name: Option<String>,
    /// Stored template payload JSON.
    pub payload_json: StoredMailPayload,
    /// Initial next attempt timestamp, checked by the shared [`storable`]: stored at microsecond
    /// precision, the finest every backend keeps (finer digits are truncated, the same way on
    /// every backend), and refused inside a leap second or outside the years 1000 to 9999
    /// ([`MailOutboxFieldProblem::Timestamp`]).
    pub next_attempt_at: DateTime<Utc>,
    /// Row creation/update timestamp, checked like `next_attempt_at`.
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

/// A request timestamp as stored, or [`MailOutboxFieldProblem::Timestamp`] for `field`.
fn stored_request_time(field: MailOutboxField, instant: DateTime<Utc>) -> Result<DateTime<Utc>> {
    storable(instant).map_err(|problem| MailOutboxStoreError::InvalidEntry {
        field,
        problem: MailOutboxFieldProblem::Timestamp(problem),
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

/// One `INSERT ... ON CONFLICT DO NOTHING`, and the entry built from what it stored or, when the
/// key was taken, the stored row if it came from the same request. `ActiveModel::insert` would
/// read the row back on backends without `RETURNING` (`MySQL`, and `SQLite` unless sea-orm's
/// `sqlite-use-returning-for-3_35` happens to be unified in): a failure of that read after an
/// autocommitted insert reported a queued mail as a retryable error, and the retry queued it, and
/// sent it, twice (#211).
pub(super) async fn create_row(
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
        return Err(MailOutboxStoreError::Database(DbError::Inferred {
            kind: DatabaseErrorKind::SerializationFailure,
            what: "the mail outbox row holding the idempotency key disappeared",
        }));
    };
    if existing.request_digest.as_slice() != stored.digest.as_slice() {
        return Err(MailOutboxStoreError::IdempotencyConflict);
    }
    Ok(MailOutboxCreateOutcome::AlreadyPresent(
        MailOutboxEntry::from(existing),
    ))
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
