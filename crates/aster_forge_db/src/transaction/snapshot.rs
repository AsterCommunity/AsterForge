//! Read-only transactions that observe one committed snapshot.

use super::{
    BoundaryEnd, BoundaryKind, RootConnection, TransactionObservation, boundary_span, rollback,
};
use crate::{DbError, Result};
use aster_forge_logging::Instrument;
use sea_orm::{
    AccessMode, ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbBackend, DbErr,
    ExecResult, IsolationLevel, QueryResult, Statement, TransactionOptions,
};
use std::panic::Location;
use std::pin::Pin;
use std::{future::Future, ops::AsyncFnOnce};

/// The read snapshot [`with_read_snapshot`] lends its callback: it runs queries and statements,
/// and nothing that needs a write transaction takes it.
///
/// It implements `ConnectionTrait` and nothing else (not `StreamTrait` either): not
/// [`super::InTransaction`], so no `_in`
/// method, locking read ([`crate::lock::LockingSelect`], [`crate::lock::ensure_locked`]) or lock
/// witness accepts it; not `TransactionTrait`, so it opens no savepoint and no nested boundary.
/// A snapshot holds no writer lock on `SQLite` (it begins `DEFERRED`) and is `READ ONLY` on
/// `PostgreSQL` and `MySQL`, so a lock taken in it would protect nothing on the first and fail on
/// the others. A read that takes part in a snapshot is written over `C: ConnectionTrait`.
///
/// Read-only for raw write statements is enforced at run time, not by type: an `INSERT` or
/// `UPDATE` through `ConnectionTrait` compiles, then `PostgreSQL` and `MySQL` refuse it
/// (`READ ONLY`), and on `SQLite` the rollback that ends every snapshot discards it.
///
/// A lock in a snapshot does not compile:
///
/// ```compile_fail,E0277
/// use aster_forge_db::lock::LockingSelect as _;
/// async fn locked_in_snapshot<E: sea_orm::EntityTrait>(db: &sea_orm::DatabaseConnection) {
///     let _ = aster_forge_db::transaction::with_read_snapshot(db, async |snapshot| {
///         E::find().one_for_update(snapshot).await.map(drop).map_err(aster_forge_db::DbError::from)
///     })
///     .await;
/// }
/// ```
///
/// Nor does a nested write boundary:
///
/// ```compile_fail,E0277
/// async fn write_in_snapshot(db: &sea_orm::DatabaseConnection) {
///     let _ = aster_forge_db::transaction::with_read_snapshot(db, async |snapshot| {
///         aster_forge_db::transaction::with_transaction(snapshot, async |_txn| {
///             Ok::<_, aster_forge_db::DbError>(())
///         })
///         .await
///     })
///     .await;
/// }
/// ```
///
/// A read over `ConnectionTrait` takes it, also where the connection is generic:
///
/// ```
/// use aster_forge_db::transaction::RootConnection;
/// async fn count<C: sea_orm::ConnectionTrait>(_db: &C) -> aster_forge_db::Result<u64> {
///     Ok(0)
/// }
/// async fn page<C>(db: &C) -> aster_forge_db::Result<(u64, u64)>
/// where
///     C: RootConnection + sea_orm::ConnectionTrait,
/// {
///     aster_forge_db::transaction::with_read_snapshot(db, async |snapshot| {
///         Ok((count(snapshot).await?, count(snapshot).await?))
///     })
///     .await
/// }
/// ```
#[derive(Debug)]
pub struct ReadSnapshot<T = DatabaseTransaction>(T);

/// The capability itself, as for [`super::TransactionRef`]: `SeaORM`'s queries take
/// `&impl ConnectionTrait`. Each method returns the snapshot transaction's own future unchanged.
impl<T: ConnectionTrait> ConnectionTrait for ReadSnapshot<T> {
    fn get_database_backend(&self) -> DbBackend {
        self.0.get_database_backend()
    }

    fn execute_raw<'life0, 'async_trait>(
        &'life0 self,
        stmt: Statement,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<ExecResult, DbErr>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        self.0.execute_raw(stmt)
    }

    fn execute_unprepared<'life0, 'life1, 'async_trait>(
        &'life0 self,
        sql: &'life1 str,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<ExecResult, DbErr>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        #[expect(
            clippy::disallowed_methods,
            reason = "ReadSnapshot forwards ConnectionTrait to the snapshot transaction it owns"
        )]
        self.0.execute_unprepared(sql)
    }

    fn query_one_raw<'life0, 'async_trait>(
        &'life0 self,
        stmt: Statement,
    ) -> Pin<
        Box<
            dyn Future<Output = std::result::Result<Option<QueryResult>, DbErr>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        self.0.query_one_raw(stmt)
    }

    fn query_all_raw<'life0, 'async_trait>(
        &'life0 self,
        stmt: Statement,
    ) -> Pin<
        Box<
            dyn Future<Output = std::result::Result<Vec<QueryResult>, DbErr>> + Send + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        self.0.query_all_raw(stmt)
    }
}

