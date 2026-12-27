//! Finishing the access review a password reset made due (#689):
//! [`AccountFlows::finish_access_review`].

use aster_forge_db::transaction::{Attempt, with_transaction_retrying};

use super::error::FlowError;
use super::execute::Executed;
use super::hooks::AccountHooks;
use super::{AccountFlows, Inner};
use crate::accounts::lifecycle::{self, Decision, Event, Live, Reason, State};
use crate::sessions::{AccessReviewProof, IssuedSession, Recency, SessionLock, Sessions};
use crate::stage::{NoAccount, Open};
use crate::tokens::TokenLifetimes;
use crate::{AuthConnection, AuthTxn};

/// The answer to [`AccountFlows::finish_access_review`].
#[derive(Debug)]
#[must_use]
pub enum AccessReviewFinish {
    /// The review is finished: this session goes on at a new session version with this new pair
    /// (the old one no longer works, its refresh token included), restricted only by a password
    /// change still due; every other session of the account ended. Hand the pair to the client:
    /// a browser's cookies through `BrowserSessions::issue`, a Bearer client's in the body.
    Finished(IssuedSession),
    /// No review is due (finished before, or never made due): nothing was written, and the
    /// session goes on with the pair it has.
    NothingToDo,
    /// The session ended, the account may no longer sign in, or its sessions were ended since
    /// the proof was made (a finish of the same review that came first among them: its pair is
    /// the one that works now). Nothing was written: sign in again.
    SignInAgain,
}

impl AccessReviewFinish {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Finished(_) => "finished",
            Self::NothingToDo => "nothing_to_do",
            Self::SignInAgain => "sign_in_again",
        }
    }
}

/// Whether the finish's transaction queued mail, for the wakeup after its commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mailed {
    Yes,
    No,
}

impl<H: AccountHooks> AccountFlows<H> {
    /// The account's owner finishes the access review a password reset made due (#689), the one
    /// way to: in the session the reset opened (signed in with `ResetDone::first_factor`, and so
    /// restricted to `Restriction::ReviewAccess`; `proof` is made per request from it,
    /// `AccessReviewProof::new`), after the product's review
    /// page let them remove what they don't recognize, each removal in its own request under the
    /// same proof. One transaction under the account's lock (`lock_session` with
    /// `Recency::Any`: the session is live and still at the version its proof names, else
    /// [`AccessReviewFinish::SignInAgain`]), deciding through the account lifecycle
    /// (`Event::FinishAccessReview`):
    ///
    /// - no review due: [`AccessReviewFinish::NothingToDo`], nothing written;
    /// - a review due, and a session the reset did not open (`HeldSession::origin`):
    ///   `FlowError::LifecycleMismatch`, nothing written. No such session exists while the review
    ///   is due: no sign-in but the reset's opens one (`SignInLock::AccessReviewInProgress`), and
    ///   the reset ended every earlier one; so this is a Forge bug, not an answer;
    /// - otherwise the review is cleared; the session version moves, ending every other session
    ///   of the account (each restricted to the review too) and every first factor waiting for
    ///   its second; this session is carried over to the new version with a new pair living
    ///   `lifetimes` and the restriction the account has now: none, or
    ///   `Restriction::MustChangePassword` while a password change is due
    ///   ([`AccessReviewFinish::Finished`]);
    /// - the finish is audited ([`AccountEvent::AccessReviewFinished`]; the owner acted, so no
    ///   administrator is named). No mail.
    ///
    /// An administrator's temporary password or required password change also ends a due review
    /// (`AdminChange::TemporaryPassword` or
    /// `AdminChange::PasswordChange(PasswordChangeDue::Required)`), ending every session with
    /// it: the reset's session then answers [`AccessReviewFinish::SignInAgain`].
    ///
    /// # Errors
    ///
    /// A store's or a hook's error, and `DbError::PastDeadline` past the policy's delivery
    /// deadline; `FlowError::LifecycleMismatch` for a session the reset did not open while the
    /// review is due (see above). Nothing was written, unless the commit's outcome is unknown:
    /// `FlowError::Database(error)` with `error.kind() == DbErrorKind::OutcomeUnknown` (a
    /// `PastDeadline` that cut the `COMMIT` short among them). Then the review may have finished
    /// and this session's old pair may no longer work: ask the user to sign in again.
    ///
    /// [`AccountEvent::AccessReviewFinished`]: crate::accounts::lifecycle::AccountEvent::AccessReviewFinished
    pub async fn finish_access_review(
        &self,
        sessions: &Sessions,
        proof: &AccessReviewProof,
        lifetimes: TokenLifetimes,
        context: &H::Context,
    ) -> Result<AccessReviewFinish, FlowError<H::Error>> {
        let answer = self
            .inner
            .finish_access_review(sessions, proof, lifetimes, context)
            .await?;
        aster_forge_logging::debug!(answer = answer.as_str(), "access review finish decided");
        Ok(answer)
    }
}

