//! Read-only transactions that observe one committed snapshot.

use super::{
    BoundaryEnd, BoundaryKind, RootConnection, TransactionObservation, boundary_span, rollback,
};
use crate::{DbError, Result};
use aster_forge_logging::Instrument;
use sea_orm::{AccessMode, ConnectionTrait, DatabaseBackend, IsolationLevel, TransactionOptions};
use std::panic::Location;
use std::{future::Future, ops::AsyncFnOnce};

/// Isolation and access mode for a read snapshot on `backend`.
///
/// `SQLite` takes no transaction options (`SeaORM` would only log that they are
/// unsupported): a WAL read transaction already keeps the snapshot of its
/// first read until it ends.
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
/// Like [`super::begin`], it is cancellation-safe. Crate-private (#611): [`with_read_snapshot`]
/// is the one public entry, which also releases the snapshot.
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

/// Runs `operation` in a read-only snapshot of one committed state and always rolls it back. Use
/// it when a response reads several queries that must agree with each other; writes belong in
/// [`super::with_transaction`]. On `SQLite` it takes no writer lock, unlike a write transaction.
///
/// Use it when a response is assembled from several queries that must agree
/// with each other, such as a selection and its projection. The result is
/// consistent with one committed state; it does not promise that the state is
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
    F: for<'txn> AsyncFnOnce(&'txn C::Transaction) -> std::result::Result<T, E>,
    E: From<DbError>,
{
    let span = boundary_span(BoundaryKind::ReadSnapshot, Location::caller());
    async move {
        let mut observation = TransactionObservation::new(1);
        let txn = match begin_read_snapshot(db).await {
            Ok(txn) => txn,
            Err(error) => {
                observation.finish(BoundaryEnd::BeginError);
                return Err(E::from(error));
            }
        };
        observation.phase("callback");
        let result = operation(&txn).await;
        observation.phase("rollback");
        match (rollback(txn).await, result.is_ok()) {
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
