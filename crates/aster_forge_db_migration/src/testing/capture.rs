//! One table's schema as its database reports it ([`SchemaCapture`]), normalized only for noise.
//!
//! - `PostgreSQL`: the server's own deparsers (`format_type`, `pg_get_expr`,
//!   `pg_get_constraintdef`, `pg_get_indexdef`, `pg_get_triggerdef`), one line per column,
//!   constraint, index, trigger and owned sequence, plus the table's kind, persistence and options.
//! - `MySQL`: `SHOW CREATE TABLE`, one line per definition, plus the table's triggers.
//! - `SQLite`: the `CREATE` text `sqlite_master` keeps for the table, its indexes and triggers,
//!   tokenized ([`super::sqlite_sql`]).
//!
//! The noise removed, and nothing else: the order of items (sorted), `MySQL`'s `AUTO_INCREMENT=N`
//! row counter, and on `SQLite` the spelling (case, quoting, whitespace, comments, `IF NOT
//! EXISTS`, a bare `NULL` column constraint) and the order of the column definitions.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::string_slice,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]

use std::collections::BTreeMap;
use std::fmt;

use sea_orm_migration::sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, QueryResult, Statement,
};

use super::sqlite_sql;

/// One table's schema as its database reports it, normalized only for noise: sorted lines, each a
/// definition in the server's own syntax. Two captures are equal when the database stores the two
/// tables alike (columns with their types, precision, nullability, defaults, collation and
/// generation; the primary key in order; constraints; indexes with their kind, columns, order,
/// expressions and predicates; triggers; owned sequences; table options).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchemaCapture {
    table: String,
    lines: Vec<String>,
}

impl SchemaCapture {
    /// A capture of `table` made of `lines` (sorted here), e.g. read back from a snapshot.
    #[must_use]
    pub(super) fn from_lines(table: &str, mut lines: Vec<String>) -> Self {
        lines.sort();
        Self {
            table: table.to_owned(),
            lines,
        }
    }

    /// The captured table.
    #[must_use]
    pub fn table(&self) -> &str {
        &self.table
    }

    /// The sorted lines.
    #[must_use]
    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    /// The lines only in `self` (`-`) and only in `other` (`+`), one per line; empty when equal.
    #[must_use]
    pub fn diff(&self, other: &Self) -> String {
        let mut counts: BTreeMap<&str, i64> = BTreeMap::new();
        for line in &self.lines {
            *counts.entry(line).or_default() += 1;
        }
        for line in &other.lines {
            *counts.entry(line).or_default() -= 1;
        }
        let mut diff = String::new();
        for (line, count) in counts {
            let sign = if count > 0 { '-' } else { '+' };
            for _ in 0..count.unsigned_abs() {
                diff.push(sign);
                diff.push(' ');
                diff.push_str(line);
                diff.push('\n');
            }
        }
        diff
    }
}

impl fmt::Display for SchemaCapture {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for line in &self.lines {
            writeln!(formatter, "{line}")?;
        }
        Ok(())
    }
}

/// Captures `table` on `db` (see [`SchemaCapture`]).
///
/// # Panics
///
/// When the table does not exist or a catalog query fails.
pub async fn capture_schema(db: &DatabaseConnection, table: &str) -> SchemaCapture {
    let backend = db.get_database_backend();
    let mut lines = match backend {
        DatabaseBackend::Postgres => capture_postgres(db, table).await,
        DatabaseBackend::MySql => capture_mysql(db, table).await,
        _ => capture_sqlite(db, table).await,
    };
    assert!(!lines.is_empty(), "{table} does not exist ({backend:?})");
    lines.sort();
    SchemaCapture {
        table: table.to_owned(),
        lines,
    }
}

async fn query(db: &DatabaseConnection, sql: &str, values: Vec<&str>) -> Vec<QueryResult> {
    db.query_all_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        sql,
        values.into_iter().map(Into::into),
    ))
    .await
    .unwrap_or_else(|error| panic!("catalog query ({sql}): {error}"))
}

fn text(row: &QueryResult, index: usize) -> String {
    row.try_get_by_index::<Option<String>>(index)
        .unwrap_or_else(|error| panic!("catalog column {index}: {error}"))
        .unwrap_or_default()
}

/// Every line describing the table, each `<kind> <definition>`. The columns of `pg_attribute`
/// that change behavior are listed; everything else is text the server deparses itself. The table
/// is the one in `current_schema()`, where the migrations create it, as [`super::forge_tables`]
/// lists them, never one found further along `search_path`.
const POSTGRES: &str = "\
WITH t AS (SELECT c.oid FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE n.nspname = current_schema() AND c.relname = $1::text)
SELECT 'table', c.relkind::text || ' ' || c.relpersistence::text || ' '
    || coalesce(array_to_string(c.reloptions, ','), '')
