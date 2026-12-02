//! Legacy (pre-`aster_forge_`) Forge table shapes and the helpers that move products off them.
//!
//! **Frozen.** Before Forge owned its tables in [`crate::ForgeMigrator`], products created them
//! under unprefixed names (`runtime_leases`, `scheduled_tasks`, `mail_outbox`, `audit_logs`,
//! `system_config`) in their own migrations, with builders Forge exported. This module keeps
//! those builders and names byte for byte (a test pins their SQL on every backend) for exactly
//! two uses:
//!
//! - products' **already shipped** migrations, which keep producing the legacy tables they always
//!   produced (only their import path changed, from `aster_forge_db::` to this module); and
//! - the source shapes of the import helpers ([`LegacyImport`]).
//!
//! Never change anything here, and never use it in new migrations.
//!
//! **Adoption.** A product adopts the `aster_forge_*` tables with one ordinary product migration
//! per legacy table, appended to its own list (it runs after the Forge migrations, which
//! [`crate::run_product_migrations`] always runs first): [`LegacyImport::run`] copies the rows
//! into the Forge table and drops the legacy table; [`LegacyImport::discard`] drops a table of
//! short-lived state without importing it. On a fresh install the legacy migrations create empty
//! tables, the import moves nothing and drops them. The adoption release needs a hard cutover:
//! old instances (which use the legacy tables) must be stopped before the new one migrates.
//!
//! The account-flow kernels' tables adopt the same way:
//! `LegacyIdentityImport` (`external-auth-flows`) moves the products' linked identities,
//! `LegacyDiscard` drops their verification tokens (`verification`), sign-in flows and pending
//! verifications (`external-auth-flows`).
//!
//! TODO(v1.0.0): delete this module. Products squash their migration histories into a baseline
//! (`AsterDrive` at 0.9.0 or 1.0.0, `AsterYggdrasil` at 0.1.0); after that no shipped migration
//! refers to the legacy shapes and nothing needs importing.

#[cfg(feature = "external-auth-flows")]
mod account_flows;
mod audit_logs;
#[cfg(any(feature = "verification", feature = "external-auth-flows"))]
mod discard;
mod import;
mod mail_outbox;
mod runtime_leases;
mod scheduled_tasks;
mod system_config;

