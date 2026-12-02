//! In-place migration of an existing username column to the lowercase
//! canonical form of `aster_forge_validation::username::Username`.

use aster_forge_db::DbError;
use aster_forge_db::transaction::{begin, commit, rollback};
use sea_orm_migration::sea_orm::{
    ConnectionTrait, DatabaseBackend, DbErr, Statement, TransactionSession, TransactionTrait,
};

/// Usernames that would collide once lowercased, found before anything was
/// changed. Each group lists the stored spellings of one canonical name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsernameCollisions(Vec<Vec<String>>);

impl UsernameCollisions {
    /// Groups the spellings that are equal after ASCII lowercasing; only
    /// groups of two or more are kept.
    fn of(usernames: &[String]) -> Self {
        let mut sorted: Vec<&String> = usernames.iter().collect();
        sorted.sort_by(|left, right| {
            left.to_ascii_lowercase()
                .cmp(&right.to_ascii_lowercase())
                .then_with(|| left.cmp(right))
        });
        let mut groups: Vec<Vec<String>> = Vec::new();
        for username in sorted {
            match groups.last_mut() {
                Some(group)
                    if group
                        .first()
                        .is_some_and(|first| first.eq_ignore_ascii_case(username)) =>
                {
                    group.push(username.clone());
                }
                Some(_) | None => groups.push(vec![username.clone()]),
            }
        }
        groups.retain(|group| group.len() > 1);
        Self(groups)
    }

    /// The colliding groups, sorted.
    #[must_use]
    pub fn groups(&self) -> &[Vec<String>] {
        &self.0
    }
}

impl std::fmt::Display for UsernameCollisions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, group) in self.0.iter().enumerate() {
            if index > 0 {
                formatter.write_str("; ")?;
            }
            formatter.write_str(&group.join(", "))?;
        }
        Ok(())
    }
}

/// Why [`canonicalize_username_column`] did not run or did not finish.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum UsernameMigrationError {
    /// Usernames collide after lowercasing. Nothing was changed: rename or
    /// merge the listed accounts by hand, then run the migration again.
    #[error(
        "{} username group(s) collide after lowercasing; nothing was changed. \
         Resolve them by hand, then rerun: {collisions}",
        collisions.groups().len()
    )]
    Collisions {
        /// The colliding usernames.
        collisions: UsernameCollisions,
    },
    /// Usernames that lowercasing alone cannot make canonical: outside
    /// ASCII (which no username policy allows, and whose lowercase form would
    /// depend on locale and collation), empty, or with surrounding whitespace
    /// or control characters (a parsed username never matches them). Nothing
    /// was changed: fix them by hand, then rerun.
    #[error(
        "{} username(s) are not ASCII, are empty or have whitespace or control characters; \
         nothing was changed. Fix them by hand, then rerun: {}",
        usernames.len(),
        usernames.join(", ")
    )]
    NotCanonicalizable {
        /// The usernames, sorted.
        usernames: Vec<String>,
    },
    /// The table or column name is not a plain identifier.
    #[error("invalid table or column name for the username migration")]
    InvalidIdentifier,
    /// The column does not exist.
    #[error("username column `{table}.{column}` not found")]
    ColumnNotFound {
        /// The table.
        table: String,
        /// The column.
        column: String,
    },
    /// The column's comparison cannot be made byte-exact in place: on
    /// `SQLite` a collation other than `BINARY` on the column or an index of
    /// it; on `PostgreSQL` a type other than `text` or `varchar` (`citext`
    /// compares without case, `char(n)` ignores trailing spaces) or a
    /// non-deterministic collation on the column or an index of it; on
    /// `MySQL` a column with a default value, of another type than `CHAR`,
    /// `VARCHAR`, `BINARY` or `VARBINARY`, or a server without
    /// `utf8mb4_0900_bin`.
    #[error("username column `{table}.{column}` needs a manual change: {reason}")]
    Unsupported {
        /// The table.
        table: String,
        /// The column.
        column: String,
        /// What blocks the change.
        reason: &'static str,
    },
    /// A statement failed.
    #[error(transparent)]
    Database(#[from] DbErr),
    /// The lowercasing transaction could not begin or commit; with an unknown
    /// commit outcome, check the data before rerunning.
    #[error(transparent)]
    Transaction(#[from] DbError),
}

impl From<UsernameMigrationError> for DbErr {
    fn from(error: UsernameMigrationError) -> Self {
        match error {
            UsernameMigrationError::Database(error) => error,
            other => Self::Migration(other.to_string()),
        }
    }
}

/// What [`canonicalize_username_column`] changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct UsernameCanonicalization {
    /// Rows whose username was lowercased.
    pub lowercased: u64,
    /// Whether the column's collation was changed to a byte-exact one
    /// (`MySQL` only).
    pub collation_changed: bool,
}

