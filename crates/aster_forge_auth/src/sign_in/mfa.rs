//! The second-factor step of a sign-in: [`MfaStore::second_factor_in`].

use std::time::Duration;

use super::purpose::Plan;
use super::{NewSession, PendingSignIn, SecondFactorInput, SignInPurpose};
use crate::mfa::{MfaStore, Result, SecondFactorBudget, SecondFactorOutcome, lock_factor};
use crate::stage::Mfa;
use aster_forge_db::lock::LockedOne;

/// What [`MfaStore::second_factor_in`] decided.
#[derive(Debug)]
#[must_use]
pub enum SignInDecision<'t, P: SignInPurpose = NewSession> {
    /// Completed: a [`SignedIn`](crate::sign_in::SignedIn) to issue the session from, or a
    /// [`Reverified`](crate::sign_in::Reverified) to move the session's sign-in time, in this
    /// transaction.
    Completed(P::Done<'t>),
    /// The account has a second factor and none was given: ask for it. For a new sign-in the
    /// [`PendingToken`](crate::sessions::PendingToken) of the pending row just started, which
    /// the client brings back with the code
    /// ([`Sessions::find_pending`](crate::sessions::Sessions::find_pending), then
    /// [`AccountStore::continue_sign_in`](crate::accounts::AccountStore::continue_sign_in));
    /// `()` for a continued sign-in or a confirmation in place. Nothing was spent.
    SecondFactorNeeded(P::Needed),
    /// The code was wrong, malformed, used, or there is no such factor ([`SecondFactorOutcome`]):
    /// one answer for all. The attempt counted; commit, so a spent attempt stays spent.
    Rejected,
    /// The account's attempt budget is spent: nothing was verified. Answer `429` with
    /// `Retry-After`.
    Limited {
        /// Time until the budget admits the next attempt.
        retry_after: Duration,
    },
    /// A continued sign-in waited for the account's TOTP, which is gone: start a new sign-in,
    /// which needs no code now. No attempt was spent; the pending row was deleted, so commit.
    SignInAgain,
}

impl<P: SignInPurpose> SignInDecision<'_, P> {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Completed(_) => "completed",
            Self::SecondFactorNeeded(_) => "second_factor_needed",
            Self::Rejected => "rejected",
            Self::Limited { .. } => "limited",
            Self::SignInAgain => "sign_in_again",
        }
    }
}

