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

/// Drops the moved columns and adds the key (one statement), removes `AUTO_INCREMENT` from `id`,
/// and renames.
pub(super) async fn reshape(
    conn: &SchemaManagerConnection<'_>,
    pending: &Pending,
) -> Result<(), AccountImportError> {
    let table = quoted(BACKEND, pending.users);
    if !pending.moved.is_empty() {
        execute(
            conn,
            &format!(
                "ALTER TABLE {table} {}, {}",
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
/// pinned connection, and the setting is turned back on whatever the statement did: the
/// connection goes back to a pool.
async fn drop_auto_increment(
    conn: &SchemaManagerConnection<'_>,
    table: &str,
    column_type: &str,
) -> Result<(), AccountImportError> {
    // A transaction only pins one connection; the `ALTER` commits it implicitly, which ends
    // nothing the setting depends on.
    with_transaction(conn, async |pinned| {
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
        let restored = pinned
            .execute_sql("SET SESSION foreign_key_checks = 1")
            .await;
        modified?;
        restored?;
        Ok::<_, AccountImportError>(())
    })
    .await
}
