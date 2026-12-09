//! The reshape on `MySQL`, where every DDL statement commits: three statements, each judged
//! from the catalog, so a rerun continues after any of them.

use aster_forge_db::ExecuteSql as _;
use aster_forge_db::transaction::with_transaction;
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use sea_orm_migration::SchemaManagerConnection;

use super::{Pending, add_account_key, drop_columns, execute};
use crate::ACCOUNT_PROFILES_TABLE;
use crate::accounts::import::error::AccountImportError;
use crate::accounts::import::sequence::quoted;

const BACKEND: DatabaseBackend = DatabaseBackend::MySql;

/// Drops the moved columns, every index that holds one of them, and adds the key (one statement),
/// removes `AUTO_INCREMENT` from `id`, and renames. `MySQL` keeps an index whose column is dropped
/// with the rest of its columns (a unique one becomes unique on fewer columns); the other backends
/// drop it, so this drops it too.
pub(super) async fn reshape(
    conn: &SchemaManagerConnection<'_>,
    pending: &Pending,
) -> Result<(), AccountImportError> {
    let table = quoted(BACKEND, pending.users);
    if !pending.moved.is_empty() {
        let drop_indexes: String = indexes_with(conn, pending)
            .await?
            .iter()
            .map(|index| format!("DROP INDEX {}, ", quoted(BACKEND, index)))
            .collect();
        execute(
            conn,
            &format!(
                "ALTER TABLE {table} {drop_indexes}{}, {}",
                drop_columns(BACKEND, &pending.moved),
                add_account_key(BACKEND)
            ),
        )
        .await?;
    }
    aster_forge_db::pause_point!("account_reshape.columns_dropped");
    if let Some(column_type) = auto_increment_type(conn, pending.users).await? {
        drop_auto_increment(conn, &table, &column_type).await?;
    }
    aster_forge_db::pause_point!("account_reshape.counter_dropped");
    execute(
        conn,
        &format!(
            "RENAME TABLE {table} TO {}",
            quoted(BACKEND, ACCOUNT_PROFILES_TABLE)
        ),
    )
    .await
}

/// The legacy table's indexes (not the primary key) that hold a moved column, by name.
async fn indexes_with(
    conn: &impl ConnectionTrait,
    pending: &Pending,
) -> Result<Vec<String>, AccountImportError> {
    let rows = conn
        .query_all_raw(Statement::from_sql_and_values(
            BACKEND,
            "SELECT DISTINCT INDEX_NAME, COLUMN_NAME FROM information_schema.STATISTICS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? AND INDEX_NAME <> 'PRIMARY'",
            [pending.users.into()],
        ))
        .await?;
    let mut indexes = std::collections::BTreeSet::new();
    for row in rows {
        let index: String = row.try_get_by_index(0)?;
        let column: String = row.try_get_by_index(1)?;
        if pending
            .moved
            .iter()
            .any(|moved| moved.eq_ignore_ascii_case(&column))
        {
            indexes.insert(index);
        }
    }
    Ok(indexes.into_iter().collect())
}

/// `id`'s column type when it still has `AUTO_INCREMENT`.
async fn auto_increment_type(
    conn: &impl ConnectionTrait,
    users: &'static str,
) -> Result<Option<String>, AccountImportError> {
    Ok(conn
        .query_one_raw(Statement::from_sql_and_values(
            BACKEND,
            "SELECT COLUMN_TYPE FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? AND COLUMN_NAME = 'id' \
             AND EXTRA LIKE '%auto_increment%'",
            [users.into()],
        ))
        .await?
        .map(|row| row.try_get_by_index::<String>(0))
        .transpose()?)
}

/// `MODIFY id` without `AUTO_INCREMENT`. `MySQL` refuses to change a column a foreign key uses
/// (error 1833) unless `foreign_key_checks` is off, so the statement runs with it off on one
/// pinned connection, and the setting is put back to the value it had, whatever the statement did: the
/// connection goes back to a pool.
async fn drop_auto_increment(
    conn: &SchemaManagerConnection<'_>,
    table: &str,
    column_type: &str,
) -> Result<(), AccountImportError> {
    // A transaction only pins one connection; the `ALTER` commits it implicitly, which ends
    // nothing the setting depends on.
    with_transaction(conn, async |pinned| {
        let found = pinned
            .query_one_raw(Statement::from_string(
                BACKEND,
                "SELECT CAST(@@SESSION.foreign_key_checks AS SIGNED)",
            ))
            .await?
            .map(|row| row.try_get_by_index::<i64>(0))
            .transpose()?
            .unwrap_or(1);
        pinned
            .execute_sql("SET SESSION foreign_key_checks = 0")
            .await?;
        aster_forge_db::pause_point!("account_reshape.checks_off");
        let modified = pinned
            .execute_sql(&format!(
                "ALTER TABLE {table} MODIFY {} {column_type} NOT NULL",
                quoted(BACKEND, "id")
            ))
            .await;
        // The value it found, whatever the `MODIFY` did.
        let restored = pinned
            .execute_sql(&format!("SET SESSION foreign_key_checks = {found}"))
            .await;
        modified?;
        restored?;
        Ok::<_, AccountImportError>(())
    })
    .await
}
