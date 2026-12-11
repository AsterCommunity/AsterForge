//! [`Held`]: the lock-order witness together with the account row it locked.

#[cfg(feature = "flows")]
use aster_forge_validation::email::NormalizedEmail;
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

    /// Moves forward to stage `Next` ([`AuthTxn::advance`]).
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

/// What [`AccountStore::create`](super::AccountStore::create) did.
#[derive(Debug)]
#[must_use]
pub enum Created<'t> {
    /// The new account, locked.
    Held(NewlyCreated<'t>),
    /// An account, live or deleted, has the username, or a registration holds it. Nothing but
    /// the claim's placeholder was written.
    UsernameTaken,
    /// A live account has the address. Nothing but the claim's placeholder was written. With
    /// activation on, answer as registered and hold the name
    /// (`AccountFlows::hold_taken_address_in` (feature `flows`)); without it, answer "already in use" and drop it.
    EmailTaken(TakenAddress<'t>),
}

/// A registration whose address a live account has, in the creating transaction, which claimed
/// its username: only [`AccountStore::create`](super::AccountStore::create) gives one.
/// `AccountFlows::hold_taken_address_in` (feature `flows`) holds the name with it, so registering
/// the name again answers "username taken" as it would after a registration with a free address.
/// `Debug` hides the name and the address.
#[must_use = "the name is claimed until the transaction ends; hold it, or answer \"already in use\""]
pub struct TakenAddress<'t> {
    pub(super) auth: AuthTxn<'t, stage::Open, stage::NoAccount>,
    #[cfg(feature = "flows")]
    pub(super) username: String,
    #[cfg(feature = "flows")]
    pub(super) email: NormalizedEmail,
    /// The end of the registration window from the claim: until when the account flows hold the
    /// name.
    #[cfg(feature = "flows")]
    pub(super) held_until: DateTime<Utc>,
}

impl<'t> TakenAddress<'t> {
    /// The transaction, without an account, for a flow that goes on after the refusal.
    #[cfg(feature = "external")]
    pub(crate) fn into_auth(self) -> AuthTxn<'t, stage::Open, stage::NoAccount> {
        self.auth
    }

    /// The witness, for the product's own SQL in the refused registration's transaction.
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

/// The account [`AccountStore::create`](super::AccountStore::create) just inserted, locked in
/// the creating transaction: only creation gives one, so what only a new account takes (its
/// activation mail) cannot be given an older account.
/// [`Self::into_held`] for everything else.
#[derive(Debug)]
#[must_use = "the account stays locked until the transaction ends"]
pub struct NewlyCreated<'t>(Held<'t>);

impl<'t> NewlyCreated<'t> {
    pub(super) const fn new(held: Held<'t>) -> Self {
        Self(held)
    }

    /// The new account, as inserted.
    #[must_use]
    pub const fn account(&self) -> &Account {
        self.0.account()
    }

    /// The witness, for the product's own SQL of the creating transaction (its profile row).
    #[must_use = "the witness does nothing until a store method or `transaction()` uses it"]
    pub const fn auth(&self) -> &AuthTxn<'t, stage::Account> {
        self.0.auth()
    }

    /// The store's clock, read once, after the insert.
    #[must_use]
    pub const fn locked_at(&self) -> DateTime<Utc> {
        self.0.locked_at()
    }

    /// The account as any held account.
    pub fn into_held(self) -> Held<'t> {
        self.0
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
    actor: Option<AccountId>,
}

impl<'t> AdminHeld<'t> {
    pub(crate) const fn new(target: Held<'t>, actor: Option<AccountId>) -> Self {
        Self { target, actor }
    }
}

impl<'t, S> AdminHeld<'t, S> {
    /// Moves forward to stage `Next` ([`AuthTxn::advance`]).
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

    /// The acting account, still locked; `None` for
    /// [`Actor::Offline`](crate::sessions::Actor::Offline). Read its profile (its role) by this id
    /// in the same transaction.
    #[must_use]
    pub const fn actor(&self) -> Option<AccountId> {
        self.actor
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

    #[cfg(feature = "flows")]
    /// The target's lock and the actor, for the lifecycle's executor, which writes through the
    /// target's lock and audits with the actor.
    pub(crate) fn into_parts(self) -> (Held<'t, S>, Option<AccountId>) {
        (self.target, self.actor)
    }

    #[cfg(feature = "flows")]
    /// The lock of `target` by `actor`, put back together.
    pub(crate) const fn from_parts(target: Held<'t, S>, actor: Option<AccountId>) -> Self {
        Self { target, actor }
    }
}

/// What [`AccountStore::lock_deleted`](super::AccountStore::lock_deleted) found.
#[derive(Debug)]
#[must_use]
pub enum DeletedLock<'t> {
    /// The deleted account, locked.
    Held(DeletedHeld<'t>),
    /// The id is live or unknown. Nothing was written.
    NotDeleted,
}

/// A deleted account this transaction locked: the only proof a product's purge of its content
/// takes, so a purge never runs for a live account. Only
/// [`AccountStore::lock_deleted`](super::AccountStore::lock_deleted) makes one:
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

    #[cfg(feature = "flows")]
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
#[cfg(feature = "flows")]
#[derive(Debug)]
#[must_use = "the accounts stay locked until the transaction ends"]
pub struct DeletedAdminHeld<'t> {
    target: DeletedHeld<'t>,
    actor: Option<AccountId>,
}

#[cfg(feature = "flows")]
impl<'t> DeletedAdminHeld<'t> {
    pub(crate) const fn new(target: DeletedHeld<'t>, actor: Option<AccountId>) -> Self {
        Self { target, actor }
    }

    /// The deleted account, as read under its lock.
    #[must_use]
    pub const fn target(&self) -> &DeletedAccount {
        self.target.account()
    }

    /// The acting account, still locked; `None` for the server's command line.
    #[must_use]
    pub const fn actor(&self) -> Option<AccountId> {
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
pub trait HoldsAccount: sealed::HoldsAccount {}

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