/// Migrates `table.column` in place to lowercase canonical usernames compared
/// byte-exactly, in the only safe order:
///
/// 1. Checks in the catalog that the column, and every index on it, compares
///    bytes exactly or can be made to (see
///    [`UsernameMigrationError::Unsupported`]). Byte-exact means without case
///    folding and without padding: `alice` and `alice ` differ.
/// 2. In one transaction, with the table's writers held off (`LOCK TABLE ...
///    IN SHARE ROW EXCLUSIVE MODE` on `PostgreSQL`, the rows read `FOR
///    UPDATE` on `MySQL`; `SQLite` has one writer): reads every username,
///    refuses ones lowercasing cannot make canonical
///    ([`UsernameMigrationError::NotCanonicalizable`]) and
///    usernames that collide after ASCII lowercasing
///    ([`UsernameMigrationError::Collisions`]) before changing anything, and
///    never renames; then rewrites each username that is not lowercase to
///    its ASCII lowercase form, computed here rather than by the database's
///    locale- and collation-dependent `LOWER`.
/// 3. Last, and only on `MySQL` (the one non-transactional step), changes
///    the column, and with it its unique index, to `utf8mb4_0900_bin`, the
///    binary `NO PAD` collation (`utf8mb4_bin` pads: it ignores trailing
///    spaces). A column already in a binary `NO PAD` collation, or a
///    `binary`/`varbinary` column, is left as it is, so a rerun changes
///    nothing. `PostgreSQL` and `SQLite` columns that pass step 1 already
///    compare bytes.
///
/// The `MySQL` column keeps its type and nullability; a column comment is
/// not kept.
///
/// Under Forge's rolling-deploy policy (before a product's first stable
/// release, a release may require upgrading all instances together and must
/// say so in its release notes), the release that runs this is such a
/// release: an older instance would look mixed-case input up against
/// lowercased rows, and could insert mixed-case usernames meanwhile.
///
/// # Errors
///
/// [`UsernameMigrationError`]; convert it into the migration's `DbErr` with
/// `?`/`into()`.
pub async fn canonicalize_username_column<C>(
    db: &C,
    table: &str,
    column: &str,
) -> Result<UsernameCanonicalization, UsernameMigrationError>
where
    C: ConnectionTrait + TransactionTrait,
    C::Transaction: TransactionSession + ConnectionTrait,
{
    if !is_identifier(table) || !is_identifier(column) {
        return Err(UsernameMigrationError::InvalidIdentifier);
    }
    let backend = db.get_database_backend();
    let exactness = check_column(db, backend, table, column).await?;
    let t = quote(backend, table);
    let c = quote(backend, column);
    let txn = begin(db).await?;
    let lowercased = match lowercase_locked(&txn, backend, &t, &c).await {
        Ok(lowercased) => lowercased,
        Err(error) => {
            // Nothing was written; end the transaction and report the cause.
            let _ = rollback(txn).await;
            return Err(error);
        }
    };
    commit(txn).await?;
    let collation_changed = match exactness {
        Exactness::MysqlCollation {
            column_type,
            nullable,
        } => {
            db.execute_raw(Statement::from_string(
                backend,
                format!(
                    "ALTER TABLE {t} MODIFY {c} {column_type} CHARACTER SET utf8mb4 \
                     COLLATE {MYSQL_EXACT_COLLATION} {null}",
                    null = if nullable { "NULL" } else { "NOT NULL" },
                ),
            ))
            .await?;
            true
        }
        Exactness::Exact => false,
    };
    Ok(UsernameCanonicalization {
        lowercased,
        collation_changed,
    })
}

