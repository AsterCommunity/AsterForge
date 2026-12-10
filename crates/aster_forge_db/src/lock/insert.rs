//! The write-side witnesses: [`insert_locked`] and [`Inserted::stamp`], [`ensure_locked`].

use aster_forge_utils::time::{TimestampProblem, storable};
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{
    ActiveModelTrait, ColumnTrait as _, Condition, DatabaseBackend, DbErr, EntityTrait,
    Iterable as _, PrimaryKeyToColumn as _, PrimaryKeyTrait, QueryFilter as _,
    sea_query::IntoValueTuple as _,
};

use super::{LockMode, Locked, LockedOne, LockingSelect as _, RowLock};
use crate::clock::Clock;
use crate::transaction::{InTransaction, TransactionRef, lend};
use crate::{DatabaseErrorKind, DbError, database_error_kind};
use aster_forge_logging::Instrument as _;

/// The primary key of entity `E`.
type Key<E> = <<E as EntityTrait>::PrimaryKey as PrimaryKeyTrait>::ValueType;

/// A row this transaction just inserted ([`insert_locked`]): the insert holds the row's lock
/// until the transaction ends (`PostgreSQL` and `MySQL` lock every row an `INSERT` writes; on
/// `SQLite` the transaction's writer lock covers it). It keeps the transaction it was inserted
/// in (`'t`), so [`Self::stamp`] writes there and nowhere else: a stamp has no transaction to
/// choose, and cannot rewrite a row with the same key in another transaction or database.
///
/// It is not [`Held`](super::Held): the clock is read for it only by [`Self::stamp`], which sets
/// the row's times and reports any failure as a [`StampError`], so an error after the insert can
/// never pass for one before it.
///
/// ```compile_fail,E0061
/// # use aster_forge_db::{clock::Clock, lock::Inserted, transaction::InTransaction};
/// # use chrono::TimeDelta;
/// async fn elsewhere<E: sea_orm::EntityTrait>(
///     inserted: Inserted<'_, E>,
///     other: &impl InTransaction,
///     clock: &Clock,
///     column: E::Column,
/// ) {
///     let _ = inserted.stamp(other, clock, [(column, TimeDelta::zero())]).await;
/// }
/// ```
#[derive(Debug)]
#[must_use = "an inserted row keeps its placeholder times until it is stamped"]
pub struct Inserted<'t, E: EntityTrait> {
    key: Key<E>,
    txn: TransactionRef<'t>,
}

