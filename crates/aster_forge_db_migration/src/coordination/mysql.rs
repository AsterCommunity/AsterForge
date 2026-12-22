//! `MySQL` migration coordination: a named lock on a dedicated session. It needs the `MySQL`
//! driver's pool, so it compiles only with the `mysql` feature (#293).

use std::sync::Arc;

use aster_forge_db::{DriverError, DriverStage};
use sea_orm_migration::sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseExecutor, DbBackend, DbErr, RuntimeErr, Statement,
};

use super::{
    LockWait, MigrationFuture, MigrationLockError, MigrationLockOptions,
    MigrationLockOptionsProblem, MigrationLockStep, lock_session,
};

pub(super) async fn run_migration<T, F>(
    database: &DatabaseConnection,
    options: &MigrationLockOptions,
    operation: F,
) -> Result<T, MigrationLockError>
where
    F: for<'a> FnOnce(DatabaseExecutor<'a>) -> MigrationFuture<'a, T>,
{
    let dedicated_database = create_mysql_migration_connection(database).await?;
    acquire_mysql_lock(&dedicated_database, options).await?;
    let operation_result = operation((&dedicated_database).into())
        .await
        .map_err(|error| {
            MigrationLockError::Migration(DriverError::new(DriverStage::Operation, error))
        });
    let release_result = release_mysql_lock(&dedicated_database, options).await;

    let result = match (operation_result, release_result) {
        (Ok(value), Ok(())) => Ok(value),
        (Ok(_), Err(release_error)) => Err(release_error),
        (Err(error), Ok(())) => Err(error),
        // The migration's own error is the one to report; closing the session below releases
        // the lock anyway.
        (Err(error), Err(release_error)) => {
            aster_forge_logging::warn!(
                backend = "mysql",
                error = &release_error as &dyn std::error::Error,
                "failed to release the MySQL migration lock after the migration failed"
            );
            Err(error)
        }
    };

    if let Err(close_error) = dedicated_database.close().await {
        let close_error = DriverError::new(DriverStage::Close, close_error);
        aster_forge_logging::warn!(
            backend = "mysql",
            close_error = &close_error as &dyn std::error::Error,
            "failed to close dedicated MySQL migration connection"
        );
    }
    result
}

async fn create_mysql_migration_connection(
    database: &DatabaseConnection,
) -> Result<DatabaseConnection, MigrationLockError> {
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
        .map_err(|error| DbErr::Conn(RuntimeErr::SqlxError(Arc::new(error))))
        .map_err(lock_session(DriverStage::Connect))?;
    Ok(dedicated_pool.into())
}

async fn acquire_mysql_lock(
    connection: &DatabaseConnection,
    options: &MigrationLockOptions,
) -> Result<(), MigrationLockError> {
    let timeout = options
        .mysql_lock_timeout()
        .ok_or(MigrationLockError::InvalidOptions(
            MigrationLockOptionsProblem::LockTimeoutOutOfRange,
        ))?;
    let get_lock = |timeout: i64| {
        mysql_lock_query_result(
            connection,
            "SELECT GET_LOCK(?, ?)",
            [options.namespace.clone().into(), timeout.into()],
            MigrationLockStep::Acquire,
        )
    };
    let mut wait = LockWait::start(DbBackend::MySql);
    // A try that does not wait first, so a lock held by another instance is announced before the
    // blocking wait.
    if !get_lock(0).await? {
        wait.held_elsewhere();
        if !get_lock(timeout).await? {
            return Err(MigrationLockError::Timeout);
        }
    }
    wait.acquired();
    Ok(())
}

async fn release_mysql_lock(
    connection: &DatabaseConnection,
    options: &MigrationLockOptions,
) -> Result<(), MigrationLockError> {
    let released = mysql_lock_query_result(
        connection,
        "SELECT RELEASE_LOCK(?)",
        [options.namespace.clone().into()],
        MigrationLockStep::Release,
    )
    .await?;
    if released {
        Ok(())
    } else {
        Err(MigrationLockError::NotHeld)
    }
}

async fn mysql_lock_query_result<C, const N: usize>(
    connection: &C,
    sql: &str,
    values: [sea_orm_migration::sea_orm::Value; N],
    step: MigrationLockStep,
) -> Result<bool, MigrationLockError>
where
    C: ConnectionTrait,
{
    let row = connection
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::MySql,
            sql,
            values,
        ))
        .await
        .map_err(lock_session(DriverStage::Operation))?
        .ok_or(MigrationLockError::UnexpectedResult { step })?;

    // `GET_LOCK` and `RELEASE_LOCK` return 1, 0 or `NULL`; the driver decodes the integer as
    // `BIGINT` or `INT` depending on the server version.
    #[expect(
        clippy::map_err_ignore,
        reason = "the decode error of this one-column scalar only says it had another type, which `UnexpectedResult` states; its text is the driver's"
    )]
    let value = match row.try_get_by_index::<Option<i64>>(0) {
        Ok(value) => value,
        Err(_) => row
            .try_get_by_index::<Option<i32>>(0)
            .map(|value| value.map(i64::from))
            .map_err(|_| MigrationLockError::UnexpectedResult { step })?,
    };
    value
        .map(|value| value == 1)
        .ok_or(MigrationLockError::UnexpectedResult { step })
}
