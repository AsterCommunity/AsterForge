//! Column and table names compared as the backend compares identifiers.
//!
//! The import quotes every name it writes into SQL, so a configured name refers to whatever the
//! backend resolves a quoted identifier to: on `PostgreSQL` only the exact spelling (`"ACTION"` and
//! `action` are two columns), on `SQLite` and `MySQL` any ASCII case variant of a column name.
//! Every comparison of a configured name with another name (one read from the catalog, the
//! target's, a derived column's) goes through [`ColumnName`] or [`TableName`], so no comparison
//! site picks its own form.

use std::cmp::Ordering;
use std::hash::{Hash, Hasher};

use sea_orm_migration::sea_orm::DatabaseBackend;

#[cfg(test)]
mod tests;

/// A column name as the backend compares column names. It keeps the spelling it was built from,
/// for error text and generated SQL.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct ColumnName<'a>(ComparedName<'a>);

impl<'a> ColumnName<'a> {
    /// `raw` compared as `backend` compares column names.
    pub(crate) const fn compared(backend: DatabaseBackend, raw: &'a str) -> Self {
        Self(ComparedName::new(NameRule::of(backend), raw))
    }

    /// The spelling this name was built from.
    pub(crate) const fn as_str(&self) -> &'a str {
        self.0.spelling
    }
}

/// A table name as the backend compares table names. It keeps the spelling it was built from,
/// for error text and generated SQL.
///
/// On `MySQL` whether table names ignore case depends on the server (`lower_case_table_names`,
/// usually on by default on Windows and macOS, off on Linux); without asking the server, names
/// that differ only in ASCII case count as the same table there. The only comparison is the
/// same-table refusal, where that errs on the safe side: it refuses a source the server might
/// resolve to the Forge table.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct TableName<'a>(ComparedName<'a>);

impl<'a> TableName<'a> {
    /// `raw` compared as `backend` compares table names.
    pub(crate) const fn compared(backend: DatabaseBackend, raw: &'a str) -> Self {
        Self(ComparedName::new(NameRule::of(backend), raw))
    }

    /// The spelling this name was built from.
    pub(crate) const fn as_str(&self) -> &'a str {
        self.0.spelling
    }
}

/// How a backend compares quoted identifiers.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum NameRule {
    /// Byte for byte (`PostgreSQL`).
    Exact,
    /// Without ASCII case (`SQLite`, `MySQL`).
    AsciiCaseInsensitive,
}

impl NameRule {
    const fn of(backend: DatabaseBackend) -> Self {
        match backend {
            DatabaseBackend::Postgres => Self::Exact,
            // `MySQL`, `SQLite`, and any backend sea-orm adds later: refusing a name that differs
            // only in case is the conservative reading.
            _ => Self::AsciiCaseInsensitive,
        }
    }
}

/// A spelling and the rule it is compared by. `Eq`, `Hash` and `Ord` all follow the compared
/// form (the spelling, ASCII-lowercased under [`NameRule::AsciiCaseInsensitive`]) and the rule:
/// names built for different backends are never equal, so a set never treats them as one.
#[derive(Clone, Copy, Debug)]
struct ComparedName<'a> {
    spelling: &'a str,
    rule: NameRule,
}

impl<'a> ComparedName<'a> {
    const fn new(rule: NameRule, spelling: &'a str) -> Self {
        Self { spelling, rule }
    }

    /// The bytes compared: the spelling's, folded to ASCII lower case when the rule ignores case.
    fn compared_bytes(self) -> impl Iterator<Item = u8> + 'a {
        let fold = self.rule == NameRule::AsciiCaseInsensitive;
        self.spelling.bytes().map(move |byte| {
            if fold {
                byte.to_ascii_lowercase()
            } else {
                byte
            }
        })
    }
}

impl PartialEq for ComparedName<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.rule == other.rule && self.compared_bytes().eq(other.compared_bytes())
    }
}

impl Eq for ComparedName<'_> {}

impl Hash for ComparedName<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.rule.hash(state);
        for byte in self.compared_bytes() {
            state.write_u8(byte);
        }
        // Not a byte of any UTF-8 text: no name's bytes are a prefix of another's hashed input.
        state.write_u8(0xff);
    }
}

impl Ord for ComparedName<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.rule
            .cmp(&other.rule)
            .then_with(|| self.compared_bytes().cmp(other.compared_bytes()))
    }
}

impl PartialOrd for ComparedName<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
