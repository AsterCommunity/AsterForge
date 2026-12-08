//! The lock-order witness [`AuthTxn`] and [`with_auth_transaction`] (feature `store`).

use super::AccountId;
use aster_forge_db::DbError;
use aster_forge_db::transaction::TransactionRef;
use sea_orm::{DatabaseConnection, DatabaseTransaction};

/// The stages of the global lock order, in order, and who holds the account.
pub mod stage {
    /// A transaction that has not locked anything yet. Anonymous flows (a password reset
    /// requested for an address, say) advance from here without an account.
    #[derive(Debug)]
    pub struct Open;
    /// The product holds the lock on the account's row.
    #[derive(Debug)]
    pub struct Account;
    /// The product's (or Forge's) login and enrolment flow rows.
    #[derive(Debug)]
    pub struct Flow;
    /// The account's second-factor rows.
    #[derive(Debug)]
    pub struct Mfa;
    /// Cooldown rows.
    #[derive(Debug)]
    pub struct Cooldown;
    /// Verification token rows.
    #[derive(Debug)]
    pub struct Token;
    /// External identity rows.
    #[derive(Debug)]
    pub struct Identity;

    /// No account is locked: the transaction started at [`Open`] and never passed
    /// [`super::AuthTxn::account_locked`].
    #[derive(Debug)]
    pub struct NoAccount;
    /// The product locked this account's row ([`super::AuthTxn::account_locked`]).
    #[derive(Debug)]
    pub struct AccountHeld(pub(super) super::AccountId);

    /// Who holds the account in an [`super::AuthTxn`]: [`NoAccount`] or [`AccountHeld`].
    /// Store methods that anonymous flows also call are generic over it. Sealed.
    pub trait Holder: super::sealed::Holder {}

    impl Holder for NoAccount {}
    impl Holder for AccountHeld {}
}

use stage::{Account, AccountHeld, Cooldown, Flow, Identity, Mfa, NoAccount, Open, Token};

/// `Self` comes before `Next` in the lock order, so a transaction at `Self` may advance to
/// `Next`. Implemented exactly for the forward pairs; sealed. ([`Account`] is entered only
/// through [`AuthTxn::account_locked`].)
pub trait Precedes<Next>: sealed::Stage {}

mod sealed {
    use super::{AccountHeld, AccountId, NoAccount};

    pub trait Holder {
        /// The account whose row the product locked, if any.
        fn held(&self) -> Option<AccountId>;
    }

    impl Holder for NoAccount {
        fn held(&self) -> Option<AccountId> {
            None
        }
    }

    impl Holder for AccountHeld {
        fn held(&self) -> Option<AccountId> {
            Some(self.0)
        }
    }

    pub trait Stage {}
    impl Stage for super::Open {}
    impl Stage for super::Account {}
    impl Stage for super::Flow {}
    impl Stage for super::Mfa {}
    impl Stage for super::Cooldown {}
    impl Stage for super::Token {}
    impl Stage for super::Identity {}
}

impl Precedes<Flow> for Open {}
impl Precedes<Cooldown> for Open {}
impl Precedes<Token> for Open {}
impl Precedes<Identity> for Open {}
impl Precedes<Flow> for Account {}
impl Precedes<Mfa> for Account {}
impl Precedes<Cooldown> for Account {}
impl Precedes<Token> for Account {}
impl Precedes<Identity> for Account {}
impl Precedes<Mfa> for Flow {}
impl Precedes<Cooldown> for Flow {}
impl Precedes<Token> for Flow {}
impl Precedes<Identity> for Flow {}
impl Precedes<Cooldown> for Mfa {}
impl Precedes<Token> for Mfa {}
impl Precedes<Identity> for Mfa {}
impl Precedes<Token> for Cooldown {}
impl Precedes<Identity> for Cooldown {}
impl Precedes<Identity> for Token {}