/// Isolation and access mode for a read snapshot on `backend`.
///
/// `SQLite` takes no transaction options (`SeaORM` would only log that they are
/// unsupported): a WAL read transaction already keeps the snapshot of its
/// first read until it ends.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`DatabaseBackend` is `#[non_exhaustive]`: SQLite takes the arm a backend sea-orm adds later takes, which `match_same_arms` keeps from being listed twice"
)]
fn snapshot_config(backend: DatabaseBackend) -> (Option<IsolationLevel>, Option<AccessMode>) {
    match backend {
        DatabaseBackend::Postgres | DatabaseBackend::MySql => (
            Some(IsolationLevel::RepeatableRead),
            Some(AccessMode::ReadOnly),
        ),
        _ => (None, None),
    }
}

/// Begins a read-only transaction in which every statement observes the same
/// committed snapshot.
///
/// `PostgreSQL` and `MySQL` run it as `REPEATABLE READ READ ONLY`; `SQLite` uses a
/// plain deferred transaction. The snapshot is not taken at begin:
/// `PostgreSQL` takes it at the first statement, `MySQL` (`InnoDB`) at the first
/// consistent read of a table, and `SQLite` at the first read. Issue the reads
/// that must agree inside the snapshot; a statement that reads no table does
/// not pin it on `MySQL`.
/// Pass the reader handle: on `SQLite` the writer pool has a single connection
/// that the snapshot would hold for its whole lifetime.
///
/// Like [`super::begin_write`], it is cancellation-safe. Crate-private (#611):
/// [`with_read_snapshot`] is the one public entry, which also releases the snapshot.
pub(crate) async fn begin_read_snapshot<C>(db: &C) -> Result<C::Transaction>
where
    C: RootConnection + ConnectionTrait,
{
    let (isolation, access) = snapshot_config(db.get_database_backend());
    db.begin_transaction(TransactionOptions {
        isolation_level: isolation,
        access_mode: access,
        sqlite_transaction_mode: None,
    })
    .await
    .map_err(|error| super::driver_error(crate::DriverStage::Begin, error))
}

/// Runs `operation` in a read-only snapshot of one committed state and always rolls it back. Use it
/// when a response is assembled from several queries that must agree with each other, such as a
/// selection and its projection; writes belong in [`super::with_transaction_retrying`]. On `SQLite`
/// it takes no writer lock, unlike a write transaction.
///
/// The callback gets a [`ReadSnapshot`]: no locks, no `_in` writes, no nested boundary (#622).
/// A raw write through `ConnectionTrait` still compiles, but never persists: `READ ONLY` refuses
/// it on `PostgreSQL` and `MySQL`, and the closing rollback discards it on `SQLite`.
///
/// The result is consistent with one committed state; it does not promise that the state is
/// still current when the response is sent.
///
/// The transaction always ends with a rollback, so nothing the callback might
/// write is ever persisted, including on `SQLite`, which has no read-only
/// mode. A failure to release a snapshot after the reads succeeded is logged
/// and does not discard the result.
///
/// # Errors
///
/// Returns the callback error unchanged, or a [`DbError`] boundary error
/// converted through `E: From<DbError>` when the snapshot cannot be started.
#[track_caller]
pub fn with_read_snapshot<C, F, T, E>(
    db: &C,
    operation: F,
) -> impl Future<Output = std::result::Result<T, E>>
where
    C: RootConnection + ConnectionTrait,
    F: for<'snapshot> AsyncFnOnce(
        &'snapshot ReadSnapshot<C::Transaction>,
    ) -> std::result::Result<T, E>,
    E: From<DbError>,
{
    let span = boundary_span(BoundaryKind::ReadSnapshot, Location::caller());
    async move {
        let mut observation = TransactionObservation::new(1);
        let snapshot = match begin_read_snapshot(db).await {
            Ok(txn) => ReadSnapshot(txn),
            Err(error) => {
                observation.finish(BoundaryEnd::BeginError);
                return Err(E::from(error));
            }
        };
        observation.phase("callback");
        let result = operation(&snapshot).await;
        observation.phase("rollback");
        match (rollback(snapshot.0).await, result.is_ok()) {
            (Ok(()), true) => observation.finish(BoundaryEnd::ReadSnapshotReleased),
            (Ok(()), false) => observation.finish(BoundaryEnd::CallbackErrorRolledBack),
            (Err(error), _) => observation.finish(BoundaryEnd::ReadSnapshotReleaseFailed(&error)),
        }
        result
    }
    .instrument(span)
}

#[cfg(test)]
mod tests {
    use super::snapshot_config;
    use sea_orm::{AccessMode, DatabaseBackend, IsolationLevel};

    #[test]
    fn network_backends_use_repeatable_read_read_only() {
        for backend in [DatabaseBackend::Postgres, DatabaseBackend::MySql] {
            assert_eq!(
                snapshot_config(backend),
                (
                    Some(IsolationLevel::RepeatableRead),
                    Some(AccessMode::ReadOnly)
                )
            );
        }
    }

    #[test]
    fn sqlite_passes_no_transaction_options() {
        assert_eq!(snapshot_config(DatabaseBackend::Sqlite), (None, None));
    }
}
