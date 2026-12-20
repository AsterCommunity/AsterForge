//! Backend-independent exclusive row locking inside write transactions, and the lock witnesses
//! a [`Clock`](crate::clock::Clock) reads after (#286, #404).
//!
//! A write that depends on a row it read must lock that row in the same
//! transaction, otherwise a concurrent writer can change it between the read
//! and the write. `PostgreSQL` and `MySQL` take a row lock with
//! `SELECT ... FOR UPDATE`. `SQLite` has no row locks (`FOR UPDATE` is a syntax
//! error); instead every Forge write transaction
//! ([`crate::transaction::begin_write`], `with_transaction` and the helpers built on
//! them) starts with `BEGIN IMMEDIATE` and holds the database's writer lock from
//! BEGIN to its end, so it excludes every other writer, in this pool or in
//! another pool or process on the same file. A second writer waits at its own
//! BEGIN, for up to its busy timeout, and fails there with
//! [`crate::DatabaseErrorKind::LockTimeout`] if the lock stays held; it never
//! fails halfway, after reading a snapshot another writer has since changed.
//! Forge's `SQLite` writer pool also holds a single connection, so writers in
//! one process queue for that connection before they reach BEGIN.
//!
//! [`LockingSelect`] chooses the right form from the connection's backend, so
//! repository code expresses the intent once instead of matching on the
//! backend at every call site. It takes `&impl InTransaction`: on a pool, each
//! statement commits on its own and a row lock ends with its statement, so a
//! pool does not compile:
//!
//! ```compile_fail,E0277
//! use aster_forge_db::lock::LockingSelect as _;
//! async fn unlocked<E: sea_orm::EntityTrait>(db: &sea_orm::DatabaseConnection) {
//!     let _ = E::find().one_for_update(db).await;
//! }
//! ```
//!
//! On `SQLite` a locking read locks nothing by itself; the exclusion comes from the
//! writer lock the transaction took at `BEGIN IMMEDIATE`. A read snapshot holds no writer lock,
//! so it is not an [`InTransaction`]: its callback gets a
//! [`ReadSnapshot`](crate::transaction::ReadSnapshot), which no locking read accepts. Nothing in
//! any other transaction's type records how it began: begin write transactions through
//! [`crate::transaction`] (the shared clippy contract refuses `TransactionTrait::begin`), or lock
//! with [`touch_one_for_update`] where a caller's transaction may have begun `DEFERRED`.
//!
//! A write to several rows goes through [`KeyOrdered`], which writes them one full primary key at
//! a time, in key order, so it never waits in a cycle with another writer that does the same.
//! Clippy refuses sea-orm's bulk writes elsewhere in Forge (Forge-local `disallowed-methods` in
//! `clippy.toml`); an exempt or still-pending site carries an `#[expect]` with its reason. It
//! refuses every other lock clause too (#622): sea-orm's `QuerySelect::{lock, lock_shared,
//! lock_with_behavior}` and sea-query's `SelectStatement` lock methods take no transaction and
//! give no witness, so [`LockingSelect`] is the one way to lock a row of an entity.
//!
//! That key order covers writes. A multi-row locking read ([`LockingSelect::all_for_update`]
//! and [`LockingSelect::all_for_share`]) takes its row locks in the order the database's
//! execution plan visits the rows, which is not key order, so under concurrency it can wait in
//! a cycle with a [`KeyOrdered`] writer, or with another read the plan orders differently. The
//! database's deadlock detection breaks such a cycle: one side's statement fails with a
//! deadlock, a transient locking conflict
//! ([`crate::DatabaseErrorKind::is_transient_locking`]) that the caller may retry. `SQLite` is
//! exempt — its single writer queues at `BEGIN IMMEDIATE`, and a locking read locks nothing by
//! itself.
//!
//! # Witnesses
//!
//! What a statement locked is returned as a witness that borrows the transaction, so it can
//! neither be built from a pool nor outlive the transaction whose lock it stands for:
//!
//! - [`Locked`]: a row a locking read returned ([`LockingSelect::one_for_update`],
//!   [`LockingSelect::all_for_update`], [`touch_one_for_update`]), or the row [`ensure_locked`]
//!   inserted as a placeholder or found, then read under its lock. A read that matched nothing
//!   returns [`LockedOne::Absent`], which is not a witness: `FOR UPDATE` that matches no row locks
//!   nothing on `PostgreSQL`. To read time for an absent row, insert it first.
//! - [`Shared`]: a row [`LockingSelect::one_for_share`] or [`LockingSelect::all_for_share`] read
//!   under a shared lock. It is [`Held`], but not a [`Locked`], so a path that writes its row
//!   cannot take it.
//! - [`Inserted`]: a row [`insert_locked`] wrote (the insert holds its row's lock until the
//!   transaction ends). It is read only through [`Inserted::stamp`], which reads the clock, sets
//!   the row's times and reports a failure as a [`StampError`]: a row was written by then.
//!
//! [`Locked`] is [`Held`]: what [`TxnClock::now`](crate::clock::TxnClock::now) asks for, in Forge
//! stores and products alike. It dereferences to the row, like a lock guard, so a repository
//! returns the witness and its callers read fields as before; a store that hands out its own type
//! maps it ([`Locked::map`]) and keeps the witness. A witness cannot outlive its transaction:
//!
//! ```compile_fail,E0505
//! use aster_forge_db::lock::{LockedOne, LockingSelect as _};
//! async fn escape<E: sea_orm::EntityTrait>(db: &sea_orm::DatabaseConnection) {
//!     let txn = aster_forge_db::transaction::begin_write(db).await.unwrap();
//!     let locked = E::find().one_for_update(&txn).await.unwrap();
//!     aster_forge_db::transaction::commit(txn).await.unwrap();
//!     drop(locked);
//! }
//! ```
//!
//! and only this module makes one:
//!
//! ```compile_fail,E0451
//! fn forge(row: u32) -> aster_forge_db::lock::Locked<'static, u32> {
//!     aster_forge_db::lock::Locked { row, txn: std::marker::PhantomData, ..todo!() }
//! }
//! ```
//!
//! ```compile_fail,E0277
//! struct Mine;
//! impl aster_forge_db::lock::Held for Mine {}
//! ```

