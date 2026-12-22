//! `PostgreSQL` migration coordination: a session advisory lock on a dedicated connection. It
//! needs the `PostgreSQL` driver's pool, so it compiles only with the `postgres` feature (#293).

use std::sync::Arc;

use aster_forge_db::{DriverError, DriverStage};
use sea_orm_migration::sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseExecutor, DbBackend, DbErr, RuntimeErr, Statement,
};

use super::{
    LockWait, MigrationFuture, MigrationLockError, MigrationLockOptions, MigrationLockStep,
    lock_session,
};

pub(super) async fn run_migration<T, F>(
    database: &DatabaseConnection,
    options: &MigrationLockOptions,
    operation: F,
) -> Result<T, MigrationLockError>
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
        .map_err(|error| DbErr::Conn(RuntimeErr::SqlxError(Arc::new(error))))
        .map_err(lock_session(DriverStage::Connect))?;
    let dedicated: DatabaseConnection = pool.into();
    // Blocking pg_advisory_lock, even in autocommit, retains a statement
    // snapshot while waiting. CONCURRENTLY may wait for that snapshot, forming
    // a cycle with the lock holder. Each try statement ends its transaction.
    let mut wait = LockWait::start(DbBackend::Postgres);
    let timeout = std::time::Duration::from_secs(options.lock_timeout_seconds());
    let poll_interval = std::time::Duration::from_millis(25);
    let started = tokio::time::Instant::now();
    let deadline = started.checked_add(timeout);
    loop {
        let query = dedicated.query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT pg_try_advisory_lock($1)",
            [options.postgres_advisory_key.into()],
        ));
        // Bound the query itself by the remaining budget: a stalled driver answer must not
        // extend the wait past the configured timeout. Closing the session on timeout also
        // releases any lock the server granted after the client gave up.
        let result = match deadline {
            Some(deadline) => {
                if let Ok(result) = tokio::time::timeout_at(deadline, query).await {
                    result
                } else {
                    close_session(dedicated).await;
                    return Err(MigrationLockError::Timeout);
                }
            }
            None => query.await,
        };
        let row = result
            .map_err(lock_session(DriverStage::Operation))?
            .ok_or(MigrationLockError::UnexpectedResult {
                step: MigrationLockStep::Acquire,
            })?;
        #[expect(
            clippy::map_err_ignore,
            reason = "the decode error of this one-column scalar only says it had another type, which `UnexpectedResult` states; its text is the driver's"
        )]
        let acquired =
            row.try_get_by_index::<bool>(0)
                .map_err(|_| MigrationLockError::UnexpectedResult {
                    step: MigrationLockStep::Acquire,
                })?;
        if acquired {
            break;
        }
        wait.held_elsewhere();
        let Some(deadline) = deadline else {
            tokio::time::sleep(poll_interval).await;
            continue;
        };
        let now = tokio::time::Instant::now();
        if now >= deadline {
            // Close the private pool: this session never took the lock, and the wait is over.
            close_session(dedicated).await;
            return Err(MigrationLockError::Timeout);
        }
        let next_poll = now.checked_add(poll_interval).unwrap_or(deadline);
        tokio::time::sleep_until(next_poll.min(deadline)).await;
    }
    wait.acquired();
    let result = if options.postgres_callback == super::PostgresCallback::InTransaction {
        super::run_transactional_migration(&dedicated, operation).await
    } else {
        operation((&dedicated).into()).await.map_err(|error| {
            MigrationLockError::Migration(DriverError::new(DriverStage::Operation, error))
        })
    };
    // Explicit close releases the session lock on success/error. Cancellation
    // drops the private pool as well; this session never returns to the writer pool.
    close_session(dedicated).await;
    result
}

async fn close_session(dedicated: DatabaseConnection) {
    if let Err(close_error) = dedicated.close().await {
        let close_error = DriverError::new(DriverStage::Close, close_error);
        aster_forge_logging::warn!(
            backend = "postgres",
            close_error = &close_error as &dyn std::error::Error,
            "failed to close dedicated PostgreSQL migration connection"
        );
    }
}