/// Inserts `row` in `txn` unless one of its unique keys is taken, and returns the [`Inserted`]
/// witness, or `None` when a key was taken and nothing was written.
///
/// Write the times [`Inserted::stamp`] sets as placeholders (the Unix epoch): a row whose
/// transaction commits without its stamp then stays epoch-dated, and already expired where it
/// expires.
///
/// One statement, and a taken key never ends the transaction:
///
/// - `PostgreSQL` and `SQLite`: `INSERT … ON CONFLICT DO NOTHING` (a failed statement would abort
///   a `PostgreSQL` transaction), any unique key; the existing row is not locked.
/// - `MySQL`, a table with a generated key: `INSERT … ON DUPLICATE KEY UPDATE id = id`, which
///   locks a taken row exclusively, and the generated id tells an insert (non-zero) from a
///   conflict.
/// - `MySQL`, a table whose key is given: a plain `INSERT`; its duplicate-key error rolls back
///   only the statement and leaves `InnoDB`'s **shared** lock on the existing row until the
///   transaction ends. Don't lock that row afterwards where a concurrent caller can hold the same
///   shared lock: both would wait to upgrade, and `MySQL` aborts one as a deadlock.
///   `ON DUPLICATE KEY UPDATE` cannot serve here: under the `CLIENT_FOUND_ROWS` flag sqlx sets,
///   its affected-rows count is 1 for an insert and for an unchanged match alike.
///
/// A key a concurrent transaction is inserting waits for that transaction, and counts as taken
/// if it committed.
///
/// `None` says only that *some* unique key was taken, not which one. A caller that then looks
/// for the row by its own key and finds none may report a retryable outcome only when every
/// other unique key of its table collides transiently (a generated id behind a lagging
/// sequence, which each failed insert advances by one, so retries pass it); a table with other unique keys that can collide
/// persistently must not treat that outcome as retryable.
///
/// # Errors
///
/// Returns the driver error of any other failure.
pub async fn insert_locked<A>(
    txn: &impl InTransaction,
    row: A,
) -> Result<Option<Inserted<'_, A::Entity>>, DbErr>
where
    A: ActiveModelTrait + Send,
{
    let lock = RowLock::new::<A::Entity>(LockMode::Insert);
    let span = lock.span();
    async move {
        let insert = A::Entity::insert(row);
        let generated =
            <<A::Entity as EntityTrait>::PrimaryKey as PrimaryKeyTrait>::auto_increment();
        let on_conflict = match txn.get_database_backend() {
            DatabaseBackend::MySql if generated => Some(
                OnConflict::new()
                    .do_nothing_on(<A::Entity as EntityTrait>::PrimaryKey::iter())
                    .to_owned(),
            ),
            DatabaseBackend::MySql => None,
            _ => Some(OnConflict::new().do_nothing().to_owned()),
        };
        let inserted = match on_conflict {
            Some(on_conflict) => insert.on_conflict(on_conflict).exec(txn).await,
            None => insert.exec(txn).await,
        };
        let inserted = match inserted {
            Ok(result) => Ok(Some(Inserted {
                key: result.last_insert_id,
                txn: lend(txn),
            })),
            Err(DbErr::RecordNotInserted) => Ok(None),
            Err(error)
                if database_error_kind(&error) == Some(DatabaseErrorKind::UniqueConstraint) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        };
        lock.end(inserted, |inserted| {
            if inserted.is_some() {
                "inserted"
            } else {
                "taken"
            }
        })
    }
    .instrument(span)
    .await
}

impl<E: EntityTrait> Inserted<'_, E> {
    /// The primary key of the inserted row.
    #[must_use]
    pub const fn key(&self) -> &Key<E> {
        &self.key
    }

    /// Reads the clock for the inserted row, after the insert took its lock (D1), and sets each
    /// of `columns` to that reading plus its offset (`TimeDelta::zero()` for the reading itself,
    /// a lifetime for an expiry) in one `UPDATE` in the transaction the row was inserted in.
    /// Returns the values written, in the order of `columns`.
    ///
    /// # Errors
    ///
    /// A [`StampError`]: the row was written, and its times were not set.
    pub async fn stamp<const N: usize>(
        self,
        clock: &Clock,
        columns: [(E::Column, TimeDelta); N],
    ) -> Result<[DateTime<Utc>; N], StampError> {
        const { assert!(N > 0, "stamp at least one column") };
        let now = clock.read().map_err(StampError::Clock)?;
        let mut values = [now; N];
        for (value, (_, offset)) in values.iter_mut().zip(&columns) {
            *value = now
                .checked_add_signed(*offset)
                .ok_or(TimestampProblem::AfterYear9999)
                .and_then(storable)
                .map_err(StampError::Clock)?;
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "one row by its full primary key: the row the Inserted witness holds"
        )]
        let mut update = E::update_many();
        for ((column, _), value) in columns.into_iter().zip(values) {
            update = update.col_expr(column, Expr::value(value));
        }
        let mut row = Condition::all();
        for (key, value) in E::PrimaryKey::iter().zip(self.key.into_value_tuple()) {
            row = row.add(key.into_column().eq(value));
        }
        let updated = update
            .filter(row)
            .exec(&self.txn)
            .await
            .map_err(|error| StampError::Database(DbError::from(error)))?;
        if updated.rows_affected == 1 {
            Ok(values)
        } else {
            Err(StampError::RowGone)
        }
    }
}