/// The transaction of one [`with_auth_transaction`] call at stage `S` of the global lock
/// order of auth writes (open → account → flow → mfa → cooldown → token → identity), with
/// `H` saying whether an account is held ([`stage::AccountHeld`], the default) or not
/// ([`stage::NoAccount`]).
///
/// - Only [`with_auth_transaction`] makes one, at [`stage::Open`], for the transaction it
///   begins on a connection. There is no public constructor, so no witness can be built from
///   a transaction the product holds, a savepoint, or a second copy of the same transaction.
/// - It only moves forward, by value ([`Self::account_locked`] from `Open`, then
///   [`Self::advance`], one `Precedes` impl per forward pair). It is neither `Clone` nor
///   `Copy`, so an earlier stage is never kept.
/// - Each store method takes its own stage (and `AccountHeld` where it needs an account).
/// - The product's own SQL, and other domains' `_in` methods, go through
///   [`Self::transaction`], which lends the transaction as a
///   [`TransactionRef`]: queries and statements only (it is `ConnectionTrait` and
///   `aster_forge_db::transaction::InTransaction`), with no `begin`, `commit`, `rollback` or
///   savepoint, and never the raw `DatabaseTransaction`.
/// - It borrows the transaction for the callback only: it cannot leave the callback, and
///   [`with_auth_transaction`] commits or rolls back after the callback returns.
///
/// So Forge's stores, which take a stage, never lock an earlier stage after a later one in
/// the transaction, and Forge's writes in it commit or roll back with the callback's result.
/// The witness does not see the product's own SQL through [`Self::transaction`]: that SQL
/// must keep the global order itself (lock the account at `Open`, the product's flow rows at
/// `Flow`, nothing earlier later), and the product must lock the **right** account row
/// before [`Self::account_locked`]. Raw transaction-control SQL through it (`SAVEPOINT`,
/// `ROLLBACK TO`) is outside the contract.
///
/// Two [`with_auth_transaction`] calls are two transactions on two connections: the lock
/// order holds within each, not across them, and a request that nests one inside the other
/// on the same rows waits on itself. Do all of a request's auth writes in one call.
///
/// Only this crate builds a witness:
///
/// ```compile_fail,E0451
/// # use aster_forge_auth::{AuthTxn, stage::{NoAccount, Open}};
/// # fn build(txn: &sea_orm::DatabaseTransaction) {
/// let _forged = AuthTxn::<Open, NoAccount> { txn, holder: NoAccount, stage: std::marker::PhantomData };
/// # }
/// ```
///
/// ```compile_fail,E0624
/// # use aster_forge_auth::AuthTxn;
/// # fn build(txn: &sea_orm::DatabaseTransaction) {
/// let _forged = AuthTxn::open(txn);
/// # }
/// ```
///
/// Stages only move forward: from `Token` there is no way back to `Flow`, `Mfa` or
/// `Account`, and an earlier stage cannot be kept as a copy:
///
/// ```compile_fail,E0277
/// # fn order(txn: aster_forge_auth::AuthTxn<'_, aster_forge_auth::stage::Token>) {
/// let _flow = txn.advance::<aster_forge_auth::stage::Flow>();
/// # }
/// ```
///
/// ```compile_fail,E0277
/// # fn order(txn: aster_forge_auth::AuthTxn<'_, aster_forge_auth::stage::Token>) {
/// let _mfa = txn.advance::<aster_forge_auth::stage::Mfa>();
/// # }
/// ```
///
/// ```compile_fail,E0599
/// # use aster_forge_auth::{AccountId, AuthTxn, stage::{NoAccount, Token}};
/// # fn order(txn: AuthTxn<'_, Token, NoAccount>) {
/// let _account = txn.account_locked(AccountId::new(7));
/// # }
/// ```
///
/// ```compile_fail,E0308
/// # use aster_forge_auth::{AuthTxn, stage::Account};
/// # fn order(account: AuthTxn<'_, Account>) {
/// let _kept: AuthTxn<'_, Account> = account.clone();
/// # }
/// ```
///
/// The lent transaction runs statements; it does not control the transaction (no savepoint,
/// commit or rollback) and is not the raw `DatabaseTransaction`:
///
/// ```compile_fail,E0599
/// # use aster_forge_auth::{AuthTxn, stage::Token};
/// # use sea_orm::TransactionTrait as _;
/// # async fn control(token: AuthTxn<'_, Token>) {
/// let _savepoint = token.transaction().begin().await;
/// # }
/// ```
///
/// ```compile_fail,E0277
/// # use aster_forge_auth::{AuthTxn, stage::Token};
/// # async fn control(token: AuthTxn<'_, Token>) {
/// let _ = aster_forge_db::transaction::rollback(token.transaction()).await;
/// # }
/// ```
///
/// ```compile_fail,E0308
/// # use aster_forge_auth::{AuthTxn, stage::Token};
/// # fn raw(token: AuthTxn<'_, Token>) {
/// let _raw: &sea_orm::DatabaseTransaction = token.transaction();
/// # }
/// ```
///
/// ```compile_fail,E0616
/// # use aster_forge_auth::{AuthTxn, stage::Token};
/// # fn raw(token: AuthTxn<'_, Token>) {
/// let _raw = token.txn;
/// # }
/// ```
///
/// It is an `InTransaction`, so other domains' `_in` methods run in the same transaction:
///
/// ```
/// # use aster_forge_auth::{AuthTxn, stage::Token};
/// # use aster_forge_db::transaction::InTransaction;
/// # async fn create_in(_txn: &impl InTransaction) {}
/// # async fn compose(token: AuthTxn<'_, Token>) {
/// create_in(&token.transaction()).await;
/// # }
/// ```
///
/// The lent transaction is `Copy`: bound once, a lock witness taken through it borrows the local
/// copy, not the `AuthTxn`, so it stays usable after the stage moves on, and the product reads
/// its clock after the account lock with it (#404):
///
/// ```
/// # use aster_forge_auth::{AccountId, AuthTxn, stage::{NoAccount, Open, Token}};
/// # use aster_forge_db::{clock::Clock, lock::{LockedOne, LockingSelect as _}};
/// # async fn lock<E: sea_orm::EntityTrait>(auth: AuthTxn<'_, Open, NoAccount>, clock: &Clock) {
/// let txn = auth.transaction();
/// let LockedOne::Found(account_row) = E::find().one_for_update(&txn).await.unwrap() else {
///     return;
/// };
/// let token = auth.account_locked(AccountId::new(7)).advance::<Token>();
/// let now = clock.now(&account_row);
/// # drop((token, now));
/// # }
/// ```
///
/// The witness does not outlive its callback:
///
/// ```compile_fail
/// # use aster_forge_auth::{AuthTxn, stage::{NoAccount, Open}, with_auth_transaction};
/// # async fn escape(db: &sea_orm::DatabaseConnection) {
/// let mut kept: Option<AuthTxn<'_, Open, NoAccount>> = None;
/// let _ = with_auth_transaction(db, async |auth| {
///     kept = Some(auth);
///     Ok::<_, aster_forge_db::DbError>(())
/// })
/// .await;
/// drop(kept);
/// # }
/// ```
#[derive(Debug)]
#[must_use = "a witness does nothing until a store method or `transaction()` uses it"]
pub struct AuthTxn<'t, S, H = AccountHeld> {
    txn: TransactionRef<'t>,
    holder: H,
    stage: std::marker::PhantomData<S>,
}

