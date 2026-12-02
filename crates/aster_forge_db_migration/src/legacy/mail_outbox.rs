//! Frozen legacy `mail_outbox` schema builders (see the [`super`] module docs).

use sea_orm_migration::sea_orm::DatabaseBackend;
use sea_orm_migration::sea_orm::sea_query::{
    Alias, ColumnDef, Index, IndexCreateStatement, Table, TableCreateStatement, TableDropStatement,
};

/// Mail outbox table name.
pub const MAIL_OUTBOX_TABLE: &str = "mail_outbox";
/// Stable row id column.
pub const MAIL_OUTBOX_ID_COLUMN: &str = "id";
/// Template code column.
pub const MAIL_OUTBOX_TEMPLATE_CODE_COLUMN: &str = "template_code";
/// Recipient email address column.
pub const MAIL_OUTBOX_TO_ADDRESS_COLUMN: &str = "to_address";
/// Optional recipient display name column.
pub const MAIL_OUTBOX_TO_NAME_COLUMN: &str = "to_name";
/// Stored template payload JSON column.
pub const MAIL_OUTBOX_PAYLOAD_JSON_COLUMN: &str = "payload_json";
/// Dispatch status column.
pub const MAIL_OUTBOX_STATUS_COLUMN: &str = "status";
/// Delivery attempt count column.
pub const MAIL_OUTBOX_ATTEMPT_COUNT_COLUMN: &str = "attempt_count";
/// Next delivery attempt timestamp column.
pub const MAIL_OUTBOX_NEXT_ATTEMPT_AT_COLUMN: &str = "next_attempt_at";
/// Processing claim timestamp column.
pub const MAIL_OUTBOX_PROCESSING_STARTED_AT_COLUMN: &str = "processing_started_at";
/// Sent timestamp column.
pub const MAIL_OUTBOX_SENT_AT_COLUMN: &str = "sent_at";
/// Last delivery error column.
pub const MAIL_OUTBOX_LAST_ERROR_COLUMN: &str = "last_error";
/// Row creation timestamp column.
pub const MAIL_OUTBOX_CREATED_AT_COLUMN: &str = "created_at";
/// Row update timestamp column.
pub const MAIL_OUTBOX_UPDATED_AT_COLUMN: &str = "updated_at";
/// Index name for due-row dispatch scans.
pub const MAIL_OUTBOX_DUE_INDEX: &str = "idx_mail_outbox_due";
/// Index name for stale-processing recovery scans.
pub const MAIL_OUTBOX_PROCESSING_INDEX: &str = "idx_mail_outbox_processing";
/// Index name for sent-row retention scans.
pub const MAIL_OUTBOX_SENT_AT_INDEX: &str = "idx_mail_outbox_sent_at";

const MAIL_TEMPLATE_CODE_MAX_LEN: u32 = 64;

