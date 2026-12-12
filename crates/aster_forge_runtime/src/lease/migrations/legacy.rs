//! The legacy (pre-`aster_forge_`) `runtime_leases` table and its import into
//! `aster_forge_runtime_leases` (feature `migrations`).
//!
//! **Frozen.** Before Forge owned the table in its own migration set, products created
//! `runtime_leases` in their own migrations with builders Forge exported. This module keeps
//! those builders and names byte for byte (a test pins their SQL on every backend) for two uses:
//!
//! - products' **already shipped** migrations, which keep producing the legacy table they always
//!   produced (only their import path changed, to this module); and
//! - the source shape of [`import`], which moves the rows into `aster_forge_runtime_leases`.
//!
//! Never change anything here, and never use the builders in new migrations.
//!
//! **Adoption.** Leases are short-lived state: the adoption migration usually calls
//! `import().discard(manager)`, which drops the legacy table without copying (the adoption
//! release stops every old instance, so no holder survives); `import().run(manager)` copies the
//! rows instead. See `aster_forge_db_migration::legacy` for the guarantees of the import and the
//! hard cutover the adoption release needs.
//!
//! TODO(1.0): this module keeps the frozen legacy `runtime_leases` builders and their import for
//! products' shipped migrations, together with `aster_forge_db_migration::legacy`; remove when
//! every product has squashed its migration history into a baseline (#399).

#![expect(
    clippy::disallowed_methods,
    reason = "frozen legacy DDL: these builders reproduce the products' released tables byte for byte, raw column types included (#713)"
)]

use aster_forge_db_migration::legacy::LegacyImport;
use sea_orm_migration::sea_orm::DatabaseBackend;
use sea_orm_migration::sea_orm::sea_query::{
    Alias, ColumnDef, Table, TableCreateStatement, TableDropStatement,
};

/// Runtime lease table name.
pub const RUNTIME_LEASES_TABLE: &str = "runtime_leases";
/// Runtime lease identifier column name.
pub const RUNTIME_LEASE_ID_COLUMN: &str = "lease_id";
/// Runtime lease owner column name.
pub const RUNTIME_LEASE_OWNER_ID_COLUMN: &str = "owner_id";
/// Runtime lease expiry column name.
pub const RUNTIME_LEASE_EXPIRES_AT_COLUMN: &str = "expires_at";
/// Runtime lease last-renewed column name.
pub const RUNTIME_LEASE_LAST_RENEWED_AT_COLUMN: &str = "last_renewed_at";
/// Runtime lease created-at column name.
pub const RUNTIME_LEASE_CREATED_AT_COLUMN: &str = "created_at";
/// Runtime lease updated-at column name.
pub const RUNTIME_LEASE_UPDATED_AT_COLUMN: &str = "updated_at";
/// Runtime lease generation (fencing token) column name.
pub const RUNTIME_LEASE_GENERATION_COLUMN: &str = "generation";

/// Builds the original `runtime_leases` table creation statement (without `generation`).
///
/// Frozen: shipped product migrations call it. The Forge table is
/// `aster_forge_runtime_leases`, created by the Forge migrations.
#[must_use]
pub fn create_runtime_leases_table(backend: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(runtime_leases_table())
        .if_not_exists()
        .col(
            ColumnDef::new(runtime_lease_id())
                .string_len(191)
                .not_null()
                .primary_key(),
        )
        .col(
            ColumnDef::new(runtime_lease_owner_id())
                .string_len(191)
                .not_null(),
        )
        .col(utc_datetime_column(backend, runtime_lease_expires_at()).not_null())
        .col(utc_datetime_column(backend, runtime_lease_last_renewed_at()).not_null())
        .col(utc_datetime_column(backend, runtime_lease_created_at()).not_null())
        .col(utc_datetime_column(backend, runtime_lease_updated_at()).not_null())
        .to_owned()
}

/// Builds the shared `runtime_leases` table drop statement.
#[must_use]
pub fn drop_runtime_leases_table() -> TableDropStatement {
    Table::drop()
        .table(runtime_leases_table())
        .if_exists()
        .to_owned()
}

/// `runtime_leases` into `aster_forge_runtime_leases`. Leases are short-lived: prefer
/// [`LegacyImport::discard`] (the adoption release stops every old instance, so no holder
/// survives). The `generation` column is copied when the legacy table has it.
#[must_use]
pub fn import() -> LegacyImport {
    LegacyImport::new(
        RUNTIME_LEASES_TABLE,
        super::names::TABLE,
        &[
            RUNTIME_LEASE_ID_COLUMN,
            RUNTIME_LEASE_OWNER_ID_COLUMN,
            RUNTIME_LEASE_EXPIRES_AT_COLUMN,
            RUNTIME_LEASE_LAST_RENEWED_AT_COLUMN,
            RUNTIME_LEASE_CREATED_AT_COLUMN,
            RUNTIME_LEASE_UPDATED_AT_COLUMN,
        ],
        &[RUNTIME_LEASE_ID_COLUMN],
    )
    .optional_columns(&[RUNTIME_LEASE_GENERATION_COLUMN])
}

fn runtime_leases_table() -> Alias {
    Alias::new(RUNTIME_LEASES_TABLE)
}

fn runtime_lease_id() -> Alias {
    Alias::new(RUNTIME_LEASE_ID_COLUMN)
}

fn runtime_lease_owner_id() -> Alias {
    Alias::new(RUNTIME_LEASE_OWNER_ID_COLUMN)
}

fn runtime_lease_expires_at() -> Alias {
    Alias::new(RUNTIME_LEASE_EXPIRES_AT_COLUMN)
}

fn runtime_lease_last_renewed_at() -> Alias {
    Alias::new(RUNTIME_LEASE_LAST_RENEWED_AT_COLUMN)
}

fn runtime_lease_created_at() -> Alias {
    Alias::new(RUNTIME_LEASE_CREATED_AT_COLUMN)
}

fn runtime_lease_updated_at() -> Alias {
    Alias::new(RUNTIME_LEASE_UPDATED_AT_COLUMN)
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
