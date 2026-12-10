//! The rows the store hands out: a stored entry, and what a create did.

use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::idempotency_key::IdempotencyKey;
use chrono::{DateTime, Utc};

use super::entity::Model;
#[cfg(feature = "runtime-component")]
use crate::MailOutboxDispatchRow;
use crate::{MailOutboxStatus, MailTemplateCode, StoredMailPayload};

/// One stored mail outbox row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailOutboxEntry {
    /// Stable row id.
    pub id: i64,
    /// The idempotency key the row was created with (`legacy:<id>` for an imported legacy row).
    pub idempotency_key: IdempotencyKey,
    /// The product's template code.
    pub template_code: MailTemplateCode,
    /// Recipient email address.
    pub to_address: String,
    /// Optional recipient display name.
    pub to_name: Option<String>,
    /// Stored template payload JSON; [`StoredMailPayload::CLEARED_JSON`] after a terminal state.
    pub payload_json: StoredMailPayload,
    /// Dispatch status.
    pub status: MailOutboxStatus,
    /// Delivery attempt count.
    pub attempt_count: i32,
    /// Next delivery attempt timestamp.
    pub next_attempt_at: DateTime<Utc>,
    /// Processing claim timestamp.
    pub processing_started_at: Option<DateTime<Utc>>,
    /// The current claim's deadline: the claim time plus the claimant's own takeover window
    /// (`MailOutboxDispatchConfig::processing_stale` for its sender's send timeout). Another
    /// dispatcher may take the processing row over once it has passed. `None` unless the row is
    /// processing, and for a processing row imported from the legacy table, which has no
    /// claimant left after the adoption's hard cutover and is claimable at once.
    pub claim_stale_at: Option<DateTime<Utc>>,
    /// Sent timestamp.
    pub sent_at: Option<DateTime<Utc>>,
    /// Last delivery error.
    pub last_error: Option<String>,
    /// Row creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Row update timestamp.
    pub updated_at: DateTime<Utc>,
    /// The runtime instance that claimed the row last, for operators (admin views, finding the
    /// instance that sent or failed a mail). `None` until the first claim; kept after a sent,
    /// retry or failed mark. It is never part of a fence: two claims by one instance are told
    /// apart by the row's state version, not by this.
    pub claimed_by: Option<RuntimeId>,
}

impl From<Model> for MailOutboxEntry {
    fn from(model: Model) -> Self {
        Self {
            id: model.id,
            idempotency_key: model.idempotency_key.0,
            template_code: model.template_code,
            to_address: model.to_address,
            to_name: model.to_name,
            payload_json: model.payload_json,
            status: model.status,
            attempt_count: model.attempt_count,
            next_attempt_at: model.next_attempt_at,
            processing_started_at: model.processing_started_at,
            claim_stale_at: model.claim_stale_at,
            sent_at: model.sent_at,
            last_error: model.last_error,
            created_at: model.created_at,
            updated_at: model.updated_at,
            claimed_by: model.claimed_by.map(|claimant| claimant.0),
        }
    }
}

/// The listed and claimed rows the dispatcher works with: the model, so the claim can match the
/// `state_version` the listing read. Delivery receives it as a [`MailOutboxEntry`].
#[cfg(feature = "runtime-component")]
impl MailOutboxDispatchRow for Model {
    fn idempotency_key(&self) -> &IdempotencyKey {
        &self.idempotency_key.0
    }

    fn id(&self) -> i64 {
        self.id
    }

    fn attempt_count(&self) -> i32 {
        self.attempt_count
    }

    fn template_code(&self) -> &str {
        self.template_code.as_str()
    }

    fn to_address(&self) -> &str {
        &self.to_address
    }

    fn to_name(&self) -> Option<&str> {
        self.to_name.as_deref()
    }
}

#[cfg(feature = "runtime-component")]
impl MailOutboxDispatchRow for MailOutboxEntry {
    fn idempotency_key(&self) -> &IdempotencyKey {
        &self.idempotency_key
    }

    fn id(&self) -> i64 {
        self.id
    }

    fn attempt_count(&self) -> i32 {
        self.attempt_count
    }

    fn template_code(&self) -> &str {
        self.template_code.as_str()
    }

    fn to_address(&self) -> &str {
        &self.to_address
    }

    fn to_name(&self) -> Option<&str> {
        self.to_name.as_deref()
    }
}

/// What [`MailOutboxStore::create_in`](super::MailOutboxStore::create_in) did with a request.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "an outcome tells whether this call queued the mail"]
pub enum MailOutboxCreateOutcome {
    /// The request queued a new pending row; the entry is that row.
    Created(MailOutboxEntry),
    /// A row with the request's idempotency key was already stored, created from the same
    /// request: an earlier attempt queued it (its response may have been lost). Nothing was
    /// written. The entry is the row as it is now, in whatever state dispatch moved it to (it may
    /// be sent, with its payload cleared).
    AlreadyPresent(MailOutboxEntry),
}

impl MailOutboxCreateOutcome {
    /// The row, created now or earlier.
    #[must_use]
    pub fn entry(&self) -> &MailOutboxEntry {
        match self {
            Self::Created(entry) | Self::AlreadyPresent(entry) => entry,
        }
    }

    /// The row, created now or earlier.
    #[must_use]
    pub fn into_entry(self) -> MailOutboxEntry {
        match self {
            Self::Created(entry) | Self::AlreadyPresent(entry) => entry,
        }
    }
}
