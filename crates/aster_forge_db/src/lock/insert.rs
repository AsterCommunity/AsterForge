//! The write-side witnesses: [`insert_locked`] and [`Inserted::stamp`], [`ensure_locked`].

use aster_forge_utils::time::{TimestampProblem, storable};
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::sea_query::{Expr, OnConflict, Query};
use sea_orm::{
    ActiveModelTrait, ColumnTrait as _, Condition, ConnectionTrait as _, DatabaseBackend, DbErr,
    EntityTrait, IntoActiveModel, Iterable as _, ModelTrait, PrimaryKeyToColumn, PrimaryKeyTrait,
    QueryFilter as _, QueryTrait as _, TryFromU64 as _, TryGetableMany as _,
    sea_query::FromValueTuple as _, sea_query::IntoValueTuple as _,
};

use super::{LockMode, Locked, LockedOne, LockingSelect as _, RowLock};
use crate::clock::TxnClock;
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
/// # use aster_forge_db::{clock::TxnClock, lock::Inserted, transaction::InTransaction};
/// # use chrono::TimeDelta;
/// async fn elsewhere<E: sea_orm::EntityTrait>(
///     inserted: Inserted<'_, E>,
///     other: &impl InTransaction,
///     clock: &TxnClock,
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
pub fn insert_locked<A>(
    txn: &impl InTransaction,
    row: A,
) -> impl Future<Output = Result<Option<Inserted<'_, A::Entity>>, DbErr>>
where
    A: ActiveModelTrait + Send,
{
    // The statement is built before the future exists, and run through the connection's own
    // (boxed) call, so the future holds a `Statement`, not the row or sea-orm's insert executor
    // futures and their copies of the query (#759). The statement and the key are sea-orm
    // 2.0.4's own: `Insert::one` (query/insert.rs:98-101) takes the given key unless the key is
    // generated, `Insert::exec` (executor/insert.rs:201-211) adds `returning_pk` (:602-610)
    // where the backend supports `RETURNING`, and `exec_insert` (:435-486) reads the key.
    let backend = txn.get_database_backend();
    let generated = <<A::Entity as EntityTrait>::PrimaryKey as PrimaryKeyTrait>::auto_increment();
    let returning = txn.support_returning();
    // Only the path without `RETURNING` reads the given key.
    let given = if generated || returning {
        None
    } else {
        row.get_primary_key_value()
    };
    let mut insert = A::Entity::insert(row);
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "`DatabaseBackend` is `#[non_exhaustive]`: PostgreSQL and SQLite take the standard `ON CONFLICT DO NOTHING`, as a backend sea-orm adds later does"
    )]
    match backend {
        DatabaseBackend::MySql if generated => {
            insert = insert.on_conflict(
                OnConflict::new()
                    .do_nothing_on(<A::Entity as EntityTrait>::PrimaryKey::iter())
                    .to_owned(),
            );
        }
        DatabaseBackend::MySql => {}
        _ => insert = insert.on_conflict(OnConflict::new().do_nothing().to_owned()),
    }
    let mut query = insert.into_query();
    if returning {
        query.returning(Query::returning().exprs(
            <A::Entity as EntityTrait>::PrimaryKey::iter().map(|key| {
                let column = key.into_column();
                column.select_as(column.into_returning_expr(backend))
            }),
        ));
    }
    let statement = backend.build(&query);
    let lock = RowLock::new::<A::Entity>(LockMode::Insert);
    let span = lock.span();
    async move {
        let inserted: Result<Option<Key<A::Entity>>, DbErr> = if returning {
            match txn.query_all_raw(statement).await {
                // `exec_insert`: the last row returned, its key columns read by name; none
                // returned is `RecordNotInserted`, a taken key.
                Ok(mut rows) => match rows.pop() {
                    Some(row) => {
                        let columns: Vec<String> = <A::Entity as EntityTrait>::PrimaryKey::iter()
                            .map(|key| sea_orm::Iden::to_string(&key))
                            .collect();
                        Key::<A::Entity>::try_get_many(&row, "", &columns)
                            .map(Some)
                            .map_err(|_unreadable| DbErr::UnpackInsertId)
                    }
                    None => Ok(None),
                },
                Err(error) => Err(error),
            }
        } else {
            match txn.execute_raw(statement).await {
                // `exec_insert`'s guard for a backend without `RETURNING`: no row written is a
                // taken key, never an `Inserted`. Unreachable on MySQL, the only such backend
                // Forge runs (a taken key is a unique-constraint error, or one affected row
                // under `CLIENT_FOUND_ROWS`), so its mutant survives; kept for parity.
                Ok(result) if result.rows_affected() == 0 => Ok(None),
                Ok(result) => match given {
                    Some(key) => Ok(Some(Key::<A::Entity>::from_value_tuple(key))),
                    // `ON DUPLICATE KEY UPDATE id = id` on a taken key reports no new id.
                    None if backend == DatabaseBackend::MySql && result.last_insert_id() == 0 => {
                        Ok(None)
                    }
                    None => Key::<A::Entity>::try_from_u64(result.last_insert_id())
                        .map(Some)
                        .map_err(|_unreadable| DbErr::UnpackInsertId),
                },
                Err(error) => Err(error),
            }
        };
        let inserted = match inserted {
            Ok(key) => Ok(key.map(|key| Inserted {
                key,
                txn: lend(txn),
            })),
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
        clock: &TxnClock,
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
        // Built first and run through the connection's own (boxed) call (#759).
        let statement = update.filter(row).build(self.txn.get_database_backend());
        let updated = self
            .txn
            .execute_raw(statement)
            .await
            .map_err(|error| StampError::Database(DbError::from(error)))?;
        if updated.rows_affected() == 1 {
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

/// Ensure-and-lock: inserts `placeholder` when no row has its primary key, or else touches the
/// existing row without changing it, then reads that row under its lock and returns it as
/// [`Locked`]: the witness of a row that now exists, locked until the transaction ends.
///
/// The placeholder is a whole row (a `Model`, not an `ActiveModel`), so every column of the key
/// is set by its type (#611): there is no placeholder with an unset key to refuse.
///
/// One upsert, `INSERT … ON CONFLICT (pk) DO UPDATE SET pk₀ = table.pk₀` (`ON DUPLICATE KEY
/// UPDATE pk₀ = table.pk₀` on `MySQL`): the update locks the row it touches and changes nothing,
/// and no shared lock is ever upgraded, so concurrent callers queue instead of deadlocking. Then
/// one locking read by the primary key. A placeholder that takes **another** unique key of an
/// existing row is refused on every backend, as a [`DatabaseErrorKind::UniqueConstraint`], and
/// changes no row: `PostgreSQL` and `SQLite` fail the upsert (the conflict target is the primary
/// key only); `MySQL`'s `ON DUPLICATE KEY` matches any unique key, so it touches that other row
/// without changing it, and the read by the primary key then finds nothing, which is reported
/// as [`DbError::Inferred`] with the same kind.
///
/// A placeholder is a dead row (expired, unused) that the caller then overwrites under the lock;
/// return any later error so the transaction rolls back, or the commit keeps it.
///
/// The read finds the row by the placeholder's own key values, so the key must round-trip: a key
/// column the database normalizes on write (a datetime it truncates, a collation that folds case
/// or trailing spaces) can make the read miss the row the upsert touched, which is then reported
/// as the unique-key conflict below.
///
/// # Errors
///
/// The [`DbError`] of a failed statement (on `PostgreSQL` a unique-key conflict outside the
/// primary key aborts the transaction), or [`DbError::Inferred`] with
/// [`DatabaseErrorKind::UniqueConstraint`] when the placeholder took another unique key on
/// `MySQL`.
pub fn ensure_locked<M>(
    txn: &impl InTransaction,
    placeholder: M,
) -> impl Future<Output = Result<Locked<'_, M>, DbError>>
where
    M: ModelTrait + IntoActiveModel<<M::Entity as EntityTrait>::ActiveModel>,
    M::Entity: EntityTrait<Model = M>,
    <M::Entity as EntityTrait>::ActiveModel: Send,
{
    let key: Vec<<M::Entity as EntityTrait>::Column> =
        <M::Entity as EntityTrait>::PrimaryKey::iter()
            .map(PrimaryKeyToColumn::into_column)
            .collect();
    let row = key.iter().fold(Condition::all(), |row, column| {
        row.add(column.eq(placeholder.get(*column)))
    });
    // The upsert is built before the future exists, so the future holds a `Statement`, not the
    // placeholder (#759); `exec_without_returning` is one `execute` of it (executor/insert.rs:
    // 216-224, :489-498). Every entity has a primary key of at least one column.
    let upsert = key.first().map(|&touched| {
        let backend = txn.get_database_backend();
        backend.build(
            &M::Entity::insert(placeholder.into_active_model())
                .on_conflict(
                    OnConflict::columns(key.iter().copied())
                        // Qualified: unqualified, `PostgreSQL` cannot tell the row from
                        // `excluded`.
                        .value(touched, Expr::col((M::Entity::default(), touched)))
                        .to_owned(),
                )
                .into_query(),
        )
    });
    let lock = RowLock::new::<M::Entity>(LockMode::Ensure);
    let span = lock.span();
    async move {
        let Some(upsert) = upsert else {
            return lock.end(
                Err(DbError::Inferred {
                    kind: DatabaseErrorKind::IntegrityConstraint,
                    what: "ensure_locked: the entity has no primary key",
                }),
                |_| "locked",
            );
        };
        let locked = match txn.execute_raw(upsert).await {
            Ok(_) => match M::Entity::find().filter(row).one_for_update(txn).await {
                Ok(LockedOne::Found(row)) => Ok(row),
                Ok(LockedOne::Absent) => Err(DbError::Inferred {
                    kind: DatabaseErrorKind::UniqueConstraint,
                    what: "the placeholder takes another unique key of an existing row",
                }),
                Err(error) => Err(DbError::from(error)),
            },
            Err(error) => Err(DbError::from(error)),
        };
        lock.end(locked, |_| "locked")
    }
    .instrument(span)
}

// They open SQLite databases.
#[cfg(all(test, feature = "sqlite"))]
mod tests;
