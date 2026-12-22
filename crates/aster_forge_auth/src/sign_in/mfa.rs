//! The second-factor step of a sign-in: [`MfaStore::second_factor_in`].

use std::future::Future;
use std::time::Duration;

use super::email_codes::Offered;
use super::purpose::Plan;
use super::{
    EmailCodes, NewSession, PendingSignIn, ReverifyInput, SecondFactorInput, SignInPurpose,
};
use crate::accounts::Account;
use crate::mfa::{MfaStore, Result, SecondFactorBudget, SecondFactorOutcome, lock_factor};
use crate::stage::Mfa;
use crate::{AuthTxn, Precedes};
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
    /// For a continued sign-in, the clearing of its cookie: put it on the response.
    SignInAgain(P::Ended),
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
            Self::SignInAgain(_) => "sign_in_again",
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
    /// **Email codes** (`email_codes`, which only `AccountFlows::email_codes_in` makes, from the
    /// product's own answer): when offered, they are a second factor of the account. A new session or a continued sign-in without TOTP then needs a code too (`None`
    /// asks for it instead of completing, and a continued sign-in does not start over), and
    /// [`SecondFactorInput::EmailCode`] passes when it is the live code mailed to the account's
    /// current address, with one attempt of `budget` taken first and one of the code's own spent
    /// on a wrong one. An accepted code proves an assumed address (it reached that mailbox); a
    /// code mailed to an address the account no longer has is refused. Not offered, an email code
    /// is rejected after taking its attempt, as a TOTP code is without TOTP.
    ///
    /// Forge's guarantee covers TOTP, recovery codes and email codes. A passkey is the product's
    /// word (Forge does not verify `WebAuthn` assertions, #529).
    ///
    /// # Errors
    ///
    /// [`MfaStoreError::Budget`](crate::mfa::MfaStoreError::Budget) when the budget gave no
    /// decision (nothing verified), [`MfaStoreError::SecretUnreadable`](crate::mfa::MfaStoreError::SecretUnreadable),
    /// [`MfaStoreError::Clock`](crate::mfa::MfaStoreError::Clock) and
    /// [`MfaStoreError::Database`](crate::mfa::MfaStoreError::Database) (the factor row's lock
    /// included). Return the error from the callback so the transaction rolls back.
    pub fn second_factor_in<'t, S: Precedes<Mfa>, P: SignInPurpose>(
        &self,
        pending: PendingSignIn<'t, S, P>,
        input: P::Input<'_>,
        budget: &SecondFactorBudget,
        email_codes: &EmailCodes<'_>,
    ) -> impl Future<Output = Result<SignInDecision<'t, P>>> {
        // Forge moves to its own stage: the product passes the sign-in as it holds it.
        // Moving before the future is built keeps one copy of it in the future; an
        // `async fn` would keep both, and this future nests in every sign-in handler.
        let mut pending = pending.advance::<Mfa>();
        async move {
            // Bound to this sign-in, offered or not: another's answer is a product bug, not "none".
            let email_codes = email_codes
                .for_sign_in(pending.account().id(), pending.id())
                .map_err(crate::mfa::MfaStoreError::EmailCode)?;
            let mailed = email_codes.is_some() && PendingSignIn::<'t, Mfa, P>::takes_email_codes();
            let checked = match pending.plan(input) {
                Plan::Accept => SecondFactorOutcome::Accepted,
                Plan::Totp(code) => {
                    self.verify_totp_in(pending.step_auth(), budget, code)
                        .await?
                }
                Plan::RecoveryCode(code) => {
                    self.use_recovery_code_in(pending.step_auth(), budget, code)
                        .await?
                }
                Plan::EmailCode(code) => {
                    check_email_code(&mut pending, budget, email_codes, code).await?
                }
                Plan::UnlessTotp => {
                    if mailed || has_totp(pending.step_auth()).await? {
                        return needed(pending).await;
                    }
                    SecondFactorOutcome::Accepted
                }
                Plan::Pending(input) => {
                    if !mailed && !has_totp(pending.step_auth()).await? {
                        let ended = pending
                            .abandon()
                            .await
                            .map_err(crate::mfa::MfaStoreError::Database)?;
                        return Ok(decided(SignInDecision::SignInAgain(ended)));
                    }
                    match input {
                        SecondFactorInput::None => return needed(pending).await,
                        SecondFactorInput::Totp(code) => {
                            self.verify_totp_in(pending.step_auth(), budget, code)
                                .await?
                        }
                        SecondFactorInput::RecoveryCode(code) => {
                            self.use_recovery_code_in(pending.step_auth(), budget, code)
                                .await?
                        }
                        SecondFactorInput::EmailCode(code) => {
                            check_email_code(&mut pending, budget, email_codes, code).await?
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
                SecondFactorOutcome::Limited { retry_after } => {
                    SignInDecision::Limited { retry_after }
                }
            }))
        }
    }
}

