//! The catalog query of the schema check: every table of a set, with its columns and whether they
//! store all of UTF-8, in one statement, so the whole check sees one state of the catalog.

use std::collections::HashMap;

use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

use super::{SchemaGap, TableSpec, Utf8Gap};
use crate::DbError;

/// The `MySQL` character set that stores all of UTF-8.
const MYSQL_UTF8: &str = "utf8mb4";
/// The `PostgreSQL` database encoding that stores all of UTF-8.
const POSTGRES_UTF8: &str = "UTF8";

/// What unqualified SQL resolves a table name to.
enum Resolved {
    /// Nothing.
    Missing,
    /// A view, index, sequence or virtual table: a store writes rows, so it needs a table.
    NotATable,
    /// An ordinary (or partitioned) table and its columns, each with its `MySQL` character set
    /// (`None` for a column without one, and on the other backends); a table can have none.
    Table(HashMap<String, Option<Charset>>),
}

/// The character set of a `MySQL` column.
struct Charset {
    name: String,
    /// The column's definition with `utf8mb4` instead.
    converted: String,
}

/// What the catalog query found.
pub(super) struct Inspection {
    /// The missing schema.
    pub(super) gaps: Vec<SchemaGap>,
    /// What cannot store all of UTF-8.
    pub(super) not_utf8: Vec<Utf8Gap>,
    /// `MySQL`'s `max_allowed_packet`.
    pub(super) max_allowed_packet: Option<u64>,
}

/// What the query reports about the server, the same on every row.
#[derive(Default)]
struct Server {
    /// The `PostgreSQL` database encoding.
    encoding: Option<String>,
    /// The `MySQL` session's `character_set_client`.
    session_charset: Option<String>,
    max_allowed_packet: Option<u64>,
}

/// The gaps of `tables` (distinct names), in their order. Each table resolves exactly as
/// unqualified SQL resolves it: the connection's `search_path` on `PostgreSQL`, the current
/// database on `MySQL`, and on `SQLite` `temp`, then `main`, then the attached schemas in order.
///
/// # Errors
///
/// Returns the catalog query's error.
pub(super) async fn inspect<C: ConnectionTrait>(
    db: &C,
    tables: &[TableSpec],
) -> crate::Result<Inspection> {
    let backend = db.get_database_backend();
    let (resolved, server) = resolve(db, backend, tables).await?;
    let gaps = tables
        .iter()
        .zip(&resolved)
        .filter_map(|(spec, resolved)| gap(backend, spec, resolved))
        .collect();
    let mut not_utf8: Vec<Utf8Gap> = server
        .encoding
        .filter(|encoding| encoding != POSTGRES_UTF8)
        .map(|encoding| Utf8Gap::Database { encoding })
        .into_iter()
        .chain(
            server
                .session_charset
                .filter(|charset| !charset.eq_ignore_ascii_case(MYSQL_UTF8))
                .map(|charset| Utf8Gap::Session { charset }),
        )
        .collect();
    for (spec, resolved) in tables.iter().zip(&resolved) {
        let Resolved::Table(columns) = resolved else {
            continue;
        };
        for column in &spec.columns {
            if let Some(Some(charset)) = columns.get(&comparable(backend, column))
                && !charset.name.eq_ignore_ascii_case(MYSQL_UTF8)
            {
                not_utf8.push(Utf8Gap::Column {
                    table: spec.table,
                    column,
                    charset: charset.name.clone(),
                    fix: format!(
                        "ALTER TABLE `{}` MODIFY `{column}` {}",
                        spec.table, charset.converted
                    ),
                });
            }
        }
    }
    Ok(Inspection {
        gaps,
        not_utf8,
        max_allowed_packet: server.max_allowed_packet,
    })
}

