//! [`InTransaction`]: the one parameter type of every `_in` method, and [`TransactionRef`], the
//! transaction lent without control over it.

use sea_orm::{
    ConnectionTrait, DatabaseTransaction, DbBackend, DbErr, ExecResult, QueryResult, Statement,
};
use std::{future::Future, pin::Pin};

/// A connection that is inside an open transaction: the parameter type of every `_in` method
/// (`create_in`, `check_fence_in`, …), written `txn: &impl InTransaction`.
///
/// An `_in` method writes in the caller's transaction so its rows commit or roll back with the
/// caller's own writes, and some lock rows for the rest of that transaction
/// (`SELECT … FOR UPDATE`). Both need a transaction: given a pool, each statement would commit
/// on its own and a row lock would end with its statement. `ConnectionTrait` alone accepts a
/// pool, so it cannot say this; `&DatabaseTransaction` can, but excludes a transaction lent
/// without control over it ([`TransactionRef`], such as the one `aster_forge_auth`'s lock-order
/// witness lends). `InTransaction` accepts both, and nothing else.
///
/// Sealed: implemented for `sea_orm::DatabaseTransaction` (a transaction or a savepoint in one)
/// and [`TransactionRef`]. A read snapshot is not one: [`super::with_read_snapshot`] lends its
/// callback a [`super::ReadSnapshot`], which holds no writer lock on `SQLite` and is `READ ONLY`
/// on `PostgreSQL` and `MySQL`, so neither an `_in` write nor a lock belongs there.
///
/// A pool, or any connection outside a transaction, is refused:
///
/// ```compile_fail,E0277
/// use aster_forge_db::transaction::InTransaction;
/// async fn create_in(_txn: &impl InTransaction) {}
/// async fn outside(db: &sea_orm::DatabaseConnection) {
///     create_in(db).await;
/// }
/// ```
///
/// Only Forge implements it, so a connection type cannot claim to be in a transaction:
///
/// ```compile_fail,E0277
/// # use sea_orm::{ConnectionTrait, DbBackend, DbErr, ExecResult, QueryResult, Statement};
/// struct Pool(sea_orm::DatabaseConnection);
/// # #[async_trait::async_trait]
/// # impl ConnectionTrait for Pool {
/// #     fn get_database_backend(&self) -> DbBackend {
/// #         self.0.get_database_backend()
/// #     }
/// #     async fn execute_raw(&self, stmt: Statement) -> Result<ExecResult, DbErr> {
/// #         self.0.execute_raw(stmt).await
/// #     }
/// #     async fn execute_unprepared(&self, sql: &str) -> Result<ExecResult, DbErr> {
/// #         self.0.execute_unprepared(sql).await
/// #     }
/// #     async fn query_one_raw(&self, stmt: Statement) -> Result<Option<QueryResult>, DbErr> {
/// #         self.0.query_one_raw(stmt).await
/// #     }
/// #     async fn query_all_raw(&self, stmt: Statement) -> Result<Vec<QueryResult>, DbErr> {
/// #         self.0.query_all_raw(stmt).await
/// #     }
/// # }
/// impl aster_forge_db::transaction::InTransaction for Pool {}
/// ```
///
/// A transaction and a lent transaction are both accepted. Pass `&txn` for a transaction you
/// own, and `txn` itself where you already hold a reference (a `with_transaction` callback):
///
/// ```
/// use aster_forge_db::transaction::{self, InTransaction, TransactionRef};
/// async fn create_in(_txn: &impl InTransaction) {}
/// async fn owned(db: &sea_orm::DatabaseConnection) -> aster_forge_db::Result<()> {
///     let txn = transaction::begin_write(db).await?;
///     create_in(&txn).await;
///     transaction::commit(txn).await
/// }
/// async fn callback(db: &sea_orm::DatabaseConnection) -> aster_forge_db::Result<()> {
///     transaction::with_transaction(db, async |txn| {
///         create_in(txn).await;
///         create_in(&TransactionRef::new(txn)).await;
///         Ok(())
///     })
///     .await
/// }
/// ```
///
/// A reference to a reference is not one (a reference cannot implement `ConnectionTrait` here):
///
/// ```compile_fail,E0277
/// use aster_forge_db::transaction::InTransaction;
/// async fn create_in(_txn: &impl InTransaction) {}
/// async fn callback(txn: &sea_orm::DatabaseTransaction) {
///     create_in(&txn).await;
/// }
/// ```
pub trait InTransaction: ConnectionTrait + sealed::Sealed {}

impl InTransaction for DatabaseTransaction {}
impl InTransaction for TransactionRef<'_> {}