/// What the second factor given with a password change showed (#861,
/// [`MfaStore::check_in_place_in`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InPlaceCheck {
    /// The account has no active TOTP: nothing was checked, the password is enough.
    NoTotp,
    /// A TOTP code was accepted, or a passkey with user verification given.
    Verified,
    /// The account has active TOTP and what was given confirms nothing alone (a password, a
    /// passkey with presence only): ask for the code. Nothing was spent.
    Needed,
    /// The code was wrong, malformed or used (its attempt counted), or the passkey another
    /// account's or of an older session version (no attempt taken).
    Rejected,
    /// The account's attempt budget is spent: nothing was verified.
    Limited {
        /// Time until the budget admits the next attempt.
        retry_after: Duration,
    },
}

impl MfaStore {
    /// The second factor `input` of `account`, whose lock `auth` holds at the `Mfa` stage, judged
    /// as a confirmation in place judges it ([`ReverifyInput`]) for an account with active TOTP,
    /// read under the factor row's lock: a code alone (one attempt of `budget` first) or a passkey
    /// with user verification; never a recovery code. Without active TOTP nothing is checked.
    /// Nothing completes or is written here but the accepted code's step.
    pub(crate) async fn check_in_place_in(
        &self,
        auth: &AuthTxn<'_, Mfa>,
        account: &Account,
        input: ReverifyInput<'_>,
        budget: &SecondFactorBudget,
    ) -> Result<InPlaceCheck> {
        if !has_totp(auth).await? {
            return Ok(InPlaceCheck::NoTotp);
        }
        let checked = match super::in_place_plan(account, input) {
            Plan::Accept => SecondFactorOutcome::Accepted,
            Plan::UnlessTotp => return Ok(InPlaceCheck::Needed),
            Plan::Totp(code) => self.verify_totp_in(auth, budget, code).await?,
            Plan::Refuse | Plan::RecoveryCode(_) | Plan::EmailCode(_) | Plan::Pending(_) => {
                SecondFactorOutcome::Rejected
            }
        };
        Ok(match checked {
            SecondFactorOutcome::Accepted => InPlaceCheck::Verified,
            SecondFactorOutcome::Rejected => InPlaceCheck::Rejected,
            SecondFactorOutcome::Limited { retry_after } => InPlaceCheck::Limited { retry_after },
        })
    }
}

