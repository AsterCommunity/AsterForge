//! Frozen legacy `audit_logs` schema builders (see the [`super`] module docs).

use sea_orm_migration::sea_orm::DatabaseBackend;
use sea_orm_migration::sea_orm::sea_query::{
    Alias, ColumnDef, Index, IndexCreateStatement, Table, TableCreateStatement, TableDropStatement,
};

/// Audit log table name.
pub const AUDIT_LOGS_TABLE: &str = "audit_logs";
/// Stable row id column.
pub const AUDIT_LOG_ID_COLUMN: &str = "id";
/// Actor user id column. System events use `0`.
pub const AUDIT_LOG_USER_ID_COLUMN: &str = "user_id";
/// Stable action wire value column.
pub const AUDIT_LOG_ACTION_COLUMN: &str = "action";
/// Target entity type column.
pub const AUDIT_LOG_ENTITY_TYPE_COLUMN: &str = "entity_type";
/// Optional target entity id column.
pub const AUDIT_LOG_ENTITY_ID_COLUMN: &str = "entity_id";
/// Optional target entity display name column.
pub const AUDIT_LOG_ENTITY_NAME_COLUMN: &str = "entity_name";
/// Optional product-owned JSON detail column.
pub const AUDIT_LOG_DETAILS_COLUMN: &str = "details";
/// Optional client IP column.
pub const AUDIT_LOG_IP_ADDRESS_COLUMN: &str = "ip_address";
/// Optional user-agent column.
pub const AUDIT_LOG_USER_AGENT_COLUMN: &str = "user_agent";
/// Row creation timestamp column.
pub const AUDIT_LOG_CREATED_AT_COLUMN: &str = "created_at";

/// Index name for created-at scans.
pub const AUDIT_LOG_CREATED_AT_INDEX: &str = "idx_audit_logs_created_at";
/// Index name for action filtering.
pub const AUDIT_LOG_ACTION_INDEX: &str = "idx_audit_logs_action";
/// Index name for user filtering.
pub const AUDIT_LOG_USER_ID_INDEX: &str = "idx_audit_logs_user_id";
/// Index name for action/time/user activity aggregation.
pub const AUDIT_LOG_ACTION_CREATED_USER_INDEX: &str = "idx_audit_logs_action_created_user";
/// Index name for cursor scans by created-at/id.
pub const AUDIT_LOG_CREATED_ID_INDEX: &str = "idx_audit_logs_created_id";
/// Index name for user cursor scans.
pub const AUDIT_LOG_USER_CREATED_ID_INDEX: &str = "idx_audit_logs_user_created_id";
/// Index name for action cursor scans.
pub const AUDIT_LOG_ACTION_CREATED_ID_INDEX: &str = "idx_audit_logs_action_created_id";
/// Index name for entity-type cursor scans.
pub const AUDIT_LOG_ENTITY_TYPE_CREATED_ID_INDEX: &str = "idx_audit_logs_entity_type_created_id";

const AUDIT_LOG_ACTION_MAX_LEN: u32 = 64;
const AUDIT_LOG_ENTITY_TYPE_MAX_LEN: u32 = 64;

