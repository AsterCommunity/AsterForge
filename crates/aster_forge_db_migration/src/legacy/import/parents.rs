//! The parents a legacy row needs before it can be copied: rows of another table its key names.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend};

use super::sql::quote;
use super::{LegacyImport, LegacyImportError};

/// A foreign key of the Forge table: its `column` names a row of `table` by `parent_column`.
/// Rows of an imported table whose parent is not there yet are refused before anything changes
/// ([`LegacyImportError::MissingParents`]), so a wrong import order is named instead of failing at
/// the first insert (`PostgreSQL`, `MySQL`) or at the end of the run (`SQLite`, which checks keys
/// after the product's migrations). Integer keys only.
#[derive(Clone, Copy, Debug)]
pub struct ParentKey {
    /// The Forge table's column (copied, or a [`super::DerivedValue::Column`]).
    pub column: &'static str,
    /// The parent table.
    pub table: &'static str,
    /// The parent table's key column.
    pub parent_column: &'static str,
}

impl LegacyImport {
    /// Refuses legacy rows whose parent is missing, listing every missing parent id per key. A
    /// missing parent table misses every parent.
    pub(super) async fn check_parents<C: ConnectionTrait>(
        &self,
        manager: &SchemaManager<'_>,
        db: &C,
        backend: DatabaseBackend,
    ) -> Result<(), LegacyImportError> {
        for parent in self.parents {
            let value = self.source_value(backend, parent.column);
            let present = manager.has_table(parent.table).await?;
            let missing = if present {
                format!(
                    " AND NOT EXISTS (SELECT 1 FROM {table} p WHERE p.{key} = {value})",
                    table = quote(backend, parent.table),
                    key = quote(backend, parent.parent_column),
                )
            } else {
                String::new()
            };
            let sql = format!(
                "SELECT DISTINCT {value} FROM {source} s WHERE {value} IS NOT NULL{missing} \
                 ORDER BY 1",
                source = quote(backend, &self.legacy_table),
            );
            let ids = db
                .query_all_raw(crate::forge::statement(backend, &sql, Vec::new()))
                .await?
                .iter()
                .map(|row| row.try_get_by_index::<i64>(0))
                .collect::<Result<Vec<_>, _>>()?;
            if !ids.is_empty() {
                return Err(LegacyImportError::MissingParents {
                    legacy_table: self.legacy_table.clone(),
                    column: parent.column,
                    parent_table: parent.table,
                    ids,
                });
            }
        }
        Ok(())
    }
}