/// Stamping a row this transaction just inserted ([`Inserted::stamp`]) failed.
///
/// **A row was written.** Return the error so the transaction rolls back. A row committed
/// anyway keeps the placeholder times it was inserted with (the Unix epoch): it is epoch-dated,
/// and where it expires, already expired. Domain errors wrap this as one variant, never as one
/// that says nothing was written.
#[derive(Debug, thiserror::Error)]
pub enum StampError {
    /// The reading, or the reading plus a column's offset, is a time no backend stores
    /// (a `Clock` reading).
    #[error("the clock read after the insert gives a time the store cannot write")]
    Clock(#[source] TimestampProblem),
    /// The `UPDATE` failed. The [`DbError`] carries Forge's classification.
    #[error("setting the inserted row's times failed")]
    Database(#[source] DbError),
    /// The `UPDATE` found no row with the inserted key: the transaction deleted the row, or
    /// changed its key, between the insert and the stamp.
    #[error("the inserted row was deleted or rekeyed before its stamp")]
    RowGone,
}

/// Ensure-and-lock: inserts `placeholder` when no row has its `key` (the columns of one unique
/// key, in index order), or else touches the existing row without changing it, then reads that
/// row under its lock and returns it as [`Locked`]: the witness of a row that now exists, locked
/// until the transaction ends.
///
/// One upsert, `INSERT … ON CONFLICT (key) DO UPDATE SET key₀ = table.key₀` (`ON DUPLICATE KEY
/// UPDATE key₀ = table.key₀` on `MySQL`): the update locks the row it touches and changes nothing, and no
/// shared lock is ever upgraded, so concurrent callers queue instead of deadlocking. Then one
/// locking read by `key`. A placeholder that takes **another** unique key of an existing row is
/// refused on every backend and changes no row: `PostgreSQL` and `SQLite` fail the upsert (the
/// conflict target is `key` only); `MySQL`'s `ON DUPLICATE KEY` matches any unique key, so it
/// touches that other row without changing it, and the read by `key` then finds nothing.
///
/// A placeholder is a dead row (expired, unused) that the caller then overwrites under the lock;
/// return any later error so the transaction rolls back, or the commit keeps it.
///
/// # Errors
///
/// The driver error of a failed statement (on `PostgreSQL` a unique-key conflict outside `key`
/// aborts the transaction), and [`DbErr::RecordNotFound`] when the placeholder took another
/// unique key on `MySQL`, or when `placeholder` does not set every column of `key`.
pub async fn ensure_locked<A, const N: usize>(
    txn: &impl InTransaction,
    placeholder: A,
    key: [<A::Entity as EntityTrait>::Column; N],
) -> Result<Locked<'_, <A::Entity as EntityTrait>::Model>, DbErr>
where
    A: ActiveModelTrait + Send,
{
    const { assert!(N > 0, "a unique key has at least one column") };
    let mut row = Condition::all();
    for column in key {
        let Some(value) = placeholder.get(column).into_value() else {
            return Err(DbErr::RecordNotFound(
                "ensure_locked: the placeholder does not set every key column".to_owned(),
            ));
        };
        row = row.add(column.eq(value));
    }
    let touched = key[0];
    let lock = RowLock::new::<A::Entity>(LockMode::Ensure);
    let span = lock.span();
    async move {
        let upserted = A::Entity::insert(placeholder)
            .on_conflict(
                OnConflict::columns(key)
                    // Qualified: unqualified, `PostgreSQL` cannot tell the row from `excluded`.
                    .value(touched, Expr::col((A::Entity::default(), touched)))
                    .to_owned(),
            )
            .exec_without_returning(txn)
            .await;
        let locked = match upserted {
            Ok(_) => match A::Entity::find().filter(row).one_for_update(txn).await {
                Ok(LockedOne::Found(row)) => Ok(row),
                Ok(LockedOne::Absent) => Err(DbErr::RecordNotFound(
                    "ensure_locked: the placeholder takes another unique key of an existing row"
                        .to_owned(),
                )),
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
        };
        lock.end(locked, |_| "locked")
    }
    .instrument(span)
    .await
}

// They open SQLite databases.
#[cfg(all(test, feature = "sqlite"))]
mod tests;