/// Builds the shared `mail_outbox` table creation statement.
#[must_use]
pub fn create_mail_outbox_table(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(mail_outbox_table())
        .if_not_exists()
        .col(
            ColumnDef::new(mail_outbox_id())
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(
            ColumnDef::new(mail_outbox_template_code())
                .string_len(MAIL_TEMPLATE_CODE_MAX_LEN)
                .not_null(),
        )
        .col(
            ColumnDef::new(mail_outbox_to_address())
                .string_len(255)
                .not_null(),
        )
        .col(ColumnDef::new(mail_outbox_to_name()).string_len(255).null())
        .col(ColumnDef::new(mail_outbox_payload_json()).text().not_null())
        .col(
            ColumnDef::new(mail_outbox_status())
                .string_len(16)
                .not_null(),
        )
        .col(
            ColumnDef::new(mail_outbox_attempt_count())
                .integer()
                .not_null()
                .default(0),
        )
        .col(utc_datetime_column(backend, mail_outbox_next_attempt_at()).not_null())
        .col(utc_datetime_column(backend, mail_outbox_processing_started_at()).null())
        .col(utc_datetime_column(backend, mail_outbox_sent_at()).null())
        .col(ColumnDef::new(mail_outbox_last_error()).text().null())
        .col(utc_datetime_column(backend, mail_outbox_created_at()).not_null())
        .col(utc_datetime_column(backend, mail_outbox_updated_at()).not_null())
        .to_owned()
}

/// Builds the shared `mail_outbox` table drop statement.
#[must_use]
pub fn drop_mail_outbox_table() -> TableDropStatement {
    Table::drop()
        .table(mail_outbox_table())
        .if_exists()
        .to_owned()
}

/// Builds the due-row index used by dispatch polling.
#[must_use]
pub fn create_mail_outbox_due_index() -> IndexCreateStatement {
    Index::create()
        .name(MAIL_OUTBOX_DUE_INDEX)
        .table(mail_outbox_table())
        .col(mail_outbox_status())
        .col(mail_outbox_next_attempt_at())
        .col(mail_outbox_created_at())
        .if_not_exists()
        .to_owned()
}

/// Builds the processing-stale index used by dispatch recovery.
#[must_use]
pub fn create_mail_outbox_processing_index() -> IndexCreateStatement {
    Index::create()
        .name(MAIL_OUTBOX_PROCESSING_INDEX)
        .table(mail_outbox_table())
        .col(mail_outbox_status())
        .col(mail_outbox_processing_started_at())
        .col(mail_outbox_created_at())
        .if_not_exists()
        .to_owned()
}

/// Builds the sent timestamp index used by retention and admin queries.
#[must_use]
pub fn create_mail_outbox_sent_at_index() -> IndexCreateStatement {
    Index::create()
        .name(MAIL_OUTBOX_SENT_AT_INDEX)
        .table(mail_outbox_table())
        .col(mail_outbox_sent_at())
        .if_not_exists()
        .to_owned()
}

fn mail_outbox_table() -> Alias {
    Alias::new(MAIL_OUTBOX_TABLE)
}

fn mail_outbox_id() -> Alias {
    Alias::new(MAIL_OUTBOX_ID_COLUMN)
}

fn mail_outbox_template_code() -> Alias {
    Alias::new(MAIL_OUTBOX_TEMPLATE_CODE_COLUMN)
}

fn mail_outbox_to_address() -> Alias {
    Alias::new(MAIL_OUTBOX_TO_ADDRESS_COLUMN)
}

fn mail_outbox_to_name() -> Alias {
    Alias::new(MAIL_OUTBOX_TO_NAME_COLUMN)
}

fn mail_outbox_payload_json() -> Alias {
    Alias::new(MAIL_OUTBOX_PAYLOAD_JSON_COLUMN)
}

fn mail_outbox_status() -> Alias {
    Alias::new(MAIL_OUTBOX_STATUS_COLUMN)
}

fn mail_outbox_attempt_count() -> Alias {
    Alias::new(MAIL_OUTBOX_ATTEMPT_COUNT_COLUMN)
}

fn mail_outbox_next_attempt_at() -> Alias {
    Alias::new(MAIL_OUTBOX_NEXT_ATTEMPT_AT_COLUMN)
}

fn mail_outbox_processing_started_at() -> Alias {
    Alias::new(MAIL_OUTBOX_PROCESSING_STARTED_AT_COLUMN)
}

fn mail_outbox_sent_at() -> Alias {
    Alias::new(MAIL_OUTBOX_SENT_AT_COLUMN)
}

fn mail_outbox_last_error() -> Alias {
    Alias::new(MAIL_OUTBOX_LAST_ERROR_COLUMN)
}

fn mail_outbox_created_at() -> Alias {
    Alias::new(MAIL_OUTBOX_CREATED_AT_COLUMN)
}

fn mail_outbox_updated_at() -> Alias {
    Alias::new(MAIL_OUTBOX_UPDATED_AT_COLUMN)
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
