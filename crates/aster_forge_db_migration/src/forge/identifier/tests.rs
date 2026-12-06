use std::panic::catch_unwind;

use sea_orm_migration::prelude::*;

use super::{FORGE_IDENTIFIER_MAX_LEN, ForgeIndex, ForgeTableName};

/// A name of `length` bytes starting with `prefix`.
fn name_of(prefix: &str, length: usize) -> &'static str {
    let mut name = prefix.to_owned();
    while name.len() < length {
        name.push('x');
    }
    String::leak(name)
}

#[test]
fn a_table_name_and_its_pkey_fit_63_bytes() {
    // 58 + `_pkey` = 63 passes; 59 + `_pkey` = 64 fails.
    let longest = name_of("aster_forge_", 58);
    assert_eq!(format!("{longest}_pkey").len(), FORGE_IDENTIFIER_MAX_LEN);
    assert_eq!(ForgeTableName::new(longest).as_str(), longest);
    let over = name_of("aster_forge_", 59);
    assert!(catch_unwind(|| ForgeTableName::new(over)).is_err());
}

#[test]
fn a_table_name_has_the_forge_prefix() {
    for name in [
        "audit_logs",
        "aster_forge",
        "aster_forge_",
        "Aster_forge_t",
        "x_aster_forge_t",
    ] {
        assert!(
            catch_unwind(|| ForgeTableName::new(name)).is_err(),
            "{name}"
        );
    }
    assert_eq!(
        ForgeTableName::new("aster_forge_t").as_str(),
        "aster_forge_t"
    );
}

#[test]
fn an_index_name_fits_63_bytes() {
    let longest = name_of("idx_aster_forge_", 63);
    assert_eq!(ForgeIndex::new(longest, &["k"]).name(), longest);
    let over = name_of("idx_aster_forge_", 64);
    assert!(catch_unwind(|| ForgeIndex::new(over, &["k"])).is_err());
}

#[test]
fn an_index_has_the_forge_prefix_and_named_columns() {
    for name in [
        "idx_audit_logs_created_at",
        "idx_aster_forge_",
        "aster_forge_t_k",
    ] {
        assert!(
            catch_unwind(|| ForgeIndex::new(name, &["k"])).is_err(),
            "{name}"
        );
    }
    assert!(catch_unwind(|| ForgeIndex::new("idx_aster_forge_t_k", &[])).is_err());
    assert!(catch_unwind(|| ForgeIndex::new("idx_aster_forge_t_k", &[""])).is_err());
    let longest_column: &'static [&'static str] = Vec::leak(vec![name_of("c", 63)]);
    assert_eq!(
        ForgeIndex::new("idx_aster_forge_t_k", longest_column).columns(),
        longest_column
    );
    let over_column: &'static [&'static str] = Vec::leak(vec![name_of("c", 64)]);
    assert!(catch_unwind(|| ForgeIndex::new("idx_aster_forge_t_k", over_column)).is_err());
}

#[test]
fn an_index_statement_carries_its_name_columns_and_uniqueness() {
    let table = ForgeTableName::new("aster_forge_t");
    let plain = ForgeIndex::new("idx_aster_forge_t_a_b", &["a", "b"]);
    let unique = plain.unique();
    assert!(!plain.is_unique());
    assert!(unique.is_unique());
    for (index, sql) in [
        (
            plain,
            r#"CREATE INDEX IF NOT EXISTS "idx_aster_forge_t_a_b" ON "aster_forge_t" ("a", "b")"#,
        ),
        (
            unique,
            r#"CREATE UNIQUE INDEX IF NOT EXISTS "idx_aster_forge_t_a_b" ON "aster_forge_t" ("a", "b")"#,
        ),
    ] {
        assert_eq!(index.statement(table).to_string(PostgresQueryBuilder), sql);
    }
}
