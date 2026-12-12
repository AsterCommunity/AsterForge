//! Writes to several rows in primary-key order (#543).

use aster_forge_logging::Instrument as _;
use sea_orm::sea_query::{IntoValueTuple as _, LockBehavior, LockType};
use sea_orm::{
    ColumnTrait as _, Condition, DbErr, EntityTrait, Iterable as _, PrimaryKeyToColumn,
    PrimaryKeyTrait, QueryFilter as _, QuerySelect as _, QueryTrait as _, Select, TryGetableMany,
    UpdateMany,
};

use super::{LockMode, RowLock, supports_row_locks};
use crate::transaction::InTransaction;

/// The primary-key value of `E`: one column's value, or a tuple of them.
type Key<E> = <<E as EntityTrait>::PrimaryKey as PrimaryKeyTrait>::ValueType;

/// A delete or update of several rows of `E` that locks them one full primary key at a time, in
/// key order, so it never waits in a cycle with another writer that does the same.
///
/// A multi-row `DELETE` or `UPDATE` locks rows in whatever order its plan visits them, and on
/// `MySQL` a predicate over a small table can become a scan that locks every row it passes,
/// other subjects' rows included. A writer that locks in key order elsewhere can then deadlock
/// with it. `KeyOrdered` instead:
///
/// 1. reads the primary keys [`rows`](Self::rows) selects, in the transaction, without a lock
///    (its order and limit choose which rows; the writes ignore that order);
/// 2. sorts them by Rust's `Ord` of the key value and drops repeats;
/// 3. writes each row by its full primary key, in that order, with the
///    [`recheck`](Self::recheck) condition: a statement by the full key takes a record lock
///    only, whatever the optimizer makes of the table's size. With
///    [`skip_locked`](Self::skip_locked), each row is first locked by its full key with
///    `FOR UPDATE SKIP LOCKED` and the recheck condition, and a row another transaction holds,
///    or that no longer matches, is left as it is.
///
/// Without `skip_locked` there is no separate lock statement: the `UPDATE` or `DELETE` by the
/// full key takes the same row lock a `FOR UPDATE` would, waits for it the same way, and decides
/// the recheck on the row it waited for (`PostgreSQL` under `READ COMMITTED`, Forge's write
/// isolation, evaluates the condition again on the row's latest version once the lock is
/// granted, where `REPEATABLE READ` would fail with `40001` instead; `MySQL` writes with a current
/// read, not the transaction's snapshot). Locking first would only add a statement per key. So a write is
/// 1 + n statements, and 1 + 2n with `skip_locked` on `PostgreSQL` and `MySQL`, where `DELETE`
/// and `UPDATE` have no `SKIP LOCKED` of their own.
///
/// A row deleted since step 1 is no longer written. On `MySQL` (repeatable read) the statement
/// for such a key takes a gap lock there until the transaction ends, and a waiting-mode
/// statement keeps the lock on a row that failed the recheck to the end of the transaction too
/// (`PostgreSQL` does not); neither changes the order locks are taken in.
///
/// Key order is Rust's order of the key values. Another writer that locks the same rows with
/// SQL `ORDER BY` agrees with it where the database orders keys as Rust does: integers, UUIDs
/// and byte-exact strings (`binary_key`, `"C"` collation). A text key under a locale or `_ci`
/// collation can order differently.
///
/// On `SQLite` the transaction holds the database's writer lock from `BEGIN IMMEDIATE` (see the
/// [module documentation](super)), so no other writer runs between the steps, and nothing is
/// ever held by another transaction: `skip_locked` skips nothing there.
///
/// ```
/// # use aster_forge_db::lock::KeyOrdered;
/// # use sea_orm::{ColumnTrait as _, Condition, EntityTrait, QueryFilter as _, QueryOrder as _, QuerySelect as _};
/// # async fn cleanup<E: EntityTrait>(
/// #     txn: &sea_orm::DatabaseTransaction,
/// #     expires_at: E::Column,
/// #     now: chrono::DateTime<chrono::Utc>,
/// # ) -> Result<u64, sea_orm::DbErr>
/// # where <E::PrimaryKey as sea_orm::PrimaryKeyTrait>::ValueType: Ord {
/// // The oldest 256 expired rows that no one holds, still expired under their locks.
/// KeyOrdered::rows(E::find().filter(expires_at.lte(now)).order_by_asc(expires_at).limit(256))
///     .skip_locked()
///     .recheck(Condition::all().add(expires_at.lte(now)))
///     .delete(txn)
///     .await
/// # }
/// ```
#[derive(Debug)]
#[must_use = "a KeyOrdered write does nothing until `delete` or `update` runs it"]
pub struct KeyOrdered<E: EntityTrait> {
    matching: Select<E>,
    when_held: WhenHeld,
    recheck: Condition,
}

