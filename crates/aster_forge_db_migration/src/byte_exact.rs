//! [`ByteExactColumns`]: existing `MySQL` string columns made byte-exact (`utf8mb4_0900_bin`)
//! from a product migration, keeping everything else about them.

use std::collections::BTreeSet;

use aster_forge_db::ExecuteSql as _;
use sea_orm_migration::prelude::SchemaManager;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend, QueryResult, Statement};

mod definition;
mod error;
#[cfg(test)]
mod tests;

pub use error::{ByteExactColumnsError, ByteExactProblem};

use definition::modify_clause;

/// The collation a byte-exact column gets, the type of [`crate::ddl::binary_key`]
/// (`utf8mb4_bin` pads trailing spaces, so `"a"` and `"a "` would collide in a unique index).
use crate::forge::ddl::MYSQL_BYTE_EXACT as BYTE_EXACT;

/// The longest name accepted: `PostgreSQL`'s identifier limit in bytes (`MySQL`'s is 64).
const NAME_MAX_LEN: usize = 63;

/// The string columns a product makes compare byte for byte on `MySQL`, as `SQLite` (`BINARY`)
/// and `PostgreSQL` (its deterministic default collation) already compare them.
///
/// `MySQL`'s default collation `utf8mb4_0900_ai_ci` ignores case and accents, so a unique index
/// refuses `a.txt` next to `A.txt` and a lookup of a token matches another case of it, only on
/// `MySQL`. New columns get [`crate::ddl::binary_key`]; existing ones go through this helper:
///
/// ```ignore
/// async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
///     ByteExactColumns::new()
///         .table("shares", &["token"])
///         .table("files", &["name"])
///         .prepare(manager)
///         .await?
///         .apply(manager)
///         .await?;
///     Ok(())
/// }
/// ```
///
/// [`Self::prepare`] checks the names, that every table and column exists (on every backend,
/// so a product's `SQLite` tests catch a typo), and on `MySQL` reads the catalog: a column that
/// is already `utf8mb4_0900_bin` is skipped, so a rerun is a no-op; every other column must be a
/// `utf8mb4` `char`, `varchar` or `text` column outside any foreign key, and every column of a
/// `FULLTEXT` index it is in must be listed too or already byte-exact (`MySQL` requires one
/// collation per `FULLTEXT` index). It changes nothing; a refusal names the column and the
/// [`ByteExactProblem`].
///
/// [`PreparedByteExact::apply`] runs one `ALTER TABLE` per table with pending columns, each
/// column's definition taken from `SHOW CREATE TABLE` with only its character set and collation
/// replaced, so length, nullability, default, comment, generated expression and visibility stay
/// as they were, and `MODIFY` keeps the indexes. Always `utf8mb4_0900_bin`, never `utf8mb4_bin`:
/// the latter pads trailing spaces, so `"a"` and `"a "`, distinct under the default, would
/// collide in a unique index and the `ALTER` would fail. `MySQL`'s DDL is atomic per statement
/// and cannot be rolled back: an interrupted run leaves some tables done and the rest untouched,
/// and a rerun completes it. Elsewhere `apply` does nothing.
///
/// What changes for the product on `MySQL`: `=`, `IN`, `LIKE`, `ORDER BY` and unique indexes on
/// these columns compare bytes, and `FULLTEXT` `MATCH` becomes case-sensitive. A
/// case-insensitive search over them compares a folded form (`LOWER(column) LIKE ?` with a
/// lowered pattern, or a key column such as `aster_forge_validation::name_key`). A comparison of
/// a converted column with one still `_ai_ci` (a join, `IN (SELECT ...)`) runs under the `_bin`
/// side without an error, so it turns byte-wise too. Changing the collation of an indexed column
/// rebuilds the table (`ALGORITHM=COPY`), and writes wait for the whole copy; the tables are
/// altered one after another in the same migration, so the upgrade waits for the sum of all
/// listed tables. `MariaDB` is not supported (it has no `utf8mb4_0900_bin`).
///
/// `PostgreSQL` columns are left alone: their equality is byte-wise already, and how a product
/// column sorts (by the database's locale or by bytes) is the product's choice.
#[derive(Clone, Debug, Default)]
pub struct ByteExactColumns {
    tables: Vec<(&'static str, Vec<&'static str>)>,
}

