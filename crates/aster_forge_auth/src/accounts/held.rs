//! [`Held`]: the lock-order witness together with the account row it locked.

use chrono::{DateTime, Utc};

use super::model::Account;
use crate::account::{AuthTxn, Precedes, stage};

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
    pub(super) const fn new(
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

/// What [`AccountStore::lock_first_factor`](super::AccountStore::lock_first_factor) decided.
#[derive(Debug)]
#[must_use]
pub enum SignInLock<'t> {
    /// The factor still counts: issue the session in this transaction.
    Held(Held<'t>),
    /// The account is gone, disabled or awaiting activation or a claim, or its sessions were ended
    /// after the factor passed. Nothing was written.
    Refused,
}

/// What [`AccountStore::lock_session`](super::AccountStore::lock_session) decided.
#[derive(Debug)]
#[must_use]
pub enum SessionLock<'t> {
    /// The session is live, and recent if that was asked.
    Held(Held<'t>),
    /// The session has ended, or the user signed in too long ago: ask them to sign in again.
    /// Nothing was written.
    SignInAgain,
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