use std::future::Future;
use std::marker::PhantomData;

use aster_forge_logging::Instrument as _;
use sea_orm::sea_query::{Expr, LockBehavior, LockType};
use sea_orm::{
    Condition, DatabaseBackend, DbErr, EntityTrait, FromQueryResult as _, QueryFilter as _,
    QuerySelect, QueryTrait as _, Select,
};

use crate::transaction::InTransaction;

// The canary of the Forge-local bulk-write entries in clippy.toml (#543).
#[cfg(test)]
mod bulk_write_canary;
// The canary of the lock-family entries in clippy.toml's managed block (#622).
mod insert;
mod key_ordered;
#[cfg(test)]
mod lock_family_canary;

pub use insert::{Inserted, StampError, ensure_locked, insert_locked};
pub use key_ordered::KeyOrdered;

/// A lock this transaction holds: what [`TxnClock::now`](crate::clock::TxnClock::now) needs
/// before it reads the clock.
///
/// Sealed: implemented by [`Locked`] and [`Shared`] only, which only this module builds.
pub trait Held: sealed::Held {}

mod sealed {
    pub trait Held {}
}

/// A row this transaction locked and read under the lock: `SELECT ... FOR UPDATE` on
/// `PostgreSQL` and `MySQL`, the writer lock of `BEGIN IMMEDIATE` on `SQLite` (see the
/// [module documentation](self)). It borrows the transaction (`'t`), so it ends with it.
#[derive(Debug)]
#[must_use]
pub struct Locked<'t, M> {
    row: M,
    txn: PhantomData<&'t ()>,
}

impl<'t, M> Locked<'t, M> {
    const fn new(row: M) -> Self {
        Self {
            row,
            txn: PhantomData,
        }
    }

