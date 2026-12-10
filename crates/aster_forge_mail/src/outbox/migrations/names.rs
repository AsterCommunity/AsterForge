//! The schema names of `aster_forge_mail_outbox` the frozen entries use. The entity carries the
//! same names as literals; a test pins it to these.

/// Mail outbox table name.
pub(crate) const TABLE: &str = "aster_forge_mail_outbox";
/// Stable row id column.
pub(crate) const ID: &str = "id";
/// The caller's idempotency key column (#232): unique, compared byte for byte.
pub(crate) const IDEMPOTENCY_KEY: &str = "idempotency_key";
/// The SHA-256 request digest column (#232): what a retry with the same key must match.
pub(crate) const REQUEST_DIGEST: &str = "request_digest";
/// Template code column.
pub(crate) const TEMPLATE_CODE: &str = "template_code";
/// Recipient email address column.
pub(crate) const TO_ADDRESS: &str = "to_address";
/// Optional recipient display name column.
pub(crate) const TO_NAME: &str = "to_name";
/// Stored template payload JSON column.
pub(crate) const PAYLOAD_JSON: &str = "payload_json";
/// Dispatch status column.
pub(crate) const STATUS: &str = "status";
/// Delivery attempt count column.
pub(crate) const ATTEMPT_COUNT: &str = "attempt_count";
/// Next delivery attempt timestamp column.
pub(crate) const NEXT_ATTEMPT_AT: &str = "next_attempt_at";
/// Processing claim timestamp column.
pub(crate) const PROCESSING_STARTED_AT: &str = "processing_started_at";
/// The current claim's deadline column (#239): the claimant's own takeover window.
pub(crate) const CLAIM_STALE_AT: &str = "claim_stale_at";
/// Sent timestamp column.
pub(crate) const SENT_AT: &str = "sent_at";
/// Last delivery error column.
pub(crate) const LAST_ERROR: &str = "last_error";
/// Row creation timestamp column.
pub(crate) const CREATED_AT: &str = "created_at";
/// Row update timestamp column.
pub(crate) const UPDATED_AT: &str = "updated_at";
/// Claim fence column, moved on by every claim and mark (#204).
pub(crate) const STATE_VERSION: &str = "state_version";
/// Unique index name for the idempotency key.
pub(crate) const IDEMPOTENCY_KEY_INDEX: &str = "idx_aster_forge_mail_outbox_idempotency_key";
/// The runtime instance that claimed the row last (#239), for operators only.
pub(crate) const CLAIMED_BY: &str = "claimed_by";
pub(crate) const SUPERSEDE_KEY: &str = "supersede_key";
pub(crate) const SUPERSEDE_INDEX: &str = "idx_aster_forge_mail_outbox_supersede";
/// Index name for due-row dispatch scans.
pub(crate) const DUE_INDEX: &str = "idx_aster_forge_mail_outbox_due";
/// Index name for takeover scans of processing rows past their claim deadline.
pub(crate) const PROCESSING_INDEX: &str = "idx_aster_forge_mail_outbox_processing";
/// Index name for sent-row retention scans.
pub(crate) const SENT_AT_INDEX: &str = "idx_aster_forge_mail_outbox_sent_at";
/// Every column, in table order.
#[cfg(test)]
pub(crate) const COLUMNS: &[&str] = &[
    ID,
    IDEMPOTENCY_KEY,
    REQUEST_DIGEST,
    TEMPLATE_CODE,
    TO_ADDRESS,
    TO_NAME,
    PAYLOAD_JSON,
    STATUS,
    ATTEMPT_COUNT,
    NEXT_ATTEMPT_AT,
    PROCESSING_STARTED_AT,
    CLAIM_STALE_AT,
    SENT_AT,
    LAST_ERROR,
    CREATED_AT,
    UPDATED_AT,
    STATE_VERSION,
    CLAIMED_BY,
    SUPERSEDE_KEY,
];
