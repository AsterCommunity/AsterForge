//! The reshape on `SQLite`: a table rebuild in one transaction, with foreign key enforcement off
//! (the caller's: `run_product_migrations` turns it off for product migrations) and
//! `legacy_alter_table` off, so the final rename updates the keys of the product's other tables.

use aster_forge_db::transaction::with_transaction;
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use sea_orm_migration::SchemaManagerConnection;

use super::{Pending, execute};
use crate::accounts::import::error::AccountImportError;
use crate::accounts::import::sequence::quoted;
use crate::{ACCOUNT_PROFILES_TABLE, ACCOUNTS_TABLE};

const BACKEND: DatabaseBackend = DatabaseBackend::Sqlite;

mod preflight;

/// The rebuilt table's name while it is built.
const REBUILT: &str = "aster_reshape_users";

/// One column of the legacy table that the rebuild keeps.
struct Kept {
    name: String,
    kind: String,
    not_null: bool,
    default: Option<String>,
}

/// One foreign key of the legacy table that the rebuild keeps.
struct KeptKey {
    from: String,
    table: String,
    to: String,
    on_update: String,
    on_delete: String,
}

/// Rebuilds the table without the moved columns and `AUTOINCREMENT`, with the key to the account
/// table, then renames it to the profile table.
pub(super) async fn reshape(
    conn: &SchemaManagerConnection<'_>,
    pending: &Pending,
) -> Result<(), AccountImportError> {
    if text(conn, "PRAGMA foreign_keys").await?.as_deref() == Some("1") {
        return Err(AccountImportError::ForeignKeysOn);
    }
    let users = pending.users;
    let triggers = texts(
        conn,
        Statement::from_sql_and_values(
            BACKEND,
            "SELECT name FROM sqlite_master WHERE type = 'trigger' AND tbl_name = ? ORDER BY name",
            [users.into()],
        ),
    )
    .await?;
    if !triggers.is_empty() {
        return Err(AccountImportError::TriggersOnUsers {
            table: users,
            triggers,
        });
    }
    let what = preflight::unsupported(conn, users, &pending.moved).await?;
    if !what.is_empty() {
        return Err(AccountImportError::ReshapeUnsupported { table: users, what });
    }
    let legacy_alter = text(conn, "PRAGMA legacy_alter_table").await?;
    execute(conn, "PRAGMA legacy_alter_table = OFF").await?;
    let reshaped = with_transaction(conn, async |txn| {
        if !pending.moved.is_empty() || preflight::autoincrement(txn, users).await? {
            rebuild(txn, pending).await?;
        }
        aster_forge_db::pause_point!("account_reshape.counter_dropped");
        execute(
            txn,
            &format!(
                "ALTER TABLE {} RENAME TO {}",
                quoted(BACKEND, users),
                quoted(BACKEND, ACCOUNT_PROFILES_TABLE)
            ),
        )
        .await?;
        Ok::<_, AccountImportError>(())
    })
    .await;
    // The connection's own setting, whatever the rebuild did.
    let restored = match legacy_alter.as_deref() {
        Some("1") => execute(conn, "PRAGMA legacy_alter_table = ON").await,
        _ => Ok(()),
    };
    reshaped?;
    restored
}

/// The rebuild: the kept columns, `id` a plain integer key, the kept foreign keys and the key to
/// the account table; rows copied; the old table dropped and the new one renamed to it; the kept
/// indexes created again.
async fn rebuild(conn: &impl ConnectionTrait, pending: &Pending) -> Result<(), AccountImportError> {
    let users = pending.users;
    let table = quoted(BACKEND, users);
    let kept = kept_columns(conn, users, &pending.moved).await?;
    let keys = kept_keys(conn, users, &pending.moved).await?;
    let indexes = kept_indexes(conn, users, &pending.moved).await?;
    let uniques = kept_uniques(conn, users, &pending.moved).await?;
    let mut definitions: Vec<String> = kept
        .iter()
        .map(|column| {
            if column.name == "id" {
                return format!("{} INTEGER NOT NULL PRIMARY KEY", quoted(BACKEND, "id"));
            }
            let not_null = if column.not_null { " NOT NULL" } else { "" };
            let default = column
                .default
                .as_ref()
                .map_or_else(String::new, |default| format!(" DEFAULT {default}"));
            format!(
                "{} {}{not_null}{default}",
                quoted(BACKEND, &column.name),
                column.kind
            )
        })
        .collect();
    for key in &keys {
        definitions.push(format!(
            "FOREIGN KEY ({}) REFERENCES {} ({}) ON UPDATE {} ON DELETE {}",
            quoted(BACKEND, &key.from),
            quoted(BACKEND, &key.table),
            quoted(BACKEND, &key.to),
            key.on_update,
            key.on_delete
        ));
    }
    for unique in &uniques {
        definitions.push(format!("UNIQUE ({unique})"));
    }
    definitions.push(format!(
        "FOREIGN KEY ({id}) REFERENCES {accounts} ({id}) ON DELETE RESTRICT",
        id = quoted(BACKEND, "id"),
        accounts = quoted(BACKEND, ACCOUNTS_TABLE),
    ));
    let rebuilt = quoted(BACKEND, REBUILT);
    execute(conn, &format!("DROP TABLE IF EXISTS {rebuilt}")).await?;
    execute(
        conn,
        &format!("CREATE TABLE {rebuilt} ({})", definitions.join(", ")),
    )
    .await?;
    let columns = kept
        .iter()
        .map(|column| quoted(BACKEND, &column.name))
        .collect::<Vec<_>>()
        .join(", ");
    execute(
        conn,
        &format!("INSERT INTO {rebuilt} ({columns}) SELECT {columns} FROM {table}"),
    )
    .await?;
    execute(conn, &format!("DROP TABLE {table}")).await?;
    execute(conn, &format!("ALTER TABLE {rebuilt} RENAME TO {table}")).await?;
    for index in indexes {
        execute(conn, &index).await?;
    }
    aster_forge_db::pause_point!("account_reshape.columns_dropped");
    Ok(())
}

