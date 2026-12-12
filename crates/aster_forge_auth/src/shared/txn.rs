//! The lock-order witness [`AuthTxn`] and [`AuthConnection`], which opens it (feature `accounts`).
//!
//! [`AuthTxn`] is the witness of the global lock order of auth writes:
//!
//! **(open →) account → flow → mfa → cooldown → token → identity**
//!
//! Only a transaction boundary over an [`AuthConnection`] makes one, at the start of the
//! transaction, and the witness only moves forward (an `accounts::AccountStore` lock, then
//! [`AuthTxn::advance`]). Each store's methods take the stage whose locks they take. So Forge's stores cannot lock an earlier stage
//! after a later one: building a witness, moving backwards, keeping an earlier stage or
//! controlling the transaction through the witness does not compile. The product's own SQL
//! (through [`AuthTxn::transaction`]) must keep the order itself.

use super::AccountId;
use aster_forge_db::transaction::{Fresh, TransactionRef, TransactionSource};
use sea_orm::DatabaseConnection;

/// The stages of the global lock order, in order, and who holds the account.
pub mod stage {
    /// A transaction that has not locked anything yet. Anonymous flows (a password reset
    /// requested for an address, say) advance from here without an account. Two creations stay
    /// here with an account locked (feature `flows`): an administrator's
    /// (`AccountFlows::create_account_in`), which locks the acting administrator's account first,
    /// and the external sign-in's, which tries its next name after a taken one. See "Waits
    /// outside the order" on [`AuthTxn`](super::AuthTxn).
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
    /// The product's external auth provider row, locked and re-read just before the identity rows
    /// it governs (the external sign-in, `crate::external`): a sign-in and a change to the provider
    /// can't miss each other.
    #[derive(Debug)]
    pub struct Provider;
    /// External identity rows.
    #[derive(Debug)]
    pub struct Identity;

    /// No account is locked: the transaction started at [`Open`] and no account lock of
    /// `accounts::AccountStore` (feature `accounts`) took it.
    #[derive(Debug)]
    pub struct NoAccount;
    /// `accounts::AccountStore` locked this account's row (feature `accounts`).
    #[derive(Debug)]
    pub struct AccountHeld(pub(super) super::AccountId);

    /// Who holds the account in an [`super::AuthTxn`]: [`NoAccount`] or [`AccountHeld`].
    /// Store methods that anonymous flows also call are generic over it. Sealed.
    pub trait Holder: super::sealed::Holder {}

    impl Holder for NoAccount {}
    impl Holder for AccountHeld {}
}

use stage::{
    Account, AccountHeld, Cooldown, Flow, Identity, Mfa, NoAccount, Open, Provider, Token,
};

/// `Self` comes before `Next` in the lock order, or is `Next`, so a transaction at `Self` may
/// advance to `Next`. Implemented exactly for the forward pairs and each stage itself (an entry
/// that moves to its own stage also takes a transaction already there: TOTP's confirmation, then
/// the recovery codes, in one transaction); sealed. ([`Account`] is entered only through the
/// locks of `accounts::AccountStore`, feature `accounts`, from `Open`.)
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
    impl Stage for super::Provider {}
    impl Stage for super::Identity {}
}

impl<S: sealed::Stage> Precedes<S> for S {}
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
impl Precedes<Provider> for Open {}
impl Precedes<Provider> for Account {}
impl Precedes<Provider> for Flow {}
impl Precedes<Provider> for Mfa {}
impl Precedes<Provider> for Cooldown {}
impl Precedes<Provider> for Token {}
impl Precedes<Identity> for Provider {}

