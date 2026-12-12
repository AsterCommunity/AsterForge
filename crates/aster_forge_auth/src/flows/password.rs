//! Changing your own password (47, 2026-12-10): [`AccountFlows::change_password`].

use crate::accounts::lifecycle::AccountEvent;
use std::time::Duration;

use aster_forge_db::transaction::{Attempt, with_transaction_retrying};
use aster_forge_utils::net::ClientAddress;

use super::activation::PasswordCheck;
use super::deliver::fresh_key;
use super::error::FlowError;
use super::hooks::{AccountHooks, AuditedAccount, FlowAudit, FlowMail, NoticeMail};
use super::policy::PASSWORD_RESET;
use super::{AccountFlows, Inner};
use aster_forge_validation::identity::password::{PasswordPolicy, PasswordRejected};

use crate::credentials::{NewPasswordError, NewPasswordHash};
use crate::sessions::{IssuedSession, PasswordChangeProof, Recency, SessionLock, Sessions};
use crate::stage::{NoAccount, Open, Token};
use crate::tokens::TokenLifetimes;
use crate::verification::VerificationSubject;
use crate::{AuthConnection, AuthTxn};

/// The answer to [`AccountFlows::change_password`].
#[derive(Debug)]
#[must_use]
pub enum PasswordChange {
    /// The password is changed, every other session ended, and this session goes on at the new
    /// session version with this new pair (the old one no longer works): hand it to the client.
    Changed(IssuedSession),
    /// The current password is not the account's (counted by the sign-in backoff). Nothing was
    /// written.
    WrongPassword,
    /// The account's sign-in backoff refuses attempts until then. Nothing was checked.
    Backoff {
        /// How long to wait.
        retry_after: Duration,
    },
    /// The new password is the current one, as typed: the two inputs are compared before the
    /// current one is checked. Nothing was checked or written.
    SamePassword,
    /// The new password is outside the password policy (`PasswordPolicy::default()`), checked
    /// before the current password is: nothing was hashed, recorded or written.
    PasswordRejected(PasswordRejected),
    /// The session ended, the account may no longer sign in, its password or sessions changed
    /// meanwhile, or the sign-in is not recent: confirm who you are
    /// (`AccountStore::reverify`) or sign in again, then change it. Nothing was written.
    SignInAgain,
}

impl PasswordChange {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Changed(_) => "changed",
            Self::WrongPassword => "wrong_password",
            Self::Backoff { .. } => "backoff",
            Self::SamePassword => "same_password",
            Self::PasswordRejected(_) => "password_rejected",
            Self::SignInAgain => "sign_in_again",
        }
    }
}

/// What a user asks for when changing their own password: the session they ask in, the current
/// password, the new one, and the client address (for the sign-in backoff). `Debug` hides the
/// passwords.
#[derive(Clone, Copy)]
pub struct PasswordChangeRequest<'a> {
    /// The live session's proof: a full session, or one restricted to a password change.
    pub proof: &'a PasswordChangeProof,
    /// The current password, as submitted.
    pub current: &'a str,
    /// The new password, as submitted; the password policy checks it.
    pub new: &'a str,
    /// The request's client address (`aster_forge_middleware::client_ip`), for the sign-in
    /// backoff.
    pub source: ClientAddress,
}

impl std::fmt::Debug for PasswordChangeRequest<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PasswordChangeRequest")
            .field("account", &self.proof.account())
            .finish_non_exhaustive()
    }
}

impl<H: AccountHooks> AccountFlows<H> {
    /// A signed-in user changes their own password (47, 2026-12-10), the one entry; a session
    /// restricted to a password change (after an administrator's "require a change" or a
    /// temporary password) uses it too, and goes on unrestricted. Before any lock:
    ///
    /// 1. the new password differs from `current`, as typed ([`PasswordChange::SamePassword`]);
    /// 2. the session's sign-in is recent, read without a lock ([`PasswordChange::SignInAgain`]):
    ///    a stale or stolen session spends none of the owner's sign-in backoff and no hash;
    /// 3. `current` is the account's password, checked by the product's verifier with its backoff
    ///    and one hash, as a sign-in would;
    /// 4. the new one is hashed by the verifier, within its password limit (the one new-password
    ///    path, shared with the reset and the temporary password).
    ///
    /// Then one transaction under the account's lock (`lock_session` with `Recency::Recent`: the
    /// session is live, still at the version its proof names, and its sign-in recent, else
    /// [`PasswordChange::SignInAgain`]: a change, a reset or a sign-out everywhere since the
    /// proof refuses it):
    ///
    /// - the password is set and no change is due;
    /// - the session version moves: every other session of both kinds ends, and every first
    ///   factor waiting for its second; this session is carried over to the new version with a
    ///   new pair ([`PasswordChange::Changed`]);
    /// - the outstanding reset links end (by purpose; an email change's link stays);
    /// - the "password changed" notice is queued ([`FlowMail::PasswordChanged`]) and the change
    ///   audited ([`AccountEvent::PasswordChanged`]; the owner acted, so no administrator is
    ///   named).
    ///
    /// Second factors and passkeys stay. After the commit the outbox consumer is woken.
    ///
    /// # Errors
    ///
    /// A store's, the password work's or a hook's error, and `DbError::PastDeadline` past the
    /// policy's delivery deadline. Nothing was written, unless the error says the commit's
    /// outcome is unknown (`DbErrorKind::OutcomeUnknown`).
    pub async fn change_password(
        &self,
        sessions: &Sessions,
        request: PasswordChangeRequest<'_>,
        lifetimes: TokenLifetimes,
        context: &H::Context,
    ) -> Result<PasswordChange, FlowError<H::Error>> {
        let answer = self
            .inner
            .change_password(sessions, request, lifetimes, context)
            .await?;
        aster_forge_logging::debug!(answer = answer.as_str(), "password change decided");
        Ok(answer)
    }
}

