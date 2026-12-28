//! The create path: a request, its validated stored form, and the idempotent insert.

use aster_forge_db::clock::TxnClock;
use aster_forge_db::lock::{KeyOrdered, LockingSelect as _, Shared, insert_locked};
use aster_forge_db::transaction::InTransaction;
use aster_forge_db::{DatabaseErrorKind, DbError};
use aster_forge_utils::idempotency_key::{IdempotencyKey, IdempotencyKeyError};
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::sea_query::{Expr, ExprTrait as _};
use sea_orm::{ActiveEnum, ColumnTrait, Condition, EntityTrait, QueryFilter, Set};

use super::digest::{REQUEST_DIGEST_BYTES, RequestFields, request_digest};
use super::entity::{ActiveModel, Column, Entity, KeyColumn};
use super::supersede::{SUPERSEDE_KEY_BYTES, supersede_key};
use super::{
    MAIL_OUTBOX_PAYLOAD_MAX_BYTES, MailOutboxCreateOutcome, MailOutboxEntry, MailOutboxField,
    MailOutboxStoreError, Result, database,
};
use crate::{MailOutboxFieldProblem, MailOutboxStatus, MailTemplateCode, StoredMailPayload};

const MAIL_OUTBOX_TO_ADDRESS_MAX_LEN: usize = 255;
const MAIL_OUTBOX_TO_NAME_MAX_LEN: usize = 255;

/// The product-composed content of one mail: the template code, an optional envelope name and the
/// stored template payload. The idempotency key, recipient address and supersede rule belong to
/// whoever owns the send (Forge's account flows fill them from the flow and the locked account).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailOutboxDraft {
    /// The product's template code.
    pub template_code: MailTemplateCode,
    /// Optional recipient display name.
    pub to_name: Option<String>,
    /// Stored template payload JSON.
    pub payload_json: StoredMailPayload,
}

/// A logical mail's idempotency key: `<purpose>:<unique>`, validated as an
/// [`IdempotencyKey`](aster_forge_utils::idempotency_key::IdempotencyKey) by the same rules
/// `create_in` applies.
///
/// `purpose` names the product action (for example `password_reset`) and must not contain `:`;
/// `unique` is the logical mail's identity: stable across retries of that send, and different for
/// a resend or a new event (a token hash, a business row id, or a random value minted once for
/// the send). Do not derive it from the template, recipient or payload: those merge a deliberate
/// resend into the first mail; see [`MailOutboxCreate::idempotency_key`] for the full contract.
///
/// # Errors
///
/// [`IdempotencyKeyError::Empty`] when `purpose` or `unique` is empty (the composed key would
/// have an empty part), [`IdempotencyKeyError::TooLong`] when the composed text is longer than
/// [`IdempotencyKey::MAX_BYTES`](aster_forge_utils::idempotency_key::IdempotencyKey::MAX_BYTES),
/// or [`IdempotencyKeyError::InvalidCharacter`] when either part contains a byte outside printable
/// ASCII without space or when `purpose` contains `:` (so splitting at the first `:` recovers
/// both parts uniquely).
pub fn mail_idempotency_key(
    purpose: &str,
    unique: &str,
) -> std::result::Result<String, IdempotencyKeyError> {
    if purpose.is_empty() || unique.is_empty() {
        return Err(IdempotencyKeyError::Empty);
    }
    if purpose.contains(':') {
        return Err(IdempotencyKeyError::InvalidCharacter);
    }
    IdempotencyKey::parse(&format!("{purpose}:{unique}")).map(IdempotencyKey::into_string)
}