/// The transaction of one boundary over an [`AuthConnection`] at stage `S` of the global lock
/// order of auth writes (open → account → flow → mfa → cooldown → token → identity), with
/// `H` saying whether an account is held ([`stage::AccountHeld`], the default) or not
/// ([`stage::NoAccount`]).
///
/// - It is opened only from the [`Fresh`] transaction an `aster_forge_db` boundary began on a
///   connection, at [`stage::Open`], once ([`AuthConnection`]). So no witness can be built from a
///   transaction the product holds, a savepoint, or a second copy of the same transaction.
/// - It only moves forward, by value (an `accounts::AccountStore` lock from `Open` to
///   [`stage::Account`], then [`Self::advance`], one `Precedes` impl per forward pair). It is neither `Clone` nor
///   `Copy`, so an earlier stage is never kept.
/// - Each store method takes its own stage (and `AccountHeld` where it needs an account).
/// - The product's own SQL, and other domains' `_in` methods, go through
///   [`Self::transaction`], which lends the transaction as a
///   [`TransactionRef`]: queries and statements only (it is `ConnectionTrait` and
///   `aster_forge_db::transaction::InTransaction`), with no `begin`, `commit`, `rollback` or
///   savepoint, and never the raw `DatabaseTransaction`.
/// - It borrows the transaction for the callback only: it cannot leave the callback, and the
///   boundary commits or rolls back after the callback returns.
///
/// So Forge's stores, which take a stage, never lock an earlier stage after a later one in
/// the transaction, and Forge's writes in it commit or roll back with the callback's result.
/// The witness does not see the product's own SQL through [`Self::transaction`]: that SQL
/// must keep the global order itself: its rows of an account after the account's lock, its
/// provider row at `Provider` (the hooks name where they run), nothing earlier later.
/// The account a witness holds is always the row `AccountStore` locked: only its locks enter
/// [`stage::Account`]. Raw transaction-control SQL through it (`SAVEPOINT`, `ROLLBACK TO`) is
/// outside the contract.
///
/// Two boundary calls are two transactions on two connections: the lock
/// order holds within each, not across them, and a request that nests one inside the other
/// on the same rows waits on itself. Do all of a request's auth writes in one call.
///
/// Only this crate builds a witness:
///
/// ```compile_fail,E0451
/// # use aster_forge_auth::{AuthTxn, stage::{NoAccount, Open}};
/// # use aster_forge_db::transaction::TransactionRef;
/// # fn build(txn: TransactionRef<'_>) {
/// let _forged = AuthTxn::<Open, NoAccount> { txn, holder: NoAccount, stage: std::marker::PhantomData, ..todo!() };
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
/// Only `AccountStore`'s locks record a held account; the product cannot name one:
///
/// ```compile_fail,E0624
/// # use aster_forge_auth::{AccountId, AuthTxn, stage::{NoAccount, Open}};
/// # fn claim(txn: AuthTxn<'_, Open, NoAccount>) {
/// let _account = txn.account_locked(AccountId::new(7));
/// # }
/// ```
///
/// ```compile_fail,E0599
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
/// its clock after its own row lock with it (#404):
///
/// ```
/// # use aster_forge_auth::{AuthTxn, stage::{NoAccount, Open, Token}};
/// # use aster_forge_db::{clock::Clock, lock::{LockedOne, LockingSelect as _}};
/// # async fn lock<E: sea_orm::EntityTrait>(auth: AuthTxn<'_, Open, NoAccount>, clock: &Clock) {
/// let txn = auth.transaction();
/// let LockedOne::Found(flow_row) = E::find().one_for_update(&txn).await.unwrap() else {
///     return;
/// };
/// let token = auth.advance::<Token>();
/// let now = clock.now(&flow_row);
/// # drop((token, now));
/// # }
/// ```
///
/// The witness does not outlive its callback:
///
/// ```compile_fail
/// # use aster_forge_auth::{AuthConnection, AuthTxn, stage::{NoAccount, Open}};
/// # use aster_forge_db::transaction::with_transaction;
/// # async fn escape(db: &sea_orm::DatabaseConnection) {
/// let mut kept: Option<AuthTxn<'_, Open, NoAccount>> = None;
/// let _ = with_transaction(&AuthConnection::new(db), async |auth| {
///     kept = Some(auth);
///     Ok::<_, aster_forge_db::DbError>(())
/// })
/// .await;
/// drop(kept);
/// # }
/// ```
///
/// Kept inside the callback, it compiles (the twin of the doctest above, so only the escape fails it):
///
/// ```
/// # use aster_forge_auth::{AuthConnection, AuthTxn, stage::{NoAccount, Open}};
/// # use aster_forge_db::transaction::with_transaction;
/// # async fn inside(db: &sea_orm::DatabaseConnection) {
/// let _ = with_transaction(&AuthConnection::new(db), async |auth| {
///     let kept: Option<AuthTxn<'_, Open, NoAccount>> = Some(auth);
///     drop(kept);
///     Ok::<_, aster_forge_db::DbError>(())
/// })
/// .await;
/// # }
/// ```
///
/// # Waits outside the order
///
/// The order covers the locks a store takes on purpose. These paths, holding an account's lock,
/// also wait for a username's hold or for another account's row, which the order does not place:
///
/// - an administrator's creation (`AccountFlows::create_account_in` with `Actor::Session`):
///   holding the administrator's account, it claims the new name's hold, and when the insert is
///   refused it reads the account that has the name or the address with a shared lock (on
///   `MySQL` the refused insert itself locks that row);
/// - the external sign-in's creation (the callback's and the mail step's): after a taken name it
///   keeps what that try locked (the name's claim, or the shared lock on the account that has
///   it) and claims its next candidate;
/// - an administrator's rename (`AdminChange::Rename`): holding the target and the actor, it
///   claims the new name's hold and reads the account that has the name with a shared lock;
/// - a new address (an email change's confirmation, `AdminChange::Email`): holding the account,
///   it reads the account that has the address with a shared lock.
///
/// Each can wait in a cycle with a transaction that keeps the order: one that locks a lower id,
/// then this account (`AccountStore::lock_for_admin`), or the registration upkeep
/// (`AccountFlows::delete_unactivated`), which holds an expired hold and waits for the account of
/// its name. The database breaks the cycle (`PostgreSQL` after its deadlock timeout, `MySQL` at
/// once; `SQLite`'s `BEGIN IMMEDIATE` runs one writer at a time, so there is none there), and the
/// side it picks fails with a retryable error (`DbError::is_retryable`, through
/// `AccountStoreError::is_retryable` or `FlowError::is_retryable`): run the transaction again.
/// The upkeep retries a release within its deadline and leaves the rest to its next run. These
/// are the only such waits: a new one is added to this list.
#[derive(Debug)]
#[must_use = "a witness does nothing until a store method or `transaction()` uses it"]
pub struct AuthTxn<'t, S, H = AccountHeld> {
    txn: TransactionRef<'t>,
    holder: H,
    stage: std::marker::PhantomData<S>,
}