impl<H: AccountHooks> Inner<H> {
    async fn finish_access_review(
        &self,
        sessions: &Sessions,
        proof: &AccessReviewProof,
        lifetimes: TokenLifetimes,
        context: &H::Context,
    ) -> Result<AccessReviewFinish, FlowError<H::Error>> {
        let retry = self.policy().delivery_retry();
        let finished = with_transaction_retrying(
            &AuthConnection::new(self.db()),
            &retry,
            |Attempt { txn, .. }| {
                Box::pin(self.finish_review_in(txn, sessions, proof, lifetimes, context))
            },
            |error: &FlowError<H::Error>| error.is_retryable(|hook| self.hooks.is_retryable(hook)),
        )
        .await;
        // A notice the transition queued committed, or may have: wake the outbox consumer (the
        // finish queues none today; the lifecycle decides that, not this flow).
        let unknown = |error: &aster_forge_db::DbError| {
            error.kind() == aster_forge_db::DbErrorKind::OutcomeUnknown
        };
        if matches!(&finished, Ok((_, Mailed::Yes)))
            || matches!(&finished, Err(FlowError::Database(error)) if unknown(error))
        {
            self.mail_wakeup.notify();
        }
        Ok(finished?.0)
    }

    /// The finish's transaction: the account under the session's lock, the lifecycle's
    /// decision, and its execution with the session carried over; with whether it queued mail.
    async fn finish_review_in(
        &self,
        auth: AuthTxn<'_, Open, NoAccount>,
        sessions: &Sessions,
        proof: &AccessReviewProof,
        lifetimes: TokenLifetimes,
        context: &H::Context,
    ) -> Result<(AccessReviewFinish, Mailed), FlowError<H::Error>> {
        let SessionLock::Held(held) = self
            .accounts
            .lock_session(auth, proof, Recency::Any)
            .await?
        else {
            return Ok((AccessReviewFinish::SignInAgain, Mailed::No));
        };
        let state = State::Live(Live::of(held.held().account(), held.held().locked_at()));
        let mut event = Event::FinishAccessReview {
            session: held.origin(),
        };
        let transition = match lifecycle::next(state, &mut event) {
            Decision::Next(transition) => transition,
            Decision::Refused(refusal) if refusal.audits.is_empty() => {
                return match refusal.reason {
                    Reason::NothingToDo => Ok((AccessReviewFinish::NothingToDo, Mailed::No)),
                    // `lock_session` found the session live, so the account may sign in; a
                    // refusal here would be the lock's and the lifecycle's rules apart.
                    Reason::MayNotSignIn => Ok((AccessReviewFinish::SignInAgain, Mailed::No)),
                    // A session the reset did not open while the review is due, which the
                    // sign-in's rule leaves none of: a Forge bug, nothing written. The others are
                    // reasons a finish never gets.
                    Reason::AccessReviewInProgress
                    | Reason::ConflictingChanges
                    | Reason::LinkNotValid
                    | Reason::NotEligible
                    | Reason::PasswordSignInOff
                    | Reason::ProductRefused
                    | Reason::NothingToMail
                    | Reason::UsernameTaken
                    | Reason::EmailTaken
                    | Reason::AwaitsActivation
                    | Reason::NotForThisAccount
                    | Reason::AlreadyReleased
                    | Reason::Skipped
                    | Reason::Kept
                    | Reason::NoAccount
                    | Reason::AccountExists => Err(FlowError::LifecycleMismatch),
                };
            }
            Decision::Refused(_) | Decision::Need(_) => return Err(FlowError::LifecycleMismatch),
        };
        let (issued, executed) = self
            .execute_session_in(held, sessions, lifetimes, transition, context)
            .await?;
        match executed {
            Executed::Kept { mailed, .. } => Ok((
                AccessReviewFinish::Finished(issued),
                if mailed { Mailed::Yes } else { Mailed::No },
            )),
            Executed::Deleted(_) | Executed::Removed | Executed::Gone | Executed::LinkGone => {
                Err(FlowError::LifecycleMismatch)
            }
        }
    }
}