/// What the checks before the lock established, for the change's transaction.
#[derive(Clone, Copy)]
struct Checked<'a> {
    proof: &'a PasswordChangeProof,
    new: &'a NewPasswordHash,
    lifetimes: TokenLifetimes,
}

impl<H: AccountHooks> Inner<H> {
    async fn change_password(
        &self,
        sessions: &Sessions,
        request: PasswordChangeRequest<'_>,
        lifetimes: TokenLifetimes,
        context: &H::Context,
    ) -> Result<PasswordChange, FlowError<H::Error>> {
        // The plaintexts: the current one is checked only afterwards.
        if request.current == request.new {
            return Ok(PasswordChange::SamePassword);
        }
        // Before the password check: a stale or stolen session spends none of the owner's
        // sign-in backoff, and no hash. The lock judges it again.
        if !self
            .accounts
            .signed_in_recently_unlocked(self.db(), request.proof)
            .await?
        {
            return Ok(PasswordChange::SignInAgain);
        }
        let Some(account) = self
            .accounts
            .find_in(self.db(), request.proof.account())
            .await?
        else {
            return Ok(PasswordChange::SignInAgain);
        };
        // The cheap check before the current password's hash: a new password the policy refuses
        // costs no Argon2 and no backoff record.
        if let Err(rejected) = PasswordPolicy::default().check(request.new) {
            return Ok(PasswordChange::PasswordRejected(rejected));
        }
        // The lock below refuses a session whose version moved since its proof: a change, a
        // reset or a sign-out everywhere between this check and the lock refuses the change.
        match self
            .verify(&account, request.current, request.source)
            .await?
        {
            PasswordCheck::Verified(verified)
                if verified.account().account().id() == account.id() => {}
            PasswordCheck::Verified(_) | PasswordCheck::Unparsable => {
                return Ok(PasswordChange::SignInAgain);
            }
            PasswordCheck::Wrong => return Ok(PasswordChange::WrongPassword),
            PasswordCheck::Backoff(retry_after) => {
                return Ok(PasswordChange::Backoff { retry_after });
            }
        }
        let new = match self.credentials.hash_new_password(request.new).await {
            Ok(new) => new,
            Err(NewPasswordError::Rejected(rejected)) => {
                return Ok(PasswordChange::PasswordRejected(rejected));
            }
            Err(NewPasswordError::Work(error)) => return Err(error.into()),
        };
        let retry = self.policy().delivery_retry();
        let changed = with_transaction_retrying(
            &AuthConnection::new(self.db()),
            &retry,
            |Attempt { txn, .. }| {
                let checked = Checked {
                    proof: request.proof,
                    new: &new,
                    lifetimes,
                };
                Box::pin(self.change_in(txn, sessions, checked, context))
            },
            |error: &FlowError<H::Error>| error.is_retryable(|hook| self.hooks.is_retryable(hook)),
        )
        .await;
        // The notice committed, or may have: wake the outbox consumer.
        if matches!(&changed, Ok(Some(_)))
            || matches!(&changed, Err(FlowError::Database(error)) if error.kind() == aster_forge_db::DbErrorKind::OutcomeUnknown)
        {
            self.mail_wakeup.notify();
        }
        Ok(match changed? {
            Some(issued) => PasswordChange::Changed(issued),
            None => PasswordChange::SignInAgain,
        })
    }

    /// The change's transaction; `None` when the session no longer may change it (nothing
    /// written).
    async fn change_in(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        sessions: &Sessions,
        checked: Checked<'_>,
        context: &H::Context,
    ) -> Result<Option<IssuedSession>, FlowError<H::Error>> {
        let Checked {
            proof,
            new,
            lifetimes,
        } = checked;
        let SessionLock::Held(mut held) = self
            .accounts
            .lock_session(auth, proof, Recency::Recent)
            .await?
        else {
            return Ok(None);
        };
        self.accounts
            .change_own_password_in(held.held_mut(), new.hash())
            .await?;
        let issued = sessions.carry_over_in(&mut held, lifetimes).await?;
        let token = held.into_held().advance::<Token>();
        let subject = VerificationSubject::account_of(token.auth())?;
        self.tokens
            .revoke_in(token.auth(), &PASSWORD_RESET, &subject)
            .await?;
        let account = token.account().clone();
        let key = fresh_key(AccountEvent::PasswordChanged.as_str())?;
        let notice = NoticeMail {
            account: &account,
            key: &key,
        };
        self.queue_mail_in(token.auth(), &FlowMail::PasswordChanged(notice), context)
            .await?;
        self.audit_in(
            token.auth(),
            &FlowAudit {
                event: AccountEvent::PasswordChanged,
                account: AuditedAccount::Live(&account),
                // The owner acted: no administrator.
                actor: None,
                repeat: false,
                key: &key,
            },
            context,
        )
        .await?;
        Ok(Some(issued))
    }
}
