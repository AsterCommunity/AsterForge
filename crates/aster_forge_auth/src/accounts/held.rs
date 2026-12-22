//! [`Held`]: the lock-order witness together with the account row it locked.

use chrono::{DateTime, Utc};

use super::model::{Account, DeletedAccount};
use crate::AccountId;
use crate::{AuthTxn, Precedes, stage};

/// A live account this transaction locked, with the row as read under the lock, at stage `S` of
/// the lock order. Decide on [`Self::account`], never on a copy read earlier.
///
/// Only [`AccountStore`](super::AccountStore) makes one. It is neither `Clone` nor `Copy`, and it
/// cannot leave the transaction's callback.
#[derive(Debug)]
#[must_use = "the account stays locked until the transaction ends"]
pub struct Held<'t, S = stage::Account> {
    auth: AuthTxn<'t, S>,
    account: Account,
    locked_at: DateTime<Utc>,
}

impl<'t, S> Held<'t, S> {
    /// The account, as read under the lock and changed by the store since.
    #[must_use]
    pub const fn account(&self) -> &Account {
        &self.account
    }

    pub(super) const fn account_mut(&mut self) -> &mut Account {
        &mut self.account
    }

    /// The store's clock, read once, after the lock.
    #[must_use]
    pub const fn locked_at(&self) -> DateTime<Utc> {
        self.locked_at
    }

    /// The witness, for the stores of this stage and for the product's own SQL
    /// ([`AuthTxn::transaction`]).
    #[must_use = "the witness does nothing until a store method or `transaction()` uses it"]
    pub const fn auth(&self) -> &AuthTxn<'t, S> {
        &self.auth
    }

    /// Moves forward to stage `Next` ([`AuthTxn::advance`]): for Forge's stores and their tests,
    /// no product calls it (#704).
    pub fn advance<Next>(self) -> Held<'t, Next>
    where
        S: Precedes<Next>,
    {
        Held {
            auth: self.auth.advance(),
            account: self.account,
            locked_at: self.locked_at,
        }
    }

    /// The witness alone, at the same stage, for a Forge entry that takes a `HeldSession` for
    /// its proof and then reaches a store that needs only the stage and not the account
    /// (`ExternalFlows::delete_provider_in`). Never public: no product drops a held account.
    #[cfg(feature = "external")]
    pub(crate) fn into_auth(self) -> AuthTxn<'t, S> {
        self.auth
    }
}

impl<'t> Held<'t> {
    pub(crate) const fn new(
        auth: AuthTxn<'t, stage::Account>,
        account: Account,
        locked_at: DateTime<Utc>,
    ) -> Self {
        Self {
            auth,
            account,
            locked_at,
        }
    }
}

/// What [`AccountStore::lock`](super::AccountStore::lock) found.
#[derive(Debug)]
#[must_use]
pub enum AccountLock<'t> {
    /// The account, locked.
    Held(Held<'t>),
    /// No live account has this id.
    NotFound,
}

/// What a creation did: `AccountFlows::create_account_in` (feature `accounts`), the one way an
/// administrator or the server's command line creates an account.
#[derive(Debug)]
#[must_use]
pub enum Created<'t> {
    /// The new account, locked at the last stage of the lock order, its creation audited: write
    /// the product's own rows of it (its profile) with `created.auth().transaction()`.
    Held(NewlyCreated<'t, stage::Identity>),
    /// An account, live or deleted, has the username, or a registration holds it. Nothing but
    /// the claim's placeholder was written.
    UsernameTaken,
    /// A live account has the address. Nothing but the claim's placeholder was written: answer
    /// "already in use" (an administrator sees the address anyway).
    EmailTaken(TakenAddress<'t>),
    /// The acting administrator's session has ended, its sign-in is not as recent as the
    /// product asked, or it may no longer sign in. Nothing was written.
    SignInAgain,
    /// The product's `AccountHooks::may_administer_in` refused it (`AdminRequest::Create`):
    /// audited, nothing else written (the name not claimed). The audit is in the transaction:
    /// commit it, then answer the refusal (`403`); returning an error from the transaction
    /// instead rolls the audit back.
    Refused,
}

/// A creation whose address a live account has, in the creating transaction, which claimed its
/// username: only a creation ([`Created::EmailTaken`]) gives one. A
/// registration's taken address is `AccountFlows::register_in`'s (feature `accounts`), which holds
/// the name instead.
#[must_use = "the name is claimed until the transaction ends; answer \"already in use\""]
pub struct TakenAddress<'t> {
    pub(super) auth: AuthTxn<'t, stage::Open, stage::NoAccount>,
}

impl<'t> TakenAddress<'t> {
    /// The transaction, without an account, for a flow that goes on after the refusal.
    #[cfg(feature = "external")]
    pub(crate) fn into_auth(self) -> AuthTxn<'t, stage::Open, stage::NoAccount> {
        self.auth
    }

    /// The witness, for the product's own SQL in the refused creation's transaction.
    #[must_use = "the witness does nothing until a store method or `transaction()` uses it"]
    pub const fn auth(&self) -> &AuthTxn<'t, stage::Open, stage::NoAccount> {
        &self.auth
    }
}

