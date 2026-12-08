//! [`TransactionSource`]: what a transaction boundary runs on, and what its callback receives.

use sea_orm::TransactionTrait;

/// What the transaction boundaries ([`super::with_transaction`], [`super::with_effects`] and
/// [`super::with_effects_retry`]) begin a transaction on. It also decides what their callback receives
/// ([`Self::Handle`]), so a domain that hands out its own view of the transaction needs no
/// boundary of its own.
///
/// - Every connection is one: the callback receives `&C::Transaction`.
/// - `aster_forge_auth::AuthConnection` is one over a `DatabaseConnection`: the callback receives
///   the lock-order witness `AuthTxn`.
///
/// A function generic over the connection asks for
/// `C: ConnectionTrait + TransactionTrait<Transaction: 'static>`, so its callback can use the
/// transaction: with `C: TransactionSource` alone, the handle is an unknown type.
pub trait TransactionSource {
    /// The connection the transaction begins on. On a transaction, that is a savepoint.
    type Connection: TransactionTrait;

    /// What the callback receives for the transaction.
    type Handle<'t>;

    /// The connection to begin on.
    fn connection(&self) -> &Self::Connection;

    /// The callback's handle of the transaction the boundary just began.
    fn open(fresh: Fresh<'_, Self::Connection>) -> Self::Handle<'_>;
}

impl<C: TransactionTrait<Transaction: 'static>> TransactionSource for C {
    type Connection = C;
    type Handle<'t> = &'t C::Transaction;

    fn connection(&self) -> &C {
        self
    }

    fn open(fresh: Fresh<'_, C>) -> &C::Transaction {
        fresh.into_transaction()
    }
}

/// A transaction a boundary just began on a `C`, before any statement of the callback.
///
/// Only the boundaries build one, one per transaction, and using it consumes it: it becomes one
/// handle, never two. A type whose guarantee needs "no statement ran before it" or "this is no
/// savepoint" (`aster_forge_auth::AuthTxn`) is opened only from a `Fresh<'_, DatabaseConnection>`.
///
/// A transaction the caller holds does not become one:
///
/// ```compile_fail,E0423
/// fn forge(txn: &sea_orm::DatabaseTransaction) {
///     let _ = aster_forge_db::transaction::Fresh::<sea_orm::DatabaseConnection>(txn);
/// }
/// ```
///
/// A savepoint's is another type:
///
/// ```compile_fail,E0308
/// use aster_forge_db::transaction::Fresh;
/// use sea_orm::{DatabaseConnection, DatabaseTransaction};
/// fn open_witness(_: Fresh<'_, DatabaseConnection>) {}
/// fn savepoint(fresh: Fresh<'_, DatabaseTransaction>) {
///     open_witness(fresh);
/// }
/// ```
///
/// It opens one handle:
///
/// ```compile_fail,E0382
/// use aster_forge_db::transaction::Fresh;
/// fn open_witness(_: Fresh<'_, sea_orm::DatabaseConnection>) {}
/// fn both(fresh: Fresh<'_, sea_orm::DatabaseConnection>) {
///     open_witness(fresh);
///     let _raw = fresh.into_transaction();
/// }
/// ```
///
/// ```
/// use aster_forge_db::transaction::Fresh;
/// fn open_witness(_: Fresh<'_, sea_orm::DatabaseConnection>) {}
/// fn one(fresh: Fresh<'_, sea_orm::DatabaseConnection>) {
///     open_witness(fresh);
/// }
/// ```
#[must_use = "a fresh transaction does nothing until it becomes a handle"]
pub struct Fresh<'t, C: TransactionTrait>(&'t C::Transaction);

impl<'t, C: TransactionTrait> Fresh<'t, C> {
    pub(super) const fn new(txn: &'t C::Transaction) -> Self {
        Self(txn)
    }

    /// The transaction.
    #[must_use]
    pub const fn into_transaction(self) -> &'t C::Transaction {
        self.0
    }
}

impl<C: TransactionTrait> std::fmt::Debug for Fresh<'_, C> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Fresh").finish_non_exhaustive()
    }
}
