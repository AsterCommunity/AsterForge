//! [`BeginTransaction`]: the one place every transaction begins.

use aster_forge_logging::Instrument;
use sea_orm::{
    DatabaseBackend, DatabaseConnection, DatabaseExecutor, DatabaseTransaction, DbErr,
    TransactionOptions, TransactionTrait,
};
use std::future::Future;
use std::pin::Pin;

/// What [`super::begin_write`] and the boundaries begin a transaction on: a `DatabaseConnection`, a
/// `DatabaseTransaction` (a savepoint), or a migration's `DatabaseExecutor`.
///
/// Beginning a transaction on a connection is cancellation-safe: when the caller's future is
/// dropped, the transaction it was beginning is rolled back. [`super::begin_write`] says what to do
/// with a savepoint.
///
/// A function generic over the connection that begins a transaction asks for
/// `C: ConnectionTrait + BeginTransaction`:
///
/// ```
/// use aster_forge_db::transaction::{BeginTransaction, with_transaction};
/// use aster_forge_db::{DbError, ExecuteSql as _};
/// use sea_orm::ConnectionTrait;
///
/// async fn touch<C: ConnectionTrait + BeginTransaction>(db: &C) -> Result<(), DbError> {
///     with_transaction(db, async |txn| {
///         txn.execute_sql("UPDATE things SET touched = 1").await?;
///         Ok(())
///     })
///     .await
/// }
/// ```
///
/// Sealed: Forge implements it for `SeaORM`'s types.
pub trait BeginTransaction: TransactionTrait<Transaction: 'static> + Begin {}

impl BeginTransaction for DatabaseConnection {}
impl BeginTransaction for DatabaseTransaction {}
impl BeginTransaction for DatabaseExecutor<'_> {}

/// The same boxed future as `SeaORM`'s own `begin`.
pub type BeginFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, DbErr>> + Send + 'a>>;

/// How a [`BeginTransaction`] begins. Not exported, which seals it.
pub trait Begin: TransactionTrait {
    fn begin_transaction(&self, options: TransactionOptions) -> BeginFuture<'_, Self::Transaction>;
}

impl Begin for DatabaseConnection {
    fn begin_transaction(&self, options: TransactionOptions) -> BeginFuture<'_, Self::Transaction> {
        if self.get_database_backend() != DatabaseBackend::MySql {
            return direct(self, options);
        }
        // FIXME(sqlx): sqlx-mysql's `begin` is not cancellation-safe (transact-rs/sqlx#4467), so
        // BEGIN runs in its own task. Remove the task once we use a release with that fix.
        let db = self.clone();
        Box::pin(in_own_task(async move { direct(&db, options).await }))
    }
}

/// Runs `begin` in a task, inside the caller's span. A dropped caller leaves the task to finish
/// and to drop its transaction, which rolls back. A panic in the task and a runtime that shuts
/// down fail the begin.
async fn in_own_task<T: Send + 'static>(
    begin: impl Future<Output = Result<T, DbErr>> + Send + 'static,
) -> Result<T, DbErr> {
    tokio::spawn(begin.in_current_span().with_current_dispatch())
        .await
        .unwrap_or_else(|error| Err(DbErr::Custom(error.to_string())))
}

impl Begin for DatabaseTransaction {
    fn begin_transaction(&self, options: TransactionOptions) -> BeginFuture<'_, Self::Transaction> {
        direct(self, options)
    }
}

impl Begin for DatabaseExecutor<'_> {
    fn begin_transaction(
        &self,
        options: TransactionOptions,
    ) -> BeginFuture<'_, DatabaseTransaction> {
        match self {
            Self::Connection(db) => db.begin_transaction(options),
            Self::Transaction(txn) => txn.begin_transaction(options),
            Self::OwnedTransaction(txn) => txn.begin_transaction(options),
        }
    }
}

/// Begins in the caller's future.
pub(super) fn direct<C: TransactionTrait>(
    db: &C,
    options: TransactionOptions,
) -> BeginFuture<'_, C::Transaction> {
    #[expect(
        clippy::disallowed_methods,
        reason = "the one begin that every transaction boundary goes through"
    )]
    db.begin_with_options(options)
}

#[cfg(test)]
mod tests;
