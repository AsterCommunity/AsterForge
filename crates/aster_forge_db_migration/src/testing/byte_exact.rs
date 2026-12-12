//! [`assert_byte_exact_keys`]: no product key column compares case- or accent-insensitively on
//! `MySQL` by accident.

use std::collections::BTreeSet;

use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};

use crate::forge::ddl::MYSQL_BYTE_EXACT as BYTE_EXACT;

/// Asserts that on `MySQL` every string column of a unique index or primary key of `db`'s
/// tables is byte-exact (`utf8mb4_0900_bin`, what `ddl::binary_key` and
/// [`crate::ByteExactColumns`] give it), except the `(table, column)` pairs in `allowed`, and
/// that every allowed pair is still such a column and not byte-exact, so the list only shrinks.
/// Forge's tables (`aster_forge_*`, checked by Forge) and `SeaORM`'s history table
/// (`seaql_migrations`) are left out. Does nothing on `SQLite` and `PostgreSQL`, whose default
/// collations already compare bytes. Run it in a product's schema test on its migrated `MySQL`
/// database.
///
/// Names are compared without ASCII case, as `MySQL` compares them.
///
/// # Panics
///
/// Lists every key column that is not byte-exact and not allowed, and every stale allowed
/// pair; also when the catalog query fails.
pub async fn assert_byte_exact_keys(db: &DatabaseConnection, allowed: &[(&str, &str)]) {
    if db.get_database_backend() != DatabaseBackend::MySql {
        return;
    }
    let rows = db
        .query_all_raw(Statement::from_string(
            DatabaseBackend::MySql,
            "SELECT DISTINCT s.TABLE_NAME, s.COLUMN_NAME, c.COLLATION_NAME \
             FROM information_schema.STATISTICS s \
             JOIN information_schema.COLUMNS c ON c.TABLE_SCHEMA = s.TABLE_SCHEMA \
             AND c.TABLE_NAME = s.TABLE_NAME AND c.COLUMN_NAME = s.COLUMN_NAME \
             WHERE s.TABLE_SCHEMA = DATABASE() AND s.NON_UNIQUE = 0 \
             AND c.DATA_TYPE IN ('char', 'varchar', 'tinytext', 'text', 'mediumtext', 'longtext')",
        ))
        .await
        .unwrap_or_else(|error| panic!("the key columns of the catalog: {error}"));
    let mut loose = BTreeSet::new();
    for row in &rows {
        let read = |index| {
            row.try_get_by_index::<String>(index)
                .unwrap_or_else(|error| panic!("a key column of the catalog: {error}"))
        };
        let (table, column, collation) = (read(0), read(1), read(2));
        let lower = table.to_ascii_lowercase();
        if lower.starts_with("aster_forge_")
            || lower == "seaql_migrations"
            || collation == BYTE_EXACT
        {
            continue;
        }
        loose.insert((lower, column.to_ascii_lowercase()));
    }
    let allowed: BTreeSet<(String, String)> = allowed
        .iter()
        .map(|(table, column)| (table.to_ascii_lowercase(), column.to_ascii_lowercase()))
        .collect();
    let unexpected: Vec<_> = loose.difference(&allowed).collect();
    let stale: Vec<_> = allowed.difference(&loose).collect();
    assert!(
        unexpected.is_empty() && stale.is_empty(),
        "key columns that are not byte-exact (make them so with ddl::binary_key or \
         ByteExactColumns, or allow them): {unexpected:?}; allowed pairs that are no such column \
         any more (remove them): {stale:?}"
    );
}

/// Asserts that on `MySQL` each of `table`'s `columns` compares values that differ only in letter
/// case, or only in trailing spaces, as different under the collation the migration gave it: what
/// a column declared with `ddl::binary_key` does, and what a default-collation `varchar` does not.
/// The collation is read from the catalog, then each pair compared with it. Does nothing on
/// `SQLite` and `PostgreSQL`, whose default collations already compare bytes.
///
/// # Panics
///
/// Names each column whose collation folds case or pads trailing spaces, or that the catalog does
/// not list; also when a query fails.
pub async fn assert_columns_compare_bytes(db: &DatabaseConnection, table: &str, columns: &[&str]) {
    if db.get_database_backend() != DatabaseBackend::MySql {
        return;
    }
    for column in columns {
        let collation: String = db
            .query_one_raw(Statement::from_sql_and_values(
                DatabaseBackend::MySql,
                "SELECT COLLATION_NAME FROM information_schema.COLUMNS \
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? AND COLUMN_NAME = ?",
                [(*table).into(), (*column).into()],
            ))
            .await
            .unwrap_or_else(|error| panic!("{table}.{column}'s collation: {error}"))
            .unwrap_or_else(|| panic!("{table}.{column} is not in the catalog"))
            .try_get_by_index(0)
            .unwrap_or_else(|error| panic!("{table}.{column}'s collation: {error}"));
        // The collation name comes from the catalog, never from input.
        let row = db
            .query_one_raw(Statement::from_string(
                DatabaseBackend::MySql,
                format!(
                    "SELECT ('Sent' COLLATE {collation}) = 'sent', \
                     ('sent ' COLLATE {collation}) = 'sent'"
                ),
            ))
            .await
            .unwrap_or_else(|error| panic!("{table}.{column} under {collation}: {error}"))
            .unwrap_or_else(|| panic!("{table}.{column} under {collation}: no row"));
        let read = |index| {
            row.try_get_by_index::<i64>(index)
                .unwrap_or_else(|error| panic!("{table}.{column} under {collation}: {error}"))
        };
        assert_eq!(
            (read(0), read(1)),
            (0, 0),
            "{table}.{column} ({collation}) folds case or pads trailing spaces: declare it with \
             ddl::binary_key"
        );
    }
}