FROM pg_class c JOIN t ON c.oid = t.oid
UNION ALL
SELECT 'column', quote_ident(a.attname) || ' ' || format_type(a.atttypid, a.atttypmod)
    || CASE WHEN a.attnotnull THEN ' NOT NULL' ELSE '' END
    || CASE WHEN a.attidentity <> '' THEN ' IDENTITY ' || a.attidentity::text ELSE '' END
    || CASE WHEN a.attgenerated <> '' THEN ' GENERATED ' || a.attgenerated::text || ' '
                || pg_get_expr(d.adbin, d.adrelid)
            WHEN d.adbin IS NOT NULL THEN ' DEFAULT ' || pg_get_expr(d.adbin, d.adrelid)
            ELSE '' END
    || CASE WHEN a.attcollation <> ty.typcollation THEN ' COLLATE ' || quote_ident(co.collname)
            ELSE '' END
FROM pg_attribute a
JOIN t ON a.attrelid = t.oid
JOIN pg_type ty ON ty.oid = a.atttypid
LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
LEFT JOIN pg_collation co ON co.oid = a.attcollation
WHERE a.attnum > 0 AND NOT a.attisdropped
UNION ALL
SELECT 'constraint', quote_ident(con.conname) || ' ' || pg_get_constraintdef(con.oid, true)
    || CASE WHEN con.condeferrable THEN ' DEFERRABLE' ELSE '' END
    || CASE WHEN con.condeferred THEN ' INITIALLY DEFERRED' ELSE '' END
FROM pg_constraint con JOIN t ON con.conrelid = t.oid
UNION ALL
SELECT 'index', pg_get_indexdef(i.indexrelid)
FROM pg_index i JOIN t ON i.indrelid = t.oid
WHERE NOT EXISTS (
    SELECT 1 FROM pg_constraint con WHERE con.conindid = i.indexrelid AND con.conrelid = i.indrelid)
UNION ALL
SELECT 'trigger', pg_get_triggerdef(tg.oid, true) || ' ENABLED ' || tg.tgenabled::text
FROM pg_trigger tg JOIN t ON tg.tgrelid = t.oid
WHERE NOT tg.tgisinternal
UNION ALL
SELECT 'sequence', quote_ident(a.attname) || ' ' || format_type(s.seqtypid, NULL)
    || ' start ' || s.seqstart || ' increment ' || s.seqincrement || ' min ' || s.seqmin
    || ' max ' || s.seqmax || ' cache ' || s.seqcache
    || CASE WHEN s.seqcycle THEN ' cycle' ELSE '' END
FROM pg_depend dep
JOIN t ON dep.refobjid = t.oid
JOIN pg_sequence s ON s.seqrelid = dep.objid
JOIN pg_attribute a ON a.attrelid = dep.refobjid AND a.attnum = dep.refobjsubid
WHERE dep.classid = 'pg_class'::regclass AND dep.deptype IN ('a', 'i')";

async fn capture_postgres(db: &DatabaseConnection, table: &str) -> Vec<String> {
    query(db, POSTGRES, vec![table])
        .await
        .iter()
        .map(|row| format!("{} {}", text(row, 0), text(row, 1)))
        .collect()
}

async fn capture_mysql(db: &DatabaseConnection, table: &str) -> Vec<String> {
    let exists = query(
        db,
        "SELECT TABLE_NAME FROM information_schema.TABLES \
         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?",
        vec![table],
    )
    .await;
    if exists.is_empty() {
        return Vec::new();
    }
    let show = format!("SHOW CREATE TABLE `{}`", table.replace('`', "``"));
    let rows = query(db, &show, Vec::new()).await;
    let create = rows.first().map(|row| text(row, 1)).unwrap_or_default();
    // `SHOW CREATE TABLE` leaves triggers out.
    let triggers = query(
        db,
        "SELECT CONCAT_WS(' ', TRIGGER_NAME, ACTION_TIMING, EVENT_MANIPULATION, ACTION_ORIENTATION, \
         ACTION_STATEMENT) FROM information_schema.TRIGGERS \
         WHERE EVENT_OBJECT_SCHEMA = DATABASE() AND EVENT_OBJECT_TABLE = ?",
        vec![table],
    )
    .await;
    let mut lines = mysql_lines(&create);
    lines.extend(
        triggers
            .iter()
            .map(|row| format!("trigger {}", text(row, 0))),
    );
    lines
}

