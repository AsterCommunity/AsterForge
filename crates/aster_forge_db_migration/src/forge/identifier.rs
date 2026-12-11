//! The names a Forge entry declares, checked when they are built: [`ForgeTableName`],
//! [`ForgeIndex`] and [`ForgeForeignKey`]. Their constructors are `const fn`s that assert the Forge prefix and
//! `PostgreSQL`'s 63-byte identifier limit, and every entry is a `const` item, so a name that breaks
//! a rule fails the build.

use sea_orm_migration::prelude::*;

#[cfg(test)]
mod tests;

/// `PostgreSQL`'s identifier limit in bytes (`MySQL`'s is 64): every identifier a Forge entry
/// creates, or makes `PostgreSQL` derive, fits it. Names are chosen to fit; nothing may rely on
/// `PostgreSQL` silently truncating a longer one.
pub(crate) const FORGE_IDENTIFIER_MAX_LEN: usize = 63;

/// The prefix of every Forge table.
const TABLE_PREFIX: &str = "aster_forge_";
/// The prefix of every index a Forge entry names.
const INDEX_PREFIX: &str = "idx_aster_forge_";
/// The prefix of every foreign key a Forge entry names.
const FOREIGN_KEY_PREFIX: &str = "fk_aster_forge_";
/// The suffix of the primary key constraint `PostgreSQL` names after the table.
const PRIMARY_KEY_SUFFIX: &str = "_pkey";

/// The name of a Forge table, checked when it is built: it starts with `aster_forge_`, and it and
/// the primary key constraint `PostgreSQL` names after it (`<table>_pkey`) fit 63 bytes, so the
/// table name is at most 58 bytes. Built in a `const` item (every entry is one), a name that
/// breaks a rule is a compile error; built at run time it panics.
///
/// ```
/// use aster_forge_db_migration::ForgeTableName;
///
/// const TABLE: ForgeTableName = ForgeTableName::new("aster_forge_audit_logs");
/// assert_eq!(TABLE.as_str(), "aster_forge_audit_logs");
/// ```
///
/// A table without the Forge prefix does not compile:
///
/// ```compile_fail,E0080
/// use aster_forge_db_migration::ForgeTableName;
///
/// const TABLE: ForgeTableName = ForgeTableName::new("audit_logs");
/// ```
///
/// Nor does one whose `<table>_pkey` exceeds 63 bytes (59 + 5):
///
/// ```compile_fail,E0080
/// use aster_forge_db_migration::ForgeTableName;
///
/// const TABLE: ForgeTableName =
///     ForgeTableName::new("aster_forge_01234567890123456789012345678901234567890123456");
/// ```
///
/// Sequences and column-level unique constraints `PostgreSQL` names after a column
/// (`<table>_<column>_seq`, `<table>_<column>_key`) depend on the columns the entry's create
/// statement builds at run time; `testing::assert_forge_identifiers` checks those.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ForgeTableName(&'static str);

impl ForgeTableName {
    /// `name`, checked as the type says.
    ///
    /// # Panics
    ///
    /// When `name` lacks the `aster_forge_` prefix or `<name>_pkey` exceeds 63 bytes: a compile
    /// error in a `const` item.
    #[must_use]
    pub const fn new(name: &'static str) -> Self {
        assert!(
            starts_with(name, TABLE_PREFIX) && name.len() > TABLE_PREFIX.len(),
            "a Forge table name starts with `aster_forge_`"
        );
        assert!(
            matches!(
                name.len().checked_add(PRIMARY_KEY_SUFFIX.len()),
                Some(len) if len <= FORGE_IDENTIFIER_MAX_LEN
            ),
            "a Forge table name and its `<table>_pkey` fit PostgreSQL's 63 bytes"
        );
        Self(name)
    }

    /// The name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

/// Whether an index (or, in the schema checks, a column's constraint) is unique.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Uniqueness {
    Unique,
    NotUnique,
}

