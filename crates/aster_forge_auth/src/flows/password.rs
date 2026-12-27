//! Changing your own password (47, 2026-12-10): [`AccountFlows::change_password`].

use std::time::Duration;

#[cfg(feature = "mfa")]
use aster_forge_db::transaction::with_transaction;
use aster_forge_db::transaction::{Attempt, with_transaction_retrying};
use aster_forge_utils::net::ClientAddress;

use super::activation::PasswordCheck;
use super::error::FlowError;
use super::execute::Executed;
use super::hooks::AccountHooks;
use super::{AccountFlows, Inner};

#[cfg(feature = "mfa")]
use crate::accounts::Held;
use crate::accounts::lifecycle::{self, Decision, Event, Live, State};
use crate::credentials::{NewPasswordError, NewPasswordHash, PasswordRejected};
#[cfg(feature = "mfa")]
use crate::mfa::SecondFactorBudget;
use crate::sessions::{IssuedSession, PasswordChangeProof, Recency, SessionLock, Sessions};
#[cfg(feature = "mfa")]
use crate::sign_in::{InPlaceCheck, ReverifyInput};
#[cfg(feature = "mfa")]
use crate::stage::Mfa;
use crate::stage::{NoAccount, Open};
use crate::tokens::TokenLifetimes;
use crate::{AuthConnection, AuthTxn};

/// The answer to [`AccountFlows::change_password`].
#[derive(Debug)]
#[must_use]
pub enum PasswordChange {
    /// The password is changed, every other session ended, and this session goes on at the new
    /// session version with this new pair (the old one no longer works): hand it to the client,
    /// a browser's cookies through `BrowserSessions::issue`, a Bearer client's in the body.
    Changed(IssuedSession),
    /// The current password is not the account's (counted by the sign-in backoff). Nothing was
    /// written.
    WrongPassword,
    /// The account's sign-in backoff refuses attempts until then, or (feature `mfa`) its
    /// second-factor budget does: nothing more was checked, and nothing was written.
    Backoff {
        /// How long to wait.
        retry_after: Duration,
    },
    /// The new password is the current one, as typed: the two inputs are compared before the
    /// current one is checked. Nothing was checked or written.
    SamePassword,
    /// The verifier's password policy refused the new password, checked before the current
    /// password is: nothing was hashed, recorded or written.
    PasswordRejected(PasswordRejected),
    /// The session ended, the account may no longer sign in, its password or sessions changed
    /// meanwhile, or (an account without a password) the sign-in is not recent: sign in again.
    /// Nothing was written. With a current password a sign-in that is not recent is not refused:
    /// the current password (and the second factor, if the account has one) proves who asks. For
    /// a first password, [`AccountFlows::reverify_methods`](super::AccountFlows::reverify_methods)
    /// says whether the account can confirm in place or must sign in again through its external
    /// provider.
    SignInAgain,
    /// The account has a password and the request gave none to check: nothing was checked or
    /// written. Send the current password.
    CurrentPasswordRequired,
    /// The account has an active TOTP and the request gave no second factor, or one that
    /// confirms nothing alone (feature `mfa`): show the code field and ask again with the code
    /// (or a passkey with user verification). The password was right; nothing was written and no
    /// attempt was spent.
    #[cfg(feature = "mfa")]
    SecondFactorNeeded,
    /// The second factor was wrong, malformed or already used (a code's 30-second step is spent
    /// once accepted, so the code just typed to sign in is refused until the next one), or the
    /// passkey another account's or of an older session version (feature `mfa`): one answer for
    /// all. A code took its attempt of the second-factor budget, a passkey none; nothing was
    /// written.
    #[cfg(feature = "mfa")]
    WrongSecondFactor,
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
            Self::CurrentPasswordRequired => "current_password_required",
            #[cfg(feature = "mfa")]
            Self::SecondFactorNeeded => "second_factor_needed",
            #[cfg(feature = "mfa")]
            Self::WrongSecondFactor => "wrong_second_factor",
        }
    }
}