/// Steps 2's checks and rewrite, inside the transaction.
async fn lowercase_locked<C: ConnectionTrait>(
    txn: &C,
    backend: DatabaseBackend,
    t: &str,
    c: &str,
) -> Result<u64, UsernameMigrationError> {
    let mut read = format!("SELECT {c} FROM {t} WHERE {c} IS NOT NULL");
    match backend {
        DatabaseBackend::Postgres => {
            txn.execute_raw(Statement::from_string(
                backend,
                format!("LOCK TABLE {t} IN SHARE ROW EXCLUSIVE MODE"),
            ))
            .await?;
        }
        DatabaseBackend::MySql => read.push_str(" FOR UPDATE"),
        _ => {}
    }
    let rows = txn
        .query_all_raw(Statement::from_string(backend, read))
        .await?;
    let mut usernames = Vec::with_capacity(rows.len());
    for row in rows {
        usernames.push(row.try_get_by_index::<String>(0)?);
    }
    let mut refused: Vec<String> = usernames
        .iter()
        .filter(|username| !lowercasing_canonicalizes(username))
        .cloned()
        .collect();
    if !refused.is_empty() {
        refused.sort();
        return Err(UsernameMigrationError::NotCanonicalizable { usernames: refused });
    }
    let collisions = UsernameCollisions::of(&usernames);
    if !collisions.0.is_empty() {
        return Err(UsernameMigrationError::Collisions { collisions });
    }
    let matches = match backend {
        DatabaseBackend::MySql => format!("BINARY {c} = ?"),
        DatabaseBackend::Postgres => format!("{c} = $2"),
        _ => format!("{c} = ?"),
    };
    let set = match backend {
        DatabaseBackend::Postgres => "$1",
        _ => "?",
    };
    let mut lowercased = 0;
    for username in usernames {
        let lower = username.to_ascii_lowercase();
        if lower == username {
            continue;
        }
        lowercased += txn
            .execute_raw(Statement::from_sql_and_values(
                backend,
                format!("UPDATE {t} SET {c} = {set} WHERE {matches}"),
                [lower.into(), username.into()],
            ))
            .await?
            .rows_affected();
    }
    Ok(lowercased)
}

/// The `MySQL` collation a username column gets: binary and `NO PAD`.
const MYSQL_EXACT_COLLATION: &str = "utf8mb4_0900_bin";

/// How the column compares bytes exactly after the migration.
enum Exactness {
    /// It does already, with every index on it.
    Exact,
    /// A `MySQL` text column whose collation becomes [`MYSQL_EXACT_COLLATION`].
    MysqlCollation { column_type: String, nullable: bool },
}

