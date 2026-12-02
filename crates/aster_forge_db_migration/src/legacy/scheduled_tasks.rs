//! Frozen legacy `scheduled_tasks` schema builders (see the [`super`] module docs).

use sea_orm_migration::sea_orm::DatabaseBackend;
use sea_orm_migration::sea_orm::sea_query::{
    Alias, ColumnDef, Index, IndexCreateStatement, Table, TableCreateStatement, TableDropStatement,
};

/// Scheduled task table name.
pub const SCHEDULED_TASKS_TABLE: &str = "scheduled_tasks";
/// Stable row identifier column.
pub const SCHEDULED_TASK_ID_COLUMN: &str = "task_id";
/// Product namespace column.
pub const SCHEDULED_TASK_NAMESPACE_COLUMN: &str = "namespace";
/// Product task name column.
pub const SCHEDULED_TASK_NAME_COLUMN: &str = "task_name";
/// Operator-facing display name column.
pub const SCHEDULED_TASK_DISPLAY_NAME_COLUMN: &str = "display_name";
/// Next due timestamp column.
pub const SCHEDULED_TASK_NEXT_RUN_AT_COLUMN: &str = "next_run_at";
/// Current claim owner column.
pub const SCHEDULED_TASK_CLAIM_OWNER_ID_COLUMN: &str = "claim_owner_id";
/// Current claim expiry column.
pub const SCHEDULED_TASK_CLAIM_EXPIRES_AT_COLUMN: &str = "claim_expires_at";
/// Last claim timestamp column.
pub const SCHEDULED_TASK_LAST_CLAIMED_AT_COLUMN: &str = "last_claimed_at";
/// Last completion timestamp column.
pub const SCHEDULED_TASK_LAST_FINISHED_AT_COLUMN: &str = "last_finished_at";
/// Row creation timestamp column.
pub const SCHEDULED_TASK_CREATED_AT_COLUMN: &str = "created_at";
/// Row update timestamp column.
pub const SCHEDULED_TASK_UPDATED_AT_COLUMN: &str = "updated_at";
/// Unique index name for one task per namespace/name pair.
pub const SCHEDULED_TASK_NAMESPACE_NAME_UNIQUE_INDEX: &str =
    "idx_scheduled_tasks_namespace_name_unique";
/// Index name for due-time claim scans.
pub const SCHEDULED_TASK_NEXT_RUN_INDEX: &str = "idx_scheduled_tasks_next_run";

/// Builds the shared `scheduled_tasks` table creation statement.
#[must_use]
pub fn create_scheduled_tasks_table(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(scheduled_tasks_table())
        .if_not_exists()
        .col(
            ColumnDef::new(scheduled_task_id())
                .string_len(191)
                .not_null()
                .primary_key(),
        )
        .col(
            ColumnDef::new(scheduled_task_namespace())
                .string_len(64)
                .not_null(),
        )
        .col(
            ColumnDef::new(scheduled_task_name())
                .string_len(128)
                .not_null(),
        )
        .col(
            ColumnDef::new(scheduled_task_display_name())
                .string_len(191)
                .not_null(),
        )
        .col(utc_datetime_column(backend, scheduled_task_next_run_at()).not_null())
        .col(
            ColumnDef::new(scheduled_task_claim_owner_id())
                .string_len(191)
                .null(),
        )
        .col(utc_datetime_column(backend, scheduled_task_claim_expires_at()).null())
        .col(utc_datetime_column(backend, scheduled_task_last_claimed_at()).null())
        .col(utc_datetime_column(backend, scheduled_task_last_finished_at()).null())
        .col(utc_datetime_column(backend, scheduled_task_created_at()).not_null())
        .col(utc_datetime_column(backend, scheduled_task_updated_at()).not_null())
        .to_owned()
}

/// Builds the shared `scheduled_tasks` table drop statement.
#[must_use]
pub fn drop_scheduled_tasks_table() -> TableDropStatement {
    Table::drop()
        .table(scheduled_tasks_table())
        .if_exists()
        .to_owned()
}

/// Builds the unique index for one scheduled task per namespace/name pair.
#[must_use]
pub fn create_scheduled_tasks_namespace_name_unique_index() -> IndexCreateStatement {
    Index::create()
        .name(SCHEDULED_TASK_NAMESPACE_NAME_UNIQUE_INDEX)
        .table(scheduled_tasks_table())
        .col(scheduled_task_namespace())
        .col(scheduled_task_name())
        .unique()
        .if_not_exists()
        .to_owned()
}

/// Builds the due-time index used by scheduled task claim checks.
#[must_use]
pub fn create_scheduled_tasks_next_run_index() -> IndexCreateStatement {
    Index::create()
        .name(SCHEDULED_TASK_NEXT_RUN_INDEX)
        .table(scheduled_tasks_table())
        .col(scheduled_task_next_run_at())
        .if_not_exists()
        .to_owned()
}

fn scheduled_tasks_table() -> Alias {
    Alias::new(SCHEDULED_TASKS_TABLE)
}

fn scheduled_task_id() -> Alias {
    Alias::new(SCHEDULED_TASK_ID_COLUMN)
}

fn scheduled_task_namespace() -> Alias {
    Alias::new(SCHEDULED_TASK_NAMESPACE_COLUMN)
}

fn scheduled_task_name() -> Alias {
    Alias::new(SCHEDULED_TASK_NAME_COLUMN)
}

fn scheduled_task_display_name() -> Alias {
    Alias::new(SCHEDULED_TASK_DISPLAY_NAME_COLUMN)
}

fn scheduled_task_next_run_at() -> Alias {
    Alias::new(SCHEDULED_TASK_NEXT_RUN_AT_COLUMN)
}

fn scheduled_task_claim_owner_id() -> Alias {
    Alias::new(SCHEDULED_TASK_CLAIM_OWNER_ID_COLUMN)
}

fn scheduled_task_claim_expires_at() -> Alias {
    Alias::new(SCHEDULED_TASK_CLAIM_EXPIRES_AT_COLUMN)
}

fn scheduled_task_last_claimed_at() -> Alias {
    Alias::new(SCHEDULED_TASK_LAST_CLAIMED_AT_COLUMN)
}

fn scheduled_task_last_finished_at() -> Alias {
    Alias::new(SCHEDULED_TASK_LAST_FINISHED_AT_COLUMN)
}

fn scheduled_task_created_at() -> Alias {
    Alias::new(SCHEDULED_TASK_CREATED_AT_COLUMN)
}

fn scheduled_task_updated_at() -> Alias {
    Alias::new(SCHEDULED_TASK_UPDATED_AT_COLUMN)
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
