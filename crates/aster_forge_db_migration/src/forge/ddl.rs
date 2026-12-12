//! Column helpers for the DDL of Forge entries ([`crate::CreateForgeTable`],
//! [`crate::AddForgeColumns`]), in this crate and in the domain crates that own their tables, and
//! for the product columns whose shape Forge defines ([`name_key`]). Frozen like the entries: a
//! change here would change what released entries create, so a new shape is a new helper.
//!
//! Text columns come in size classes, each with its limit per backend (#713):
//!
//! | helper | `MySQL` | `PostgreSQL` | `SQLite` |
//! | --- | --- | --- | --- |
//! | [`binary_key`]`(n)`, compared | `varchar(n)`, `n` characters, byte-exact | `varchar(n)`, `n` characters, `"C"` | not enforced |
//! | [`short_text`]`(n)`, free text | `varchar(n)`, `n` characters (`n` ≤ 16,383 under `utf8mb4`; every `varchar` of a row shares its 65,535-byte limit at up to 4 bytes per character) | `varchar(n)`, `n` characters | not enforced |
//! | [`large_text`], free text and JSON | `mediumtext`, 16,777,215 bytes | `text`, 1 GB | `text`, 1,000,000,000 bytes (`SQLITE_MAX_LENGTH`) |
//!
//! `MySQL` strict mode refuses a value over its column's limit (it never cuts it), and
//! `PostgreSQL` refuses NUL in any text column: a store writes free text through
//! `aster_forge_utils::text::FreeText`, and refuses a payload over its documented limit before the
//! write.
//!
//! Clippy refuses `ColumnDef`'s raw type builders (`text`, `string`, `string_len`, `char`,
//! `char_len`, `json`, `json_binary`) and sea-orm-migration's `schema` shorthands that call them
//! (`string`, `text`, `char`, `json`, `json_binary` and their `_len`, `_null`, `_uniq` forms;
//! `clippy.toml`'s aster-automation managed block, which products receive too, #713): a column's type
//! comes from one of these helpers. A column that must keep a
//! raw type (a frozen legacy builder, a decided exception) carries an `#[expect]` with its reason.
//! The helpers build through `ColumnDef::new_with_type`, which the rule does not cover, nor
//! `custom`: review flags a raw type built that way outside this module.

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

/// A free-text column of at most `max_chars` characters: `varchar(max_chars)` on every backend,
/// in the database's default collation (not compared; a compared column is a [`binary_key`]).
/// `MySQL` and `PostgreSQL` count characters and refuse a longer value; `SQLite` stores it. The
/// store cuts what it writes to `max_chars` (`FreeText::chars`).
#[must_use]
pub fn short_text(column: &'static str, max_chars: u32) -> ColumnDef {
    ColumnDef::new_with_type(
        Alias::new(column),
        ColumnType::String(StringLen::N(max_chars)),
    )
}

/// A text column for free text and JSON up to 16 MiB on every backend: `mediumtext` on `MySQL`
/// (whose `text` holds 65,535 bytes, and whose strict mode refuses a longer value), `text`
/// elsewhere. The store refuses or cuts values over its own documented limit below it.
///
/// Nullable unless the caller adds `.not_null()`: a product migration that adds a JSON column,
/// backfills it and then makes it `NOT NULL` takes this column for the first step (the
/// final schema's column with its portable default is
/// [`crate::json_text_column_for_final_schema`]).
///
/// `column` is any [`IntoIden`], unlike the other size classes' `&'static str`: product migrations
/// name their columns with `DeriveIden` enums, and the backfill step above is one of them
/// (`AsterDrive`'s `m20260606_000001_add_external_auth_provider_options` passes
/// `ExternalAuthProviders::Options`), while Forge's own entries pass string constants (which are
/// `IntoIden` too).
#[must_use]
pub fn large_text<T: IntoIden>(backend: DatabaseBackend, column: T) -> ColumnDef {
    ColumnDef::new_with_type(column, large_text_type(backend))
}

/// The column type of [`large_text`], for an [`crate::AddedColumn`]: `mediumtext` on `MySQL`,
/// `text` elsewhere.
#[must_use]
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`DatabaseBackend` is `#[non_exhaustive]`: the backends not named take the arm a backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
)]
pub fn large_text_type(backend: DatabaseBackend) -> ColumnType {
    match backend {
        DatabaseBackend::MySql => ColumnType::custom("mediumtext"),
        _ => ColumnType::Text,
    }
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
