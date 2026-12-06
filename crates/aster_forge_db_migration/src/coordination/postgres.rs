//! `PostgreSQL` migration coordination: a session advisory lock on a dedicated connection. It
//! needs the `PostgreSQL` driver's pool, so it compiles only with the `postgres` feature (#293).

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
    let source_pool = database.get_postgres_connection_pool();
    let connect_options = source_pool.connect_options();
    let pool = source_pool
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
    let dedicated: DatabaseConnection = pool.into();
    // Blocking pg_advisory_lock, even in autocommit, retains a statement
    // snapshot while waiting. CONCURRENTLY may wait for that snapshot, forming
    // a cycle with the lock holder. Each try statement ends its transaction.
    loop {
        let row = dedicated
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT pg_try_advisory_lock($1)",
                [options.postgres_advisory_key.into()],
            ))
            .await?
            .ok_or_else(|| DbErr::Custom("migration lock query returned no row".into()))?;
        if row.try_get_by_index::<bool>(0)? {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let result = if options.postgres_transaction {
        super::run_transactional_migration(&dedicated, operation).await
    } else {
        operation((&dedicated).into()).await
    };
    // Explicit close releases the session lock on success/error. Cancellation
    // drops the private pool as well; this session never returns to the writer pool.
    if let Err(close_error) = dedicated.close().await {
        aster_forge_logging::warn!(
            close_error = &close_error as &dyn std::error::Error,
            "failed to close dedicated PostgreSQL migration connection"
        );
    }
    result
}
