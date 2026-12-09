//! [`assert_forge_identifiers`]: the identifiers a Forge entry builds at run time, read from its
//! statement builders (a catalog cannot show an over-long name: `PostgreSQL` truncates it
//! silently).
//!
//! The table and index names an entry declares are checked at compile time ([`ForgeTableName`],
//! [`ForgeIndex`]); what is left is what the entry's builders produce when they run: column names,
//! and the names `PostgreSQL` derives from them.
//!
//! [`ForgeTableName`]: crate::ForgeTableName
//! [`ForgeIndex`]: crate::ForgeIndex

use sea_orm_migration::sea_orm::DatabaseBackend;

use crate::forge::identifier::FORGE_IDENTIFIER_MAX_LEN;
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
    /// Every identifier an entry's builders produce at run time or make `PostgreSQL` derive.
    pub trait Identifiers {
        fn identifiers(&self) -> Vec<String>;
    }
}

/// Asserts that every identifier `entry`'s statement builders produce at run time fits
/// `PostgreSQL`'s 63-byte limit (and so `MySQL`'s 64), on every backend (read from the builders,
/// never from rendered SQL, where a quoted default could pass for a name): the column names, and
/// the names `PostgreSQL` derives from them, `<table>_<column>_seq` for each auto-increment column
/// and `<table>_<column>_key` for each column-level unique constraint, plus any index or foreign
/// key the create statement declares inline. For an [`AddForgeColumns`] entry: the columns it adds.
/// Names are chosen to fit; nothing may rely on truncation.
///
/// The table name, its `<table>_pkey`, the Forge prefixes and the entry's index names are checked
/// at compile time when the entry constant is built ([`crate::ForgeTableName`],
/// [`crate::ForgeIndex`]).
///
/// # Panics
///
/// When an identifier is too long.
pub fn assert_forge_identifiers(entry: &impl ForgeEntry) {
    for name in entry.identifiers() {
        assert!(
            name.len() <= FORGE_IDENTIFIER_MAX_LEN,
            "{name} is {} bytes",
            name.len()
        );
    }
}

impl sealed::Identifiers for AddForgeColumns {
    fn identifiers(&self) -> Vec<String> {
        BACKENDS
            .into_iter()
            .flat_map(|backend| self.columns(backend))
            .map(|column| column.name().to_owned())
            .collect()
    }
}

impl sealed::Identifiers for CreateForgeTable {
    fn identifiers(&self) -> Vec<String> {
        forge_identifiers(self)
    }
}

/// Every identifier `entry`'s create statement produces or makes `PostgreSQL` derive.
fn forge_identifiers(entry: &CreateForgeTable) -> Vec<String> {
    let table = entry.table();
    let mut names = Vec::new();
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
    names
}

#[cfg(test)]
mod tests;