/// Product request to enqueue one mail outbox row.
///
/// The store sets the row's times from its own clock: the request carries none, and a queued
/// mail is due at once.
///
/// A retry of a create is the same mail when it carries the same key and content. The store
/// compares a retry with the stored row through a digest of the content only: the template code,
/// the recipient address and name, and the payload. A retry, however much later, returns
/// [`MailOutboxCreateOutcome::AlreadyPresent`] with the stored row, which keeps the first
/// create's times, as long as the row is still stored: once retention
/// (the upkeep, `MailOutboxStore::upkeep`) has deleted a
/// finished row, the same key queues the mail again and it is sent again. A different content
/// under the same key fails with
/// [`MailOutboxStoreError::IdempotencyConflict`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailOutboxCreate {
    /// Identifies one logical mail across retries: a create whose key is already stored returns
    /// that row instead of queueing the mail again. It is not a digest of the mail: the key must
    /// be stable across retries of one send and different for a resend, which
    /// [`mail_idempotency_key`] builds as `<purpose>:<unique>` (a `purpose` without `:`).
    ///
    /// - **Retry:** build the key once, before the first attempt, and reuse it for every retry of
    ///   that logical mail (including a retry after an unknown commit outcome). Never mint a new
    ///   key per attempt: each attempt would queue the mail again.
    /// - **Resend / new event:** a link or code mailed again is a new logical mail with a new key
    ///   (and its [`MailSupersede::Unsent`] rule replaces the unsent one before it). A key derived
    ///   only from the template, the recipient or the payload would return the first row as
    ///   `AlreadyPresent` and never resend; use the action (`purpose`) plus a per-send unique value
    ///   (a token hash, a row id, or a random value minted once for the send), not those fields.
    /// - **`supersede_key` is not this key:** Forge derives that one internally as
    ///   SHA-256(template code, normalized recipient) to find older unsent rows of the same
    ///   purpose to mark [`MailOutboxStatus::Superseded`]; it cannot identify one logical send.
    /// - Keys starting with `legacy:` are taken by imported legacy rows.
    ///
    /// The store validates it as an
    /// [`IdempotencyKey`](aster_forge_utils::idempotency_key::IdempotencyKey) at `create_in`
    /// (1 to 191 bytes of printable ASCII other than space), so a product derives the key as text
    /// and maps one typed error, [`MailOutboxStoreError::InvalidIdempotencyKey`], rather than
    /// building the type itself; [`mail_idempotency_key`] validates the same rules up front.
    ///
    /// TODO(1.0): the reserved `legacy:<id>` key keeps imported legacy rows apart from new mail;
    /// remove when every product has squashed its migration history and no imported row's key can
    /// still collide (#399).
    pub idempotency_key: String,
    /// The product's template code.
    pub template_code: MailTemplateCode,
    /// Recipient email address.
    pub to_address: String,
    /// Optional recipient display name.
    pub to_name: Option<String>,
    /// Stored template payload JSON.
    pub payload_json: StoredMailPayload,
    /// Whether this mail replaces the unsent mails of the same purpose to the same recipient
    /// (#149). Not part of the request digest: a retry with the same key and content is the same
    /// mail whatever this says.
    pub supersede: MailSupersede,
}

/// Whether an enqueued mail replaces the unsent mails before it (#149).
///
/// With [`Self::Unsent`], the create marks every unsent row (pending or retry) with the same
/// purpose (template code) and recipient (the normalized address, so case and Unicode spellings
/// agree) as [`MailOutboxStatus::Superseded`], in the create's transaction: its payload is
/// cleared and it is never claimed. A row a dispatcher already claimed is not recalled, so both
/// may go out (delivery is at least once). "Only the newest survives" is exact when the caller
/// serializes its enqueues for one recipient, as the account flows do under the account lock;
/// two concurrent enqueues that each commit before seeing the other may both stay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MailSupersede {
    /// The mail replaces nothing: a notice, any mail each of which matters (Forge's invitation
    /// mail replaces the unsent one to its address: a newer invitation revoked the older).
    Never,
    /// The mail replaces the unsent mails of its purpose to its recipient: a verification link
    /// or code mailed again makes the older one obsolete.
    Unsent,
}

impl MailOutboxCreate {
    /// The request as every backend stores it, validated: the key parsed out of its text and
    /// the content checked.
    fn into_stored(self) -> Result<StoredMailOutbox> {
        validate_create(&self)?;
        let idempotency_key = IdempotencyKey::parse(&self.idempotency_key)
            .map_err(MailOutboxStoreError::InvalidIdempotencyKey)?;
        let supersede = match self.supersede {
            MailSupersede::Never => None,
            MailSupersede::Unsent => Some(
                supersede_key(&self.template_code, &self.to_address).map_err(|problem| {
                    MailOutboxStoreError::InvalidEntry {
                        field: MailOutboxField::RecipientAddress,
                        problem,
                    }
                })?,
            ),
        };
        Ok(StoredMailOutbox::new(self, idempotency_key, supersede))
    }
}