/// What a user asks for when changing their own password: the session they ask in, the current
/// password, the new one, the client address (for the sign-in backoff), and (feature `mfa`) the
/// second factor of an account with TOTP. `Debug` hides the passwords and the code.
#[derive(Clone, Copy)]
pub struct PasswordChangeRequest<'a> {
    /// The live session's proof: a full session, or one restricted to a password change.
    pub proof: &'a PasswordChangeProof,
    /// The current password, as submitted; `None` sets the first password of an account that
    /// has none (the live session proves the request, and that sign-in must be recent). An
    /// account that has one answers [`PasswordChange::CurrentPasswordRequired`] without it.
    pub current: Option<&'a str>,
    /// The new password, as submitted; the password policy checks it.
    pub new: &'a str,
    /// The request's client address (`aster_forge_middleware::client_ip`), for the sign-in
    /// backoff.
    pub source: ClientAddress,
    /// The second factor (feature `mfa`), read only when the account has an active TOTP, and
    /// then required: a TOTP code ([`ReverifyInput::Totp`]) or a passkey with user verification
    /// ([`ReverifyInput::FirstFactor`]), as a confirmation in place (`AccountStore::reverify`)
    /// takes them; a password or a passkey with presence only answers
    /// [`PasswordChange::SecondFactorNeeded`], and there is no recovery code. `None` for an
    /// account without one.
    #[cfg(feature = "mfa")]
    pub second_factor: Option<ReverifyInput<'a>>,
    /// The attempt budget a TOTP code takes one attempt of first (feature `mfa`): the one the
    /// product's confirmations in place take, so the code's limits are theirs.
    #[cfg(feature = "mfa")]
    pub budget: &'a SecondFactorBudget,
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
    /// temporary password) uses it too, and goes on unrestricted. It also sets the first
    /// password of an account that has none (an account an external provider created, `None` in
    /// `current`): that account's live session proves the request instead of a current password,
    /// and its sign-in must be recent ([`Recency::Recent`]) — the same proof as adding a way into
    /// the account. Before any lock:
    ///
    /// 1. the new password differs from `current`, as typed ([`PasswordChange::SamePassword`]);
    /// 2. an account with a password checks `current` as its password through the product's
    ///    verifier with its backoff and one hash, as a sign-in would (`None` is
    ///    [`PasswordChange::CurrentPasswordRequired`], and a password given for an account that
    ///    has none is refused as wrong); an account without one needs no `current`
    ///    (`Some` is checked too, and refused: the account has no local password);
    /// 3. the new one is hashed by the verifier, within its password limit (the one new-password
    ///    path, shared with the reset and the temporary password).
    ///
    /// The change needs no recent sign-in (#861): it asks for what a confirmation in place
    /// (`AccountStore::reverify`) would, in the same request, so the user fills in one form. The
    /// live session counts as one factor; an account without a second factor proves the other
    /// with the current password, and an account with an active TOTP (feature `mfa`) also gives
    /// its second factor (`PasswordChangeRequest::second_factor`), checked in a transaction of
    /// its own under the account's lock before the change's (a code takes one attempt of the
    /// budget first, as a confirmation's does; `PasswordChange::SecondFactorNeeded` without it,
    /// `PasswordChange::WrongSecondFactor` for a wrong one). The change's transaction reads
    /// again whether the account has TOTP, so a TOTP enabled in between still asks for its code.
    /// A stolen session's wrong passwords are counted by the same backoff as a sign-in's, which
    /// anyone may try without a session. The change records no sign-in: every action that asks for
    /// a recent one still asks for a confirmation.
    ///
    /// Then one transaction under the account's lock (`lock_session` with `Recency::Any`, or
    /// `Recency::Recent` for an account without a password: the session is live and still at the
    /// version its proof names, else [`PasswordChange::SignInAgain`]: a change, a reset, a sign-out
    /// everywhere since the proof, or for the first password a sign-in older than the recent
    /// window refuses it), which carries out the lifecycle's
    /// [`Event::ChangeOwnPassword`]:
    ///
    /// - the password is set and no change is due;
    /// - the session version moves: every other session of both kinds ends, and every first
    ///   factor waiting for its second; this session is carried over to the new version with a
    ///   new pair ([`PasswordChange::Changed`]);
    /// - the outstanding reset links end (by purpose; an email change's link stays);
    /// - the "password changed" notice is queued
    ///   ([`FlowMail::PasswordChanged`](super::FlowMail::PasswordChanged)) and the change audited
    ///   ([`AccountEvent::PasswordChanged`](crate::accounts::lifecycle::AccountEvent::PasswordChanged);
    ///   the owner acted, so no administrator is named).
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
    mode: Mode,
    /// Whether the account's second factor was verified in its own transaction.
    #[cfg(feature = "mfa")]
    second_factor: SecondFactor,
}

