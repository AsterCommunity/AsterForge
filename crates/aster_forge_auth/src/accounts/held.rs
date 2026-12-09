//! [`Held`]: the lock-order witness together with the account row it locked.

use aster_forge_validation::email::NormalizedEmail;
use chrono::{DateTime, Utc};

use super::model::{Account, DeletedAccount};
use super::proof::SessionProof;
use super::sign_in::{Continued, InPlace, PendingSignIn};
use crate::account::{AuthTxn, Precedes, stage};
use crate::{AccountId, SessionId};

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

/// The account's lock taken for a live session
/// ([`AccountStore::lock_session`](super::AccountStore::lock_session)): the lock, and the session
/// whose row was found live under it, as one value, so the two can't belong to different
/// accounts. The witness a product's insert of anything that gives access (a passkey, an app
/// password, a share) takes, and what [`Sessions::revoke_others_in`](super::Sessions::revoke_others_in)
/// and [`Sessions::sign_out_in`](super::Sessions::sign_out_in) act for. Only the kernel makes one,
/// and it can't leave the transaction's callback.
#[derive(Debug)]
#[must_use = "the account stays locked until the transaction ends"]
pub struct HeldSession<'t> {
    held: Held<'t>,
    session: SessionId,
}

impl<'t> HeldSession<'t> {
    pub(super) const fn new(held: Held<'t>, session: SessionId) -> Self {
        Self { held, session }
    }

    /// The account's lock.
    #[must_use]
    pub const fn held(&self) -> &Held<'t> {
        &self.held
    }

    /// The live session, of [`Self::held`]'s account.
    #[must_use]
    pub const fn session(&self) -> &SessionId {
        &self.session
    }

    /// The lock alone, for a store method that takes it (a password change, a version bump).
    pub fn into_held(self) -> Held<'t> {
        self.held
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
    /// The factor still counts: the sign-in waits for the second-factor step in this
    /// transaction, which alone completes it.
    Pending(PendingSignIn<'t>),
    /// The account is gone, disabled or awaiting activation or a claim, or its sessions were ended
    /// after the factor passed. Nothing was written.
    Refused,
}

/// What [`AccountStore::continue_sign_in`](super::AccountStore::continue_sign_in) decided.
#[derive(Debug)]
#[must_use]
pub enum ContinuedLock<'t> {
    /// The pending sign-in is current: it waits for its second factor in this transaction, at the
    /// `Flow` stage, with its row locked.
    Pending(PendingSignIn<'t, stage::Flow, Continued>),
    /// The token is unknown or used, the sign-in expired, the account's sessions were ended since
    /// the first factor passed, or it may no longer sign in: sign in again. Nothing was written.
    SignInAgain,
}

/// What [`AccountStore::lock_session`](super::AccountStore::lock_session) decided.
#[derive(Debug)]
#[must_use]
pub enum SessionLock<'t> {
    /// The session is live (its row, read and locked under the account's lock), and recent if
    /// that was asked: the lock with the live session, which the product's inserts of anything
    /// that gives access take.
    Held(HeldSession<'t>),
    /// The session has ended, or the user signed in too long ago: ask them to sign in again.
    /// Nothing was written.
    SignInAgain,
}

/// What [`AccountStore::reverify`](super::AccountStore::reverify) decided.
#[derive(Debug)]
#[must_use]
pub enum ReverifyLock<'t> {
    /// The first factor still counts for this live session: the confirmation waits for the
    /// second-factor step in this transaction, which alone completes it into a
    /// [`Reverified`](super::Reverified).
    Pending(PendingSignIn<'t, stage::Account, InPlace>),
    /// The session has ended, the account may no longer sign in, the factor passed before its
    /// sessions were ended, or it is another account's: ask them to sign in. Nothing was written.
    SignInAgain,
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
    /// ([`AccountStore::hold_in`](super::AccountStore::hold_in)); without it, answer "already in
    /// use" and drop it.
    EmailTaken(TakenAddress<'t>),
}

/// A registration whose address a live account has, in the creating transaction, which claimed
/// its username: only [`AccountStore::create`](super::AccountStore::create) gives one.
/// [`AccountStore::hold_in`](super::AccountStore::hold_in) holds the name with it, so registering
/// the name again answers "username taken" as it would after a registration with a free address.
/// `Debug` hides the name and the address.
#[must_use = "the name is claimed until the transaction ends; hold it, or answer \"already in use\""]
pub struct TakenAddress<'t> {
    pub(super) auth: AuthTxn<'t, stage::Open, stage::NoAccount>,
    pub(super) username: String,
    pub(super) email: NormalizedEmail,
    pub(super) claimed_at: DateTime<Utc>,
}

impl<'t> TakenAddress<'t> {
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

/// Who administers an account: a signed-in administrator, or the server's own command line.
/// Whether the actor may make a change is the product's decision; the lock only proves who acts.
#[derive(Clone, Copy, Debug)]
pub enum Actor<'a> {
    /// A signed-in user, whose session is judged again under the lock.
    Session(&'a SessionProof),
    /// The command line on the server: access to the server's database is the authorization.
    Offline,
}

/// What [`AccountStore::lock_for_admin`](super::AccountStore::lock_for_admin) found.
#[derive(Debug)]
#[must_use]
pub enum AdminLock<'t> {
    /// Both accounts, locked.
    Held(AdminHeld<'t>),
    /// The actor's session has ended, or the actor may no longer sign in. Nothing was written.
    SignInAgain,
    /// No live account has the target id. Nothing was written.
    NotFound,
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
    pub(super) const fn new(target: Held<'t>, actor: Option<AccountId>) -> Self {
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

    /// The acting account, still locked; `None` for [`Actor::Offline`]. Read its profile (its
    /// role) by this id in the same transaction.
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
/// # use aster_forge_auth::{AuthTxn, accounts::{DeletedAccount, DeletedHeld}};
/// # fn forge<'t>(
///     auth: AuthTxn<'t, aster_forge_auth::stage::Account>,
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