/// Which of `names` the catalog query resolves to nothing, in their order (what counts per
/// backend: `ForgeReady::missing_tables`). One catalog query, as [`inspect`] runs it; none for no
/// names.
///
/// # Errors
///
/// Returns the catalog query's error.
pub(super) async fn missing<C: ConnectionTrait>(
    db: &C,
    names: &[&'static str],
) -> crate::Result<Vec<&'static str>> {
    // `resolve` takes distinct names; a name given twice is answered twice.
    let mut tables: Vec<TableSpec> = Vec::with_capacity(names.len());
    for &table in names {
        if !tables.iter().any(|spec| spec.table == table) {
            tables.push(TableSpec {
                table,
                columns: Vec::new(),
            });
        }
    }
    let (resolved, _server) = resolve(db, db.get_database_backend(), &tables).await?;
    Ok(names
        .iter()
        .copied()
        .filter(|&name| {
            tables
                .iter()
                .zip(&resolved)
                .any(|(spec, resolved)| spec.table == name && matches!(resolved, Resolved::Missing))
        })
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
        .filter(|column| !present.contains_key(&comparable(backend, column)))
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
) -> crate::Result<(Vec<Resolved>, Server)> {
    let mut resolved: Vec<Resolved> = tables.iter().map(|_| Resolved::Missing).collect();
    let mut server = Server::default();
    if tables.is_empty() {
        return Ok((resolved, server));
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
        let text: Option<String> = row.try_get_by_index(3).map_err(DbError::from)?;
        let packet: Option<i64> = row.try_get_by_index(4).map_err(DbError::from)?;
        let converted: Option<String> = row.try_get_by_index(5).map_err(DbError::from)?;
        server.session_charset = row.try_get_by_index(6).map_err(DbError::from)?;
        if backend == DatabaseBackend::Postgres {
            server.encoding.clone_from(&text);
        }
        server.max_allowed_packet = packet.and_then(|bytes| u64::try_from(bytes).ok());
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
            *slot = Resolved::Table(HashMap::new());
        }
        if let (Resolved::Table(columns), Some(column)) = (slot, column) {
            let charset = text
                .zip(converted)
                .map(|(name, converted)| Charset { name, converted });
            columns.insert(comparable(backend, &column), charset);
        }
    }
    Ok((resolved, server))
}

/// One row per column of each named table: the table's name, whether it is a table (1 or 0, or
/// `NULL` for nothing), the column, and what decides whether it stores all of UTF-8: the column's
/// character set on `MySQL` (`NULL` for a column without one), the database encoding on
/// `PostgreSQL` (the same on every row), `NULL` on `SQLite`, which always stores Unicode. Then
/// `MySQL`'s `max_allowed_packet`, the column's definition converted to `utf8mb4` (a byte-exact
/// column stays one) and the session's character set, all `NULL` elsewhere. Anything but a table, and a table without
/// columns, is one row without a column. Columns are read only for tables: reading those of a view whose own
/// tables are gone fails on `SQLite`.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`DatabaseBackend` is `#[non_exhaustive]`: SQLite's query is also the one a backend sea-orm adds later gets"
)]
fn catalog_sql(backend: DatabaseBackend, tables: usize) -> String {
    match backend {
        // `r` and `p` are ordinary and partitioned tables.
        DatabaseBackend::Postgres => {
            let names: Vec<String> = (1..=tables).map(|n| format!("(${n}::text)")).collect();
            format!(
                "SELECT w.name, CAST(CASE WHEN c.relkind IN ('r', 'p') THEN 1 \
                 WHEN c.relkind IS NOT NULL THEN 0 END AS BIGINT), a.attname::text, \
                 current_setting('server_encoding'), NULL::bigint, NULL::text, NULL::text \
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
             CONVERT(c.column_name USING utf8mb4), \
             CONVERT(c.character_set_name USING utf8mb4), \
             CAST(@@max_allowed_packet AS SIGNED), \
             CONVERT(CONCAT(c.column_type, ' CHARACTER SET utf8mb4', \
             IF(RIGHT(c.collation_name, 4) = '_bin', ' COLLATE utf8mb4_0900_bin', ''), \
             IF(c.is_nullable = 'NO', ' NOT NULL', ''), \
             IF(c.column_default IS NULL, '', CONCAT(' DEFAULT ', QUOTE(c.column_default)))) \
             USING utf8mb4), \
             CONVERT(@@character_set_client USING utf8mb4) \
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
             SELECT r.name, r.is_table, c.name, NULL, NULL, NULL, NULL FROM resolved AS r \
             LEFT JOIN pragma_table_xinfo(CASE r.is_table WHEN 1 THEN r.name END) AS c",
            vec!["(?)"; tables].join(", ")
        ),
    }
}

// They open SQLite databases.
#[cfg(all(test, feature = "sqlite"))]
mod tests;