/// The times an inserted row holds until [`Inserted::stamp`](aster_forge_db::lock::Inserted::stamp)
/// sets them in the same transaction: the Unix epoch, so a row committed without its stamp is
/// due at once and visibly misdated.
const UNSTAMPED: DateTime<Utc> = DateTime::UNIX_EPOCH;

/// A [`MailOutboxCreate`] that passed validation and holds the values the row will hold, so the
/// entry built from it equals a later read of the row on every backend, and its request digest.
#[derive(Clone)]
struct StoredMailOutbox {
    request: MailOutboxCreate,
    /// The validated key from `request.idempotency_key`.
    idempotency_key: IdempotencyKey,
    digest: [u8; REQUEST_DIGEST_BYTES],
    supersede: Option<[u8; SUPERSEDE_KEY_BYTES]>,
}

impl StoredMailOutbox {
    fn new(
        request: MailOutboxCreate,
        idempotency_key: IdempotencyKey,
        supersede: Option<[u8; SUPERSEDE_KEY_BYTES]>,
    ) -> Self {
        let digest = request_digest(&RequestFields {
            template_code: request.template_code.as_str(),
            to_address: &request.to_address,
            to_name: request.to_name.as_deref(),
            payload_json: request.payload_json.as_ref(),
        });
        Self {
            request,
            idempotency_key,
            digest,
            supersede,
        }
    }

    fn into_active_model(self) -> ActiveModel {
        let Self {
            request,
            idempotency_key,
            digest,
            supersede,
        } = self;
        ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
            idempotency_key: Set(KeyColumn(idempotency_key)),
            request_digest: Set(digest.to_vec()),
            template_code: Set(request.template_code),
            to_address: Set(request.to_address),
            to_name: Set(request.to_name),
            payload_json: Set(request.payload_json),
            status: Set(MailOutboxStatus::Pending),
            attempt_count: Set(0),
            next_attempt_at: Set(UNSTAMPED),
            processing_started_at: Set(None),
            claim_stale_at: Set(None),
            sent_at: Set(None),
            last_error: Set(None),
            created_at: Set(UNSTAMPED),
            updated_at: Set(UNSTAMPED),
            state_version: Set(0),
            claimed_by: Set(None),
            supersede_key: Set(supersede.map(|key| key.to_vec())),
        }
    }

    /// The pending row this request became under the id the insert reported, stamped `now`.
    fn into_entry(self, id: i64, now: DateTime<Utc>) -> MailOutboxEntry {
        let Self {
            request,
            idempotency_key,
            ..
        } = self;
        MailOutboxEntry {
            id,
            idempotency_key,
            template_code: request.template_code,
            to_address: request.to_address,
            to_name: request.to_name,
            payload_json: request.payload_json,
            status: MailOutboxStatus::Pending,
            attempt_count: 0,
            next_attempt_at: now,
            processing_started_at: None,
            claim_stale_at: None,
            sent_at: None,
            last_error: None,
            created_at: now,
            updated_at: now,
            claimed_by: None,
        }
    }
}

/// One insert that writes nothing when the key is taken ([`insert_locked`]), then, for a row it
/// wrote, the clock read under the row's lock and the row's times set to the reading in one
/// `UPDATE` (D1, #286); when the key was taken, the stored row if it came from the same request.
/// The entry is built from the request, the reported id and the stamped time: `ActiveModel::insert`
/// would read the row back on backends without `RETURNING` (`MySQL`, and `SQLite` unless
/// sea-orm's `sqlite-use-returning-for-3_35` happens to be unified in), an extra statement whose
/// failure would report a queued mail as failed (#211).
pub(super) async fn create_row(
    txn: &impl InTransaction,
    request: MailOutboxCreate,
    clock: &TxnClock,
) -> Result<MailOutboxCreateOutcome> {
    let stored = request.into_stored()?;
    let Some(inserted) = insert_locked(txn, stored.clone().into_active_model())
        .await
        .map_err(database)?
    else {
        return already_present(txn, stored).await;
    };
    // Test hook: the row is written in `txn` with its placeholder times; the clock is not read
    // yet.
    aster_forge_db::pause_point!("mail_outbox_create.after_insert");
    let id = *inserted.key();
    let [now, ..] = inserted
        .stamp(
            clock,
            [
                (Column::CreatedAt, TimeDelta::zero()),
                (Column::UpdatedAt, TimeDelta::zero()),
                (Column::NextAttemptAt, TimeDelta::zero()),
            ],
        )
        .await
        .map_err(MailOutboxStoreError::AfterInsert)?;
    if let Some(key) = stored.supersede {
        supersede_unsent(txn, id, &key, now).await?;
    }
    // Test hook: the row is written and stamped in `txn`; only the outcome is left to return.
    aster_forge_db::pause_point!("mail_outbox_create.stamped");
    Ok(MailOutboxCreateOutcome::Created(stored.into_entry(id, now)))
}