/// What [`ByteExactColumns::prepare`] found to change: on `MySQL`, the columns that are not
/// byte-exact yet, with the clause each gets; nothing elsewhere.
#[derive(Clone, Debug, Default)]
#[must_use = "nothing changes until `apply` runs"]
pub struct PreparedByteExact {
    tables: Vec<PendingTable>,
}

/// One table's pending columns and their `MODIFY COLUMN` clauses.
#[derive(Clone, Debug)]
struct PendingTable {
    table: &'static str,
    clauses: Vec<String>,
}

/// One column as `information_schema.COLUMNS` describes it.
#[derive(Clone, Debug, Eq, PartialEq)]
struct CatalogColumn {
    name: String,
    data_type: String,
    character_set: Option<String>,
    collation: Option<String>,
}

impl ByteExactColumns {
    /// No table yet; add them with [`Self::table`].
    #[must_use]
    pub const fn new() -> Self {
        Self { tables: Vec::new() }
    }

    /// Adds `table` and the columns of it that become byte-exact.
    #[must_use]
    pub fn table(mut self, table: &'static str, columns: &[&'static str]) -> Self {
        self.tables.push((table, columns.to_vec()));
        self
    }

    /// Checks everything and returns what [`PreparedByteExact::apply`] will change, as the type
    /// describes. Changes nothing.
    ///
    /// # Errors
    ///
    /// [`ByteExactColumnsError::InvalidName`], [`ByteExactColumnsError::NoColumns`],
    /// [`ByteExactColumnsError::DuplicateTable`] and [`ByteExactColumnsError::DuplicateColumn`]
    /// before any database access; [`ByteExactColumnsError::TableMissing`],
    /// [`ByteExactColumnsError::ColumnMissing`] and, on `MySQL`,
    /// [`ByteExactColumnsError::Unsupported`] from the catalog;
    /// [`ByteExactColumnsError::Database`] when a statement fails.
    pub async fn prepare(
        &self,
        manager: &SchemaManager<'_>,
    ) -> Result<PreparedByteExact, ByteExactColumnsError> {
        self.check_names()?;
        for &(table, ref columns) in &self.tables {
            if !manager.has_table(table).await? {
                return Err(ByteExactColumnsError::TableMissing { table });
            }
            for &column in columns {
                if !manager.has_column(table, column).await? {
                    return Err(ByteExactColumnsError::ColumnMissing { table, column });
                }
            }
        }
        if manager.get_database_backend() != DatabaseBackend::MySql {
            return Ok(PreparedByteExact::default());
        }
        let db = manager.get_connection();
        let mut tables = Vec::with_capacity(self.tables.len());
        for &(table, ref columns) in &self.tables {
            let clauses = pending_clauses(db, table, columns).await?;
            if !clauses.is_empty() {
                tables.push(PendingTable { table, clauses });
            }
        }
        Ok(PreparedByteExact { tables })
    }

    /// Refuses names that are not plain identifiers, no columns, a table named twice and a column
    /// named twice in its table (compared without ASCII case, as `MySQL` and `SQLite` compare
    /// them).
    fn check_names(&self) -> Result<(), ByteExactColumnsError> {
        if self.tables.is_empty() {
            return Err(ByteExactColumnsError::NoColumns);
        }
        for (index, &(table, ref columns)) in self.tables.iter().enumerate() {
            for &name in std::iter::once(&table).chain(columns) {
                if !is_plain_identifier(name) {
                    return Err(ByteExactColumnsError::InvalidName { name });
                }
            }
            if columns.is_empty() {
                return Err(ByteExactColumnsError::NoColumns);
            }
            if self
                .tables
                .get(..index)
                .unwrap_or_default()
                .iter()
                .any(|(earlier, _)| earlier.eq_ignore_ascii_case(table))
            {
                return Err(ByteExactColumnsError::DuplicateTable { table });
            }
            for (position, &column) in columns.iter().enumerate() {
                if columns
                    .get(..position)
                    .unwrap_or_default()
                    .iter()
                    .any(|earlier| earlier.eq_ignore_ascii_case(column))
                {
                    return Err(ByteExactColumnsError::DuplicateColumn { table, column });
                }
            }
        }
        Ok(())
    }
}

