//! [`Held`]: the lock-order witness together with the account row it locked.

use chrono::{DateTime, Utc};

use super::model::{Account, DeletedAccount};
use crate::shared::AccountId;
use crate::shared::{AuthTxn, Precedes, stage};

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
    Held(Held<'t>),
    /// An account, live or deleted, has the username. Nothing was written.
    UsernameTaken,
    /// A live account has the address. Nothing was written.
    EmailTaken,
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
/// # use aster_forge_auth::shared::AuthTxn;
/// # fn forge<'t>(
///     auth: AuthTxn<'t, aster_forge_auth::shared::stage::Account>,
///     account: DeletedAccount,
///     at: chrono::DateTime<chrono::Utc>,
/// ) {
/// let _ = DeletedHeld { auth, account, locked_at: at };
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
    pub(super) const fn new(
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