    /// The row, giving up the witness: read the clock first.
    #[must_use]
    pub fn into_row(self) -> M {
        self.row
    }

    /// The same lock, witnessing `f(row)`: for a store that hands out its own type (a decoded
    /// entry, a projection) and keeps the witness for the caller's clock reading.
    ///
    /// ```
    /// # use aster_forge_db::{clock::TxnClock, lock::{LockedOne, LockingSelect as _}};
    /// # async fn entry<E: sea_orm::EntityTrait>(txn: &sea_orm::DatabaseTransaction, clock: &TxnClock) {
    /// let LockedOne::Found(row) = E::find().one_for_update(txn).await.unwrap() else { return };
    /// let entry = row.map(|_model| "a decoded entry");
    /// let now = clock.now(&entry); // still a witness of the same lock
    /// # drop(now);
    /// # }
    /// ```
    pub fn map<N>(self, f: impl FnOnce(M) -> N) -> Locked<'t, N> {
        Locked {
            row: f(self.row),
            txn: PhantomData,
        }
    }
}

impl<M> std::ops::Deref for Locked<'_, M> {
    type Target = M;

    /// The row as read under the lock.
    fn deref(&self) -> &M {
        &self.row
    }
}

impl<M> sealed::Held for Locked<'_, M> {}
impl<M> Held for Locked<'_, M> {}

/// A row this transaction read under a shared lock ([`LockingSelect::one_for_share`]):
/// `SELECT ... FOR SHARE` (`LOCK IN SHARE MODE` on `MySQL`), the writer lock of
/// `BEGIN IMMEDIATE` on `SQLite`. Writers of the row wait for this transaction, other shared
/// readers do not. It borrows the transaction (`'t`), so it ends with it.
///
/// It is [`Held`], so the clock may be read after it, but it is not a [`Locked`]: code that
/// writes the row it holds asks for a `Locked`. A row this transaction will write is locked
/// exclusively from the start ([`LockingSelect::one_for_update`]), never read `for_share` first:
/// a later exclusive lock on a row this transaction holds shared is an upgrade, which deadlocks
/// with any other holder doing the same. Nothing refuses that second locking read; the compiler
/// refuses passing a `Shared` where a `Locked` is asked for:
///
/// ```compile_fail,E0308
/// use aster_forge_db::lock::{Locked, Shared};
/// fn write<M>(row: Locked<'_, M>) { drop(row) }
/// fn shared<M>(row: Shared<'_, M>) { write(row) }
/// ```
#[derive(Debug)]
#[must_use]
pub struct Shared<'t, M> {
    row: M,
    txn: PhantomData<&'t ()>,
}

impl<M> Shared<'_, M> {
    const fn new(row: M) -> Self {
        Self {
            row,
            txn: PhantomData,
        }
    }

    /// The row, giving up the witness: read the clock first.
    #[must_use]
    pub fn into_row(self) -> M {
        self.row
    }
}

impl<M> std::ops::Deref for Shared<'_, M> {
    type Target = M;

    /// The row as read under the shared lock.
    fn deref(&self) -> &M {
        &self.row
    }
}

impl<M> sealed::Held for Shared<'_, M> {}
impl<M> Held for Shared<'_, M> {}

/// What a locking read of at most one row found.
#[derive(Debug)]
#[must_use]
pub enum LockedOne<'t, M> {
    /// The row, locked until the transaction ends.
    Found(Locked<'t, M>),
    /// No row matched, and nothing is locked: `PostgreSQL` locks no gap, so this is no witness
    /// for a clock reading. A path that writes the row inserts it ([`insert_locked`],
    /// [`ensure_locked`]) and reads the clock after that.
    Absent,
}

impl<'t, M> LockedOne<'t, M> {
    /// The locked row, if one matched, still as a witness: `Absent` becomes `None`, which
    /// locked nothing and is no witness for a clock reading. Giving up the witness stays
    /// explicit: `into_option().map(Locked::into_row)`, after the clock reading that needs it.
    #[must_use]
    pub fn into_option(self) -> Option<Locked<'t, M>> {
        match self {
            Self::Found(locked) => Some(locked),
            Self::Absent => None,
        }
    }

    fn of(row: Option<M>) -> Self {
        row.map_or(Self::Absent, |row| Self::Found(Locked::new(row)))
    }

    /// The `outcome` of the row lock span.
    const fn outcome(&self) -> &'static str {
        match self {
            Self::Found(_) => "found",
            Self::Absent => "absent",
        }
    }
}