/// What a write does with a row another transaction holds.
#[derive(Clone, Copy, Debug)]
enum WhenHeld {
    /// Wait for it.
    Wait,
    /// Leave it (`SKIP LOCKED`).
    Skip,
}

impl<E: EntityTrait> KeyOrdered<E>
where
    Key<E>: Ord,
{
    /// The rows whose primary keys `matching` selects (its filter, order and limit; the selected
    /// columns are replaced by the primary key). Rows another transaction holds are waited for.
    pub fn rows(matching: Select<E>) -> Self {
        Self {
            matching,
            when_held: WhenHeld::Wait,
            recheck: Condition::all(),
        }
    }

    /// Leaves a row another transaction holds as it is instead of waiting for it (`FOR UPDATE
    /// SKIP LOCKED`): for upkeep that must not wait for a user's request.
    pub fn skip_locked(self) -> Self {
        Self {
            when_held: WhenHeld::Skip,
            ..self
        }
    }

    /// Writes only a row that still matches `condition` under its lock. `matching`'s filter is
    /// read without a lock and is not checked again: a condition another transaction may have
    /// changed since (an expiry, a state) goes here. Called again, the conditions add up.
    pub fn recheck(self, condition: Condition) -> Self {
        Self {
            recheck: self.recheck.add(condition),
            ..self
        }
    }

    /// Deletes the rows, one statement per primary key in key order, and returns how many it
    /// deleted.
    ///
    /// # Errors
    ///
    /// Returns the driver error when a statement fails, including a lock-wait timeout, which
    /// [`crate::database_error_kind`] classifies; rows written before it stay written in the
    /// transaction.
    pub fn delete(self, txn: &impl InTransaction) -> impl Future<Output = Result<u64, DbErr>> {
        // A plain `fn`: an `async fn` would keep `self` once more around `write`'s future (#759).
        self.write(txn, Write::<fn(UpdateMany<E>) -> UpdateMany<E>>::Delete)
    }

    /// Updates the rows with what `set` adds to each row's `UPDATE` (its `col_expr`s and
    /// `set`s), one statement per primary key in key order, and returns how many it updated.
    ///
    /// # Errors
    ///
    /// Returns the driver error when a statement fails, including a lock-wait timeout, which
    /// [`crate::database_error_kind`] classifies; rows written before it stay written in the
    /// transaction.
    pub fn update(
        self,
        txn: &impl InTransaction,
        set: impl Fn(UpdateMany<E>) -> UpdateMany<E>,
    ) -> impl Future<Output = Result<u64, DbErr>> {
        // A plain `fn`: an `async fn` would keep `self` once more around `write`'s future (#759).
        self.write(txn, Write::Update(set))
    }

    /// Steps 1 to 3. The key select is built before the future exists, so the future keeps a
    /// `Statement`, never the `Select` (#759).
    fn write<S: Fn(UpdateMany<E>) -> UpdateMany<E>>(
        self,
        txn: &impl InTransaction,
        write: Write<S>,
    ) -> impl Future<Output = Result<u64, DbErr>> {
        let Self {
            matching,
            when_held,
            recheck,
        } = self;
        let backend = txn.get_database_backend();
        let select = matching
            .select_only()
            .columns(key_columns::<E>())
            .build(backend);
        let skip = matches!(when_held, WhenHeld::Skip) && supports_row_locks(backend);
        let lock = RowLock::new::<E>(LockMode::KeyOrdered);
        let span = lock.span();
        async move {
            let written = async move {
                // Each row's statements are built from its key, then run through the
                // connection's own (boxed) call, not sea-orm's executor futures (#759).
                let mut keys = txn
                    .query_all_raw(select)
                    .await?
                    .iter()
                    .map(|row| Key::<E>::try_get_many_by_index(row).map_err(DbErr::from))
                    .collect::<Result<Vec<_>, _>>()?;
                keys.sort_unstable();
                keys.dedup();
                let mut written = 0;
                for key in keys {
                    let row = key_condition::<E>(key).add(recheck.clone());
                    if skip
                        && txn
                            .query_one_raw(lock_unless_held::<E>(row.clone()).build(backend))
                            .await?
                            .is_none()
                    {
                        continue;
                    }
                    let statement = match &write {
                        Write::Delete => backend.build(&delete_row::<E>(row)),
                        Write::Update(set) => {
                            let update = update_row(set, row);
                            // An update that sets nothing writes nothing, as sea-orm's
                            // `Updater::is_noop` skips it (executor/update.rs:124-126, :208-210).
                            if update.get_values().is_empty() {
                                continue;
                            }
                            backend.build(&update)
                        }
                    };
                    written = u64::saturating_add(
                        written,
                        txn.execute_raw(statement).await?.rows_affected(),
                    );
                }
                Ok(written)
            }
            .instrument(span)
            .await;
            lock.end(
                written,
                |written| {
                    if *written == 0 { "absent" } else { "found" }
                },
            )
        }
    }
}