impl std::fmt::Debug for TakenAddress<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TakenAddress")
            .finish_non_exhaustive()
    }
}

/// The account a creation just inserted, locked in the creating transaction at stage `S` of the
/// lock order: only creation gives one, so what only a new account takes cannot be given an
/// older account. [`Self::into_held`] for everything else.
#[derive(Debug)]
#[must_use = "the account stays locked until the transaction ends"]
pub struct NewlyCreated<'t, S = stage::Account>(Held<'t, S>);

impl<'t, S> NewlyCreated<'t, S> {
    pub(crate) const fn new(held: Held<'t, S>) -> Self {
        Self(held)
    }

    /// The new account, as inserted.
    #[must_use]
    pub const fn account(&self) -> &Account {
        self.0.account()
    }

    /// The witness, for the product's own SQL of the creating transaction (its profile row).
    #[must_use = "the witness does nothing until a store method or `transaction()` uses it"]
    pub const fn auth(&self) -> &AuthTxn<'t, S> {
        self.0.auth()
    }

    /// The store's clock, read once, after the insert.
    #[must_use]
    pub const fn locked_at(&self) -> DateTime<Utc> {
        self.0.locked_at()
    }

    /// The account as any held account.
    pub fn into_held(self) -> Held<'t, S> {
        self.0
    }
}

/// Who made an administrative request, once judged (`AccountStore::lock_for_admin`, the account
/// flows' creation): the product's `AccountHooks::may_administer_in` gets it. The judged id only,
/// never the proof (`sessions::Actor` is the request's, with its session).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdminActor {
    /// A signed-in administrator, whose session was judged under the lock and whose account is
    /// still locked: read its profile (its role) by this id in the same transaction.
    Account(AccountId),
    /// The server's command line: access to the server's database is the authorization.
    Offline,
}

impl AdminActor {
    /// The acting account, `None` for the command line (as `FlowAudit::actor` names it).
    pub(crate) const fn account(self) -> Option<AccountId> {
        match self {
            Self::Account(id) => Some(id),
            Self::Offline => None,
        }
    }
}

/// An administrative lock at stage `S` of the lock order: the target account held (the witness
/// names it), and the acting account, whose session was judged under its own lock. The accounts
/// were locked in ascending id order, once if they are the same. Only
/// [`AccountStore`](super::AccountStore) makes one; it moves forward like [`Held`], and every
/// write of an administrator goes through it.
///
/// With two accounts held, the product locks their profile rows in ascending id order too, and
/// never another account's profile row.
#[derive(Debug)]
#[must_use = "the accounts stay locked until the transaction ends"]
pub struct AdminHeld<'t, S = stage::Account> {
    target: Held<'t, S>,
    actor: AdminActor,
}

impl<'t> AdminHeld<'t> {
    pub(crate) const fn new(target: Held<'t>, actor: AdminActor) -> Self {
        Self { target, actor }
    }
}

impl<'t, S> AdminHeld<'t, S> {
    /// Moves forward to stage `Next` ([`AuthTxn::advance`]): for Forge's stores and their tests,
    /// no product calls it (#704).
    pub fn advance<Next>(self) -> AdminHeld<'t, Next>
    where
        S: Precedes<Next>,
    {
        AdminHeld {
            target: self.target.advance(),
            actor: self.actor,
        }
    }

    /// The account being administered, as read under its lock.
    #[must_use]
    pub const fn target(&self) -> &Account {
        self.target.account()
    }

    /// The witness, holding the target, for the stores of this stage and the product's own SQL
    /// (its profile rows, its guards).
    #[must_use = "the witness does nothing until a store method or `transaction()` uses it"]
    pub const fn auth(&self) -> &AuthTxn<'t, S> {
        self.target.auth()
    }

    /// The store's clock, read once, after both locks.
    #[must_use]
    pub const fn locked_at(&self) -> DateTime<Utc> {
        self.target.locked_at()
    }

    /// The target's lock and the actor, for the lifecycle's executor, which writes through the
    /// target's lock and audits with the actor.
    pub(crate) fn into_parts(self) -> (Held<'t, S>, AdminActor) {
        (self.target, self.actor)
    }

    /// The lock of `target` by `actor`, put back together.
    pub(crate) const fn from_parts(target: Held<'t, S>, actor: AdminActor) -> Self {
        Self { target, actor }
    }
}

/// What [`AccountStore::lock_deleted`](super::AccountStore::lock_deleted) found.
#[derive(Debug)]
#[must_use]
pub(crate) enum DeletedLock<'t> {
    /// The deleted account, locked.
    Held(DeletedHeld<'t>),
    /// The id is live or unknown. Nothing was written.
    NotDeleted,
}