/// Marks the unsent rows (pending or retry) with `key`, other than the new row `id`, as
/// superseded (#149): payload cleared, processing time and claim deadline cleared (the last
/// claimant stays recorded), state version moved on, stamped
/// `now`. Written through [`KeyOrdered`] (#543) in the create's transaction: the keys, then one
/// `UPDATE` per row in id order, each rechecking under the row's lock that the row is still
/// unsent. A claimed row is not touched, and a claim racing this write matches nothing once the
/// status and version moved.
async fn supersede_unsent(
    txn: &impl InTransaction,
    id: i64,
    key: &[u8; SUPERSEDE_KEY_BYTES],
    now: DateTime<Utc>,
) -> Result<()> {
    let unsent = || {
        Condition::all()
            .add(Column::Status.is_in([MailOutboxStatus::Pending, MailOutboxStatus::Retry]))
    };
    let superseded = KeyOrdered::rows(
        Entity::find()
            .filter(Column::SupersedeKey.eq(key.to_vec()))
            .filter(unsent())
            .filter(Column::Id.ne(id)),
    )
    .recheck(unsent())
    .update(txn, |update| {
        update
            .col_expr(
                Column::Status,
                Expr::value(MailOutboxStatus::Superseded.to_value()),
            )
            .col_expr(
                Column::PayloadJson,
                Expr::value(StoredMailPayload::CLEARED_JSON),
            )
            .col_expr(
                Column::ProcessingStartedAt,
                Expr::value(Option::<DateTime<Utc>>::None),
            )
            .col_expr(
                Column::ClaimStaleAt,
                Expr::value(Option::<DateTime<Utc>>::None),
            )
            .col_expr(Column::UpdatedAt, Expr::value(now))
            // The next version of the row, wrapping like `next_state_version`.
            .col_expr(
                Column::StateVersion,
                Expr::case(Expr::col(Column::StateVersion).eq(i64::MAX), i64::MIN)
                    .finally(Expr::col(Column::StateVersion).add(1))
                    .into(),
            )
    })
    .await
    .map_err(database)?;
    if superseded > 0 {
        aster_forge_logging::debug!(
            mail_outbox_id = id,
            superseded,
            "an enqueued mail superseded unsent mail outbox rows"
        );
    }
    Ok(())
}

/// The stored row holding `stored`'s key, if it was created from the same request. Runs only
/// after an insert that wrote nothing, so any failure here leaves nothing written.
async fn already_present(
    txn: &impl InTransaction,
    stored: StoredMailOutbox,
) -> Result<MailOutboxCreateOutcome> {
    // A locking read: the row as committed, kept from changing until the transaction ends.
    // (`SQLite` has one writer and no row locks; sea-query renders no lock clause there.)
    let existing = Entity::find()
        .filter(Column::IdempotencyKey.eq(stored.idempotency_key.as_str()))
        .one_for_share(txn)
        .await
        .map_err(database)?
        .map(Shared::into_row);
    let Some(existing) = existing else {
        // The insert skipped the row, yet no row holds its idempotency key: the row was deleted
        // in between, or another unique key collided (a lagging identity sequence, which every
        // attempt advances by one). A retry inserts it once the key is free.
        return Err(MailOutboxStoreError::Database(DbError::Inferred {
            kind: DatabaseErrorKind::SerializationFailure,
            what: "the mail outbox row was not found under its idempotency key after the insert skipped it",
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
    validate_max_len(
        MailOutboxField::Payload,
        &request.payload_json.0,
        MAIL_OUTBOX_PAYLOAD_MAX_BYTES,
    )?;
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