impl PreparedByteExact {
    /// How many columns [`Self::apply`] will alter: 0 on a rerun and on other backends.
    #[must_use]
    pub fn pending_columns(&self) -> usize {
        self.tables.iter().map(|table| table.clauses.len()).sum()
    }

    /// Alters every pending column, one `ALTER TABLE` per table, and returns how many it altered.
    ///
    /// # Errors
    ///
    /// [`ByteExactColumnsError::Database`] when an `ALTER TABLE` fails; the tables before it are
    /// done, that one and the rest are unchanged, and a rerun completes the work.
    pub async fn apply(self, manager: &SchemaManager<'_>) -> Result<usize, ByteExactColumnsError> {
        let db = manager.get_connection();
        let mut altered = 0;
        for table in &self.tables {
            db.execute_sql(&format!(
                "ALTER TABLE `{}` {}",
                table.table,
                table.clauses.join(", ")
            ))
            .await?;
            altered += table.clauses.len();
            aster_forge_logging::info!(
                table = table.table,
                columns = table.clauses.len(),
                "columns made byte-exact"
            );
        }
        Ok(altered)
    }
}

/// The `MODIFY COLUMN` clauses `columns` of `table` need, refusing a column this helper cannot
/// alter. Reads `information_schema` and `SHOW CREATE TABLE`.
async fn pending_clauses<C: ConnectionTrait>(
    db: &C,
    table: &'static str,
    columns: &[&'static str],
) -> Result<Vec<String>, ByteExactColumnsError> {
    let catalog = catalog_columns(db, table).await?;
    let foreign_keys = foreign_key_columns(db, table).await?;
    let fulltext = fulltext_indexes(db, table).await?;
    let mut pending = Vec::new();
    for &column in columns {
        let refuse = |problem| ByteExactColumnsError::Unsupported {
            table,
            column,
            problem,
        };
        let Some(found) = catalog
            .iter()
            .find(|found| found.name.eq_ignore_ascii_case(column))
        else {
            return Err(ByteExactColumnsError::ColumnMissing { table, column });
        };
        if found.collation.as_deref() == Some(BYTE_EXACT) {
            continue;
        }
        if !matches!(
            found.data_type.as_str(),
            "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext"
        ) {
            return Err(refuse(ByteExactProblem::NotAString));
        }
        if found.character_set.as_deref() != Some("utf8mb4") {
            return Err(refuse(ByteExactProblem::NotUtf8mb4));
        }
        if foreign_keys.contains(&column.to_ascii_lowercase()) {
            return Err(refuse(ByteExactProblem::ForeignKey));
        }
        let partner_left_out = fulltext
            .iter()
            .filter(|index| index.iter().any(|name| name.eq_ignore_ascii_case(column)))
            .flatten()
            .any(|partner| {
                !columns
                    .iter()
                    .any(|listed| listed.eq_ignore_ascii_case(partner))
                    && catalog
                        .iter()
                        .find(|found| found.name.eq_ignore_ascii_case(partner))
                        .is_some_and(|found| found.collation.as_deref() != Some(BYTE_EXACT))
            });
        if partner_left_out {
            return Err(refuse(ByteExactProblem::FulltextPartner));
        }
        pending.push(column);
    }
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let create = show_create_table(db, table).await?;
    pending
        .into_iter()
        .map(|column| {
            modify_clause(&create, column).ok_or(ByteExactColumnsError::Unsupported {
                table,
                column,
                problem: ByteExactProblem::DefinitionUnreadable,
            })
        })
        .collect()
}

async fn catalog_columns<C: ConnectionTrait>(
    db: &C,
    table: &str,
) -> Result<Vec<CatalogColumn>, ByteExactColumnsError> {
    let rows = query(
        db,
        "SELECT COLUMN_NAME, DATA_TYPE, CHARACTER_SET_NAME, COLLATION_NAME \
         FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?",
        table,
    )
    .await?;
    rows.iter()
        .map(|row| {
            Ok(CatalogColumn {
                name: row.try_get_by_index::<String>(0)?,
                data_type: row.try_get_by_index::<String>(1)?.to_ascii_lowercase(),
                character_set: row.try_get_by_index::<Option<String>>(2)?,
                collation: row.try_get_by_index::<Option<String>>(3)?,
            })
        })
        .collect()
}

/// The columns of `table`, lowercased, on either side of a foreign key.
async fn foreign_key_columns<C: ConnectionTrait>(
    db: &C,
    table: &str,
) -> Result<BTreeSet<String>, ByteExactColumnsError> {
    let rows = db
        .query_all_raw(Statement::from_sql_and_values(
            DatabaseBackend::MySql,
            "SELECT COLUMN_NAME FROM information_schema.KEY_COLUMN_USAGE \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? \
             AND REFERENCED_TABLE_NAME IS NOT NULL \
             UNION ALL SELECT REFERENCED_COLUMN_NAME FROM information_schema.KEY_COLUMN_USAGE \
             WHERE REFERENCED_TABLE_SCHEMA = DATABASE() AND REFERENCED_TABLE_NAME = ?",
            [table.into(), table.into()],
        ))
        .await?;
    rows.iter()
        .map(|row| Ok(row.try_get_by_index::<String>(0)?.to_ascii_lowercase()))
        .collect()
}

/// The columns of each `FULLTEXT` index of `table`.
async fn fulltext_indexes<C: ConnectionTrait>(
    db: &C,
    table: &str,
) -> Result<Vec<Vec<String>>, ByteExactColumnsError> {
    let rows = query(
        db,
        "SELECT INDEX_NAME, COLUMN_NAME FROM information_schema.STATISTICS \
         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? AND INDEX_TYPE = 'FULLTEXT' \
         ORDER BY INDEX_NAME, SEQ_IN_INDEX",
        table,
    )
    .await?;
    let mut indexes: Vec<(String, Vec<String>)> = Vec::new();
    for row in &rows {
        let index = row.try_get_by_index::<String>(0)?;
        let column = row.try_get_by_index::<String>(1)?;
        match indexes.last_mut() {
            Some((name, columns)) if *name == index => columns.push(column),
            _ => indexes.push((index, vec![column])),
        }
    }
    Ok(indexes.into_iter().map(|(_, columns)| columns).collect())
}

/// `SHOW CREATE TABLE` of `table`: the definition `MySQL` reads back as the same table.
async fn show_create_table<C: ConnectionTrait>(
    db: &C,
    table: &str,
) -> Result<String, ByteExactColumnsError> {
    let row = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::MySql,
            format!("SHOW CREATE TABLE `{table}`"),
        ))
        .await?;
    let Some(row) = row else {
        return Ok(String::new());
    };
    Ok(row.try_get_by_index::<String>(1)?)
}

async fn query<C: ConnectionTrait>(
    db: &C,
    sql: &str,
    table: &str,
) -> Result<Vec<QueryResult>, ByteExactColumnsError> {
    Ok(db
        .query_all_raw(Statement::from_sql_and_values(
            DatabaseBackend::MySql,
            sql,
            [table.into()],
        ))
        .await?)
}

/// ASCII letters, digits and underscores, not starting with a digit, 1 to 63 bytes: a name every
/// backend accepts quoted or not, which nothing can break out of.
fn is_plain_identifier(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() <= NAME_MAX_LEN
        && bytes.first().is_some_and(|first| !first.is_ascii_digit())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}