/// The transaction `txn` is in, lent for statements only: what a witness that runs a later
/// statement in the same transaction keeps ([`crate::lock::Inserted`]), whichever
/// [`InTransaction`] it was given.
pub(crate) fn lend<T: InTransaction>(txn: &T) -> TransactionRef<'_> {
    txn.lend(sealed::Token(()))
}

mod sealed {
    use sea_orm::DatabaseTransaction;

    use super::TransactionRef;

    /// Proof of a call from this crate: [`Sealed::lend`] is reachable on any `impl InTransaction`,
    /// and only Forge can build the argument it asks for.
    pub struct Token(pub(super) ());

    pub trait Sealed {
        fn lend(&self, token: Token) -> TransactionRef<'_>;
    }

    impl Sealed for DatabaseTransaction {
        fn lend(&self, _: Token) -> TransactionRef<'_> {
            TransactionRef(self)
        }
    }

    impl Sealed for TransactionRef<'_> {
        fn lend(&self, _: Token) -> TransactionRef<'_> {
            TransactionRef(self.0)
        }
    }
}

/// A transaction lent for statements only: it runs queries and statements in the transaction it
/// borrows, and can neither begin a savepoint nor commit or roll back (it implements
/// `ConnectionTrait` and [`InTransaction`], not `TransactionTrait` or `TransactionSession`), nor
/// hand out the `DatabaseTransaction` it borrows. Whoever owns the transaction decides when it
/// ends.
///
/// Lend one where a callee must take part in a transaction without controlling it, as
/// `aster_forge_auth::AuthTxn::transaction` does. Building one from a `DatabaseTransaction` only
/// takes capabilities away; it cannot be built from a pool.
///
/// No savepoint, commit or rollback, and no raw transaction:
///
/// ```compile_fail,E0599
/// use sea_orm::TransactionTrait as _;
/// async fn savepoint(txn: &aster_forge_db::transaction::TransactionRef<'_>) {
///     let _ = txn.begin().await;
/// }
/// ```
///
/// ```compile_fail,E0277
/// async fn end(txn: aster_forge_db::transaction::TransactionRef<'_>) {
///     let _ = aster_forge_db::transaction::commit(txn).await;
/// }
/// ```
///
/// ```compile_fail,E0308
/// fn raw(db: &sea_orm::DatabaseConnection) {
///     let _ = aster_forge_db::transaction::TransactionRef::new(db);
/// }
/// ```
///
/// It is `Copy`: a copy lends the same transaction for the same lifetime `'t`, so a lock witness
/// taken through a local copy (`let txn = auth.transaction();`) borrows that copy, not the value
/// that handed it out, and outlives a move of that value (an auth stage advancing).
#[derive(Debug, Clone, Copy)]
pub struct TransactionRef<'t>(&'t DatabaseTransaction);

impl<'t> TransactionRef<'t> {
    /// Lends `txn` for statements only.
    #[must_use]
    pub const fn new(txn: &'t DatabaseTransaction) -> Self {
        Self(txn)
    }
}

/// The capability itself, not a forwarding API: `SeaORM`'s queries and statements (`.one(db)`,
/// `.exec(db)`, `execute_unprepared`) take `&impl ConnectionTrait`, so a lent transaction has to
/// be one. Each method returns the borrowed transaction's own future unchanged (no second boxing
/// or wrapping), so a statement through it is that statement on that transaction. Only the
/// required methods are written: `DatabaseTransaction` overrides none of the provided ones, so
/// they behave the same through either.
impl ConnectionTrait for TransactionRef<'_> {
    fn get_database_backend(&self) -> DbBackend {
        self.0.get_database_backend()
    }

    fn execute_raw<'life0, 'async_trait>(
        &'life0 self,
        stmt: Statement,
    ) -> Pin<Box<dyn Future<Output = Result<ExecResult, DbErr>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        self.0.execute_raw(stmt)
    }

    fn execute_unprepared<'life0, 'life1, 'async_trait>(
        &'life0 self,
        sql: &'life1 str,
    ) -> Pin<Box<dyn Future<Output = Result<ExecResult, DbErr>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        #[expect(
            clippy::disallowed_methods,
            reason = "TransactionRef forwards ConnectionTrait to the transaction it lends"
        )]
        self.0.execute_unprepared(sql)
    }

    fn query_one_raw<'life0, 'async_trait>(
        &'life0 self,
        stmt: Statement,
    ) -> Pin<Box<dyn Future<Output = Result<Option<QueryResult>, DbErr>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        self.0.query_one_raw(stmt)
    }

    fn query_all_raw<'life0, 'async_trait>(
        &'life0 self,
        stmt: Statement,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<QueryResult>, DbErr>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        self.0.query_all_raw(stmt)
    }
}
