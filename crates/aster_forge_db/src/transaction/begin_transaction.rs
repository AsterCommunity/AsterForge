//! [`BeginTransaction`]: the one place every transaction begins.

use aster_forge_logging::Instrument;
use sea_orm::{
    DatabaseBackend, DatabaseConnection, DatabaseExecutor, DatabaseTransaction, DbErr,
    IsolationLevel, TransactionOptions, TransactionTrait,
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

    /// The options of a write transaction begun here ([`super::begin_write`]): `BEGIN IMMEDIATE`
    /// on `SQLite`, which `PostgreSQL` and `MySQL` ignore. A savepoint (a transaction's) keeps
    /// these: it keeps its outer transaction's level, and `MySQL` refuses `SET TRANSACTION` inside
    /// a transaction.
    fn write_options(&self) -> TransactionOptions {
        write_options()
    }
}

/// [`Begin::write_options`]'s default.
fn write_options() -> TransactionOptions {
    TransactionOptions {
        sqlite_transaction_mode: Some(sea_orm::SqliteTransactionMode::Immediate),
        ..TransactionOptions::default()
    }
}

impl Begin for DatabaseConnection {
    /// A top-level transaction: on `PostgreSQL` and `MySQL` also `READ COMMITTED` (#799), set
    /// explicitly, so neither a server default nor a role's or database's
    /// `default_transaction_isolation` decides it: every statement reads the latest committed rows
    /// instead of a snapshot fixed at the transaction's first plain read. `SQLite` has no such
    /// level.
    fn write_options(&self) -> TransactionOptions {
        TransactionOptions {
            isolation_level: matches!(
                self.get_database_backend(),
                DatabaseBackend::Postgres | DatabaseBackend::MySql
            )
            .then_some(IsolationLevel::ReadCommitted),
            ..write_options()
        }
    }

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

    fn write_options(&self) -> TransactionOptions {
        match self {
            Self::Connection(db) => db.write_options(),
            Self::Transaction(txn) => txn.write_options(),
            Self::OwnedTransaction(txn) => txn.write_options(),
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