/// What the catalog says about the column.
enum ColumnCheck {
    /// It does not exist.
    Missing,
    /// It cannot be made to compare bytes exactly, for this reason.
    Unsupported(&'static str),
    /// It compares bytes exactly, or can be made to.
    Exact(Exactness),
}

/// Checks the column exists and that it, and every index on it, compares
/// bytes exactly or can be made to.
async fn check_column<C: ConnectionTrait>(
    db: &C,
    backend: DatabaseBackend,
    table: &str,
    column: &str,
) -> Result<Exactness, UsernameMigrationError> {
    let check = match backend {
        DatabaseBackend::MySql => check_mysql(db, table, column).await?,
        DatabaseBackend::Postgres => check_postgres(db, table, column).await?,
        _ => check_sqlite(db, table, column).await?,
    };
    match check {
        ColumnCheck::Exact(exactness) => Ok(exactness),
        ColumnCheck::Missing => Err(UsernameMigrationError::ColumnNotFound {
            table: table.to_string(),
            column: column.to_string(),
        }),
        ColumnCheck::Unsupported(reason) => Err(UsernameMigrationError::Unsupported {
            table: table.to_string(),
            column: column.to_string(),
            reason,
        }),
    }
}

/// `MySQL`: a binary type, or a `utf8mb4` text column in a binary `NO PAD`
/// collation, compares bytes; another text column gets one.
async fn check_mysql<C: ConnectionTrait>(
    db: &C,
    table: &str,
    column: &str,
) -> Result<ColumnCheck, DbErr> {
    let backend = DatabaseBackend::MySql;

    let Some(row) = db
        .query_one_raw(Statement::from_sql_and_values(
            backend,
            "SELECT c.DATA_TYPE, c.COLUMN_TYPE, c.IS_NULLABLE, c.COLUMN_DEFAULT, \
             c.CHARACTER_SET_NAME, l.PAD_ATTRIBUTE, \
             l.COLLATION_NAME LIKE '%\\_bin' \
             FROM information_schema.COLUMNS c \
             LEFT JOIN information_schema.COLLATIONS l \
             ON l.COLLATION_NAME = c.COLLATION_NAME \
             WHERE c.TABLE_SCHEMA = DATABASE() AND c.TABLE_NAME = ? \
             AND c.COLUMN_NAME = ?",
            [table.into(), column.into()],
        ))
        .await?
    else {
        return Ok(ColumnCheck::Missing);
    };
    let data_type: String = row.try_get_by_index(0)?;
    let column_type: String = row.try_get_by_index(1)?;
    let nullable: String = row.try_get_by_index(2)?;
    let default: Option<String> = row.try_get_by_index(3)?;
    let charset: Option<String> = row.try_get_by_index(4)?;
    let pad: Option<String> = row.try_get_by_index(5)?;
    let binary_collation: Option<i64> = row.try_get_by_index(6)?;
    match data_type.to_ascii_lowercase().as_str() {
        "binary" | "varbinary" => Ok(ColumnCheck::Exact(Exactness::Exact)),
        "char" | "varchar" => {
            if charset.as_deref() == Some("utf8mb4")
                && binary_collation == Some(1)
                && pad.as_deref() == Some("NO PAD")
            {
                Ok(ColumnCheck::Exact(Exactness::Exact))
            } else if default.is_some() {
                Ok(ColumnCheck::Unsupported("the column has a default value"))
            } else if !mysql_has_exact_collation(db).await? {
                Ok(ColumnCheck::Unsupported(
                    "the server has no utf8mb4_0900_bin collation (MySQL 8.0 or later)",
                ))
            } else {
                Ok(ColumnCheck::Exact(Exactness::MysqlCollation {
                    column_type,
                    nullable: nullable == "YES",
                }))
            }
        }
        _ => Ok(ColumnCheck::Unsupported(
            "the column is not CHAR, VARCHAR, BINARY or VARBINARY",
        )),
    }
}

/// `PostgreSQL`: `text` or `varchar` in a deterministic collation, with every
/// index on the column deterministic too.
async fn check_postgres<C: ConnectionTrait>(
    db: &C,
    table: &str,
    column: &str,
) -> Result<ColumnCheck, DbErr> {
    let backend = DatabaseBackend::Postgres;

    let Some(row) = db
        .query_one_raw(Statement::from_sql_and_values(
            backend,
            "SELECT ty.typname::text, COALESCE(c.collisdeterministic, TRUE), \
             COALESCE((SELECT bool_and(COALESCE(ic.collisdeterministic, TRUE)) \
              FROM pg_index i \
              CROSS JOIN LATERAL unnest(i.indkey::int2[], i.indcollation::oid[]) \
               AS k(attnum, coll) \
              LEFT JOIN pg_collation ic ON ic.oid = k.coll \
              WHERE i.indrelid = t.oid AND k.attnum = a.attnum), TRUE) \
             FROM pg_attribute a \
             JOIN pg_class t ON a.attrelid = t.oid \
             JOIN pg_type ty ON ty.oid = a.atttypid \
             LEFT JOIN pg_collation c ON a.attcollation = c.oid \
             WHERE t.relname = $1 AND a.attname = $2 AND NOT a.attisdropped \
             AND pg_table_is_visible(t.oid)",
            [table.into(), column.into()],
        ))
        .await?
    else {
        return Ok(ColumnCheck::Missing);
    };
    let type_name: String = row.try_get_by_index(0)?;
    let column_deterministic: bool = row.try_get_by_index(1)?;
    let indexes_deterministic: bool = row.try_get_by_index(2)?;
    if !matches!(type_name.as_str(), "text" | "varchar") {
        Ok(ColumnCheck::Unsupported(
            "the column is not text or varchar (citext ignores case, char pads)",
        ))
    } else if !column_deterministic || !indexes_deterministic {
        Ok(ColumnCheck::Unsupported(
            "the column or an index on it uses a non-deterministic collation",
        ))
    } else {
        Ok(ColumnCheck::Exact(Exactness::Exact))
    }
}

/// `SQLite`: the column's own collation and every index key on it are
/// `BINARY`.
async fn check_sqlite<C: ConnectionTrait>(
    db: &C,
    table: &str,
    column: &str,
) -> Result<ColumnCheck, DbErr> {
    let backend = DatabaseBackend::Sqlite;

    let Some(create) = db
        .query_one_raw(Statement::from_sql_and_values(
            backend,
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?",
            [table.into()],
        ))
        .await?
    else {
        return Ok(ColumnCheck::Missing);
    };
    let create: String = create.try_get_by_index(0)?;
    let has_column = db
        .query_one_raw(Statement::from_sql_and_values(
            backend,
            "SELECT 1 FROM pragma_table_info(?) WHERE name = ?",
            [table.into(), column.into()],
        ))
        .await?
        .is_some();
    if !has_column {
        return Ok(ColumnCheck::Missing);
    }
    // The column's own collation (BINARY unless declared), then the
    // collation of every index key on it.
    let mut collations: Vec<String> = sqlite_declared_collation(&create, column)
        .into_iter()
        .collect();
    for row in db
        .query_all_raw(Statement::from_sql_and_values(
            backend,
            "SELECT x.coll FROM pragma_index_list(?) AS l \
             JOIN pragma_index_xinfo(l.name) AS x \
             WHERE x.name = ? AND x.key = 1",
            [table.into(), column.into()],
        ))
        .await?
    {
        collations.push(row.try_get_by_index(0)?);
    }
    if collations
        .iter()
        .all(|collation| collation.eq_ignore_ascii_case("BINARY"))
    {
        Ok(ColumnCheck::Exact(Exactness::Exact))
    } else {
        Ok(ColumnCheck::Unsupported(
            "the column or an index on it has a collation other than BINARY",
        ))
    }
}

/// Whether the `MySQL` server has [`MYSQL_EXACT_COLLATION`].
async fn mysql_has_exact_collation<C: ConnectionTrait>(db: &C) -> Result<bool, DbErr> {
    Ok(db
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::MySql,
            "SELECT 1 FROM information_schema.COLLATIONS WHERE COLLATION_NAME = ?",
            [MYSQL_EXACT_COLLATION.into()],
        ))
        .await?
        .is_some())
}

