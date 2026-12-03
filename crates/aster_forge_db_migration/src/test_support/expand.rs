//! [`assert_expand_only`]: the rendered DDL of an [`AddForgeColumns`] entry is an expand step.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

use super::sqlite_sql::tokens;
use crate::AddForgeColumns;

/// What an added column must not declare: each would break an old writer or fail on existing rows.
const FORBIDDEN: &[(&str, &str)] = &[
    ("UNIQUE", "a unique column"),
    ("PRIMARY", "a primary key"),
    ("\"auto_increment\"", "auto-increment"),
    ("AUTOINCREMENT", "auto-increment"),
    ("\"identity\"", "an identity column"),
    ("GENERATED", "a generated column"),
    ("REFERENCES", "a foreign key"),
    ("CHECK", "a check constraint"),
];

/// Asserts that `entry` only expands its table, on every backend, read from the DDL it renders:
/// each added column is nullable or `NOT NULL` with a non-null default, and declares no unique key,
/// primary key, auto-increment, identity, generation, foreign key or check. [`AddForgeColumns`]
/// cannot build anything else, and its indexes are never unique ([`crate::AddedIndex`] has no unique
/// form); this catches a column type that smuggles a constraint (`ColumnType::custom("… NOT
/// NULL")`) and a `NULL` default.
///
/// # Panics
///
/// On the first step that is not an expand step.
pub fn assert_expand_only(entry: &AddForgeColumns) {
    let table = entry.table();
    for backend in [
        DatabaseBackend::Postgres,
        DatabaseBackend::MySql,
        DatabaseBackend::Sqlite,
    ] {
        for column in entry.columns(backend) {
            let sql = render_alter(&entry.add_column_statement(&column), backend);
            let words = tokens(&sql);
            let at = |word: &str| words.iter().position(|token| token == word);
            for (word, what) in FORBIDDEN {
                assert!(
                    at(word).is_none(),
                    "{table}.{} adds {what} ({backend:?}): {sql}",
                    column.name()
                );
            }
            let not_null = words.windows(2).any(|pair| pair == ["NOT", "NULL"]);
            let default = at("DEFAULT").and_then(|index| words.get(index + 1));
            assert!(
                default.is_none_or(|value| value != "NULL"),
                "{table}.{} has a NULL default ({backend:?}): {sql}",
                column.name()
            );
            assert!(
                !not_null || default.is_some(),
                "{table}.{} is NOT NULL without a default ({backend:?}): {sql}",
                column.name()
            );
        }
    }
}

fn render_alter(statement: &TableAlterStatement, backend: DatabaseBackend) -> String {
    match backend {
        DatabaseBackend::Postgres => statement.to_string(PostgresQueryBuilder),
        DatabaseBackend::MySql => statement.to_string(MysqlQueryBuilder),
        _ => statement.to_string(SqliteQueryBuilder),
    }
}

#[cfg(test)]
mod tests {
    use sea_orm_migration::prelude::*;
    use sea_orm_migration::sea_orm::DatabaseBackend;

    use super::assert_expand_only;
    use crate::{AddForgeColumns, AddedColumn, AddedIndex};

    const TABLE: &str = "aster_forge_t";

    fn safe(backend: DatabaseBackend) -> Vec<AddedColumn> {
        vec![
            AddedColumn::nullable("note", ColumnType::Text),
            AddedColumn::with_default("status", ColumnType::String(StringLen::N(16)), "new"),
            AddedColumn::with_default("tries", ColumnType::Integer, 0),
            AddedColumn::with_default("enabled", ColumnType::Boolean, false),
            AddedColumn::nullable("seen_at", crate::ddl::timestamp_type(backend)),
            AddedColumn::nullable("key", crate::ddl::binary_key_type(backend, 64)),
        ]
    }

    fn status_index() -> Vec<AddedIndex> {
        vec![AddedIndex::new("idx_aster_forge_t_status", &["status"])]
    }

    fn no_indexes() -> Vec<AddedIndex> {
        Vec::new()
    }

    #[test]
    fn nullable_and_constant_defaults_are_expand_steps() {
        assert_expand_only(&AddForgeColumns::new("m1", TABLE, safe, status_index));
    }

    fn rejected(columns: fn(DatabaseBackend) -> Vec<AddedColumn>) -> bool {
        let entry = AddForgeColumns::new("m1", TABLE, columns, no_indexes);
        std::panic::catch_unwind(|| assert_expand_only(&entry)).is_err()
    }

    #[test]
    fn a_smuggled_constraint_or_a_null_default_is_refused() {
        assert!(rejected(|_| vec![AddedColumn::nullable(
            "k",
            ColumnType::custom("varchar(8) NOT NULL")
        )]));
        assert!(rejected(|_| vec![AddedColumn::nullable(
            "k",
            ColumnType::custom("varchar(8) UNIQUE")
        )]));
        assert!(rejected(|_| vec![AddedColumn::nullable(
            "k",
            ColumnType::custom("bigint PRIMARY KEY")
        )]));
        assert!(rejected(|_| vec![AddedColumn::nullable(
            "k",
            ColumnType::custom("bigint AUTO_INCREMENT")
        )]));
        assert!(rejected(|_| vec![AddedColumn::nullable(
            "k",
            ColumnType::custom("integer CHECK (k > 0)")
        )]));
        assert!(rejected(|_| vec![AddedColumn::nullable(
            "k",
            ColumnType::custom("bigint REFERENCES aster_forge_p (id)")
        )]));
        assert!(rejected(|_| vec![AddedColumn::nullable(
            "k",
            ColumnType::custom("text GENERATED ALWAYS AS ('x') STORED")
        )]));
        assert!(rejected(|_| vec![AddedColumn::with_default(
            "k",
            ColumnType::Text,
            Option::<String>::None
        )]));
        // Content of a default is content, not a keyword.
        assert!(!rejected(|_| vec![AddedColumn::with_default(
            "k",
            ColumnType::String(StringLen::N(32)),
            "UNIQUE NOT NULL CHECK"
        )]));
    }

    #[test]
    fn identifiers_of_an_add_entry_are_checked() {
        let entry = AddForgeColumns::new("m1", TABLE, safe, status_index);
        crate::test_support::assert_forge_identifiers(&entry);
        let bad_index = AddForgeColumns::new("m1", TABLE, safe, || {
            vec![AddedIndex::new("idx_product_status", &["status"])]
        });
        assert!(
            std::panic::catch_unwind(|| crate::test_support::assert_forge_identifiers(&bad_index))
                .is_err()
        );
        let long = AddForgeColumns::new(
            "m1",
            TABLE,
            |_| {
                vec![AddedColumn::nullable(
                    "a_column_name_that_is_far_too_long_for_postgres_and_mysql_identifiers",
                    ColumnType::Text,
                )]
            },
            no_indexes,
        );
        assert!(
            std::panic::catch_unwind(|| crate::test_support::assert_forge_identifiers(&long))
                .is_err()
        );
        let product = AddForgeColumns::new("m1", "product_t", safe, no_indexes);
        assert!(
            std::panic::catch_unwind(|| crate::test_support::assert_forge_identifiers(&product))
                .is_err()
        );
    }
}