/// How a row lock statement locks, the `mode` of its span.
#[derive(Clone, Copy)]
enum LockMode {
    /// `SELECT ... FOR UPDATE` (a plain read on `SQLite`, under the writer lock).
    ForUpdate,
    /// `SELECT ... FOR UPDATE SKIP LOCKED` (a plain read on `SQLite`).
    SkipLocked,
    /// `SELECT ... FOR SHARE` (a plain read on `SQLite`).
    ForShare,
    /// [`touch_one_for_update`] on `SQLite`: a no-op `UPDATE`, then the read.
    Touch,
    /// [`insert_locked`].
    Insert,
    /// [`ensure_locked`]: the upsert, then the locking read.
    Ensure,
    /// A [`KeyOrdered`] write: the keys, then one statement (two with `SKIP LOCKED`) per key.
    KeyOrdered,
}

impl LockMode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::ForUpdate => "for_update",
            Self::SkipLocked => "for_update_skip_locked",
            Self::ForShare => "for_share",
            Self::Touch => "touch",
            Self::Insert => "insert",
            Self::Ensure => "ensure",
            Self::KeyOrdered => "key_ordered",
        }
    }
}

/// The TRACE `db_row_lock` span on `E`'s table, which frames the wait for a row lock. The locking
/// future runs inside [`Self::span`] (`.instrument`, not wrapped in another future, which would
/// hold the locking future twice) and ends with [`Self::end`].
struct RowLock(aster_forge_logging::Span);

impl RowLock {
    fn new<E: EntityTrait>(mode: LockMode) -> Self {
        Self(aster_forge_logging::span!(
            TRACE,
            "db_row_lock",
            table = E::default().table_name(),
            mode = mode.as_str(),
            outcome = _
        ))
    }

    /// The span to instrument the locking future with.
    fn span(&self) -> aster_forge_logging::Span {
        self.0.clone()
    }

    /// Records how the lock ended: `outcome(&value)`, or `error`.
    fn end<T, E>(&self, result: Result<T, E>, outcome: fn(&T) -> &'static str) -> Result<T, E> {
        aster_forge_logging::record!(self.0, outcome = result.as_ref().map_or("error", outcome));
        result
    }
}

/// Row locking that adapts to the connection's backend: the one way to lock rows (#622; clippy
/// refuses sea-orm's and sea-query's lock clauses elsewhere).
///
/// Every form takes `&impl InTransaction`, a write transaction (a read snapshot's
/// [`ReadSnapshot`](crate::transaction::ReadSnapshot) is not one), and returns a witness. On
/// `SQLite` each is a plain read: `SQLite` has no row locks, and the write transaction already
/// holds the database's writer lock from `BEGIN IMMEDIATE`, so no other writer runs until it
/// ends (see the
/// [module documentation](self)). That keeps every form correct there: an exclusive or shared
/// lock adds nothing to the writer lock, and `SKIP LOCKED` has nothing to skip, since no other
/// transaction holds a row this one could meet.
pub trait LockingSelect<E: EntityTrait>: Sized {
    /// Loads at most one row and locks it for the rest of the transaction `txn`; the witness
    /// borrows `txn`.
    ///
    /// # Errors
    ///
    /// Returns the driver error when the query fails, including a lock-wait
    /// timeout or deadlock, which [`crate::database_error_kind`] classifies.
    fn one_for_update<T: InTransaction>(
        self,
        txn: &T,
    ) -> impl Future<Output = Result<LockedOne<'_, E::Model>, DbErr>> + Send;

