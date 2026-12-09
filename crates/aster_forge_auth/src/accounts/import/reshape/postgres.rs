//! The reshape on `PostgreSQL`: one transaction.

use aster_forge_db::transaction::with_transaction;
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use sea_orm_migration::SchemaManagerConnection;

use super::{Pending, add_account_key, drop_columns, execute};
use crate::accounts::import::error::AccountImportError;
use crate::accounts::import::sequence::quoted;
use crate::shared::ACCOUNT_PROFILES_TABLE;

const BACKEND: DatabaseBackend = DatabaseBackend::Postgres;

/// Drops the moved columns and adds the key, removes `id`'s identity or sequence, and renames,
/// all in one transaction (a savepoint inside the migration's).
pub(super) async fn reshape(
    conn: &SchemaManagerConnection<'_>,
    pending: &Pending,
) -> Result<(), AccountImportError> {
    let users = pending.users;
    let table = quoted(BACKEND, users);
    with_transaction(conn, async |txn| {
        if !pending.moved.is_empty() {
            execute(
                txn,
                &format!(
                    "ALTER TABLE {table} {}, {}",
                    drop_columns(BACKEND, &pending.moved),
                    add_account_key(BACKEND)
                ),
            )
            .await?;
        }
        aster_forge_db::pause_point!("account_reshape.columns_dropped");
        drop_counter(txn, users, &table).await?;
        aster_forge_db::pause_point!("account_reshape.counter_dropped");
        execute(
            txn,
            &format!(
                "ALTER TABLE {table} RENAME TO {}",
                quoted(BACKEND, ACCOUNT_PROFILES_TABLE)
            ),
        )
        .await?;
        Ok::<_, AccountImportError>(())
    })
    .await
}

/// Removes `id`'s counter: an identity column loses its identity (and its sequence with it); a
/// serial column loses its default and its sequence. Either is refused while another column's
/// default draws from that sequence. A default that draws from a sequence `id` does not own (or
/// any other default) is dropped, and the sequence left alone.
async fn drop_counter(
    txn: &impl ConnectionTrait,
    users: &'static str,
    table: &str,
) -> Result<(), AccountImportError> {
    let Some(sequence) = txn
        .query_one_raw(Statement::from_sql_and_values(
            BACKEND,
            "SELECT pg_get_serial_sequence($1, 'id')",
            [users.into()],
        ))
        .await?
        .map(|row| row.try_get_by_index::<Option<String>>(0))
        .transpose()?
        .flatten()
    else {
        // No sequence of its own: a default (an unowned sequence's `nextval`, a constant) still
        // hands out ids; drop it and leave whatever it read from to its owner.
        return execute(
            txn,
            &format!("ALTER TABLE {table} ALTER COLUMN \"id\" DROP DEFAULT"),
        )
        .await;
    };
    // Column defaults that draw from the sequence (`nextval`), other than `id`'s own.
    let others = txn
        .query_all_raw(Statement::from_sql_and_values(
            BACKEND,
            "SELECT n.nspname || '.' || c.relname || '.' || a.attname \
             FROM pg_depend d \
             JOIN pg_attrdef ad ON ad.oid = d.objid \
             JOIN pg_class c ON c.oid = ad.adrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_attribute a ON a.attrelid = ad.adrelid AND a.attnum = ad.adnum \
             WHERE d.classid = 'pg_attrdef'::regclass AND d.refobjid = $1::regclass \
             AND NOT (ad.adrelid = to_regclass($2) AND a.attname = 'id') \
             ORDER BY 1",
            [sequence.clone().into(), users.into()],
        ))
        .await?
        .iter()
        .map(|row| row.try_get_by_index::<String>(0))
        .collect::<Result<Vec<_>, _>>()?;
    if !others.is_empty() {
        return Err(AccountImportError::SequenceInUse {
            table: users,
            columns: others,
        });
    }
    let identity = txn
        .query_one_raw(Statement::from_sql_and_values(
            BACKEND,
            "SELECT attidentity::text FROM pg_attribute \
             WHERE attrelid = to_regclass($1) AND attname = 'id'",
            [users.into()],
        ))
        .await?
        .map(|row| row.try_get_by_index::<String>(0))
        .transpose()?
        .unwrap_or_default();
    if !identity.is_empty() {
        return execute(
            txn,
            &format!("ALTER TABLE {table} ALTER COLUMN \"id\" DROP IDENTITY"),
        )
        .await;
    }
    execute(
        txn,
        &format!("ALTER TABLE {table} ALTER COLUMN \"id\" DROP DEFAULT"),
    )
    .await?;
    // The name comes from the catalog, quoted where it needs it.
    execute(txn, &format!("DROP SEQUENCE {sequence}")).await
}
