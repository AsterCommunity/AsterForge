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
    /// Usernames outside ASCII, which no username policy allows and whose
    /// lowercase form would depend on locale and collation. Nothing was
    /// changed: fix them by hand, then rerun.
    #[error(
        "{} username(s) are not ASCII; nothing was changed. Fix them by hand, then rerun: {}",
        usernames.len(),
        usernames.join(", ")
    )]
    NonAscii {
        /// The non-ASCII usernames.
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
    /// The column's comparison cannot be made byte-exact in place (an
    /// `SQLite` `NOCASE`/`RTRIM` collation, a non-deterministic `PostgreSQL`
    /// collation, a `MySQL` column with a default value or of another type
    /// than `CHAR`, `VARCHAR`, `BINARY` or `VARBINARY`).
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
/// 1. Checks in the catalog that the column's comparison can be made
///    byte-exact.
/// 2. In one transaction, with the table's writers held off (`LOCK TABLE ...
///    IN SHARE ROW EXCLUSIVE MODE` on `PostgreSQL`, the rows read `FOR
///    UPDATE` on `MySQL`; `SQLite` has one writer): reads every username,
///    refuses non-ASCII ones ([`UsernameMigrationError::NonAscii`]) and
///    usernames that collide after ASCII lowercasing
///    ([`UsernameMigrationError::Collisions`]) before changing anything, and
///    never renames; then rewrites each username that is not lowercase to
///    its ASCII lowercase form, computed here rather than by the database's
///    locale- and collation-dependent `LOWER`.
/// 3. Last, and only on `MySQL` (the one non-transactional step), changes
///    the column, and with it its unique index, to a binary `utf8mb4`
///    collation (`utf8mb4_0900_bin` where the server has it, else
///    `utf8mb4_bin`). The catalog is checked first: a binary collation or a
///    `binary`/`varbinary` column is left as it is, so a rerun changes
///    nothing. `PostgreSQL` columns with a deterministic collation and
///    `SQLite` `BINARY` columns already compare bytes.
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
    let mysql_column = check_column(db, backend, table, column).await?;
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
    let collation_changed = match mysql_column {
        Some(MysqlColumn::NeedsBinaryCollation {
            column_type,
            nullable,
        }) => {
            let collation = mysql_binary_collation(db).await?;
            db.execute_raw(Statement::from_string(
                backend,
                format!(
                    "ALTER TABLE {t} MODIFY {c} {column_type} CHARACTER SET utf8mb4 \
                     COLLATE {collation} {null}",
                    null = if nullable { "NULL" } else { "NOT NULL" },
                ),
            ))
            .await?;
            true
        }
        Some(MysqlColumn::AlreadyBinary) | None => false,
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
    let mut non_ascii: Vec<String> = usernames
        .iter()
        .filter(|username| !username.is_ascii())
        .cloned()
        .collect();
    if !non_ascii.is_empty() {
        non_ascii.sort();
        return Err(UsernameMigrationError::NonAscii {
            usernames: non_ascii,
        });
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

/// `utf8mb4_0900_bin` (NO PAD) where the server has it, else `utf8mb4_bin`.
async fn mysql_binary_collation<C: ConnectionTrait>(db: &C) -> Result<&'static str, DbErr> {
    let has_0900 = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::MySql,
            "SELECT 1 FROM information_schema.COLLATIONS WHERE COLLATION_NAME = 'utf8mb4_0900_bin'",
        ))
        .await?
        .is_some();
    Ok(if has_0900 {
        "utf8mb4_0900_bin"
    } else {
        "utf8mb4_bin"
    })
}

enum MysqlColumn {
    AlreadyBinary,
    NeedsBinaryCollation { column_type: String, nullable: bool },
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
                    "SELECT DATA_TYPE, COLLATION_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_DEFAULT \
                     FROM information_schema.COLUMNS \
                     WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? AND COLUMN_NAME = ?",
                    [table.into(), column.into()],
                ))
                .await?
                .ok_or_else(missing)?;
            let data_type: String = row.try_get_by_index(0)?;
            let collation: Option<String> = row.try_get_by_index(1)?;
            let column_type: String = row.try_get_by_index(2)?;
            let nullable: String = row.try_get_by_index(3)?;
            let default: Option<String> = row.try_get_by_index(4)?;
            match data_type.to_ascii_lowercase().as_str() {
                "binary" | "varbinary" => Ok(Some(MysqlColumn::AlreadyBinary)),
                "char" | "varchar" => {
                    let collation = collation.unwrap_or_default();
                    if collation.starts_with("utf8mb4_") && collation.ends_with("_bin") {
                        Ok(Some(MysqlColumn::AlreadyBinary))
                    } else if default.is_some() {
                        Err(unsupported("the column has a default value"))
                    } else {
                        Ok(Some(MysqlColumn::NeedsBinaryCollation {
                            column_type,
                            nullable: nullable == "YES",
                        }))
                    }
                }
                _ => Err(unsupported(
                    "the column is not CHAR, VARCHAR, BINARY or VARBINARY",
                )),
            }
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