/// A deleted account this transaction locked: the proof the account purge and the release of a
/// deleted account's name take, so neither runs for a live account. Only Forge's locks of a
/// deleted account make one:
///
/// ```compile_fail,E0451
/// # use aster_forge_auth::accounts::{DeletedAccount, DeletedHeld};
/// # use aster_forge_auth::AuthTxn;
/// # fn forge<'t>(
///     auth: AuthTxn<'t, aster_forge_auth::stage::Account>,
///     account: DeletedAccount,
///     at: chrono::DateTime<chrono::Utc>,
/// ) {
/// let _ = DeletedHeld { auth, account, locked_at: at, ..todo!() };
/// # }
/// ```
#[derive(Debug)]
#[must_use = "the account stays locked until the transaction ends"]
pub struct DeletedHeld<'t> {
    auth: AuthTxn<'t, stage::Account>,
    account: DeletedAccount,
    locked_at: DateTime<Utc>,
}

impl<'t> DeletedHeld<'t> {
    pub(crate) const fn new(
        auth: AuthTxn<'t, stage::Account>,
        account: DeletedAccount,
        locked_at: DateTime<Utc>,
    ) -> Self {
        Self {
            auth,
            account,
            locked_at,
        }
    }

    /// The deleted account, as read under the lock.
    #[must_use]
    pub const fn account(&self) -> &DeletedAccount {
        &self.account
    }

    pub(super) const fn account_mut(&mut self) -> &mut DeletedAccount {
        &mut self.account
    }

    /// The witness, for the product's own SQL (its purge batch).
    #[must_use = "the witness does nothing until a store method or `transaction()` uses it"]
    pub const fn auth(&self) -> &AuthTxn<'t, stage::Account> {
        &self.auth
    }

    /// The store's clock, read once, after the lock.
    #[must_use]
    pub const fn locked_at(&self) -> DateTime<Utc> {
        self.locked_at
    }
}

/// A deleted account an administrator locked, and the acting account
/// ([`AccountStore::lock_deleted_for_admin`](super::AccountStore::lock_deleted_for_admin)): the
/// witness the release of a deleted account's name takes (`AccountFlows::release_deleted_name_in`).
#[derive(Debug)]
#[must_use = "the accounts stay locked until the transaction ends"]
pub struct DeletedAdminHeld<'t> {
    target: DeletedHeld<'t>,
    actor: AdminActor,
}

impl<'t> DeletedAdminHeld<'t> {
    pub(crate) const fn new(target: DeletedHeld<'t>, actor: AdminActor) -> Self {
        Self { target, actor }
    }

    /// The deleted account, as read under its lock.
    #[must_use]
    pub const fn target(&self) -> &DeletedAccount {
        self.target.account()
    }

    /// Who acts: the acting account, still locked, or the command line.
    pub(crate) const fn actor(&self) -> AdminActor {
        self.actor
    }

    /// The witness, holding the target, for the product's own SQL (its profile rows).
    #[must_use = "the witness does nothing until a store method or `transaction()` uses it"]
    pub const fn auth(&self) -> &AuthTxn<'t, stage::Account> {
        self.target.auth()
    }

    pub(crate) const fn deleted_mut(&mut self) -> &mut DeletedHeld<'t> {
        &mut self.target
    }
}

/// A lock that holds one live account a store may write: [`Held`] or [`AdminHeld`] (the target),
/// at any stage. Not [`DeletedHeld`]: a deleted account has no sessions to end. Sealed.
pub trait HoldsAccount: sealed::HoldsAccount + Send + Sync {}

impl<S> HoldsAccount for Held<'_, S> {}
impl<S> HoldsAccount for AdminHeld<'_, S> {}

pub(super) mod sealed {
    use chrono::{DateTime, Utc};

    use aster_forge_db::transaction::TransactionRef;

    use super::{AdminHeld, Held};
    use crate::accounts::model::Account;

    /// What a store's write needs of the lock.
    pub trait HoldsAccount {
        /// The held account.
        fn held(&self) -> &Account;
        /// The held account, as the store keeps it current.
        fn held_mut(&mut self) -> &mut Account;
        /// The transaction the account is locked in.
        fn transaction(&self) -> TransactionRef<'_>;
        /// The store's clock, read after the lock.
        fn read_at(&self) -> DateTime<Utc>;
    }

    impl<S> HoldsAccount for Held<'_, S> {
        fn held(&self) -> &Account {
            self.account()
        }

        fn held_mut(&mut self) -> &mut Account {
            self.account_mut()
        }

        fn transaction(&self) -> TransactionRef<'_> {
            self.auth().transaction()
        }

        fn read_at(&self) -> DateTime<Utc> {
            self.locked_at()
        }
    }

    impl<S> HoldsAccount for AdminHeld<'_, S> {
        fn held(&self) -> &Account {
            self.target.account()
        }

        fn held_mut(&mut self) -> &mut Account {
            self.target.account_mut()
        }

        fn transaction(&self) -> TransactionRef<'_> {
            self.target.auth().transaction()
        }

        fn read_at(&self) -> DateTime<Utc> {
            self.target.locked_at()
        }
    }
}