/// The statement [`KeyOrdered`] runs per row.
enum Write<S> {
    Delete,
    /// What the closure adds to each row's `UPDATE`.
    Update(S),
}

/// The primary-key columns of `E`, in key order.
fn key_columns<E: EntityTrait>() -> impl Iterator<Item = E::Column> {
    E::PrimaryKey::iter().map(PrimaryKeyToColumn::into_column)
}

/// The `DELETE` of the one row `row` names (its full primary key and the recheck).
fn delete_row<E: EntityTrait>(row: Condition) -> sea_orm::sea_query::DeleteStatement {
    #[expect(
        clippy::disallowed_methods,
        reason = "the primitive itself: one statement per full primary key, in key order"
    )]
    E::delete_many().filter(row).into_query()
}

/// The `UPDATE` of the one row `row` names (its full primary key and the recheck), with what
/// `set` adds.
fn update_row<E: EntityTrait>(
    set: impl Fn(UpdateMany<E>) -> UpdateMany<E>,
    row: Condition,
) -> sea_orm::sea_query::UpdateStatement {
    #[expect(
        clippy::disallowed_methods,
        reason = "the primitive itself: one statement per full primary key, in key order"
    )]
    set(E::update_many()).filter(row).into_query()
}

/// The row of `key`: each primary-key column equal to its value.
fn key_condition<E: EntityTrait>(key: Key<E>) -> Condition {
    key_columns::<E>()
        .zip(key.into_value_tuple())
        .fold(Condition::all(), |row, (column, value)| {
            row.add(column.eq(value))
        })
}

/// The `SELECT … FOR UPDATE SKIP LOCKED` of the row `row` names: a row back means this
/// transaction now holds it; none means another transaction holds it, or it no longer matches.
fn lock_unless_held<E: EntityTrait>(row: Condition) -> Select<E> {
    #[expect(
        clippy::disallowed_methods,
        reason = "KeyOrdered's own skip-locked probe: it reads only the key columns, and the witness is the KeyOrdered write that follows in this transaction"
    )]
    E::find()
        .select_only()
        .columns(key_columns::<E>())
        .filter(row)
        .lock_with_behavior(LockType::Update, LockBehavior::SkipLocked)
        .limit(1)
}

// They open SQLite databases.
#[cfg(all(test, feature = "sqlite"))]
mod tests;
