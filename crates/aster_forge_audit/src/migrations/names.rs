//! The schema names of `aster_forge_audit_logs` the frozen entries use. The entity carries the
//! same names as literals; a test pins it to these.

/// Audit log table name.
pub(crate) const TABLE: &str = "aster_forge_audit_logs";
/// Stable row id column.
pub(crate) const ID: &str = "id";
/// The caller's idempotency key column (#232): unique, compared byte for byte.
pub(crate) const IDEMPOTENCY_KEY: &str = "idempotency_key";
/// The SHA-256 request digest column (#232): what a retry with the same key must match.
pub(crate) const REQUEST_DIGEST: &str = "request_digest";
/// Actor user id column. System events use `0`.
pub(crate) const USER_ID: &str = "user_id";
/// Stable action wire value column.
pub(crate) const ACTION: &str = "action";
/// Target entity type column.
pub(crate) const ENTITY_TYPE: &str = "entity_type";
/// Optional target entity id column.
pub(crate) const ENTITY_ID: &str = "entity_id";
/// Optional target entity display name column.
pub(crate) const ENTITY_NAME: &str = "entity_name";
/// Optional product-owned JSON detail column.
pub(crate) const DETAILS: &str = "details";
/// Optional client IP column.
pub(crate) const IP_ADDRESS: &str = "ip_address";
/// Optional user-agent column.
pub(crate) const USER_AGENT: &str = "user_agent";
/// What the store changed to fit the row's free text (#457), `NULL` for nothing.
pub(crate) const TRUNCATED: &str = "truncated";
/// Row creation timestamp column.
pub(crate) const CREATED_AT: &str = "created_at";
/// Every column, in table order.
#[cfg(test)]
pub(crate) const COLUMNS: &[&str] = &[
    ID,
    IDEMPOTENCY_KEY,
    REQUEST_DIGEST,
    USER_ID,
    ACTION,
    ENTITY_TYPE,
    ENTITY_ID,
    ENTITY_NAME,
    DETAILS,
    IP_ADDRESS,
    USER_AGENT,
    TRUNCATED,
    CREATED_AT,
];
/// Unique index name for the idempotency key.
pub(crate) const IDEMPOTENCY_KEY_INDEX: &str = "idx_aster_forge_audit_logs_idempotency_key";
/// Index name for created-at scans.
pub(crate) const CREATED_AT_INDEX: &str = "idx_aster_forge_audit_logs_created_at";
/// Index name for action filtering.
pub(crate) const ACTION_INDEX: &str = "idx_aster_forge_audit_logs_action";
/// Index name for user filtering.
pub(crate) const USER_ID_INDEX: &str = "idx_aster_forge_audit_logs_user_id";
/// Index name for action/time/user activity aggregation.
pub(crate) const ACTION_CREATED_USER_INDEX: &str = "idx_aster_forge_audit_logs_action_created_user";
/// Index name for cursor scans by created-at/id.
pub(crate) const CREATED_ID_INDEX: &str = "idx_aster_forge_audit_logs_created_id";
/// Index name for user cursor scans.
pub(crate) const USER_CREATED_ID_INDEX: &str = "idx_aster_forge_audit_logs_user_created_id";
/// Index name for action cursor scans.
pub(crate) const ACTION_CREATED_ID_INDEX: &str = "idx_aster_forge_audit_logs_action_created_id";
/// Index name for entity-type cursor scans.
pub(crate) const ENTITY_TYPE_CREATED_ID_INDEX: &str =
    "idx_aster_forge_audit_logs_entity_type_created_id";
