//! `MySQL` migration coordination: a named lock on a dedicated session. It needs the `MySQL`
//! driver's pool, so it compiles only with the `mysql` feature (#293).

use std::sync::Arc;

use sea_orm_migration::sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseExecutor, DbBackend, DbErr, RuntimeErr, Statement,
};

use super::{MigrationFuture, MigrationLockOptions};

pub(super) async fn run_migration<T, F>(
    database: &DatabaseConnection,
    options: &MigrationLockOptions,
    operation: F,
) -> Result<T, DbErr>
where
    F: for<'a> FnOnce(DatabaseExecutor<'a>) -> MigrationFuture<'a, T>,
{
    let dedicated_database = create_mysql_migration_connection(database).await?;
    acquire_mysql_lock(&dedicated_database, options).await?;
    let operation_result = operation((&dedicated_database).into()).await;
    let release_result = release_mysql_lock(&dedicated_database, options).await;

    let result = match (operation_result, release_result) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(release_error)) => Err(release_error),
        (Err(operation_error), Err(release_error)) => Err(DbErr::Custom(format!(
            "migration operation failed: {operation_error}; additionally failed to release \
             the MySQL migration lock: {release_error}"
        ))),
    };

    if let Err(close_error) = dedicated_database.close().await {
        aster_forge_logging::warn!(
            close_error = &close_error as &dyn std::error::Error,
            "failed to close dedicated MySQL migration connection"
        );
    }
    result
}

async fn create_mysql_migration_connection(
    database: &DatabaseConnection,
) -> Result<DatabaseConnection, DbErr> {
    let source_pool = database.get_mysql_connection_pool();
    let connect_options = source_pool.connect_options();
    let dedicated_pool = source_pool
        .options()
        .clone()
        .max_connections(1)
        .min_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
        .test_before_acquire(false)
        .before_acquire(|_, _| Box::pin(async { Ok(true) }))
        .after_release(|_, _| Box::pin(async { Ok(true) }))
        .connect_with((*connect_options).clone())
        .await
        .map_err(|error| DbErr::Conn(RuntimeErr::SqlxError(Arc::new(error))))?;
    Ok(dedicated_pool.into())
}

async fn acquire_mysql_lock(
    connection: &DatabaseConnection,
    options: &MigrationLockOptions,
) -> Result<(), DbErr> {
    let timeout = i64::try_from(options.mysql_timeout_seconds).map_err(|_| {
        DbErr::Custom("MySQL migration lock timeout exceeds signed 64-bit range".to_string())
    })?;
    let acquired = mysql_lock_query_result(
        connection,
        "SELECT GET_LOCK(?, ?)",
        [options.namespace.clone().into(), timeout.into()],
        "acquire",
    )
    .await?;
    if acquired {
        Ok(())
    } else {
        Err(DbErr::Custom(format!(
            "timed out after {} seconds waiting for MySQL migration lock '{}'",
            options.mysql_timeout_seconds, options.namespace
        )))
    }
}

async fn release_mysql_lock(
    connection: &DatabaseConnection,
    options: &MigrationLockOptions,
) -> Result<(), DbErr> {
    let released = mysql_lock_query_result(
        connection,
        "SELECT RELEASE_LOCK(?)",
        [options.namespace.clone().into()],
        "release",
    )
    .await?;
    if released {
        Ok(())
    } else {
        Err(DbErr::Custom(format!(
            "MySQL migration lock '{}' was not owned by the migration connection",
            options.namespace
        )))
    }
}

async fn mysql_lock_query_result<C, const N: usize>(
    connection: &C,
    sql: &str,
    values: [sea_orm_migration::sea_orm::Value; N],
    operation: &str,
) -> Result<bool, DbErr>
where
    C: ConnectionTrait,
{
    let row = connection
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::MySql,
            sql,
            values,
        ))
        .await?
        .ok_or_else(|| {
            DbErr::Custom(format!(
                "MySQL migration lock {operation} query returned no rows"
            ))
        })?;

    if let Ok(value) = row.try_get_by_index::<Option<i64>>(0) {
        return value.map(|value| value == 1).ok_or_else(|| {
            DbErr::Custom(format!(
                "MySQL migration lock {operation} query returned NULL"
            ))
        });
    }
    if let Ok(value) = row.try_get_by_index::<Option<i32>>(0) {
        return value.map(|value| value == 1).ok_or_else(|| {
            DbErr::Custom(format!(
                "MySQL migration lock {operation} query returned NULL"
            ))
        });
    }

    Err(DbErr::Custom(format!(
        "failed to decode MySQL migration lock {operation} result"
    )))
}
