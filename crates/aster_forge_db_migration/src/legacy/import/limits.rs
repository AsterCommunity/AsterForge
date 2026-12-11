//! The byte limits of the Forge table's columns: legacy values longer than the Forge table stores.

use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend, DbErr};

use crate::legacy::name::ColumnName;

use super::sql::quote;
use super::{LegacyImport, LegacyImportError};

/// The most bytes the Forge table stores in `column`, a column the import copies or derives in
/// SQL ([`super::DerivedValue::Column`], [`super::DerivedValue::PrefixedText`]), measured as the
/// import writes it. A legacy table may hold longer values (a `PostgreSQL` or `SQLite` `text` has no `MySQL` cap):
/// the import refuses them before anything changes ([`LegacyImportError::TooLong`]), naming each
/// row by its `named_by` column (also copied or derived), so the operator shortens them instead of
/// the copy truncating or the Forge store refusing them later. A limit naming a column the import
/// does not map is refused ([`LegacyImportError::UnmappedByteLimit`]); one on an optional column
/// the legacy table lacks has nothing to measure.
///
/// Used by `aster_forge_config::system::legacy::import()` for the config value.
#[derive(Clone, Copy, Debug)]
pub struct ByteLimit {
    /// The copied column.
    pub column: &'static str,
    /// The most bytes it stores.
    pub max_bytes: usize,
    /// The column naming a row to the operator (its key).
    pub named_by: &'static str,
}

/// A legacy value over its [`ByteLimit`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OversizedValue {
    /// The row's [`ByteLimit::named_by`] value, as text.
    pub row: String,
    /// The value's length in bytes.
    pub bytes: usize,
}

impl LegacyImport {
    /// Refuses a [`ByteLimit`] naming a column this import neither copies nor derives in SQL
    /// (optional columns count as copied, present or not).
    pub(super) fn check_limits_mapped(
        &self,
        backend: DatabaseBackend,
    ) -> Result<(), LegacyImportError> {
        let copied = |column: &str| {
            let column = ColumnName::compared(backend, column);
            self.columns
                .iter()
                .chain(self.optional_columns)
                .any(|mapped| ColumnName::compared(backend, mapped) == column)
        };
        for limit in self.limits {
            for column in [limit.column, limit.named_by] {
                if !copied(column) && self.derived_in_sql(backend, column).is_none() {
                    return Err(LegacyImportError::UnmappedByteLimit {
                        legacy_table: self.legacy_table.clone(),
                        column,
                    });
                }
            }
        }
        Ok(())
    }

    /// Refuses legacy values over their [`ByteLimit`], listing every one per column, ordered by
    /// the naming column. Each value is measured as the copy writes it (a derived column as
    /// derived); a limit on an optional column absent from `columns` (the copied ones) is skipped.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "`DatabaseBackend` is `#[non_exhaustive]`: the backends not named take the arm a backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
    )]
    #[expect(
        clippy::map_err_ignore,
        reason = "`DbErr::Custom` carries text only, and the conversion's one failure is the negative length the text names"
    )]
    pub(super) async fn check_byte_limits<C: ConnectionTrait>(
        &self,
        db: &C,
        backend: DatabaseBackend,
        columns: &[&'static str],
    ) -> Result<(), LegacyImportError> {
        let available = |column: &str| {
            self.derived_in_sql(backend, column).is_some()
                || columns.iter().any(|copied| {
                    ColumnName::compared(backend, copied) == ColumnName::compared(backend, column)
                })
        };
        for limit in self
            .limits
            .iter()
            .filter(|limit| available(limit.column) && available(limit.named_by))
        {
            let value = self.source_value(backend, limit.column);
            let named = self.source_value(backend, limit.named_by);
            let (bytes, name) = match backend {
                DatabaseBackend::Postgres => (
                    format!("CAST(octet_length({value}) AS BIGINT)"),
                    format!("CAST({named} AS TEXT)"),
                ),
                DatabaseBackend::MySql => (
                    format!("LENGTH({value})"),
                    format!("CAST({named} AS CHAR CHARACTER SET utf8mb4)"),
                ),
                _ => (
                    format!("length(CAST({value} AS BLOB))"),
                    format!("CAST({named} AS TEXT)"),
                ),
            };
            let sql = format!(
                "SELECT {name}, {bytes} FROM {source} s WHERE {bytes} > {max} ORDER BY 1",
                source = quote(backend, &self.legacy_table),
                max = limit.max_bytes,
            );
            let values = db
                .query_all_raw(crate::forge::statement(backend, &sql, Vec::new()))
                .await?
                .iter()
                .map(|row| {
                    let bytes: i64 = row.try_get_by_index(1)?;
                    Ok(OversizedValue {
                        row: row.try_get_by_index(0)?,
                        bytes: usize::try_from(bytes)
                            .map_err(|_| DbErr::Custom(format!("negative length {bytes}")))?,
                    })
                })
                .collect::<Result<Vec<_>, DbErr>>()?;
            if !values.is_empty() {
                return Err(LegacyImportError::TooLong {
                    legacy_table: self.legacy_table.clone(),
                    target: self.target,
                    column: limit.column,
                    named_by: limit.named_by,
                    max_bytes: limit.max_bytes,
                    values,
                });
            }
        }
        Ok(())
    }
}