    /// Loads all matching rows and locks them for the rest of the transaction `txn`.
    ///
    /// # Errors
    ///
    /// Returns the driver error when the query fails, including a lock-wait
    /// timeout or deadlock, which [`crate::database_error_kind`] classifies.
    fn all_for_update<T: InTransaction>(
        self,
        txn: &T,
    ) -> impl Future<Output = Result<Vec<Locked<'_, E::Model>>, DbErr>> + Send;

    /// Loads at most one row and locks it, unless another transaction holds it
    /// (`FOR UPDATE SKIP LOCKED`): a held row reads as [`LockedOne::Absent`], with no wait. For
    /// work any instance may take (cleanup, a claim) where waiting for the holder gains nothing.
    /// On `SQLite` a plain read: nothing else holds a row while this transaction holds the
    /// writer lock.
    ///
    /// # Errors
    ///
    /// Returns the driver error when the query fails.
    fn one_for_update_skip_locked<T: InTransaction>(
        self,
        txn: &T,
    ) -> impl Future<Output = Result<LockedOne<'_, E::Model>, DbErr>> + Send;

    /// Loads the matching rows no other transaction holds and locks them
    /// (`FOR UPDATE SKIP LOCKED`), with no wait: a queue's claim, where each instance takes rows
    /// the others have not. On `SQLite` a plain read of every matching row, for the same reason
    /// as [`Self::one_for_update_skip_locked`].
    ///
    /// # Errors
    ///
    /// Returns the driver error when the query fails.
    fn all_for_update_skip_locked<T: InTransaction>(
        self,
        txn: &T,
    ) -> impl Future<Output = Result<Vec<Locked<'_, E::Model>>, DbErr>> + Send;

    /// Loads at most one row under a shared lock (`FOR SHARE`, `LOCK IN SHARE MODE` on `MySQL`):
    /// a read that must see the latest committed row (a uniqueness check after a refused insert)
    /// and keep it from changing, without queueing other readers. `None` locks nothing. The witness is [`Shared`], not
    /// [`Locked`]: for a row that is only read. A row this transaction will write is locked with
    /// [`Self::one_for_update`] from the start, never read here first: locking it exclusively
    /// after this read is an upgrade, which deadlocks with another transaction doing the same.
    /// On `SQLite` a plain read under the writer lock, which already keeps the row from changing.
    ///
    /// # Errors
    ///
    /// Returns the driver error when the query fails, including a lock-wait timeout or deadlock.
    fn one_for_share<T: InTransaction>(
        self,
        txn: &T,
    ) -> impl Future<Output = Result<Option<Shared<'_, E::Model>>, DbErr>> + Send;

    /// Loads all matching rows under a shared lock, as [`Self::one_for_share`] does for one.
    ///
    /// # Errors
    ///
    /// Returns the driver error when the query fails, including a lock-wait timeout or deadlock.
    fn all_for_share<T: InTransaction>(
        self,
        txn: &T,
    ) -> impl Future<Output = Result<Vec<Shared<'_, E::Model>>, DbErr>> + Send;
}

/// `query` with `FOR UPDATE` when `backend` takes row locks, unchanged on `SQLite`. Crate-private
/// (#611): a locking query run anywhere but [`LockingSelect`] would lock without a transaction
/// and without a witness, so callers outside this crate lock through `one_for_update` and
/// `all_for_update`, which take `&impl InTransaction` and return [`Locked`].
pub(crate) fn for_update_on<E: EntityTrait>(
    query: Select<E>,
    backend: DatabaseBackend,
) -> Select<E> {
    lock_clause(query, backend, Clause::Exclusive)
}

/// The lock clause a [`LockingSelect`] read adds.
#[derive(Clone, Copy)]
enum Clause {
    /// `FOR UPDATE`.
    Exclusive,
    /// `FOR UPDATE SKIP LOCKED`.
    SkipLocked,
    /// `FOR SHARE` (`LOCK IN SHARE MODE` on `MySQL`).
    Shared,
}

