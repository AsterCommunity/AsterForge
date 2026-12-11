//! Column helpers for the DDL of Forge entries ([`crate::CreateForgeTable`],
//! [`crate::AddForgeColumns`]), in this crate and in the domain crates that own their tables, and
//! for the product columns whose shape Forge defines ([`name_key`]). Frozen like the entries: a
//! change here would change what released entries create, so a new shape is a new helper.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

/// A UTC timestamp: `datetime(6)` on `MySQL` (microseconds, no 2038 limit), `timestamp with time
/// zone` elsewhere.
#[must_use]
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`DatabaseBackend` is `#[non_exhaustive]`: the backends not named take the arm a backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
)]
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

/// A name key column: the 16 bytes of `aster_forge_validation::name_key::NameKey` (#474), with
/// the column type of its `sea-orm` value: `binary(16)` on `MySQL`, `bytea` on `PostgreSQL`,
/// `blob(16)` on `SQLite`. A product adds it nullable, fills it with `NameKeyColumns::fill`
/// (feature `name-key`), then makes it `NOT NULL` and puts it in the unique index in place of
/// the name.
#[must_use]
pub fn name_key(column: &'static str) -> ColumnDef {
    let mut definition = ColumnDef::new(Alias::new(column));
    definition.binary_len(16);
    definition
}

/// The column type of [`timestamp`], for an [`crate::AddedColumn`]: `datetime(6)` on `MySQL`,
/// `timestamp with time zone` elsewhere.
#[must_use]
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`DatabaseBackend` is `#[non_exhaustive]`: the backends not named take the arm a backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
)]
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
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`DatabaseBackend` is `#[non_exhaustive]`: SQLite takes the arm a backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
)]
pub fn binary_key_type(backend: DatabaseBackend, length: u32) -> ColumnType {
    match backend {
        DatabaseBackend::MySql => ColumnType::custom(mysql_binary_key(length)),
        DatabaseBackend::Postgres => ColumnType::custom(postgres_binary_key(length)),
        _ => ColumnType::String(StringLen::N(length)),
    }
}

/// `MySQL`'s type for a [`binary_key`] of `length`.
fn mysql_binary_key(length: u32) -> String {
    format!("varchar({length}) CHARACTER SET utf8mb4 COLLATE {MYSQL_BYTE_EXACT}")
}

/// `MySQL`'s byte-exact collation: binary and `NO PAD`. The one spelling of it in this crate
/// (`binary_key`, `ByteExactColumns`, `testing::assert_byte_exact_keys`).
pub(crate) const MYSQL_BYTE_EXACT: &str = "utf8mb4_0900_bin";

/// `PostgreSQL`'s type for a [`binary_key`] of `length`.
fn postgres_binary_key(length: u32) -> String {
    format!("varchar({length}) COLLATE \"C\"")
}
