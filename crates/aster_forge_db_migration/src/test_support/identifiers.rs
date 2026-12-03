//! [`assert_forge_identifiers`]: every identifier a Forge entry creates, read from its statement
//! builders (a catalog cannot show an over-long name: `PostgreSQL` truncates it silently).

use sea_orm_migration::sea_orm::DatabaseBackend;

use crate::{AddForgeColumns, CreateForgeTable};

const BACKENDS: [DatabaseBackend; 3] = [
    DatabaseBackend::Postgres,
    DatabaseBackend::MySql,
    DatabaseBackend::Sqlite,
];

/// A Forge migration entry: [`CreateForgeTable`] or [`AddForgeColumns`]. Sealed.
pub trait ForgeEntry: sealed::Identifiers {}

impl ForgeEntry for CreateForgeTable {}
impl ForgeEntry for AddForgeColumns {}

mod sealed {
    /// Every identifier an entry creates or makes `PostgreSQL` derive; panics on a missing prefix.
    pub trait Identifiers {
        fn identifiers(&self) -> Vec<String>;
    }
}

/// `PostgreSQL`'s identifier limit in bytes (`MySQL`'s is 64).
const IDENTIFIER_LIMIT: usize = 63;

/// Asserts that every identifier `entry` creates fits `PostgreSQL`'s 63-byte limit (and so
/// `MySQL`'s 64): the table, column and index names, read from the statement builders on every
/// backend (never from rendered SQL, where a quoted default could pass for a name), and the names
/// `PostgreSQL` derives itself: `<table>_pkey`, `<table>_<column>_seq` for each auto-increment
/// column and `<table>_<column>_key` for each column-level unique constraint, plus the history
/// table's. The table starts with `aster_forge_` and every index with `idx_aster_forge_`. Names are
/// chosen to fit; nothing may rely on truncation. For an [`AddForgeColumns`] entry: its table, the
/// columns and the indexes it adds.
///
/// # Panics
///
/// When an identifier is too long or lacks the Forge prefix.
pub fn assert_forge_identifiers(entry: &impl ForgeEntry) {
    for name in entry.identifiers() {
        assert!(
            name.len() <= IDENTIFIER_LIMIT,
            "{name} is {} bytes",
            name.len()
        );
    }
}

fn forge_table(table: &'static str) -> &'static str {
    assert!(
        table.starts_with("aster_forge_"),
        "{table} has the Forge prefix"
    );
    table
}

fn forge_index(name: &str) -> String {
    assert!(
        name.starts_with("idx_aster_forge_"),
        "{name} has the Forge prefix"
    );
    name.to_owned()
}

impl sealed::Identifiers for AddForgeColumns {
    fn identifiers(&self) -> Vec<String> {
        let mut names = vec![forge_table(self.table()).to_owned()];
        for backend in BACKENDS {
            names.extend(
                self.columns(backend)
                    .iter()
                    .map(|column| column.name().to_owned()),
            );
        }
        for index in self.indexes() {
            names.push(forge_index(index.name()));
            names.extend(index.columns().iter().map(|column| (*column).to_owned()));
        }
        names
    }
}

impl sealed::Identifiers for CreateForgeTable {
    fn identifiers(&self) -> Vec<String> {
        forge_identifiers(self)
    }
}

/// Every identifier `entry` creates or makes `PostgreSQL` derive; panics on a missing prefix.
fn forge_identifiers(entry: &CreateForgeTable) -> Vec<String> {
    let table = forge_table(entry.table());
    let mut names = vec![
        table.to_owned(),
        crate::FORGE_MIGRATION_TABLE.to_owned(),
        format!("{}_pkey", crate::FORGE_MIGRATION_TABLE),
        format!("{table}_pkey"),
    ];
    for backend in BACKENDS {
        let create = entry.create_statement(backend);
        // Indexes and foreign keys declared inside the create statement are named too.
        for index in create.get_indexes() {
            let spec = index.get_index_spec();
            names.extend(spec.get_name().map(str::to_owned));
            names.extend(spec.get_column_names());
        }
        for foreign_key in create.get_foreign_key_create_stmts() {
            names.extend(foreign_key.get_foreign_key().get_name().map(str::to_owned));
        }
        for column in create.get_columns() {
            let name = column.get_column_name();
            let spec = column.get_column_spec();
            if spec.auto_increment {
                names.push(format!("{table}_{name}_seq"));
            }
            if spec.unique {
                names.push(format!("{table}_{name}_key"));
            }
            names.push(name);
        }
    }
    for (name, index) in entry.index_statements() {
        names.push(forge_index(name));
        let spec = index.get_index_spec();
        names.extend(spec.get_name().map(str::to_owned));
        names.extend(spec.get_column_names());
    }
    names
}

#[cfg(test)]
mod tests {
    use sea_orm_migration::prelude::*;
    use sea_orm_migration::sea_orm::DatabaseBackend;

    use super::{CreateForgeTable, IDENTIFIER_LIMIT, assert_forge_identifiers, forge_identifiers};

    /// 58 bytes: `<table>_pkey` is exactly 63.
    const LONG_TABLE: &str = "aster_forge_0123456789012345678901234567890123456789012345";
    /// 40 bytes.
    const MID_TABLE: &str = "aster_forge_0123456789012345678901234567";

    fn without_serial(_: DatabaseBackend) -> TableCreateStatement {
        Table::create()
            .table(Alias::new(LONG_TABLE))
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
            .table(Alias::new(MID_TABLE))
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

    fn no_indexes() -> Vec<(&'static str, IndexCreateStatement)> {
        Vec::new()
    }

    #[test]
    fn identifier_limits_follow_the_sequence_postgres_derives() {
        assert_eq!(LONG_TABLE.len() + "_pkey".len(), IDENTIFIER_LIMIT);
        // No auto-increment column: no sequence, and the 63-byte primary key name fits.
        let names = forge_identifiers(&CreateForgeTable::new(
            "m1",
            LONG_TABLE,
            without_serial,
            no_indexes,
        ));
        assert!(
            !names.iter().any(|name| name.ends_with("_seq")),
            "{names:?}"
        );
        assert_forge_identifiers(&CreateForgeTable::new(
            "m1",
            LONG_TABLE,
            without_serial,
            no_indexes,
        ));

        // The sequence is named after the real column: 40 + 1 + 20 + 4 = 65 bytes.
        let serial = CreateForgeTable::new("m1", MID_TABLE, with_long_serial, no_indexes);
        let sequence = format!("{MID_TABLE}_row_identifier_value_seq");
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
            "aster_forge_inline",
            with_long_inline_index,
            no_indexes,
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
        let entry =
            CreateForgeTable::new("m1", "aster_forge_quoted", with_quoted_default, no_indexes);
        let names = forge_identifiers(&entry);
        assert!(names.iter().all(|name| !name.contains("xxx")), "{names:?}");
        assert_forge_identifiers(&entry);
    }
}