/// `SHOW CREATE TABLE` text as lines: each column or key definition, and the table options
/// without the `AUTO_INCREMENT=N` row counter (the option itself: a quoted value such as a
/// comment that spells it stays whole).
pub(super) fn mysql_lines(create: &str) -> Vec<String> {
    let lines: Vec<&str> = create.lines().collect();
    let Some((options, definitions)) = lines.split_last() else {
        return Vec::new();
    };
    let mut out: Vec<String> = definitions
        .iter()
        .skip(1)
        .map(|line| format!("item {}", line.trim().trim_end_matches(',')))
        .collect();
    out.push(format!("options {}", without_row_counter(options)));
    out
}

/// `options` without the `AUTO_INCREMENT=<digits>` option outside quotes.
fn without_row_counter(options: &str) -> String {
    const COUNTER: &str = " AUTO_INCREMENT=";
    let mut kept = String::new();
    let mut quoted = false;
    let mut rest = options;
    while let Some(character) = rest.chars().next() {
        if !quoted && rest.starts_with(COUNTER) {
            let digits = rest[COUNTER.len()..]
                .bytes()
                .take_while(u8::is_ascii_digit)
                .count();
            let end = COUNTER.len() + digits;
            if digits > 0 && rest[end..].chars().next().is_none_or(|next| next == ' ') {
                rest = &rest[end..];
                continue;
            }
        }
        // `''` inside a quoted value toggles twice and stays quoted.
        if character == '\'' {
            quoted = !quoted;
        }
        kept.push(character);
        rest = &rest[character.len_utf8()..];
    }
    kept
}

async fn capture_sqlite(db: &DatabaseConnection, table: &str) -> Vec<String> {
    // Names are case-insensitive and kept as written; an index with no text is the automatic
    // index of a UNIQUE or PRIMARY KEY the table's own text declares.
    let rows = query(
        db,
        "SELECT type, sql FROM sqlite_master WHERE tbl_name = ? COLLATE NOCASE \
         AND sql IS NOT NULL",
        vec![table],
    )
    .await;
    let mut lines = Vec::new();
    for row in rows {
        let kind = text(&row, 0);
        let sql = text(&row, 1);
        if kind == "table" {
            lines.extend(
                sqlite_sql::table_definitions(&sql)
                    .into_iter()
                    .map(|line| format!("table {line}")),
            );
        } else {
            lines.push(format!("{kind} {}", sqlite_sql::statement(&sql)));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::{SchemaCapture, mysql_lines};

    #[test]
    fn mysql_lines_keep_definitions_and_drop_the_row_counter() {
        let create = "CREATE TABLE `aster_forge_t` (\n  `id` bigint NOT NULL AUTO_INCREMENT,\n  \
                      `mode` varchar(16) NOT NULL DEFAULT 'prod',\n  PRIMARY KEY (`id`)\n) \
                      ENGINE=InnoDB AUTO_INCREMENT=4 DEFAULT CHARSET=utf8mb4 \
                      COLLATE=utf8mb4_0900_ai_ci";
        assert_eq!(
            mysql_lines(create),
            [
                "item `id` bigint NOT NULL AUTO_INCREMENT",
                "item `mode` varchar(16) NOT NULL DEFAULT 'prod'",
                "item PRIMARY KEY (`id`)",
                "options ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci",
            ]
        );
        assert_eq!(mysql_lines(""), Vec::<String>::new());
        // The option, not the same text inside a comment, and not a longer word.
        assert_eq!(
            super::without_row_counter(
                ") ENGINE=InnoDB AUTO_INCREMENT=9 COMMENT='it''s AUTO_INCREMENT=4 x' \
                 AUTO_INCREMENT=12x"
            ),
            ") ENGINE=InnoDB COMMENT='it''s AUTO_INCREMENT=4 x' AUTO_INCREMENT=12x"
        );
    }

    #[test]
    fn a_diff_lists_the_lines_each_side_lacks() {
        let capture = |lines: &[&str]| SchemaCapture {
            table: "t".to_owned(),
            lines: lines.iter().map(|line| (*line).to_owned()).collect(),
        };
        let expected = capture(&["a", "b", "b"]);
        let migrated = capture(&["b", "c"]);
        assert_eq!(expected.diff(&migrated), "- a\n- b\n+ c\n");
        assert_eq!(expected.diff(&expected), "");
        assert_eq!(expected.to_string(), "a\nb\nb\n");
    }
}
