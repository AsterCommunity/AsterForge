//! In-place migration of an existing username column to the lowercase
//! canonical form of `aster_forge_validation::username::Username`.

use aster_forge_db::DbError;
use aster_forge_db::transaction::{begin, commit};
use sea_orm_migration::sea_orm::{
    ConnectionTrait, DatabaseBackend, DbErr, Statement, TransactionSession, TransactionTrait,
};

/// Usernames that would collide once lowercased, found before anything was
/// changed. Each group lists the stored spellings of one canonical name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsernameCollisions(Vec<Vec<String>>);

impl UsernameCollisions {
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
    /// The column's comparison cannot be made byte-exact in place (an
    /// `SQLite` `NOCASE`/`RTRIM` collation, a non-deterministic `PostgreSQL`
    /// collation, or a `MySQL` column with a default value).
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
/// 1. Checks the column's comparison can be made byte-exact and finds the
///    usernames that collide after lowercasing. Any collision returns
///    [`UsernameMigrationError::Collisions`] listing them before anything
///    changes; nothing is ever renamed automatically.
/// 2. Lowercases every username in one transaction (rolled back on any
///    failure, on every backend).
/// 3. Last, and only on `MySQL` (the one non-transactional step), changes
///    the column, and with it its unique index, to `utf8mb4_bin`. The catalog
///    is checked first, so a rerun changes nothing. `PostgreSQL` columns with
///    a deterministic collation and `SQLite` `BINARY` columns already compare
///    bytes.
///
/// Usernames are lowercased with the database's `LOWER`; the policy they
/// were created under is ASCII-only, where every backend agrees. The `MySQL`
/// column keeps its type and nullability; a column comment is not kept.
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
    let mysql_collation = check_column(db, backend, table, column).await?;
    let collisions = find_collisions(db, backend, table, column).await?;
    if !collisions.0.is_empty() {
        return Err(UsernameMigrationError::Collisions { collisions });
    }
    let txn = begin(db).await?;
    let lowercased = txn
        .execute_raw(Statement::from_string(
            backend,
            format!(
                "UPDATE {t} SET {c} = LOWER({c}) WHERE {c} IS NOT NULL AND {differs}",
                t = quote(backend, table),
                c = quote(backend, column),
                differs = differs_from_lower(backend, &quote(backend, column)),
            ),
        ))
        .await?
        .rows_affected();
    commit(txn).await?;
    let collation_changed = match mysql_collation {
        Some(MysqlColumn {
            collation_is_binary: false,
            column_type,
            nullable,
        }) => {
            db.execute_raw(Statement::from_string(
                backend,
                format!(
                    "ALTER TABLE {t} MODIFY {c} {column_type} CHARACTER SET utf8mb4 \
                     COLLATE utf8mb4_bin {null}",
                    t = quote(backend, table),
                    c = quote(backend, column),
                    null = if nullable { "NULL" } else { "NOT NULL" },
                ),
            ))
            .await?;
            true
        }
        Some(MysqlColumn {
            collation_is_binary: true,
            ..
        })
        | None => false,
    };
    Ok(UsernameCanonicalization {
        lowercased,
        collation_changed,
    })
}

struct MysqlColumn {
    collation_is_binary: bool,
    column_type: String,
    nullable: bool,
}

