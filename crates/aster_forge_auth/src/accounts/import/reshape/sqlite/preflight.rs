//! What the `SQLite` rebuild cannot carry, refused before any change: it copies columns, defaults,
//! `NOT NULL`, single-column foreign keys, indexes and unique constraints on kept columns, and
//! nothing else.

use sea_orm::{ConnectionTrait, Statement};

use super::{BACKEND, is_moved};
use crate::accounts::import::error::AccountImportError;

/// Every feature of the legacy table, or of the schema around it, that the rebuild would lose,
/// described in words; empty when it carries everything.
pub(super) async fn unsupported(
    conn: &impl ConnectionTrait,
    users: &'static str,
    moved: &[&'static str],
) -> Result<Vec<String>, AccountImportError> {
    let mut found = Vec::new();
    let sql = table_sql(conn, users).await?;
    // Keywords only: string literals are removed first, so a default text cannot match.
    let keywords = without_literals(&sql).to_ascii_uppercase();
    for (keyword, what) in [
        ("CHECK", "a CHECK constraint"),
        ("COLLATE", "a column collation"),
        ("DEFERRABLE", "a deferrable foreign key"),
        ("CONFLICT", "an ON CONFLICT clause"),
        ("WITHOUT", "a WITHOUT ROWID table"),
        ("STRICT", "a STRICT table"),
    ] {
        if contains_word(&keywords, keyword) {
            found.push(what.to_owned());
        }
    }
    let generated = conn
        .query_one_raw(Statement::from_sql_and_values(
            BACKEND,
            "SELECT COUNT(*) FROM pragma_table_xinfo(?) WHERE hidden <> 0",
            [users.into()],
        ))
        .await?
        .map(|row| row.try_get_by_index::<i64>(0))
        .transpose()?
        .unwrap_or(0);
    // Generated columns, `GENERATED ALWAYS AS (…)` or bare `AS (…)`, are hidden in the table's
    // extended column list.
    if generated > 0 {
        found.push("a generated column".to_owned());
    }
    let wide_keys = conn
        .query_all_raw(Statement::from_sql_and_values(
            BACKEND,
            "SELECT id, group_concat(\"from\") FROM pragma_foreign_key_list(?) \
             GROUP BY id HAVING COUNT(*) > 1",
            [users.into()],
        ))
        .await?;
    for row in wide_keys {
        let columns: String = row.try_get_by_index(1)?;
        if !columns.split(',').any(|column| is_moved(column, moved)) {
            found.push(format!("a foreign key over several columns ({columns})"));
        }
    }
    // Views and other tables' triggers that name the table: its rebuild and renames rewrite or
    // break them.
    let around = conn
        .query_all_raw(Statement::from_sql_and_values(
            BACKEND,
            "SELECT type, name, sql FROM sqlite_master \
             WHERE type IN ('view', 'trigger') AND tbl_name <> ? AND sql IS NOT NULL ORDER BY name",
            [users.into()],
        ))
        .await?;
    for row in around {
        let kind: String = row.try_get_by_index(0)?;
        let name: String = row.try_get_by_index(1)?;
        let body: String = row.try_get_by_index(2)?;
        if contains_word(&without_literals(&body).to_ascii_lowercase(), users) {
            found.push(format!("{kind} {name} names {users}"));
        }
    }
    Ok(found)
}

/// The table's `CREATE TABLE` statement.
async fn table_sql(
    conn: &impl ConnectionTrait,
    users: &'static str,
) -> Result<String, AccountImportError> {
    Ok(conn
        .query_one_raw(Statement::from_sql_and_values(
            BACKEND,
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?",
            [users.into()],
        ))
        .await?
        .map(|row| row.try_get_by_index::<String>(0))
        .transpose()?
        .unwrap_or_default())
}

/// Whether the table's statement declares `AUTOINCREMENT` (as a keyword, not inside a literal).
pub(super) async fn autoincrement(
    conn: &impl ConnectionTrait,
    users: &'static str,
) -> Result<bool, AccountImportError> {
    let sql = table_sql(conn, users).await?;
    Ok(contains_word(
        &without_literals(&sql).to_ascii_uppercase(),
        "AUTOINCREMENT",
    ))
}

/// `sql` with every `'…'` string literal replaced by a space. Quoted identifiers and comments stay,
/// so a column or comment spelled like a keyword makes the preflight refuse a table it could
/// carry: it can only refuse too much, never too little.
fn without_literals(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut in_literal = false;
    for character in sql.chars() {
        match (in_literal, character) {
            (false, '\'') => in_literal = true,
            // A doubled quote inside a literal closes and reopens it: still inside.
            (true, '\'') => in_literal = false,
            (false, other) => out.push(other),
            (true, _) => {}
        }
        if !in_literal && character == '\'' {
            out.push(' ');
        }
    }
    out
}

/// Whether `word` occurs in `text` as a whole word (an identifier may be quoted around it).
fn contains_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(start, found)| {
        let before = text.get(..start).and_then(|head| head.chars().next_back());
        let after = text
            .get(start.saturating_add(found.len())..)
            .and_then(|tail| tail.chars().next());
        let boundary =
            |character: Option<char>| character.is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        boundary(before) && boundary(after)
    })
}