/// What proves the request before the account's lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// The account had a password: its current password was verified before the lock.
    WithCurrent,
    /// The account has no password yet: the live session proves the request, and the sign-in
    /// must be recent (`Recency::Recent`).
    First,
}

/// Whether the change's own check verified the account's TOTP (#861).
#[cfg(feature = "mfa")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SecondFactor {
    /// A code was accepted, or a passkey with user verification given.
    Verified,
    /// Nothing was verified: none was given, or the account had no TOTP then.
    NotVerified,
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
        if request.current == Some(request.new) {
            return Ok(PasswordChange::SamePassword);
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
        if let Err(rejected) = self.credentials.password_policy().check(request.new) {
            return Ok(PasswordChange::PasswordRejected(rejected));
        }
        // The lock below refuses a session whose version moved since its proof: a change, a
        // reset or a sign-out everywhere between this check and the lock refuses the change.
        let mode = match (account.has_password(), request.current) {
            (true, None) => return Ok(PasswordChange::CurrentPasswordRequired),
            (false, None) => Mode::First,
            (_, Some(current)) => {
                match self.verify(&account, current, request.source).await? {
                    PasswordCheck::Verified(verified) if verified.id() == account.id() => {}
                    PasswordCheck::Verified(_) | PasswordCheck::Unparsable => {
                        return Ok(PasswordChange::SignInAgain);
                    }
                    PasswordCheck::Wrong => return Ok(PasswordChange::WrongPassword),
                    PasswordCheck::Backoff(retry_after) => {
                        return Ok(PasswordChange::Backoff { retry_after });
                    }
                }
                Mode::WithCurrent
            }
        };
        #[cfg(feature = "mfa")]
        let second_factor = match self.check_second_factor(&request, mode).await? {
            Ok(second_factor) => second_factor,
            Err(answer) => return Ok(answer),
        };
        let new = match self.credentials.hash_new_password(request.new).await {
            Ok(new) => new,
            Err(NewPasswordError::Rejected(rejected)) => {
                return Ok(PasswordChange::PasswordRejected(rejected));
            }
            Err(NewPasswordError::Work(error)) => return Err(error.into()),
        };
        // Between the check and the lock: a password set meanwhile (a first password and a
        // change racing, or an administrator's) is the account's at the lock.
        aster_forge_db::pause_point!("password_change.before_lock");
        let retry = self.policy().delivery_retry();
        let changed = with_transaction_retrying(
            &AuthConnection::new(self.db()),
            &retry,
            |Attempt { txn, .. }| {
                let checked = Checked {
                    proof: request.proof,
                    new: &new,
                    lifetimes,
                    mode,
                    #[cfg(feature = "mfa")]
                    second_factor,
                };
                Box::pin(self.change_in(txn, sessions, checked, context))
            },
            |error: &FlowError<H::Error>| error.is_retryable(|hook| self.hooks.is_retryable(hook)),
        )
        .await;
        // The notice committed, or may have: wake the outbox consumer.
        if matches!(&changed, Ok(PasswordChange::Changed(_)))
            || matches!(&changed, Err(FlowError::Database(error)) if error.kind() == aster_forge_db::DbErrorKind::OutcomeUnknown)
        {
            self.mail_wakeup.notify();
        }
        changed
    }

    /// The second factor of `request`'s account, in a transaction of its own under the account's
    /// lock (`lock_session` with the recency `mode` asks: `Recency::Any` with a current password,
    /// `Recency::Recent` for a first password; then the factor row's at the `Mfa` stage), before
    /// the change's, whose writes come at the account's stage. `Err` with the answer when it
    /// refuses. Without the product's MFA store or a second factor given, nothing is checked here:
    /// the change's transaction asks for one when the account has TOTP.
    ///
    /// This transaction commits a verified TOTP step and its budget attempt before `change_in`
    /// runs. When the change then answers [`PasswordChange::SignInAgain`] (the session ended, the
    /// version moved, or an administrator acted), nothing of the change is written, but the
    /// spent step and attempt stay spent: a residual self-inflicted cost (the owner's code for
    /// the current 30-second step no longer works), kept because the alternative is holding the
    /// step across two transactions (#861 shape, A07-M2).
    #[cfg(feature = "mfa")]
    async fn check_second_factor(
        &self,
        request: &PasswordChangeRequest<'_>,
        mode: Mode,
    ) -> Result<Result<SecondFactor, PasswordChange>, FlowError<H::Error>> {
        let (super::SecondFactors::Mfa(store), Some(input)) =
            (&self.second_factors, request.second_factor)
        else {
            return Ok(Ok(SecondFactor::NotVerified));
        };
        let recency = match mode {
            Mode::WithCurrent => Recency::Any,
            Mode::First => Recency::Recent,
        };
        // Not retried: a retry would take a code's attempt of the budget again.
        let checked = with_transaction(&AuthConnection::new(self.db()), async |auth| {
            let SessionLock::Held(held) = self
                .accounts
                .lock_session(auth, request.proof, recency)
                .await?
            else {
                return Ok::<_, FlowError<H::Error>>(None);
            };
            let held: Held<'_, Mfa> = held.into_held().advance();
            Ok(Some(
                store
                    .check_in_place_in(held.auth(), held.account(), input, request.budget)
                    .await?,
            ))
        })
        .await?;
        Ok(match checked {
            None => Err(PasswordChange::SignInAgain),
            Some(InPlaceCheck::Verified) => Ok(SecondFactor::Verified),
            Some(InPlaceCheck::NoTotp) => Ok(SecondFactor::NotVerified),
            Some(InPlaceCheck::Needed) => Err(PasswordChange::SecondFactorNeeded),
            Some(InPlaceCheck::Rejected) => Err(PasswordChange::WrongSecondFactor),
            Some(InPlaceCheck::Limited { retry_after }) => {
                Err(PasswordChange::Backoff { retry_after })
            }
        })
    }

    /// The change's transaction: [`PasswordChange::Changed`], or `SignInAgain` /
    /// `CurrentPasswordRequired` / `SecondFactorNeeded` with nothing written.
    async fn change_in(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        sessions: &Sessions,
        checked: Checked<'_>,
        context: &H::Context,
    ) -> Result<PasswordChange, FlowError<H::Error>> {
        // `second_factor` (feature `mfa`) is read below as `checked.second_factor`.
        let Checked {
            proof,
            new,
            lifetimes,
            mode,
            ..
        } = checked;
        let recency = match mode {
            Mode::WithCurrent => Recency::Any,
            Mode::First => Recency::Recent,
        };
        let SessionLock::Held(held) = self.accounts.lock_session(auth, proof, recency).await?
        else {
            return Ok(PasswordChange::SignInAgain);
        };
        // Read again under the account's lock: the account has a password now, and the request
        // brought none to check for it.
        if mode == Mode::First && held.held().account().has_password() {
            return Ok(PasswordChange::CurrentPasswordRequired);
        }
        // Read again under the account's lock, which every write of a factor's secret takes: a
        // TOTP enabled since the second factor's check (or never checked) asks for its code.
        #[cfg(feature = "mfa")]
        if checked.second_factor == SecondFactor::NotVerified
            && matches!(self.second_factors, super::SecondFactors::Mfa(_))
            && crate::mfa::totp_active_in(
                &held.held().auth().transaction(),
                held.held().account().id(),
            )
            .await?
        {
            return Ok(PasswordChange::SecondFactorNeeded);
        }
        let state = State::Live(Live::of(held.held().account(), held.held().locked_at()));
        let mut event = Event::ChangeOwnPassword { password: new };
        let transition = match lifecycle::next(state, &mut event) {
            Decision::Next(transition) => transition,
            // `lock_session` found the session live, so the account may sign in: a refusal is the
            // lock's and the lifecycle's rules apart.
            Decision::Refused(_) | Decision::Need(_) => return Err(FlowError::LifecycleMismatch),
        };
        let (issued, executed) = self
            .execute_session_in(held, sessions, lifetimes, transition, context)
            .await?;
        match executed {
            Executed::Kept { .. } => {}
            Executed::Deleted(_) | Executed::Removed | Executed::Gone | Executed::LinkGone => {
                return Err(FlowError::LifecycleMismatch);
            }
        }
        Ok(PasswordChange::Changed(issued))
    }
}
