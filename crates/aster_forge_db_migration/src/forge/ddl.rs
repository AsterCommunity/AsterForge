//! Column helpers for the DDL of Forge entries ([`crate::CreateForgeTable`],
//! [`crate::AddForgeColumns`]), in this crate and in the domain crates that own their tables.
//! Frozen like the entries: a change here would change what released entries create, so a new
//! shape is a new helper.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

/// A UTC timestamp: `datetime(6)` on `MySQL` (microseconds, no 2038 limit), `timestamp with time
/// zone` elsewhere.
#[must_use]
pub fn timestamp(backend: DatabaseBackend, column: &'static str) -> ColumnDef {
    let mut definition = ColumnDef::new(Alias::new(column));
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

/// A `varchar(length)` column compared and ordered byte for byte on every backend:
/// `utf8mb4_0900_bin` on `MySQL` (binary and `NO PAD`, unlike the case-folding default and the
/// trailing-space-padding `utf8mb4_bin`), `COLLATE "C"` on `PostgreSQL` (its default collation
/// already compares equal bytes equal, but orders by the database's locale; `C` orders by bytes,
/// and a `C` index also serves prefix `LIKE`), and `SQLite`'s default `BINARY` (#503).
#[must_use]
pub fn binary_key(backend: DatabaseBackend, column: &'static str, length: u32) -> ColumnDef {
    // The character set and collation belong to the type, before NOT NULL and PRIMARY KEY.
    ColumnDef::new_with_type(Alias::new(column), binary_key_type(backend, length))
}

/// The column type of [`timestamp`], for an [`crate::AddedColumn`]: `datetime(6)` on `MySQL`,
/// `timestamp with time zone` elsewhere.
#[must_use]
pub fn timestamp_type(backend: DatabaseBackend) -> ColumnType {
    match backend {
        DatabaseBackend::MySql => ColumnType::custom("datetime(6)"),
        _ => ColumnType::TimestampWithTimeZone,
    }
}

/// The column type of [`binary_key`], for an [`crate::AddedColumn`]: `varchar(length)` with the
/// byte-wise collation of each backend (`utf8mb4_0900_bin` on `MySQL`, `"C"` on `PostgreSQL`, the
/// default `BINARY` on `SQLite`).
#[must_use]
pub fn binary_key_type(backend: DatabaseBackend, length: u32) -> ColumnType {
    match backend {
        DatabaseBackend::MySql => ColumnType::custom(mysql_binary_key(length)),
        DatabaseBackend::Postgres => ColumnType::custom(postgres_binary_key(length)),
        _ => ColumnType::String(StringLen::N(length)),
    }
}

/// `MySQL`'s type for a [`binary_key`] of `length`.
fn mysql_binary_key(length: u32) -> String {
    format!("varchar({length}) CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin")
}

/// `PostgreSQL`'s type for a [`binary_key`] of `length`.
fn postgres_binary_key(length: u32) -> String {
    format!("varchar({length}) COLLATE \"C\"")
}