impl<'t> AuthTxn<'t, Open, NoAccount> {
    /// The witness of a transaction [`with_auth_transaction`] began; never of one the
    /// product hands over.
    const fn open(txn: &'t DatabaseTransaction) -> Self {
        Self {
            txn: TransactionRef::new(txn),
            holder: NoAccount,
            stage: std::marker::PhantomData,
        }
    }

    /// Records that the product holds the lock on `account`'s row, the first lock of the
    /// order. Take it first, through [`Self::transaction`] (`SELECT … FOR UPDATE` on the
    /// product's account table): Forge has no account table and cannot take it itself.
    pub fn account_locked(self, account: AccountId) -> AuthTxn<'t, Account, AccountHeld> {
        AuthTxn {
            txn: self.txn,
            holder: AccountHeld(account),
            stage: std::marker::PhantomData,
        }
    }
}

impl<'t, S, H> AuthTxn<'t, S, H> {
    /// Moves forward to stage `Next`. The transaction can never return to `S` or an
    /// earlier stage.
    pub fn advance<Next>(self) -> AuthTxn<'t, Next, H>
    where
        S: Precedes<Next>,
    {
        AuthTxn {
            txn: self.txn,
            holder: self.holder,
            stage: std::marker::PhantomData,
        }
    }

    /// The transaction, for the product's own SQL at this stage (the account lock at
    /// `Open`, its flow rows at `Flow`) and for other domains' `_in` methods (an audit row or a
    /// queued mail that must commit with the auth writes): statements and queries only. It has
    /// no `begin` (savepoint), `commit` or `rollback`: [`with_auth_transaction`] ends the
    /// transaction.
    ///
    /// It is returned by value (a `TransactionRef` is `Copy`): bind it once
    /// (`let txn = auth.transaction();`), so a lock witness taken through it borrows `txn`, not
    /// this `AuthTxn`, and stays usable after [`Self::account_locked`] or [`Self::advance`] moves
    /// the stage on.
    #[must_use]
    pub const fn transaction(&self) -> TransactionRef<'t> {
        self.txn
    }
}