/// The columns not moved, in order.
async fn kept_columns(
    conn: &impl ConnectionTrait,
    users: &'static str,
    moved: &[&'static str],
) -> Result<Vec<Kept>, AccountImportError> {
    let rows = conn
        .query_all_raw(Statement::from_sql_and_values(
            BACKEND,
            "SELECT name, type, \"notnull\", dflt_value FROM pragma_table_xinfo(?) \
             WHERE hidden = 0 ORDER BY cid",
            [users.into()],
        ))
        .await?;
    let mut kept = Vec::new();
    for row in rows {
        let name: String = row.try_get_by_index(0)?;
        if is_moved(&name, moved) {
            continue;
        }
        kept.push(Kept {
            name,
            kind: row.try_get_by_index(1)?,
            not_null: row.try_get_by_index::<i64>(2)? != 0,
            default: row.try_get_by_index(3)?,
        });
    }
    Ok(kept)
}

/// The legacy table's single-column foreign keys from columns not moved.
async fn kept_keys(
    conn: &impl ConnectionTrait,
    users: &'static str,
    moved: &[&'static str],
) -> Result<Vec<KeptKey>, AccountImportError> {
    let rows = conn
        .query_all_raw(Statement::from_sql_and_values(
            BACKEND,
            "SELECT \"from\", \"table\", \"to\", on_update, on_delete \
             FROM pragma_foreign_key_list(?) ORDER BY id, seq",
            [users.into()],
        ))
        .await?;
    let mut keys = Vec::new();
    for row in rows {
        let from: String = row.try_get_by_index(0)?;
        if is_moved(&from, moved) {
            continue;
        }
        keys.push(KeptKey {
            from,
            table: row.try_get_by_index(1)?,
            to: row.try_get_by_index(2)?,
            on_update: row.try_get_by_index(3)?,
            on_delete: row.try_get_by_index(4)?,
        });
    }
    Ok(keys)
}

/// The `CREATE INDEX` statements of the legacy table's declared indexes on columns not moved.
async fn kept_indexes(
    conn: &impl ConnectionTrait,
    users: &'static str,
    moved: &[&'static str],
) -> Result<Vec<String>, AccountImportError> {
    let rows = conn
        .query_all_raw(Statement::from_sql_and_values(
            BACKEND,
            "SELECT name, sql FROM sqlite_master \
             WHERE type = 'index' AND tbl_name = ? AND sql IS NOT NULL ORDER BY name",
            [users.into()],
        ))
        .await?;
    let mut indexes = Vec::new();
    for row in rows {
        let name: String = row.try_get_by_index(0)?;
        let columns = texts(
            conn,
            Statement::from_sql_and_values(
                BACKEND,
                "SELECT name FROM pragma_index_info(?)",
                [name.into()],
            ),
        )
        .await?;
        if !columns.iter().any(|column| is_moved(column, moved)) {
            indexes.push(row.try_get_by_index(1)?);
        }
    }
    Ok(indexes)
}

/// The columns of each unique constraint (not an index created by name) over kept columns only,
/// quoted and comma-separated; one over a moved column goes, as on the other backends.
async fn kept_uniques(
    conn: &impl ConnectionTrait,
    users: &'static str,
    moved: &[&'static str],
) -> Result<Vec<String>, AccountImportError> {
    let constraints = texts(
        conn,
        Statement::from_sql_and_values(
            BACKEND,
            "SELECT name FROM pragma_index_list(?) WHERE origin = 'u' ORDER BY name",
            [users.into()],
        ),
    )
    .await?;
    let mut kept = Vec::new();
    for name in constraints {
        let columns = texts(
            conn,
            Statement::from_sql_and_values(
                BACKEND,
                "SELECT name FROM pragma_index_info(?) ORDER BY seqno",
                [name.into()],
            ),
        )
        .await?;
        if !columns.iter().any(|column| is_moved(column, moved)) {
            kept.push(
                columns
                    .iter()
                    .map(|column| quoted(BACKEND, column))
                    .collect::<Vec<_>>()
                    .join(", "),
            );
        }
    }
    Ok(kept)
}

/// Whether `column` is one of the moved columns (`SQLite` compares names without ASCII case).
fn is_moved(column: &str, moved: &[&'static str]) -> bool {
    moved.iter().any(|name| name.eq_ignore_ascii_case(column))
}

/// The first column of the first row of `sql`, as text.
async fn text(
    conn: &impl ConnectionTrait,
    sql: &str,
) -> Result<Option<String>, AccountImportError> {
    Ok(conn
        .query_one_raw(Statement::from_string(BACKEND, sql.to_owned()))
        .await?
        .map(|row| {
            row.try_get_by_index::<i64>(0)
                .map(|value| value.to_string())
                .or_else(|_| row.try_get_by_index::<String>(0))
        })
        .transpose()?)
}

/// The first column of every row, as text.
async fn texts(
    conn: &impl ConnectionTrait,
    statement: Statement,
) -> Result<Vec<String>, AccountImportError> {
    Ok(conn
        .query_all_raw(statement)
        .await?
        .iter()
        .map(|row| row.try_get_by_index::<String>(0))
        .collect::<Result<Vec<_>, _>>()?)
}