/// Checks an email code for the sign-in's account: one attempt of `budget` first, then the live
/// code of [`EMAIL_CODE`](crate::flows::EMAIL_CODE) (a wrong one spends one of its attempts: the
/// caller commits). Accepted only when it was mailed for this pending sign-in, to the account's
/// current address, which it then proves if it was assumed ([`Event::ProveByEmailCode`]: the
/// proof, then its audit, which `email_codes_in` composed; both at this stage, there is no
/// executor here, so its check, `Effects::stay_at_stage`, is made first). Without email codes
/// offered, or for
/// a new session (no code was mailed for a sign-in that has no pending row yet), rejected after
/// the attempt.
///
/// The code is consumed (a conditional update writing `ConsumedAt`) before its target and
/// binding are checked against this pending sign-in: the token row carries one code per account
/// and purpose, so with two pending sign-ins at once another request can consume a code that
/// was mailed for this one and then fail the binding check; both retry after a resend. The code
/// only reaches the account owner, so this is a residual availability edge, not a security hole
/// (O41, A07-N3).
async fn check_email_code<P: SignInPurpose>(
    pending: &mut PendingSignIn<'_, Mfa, P>,
    budget: &SecondFactorBudget,
    email_codes: Option<&Offered<'_>>,
    code: &str,
) -> Result<SecondFactorOutcome> {
    use super::ProofAudit;
    use crate::accounts::AddressWrite;
    use crate::accounts::lifecycle::{self, AccountEvent, Decision, Event, Live, Reason, State};
    use crate::mfa::{EmailCodeError, MfaStoreError};
    use crate::verification::{CodeVerdict, VerificationSubject};
    use aster_forge_audit::AuditLogCreateOutcome;

    let account = pending.held.account().id();
    if let Some(limited) = crate::mfa::admit(budget, account).await? {
        return Ok(limited);
    }
    let (Some(offered), Some(row)) = (
        email_codes,
        super::purpose::Complete::pending_row(&pending.purpose),
    ) else {
        return Ok(SecondFactorOutcome::Rejected);
    };
    let subject = VerificationSubject::account_of(pending.held.auth())?;
    let verdict = offered
        .tokens
        .consume_account_code_in(
            pending.held.auth(),
            &crate::flows::EMAIL_CODE,
            &subject,
            code,
        )
        .await?;
    let CodeVerdict::Accepted(record) = verdict else {
        return Ok(SecondFactorOutcome::Rejected);
    };
    let mailed_for_this = record.target().is_some_and(|target| {
        target.value() == pending.held.account().email() && target.binding() == Some(row)
    });
    if !mailed_for_this {
        return Ok(SecondFactorOutcome::Rejected);
    }
    let held = &mut pending.held;
    let state = State::Live(Live::of(held.account(), held.locked_at()));
    let transition = match lifecycle::next(state, &mut Event::ProveByEmailCode) {
        Decision::Next(transition) => transition,
        Decision::Refused(refusal) if refusal.reason == Reason::NothingToDo => {
            return Ok(SecondFactorOutcome::Accepted);
        }
        Decision::Refused(_) | Decision::Need(_) => {
            return Err(MfaStoreError::EmailCode(EmailCodeError::LifecycleMismatch));
        }
    };
    let effects = &transition.effects;
    if !effects.stay_at_stage() || !effects.hooks.is_empty() {
        return Err(MfaStoreError::EmailCode(EmailCodeError::LifecycleMismatch));
    }
    for write in &effects.writes {
        // A proof writes no address, so no other account can hold one: `Taken` is a Forge bug.
        if offered.accounts.write_in(held, write).await? == AddressWrite::Taken {
            return Err(MfaStoreError::EmailCode(EmailCodeError::LifecycleMismatch));
        }
    }
    if transition.state != State::Live(Live::of(held.account(), held.locked_at())) {
        return Err(MfaStoreError::EmailCode(EmailCodeError::LifecycleMismatch));
    }
    // The proof's audit was composed when the codes were offered, for that one event (none when
    // the product audits no such entry).
    let proof = match (effects.audits.as_slice(), &offered.proof) {
        ([], _) => None,
        ([audit], ProofAudit::Entry(row))
            if audit.event == AccountEvent::ProvenByEmailCode && audit.notice.is_none() =>
        {
            Some(row.clone())
        }
        ([audit], ProofAudit::NotAudited)
            if audit.event == AccountEvent::ProvenByEmailCode && audit.notice.is_none() =>
        {
            None
        }
        // A proof the offer composed no entry for, or another audit: the rules apart.
        _ => return Err(MfaStoreError::EmailCode(EmailCodeError::LifecycleMismatch)),
    };
    if let Some(row) = proof
        && let AuditLogCreateOutcome::AlreadyPresent(_) = offered
            .audit
            .create_in(&held.auth().transaction(), row)
            .await?
    {
        return Err(MfaStoreError::EmailCode(EmailCodeError::KeyTaken));
    }
    Ok(SecondFactorOutcome::Accepted)
}

/// Whether the account has an active TOTP, read under the factor row's lock.
async fn has_totp(auth: &AuthTxn<'_, Mfa>) -> Result<bool> {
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