/// An index a Forge entry creates: its name and its columns, checked when it is built. The name
/// starts with `idx_aster_forge_` and fits 63 bytes, and there is at least one column, each
/// fitting 63 bytes. Entries take their indexes as a `&'static` slice, which outside a `const`
/// item only a constant expression can be, so every index of an entry is checked at compile time.
///
/// ```
/// use aster_forge_db_migration::ForgeIndex;
///
/// const INDEXES: &[ForgeIndex] = &[
///     ForgeIndex::new("idx_aster_forge_audit_logs_key", &["idempotency_key"]).unique(),
///     ForgeIndex::new("idx_aster_forge_audit_logs_created_at", &["created_at"]),
/// ];
/// assert!(INDEXES[0].is_unique());
/// ```
///
/// An index without the Forge prefix does not compile:
///
/// ```compile_fail,E0080
/// use aster_forge_db_migration::ForgeIndex;
///
/// const INDEX: ForgeIndex = ForgeIndex::new("idx_audit_logs_created_at", &["created_at"]);
/// ```
///
/// Nor does one over 63 bytes:
///
/// ```compile_fail,E0080
/// use aster_forge_db_migration::ForgeIndex;
///
/// const INDEX: ForgeIndex = ForgeIndex::new(
///     "idx_aster_forge_0123456789012345678901234567890123456789012345678",
///     &["created_at"],
/// );
/// ```
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ForgeIndex {
    name: &'static str,
    columns: &'static [&'static str],
    uniqueness: Uniqueness,
}

impl ForgeIndex {
    /// A non-unique index `name` on `columns`, in order.
    ///
    /// # Panics
    ///
    /// When `name` lacks the `idx_aster_forge_` prefix or exceeds 63 bytes, or `columns` is
    /// empty or names a column over 63 bytes: a compile error in a `const` item.
    #[must_use]
    pub const fn new(name: &'static str, columns: &'static [&'static str]) -> Self {
        assert!(
            starts_with(name, INDEX_PREFIX) && name.len() > INDEX_PREFIX.len(),
            "a Forge index name starts with `idx_aster_forge_`"
        );
        assert!(
            name.len() <= FORGE_IDENTIFIER_MAX_LEN,
            "a Forge index name fits PostgreSQL's 63 bytes"
        );
        assert!(!columns.is_empty(), "a Forge index has a column");
        let mut rest = columns;
        while let [column, tail @ ..] = rest {
            assert!(
                !column.is_empty() && column.len() <= FORGE_IDENTIFIER_MAX_LEN,
                "a Forge index column name fits PostgreSQL's 63 bytes"
            );
            rest = tail;
        }
        Self {
            name,
            columns,
            uniqueness: Uniqueness::NotUnique,
        }
    }

    /// The same index, unique. An [`crate::AddForgeColumns`] entry refuses it (at compile time):
    /// a unique index over existing rows can fail on old data or reject an old writer's insert.
    #[must_use]
    pub const fn unique(self) -> Self {
        Self {
            uniqueness: Uniqueness::Unique,
            ..self
        }
    }

    /// The index name.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// The indexed columns, in order.
    #[must_use]
    pub const fn columns(&self) -> &'static [&'static str] {
        self.columns
    }

    /// Whether the index is unique.
    #[must_use]
    pub const fn is_unique(&self) -> bool {
        matches!(self.uniqueness, Uniqueness::Unique)
    }

    /// The `CREATE INDEX` statement on `table` (`IF NOT EXISTS` where the backend has it).
    pub(crate) fn statement(&self, table: ForgeTableName) -> IndexCreateStatement {
        let mut statement = Index::create();
        statement
            .name(self.name)
            .table(Alias::new(table.as_str()))
            .if_not_exists();
        for column in self.columns {
            statement.col(Alias::new(*column));
        }
        if self.uniqueness == Uniqueness::Unique {
            statement.unique();
        }
        statement
    }
}

