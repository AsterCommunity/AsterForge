//! A password login's admission for Forge's accounts ([`LoginStore`] for [`AccountStore`]), and
//! the sign-in rule it shares with the locked sign-in.

use std::future::Future;

use super::lifecycle::{self, Decision, Effects, Event, Live, Reason, SessionOrigin, State};
use super::{AccountStore, AccountStoreError, LoginAccount, Result, rows};
use crate::credentials::{LoginStore, PasswordHash};

/// The sign-in rule, on an account's state however it was read: under the lock
/// (`AccountStore::lock_first_factor`), or before it by a password login's admission
/// ([`LoginStore::refusal`]). The lifecycle's [`Event::SignIn`].
///
/// # Errors
///
/// [`AccountStoreError::LifecycleMismatch`] when the lifecycle asks for a fact or writes
/// something: a sign-in asks for none and writes nothing before its second factor.
pub(crate) fn sign_in_refusal(live: Live, origin: SessionOrigin) -> Result<Option<Reason>> {
    let mut event = Event::SignIn { origin };
    match lifecycle::next(State::Live(live), &mut event) {
        Decision::Next(transition) if transition.effects == Effects::default() => Ok(None),
        Decision::Refused(refusal) if refusal.audits.is_empty() => Ok(Some(refusal.reason)),
        Decision::Next(_) | Decision::Refused(_) | Decision::Need(_) => {
            Err(AccountStoreError::LifecycleMismatch)
        }
    }
}

/// Forge's accounts admit a password login by the locked sign-in's own rule
/// (`AccountStore::lock_first_factor`), read without the lock: an account whose access review a
/// reset made due (`Reason::AccessReviewInProgress`) is refused before any hash. An account that
/// may not sign in never reaches it (`AccountStore::find_login_in` leaves it out, as an unknown
/// name); the rule would refuse it too (`Reason::MayNotSignIn`). The lock decides again.
impl LoginStore<LoginAccount> for AccountStore {
    type Refusal = Reason;
    type Error = AccountStoreError;

    /// Decided at once on the account as read: no statement.
    fn refusal(
        &self,
        login: &LoginAccount,
    ) -> impl Future<Output = Result<Option<Reason>>> + Send {
        std::future::ready(
            self.live_unlocked(&login.account)
                .and_then(|live| sign_in_refusal(live, SessionOrigin::SignIn)),
        )
    }

    /// One statement outside any transaction, while the hash is the one `login` was read with;
    /// sessions stay. Nothing for an account without a password, or one deleted meanwhile.
    async fn replace_hash(&self, login: &LoginAccount, new: &PasswordHash) -> Result<()> {
        if let Some(old) = &login.password_hash {
            rows::replace_hash(self.connection(), login.account.id(), old, new).await?;
        }
        Ok(())
    }
}