impl<S, H: stage::Holder> AuthTxn<'_, S, H> {
    /// The account whose row the product locked, or `None` without one: for store methods
    /// that also serve anonymous flows and check an account subject against it.
    #[cfg_attr(
        not(feature = "verification"),
        expect(dead_code, reason = "only the verification store checks the holder")
    )]
    pub(crate) fn held_account(&self) -> Option<AccountId> {
        sealed::Holder::held(&self.holder)
    }
}

impl<S> AuthTxn<'_, S, AccountHeld> {
    /// The account whose row the product locked.
    #[must_use]
    pub const fn account(&self) -> AccountId {
        self.holder.0
    }
}

/// Runs `operation` in one new transaction on `db`, handed to it as an [`AuthTxn`] at
/// [`stage::Open`], with `aster_forge_db::transaction::with_transaction`'s semantics: `Ok`
/// commits, `Err` rolls back and is returned unchanged, begin and commit errors come through
/// `E: From<DbError>`, and a commit whose outcome is unknown is
/// `DbError::CommitOutcomeUnknown`. The callback never sees the raw transaction, and the
/// witness cannot leave it.
///
/// ```ignore
/// let outcome = with_auth_transaction(&db, async |auth| {
///     lock_account_row(&auth.transaction(), account).await?;
///     let mfa = auth.account_locked(account).advance::<Mfa>();
///     store.verify_totp_in(&mfa, &budget, &aster_forge_utils::time::SystemClock, &code).await
/// })
/// .await?;
/// ```
///
/// # Errors
///
/// The callback's error, or a [`DbError`] (through `E: From<DbError>`) when begin or commit
/// fails.
#[track_caller]
pub fn with_auth_transaction<F, T, E>(
    db: &DatabaseConnection,
    operation: F,
) -> impl Future<Output = Result<T, E>>
where
    F: for<'t> AsyncFnOnce(AuthTxn<'t, Open, NoAccount>) -> Result<T, E>,
    E: From<DbError> + std::fmt::Display,
{
    aster_forge_db::transaction::with_transaction(db, async |txn| {
        operation(AuthTxn::open(txn)).await
    })
}
