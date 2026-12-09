//! [`AccountStore::lock_for_admin`]: the target of an administrative change and the account acting
//! on it, locked in ascending id order, the actor's session judged under its lock.

use crate::accounts::{AccountStore, AdminHeld, Held, Result};
use crate::shared::stage::{NoAccount, Open};
use crate::shared::{AccountId, AuthTxn};

use super::lock::{is_recent, live_row};
use super::proof::sealed::Proven as _;
use super::{Recency, SessionProof};

/// Who administers an account: a signed-in administrator, or the server's own command line.
/// Whether the actor may make a change is the product's decision; the lock only proves who acts.
#[derive(Clone, Copy, Debug)]
pub enum Actor<'a> {
    /// A signed-in user, whose session is judged again under the lock.
    Session(&'a SessionProof),
    /// The command line on the server: access to the server's database is the authorization.
    Offline,
}

/// What [`AccountStore::lock_for_admin`](crate::accounts::AccountStore::lock_for_admin) found.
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

impl AccountStore {
    /// Locks the target of an administrative change and the account acting on it, in ascending id
    /// order (once when they are the same), as the first statements of the transaction, the
    /// product's earlier locks aside. The actor is judged under its lock: it is
    /// [`AdminLock::SignInAgain`] when [`Actor::Session`]'s sessions ended, the actor may no
    /// longer sign in, or its sign-in is not `recency` on the clock read after both locks
    /// ([`Actor::Offline`] has no sign-in and ignores it). A target that is not a live account is
    /// [`AdminLock::NotFound`]; a disabled one is held. Which changes ask for a recent sign-in is
    /// the caller's choice.
    ///
    /// On `MySQL` a lock on an id that does not exist takes a gap lock that holds back new
    /// accounts: end the transaction promptly on [`AdminLock::NotFound`].
    ///
    /// Every administrative write goes through the [`AdminHeld`] this returns; whether the actor
    /// may make the change is the product's decision, made on the rows it holds.
    ///
    /// # Errors
    ///
    /// As [`Self::lock`].
    pub async fn lock_for_admin<'t>(
        &self,
        auth: AuthTxn<'t, Open, NoAccount>,
        by: &Actor<'_>,
        target: AccountId,
        recency: Recency,
    ) -> Result<AdminLock<'t>> {
        let txn = auth.transaction();
        let session = match by {
            Actor::Session(proof) => Some(proof.proven()),
            Actor::Offline => None,
        };
        let (first, second) = match session.map(|session| session.account) {
            Some(actor) if actor < target => (actor, Some(target)),
            Some(actor) if actor > target => (target, Some(actor)),
            _ => (target, None),
        };
        let first_row = crate::accounts::rows::lock(&txn, &self.clock, first).await?;
        let second_row = match second {
            Some(id) => crate::accounts::rows::lock(&txn, &self.clock, id).await?,
            None => None,
        };
        let row_of = |id: AccountId| {
            if id == first {
                first_row.as_ref()
            } else {
                second_row.as_ref()
            }
        };
        // The clock after both locks: the later of the two readings.
        let Some(locked_at) = [first_row.as_ref(), second_row.as_ref()]
            .into_iter()
            .flatten()
            .map(|(_, read)| *read)
            .max()
        else {
            // Neither account is live: an actor's ended session answers first.
            return Ok(match session {
                Some(_) => AdminLock::SignInAgain,
                None => AdminLock::NotFound,
            });
        };
        let actor = match session {
            None => None,
            Some(session) => {
                let Some((actor, _)) = row_of(session.account) else {
                    return Ok(AdminLock::SignInAgain);
                };
                if actor.session_version() != session.session_version {
                    return Ok(AdminLock::SignInAgain);
                }
                // The actor's session row, after both account locks.
                let Some(row) = live_row(&txn, actor, locked_at, session).await? else {
                    return Ok(AdminLock::SignInAgain);
                };
                if recency == Recency::Recent && !is_recent(row.signed_in_at, locked_at) {
                    return Ok(AdminLock::SignInAgain);
                }
                Some(actor.id())
            }
        };
        let Some((account, _)) = row_of(target) else {
            return Ok(AdminLock::NotFound);
        };
        Ok(AdminLock::Held(AdminHeld::new(
            Held::new(auth.account_locked(target), account.clone(), locked_at),
            actor,
        )))
    }
}
