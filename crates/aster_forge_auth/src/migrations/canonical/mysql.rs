//! The `MySQL` step: making the canonical columns byte-exact (`utf8mb4_0900_bin`).

use aster_forge_db_migration::ddl;
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use sea_orm_migration::prelude::{Alias, SchemaManager, Table};

use super::{CanonicalColumnsError, MysqlColumnProblem};

/// The collation of `aster_forge_db_migration::ddl::binary_key` on `MySQL`: binary and `NO PAD`.
const BYTE_EXACT: &str = "utf8mb4_0900_bin";

/// A column to alter, with what its new definition keeps.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingColumn {
    name: &'static str,
    length: u32,
    nullable: bool,
    comment: String,
}

/// The configured columns of `table` that are not byte-exact yet, as the catalog describes them.
/// Refuses a column the new definition could not reproduce.
pub(super) async fn columns_to_alter<C: ConnectionTrait>(
    db: &C,
    table: &'static str,
    columns: Vec<&'static str>,
) -> Result<Vec<PendingColumn>, CanonicalColumnsError> {
    let rows = db
        .query_all_raw(Statement::from_sql_and_values(
            DatabaseBackend::MySql,
            "SELECT COLUMN_NAME, DATA_TYPE, CAST(CHARACTER_MAXIMUM_LENGTH AS SIGNED), \
             IS_NULLABLE, COLUMN_DEFAULT, EXTRA, COLUMN_COMMENT, COLLATION_NAME \
             FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?",
            [table.into()],
        ))
        .await?;
    let mut pending = Vec::new();
    for name in columns {
        // `check_columns_exist` found every column; MySQL compares column names without case.
        let Some(row) = rows.iter().find(|row| {
            row.try_get_by_index::<String>(0)
                .is_ok_and(|present| present.eq_ignore_ascii_case(name))
        }) else {
            return Err(CanonicalColumnsError::ColumnMissing {
                table,
                column: name,
            });
        };
        if row.try_get_by_index::<Option<String>>(7)?.as_deref() == Some(BYTE_EXACT) {
            continue;
        }
        let refuse = |problem| CanonicalColumnsError::UnsupportedMysqlColumn {
            table,
            column: name,
            problem,
        };
        let length = row.try_get_by_index::<Option<i64>>(2)?;
        let length = match (row.try_get_by_index::<String>(1)?.as_str(), length) {
            ("varchar", Some(length)) => {
                u32::try_from(length).map_err(|_| refuse(MysqlColumnProblem::NotVarchar))?
            }
            _ => return Err(refuse(MysqlColumnProblem::NotVarchar)),
        };
        if row.try_get_by_index::<Option<String>>(4)?.is_some() {
            return Err(refuse(MysqlColumnProblem::HasDefault));
        }
        if !row.try_get_by_index::<String>(5)?.is_empty() {
            return Err(refuse(MysqlColumnProblem::HasExtraAttributes));
        }
        pending.push(PendingColumn {
            name,
            length,
            nullable: row.try_get_by_index::<String>(3)? == "YES",
            comment: row.try_get_by_index::<String>(6)?,
        });
    }
    Ok(pending)
}

/// One `ALTER TABLE` giving every pending column the byte-exact type, keeping its length,
/// nullability and comment; `MODIFY` keeps its indexes. One statement, because every column of a
/// `FULLTEXT` index must share one collation.
pub(super) async fn make_byte_exact(
    manager: &SchemaManager<'_>,
    table: &'static str,
    pending: &[PendingColumn],
) -> Result<(), CanonicalColumnsError> {
    let mut alter = Table::alter();
    alter.table(Alias::new(table));
    for column in pending {
        let mut definition = ddl::binary_key(DatabaseBackend::MySql, column.name, column.length);
        if column.nullable {
            definition.null();
        } else {
            definition.not_null();
        }
        if !column.comment.is_empty() {
            definition.comment(column.comment.as_str());
        }
        alter.modify_column(definition);
    }
    manager.alter_table(alter).await?;
    Ok(())
}
