#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
#![expect(
    clippy::disallowed_methods,
    reason = "test fixture tables: raw column types on purpose (#713)"
)]

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::{assert_forge_identifiers, forge_identifiers};
use crate::{AddForgeColumns, AddedColumn, CreateForgeTable, ForgeTableName};

/// 58 bytes: `<table>_pkey` is exactly 63, the longest table `ForgeTableName` accepts.
const LONG_TABLE: ForgeTableName =
    ForgeTableName::new("aster_forge_0123456789012345678901234567890123456789012345");
/// 40 bytes.
const MID_TABLE: ForgeTableName = ForgeTableName::new("aster_forge_0123456789012345678901234567");

fn without_serial(_: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(LONG_TABLE.as_str()))
        .col(
            ColumnDef::new(Alias::new("k"))
                .string_len(8)
                .not_null()
                .primary_key(),
        )
        .to_owned()
}

fn with_long_serial(_: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new(MID_TABLE.as_str()))
        .col(
            ColumnDef::new(Alias::new("row_identifier_value"))
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .to_owned()
}

fn with_quoted_default(_: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new("aster_forge_quoted"))
        .col(
            ColumnDef::new(Alias::new("id"))
                .big_integer()
                .not_null()
                .primary_key(),
        )
        .col(
            ColumnDef::new(Alias::new("note"))
                .string_len(255)
                .not_null()
                .default(format!("\"{}\"", "x".repeat(70))),
        )
        .to_owned()
}

fn with_long_inline_index(_: DatabaseBackend) -> TableCreateStatement {
    Table::create()
        .table(Alias::new("aster_forge_inline"))
        .col(
            ColumnDef::new(Alias::new("id"))
                .big_integer()
                .not_null()
                .primary_key(),
        )
        .col(ColumnDef::new(Alias::new("k")).string_len(8).not_null())
        .index(
            Index::create()
                .name(format!("idx_aster_forge_inline_{}", "k".repeat(41)))
                .col(Alias::new("k"))
                .unique(),
        )
        .to_owned()
}

#[test]
fn identifier_limits_follow_the_sequence_postgres_derives() {
    // No auto-increment column: no sequence; the 63-byte `<table>_pkey` is checked at compile
    // time.
    let entry = CreateForgeTable::new("m1", LONG_TABLE, without_serial, &[]);
    let names = forge_identifiers(&entry);
    assert!(
        !names.iter().any(|name| name.ends_with("_seq")),
        "{names:?}"
    );
    assert_forge_identifiers(&entry);

    // The sequence is named after the real column: 40 + 1 + 20 + 4 = 65 bytes.
    let serial = CreateForgeTable::new("m1", MID_TABLE, with_long_serial, &[]);
    let sequence = format!("{}_row_identifier_value_seq", MID_TABLE.as_str());
    assert_eq!(sequence.len(), 65);
    assert!(forge_identifiers(&serial).contains(&sequence));
    assert!(
        std::panic::catch_unwind(|| assert_forge_identifiers(&serial)).is_err(),
        "{sequence} is over the limit"
    );
}

#[test]
fn indexes_declared_inside_the_create_statement_are_checked() {
    let entry = CreateForgeTable::new(
        "m1",
        ForgeTableName::new("aster_forge_inline"),
        with_long_inline_index,
        &[],
    );
    let long = format!("idx_aster_forge_inline_{}", "k".repeat(41));
    assert_eq!(long.len(), 64);
    assert!(forge_identifiers(&entry).contains(&long));
    assert!(
        std::panic::catch_unwind(|| assert_forge_identifiers(&entry)).is_err(),
        "{long} is over the limit"
    );
}

#[test]
fn a_quoted_string_in_a_default_is_not_an_identifier() {
    let entry = CreateForgeTable::new(
        "m1",
        ForgeTableName::new("aster_forge_quoted"),
        with_quoted_default,
        &[],
    );
    let names = forge_identifiers(&entry);
    assert!(names.iter().all(|name| !name.contains("xxx")), "{names:?}");
    assert_forge_identifiers(&entry);
}

fn long_column(_: DatabaseBackend) -> Vec<AddedColumn> {
    vec![AddedColumn::nullable(
        String::leak("c".repeat(64)),
        ColumnType::Text,
    )]
}

fn short_column(_: DatabaseBackend) -> Vec<AddedColumn> {
    vec![AddedColumn::nullable("origin", ColumnType::Text)]
}

#[test]
fn added_columns_are_checked() {
    let table = ForgeTableName::new("aster_forge_t");
    assert_eq!(long_column(DatabaseBackend::Sqlite)[0].name().len(), 64);
    let long = AddForgeColumns::new("m1", table, long_column, &[]);
    assert!(std::panic::catch_unwind(|| assert_forge_identifiers(&long)).is_err());
    assert_forge_identifiers(&AddForgeColumns::new("m1", table, short_column, &[]));
}