/// Builds the shared `audit_logs` table creation statement.
#[must_use]
pub fn create_audit_logs_table(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(audit_logs_table())
        .if_not_exists()
        .col(
            ColumnDef::new(audit_log_id())
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(
            ColumnDef::new(audit_log_user_id())
                .big_integer()
                .not_null()
                .default(0),
        )
        .col(
            ColumnDef::new(audit_log_action())
                .string_len(AUDIT_LOG_ACTION_MAX_LEN)
                .not_null(),
        )
        .col(
            ColumnDef::new(audit_log_entity_type())
                .string_len(AUDIT_LOG_ENTITY_TYPE_MAX_LEN)
                .not_null(),
        )
        .col(ColumnDef::new(audit_log_entity_id()).big_integer().null())
        .col(
            ColumnDef::new(audit_log_entity_name())
                .string_len(255)
                .null(),
        )
        .col(ColumnDef::new(audit_log_details()).text().null())
        .col(
            ColumnDef::new(audit_log_ip_address())
                .string_len(128)
                .null(),
        )
        .col(
            ColumnDef::new(audit_log_user_agent())
                .string_len(512)
                .null(),
        )
        .col(utc_datetime_column(backend, audit_log_created_at()).not_null())
        .to_owned()
}

/// Builds the shared `audit_logs` table drop statement.
#[must_use]
pub fn drop_audit_logs_table() -> TableDropStatement {
    Table::drop()
        .table(audit_logs_table())
        .if_exists()
        .to_owned()
}

/// Builds the created-at index.
#[must_use]
pub fn create_audit_logs_created_at_index() -> IndexCreateStatement {
    Index::create()
        .name(AUDIT_LOG_CREATED_AT_INDEX)
        .table(audit_logs_table())
        .col(audit_log_created_at())
        .if_not_exists()
        .to_owned()
}

/// Builds the action index.
#[must_use]
pub fn create_audit_logs_action_index() -> IndexCreateStatement {
    Index::create()
        .name(AUDIT_LOG_ACTION_INDEX)
        .table(audit_logs_table())
        .col(audit_log_action())
        .if_not_exists()
        .to_owned()
}

/// Builds the user id index.
#[must_use]
pub fn create_audit_logs_user_id_index() -> IndexCreateStatement {
    Index::create()
        .name(AUDIT_LOG_USER_ID_INDEX)
        .table(audit_logs_table())
        .col(audit_log_user_id())
        .if_not_exists()
        .to_owned()
}

/// Builds the action/created/user activity index.
#[must_use]
pub fn create_audit_logs_action_created_user_index() -> IndexCreateStatement {
    Index::create()
        .name(AUDIT_LOG_ACTION_CREATED_USER_INDEX)
        .table(audit_logs_table())
        .col(audit_log_action())
        .col(audit_log_created_at())
        .col(audit_log_user_id())
        .if_not_exists()
        .to_owned()
}

/// Builds the created-at/id cursor index.
#[must_use]
pub fn create_audit_logs_created_id_index() -> IndexCreateStatement {
    Index::create()
        .name(AUDIT_LOG_CREATED_ID_INDEX)
        .table(audit_logs_table())
        .col(audit_log_created_at())
        .col(audit_log_id())
        .if_not_exists()
        .to_owned()
}

/// Builds the user/created-at/id cursor index.
#[must_use]
pub fn create_audit_logs_user_created_id_index() -> IndexCreateStatement {
    Index::create()
        .name(AUDIT_LOG_USER_CREATED_ID_INDEX)
        .table(audit_logs_table())
        .col(audit_log_user_id())
        .col(audit_log_created_at())
        .col(audit_log_id())
        .if_not_exists()
        .to_owned()
}

/// Builds the action/created-at/id cursor index.
#[must_use]
pub fn create_audit_logs_action_created_id_index() -> IndexCreateStatement {
    Index::create()
        .name(AUDIT_LOG_ACTION_CREATED_ID_INDEX)
        .table(audit_logs_table())
        .col(audit_log_action())
        .col(audit_log_created_at())
        .col(audit_log_id())
        .if_not_exists()
        .to_owned()
}

/// Builds the entity-type/created-at/id cursor index.
#[must_use]
pub fn create_audit_logs_entity_type_created_id_index() -> IndexCreateStatement {
    Index::create()
        .name(AUDIT_LOG_ENTITY_TYPE_CREATED_ID_INDEX)
        .table(audit_logs_table())
        .col(audit_log_entity_type())
        .col(audit_log_created_at())
        .col(audit_log_id())
        .if_not_exists()
        .to_owned()
}

/// Returns the base index builders used by the current shared schema.
#[must_use]
pub fn create_audit_logs_base_indexes() -> [IndexCreateStatement; 3] {
    [
        create_audit_logs_created_at_index(),
        create_audit_logs_action_index(),
        create_audit_logs_user_id_index(),
    ]
}

/// Returns the optional activity/query index builders used by admin views.
#[must_use]
pub fn create_audit_logs_query_indexes() -> [IndexCreateStatement; 5] {
    [
        create_audit_logs_action_created_user_index(),
        create_audit_logs_created_id_index(),
        create_audit_logs_user_created_id_index(),
        create_audit_logs_action_created_id_index(),
        create_audit_logs_entity_type_created_id_index(),
    ]
}

fn audit_logs_table() -> Alias {
    Alias::new(AUDIT_LOGS_TABLE)
}

fn audit_log_id() -> Alias {
    Alias::new(AUDIT_LOG_ID_COLUMN)
}

fn audit_log_user_id() -> Alias {
    Alias::new(AUDIT_LOG_USER_ID_COLUMN)
}

fn audit_log_action() -> Alias {
    Alias::new(AUDIT_LOG_ACTION_COLUMN)
}

fn audit_log_entity_type() -> Alias {
    Alias::new(AUDIT_LOG_ENTITY_TYPE_COLUMN)
}

fn audit_log_entity_id() -> Alias {
    Alias::new(AUDIT_LOG_ENTITY_ID_COLUMN)
}

fn audit_log_entity_name() -> Alias {
    Alias::new(AUDIT_LOG_ENTITY_NAME_COLUMN)
}

fn audit_log_details() -> Alias {
    Alias::new(AUDIT_LOG_DETAILS_COLUMN)
}

fn audit_log_ip_address() -> Alias {
    Alias::new(AUDIT_LOG_IP_ADDRESS_COLUMN)
}

fn audit_log_user_agent() -> Alias {
    Alias::new(AUDIT_LOG_USER_AGENT_COLUMN)
}

fn audit_log_created_at() -> Alias {
    Alias::new(AUDIT_LOG_CREATED_AT_COLUMN)
}

fn utc_datetime_column(backend: DatabaseBackend, column: Alias) -> ColumnDef {
    let mut definition = ColumnDef::new(column);
    match backend {
        DatabaseBackend::MySql => {
            definition.custom(Alias::new("datetime(6)"));
        }
        _ => {
            definition.timestamp_with_time_zone();
        }
    }
    definition
}
