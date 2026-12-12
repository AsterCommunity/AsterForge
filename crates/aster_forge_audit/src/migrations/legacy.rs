//! The legacy (pre-`aster_forge_`) `audit_logs` table and its import into
//! `aster_forge_audit_logs` (feature `migrations`).
//!
//! **Frozen.** Before Forge owned the table in its own migration set, products created
//! `audit_logs` in their own migrations with builders Forge exported. This module keeps those
//! builders and names byte for byte (a test pins their SQL on every backend) for two uses:
//!
//! - products' **already shipped** migrations, which keep producing the legacy table they always
//!   produced (only their import path changed, to this module); and
//! - the source shape of [`import`], which moves the rows into `aster_forge_audit_logs`.
//!
//! Never change anything here, and never use the builders in new migrations.
//!
//! **Adoption.** A product adopts the Forge table with one ordinary product migration appended to
//! its own list (it runs after the Forge migrations, which `run_product_migrations` always runs
//! first): `import().run(manager)` copies the rows, keeping their ids, and drops the legacy
//! table; on a fresh install the legacy migration creates an empty table and the import drops
//! it. Legacy rows have no idempotency key: the copy gives each the key `legacy:<id>` and the
//! request digest of the row's content, without altering the legacy table ([`import`]). See
//! `aster_forge_db_migration::legacy` for the guarantees of the import and the hard cutover the
//! adoption release needs.
//!
//! TODO(1.0): this module keeps the frozen legacy `audit_logs` builders and their import for
//! products' shipped migrations, together with `aster_forge_db_migration::legacy`; remove when
//! every product has squashed its migration history into a baseline (#399).

#![expect(
    clippy::disallowed_methods,
    reason = "frozen legacy DDL: these builders reproduce the products' released tables byte for byte, raw column types included (#713)"
)]

use aster_forge_db_migration::legacy::{DerivedColumn, DerivedValue, LegacyImport};
use sea_orm_migration::sea_orm::sea_query::{
    Alias, ColumnDef, Index, IndexCreateStatement, Table, TableCreateStatement, TableDropStatement,
};
use sea_orm_migration::sea_orm::{DatabaseBackend, DbErr, QueryResult};

use super::names;
use crate::store::digest::{RequestFields, request_digest};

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

/// `audit_logs` into `aster_forge_audit_logs`, ids kept (on `PostgreSQL` the id sequence moves
/// past them). Call [`LegacyImport::run`] from a product migration;
/// [`LegacyImport::from_table`] reads another legacy table name.
///
/// Legacy rows have no idempotency key or request digest, and the legacy table is never altered:
/// the copy derives both. The key is `legacy:<id>`, computed by the database, so the import's
/// checks refuse a legacy row whose key a product already used for another row before anything
/// is written. The digest covers the row's content (every column but `id` and `created_at`), the
/// same function the store applies to a create, computed by Forge (`SQLite` has no SHA-256) and
/// stored in the copy transaction.
#[must_use]
pub fn import() -> LegacyImport {
    LegacyImport::new(
        AUDIT_LOGS_TABLE,
        names::TABLE,
        &[
            AUDIT_LOG_ID_COLUMN,
            AUDIT_LOG_USER_ID_COLUMN,
            AUDIT_LOG_ACTION_COLUMN,
            AUDIT_LOG_ENTITY_TYPE_COLUMN,
            AUDIT_LOG_ENTITY_ID_COLUMN,
            AUDIT_LOG_ENTITY_NAME_COLUMN,
            AUDIT_LOG_DETAILS_COLUMN,
            AUDIT_LOG_IP_ADDRESS_COLUMN,
            AUDIT_LOG_USER_AGENT_COLUMN,
            AUDIT_LOG_CREATED_AT_COLUMN,
        ],
        &[AUDIT_LOG_ID_COLUMN],
    )
    .unique_keys(&[&[names::IDEMPOTENCY_KEY]])
    .serial(AUDIT_LOG_ID_COLUMN)
    .derived_columns(&[
        DerivedColumn {
            column: names::IDEMPOTENCY_KEY,
            value: DerivedValue::PrefixedText {
                prefix: LEGACY_IDEMPOTENCY_KEY_PREFIX,
                from: AUDIT_LOG_ID_COLUMN,
            },
        },
        DerivedColumn {
            column: names::REQUEST_DIGEST,
            value: DerivedValue::ComputedBytes {
                from: &[
                    AUDIT_LOG_USER_ID_COLUMN,
                    AUDIT_LOG_ACTION_COLUMN,
                    AUDIT_LOG_ENTITY_TYPE_COLUMN,
                    AUDIT_LOG_ENTITY_ID_COLUMN,
                    AUDIT_LOG_ENTITY_NAME_COLUMN,
                    AUDIT_LOG_DETAILS_COLUMN,
                    AUDIT_LOG_IP_ADDRESS_COLUMN,
                    AUDIT_LOG_USER_AGENT_COLUMN,
                ],
                compute: legacy_request_digest,
            },
        },
    ])
}

/// The prefix of the idempotency key an imported legacy row gets: `legacy:<id>`.
pub const LEGACY_IDEMPOTENCY_KEY_PREFIX: &str = "legacy:";

/// The request digest of one legacy row, the same function the store applies to a create.
fn legacy_request_digest(row: &QueryResult) -> Result<Vec<u8>, DbErr> {
    let user_id: i64 = row.try_get("", AUDIT_LOG_USER_ID_COLUMN)?;
    let action: String = row.try_get("", AUDIT_LOG_ACTION_COLUMN)?;
    let entity_type: String = row.try_get("", AUDIT_LOG_ENTITY_TYPE_COLUMN)?;
    let entity_id: Option<i64> = row.try_get("", AUDIT_LOG_ENTITY_ID_COLUMN)?;
    let entity_name: Option<String> = row.try_get("", AUDIT_LOG_ENTITY_NAME_COLUMN)?;
    let details: Option<String> = row.try_get("", AUDIT_LOG_DETAILS_COLUMN)?;
    let ip_address: Option<String> = row.try_get("", AUDIT_LOG_IP_ADDRESS_COLUMN)?;
    let user_agent: Option<String> = row.try_get("", AUDIT_LOG_USER_AGENT_COLUMN)?;
    Ok(request_digest(&RequestFields {
        user_id,
        action: &action,
        entity_type: &entity_type,
        entity_id,
        entity_name: entity_name.as_deref(),
        details: details.as_deref(),
        ip_address: ip_address.as_deref(),
        user_agent: user_agent.as_deref(),
    })
    .to_vec())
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

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`DatabaseBackend` is `#[non_exhaustive]`: the backends not named take the arm a backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
)]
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
