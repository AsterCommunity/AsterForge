//! The checks before anything changes: the source's columns, duplicate keys in it, and
//! conflicts with rows already in the Forge table.

use std::collections::BTreeSet;

use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend};

use crate::legacy::name::ColumnName;

use super::sql::{Nulls, equal, quote, table_columns};
use super::{LegacyImport, LegacyImportError};

impl LegacyImport {
    /// The columns to copy: every expected column plus the optional ones present. Refuses a
    /// source that lacks an expected column or has one the copy would drop.
    pub(super) async fn mapped_columns<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
    ) -> Result<Vec<&'static str>, LegacyImportError> {
        // The legacy table's names and the configured ones are compared as `ColumnName`s;
        // `missing` keeps the configured spelling, `unexpected` the legacy table's.
        let present_columns = table_columns(db, backend, &self.legacy_table).await?;
        let present: BTreeSet<ColumnName<'_>> = present_columns
            .iter()
            .map(|column| ColumnName::compared(backend, column))
            .collect();
        let known: BTreeSet<ColumnName<'_>> = self
            .columns
            .iter()
            .chain(self.optional_columns)
            .copied()
            .chain(self.derived_sources())
            .map(|column| ColumnName::compared(backend, column))
            .collect();
        let missing: Vec<String> = self
            .columns
            .iter()
            .copied()
            .chain(self.derived_sources())
            .filter(|column| !present.contains(&ColumnName::compared(backend, column)))
            .map(str::to_owned)
            .collect();
        let unexpected: Vec<String> = present
            .difference(&known)
            .map(|column| column.as_str().to_owned())
            .collect();
        if !missing.is_empty() || !unexpected.is_empty() {
            return Err(LegacyImportError::ShapeMismatch {
                legacy_table: self.legacy_table.clone(),
                missing,
                unexpected,
            });
        }
        Ok(self
            .columns
            .iter()
            .chain(
                self.optional_columns
                    .iter()
                    .filter(|column| present.contains(&ColumnName::compared(backend, column))),
            )
            .copied()
            .collect())
    }

    /// Refuses legacy rows that share a unique key compared byte for byte, listing every such key:
    /// the byte-exact Forge key would refuse them halfway through the copy. A derived
    /// [`DerivedValue::Column`] or [`DerivedValue::PrefixedText`] key column is compared as
    /// derived. Rows with a `NULL` in the key never collide.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "`DatabaseBackend` is `#[non_exhaustive]`: the backends not named take the arm a backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
    )]
    pub(super) async fn check_duplicate_keys<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
    ) -> Result<(), LegacyImportError> {
        for unique in self.unique {
            // A derived key column is read from its legacy source column.
            let exact = |column: &str| {
                let value = self.source_value(backend, column);
                match backend {
                    DatabaseBackend::MySql => format!("CAST(({value}) AS BINARY)"),
                    // A legacy column may declare `NOCASE`; `GROUP BY` would follow it.
                    DatabaseBackend::Sqlite => format!("({value}) COLLATE BINARY"),
                    _ => format!("({value})"),
                }
            };
            let as_text = |column: &str| {
                let value = self.source_value(backend, column);
                match backend {
                    DatabaseBackend::MySql => {
                        format!(
                            "CAST(MIN(CAST(({value}) AS BINARY)) AS CHAR CHARACTER SET utf8mb4)"
                        )
                    }
                    _ => format!("CAST(MIN({value}) AS TEXT)"),
                }
            };
            let grouped = unique
                .iter()
                .map(|column| exact(column))
                .collect::<Vec<_>>();
            let not_null = unique
                .iter()
                .map(|column| format!("({}) IS NOT NULL", self.source_value(backend, column)))
                .collect::<Vec<_>>()
                .join(" AND ");
            let sql = format!(
                "SELECT {select} FROM {source} s WHERE {not_null} GROUP BY {group} \
                 HAVING COUNT(*) > 1 ORDER BY {group}",
                select = unique
                    .iter()
                    .map(|column| as_text(column))
                    .collect::<Vec<_>>()
                    .join(", "),
                source = quote(backend, &self.legacy_table),
                group = grouped.join(", "),
            );
            let values = db
                .query_all_raw(crate::forge::statement(backend, &sql, Vec::new()))
                .await?
                .iter()
                .map(|row| {
                    (0..unique.len())
                        .map(|index| row.try_get_by_index::<String>(index))
                        .collect::<Result<Vec<_>, _>>()
                })
                .collect::<Result<Vec<_>, _>>()?;
            if !values.is_empty() {
                return Err(LegacyImportError::DuplicateKeys {
                    legacy_table: self.legacy_table.clone(),
                    key: unique.iter().map(|column| (*column).to_owned()).collect(),
                    values,
                });
            }
        }
        Ok(())
    }

    /// Refuses legacy rows that would collide with different target rows: on a unique key with
    /// another primary key, or on the primary key with other content (an already imported row
    /// must be identical, so a rerun stays idempotent).
    pub(super) async fn check_conflicts<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
        columns: &[&'static str],
    ) -> Result<(), LegacyImportError> {
        let same_content =
            columns
                .iter()
                .map(|column| equal(backend, column, Nulls::Equal))
                .chain(self.derived.iter().filter_map(|derived| {
                    self.derived_match(backend, derived.column, Nulls::Equal)
                }))
                .collect::<Vec<_>>()
                .join(" AND ");
        let mut checks: Vec<(Vec<String>, String)> = self
            .unique
            .iter()
            .map(|unique| {
                let same_unique = unique
                    .iter()
                    .map(|column| {
                        self.derived_match(backend, column, Nulls::Distinct)
                            .unwrap_or_else(|| equal(backend, column, Nulls::Distinct))
                    })
                    .collect::<Vec<_>>()
                    .join(" AND ");
                (
                    unique.iter().map(|column| (*column).to_owned()).collect(),
                    format!("{same_unique} AND NOT ({})", self.key_match(backend)),
                )
            })
            .collect();
        checks.push((
            self.key.iter().map(|column| (*column).to_owned()).collect(),
            format!("{} AND NOT ({same_content})", self.key_match(backend)),
        ));
        for (key, collides) in checks {
            let rows = self
                .count(
                    db,
                    backend,
                    &format!(
                        "FROM {source} s WHERE EXISTS (SELECT 1 FROM {target} t WHERE {collides})",
                        source = quote(backend, &self.legacy_table),
                        target = quote(backend, self.target),
                    ),
                )
                .await?;
            if rows > 0 {
                return Err(LegacyImportError::Conflicts {
                    legacy_table: self.legacy_table.clone(),
                    target: self.target,
                    key,
                    rows,
                });
            }
        }
        Ok(())
    }
}