/// The collation `create` (an `SQLite` `CREATE TABLE` statement) declares on
/// `column`, if any: the name after `COLLATE` in that column's own
/// definition, not in another column's or inside a constraint expression.
fn sqlite_declared_collation(create: &str, column: &str) -> Option<String> {
    sqlite_definitions(create)
        .into_iter()
        .find(|tokens| {
            tokens
                .first()
                .is_some_and(|name| unquote(name).eq_ignore_ascii_case(column))
        })?
        .windows(2)
        .find(|pair| pair[0].eq_ignore_ascii_case("COLLATE"))
        .map(|pair| unquote(&pair[1]))
}

/// The top-level tokens of each column or constraint definition of an
/// `SQLite` `CREATE TABLE` statement. Quoted names stay one token;
/// parenthesized parts (type sizes, `CHECK` expressions, defaults) are
/// skipped.
fn sqlite_definitions(create: &str) -> Vec<Vec<String>> {
    fn flush(word: &mut String, definitions: &mut [Vec<String>]) {
        if !word.is_empty()
            && let Some(tokens) = definitions.last_mut()
        {
            tokens.push(std::mem::take(word));
        }
        word.clear();
    }
    let Some(start) = create.find('(') else {
        return Vec::new();
    };
    let mut definitions = vec![Vec::new()];
    let mut word = String::new();
    let mut depth = 0_usize;
    let mut chars = create[start + 1..].chars().peekable();
    while let Some(ch) = chars.next() {
        let close = match ch {
            '\'' | '"' | '`' => Some(ch),
            '[' => Some(']'),
            _ => None,
        };
        if let Some(close) = close {
            let mut quoted = String::from(ch);
            while let Some(next) = chars.next() {
                quoted.push(next);
                if next == close {
                    // A doubled quote is an escaped one, not the end.
                    if close != ']' && chars.peek() == Some(&close) {
                        quoted.push(close);
                        chars.next();
                        continue;
                    }
                    break;
                }
            }
            if depth == 0 {
                flush(&mut word, &mut definitions);
                if let Some(tokens) = definitions.last_mut() {
                    tokens.push(quoted);
                }
            }
            continue;
        }
        match ch {
            '(' => {
                flush(&mut word, &mut definitions);
                depth += 1;
            }
            ')' if depth == 0 => break,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                flush(&mut word, &mut definitions);
                definitions.push(Vec::new());
            }
            ch if ch.is_whitespace() => flush(&mut word, &mut definitions),
            ch if depth == 0 => word.push(ch),
            _ => {}
        }
    }
    flush(&mut word, &mut definitions);
    definitions
}

/// An `SQLite` name token without its quotes.
fn unquote(token: &str) -> String {
    let mut chars = token.chars();
    match (chars.next(), token.chars().last()) {
        (Some(open @ ('"' | '`' | '\'')), Some(close)) if close == open && token.len() > 1 => {
            let quote = open.to_string();
            token[1..token.len() - 1].replace(&quote.repeat(2), &quote)
        }
        (Some('['), Some(']')) => token[1..token.len() - 1].to_owned(),
        _ => token.to_owned(),
    }
}

/// Whether ASCII lowercasing alone turns `username` into the value a parsed
/// `Username` has: ASCII, not empty, no surrounding whitespace, no control
/// characters.
fn lowercasing_canonicalizes(username: &str) -> bool {
    username.is_ascii()
        && !username.is_empty()
        && username.trim() == username
        && !username.chars().any(char::is_control)
}

fn is_identifier(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn quote(backend: DatabaseBackend, name: &str) -> String {
    match backend {
        DatabaseBackend::MySql => format!("`{name}`"),
        _ => format!("\"{name}\""),
    }
}

#[cfg(test)]
mod tests;