impl<'t> AuthTxn<'t, Open, NoAccount> {
    /// The witness of a transaction a boundary just began; never of one the product hands over.
    const fn open(fresh: Fresh<'t, DatabaseConnection>) -> Self {
        Self {
            txn: TransactionRef::new(fresh.into_transaction()),
            holder: NoAccount,
            stage: std::marker::PhantomData,
        }
    }

    /// Records that this transaction holds the lock on `account`'s row, the first lock of the
    /// order. Only `AccountStore`'s locks call it, right after they locked that row.
    #[cfg_attr(
        not(any(feature = "accounts", all(test, feature = "verification"))),
        expect(
            dead_code,
            reason = "only the account store (and the verification unit tests) record a held account"
        )
    )]
    pub(crate) fn account_locked(self, account: AccountId) -> AuthTxn<'t, Account, AccountHeld> {
        AuthTxn {
            txn: self.txn,
            holder: AccountHeld(account),
            stage: std::marker::PhantomData,
        }
    }
}

impl<'t, S, H> AuthTxn<'t, S, H> {
    /// Moves forward to stage `Next`. The transaction can never return to `S` or an
    /// earlier stage. For Forge's stores and their tests: no product calls it (#704), every entry
    /// a product calls takes the witness as the product holds it and moves on itself.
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

    /// The transaction, for the product's own SQL (its rows of the account, after the account's
    /// lock) and for other domains' `_in` methods (an audit row or a
    /// queued mail that must commit with the auth writes): statements and queries only. It has
    /// no `begin` (savepoint), `commit` or `rollback`: the boundary that began the transaction
    /// ends it.
    ///
    /// It is returned by value (a `TransactionRef` is `Copy`): bind it once
    /// (`let txn = auth.transaction();`), so a lock witness taken through it borrows `txn`, not
    /// this `AuthTxn`, and stays usable after the stage moves on.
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
    /// The account whose row `AccountStore` locked.
    #[must_use]
    pub const fn account(&self) -> AccountId {
        self.holder.0
    }
}

/// A database connection whose transactions are handed out as the lock-order witness [`AuthTxn`],
/// at [`stage::Open`]: pass it where `aster_forge_db`'s transaction boundaries take a connection.
///
/// ```ignore
/// let removed = with_transaction(&AuthConnection::new(&db), async |auth| {
///     let AccountLock::Held(held) = accounts.lock(auth, account).await? else {
///         return Ok(None);
///     };
///     let mfa = held.advance::<Mfa>();
///     store.delete_account_in(mfa.auth()).await.map(Some)
/// })
/// .await?;
/// ```
///
/// Every boundary keeps its own semantics (`with_transaction`, `with_transaction_effects`
/// and their retry forms), so auth writes commit together with whatever else the
/// callback writes, and its commit effects run by the outcome. Each attempt of a retry form gets
/// a new witness. The callback never sees the raw transaction, and the witness cannot leave it.
///
/// Only a connection begins one; a savepoint does not:
///
/// ```compile_fail,E0308
/// # use aster_forge_auth::AuthConnection;
/// # fn nested(txn: &sea_orm::DatabaseTransaction) {
/// let _ = AuthConnection::new(txn);
/// # }
/// ```
///
/// ```compile_fail,E0308
/// # use aster_forge_auth::AuthConnection;
/// # use aster_forge_db::transaction::{Fresh, TransactionSource as _};
/// # fn nested(savepoint: Fresh<'_, sea_orm::DatabaseTransaction>) {
/// let _ = AuthConnection::open(savepoint);
/// # }
/// ```
#[derive(Clone, Copy, Debug)]
pub struct AuthConnection<'a>(&'a DatabaseConnection);

impl<'a> AuthConnection<'a> {
    /// Auth transactions on `db`.
    #[must_use]
    pub const fn new(db: &'a DatabaseConnection) -> Self {
        Self(db)
    }
}

impl TransactionSource for AuthConnection<'_> {
    type Connection = DatabaseConnection;
    type Handle<'t> = AuthTxn<'t, Open, NoAccount>;

    fn connection(&self) -> &DatabaseConnection {
        self.0
    }

    fn open(fresh: Fresh<'_, DatabaseConnection>) -> AuthTxn<'_, Open, NoAccount> {
        AuthTxn::open(fresh)
    }
}