/// `query` with the lock clause of `mode` where `backend` takes row locks, unchanged on `SQLite`:
/// the one place Forge writes sea-orm's lock clauses (#622).
fn lock_clause<E: EntityTrait>(
    query: Select<E>,
    backend: DatabaseBackend,
    clause: Clause,
) -> Select<E> {
    if !supports_row_locks(backend) {
        return query;
    }
    match clause {
        Clause::SkipLocked => {
            #[expect(
                clippy::disallowed_methods,
                reason = "the backend-aware locking primitive itself"
            )]
            let query = query.lock_with_behavior(LockType::Update, LockBehavior::SkipLocked);
            query
        }
        Clause::Shared => {
            #[expect(
                clippy::disallowed_methods,
                reason = "the backend-aware locking primitive itself"
            )]
            let query = query.lock_shared();
            query
        }
        Clause::Exclusive => {
            #[expect(
                clippy::disallowed_methods,
                reason = "the backend-aware locking primitive itself"
            )]
            let query = query.lock_exclusive();
            query
        }
    }
}

impl<E: EntityTrait> LockingSelect<E> for Select<E> {
    fn one_for_update<T: InTransaction>(
        self,
        txn: &T,
    ) -> impl Future<Output = Result<LockedOne<'_, E::Model>, DbErr>> + Send {
        let backend = txn.get_database_backend();
        let read =
            E::Model::find_by_statement(for_update_on(self, backend).limit(1).build(backend));
        let lock = RowLock::new::<E>(LockMode::ForUpdate);
        let span = lock.span();
        async move { lock.end(read.one(txn).await.map(LockedOne::of), LockedOne::outcome) }
            .instrument(span)
    }

    fn all_for_update<T: InTransaction>(
        self,
        txn: &T,
    ) -> impl Future<Output = Result<Vec<Locked<'_, E::Model>>, DbErr>> + Send {
        let backend = txn.get_database_backend();
        let read = E::Model::find_by_statement(for_update_on(self, backend).build(backend));
        let lock = RowLock::new::<E>(LockMode::ForUpdate);
        let span = lock.span();
        async move {
            let rows = read
                .all(txn)
                .await
                .map(|rows| rows.into_iter().map(Locked::new).collect());
            lock.end(
                rows,
                |rows: &Vec<_>| {
                    if rows.is_empty() { "absent" } else { "found" }
                },
            )
        }
        .instrument(span)
    }

    fn one_for_update_skip_locked<T: InTransaction>(
        self,
        txn: &T,
    ) -> impl Future<Output = Result<LockedOne<'_, E::Model>, DbErr>> + Send {
        let backend = txn.get_database_backend();
        let read = E::Model::find_by_statement(
            lock_clause(self, backend, Clause::SkipLocked)
                .limit(1)
                .build(backend),
        );
        let lock = RowLock::new::<E>(LockMode::SkipLocked);
        let span = lock.span();
        async move { lock.end(read.one(txn).await.map(LockedOne::of), LockedOne::outcome) }
            .instrument(span)
    }

    fn all_for_update_skip_locked<T: InTransaction>(
        self,
        txn: &T,
    ) -> impl Future<Output = Result<Vec<Locked<'_, E::Model>>, DbErr>> + Send {
        let backend = txn.get_database_backend();
        let read = E::Model::find_by_statement(
            lock_clause(self, backend, Clause::SkipLocked).build(backend),
        );
        let lock = RowLock::new::<E>(LockMode::SkipLocked);
        let span = lock.span();
        async move {
            let rows = read
                .all(txn)
                .await
                .map(|rows| rows.into_iter().map(Locked::new).collect());
            lock.end(
                rows,
                |rows: &Vec<_>| {
                    if rows.is_empty() { "absent" } else { "found" }
                },
            )
        }
        .instrument(span)
    }

    fn one_for_share<T: InTransaction>(
        self,
        txn: &T,
    ) -> impl Future<Output = Result<Option<Shared<'_, E::Model>>, DbErr>> + Send {
        let backend = txn.get_database_backend();
        let read = E::Model::find_by_statement(
            lock_clause(self, backend, Clause::Shared)
                .limit(1)
                .build(backend),
        );
        let lock = RowLock::new::<E>(LockMode::ForShare);
        let span = lock.span();
        async move {
            lock.end(read.one(txn).await.map(|row| row.map(Shared::new)), |row| {
                if row.is_some() { "found" } else { "absent" }
            })
        }
        .instrument(span)
    }

    fn all_for_share<T: InTransaction>(
        self,
        txn: &T,
    ) -> impl Future<Output = Result<Vec<Shared<'_, E::Model>>, DbErr>> + Send {
        let backend = txn.get_database_backend();
        let read =
            E::Model::find_by_statement(lock_clause(self, backend, Clause::Shared).build(backend));
        let lock = RowLock::new::<E>(LockMode::ForShare);
        let span = lock.span();
        async move {
            let rows = read
                .all(txn)
                .await
                .map(|rows| rows.into_iter().map(Shared::new).collect());
            lock.end(
                rows,
                |rows: &Vec<_>| {
                    if rows.is_empty() { "absent" } else { "found" }
                },
            )
        }
        .instrument(span)
    }
}