/// Checks the column exists and its comparison can be made byte-exact; for
/// `MySQL`, returns what the collation change needs.
async fn check_column<C: ConnectionTrait>(
    db: &C,
    backend: DatabaseBackend,
    table: &str,
    column: &str,
) -> Result<Option<MysqlColumn>, UsernameMigrationError> {
    let missing = || UsernameMigrationError::ColumnNotFound {
        table: table.to_string(),
        column: column.to_string(),
    };
    let unsupported = |reason| UsernameMigrationError::Unsupported {
        table: table.to_string(),
        column: column.to_string(),
        reason,
    };
    match backend {
        DatabaseBackend::MySql => {
            let row = db
                .query_one_raw(Statement::from_sql_and_values(
                    backend,
                    "SELECT COLLATION_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_DEFAULT \
                     FROM information_schema.COLUMNS \
                     WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? AND COLUMN_NAME = ?",
                    [table.into(), column.into()],
                ))
                .await?
                .ok_or_else(missing)?;
            let collation: Option<String> = row.try_get_by_index(0)?;
            let column_type: String = row.try_get_by_index(1)?;
            let nullable: String = row.try_get_by_index(2)?;
            let default: Option<String> = row.try_get_by_index(3)?;
            let collation_is_binary = collation.as_deref() == Some("utf8mb4_bin");
            if !collation_is_binary && default.is_some() {
                return Err(unsupported("the column has a default value"));
            }
            Ok(Some(MysqlColumn {
                collation_is_binary,
                column_type,
                nullable: nullable == "YES",
            }))
        }
        DatabaseBackend::Postgres => {
            let row = db
                .query_one_raw(Statement::from_sql_and_values(
                    backend,
                    "SELECT COALESCE(c.collisdeterministic, TRUE) \
                     FROM pg_attribute a \
                     JOIN pg_class t ON a.attrelid = t.oid \
                     LEFT JOIN pg_collation c ON a.attcollation = c.oid \
                     WHERE t.relname = $1 AND a.attname = $2 AND NOT a.attisdropped \
                     AND pg_table_is_visible(t.oid)",
                    [table.into(), column.into()],
                ))
                .await?
                .ok_or_else(missing)?;
            let deterministic: bool = row.try_get_by_index(0)?;
            if deterministic {
                Ok(None)
            } else {
                Err(unsupported("the column uses a non-deterministic collation"))
            }
        }
        _ => {
            let row = db
                .query_one_raw(Statement::from_sql_and_values(
                    backend,
                    "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?",
                    [table.into()],
                ))
                .await?
                .ok_or_else(missing)?;
            let sql: String = row.try_get_by_index(0)?;
            let has_column = db
                .query_one_raw(Statement::from_sql_and_values(
                    backend,
                    "SELECT 1 FROM pragma_table_info(?) WHERE name = ?",
                    [table.into(), column.into()],
                ))
                .await?
                .is_some();
            if !has_column {
                return Err(missing());
            }
            let upper = sql.to_ascii_uppercase();
            if upper.contains("NOCASE") || upper.contains("RTRIM") {
                return Err(unsupported(
                    "the table declares a NOCASE or RTRIM collation",
                ));
            }
            Ok(None)
        }
    }
}

async fn find_collisions<C: ConnectionTrait>(
    db: &C,
    backend: DatabaseBackend,
    table: &str,
    column: &str,
) -> Result<UsernameCollisions, DbErr> {
    let t = quote(backend, table);
    let c = quote(backend, column);
    let rows = db
        .query_all_raw(Statement::from_string(
            backend,
            format!(
                "SELECT {c} FROM {t} WHERE {c} IS NOT NULL AND LOWER({c}) IN \
                 (SELECT LOWER({c}) FROM {t} WHERE {c} IS NOT NULL \
                  GROUP BY LOWER({c}) HAVING COUNT(*) > 1)"
            ),
        ))
        .await?;
    let mut spellings = Vec::with_capacity(rows.len());
    for row in rows {
        spellings.push(row.try_get_by_index::<String>(0)?);
    }
    spellings.sort_by(|left, right| {
        left.to_lowercase()
            .cmp(&right.to_lowercase())
            .then_with(|| left.cmp(right))
    });
    let mut groups: Vec<Vec<String>> = Vec::new();
    for spelling in spellings {
        match groups.last_mut() {
            Some(group)
                if group
                    .first()
                    .is_some_and(|first| first.to_lowercase() == spelling.to_lowercase()) =>
            {
                group.push(spelling);
            }
            Some(_) | None => groups.push(vec![spelling]),
        }
    }
    Ok(UsernameCollisions(groups))
}

/// A byte-exact "differs from its lowercase" test (`MySQL`'s default
/// collations would call `Alice` and `alice` equal).
fn differs_from_lower(backend: DatabaseBackend, column: &str) -> String {
    match backend {
        DatabaseBackend::MySql => format!("BINARY {column} <> BINARY LOWER({column})"),
        _ => format!("{column} <> LOWER({column})"),
    }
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