#[cfg(feature = "external-auth-flows")]
pub use account_flows::LegacyIdentityImport;
pub use audit_logs::{
    AUDIT_LOG_ACTION_COLUMN, AUDIT_LOG_ACTION_CREATED_ID_INDEX,
    AUDIT_LOG_ACTION_CREATED_USER_INDEX, AUDIT_LOG_ACTION_INDEX, AUDIT_LOG_CREATED_AT_COLUMN,
    AUDIT_LOG_CREATED_AT_INDEX, AUDIT_LOG_CREATED_ID_INDEX, AUDIT_LOG_DETAILS_COLUMN,
    AUDIT_LOG_ENTITY_ID_COLUMN, AUDIT_LOG_ENTITY_NAME_COLUMN, AUDIT_LOG_ENTITY_TYPE_COLUMN,
    AUDIT_LOG_ENTITY_TYPE_CREATED_ID_INDEX, AUDIT_LOG_ID_COLUMN, AUDIT_LOG_IP_ADDRESS_COLUMN,
    AUDIT_LOG_USER_AGENT_COLUMN, AUDIT_LOG_USER_CREATED_ID_INDEX, AUDIT_LOG_USER_ID_COLUMN,
    AUDIT_LOG_USER_ID_INDEX, AUDIT_LOGS_TABLE, create_audit_logs_action_created_id_index,
    create_audit_logs_action_created_user_index, create_audit_logs_action_index,
    create_audit_logs_base_indexes, create_audit_logs_created_at_index,
    create_audit_logs_created_id_index, create_audit_logs_entity_type_created_id_index,
    create_audit_logs_query_indexes, create_audit_logs_table,
    create_audit_logs_user_created_id_index, create_audit_logs_user_id_index,
    drop_audit_logs_table,
};
#[cfg(any(feature = "verification", feature = "external-auth-flows"))]
pub use discard::LegacyDiscard;
pub use import::{LegacyImport, LegacyImportError, LegacyImportOutcome};
pub use mail_outbox::{
    MAIL_OUTBOX_ATTEMPT_COUNT_COLUMN, MAIL_OUTBOX_CREATED_AT_COLUMN, MAIL_OUTBOX_DUE_INDEX,
    MAIL_OUTBOX_ID_COLUMN, MAIL_OUTBOX_LAST_ERROR_COLUMN, MAIL_OUTBOX_NEXT_ATTEMPT_AT_COLUMN,
    MAIL_OUTBOX_PAYLOAD_JSON_COLUMN, MAIL_OUTBOX_PROCESSING_INDEX,
    MAIL_OUTBOX_PROCESSING_STARTED_AT_COLUMN, MAIL_OUTBOX_SENT_AT_COLUMN,
    MAIL_OUTBOX_SENT_AT_INDEX, MAIL_OUTBOX_STATUS_COLUMN, MAIL_OUTBOX_TABLE,
    MAIL_OUTBOX_TEMPLATE_CODE_COLUMN, MAIL_OUTBOX_TO_ADDRESS_COLUMN, MAIL_OUTBOX_TO_NAME_COLUMN,
    MAIL_OUTBOX_UPDATED_AT_COLUMN, create_mail_outbox_due_index,
    create_mail_outbox_processing_index, create_mail_outbox_sent_at_index,
    create_mail_outbox_table, drop_mail_outbox_table,
};
pub use runtime_leases::{
    RUNTIME_LEASE_CREATED_AT_COLUMN, RUNTIME_LEASE_EXPIRES_AT_COLUMN,
    RUNTIME_LEASE_GENERATION_COLUMN, RUNTIME_LEASE_ID_COLUMN, RUNTIME_LEASE_LAST_RENEWED_AT_COLUMN,
    RUNTIME_LEASE_OWNER_ID_COLUMN, RUNTIME_LEASE_UPDATED_AT_COLUMN, RUNTIME_LEASES_TABLE,
    create_runtime_leases_table, drop_runtime_leases_table,
};
pub use scheduled_tasks::{
    SCHEDULED_TASK_CLAIM_EXPIRES_AT_COLUMN, SCHEDULED_TASK_CLAIM_OWNER_ID_COLUMN,
    SCHEDULED_TASK_CREATED_AT_COLUMN, SCHEDULED_TASK_DISPLAY_NAME_COLUMN, SCHEDULED_TASK_ID_COLUMN,
    SCHEDULED_TASK_LAST_CLAIMED_AT_COLUMN, SCHEDULED_TASK_LAST_FINISHED_AT_COLUMN,
    SCHEDULED_TASK_NAME_COLUMN, SCHEDULED_TASK_NAMESPACE_COLUMN,
    SCHEDULED_TASK_NAMESPACE_NAME_UNIQUE_INDEX, SCHEDULED_TASK_NEXT_RUN_AT_COLUMN,
    SCHEDULED_TASK_NEXT_RUN_INDEX, SCHEDULED_TASK_UPDATED_AT_COLUMN, SCHEDULED_TASKS_TABLE,
    create_scheduled_tasks_namespace_name_unique_index, create_scheduled_tasks_next_run_index,
    create_scheduled_tasks_table, drop_scheduled_tasks_table,
};
pub use system_config::{
    SYSTEM_CONFIG_CATEGORY_COLUMN, SYSTEM_CONFIG_DESCRIPTION_COLUMN, SYSTEM_CONFIG_ID_COLUMN,
    SYSTEM_CONFIG_IS_SENSITIVE_COLUMN, SYSTEM_CONFIG_KEY_COLUMN, SYSTEM_CONFIG_KEY_UNIQUE_INDEX,
    SYSTEM_CONFIG_NAMESPACE_COLUMN, SYSTEM_CONFIG_REQUIRES_RESTART_COLUMN,
    SYSTEM_CONFIG_SOURCE_COLUMN, SYSTEM_CONFIG_TABLE, SYSTEM_CONFIG_UPDATED_AT_COLUMN,
    SYSTEM_CONFIG_UPDATED_BY_COLUMN, SYSTEM_CONFIG_VALUE_COLUMN, SYSTEM_CONFIG_VALUE_TYPE_COLUMN,
    SYSTEM_CONFIG_VISIBILITY_COLUMN, create_system_config_key_unique_index,
    create_system_config_table, drop_system_config_table,
};