impl MfaStore {
    /// The second-factor step of a sign-in, under the account's lock `pending` holds: the only way
    /// a first factor becomes a [`SignedIn`](crate::sign_in::SignedIn) (or, confirming in place,
    /// a [`Reverified`](crate::sign_in::Reverified)) in a product with second factors.
    ///
    /// For a new session ([`NewSession`], with a
    /// [`SecondFactorInput`](crate::sign_in::SecondFactorInput)):
    ///
    /// | First factor | `input` | Decision |
    /// |---|---|---|
    /// | Passkey with user verification | any (not read) | completed: the passkey counts as both factors |
    /// | Password, passkey with presence only | `None` | completed when the account has no active TOTP, read under the factor row's lock; else [`SignInDecision::SecondFactorNeeded`] with a new pending sign-in's token (at most [`PENDING_SIGN_INS_KEPT`](crate::sessions::PENDING_SIGN_INS_KEPT) per account) |
    /// | Password, passkey with presence only | `Totp`, `RecoveryCode` | completed when the code is accepted (a TOTP step not spent yet, or an unused recovery code), with one attempt of `budget` taken first |
    ///
    /// For a sign-in continued from its pending row ([`Continued`](crate::sign_in::Continued)),
    /// only a code completes, as above, and completing deletes the row; `None` is
    /// [`SignInDecision::SecondFactorNeeded`]. When the account's TOTP is gone by then, it is
    /// [`SignInDecision::SignInAgain`], with no attempt taken.
    ///
    /// Confirming in place ([`InPlace`](crate::sign_in::InPlace), with a
    /// [`ReverifyInput`](crate::sign_in::ReverifyInput)), the live session is one factor: an
    /// account with TOTP confirms with a code alone or a passkey with user verification, never
    /// with a password alone ([`SignInDecision::SecondFactorNeeded`]) or a recovery code; one
    /// without confirms with a password or a passkey, never with a code.
    ///
    /// Forge's guarantee covers TOTP and recovery codes. A passkey is the product's word (Forge
    /// does not verify `WebAuthn` assertions, #529); an instance that requires an email code at
    /// sign-in enforces that itself until Forge has email codes.
    ///
    /// # Errors
    ///
    /// [`MfaStoreError::Budget`](crate::mfa::MfaStoreError::Budget) when the budget gave no
    /// decision (nothing verified), [`MfaStoreError::SecretUnreadable`](crate::mfa::MfaStoreError::SecretUnreadable),
    /// [`MfaStoreError::Clock`](crate::mfa::MfaStoreError::Clock) and
    /// [`MfaStoreError::Database`](crate::mfa::MfaStoreError::Database) (the factor row's lock
    /// included). Return the error from the callback so the transaction rolls back.
    pub async fn second_factor_in<'t, P: SignInPurpose>(
        &self,
        pending: PendingSignIn<'t, Mfa, P>,
        input: P::Input<'_>,
        budget: &SecondFactorBudget,
    ) -> Result<SignInDecision<'t, P>> {
        let auth = pending.step_auth();
        let checked = match pending.plan(input) {
            Plan::Accept => SecondFactorOutcome::Accepted,
            Plan::Totp(code) => self.verify_totp_in(auth, budget, code).await?,
            Plan::RecoveryCode(code) => self.use_recovery_code_in(auth, budget, code).await?,
            Plan::UnlessTotp => {
                if has_totp(auth).await? {
                    return needed(pending).await;
                }
                SecondFactorOutcome::Accepted
            }
            Plan::Pending(input) => {
                if !has_totp(auth).await? {
                    pending
                        .abandon()
                        .await
                        .map_err(crate::mfa::MfaStoreError::Database)?;
                    return Ok(decided(SignInDecision::SignInAgain));
                }
                match input {
                    SecondFactorInput::None => return needed(pending).await,
                    SecondFactorInput::Totp(code) => {
                        self.verify_totp_in(auth, budget, code).await?
                    }
                    SecondFactorInput::RecoveryCode(code) => {
                        self.use_recovery_code_in(auth, budget, code).await?
                    }
                }
            }
            Plan::Refuse => SecondFactorOutcome::Rejected,
        };
        Ok(decided(match checked {
            SecondFactorOutcome::Accepted => SignInDecision::Completed(
                pending
                    .complete()
                    .await
                    .map_err(crate::mfa::MfaStoreError::Database)?,
            ),
            SecondFactorOutcome::Rejected => SignInDecision::Rejected,
            SecondFactorOutcome::Limited { retry_after } => SignInDecision::Limited { retry_after },
        }))
    }
}

/// Whether the account has an active TOTP, read under the factor row's lock.
async fn has_totp(auth: &crate::AuthTxn<'_, Mfa>) -> Result<bool> {
    Ok(
        match lock_factor(&auth.transaction(), auth.account()).await? {
            LockedOne::Found(row) => row.into_row().secret_envelope.is_some(),
            LockedOne::Absent => false,
        },
    )
}

/// Asks for the code: a new sign-in starts its pending row.
async fn needed<P: SignInPurpose>(
    pending: PendingSignIn<'_, Mfa, P>,
) -> Result<SignInDecision<'_, P>> {
    let needed = pending
        .needed()
        .await
        .map_err(crate::mfa::MfaStoreError::Database)?;
    Ok(decided(SignInDecision::SecondFactorNeeded(needed)))
}

/// Logs the decision at DEBUG, never the code.
fn decided<P: SignInPurpose>(decision: SignInDecision<'_, P>) -> SignInDecision<'_, P> {
    aster_forge_logging::debug!(decision = decision.as_str(), "second-factor step decided");
    decision
}