/// A foreign key from one column of a Forge table to a column of another Forge table, always
/// `ON DELETE RESTRICT`: deleting a referenced row fails instead of removing rows its domain did
/// not ask to remove. The name starts with `fk_aster_forge_` and, like the columns, fits 63 bytes
/// (`MySQL` needs it to be unique in the database).
///
/// Declare it on the entry ([`CreateForgeTable::foreign_keys`](crate::CreateForgeTable)), and name
/// the parent's domain with [`ForgeMigrationSet::requires`](crate::ForgeMigrationSet::requires)
/// when it is another one. Give `column` an index (a delete of the parent looks it up; only
/// `MySQL` adds one itself). Once released, the parent column and its unique key are frozen.
///
/// ```
/// use aster_forge_db_migration::{ForgeForeignKey, ForgeTableName};
///
/// const PARENT: ForgeTableName = ForgeTableName::new("aster_forge_parents");
/// const KEY: ForgeForeignKey =
///     ForgeForeignKey::new("fk_aster_forge_children_parent_id", "parent_id", PARENT, "id");
/// assert_eq!(KEY.name(), "fk_aster_forge_children_parent_id");
/// ```
///
/// ```compile_fail,E0080
/// use aster_forge_db_migration::{ForgeForeignKey, ForgeTableName};
///
/// const PARENT: ForgeTableName = ForgeTableName::new("aster_forge_parents");
/// const KEY: ForgeForeignKey = ForgeForeignKey::new("children_parent", "parent_id", PARENT, "id");
/// ```
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ForgeForeignKey {
    name: &'static str,
    column: &'static str,
    parent: ForgeTableName,
    parent_column: &'static str,
}

impl ForgeForeignKey {
    /// The foreign key `name` from `column` to `parent_column` of `parent`.
    ///
    /// # Panics
    ///
    /// When `name` lacks the `fk_aster_forge_` prefix, or a name is empty or over 63 bytes: a
    /// compile error in a `const` item.
    #[must_use]
    pub const fn new(
        name: &'static str,
        column: &'static str,
        parent: ForgeTableName,
        parent_column: &'static str,
    ) -> Self {
        assert!(
            starts_with(name, FOREIGN_KEY_PREFIX) && name.len() > FOREIGN_KEY_PREFIX.len(),
            "a Forge foreign key name starts with `fk_aster_forge_`"
        );
        assert!(
            name.len() <= FORGE_IDENTIFIER_MAX_LEN,
            "a Forge foreign key name fits PostgreSQL's 63 bytes"
        );
        assert!(
            !column.is_empty()
                && column.len() <= FORGE_IDENTIFIER_MAX_LEN
                && !parent_column.is_empty()
                && parent_column.len() <= FORGE_IDENTIFIER_MAX_LEN,
            "a Forge foreign key column name fits PostgreSQL's 63 bytes"
        );
        Self {
            name,
            column,
            parent,
            parent_column,
        }
    }

    /// The constraint name.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// The referencing column.
    #[must_use]
    pub const fn column(&self) -> &'static str {
        self.column
    }

    /// The constraint of `table`, for its `CREATE TABLE`.
    pub(crate) fn statement(&self, table: &'static str) -> ForeignKeyCreateStatement {
        ForeignKey::create()
            .name(self.name)
            .from(Alias::new(table), Alias::new(self.column))
            .to(
                Alias::new(self.parent.as_str()),
                Alias::new(self.parent_column),
            )
            .on_delete(ForeignKeyAction::Restrict)
            .to_owned()
    }
}

/// `name` starts with `prefix`, byte for byte (`str::starts_with` is not a `const fn`).
const fn starts_with(name: &str, prefix: &str) -> bool {
    let (mut name, mut prefix) = (name.as_bytes(), prefix.as_bytes());
    loop {
        match (name, prefix) {
            (_, []) => return true,
            ([byte, name_rest @ ..], [expected, prefix_rest @ ..]) if *byte == *expected => {
                (name, prefix) = (name_rest, prefix_rest);
            }
            _ => return false,
        }
    }
}
