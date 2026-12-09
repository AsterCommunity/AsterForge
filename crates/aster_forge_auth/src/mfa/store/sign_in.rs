//! The second-factor step of a sign-in: [`MfaStore::second_factor_in`].

use std::time::Duration;

use super::{MfaStore, Result, SecondFactorOutcome, lock_factor};
use crate::account::stage::Mfa;
use crate::accounts::{Factors, NewSession, PendingSignIn, SignInPurpose};
use crate::mfa::SecondFactorBudget;
use aster_forge_db::lock::LockedOne;

/// What the user gave for the second factor at this sign-in.
#[derive(Clone, Copy)]
pub enum SecondFactorInput<'a> {
    /// Nothing yet: enough only for an account without a second factor.
    None,
    /// A TOTP code ([`MfaStore::verify_totp_in`]).
    Totp(&'a str),
    /// A recovery code ([`MfaStore::use_recovery_code_in`]).
    RecoveryCode(&'a str),
}

impl std::fmt::Debug for SecondFactorInput<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::None => "None",
            Self::Totp(_) => "Totp(..)",
            Self::RecoveryCode(_) => "RecoveryCode(..)",
        })
    }
}

/// What [`MfaStore::second_factor_in`] decided.
#[derive(Debug)]
#[must_use]
pub enum SignInDecision<'t, P: SignInPurpose = NewSession> {
    /// Completed: a [`SignedIn`](crate::accounts::SignedIn) to issue the session from, or a
    /// [`Reverified`](crate::accounts::Reverified) to move the session's sign-in time, in this
    /// transaction.
    Completed(P::Done<'t>),
    /// The account has a second factor and none was given (or the first factor was recorded for
    /// a second-factor step): ask for it. Nothing was written or spent.
    SecondFactorNeeded,
    /// The code was wrong, malformed, used, or there is no such factor ([`SecondFactorOutcome`]):
    /// one answer for all. The attempt counted; commit, so a spent attempt stays spent.
    Rejected,
    /// The account's attempt budget is spent: nothing was verified. Answer `429` with
    /// `Retry-After`.
    Limited {
        /// Time until the budget admits the next attempt.
        retry_after: Duration,
    },
}

impl<P: SignInPurpose> SignInDecision<'_, P> {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Completed(_) => "completed",
            Self::SecondFactorNeeded => "second_factor_needed",
            Self::Rejected => "rejected",
            Self::Limited { .. } => "limited",
        }
    }
}

impl MfaStore {
    /// The second-factor step of a sign-in, under the account's lock `pending` holds: the only way
    /// a first factor becomes a [`SignedIn`](crate::accounts::SignedIn) (or, confirming in place,
    /// a [`Reverified`](crate::accounts::Reverified)) in a product with second factors.
    ///
    /// | First factor | `input` | Decision |
    /// |---|---|---|
    /// | Passkey with user verification | any (not read) | signed in: the passkey counts as both factors |
    /// | Password, passkey with presence only | `None` | signed in when the account has no active TOTP, read under the factor row's lock; else [`SignInDecision::SecondFactorNeeded`] |
    /// | Recorded for a second-factor step ([`FirstFactor::from_mfa_flow`](crate::accounts::FirstFactor::from_mfa_flow)) | `None` | [`SignInDecision::SecondFactorNeeded`]: never signed in without a second factor |
    /// | Any of the last two | `Totp`, `RecoveryCode` | signed in when [`Self::verify_totp_in`] or [`Self::use_recovery_code_in`] accepts, with one attempt of `budget` taken first |
    ///
    /// Forge's guarantee covers TOTP and recovery codes. A passkey is the product's word (Forge
    /// does not verify `WebAuthn` assertions, #529); an instance that requires an email code at
    /// sign-in enforces that itself until Forge has email codes.
    ///
    /// # Errors
    ///
    /// As [`Self::verify_totp_in`] and [`Self::use_recovery_code_in`]; [`super::MfaStoreError::Database`]
    /// for the factor row's lock. Return the error from the callback so the transaction rolls back.
    pub async fn second_factor_in<'t, P: SignInPurpose>(
        &self,
        pending: PendingSignIn<'t, Mfa, P>,
        input: SecondFactorInput<'_>,
        budget: &SecondFactorBudget,
    ) -> Result<SignInDecision<'t, P>> {
        let auth = pending.step_auth();
        let checked = match (pending.factors(), input) {
            (Factors::Both, _) => SecondFactorOutcome::Accepted,
            (Factors::FirstOnly | Factors::AwaitsSecond, SecondFactorInput::Totp(code)) => {
                self.verify_totp_in(auth, budget, code).await?
            }
            (Factors::FirstOnly | Factors::AwaitsSecond, SecondFactorInput::RecoveryCode(code)) => {
                self.use_recovery_code_in(auth, budget, code).await?
            }
            (Factors::FirstOnly, SecondFactorInput::None) => {
                let db = &auth.transaction();
                let has_totp = match lock_factor(db, auth.account()).await? {
                    LockedOne::Found(row) => row.into_row().secret_envelope.is_some(),
                    LockedOne::Absent => false,
                };
                if has_totp {
                    return Ok(decided(SignInDecision::SecondFactorNeeded));
                }
                SecondFactorOutcome::Accepted
            }
            (Factors::AwaitsSecond, SecondFactorInput::None) => {
                return Ok(decided(SignInDecision::SecondFactorNeeded));
            }
        };
        Ok(decided(match checked {
            SecondFactorOutcome::Accepted => SignInDecision::Completed(pending.complete()),
            SecondFactorOutcome::Rejected => SignInDecision::Rejected,
            SecondFactorOutcome::Limited { retry_after } => SignInDecision::Limited { retry_after },
        }))
    }
}

/// Logs the decision at DEBUG, never the code.
fn decided<P: SignInPurpose>(decision: SignInDecision<'_, P>) -> SignInDecision<'_, P> {
    aster_forge_logging::debug!(decision = decision.as_str(), "second-factor step decided");
    decision
}
