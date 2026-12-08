//! The catalog query of the schema check: every table of a set, with its columns, in one
//! statement, so the whole check sees one state of the catalog.

use std::collections::HashSet;

use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

use super::{SchemaGap, TableSpec};
use crate::DbError;

/// What unqualified SQL resolves a table name to.
enum Resolved {
    /// Nothing.
    Missing,
    /// A view, index, sequence or virtual table: a store writes rows, so it needs a table.
    NotATable,
    /// An ordinary (or partitioned) table and its columns; a table can have none.
    Table(HashSet<String>),
}

/// The gaps of `tables` (distinct names), in their order. Each table resolves exactly as
/// unqualified SQL resolves it: the connection's `search_path` on `PostgreSQL`, the current
/// database on `MySQL`, and on `SQLite` `temp`, then `main`, then the attached schemas in order.
///
/// # Errors
///
/// Returns the catalog query's error.
pub(super) async fn gaps<C: ConnectionTrait>(
    db: &C,
    tables: &[TableSpec],
) -> crate::Result<Vec<SchemaGap>> {
    let backend = db.get_database_backend();
    let resolved = resolve(db, backend, tables).await?;
    Ok(tables
        .iter()
        .zip(resolved)
        .filter_map(|(spec, resolved)| gap(backend, spec, &resolved))
        .collect())
}

fn gap(backend: DatabaseBackend, spec: &TableSpec, resolved: &Resolved) -> Option<SchemaGap> {
    let table = spec.table;
    let present = match resolved {
        Resolved::Missing => {
            aster_forge_logging::trace!(table, result = "missing_table", "table checked");
            return Some(SchemaGap::Table(table));
        }
        Resolved::NotATable => {
            aster_forge_logging::trace!(table, result = "not_a_table", "table checked");
            return Some(SchemaGap::NotATable(table));
        }
        Resolved::Table(columns) => columns,
    };
    let missing: Vec<&'static str> = spec
        .columns
        .iter()
        .copied()
        .filter(|column| !present.contains(&comparable(backend, column)))
        .collect();
    aster_forge_logging::trace!(
        table,
        result = if missing.is_empty() {
            "complete"
        } else {
            "missing_columns"
        },
        missing = missing.len(),
        "table checked"
    );
    (!missing.is_empty()).then_some(SchemaGap::Columns {
        table,
        columns: missing,
    })
}

/// A name as `backend` compares it. `PostgreSQL` folds only unquoted names; Forge's names are
/// lower case, so they must match exactly there. `MySQL` and `SQLite` compare column names
/// case-insensitively.
fn comparable(backend: DatabaseBackend, name: &str) -> String {
    if backend == DatabaseBackend::Postgres {
        name.to_owned()
    } else {
        name.to_ascii_lowercase()
    }
}

/// What each of `tables` resolves to, in their order.
async fn resolve<C: ConnectionTrait>(
    db: &C,
    backend: DatabaseBackend,
    tables: &[TableSpec],
) -> crate::Result<Vec<Resolved>> {
    let mut resolved: Vec<Resolved> = tables.iter().map(|_| Resolved::Missing).collect();
    if tables.is_empty() {
        return Ok(resolved);
    }
    let statement = Statement::from_sql_and_values(
        backend,
        catalog_sql(backend, tables.len()),
        tables.iter().map(|spec| spec.table.into()),
    );
    for row in db.query_all_raw(statement).await.map_err(DbError::from)? {
        let name: String = row.try_get_by_index(0).map_err(DbError::from)?;
        let is_table: Option<i64> = row.try_get_by_index(1).map_err(DbError::from)?;
        let column: Option<String> = row.try_get_by_index(2).map_err(DbError::from)?;
        // `MySQL` reports the name as it was created, which `lower_case_table_names` may match
        // in another case.
        let slot = tables
            .iter()
            .position(|spec| spec.table.eq_ignore_ascii_case(&name))
            .and_then(|index| resolved.get_mut(index));
        let (Some(slot), Some(is_table)) = (slot, is_table) else {
            continue;
        };
        if is_table == 0 {
            *slot = Resolved::NotATable;
            continue;
        }
        if !matches!(slot, Resolved::Table(_)) {
            *slot = Resolved::Table(HashSet::new());
        }
        if let (Resolved::Table(columns), Some(column)) = (slot, column) {
            columns.insert(comparable(backend, &column));
        }
    }
    Ok(resolved)
}

/// One row per column of each named table: the table's name, whether it is a table (1 or 0, or
/// `NULL` for nothing), and the column. Anything but a table, and a table without columns, is one
/// row without a column. Columns are read only for tables: reading those of a view whose own
/// tables are gone fails on `SQLite`.
fn catalog_sql(backend: DatabaseBackend, tables: usize) -> String {
    match backend {
        // `r` and `p` are ordinary and partitioned tables.
        DatabaseBackend::Postgres => {
            let names: Vec<String> = (1..=tables).map(|n| format!("(${n}::text)")).collect();
            format!(
                "SELECT w.name, CAST(CASE WHEN c.relkind IN ('r', 'p') THEN 1 \
                 WHEN c.relkind IS NOT NULL THEN 0 END AS BIGINT), a.attname::text \
                 FROM (VALUES {}) AS w(name) \
                 LEFT JOIN pg_class AS c ON c.oid = to_regclass(w.name) \
                 LEFT JOIN pg_attribute AS a ON a.attrelid = c.oid \
                 AND c.relkind IN ('r', 'p') AND a.attnum > 0 AND NOT a.attisdropped",
                names.join(", ")
            )
        }
        // The names are compared with the catalog's own column, as literals are: joining them
        // as a derived table would mix collations.
        DatabaseBackend::MySql => format!(
            "SELECT CONVERT(t.table_name USING utf8mb4), \
             CAST(CASE WHEN t.table_type = 'BASE TABLE' THEN 1 ELSE 0 END AS SIGNED), \
             CONVERT(c.column_name USING utf8mb4) \
             FROM information_schema.tables AS t \
             LEFT JOIN information_schema.columns AS c ON t.table_type = 'BASE TABLE' \
             AND c.table_schema = t.table_schema AND c.table_name = t.table_name \
             WHERE t.table_schema = DATABASE() AND t.table_name IN ({})",
            vec!["?"; tables].join(", ")
        ),
        // `table_xinfo` also lists hidden columns, so generated columns count; it resolves the
        // name as `is_table` does, and lists nothing for a `NULL` name.
        _ => format!(
            "WITH wanted(name) AS (VALUES {}), \
             resolved(name, is_table) AS MATERIALIZED (SELECT w.name, \
             (SELECT CAST(t.type = 'table' AS INTEGER) FROM pragma_table_list(w.name) AS t \
             JOIN pragma_database_list AS d ON d.name = t.schema \
             ORDER BY CASE t.schema WHEN 'temp' THEN 0 WHEN 'main' THEN 1 ELSE 2 END, d.seq \
             LIMIT 1) FROM wanted AS w) \
             SELECT r.name, r.is_table, c.name FROM resolved AS r \
             LEFT JOIN pragma_table_xinfo(CASE r.is_table WHEN 1 THEN r.name END) AS c",
            vec!["(?)"; tables].join(", ")
        ),
    }
}

// They open SQLite databases.
#[cfg(all(test, feature = "sqlite"))]
mod tests;