/// Locks the row of `E` that `filter` names (a unique key: at most one row) and reads it under
/// the lock, also in a transaction that began `DEFERRED` on `SQLite` (a caller's transaction a
/// `_in` method cannot vouch for).
///
/// On `SQLite` it first writes the row without changing it (`UPDATE … SET touch = touch`),
/// which takes the database's writer lock whatever the transaction's begin mode, then reads the
/// row; a touch that matched nothing is [`LockedOne::Absent`]. On `PostgreSQL` and `MySQL` it is
/// [`LockingSelect::one_for_update`].
///
/// # Errors
///
/// Returns the driver error when a statement fails, including a lock-wait timeout or deadlock.
pub fn touch_one_for_update<E: EntityTrait>(
    txn: &impl InTransaction,
    filter: Condition,
    touch: E::Column,
) -> impl Future<Output = Result<LockedOne<'_, E::Model>, DbErr>> {
    // Every statement is built before the future exists (#759): `PostgreSQL` and `MySQL` take
    // the locking read; `SQLite` the touch, then the plain read.
    let backend = txn.get_database_backend();
    let path = if supports_row_locks(backend) {
        Touch::Locking(E::find().filter(filter).one_for_update(txn))
    } else {
        #[expect(
            clippy::disallowed_methods,
            reason = "SQLite only: a no-op update of one row by a unique key, which takes the writer lock"
        )]
        let touched = E::update_many()
            .col_expr(touch, Expr::col(touch))
            .filter(filter.clone())
            .build(backend);
        let read = E::Model::find_by_statement(E::find().filter(filter).limit(1).build(backend));
        let lock = RowLock::new::<E>(LockMode::Touch);
        Touch::Written {
            touched,
            read,
            lock,
        }
    };
    async move {
        match path {
            Touch::Locking(locking) => locking.await,
            Touch::Written {
                touched,
                read,
                lock,
            } => {
                let span = lock.span();
                async move {
                    let locked = match txn.execute_raw(touched).await {
                        Ok(touched) if touched.rows_affected() == 0 => Ok(LockedOne::Absent),
                        Ok(_) => read.one(txn).await.map(LockedOne::of),
                        Err(error) => Err(error),
                    };
                    lock.end(locked, LockedOne::outcome)
                }
                .instrument(span)
                .await
            }
        }
    }
}

/// [`touch_one_for_update`]'s statements, per backend.
enum Touch<L, R> {
    /// `PostgreSQL` and `MySQL`: the locking read.
    Locking(L),
    /// `SQLite`: the touch, then the plain read.
    Written {
        touched: sea_orm::Statement,
        read: R,
        lock: RowLock,
    },
}

/// Whether the backend takes row locks with `SELECT ... FOR UPDATE`.
#[must_use]
pub fn supports_row_locks(backend: DatabaseBackend) -> bool {
    matches!(backend, DatabaseBackend::Postgres | DatabaseBackend::MySql)
}

// They open SQLite databases.
#[cfg(all(test, feature = "sqlite"))]
mod tests;
